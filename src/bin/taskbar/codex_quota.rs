//! Reads the signed-in account's usage through the local Codex app-server.
use std::f32::consts::PI;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use windows::Data::Json::JsonObject;
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
use windows::Win32::Storage::Packaging::Appx::{GetPackagePathByFullName, GetPackagesByPackageFamily};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

#[derive(Clone, Copy)]
pub(super) struct Window {
    pub remaining: u8,
    pub resets_at: Option<u64>,
}

/// Estimate the weekly pace from the usage and elapsed portion of the current window.
pub(super) fn pace(week: Window, now: u64) -> Option<(f64, Option<u64>)> {
    const DAY: u64 = 86_400;
    const WORKDAY: f64 = 8.0 * 3600.0;
    let reset = week.resets_at?;
    let starts = reset.checked_sub(7 * DAY)?;
    let elapsed = now.checked_sub(starts)?;
    if elapsed < 900 || now >= reset || week.remaining == 100 {
        return None;
    }
    let elapsed_workdays = (elapsed / DAY) as f64 + ((elapsed % DAY) as f64 / WORKDAY).min(1.0);
    let used = f64::from(100 - week.remaining);
    let per_workday = used / elapsed_workdays;
    let ahead = used > elapsed_workdays * 100.0 / 7.0 + 2.0;
    let eta = (ahead || week.remaining == 0).then(|| now.saturating_add((f64::from(week.remaining) / per_workday * DAY as f64).round() as u64));
    Some((per_workday, eta.filter(|&at| at < reset)))
}

pub(super) struct Quota {
    pub windows: [Option<Window>; 2],
    pub email: Option<String>,
    pub plan: Option<String>,
    pub credits: Option<String>,
    pub reset_credits: Option<(u64, Option<u64>)>,
    pub updated_at: u64,
}

#[derive(Clone, Copy)]
pub(super) enum ReadError {
    MissingCli,
    SignedOut,
    Unavailable,
}

fn desktop_package() -> Option<PathBuf> {
    let family = w!("OpenAI.Codex_2p2nqsd0c76g0");
    let (mut count, mut len) = (0, 0);
    unsafe {
        if GetPackagesByPackageFamily(family, &mut count, None, &mut len, None) != ERROR_INSUFFICIENT_BUFFER {
            return None;
        }
        let mut names = vec![PWSTR::null(); count as usize];
        let mut buffer = vec![0u16; len as usize];
        if GetPackagesByPackageFamily(family, &mut count, Some(names.as_mut_ptr()), &mut len, Some(PWSTR(buffer.as_mut_ptr()))) != ERROR_SUCCESS {
            return None;
        }
        names.into_iter().take(count as usize).find_map(|name| {
            let mut len = 0;
            let name = PCWSTR(name.0);
            if GetPackagePathByFullName(name, &mut len, None) != ERROR_INSUFFICIENT_BUFFER {
                return None;
            }
            let mut path = vec![0u16; len as usize];
            if GetPackagePathByFullName(name, &mut len, Some(PWSTR(path.as_mut_ptr()))) != ERROR_SUCCESS {
                return None;
            }
            let root = PathBuf::from(batteryhub::util::from_wide(&path));
            root.join("app/resources/codex.exe").is_file().then_some(root)
        })
    }
}

pub(super) fn desktop_marks() -> [Option<String>; 2] {
    let Some(root) = desktop_package() else { return [None, None] };
    ["unplated", "lightunplated"].map(|form| {
        let image = root.join(format!("assets/Square44x44Logo.targetsize-32_altform-{form}.png"));
        let image = if image.is_file() { image } else { root.join("assets/Square44x44Logo.png") };
        image.is_file().then(|| image.to_string_lossy().into_owned())
    })
}

fn executable() -> Option<PathBuf> {
    desktop_package().map(|root| root.join("app/resources/codex.exe")).or_else(|| {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .filter(|p| p.is_absolute())
            .map(|p| p.join("codex.exe"))
            .find(|p| p.is_file())
    })
}

pub(super) fn read() -> Result<Quota, ReadError> {
    let mut child = Command::new(executable().ok_or(ReadError::MissingCli)?)
        .args(["app-server", "--listen", "stdio://"])
        .current_dir(std::env::temp_dir())
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ReadError::Unavailable)?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let worker = std::thread::Builder::new().spawn(move || {
        if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
            let _ = tx.send(Err(ReadError::Unavailable));
            return;
        }
        let mut request = |id, message: &str| -> Option<JsonObject> {
            writeln!(input, "{message}").ok()?;
            loop {
                let mut line = String::new();
                if output.read_line(&mut line).ok()? == 0 {
                    return None;
                }
                if let Ok(reply) = JsonObject::Parse(&HSTRING::from(line.trim()))
                    && reply.GetNamedNumber(&HSTRING::from("id")).ok() == Some(id)
                {
                    return object(&reply, "result");
                }
            }
        };
        let result = (|| {
            request(1.0, r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"batteryhub","version":"1.0"}}}"#)
                .ok_or(ReadError::Unavailable)?;
            let account = request(
                2.0,
                concat!(r#"{"method":"initialized"}"#, "\n", r#"{"id":2,"method":"account/read","params":{"refreshToken":false}}"#),
            ).ok_or(ReadError::Unavailable)?;
            let account = object(&account, "account").ok_or(ReadError::SignedOut)?;
            if string(&account, "type").as_deref() == Some("apiKey") {
                return Err(ReadError::SignedOut);
            }
            let result = request(3.0, r#"{"id":3,"method":"account/rateLimits/read"}"#).ok_or(ReadError::Unavailable)?;
            let mut quota = parse_quota(&result).ok_or(ReadError::Unavailable)?;
            quota.email = string(&account, "email");
            if quota.plan.is_none() {
                quota.plan = string(&account, "planType");
            }
            Ok(quota)
        })();
        unsafe { RoUninitialize() };
        let _ = tx.send(result);
    });
    let result = match worker {
        Ok(_) => rx.recv_timeout(Duration::from_secs(20)).unwrap_or(Err(ReadError::Unavailable)),
        Err(_) => Err(ReadError::Unavailable),
    };
    let _ = child.kill();
    let _ = child.wait();
    result
}

pub(super) fn object(json: &JsonObject, key: &str) -> Option<JsonObject> {
    json.GetNamedObject(&HSTRING::from(key)).ok()
}

pub(super) fn string(json: &JsonObject, key: &str) -> Option<String> {
    json.GetNamedString(&HSTRING::from(key)).ok().map(|s| s.to_string())
}

fn parse_quota(result: &JsonObject) -> Option<Quota> {
    let snapshot = object(result, "rateLimitsByLimitId")
        .and_then(|limits| object(&limits, "codex"))
        .or_else(|| object(result, "rateLimits").filter(|limits| string(limits, "limitId").is_none_or(|id| id == "codex")))?;
    let mut windows = [None; 2];
    for window in ["primary", "secondary"].into_iter().filter_map(|key| object(&snapshot, key)) {
        let num = |key| window.GetNamedNumber(&HSTRING::from(key)).ok();
        let slot = match num("windowDurationMins") {
            Some(300.0) => 0,
            Some(10080.0) => 1,
            _ => continue,
        };
        if let Some(used) = num("usedPercent").filter(|v| (0.0..=100.0).contains(v)) {
            windows[slot] = Some(Window {
                remaining: (100.0 - used).round() as u8,
                resets_at: num("resetsAt").filter(|v| (1.0..=253_402_300_799.0).contains(v)).map(|v| v as u64),
            });
        }
    }
    let credits = object(&snapshot, "credits").and_then(|value| {
        if value.GetNamedBoolean(&HSTRING::from("unlimited")).ok() == Some(true) {
            return Some("∞".into());
        }
        string(&value, "balance").or_else(|| (value.GetNamedBoolean(&HSTRING::from("hasCredits")).ok() == Some(false)).then(|| "0".into()))
    });
    let reset_credits = object(result, "rateLimitResetCredits").and_then(|summary| {
        let number = |o: &JsonObject, field, max| o.GetNamedNumber(&HSTRING::from(field)).ok().filter(|v| (0.0..=max).contains(v)).map(|v| v as u64);
        let count = number(&summary, "availableCount", 1_000_000.0)?;
        let earliest = summary.GetNamedArray(&HSTRING::from("credits")).ok().and_then(|rows| {
            (0..rows.Size().ok()?).filter_map(|i| {
                let row = rows.GetObjectAt(i).ok()?;
                number(&row, "expiresAt", 253_402_300_799.0).filter(|&t| t > 0)
            }).min()
        });
        Some((count, earliest))
    });
    Some(Quota { windows, email: None, plan: string(&snapshot, "planType"), credits, reset_credits, updated_at: batteryhub::history::now_secs() })
}

/// Anti-aliased track and active arc coverage for one icon pixel.
/// Both arcs start on the left, with their two separators above the center of the ring.
pub(super) fn ring_pixel(x: i32, y: i32, size: i32, levels: [u8; 2]) -> ([u8; 2], [u8; 2]) {
    let mut track = [0; 2];
    let mut fill = [0; 2];
    let radius = 0.40;
    let thickness = 0.09;
    const SPLIT: f32 = 25.0 * PI / 180.0;
    const HALF_SEPARATOR: f32 = 7.5 * PI / 180.0;
    const UPPER_RIGHT: f32 = SPLIT + HALF_SEPARATOR;
    const UPPER_LEFT: f32 = PI - UPPER_RIGHT;
    const LOWER_LEFT: f32 = PI - SPLIT + HALF_SEPARATOR;
    const SWEEP: [f32; 2] = [PI - 2.0 * UPPER_RIGHT, PI + 2.0 * (SPLIT - HALF_SEPARATOR)];
    for sy in [0.125, 0.375, 0.625, 0.875] {
        for sx in [0.125, 0.375, 0.625, 0.875] {
            let dx = (x as f32 + sx) / size as f32 - 0.5;
            let dy = (y as f32 + sy) / size as f32 - 0.5;
            if (dx.hypot(dy) - radius).abs() <= thickness / 2.0 {
                let angle = (-dy).atan2(dx);
                let (half, distance) = if (UPPER_RIGHT..=UPPER_LEFT).contains(&angle) {
                    (0, UPPER_LEFT - angle)
                } else {
                    let distance = (angle - LOWER_LEFT).rem_euclid(2.0 * PI);
                    if distance > SWEEP[1] {
                        continue;
                    }
                    (1, distance)
                };
                track[half] += 1;
                if levels[half] == 100 || distance < SWEEP[half] * f32::from(levels[half]) / 100.0 {
                    fill[half] += 1;
                }
            }
        }
    }
    let coverage = |samples| (samples * 255 / 16) as u8;
    (track.map(coverage), fill.map(coverage))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_codex_windows_by_duration_and_converts_used_to_remaining() {
        let json = JsonObject::Parse(&HSTRING::from(r#"{
            "rateLimitsByLimitId": {"codex": {
                "primary": {"windowDurationMins": 10080, "usedPercent": 56},
                "secondary": {"windowDurationMins": 300, "usedPercent": 84, "resetsAt": 1700000000}
            }},
            "rateLimitResetCredits": {"availableCount": 2, "credits": [{"expiresAt": 1700000200}, {"expiresAt": 1700000100}]}
        }"#)).unwrap();
        let quota = parse_quota(&json).unwrap();
        assert_eq!(quota.windows.map(|w| w.map(|w| w.remaining)), [Some(16), Some(44)]);
        assert_eq!(quota.windows[0].unwrap().resets_at, Some(1700000000));
        assert!(quota.windows[1].unwrap().resets_at.is_none());
        assert_eq!(quota.reset_credits, Some((2, Some(1_700_000_100))));
    }

    #[test]
    fn halves_light_independently() {
        let fill = |y, levels| ring_pixel(20, y, 40, levels).1;
        assert_eq!(fill(4, [0, 100]), [0; 2]);
        assert!(fill(35, [0, 100])[1] > 0);
        assert!(fill(4, [100, 0])[0] > 0);
        assert_eq!(fill(35, [100, 0]), [0; 2]);
        assert_eq!(fill(4, [100, 100])[1], 0);
        assert_eq!(fill(35, [100, 100])[0], 0);
    }

    #[test]
    fn both_arcs_lose_fill_from_the_right() {
        for (half, y) in [9, 30].into_iter().enumerate() {
            let (left_track, left_fill) = ring_pixel(8, y, 40, [50, 50]);
            let (right_track, right_fill) = ring_pixel(31, y, 40, [50, 50]);
            assert!(left_track[half] > 0 && right_track[half] > 0);
            assert_eq!(left_fill[half], left_track[half]);
            assert_eq!(right_fill[half], 0);
        }
    }

    #[test]
    fn the_raised_boundaries_leave_more_of_the_ring_for_the_weekly_arc() {
        let full = [100, 100];
        let (upper_track, upper_fill) = ring_pixel(32, 10, 40, full);
        assert!(upper_track[0] > 0);
        assert_eq!(upper_fill[0], upper_track[0]);

        let (lower_track, lower_fill) = ring_pixel(35, 16, 40, full);
        assert_eq!(lower_track[0], 0);
        assert!(lower_track[1] > 0);
        assert_eq!(lower_fill[1], lower_track[1]);
    }

    #[test]
    fn equally_sized_separators_sit_above_both_sides() {
        for x in [5, 34] {
            assert_eq!(ring_pixel(x, 13, 40, [100, 100]).0, [0, 0]);
            let (track, fill) = ring_pixel(x, 19, 40, [100, 100]);
            assert!(track[1] > 0);
            assert_eq!(fill, track);
        }
    }

    #[test]
    fn weekly_pace_projects_exhaustion_only_before_the_reset() {
        let day = 86_400;
        let now = 11 * day;
        let mut week = Window { remaining: 70, resets_at: Some(17 * day) };
        assert_eq!(pace(week, now), Some((30.0, Some(now + 201_600))));
        week.remaining = 90;
        assert_eq!(pace(week, now), Some((10.0, None)));
        assert!(pace(week, 17 * day).is_none());
    }
}
