//! Aggregates local Codex token counters. Conversation contents stay in the rollout files.
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use windows::Data::Json::JsonObject;
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::HSTRING;

use super::codex_quota::{object, string};

pub(super) const WEEKS: usize = 22;
const DAY: u64 = 86_400;
const WINDOWS_EPOCH: u64 = 11_644_473_600;
const TICKS_PER_SECOND: u64 = 10_000_000;

#[derive(Default)]
pub(super) struct Cache {
    files: HashMap<PathBuf, FileUsage>,
    local_offset: Option<i64>,
}

#[derive(Default)]
struct FileUsage {
    offset: u64,
    last_total: u64,
    starts_at: Option<u64>,
    days: BTreeMap<u64, u64>,
}

pub(super) struct Heatmap {
    pub starts_on: u64,
    pub today: usize,
    pub counts: [u64; WEEKS * 7],
}

fn unix(time: &SYSTEMTIME) -> Option<u64> {
    let mut ft = FILETIME::default();
    unsafe { SystemTimeToFileTime(time, &mut ft).ok()? };
    let ticks = u64::from(ft.dwHighDateTime) << 32 | u64::from(ft.dwLowDateTime);
    (ticks / TICKS_PER_SECOND).checked_sub(WINDOWS_EPOCH)
}

fn timestamp(value: &str) -> Option<u64> {
    let part = |start, end| value.get(start..end)?.parse::<u16>().ok();
    let base = unix(&SYSTEMTIME {
        wYear: part(0, 4)?, wMonth: part(5, 7)?, wDay: part(8, 10)?,
        wHour: part(11, 13)?, wMinute: part(14, 16)?, wSecond: part(17, 19)?,
        ..Default::default()
    })?;
    let offset = value.get(19..)?.trim_start_matches('.').trim_start_matches(|ch: char| ch.is_ascii_digit());
    if offset == "Z" {
        return Some(base);
    }
    let hours: u64 = offset.get(1..3)?.parse().ok()?;
    let minutes: u64 = offset.get(4..6)?.parse().ok()?;
    let seconds = hours * 3600 + minutes * 60;
    match offset.as_bytes()[0] {
        b'+' => base.checked_sub(seconds),
        b'-' => base.checked_add(seconds),
        _ => None,
    }
}

fn local_day(unix_time: u64) -> Option<u64> {
    let date = batteryhub::dashboard::local(unix_time);
    unix(&SYSTEMTIME { wYear: date.year, wMonth: date.month, wDay: date.day, ..Default::default() }).map(|secs| secs / DAY)
}

pub(super) fn date_label(day: u64) -> String {
    let ticks = (day * DAY + WINDOWS_EPOCH) * TICKS_PER_SECOND;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut date = SYSTEMTIME::default();
    let _ = unsafe { FileTimeToSystemTime(&ft, &mut date) };
    format!("{:02}-{:02}", date.wMonth, date.wDay)
}

fn collect(dir: &Path, depth: u8, cutoff: SystemTime, out: &mut Vec<(PathBuf, u64)>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() && depth > 0 {
            collect(&entry.path(), depth - 1, cutoff, out);
        } else if kind.is_file()
            && entry.file_name().to_str().is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
            && let Ok(meta) = entry.metadata()
            && meta.modified().is_ok_and(|modified| modified >= cutoff)
        {
            out.push((entry.path(), meta.len()));
        }
    }
}

fn consume(file: &Path, len: u64, start: u64, state: &mut FileUsage) {
    if len < state.offset {
        *state = FileUsage::default();
    }
    if len == state.offset {
        return;
    }
    let Ok(file) = File::open(file) else { return };
    let mut reader = BufReader::new(file);
    if reader.seek(SeekFrom::Start(state.offset)).is_err() {
        return;
    }
    let mut line = String::new();
    loop {
        line.clear();
        let Ok(bytes) = reader.read_line(&mut line) else { break };
        if bytes == 0 || !line.ends_with('\n') {
            break; // Revisit a partially-written last line next time.
        }
        let first = state.offset == 0;
        state.offset += bytes as u64;
        if first || line.contains("\"token_count\"") {
            let Ok(event) = JsonObject::Parse(&HSTRING::from(line.trim())) else { continue };
            let Some(payload) = object(&event, "payload") else { continue };
            if first && string(&event, "type").as_deref() == Some("session_meta") && string(&payload, "parent_thread_id").is_some() {
                state.starts_at = string(&payload, "timestamp").as_deref().and_then(timestamp);
            }
            if string(&event, "type").as_deref() != Some("event_msg") || string(&payload, "type").as_deref() != Some("token_count") {
                continue;
            }
            let Some(info) = object(&payload, "info") else { continue };
            let count = |key| object(&info, key)?.GetNamedNumber(&HSTRING::from("total_tokens")).ok().filter(|v| (0.0..=1e15).contains(v)).map(|v| v as u64);
            let Some(total) = count("total_token_usage") else { continue };
            let delta = total.checked_sub(state.last_total).unwrap_or_else(|| count("last_token_usage").unwrap_or(0));
            state.last_total = total;
            if delta > 0
                && let Some(at) = string(&event, "timestamp").as_deref().and_then(timestamp)
                && state.starts_at.is_none_or(|fork| at >= fork)
                && let Some(day) = local_day(at).filter(|&d| d >= start)
            {
                let daily = state.days.entry(day).or_default();
                *daily = daily.saturating_add(delta);
            }
        }
    }
    state.days.retain(|&day, _| day >= start);
}

impl Cache {
    pub(super) fn read(mut self) -> (Self, Option<Heatmap>) {
        let now = batteryhub::history::now_secs();
        let Some(today) = local_day(now) else { return (self, None) };
        let offset = (today * DAY) as i64 - batteryhub::dashboard::local_midnight(now) as i64;
        if self.local_offset != Some(offset) {
            self.files.clear();
            self.local_offset = Some(offset);
        }
        let weekday = usize::from((batteryhub::dashboard::local(now).weekday + 6) % 7);
        let days = (WEEKS - 1) * 7 + weekday;
        let start = today.saturating_sub(days as u64);
        let home = std::env::var_os("CODEX_HOME").map(PathBuf::from).or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(".codex")));
        let Some(home) = home else { return (self, None) };
        let (live, archived) = (home.join("sessions"), home.join("archived_sessions"));
        if !live.is_dir() && !archived.is_dir() {
            return (self, None);
        }
        if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
            return (self, None);
        }
        let cutoff = SystemTime::UNIX_EPOCH + Duration::from_secs(start.saturating_sub(1) * DAY);
        let mut available = Vec::new();
        collect(&live, 3, cutoff, &mut available);
        collect(&archived, 0, cutoff, &mut available);
        let mut heatmap = Heatmap { starts_on: start, today: days, counts: [0; WEEKS * 7] };
        let mut previous = std::mem::take(&mut self.files);
        for (file, len) in available {
            let mut state = previous.remove(&file).unwrap_or_default();
            consume(&file, len, start, &mut state);
            for (&day, &tokens) in &state.days {
                if let Some(index) = day.checked_sub(start).filter(|&d| d <= days as u64) {
                    let count = &mut heatmap.counts[index as usize];
                    *count = count.saturating_add(tokens);
                }
            }
            self.files.insert(file, state);
        }
        unsafe { RoUninitialize() };
        (self, Some(heatmap))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollout_timestamps_can_include_fractional_seconds_and_offsets() {
        assert_eq!(timestamp("2026-12-02T05:00:00.123Z"), timestamp("2026-12-02T13:00:00+08:00"));
        assert_eq!(timestamp("2026-12-02T05:00:00Z"), Some(1_796_187_600));
    }
}
