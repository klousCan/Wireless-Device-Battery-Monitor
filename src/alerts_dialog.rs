//! Per-device notification and vibration settings, using native edit fields and buttons.
use std::cell::RefCell;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::alerts::{Pattern, PlaybackError, PlaybackResult, Preferences, Product, Vibration};
use crate::device::DeviceStatus;
use crate::gui::{self, Buffer, Face, Fonts, Theme, rect};
use crate::i18n::{n_, tr, trf};
use crate::settings;

const NOTIFY: u16 = 100;
const NOTIFY_LEVEL: u16 = 101;
const VIBRATE: u16 = 102;
const FIRST_FIELD: u16 = 103;
const TEST: u16 = 109;
const HEADING: u16 = 111;
const WARNING_ICON: u16 = 112;
const WARNING_TEXT: u16 = 113;
const LABEL: u16 = 114;
const TEST_TIMER: usize = 1;
const FEEDBACK_TIMER: usize = 2;
const FEEDBACK_HOLD: Duration = Duration::from_secs(2);
const FEEDBACK_FADE: Duration = Duration::from_millis(450);
const SAVE: u16 = 1;
const CANCEL: u16 = 2;
const FIELDS: [&str; 6] = [
    n_("Vibration threshold (%)"),
    n_("Number of pulses"),
    n_("Intensity (%)"),
    n_("Pulse duration (ms)"),
    n_("Pause between pulses (ms)"),
    n_("Repeat (minutes, 0 for once)"),
];

type Preview<'a> = dyn Fn(Pattern) -> Result<Receiver<PlaybackResult>, PlaybackError> + 'a;

type SavePreferences<'a> = dyn Fn(Preferences) -> bool + 'a;

struct State<'a> {
    save: &'a SavePreferences<'a>,
    prefs: Preferences,
    product: Option<Product>,
    preview: &'a Preview<'a>,
    result: Option<Receiver<PlaybackResult>>,
    theme: Theme,
    bg: HBRUSH,
    card: HBRUSH,
    fonts: Fonts,
    feedback: Option<Feedback>,
}

struct Feedback {
    text: String,
    fade_from: Option<Instant>,
}

impl Feedback {
    fn opacity(&self, now: Instant) -> f32 {
        self.fade_from.map_or(1.0, |start| 1.0 - (now.saturating_duration_since(start).as_secs_f32() / FEEDBACK_FADE.as_secs_f32()).min(1.0))
    }
}

impl Drop for State<'_> {
    fn drop(&mut self) {
        for brush in [self.bg, self.card] {
            if !brush.is_invalid() {
                let _ = unsafe { DeleteObject(HGDIOBJ(brush.0)) };
            }
        }
    }
}

pub fn show(owner: HWND, device: &DeviceStatus, settings_key: &str, preview: &Preview<'_>) -> bool {
    let prefs = settings::battery_alerts(settings_key, &device.key);
    show_dialog(owner, &device.name, prefs, device.vibration_product(), preview, &|prefs| {
        settings::set_battery_alerts(settings_key, &device.key, prefs)
    })
}

/// Edits the Windows notification settings without a device or vibration controls.
pub fn edit_notifications(owner: HWND, name: &str, prefs: Preferences, save: &SavePreferences<'_>) -> bool {
    show_dialog(owner, name, prefs, None, &|_| Err(PlaybackError::Unmatched), save)
}

fn show_dialog(
    owner: HWND,
    name: &str,
    prefs: Preferences,
    product: Option<Product>,
    preview: &Preview<'_>,
    save: &SavePreferences<'_>,
) -> bool {
    let template = template(name, prefs, product);
    let state = RefCell::new(State {
        save,
        prefs,
        product,
        preview,
        result: None,
        theme: Theme::current(),
        bg: HBRUSH::default(),
        card: HBRUSH::default(),
        fonts: Fonts::default(),
        feedback: None,
    });
    unsafe {
        DialogBoxIndirectParamW(
            GetModuleHandleW(None).ok().map(Into::into),
            template.as_ptr().cast(),
            Some(owner),
            Some(dialog_proc),
            LPARAM((&raw const state) as isize),
        ) == SAVE as isize
    }
}

#[derive(Debug)]
struct InvalidField {
    id: u16,
    min: u32,
    max: u32,
}

fn read_number(hwnd: HWND, id: u16, min: u32, max: u32) -> Result<u32, InvalidField> {
    let mut text = [0; 16];
    let len = unsafe { GetDlgItemTextW(hwnd, id.into(), &mut text) } as usize;
    if len < text.len() - 1
        && let Ok(n) = String::from_utf16_lossy(&text[..len]).trim().parse()
        && (min..=max).contains(&n)
    {
        return Ok(n);
    }
    Err(InvalidField { id, min, max })
}

fn read_pattern(hwnd: HWND) -> Result<Pattern, InvalidField> {
    let mut values = [0; 6];
    for (i, (min, max)) in Pattern::LIMITS.into_iter().enumerate() {
        values[i] = read_number(hwnd, FIRST_FIELD + i as u16, min, max)?;
    }
    Ok(Pattern::from_values(values).expect("all pattern fields were validated"))
}

fn checked(hwnd: HWND, id: u16) -> bool {
    unsafe { IsDlgButtonChecked(hwnd, id.into()) == BST_CHECKED.0 }
}

fn footer_top(gamepad: bool) -> u16 {
    if gamepad { 269 } else { 134 }
}

fn feedback_area(hwnd: HWND, gamepad: bool) -> RECT {
    let y = i32::from(footer_top(gamepad));
    let mut area = rect(12, y - 25, 236, 17);
    let _ = unsafe { MapDialogRect(hwnd, &mut area) };
    area
}

fn preview_message(result: PlaybackResult) -> String {
    match result {
        Ok(()) => tr("Vibration test finished."),
        Err(PlaybackError::Busy) => tr("A vibration is already in progress."),
        Err(PlaybackError::Unmatched) => tr("No matching XInput controller is connected."),
        Err(PlaybackError::Ambiguous) => tr("Multiple XInput controllers share this hardware ID."),
        Err(PlaybackError::Device) => tr("Windows could not complete the vibration test."),
        Err(PlaybackError::Cancelled) => tr("Vibration test cancelled."),
    }
}

fn is_edit(id: u16) -> bool {
    id == NOTIFY_LEVEL || (FIRST_FIELD..TEST).contains(&id)
}

fn edit_frame(hwnd: HWND, edit: HWND, scale: f32) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(edit, &mut r);
        let mut points = [POINT { x: r.left, y: r.top }, POINT { x: r.right, y: r.bottom }];
        MapWindowPoints(None, Some(hwnd), &mut points);
        r = RECT { left: points[0].x, top: points[0].y, right: points[1].x, bottom: points[1].y };
        let _ = InflateRect(&mut r, (5.0 * scale).round() as i32, (3.0 * scale).round() as i32);
    }
    r
}

impl State<'_> {
    fn set_feedback(&mut self, hwnd: HWND, text: String, transient: bool) {
        self.feedback = Some(Feedback { text, fade_from: transient.then(|| Instant::now() + FEEDBACK_HOLD) });
        unsafe {
            let _ = KillTimer(Some(hwnd), FEEDBACK_TIMER);
            if transient {
                SetTimer(Some(hwnd), FEEDBACK_TIMER, 30, None);
            }
            let _ = InvalidateRect(Some(hwnd), Some(&feedback_area(hwnd, self.product.is_some())), true);
        }
    }

    fn invalid_field(&mut self, hwnd: HWND, field: InvalidField) {
        self.set_feedback(hwnd, trf("Enter a number from {min} to {max}.", &[("min", &field.min.to_string()), ("max", &field.max.to_string())]), false);
        if let Ok(edit) = unsafe { GetDlgItem(Some(hwnd), field.id.into()) } {
            unsafe {
                SendMessageW(hwnd, WM_NEXTDLGCTL, Some(WPARAM(edit.0 as usize)), Some(LPARAM(1)));
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
        }
    }

    fn paint_background(&mut self, hwnd: HWND, dc: HDC, scale: f32) -> bool {
        let mut area = RECT::default();
        let _ = unsafe { GetClientRect(hwnd, &mut area) };
        let Some(mut buffer) = Buffer::new(area.right, area.bottom) else { return false };
        buffer.clear(self.theme.bg);
        let cards = [RECT { left: 12, top: 34, right: 248, bottom: 81 }, RECT { left: 12, top: 88, right: 248, bottom: 216 }];
        for mut card in cards.into_iter().take(if self.product.is_some() { 2 } else { 1 }) {
            let _ = unsafe { MapDialogRect(hwnd, &mut card) };
            buffer.card(
                card.left as f32,
                card.top as f32,
                (card.right - card.left) as f32,
                (card.bottom - card.top) as f32,
                8.0 * scale,
                self.theme.card,
                self.theme.stroke,
            );
        }
        let focus = unsafe { GetFocus() };
        for id in std::iter::once(NOTIFY_LEVEL).chain(FIRST_FIELD..TEST) {
            let Ok(edit) = (unsafe { GetDlgItem(Some(hwnd), id.into()) }) else { continue };
            let r = edit_frame(hwnd, edit, scale);
            let stroke = if edit == focus { self.theme.accent } else { self.theme.stroke };
            buffer.card(r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32, 5.0 * scale, self.theme.bg, stroke);
        }
        if let Some(feedback) = &self.feedback {
            let font = self.fonts.get((13.0 * scale).round() as i32, 400, Face::Text);
            let color = gui::mix(self.theme.bg, self.theme.text, feedback.opacity(Instant::now()));
            buffer.text(&feedback.text, font, color, feedback_area(hwnd, self.product.is_some()), DT_WORDBREAK | DT_NOPREFIX);
        }
        buffer.blit(dc);
        true
    }

    fn paint_button(&mut self, hwnd: HWND, id: u16, dc: HDC, area: RECT, focused: bool, hot: bool) -> bool {
        let scale = (unsafe { GetDpiForWindow(hwnd) }).max(96) as f32 / 96.0;
        let px = |n: f32| (n * scale).round() as i32;
        let (width, height) = (area.right, area.bottom);
        let Some(mut buffer) = Buffer::new(width, height) else { return false };
        if matches!(id, NOTIFY | VIBRATE) {
            buffer.clear(self.theme.card);
            let on = checked(hwnd, id);
            let side = px(16.0) as f32;
            let top = (height as f32 - side) / 2.0;
            let inset = px(2.0) as f32;
            if focused {
                buffer.card(0.0, top - inset, side + 2.0 * inset, side + 2.0 * inset, 6.0 * scale, self.theme.card, self.theme.accent);
            }
            if on {
                buffer.rrect(inset, top, side, side, 4.0 * scale, self.theme.accent, 1.0);
                let icon = self.fonts.get(px(11.0), 400, Face::Icons);
                buffer.text(
                    "\u{E73E}",
                    icon,
                    self.theme.on_accent,
                    rect(inset as i32, top.round() as i32, side as i32, side as i32),
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            } else {
                let fill = if hot { self.theme.card_hover } else { self.theme.card };
                buffer.card(inset, top, side, side, 4.0 * scale, fill, self.theme.faint);
            }
            let label = if id == NOTIFY { tr("Windows low-battery notification") } else { tr("Vibrate on low battery (XInput)") };
            let font = self.fonts.get(px(14.0), 600, Face::Text);
            buffer.text(&label, font, self.theme.text, rect(px(25.0), 0, width - px(25.0), height), DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
        } else {
            buffer.clear(self.theme.bg);
            let label = match id {
                SAVE => tr("Save"),
                TEST => tr("Test vibration"),
                _ => tr("Cancel"),
            };
            let face = if focused {
                buffer.card(0.0, 0.0, width as f32, height as f32, 6.0 * scale, self.theme.bg, self.theme.accent);
                let inset = px(3.0);
                rect(inset, inset, width - 2 * inset, height - 2 * inset)
            } else {
                area
            };
            gui::button(&mut buffer, &mut self.fonts, &self.theme, scale, face, &label, id == SAVE, u8::from(hot) as f32, true);
        }
        buffer.blit(dc);
        true
    }
}

unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    unsafe {
        if msg == WM_INITDIALOG {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, lp.0);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<State<'_>>;
        let Some(cell) = ptr.as_ref() else { return 0 };
        let Ok(mut s) = cell.try_borrow_mut() else { return 0 };
        let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let px = |n: f32| (n * scale).round() as i32;
        match msg {
            WM_INITDIALOG | WM_DPICHANGED => {
                gui::style_frame(hwnd, &s.theme);
                if msg == WM_INITDIALOG {
                    let button_state = |on| if on { BST_CHECKED } else { BST_UNCHECKED };
                    let _ = CheckDlgButton(hwnd, NOTIFY.into(), button_state(s.prefs.notify));
                    if let Some(product) = s.product {
                        let on = s.prefs.vibration.is_some_and(|v| v.product == product && v.enabled);
                        let _ = CheckDlgButton(hwnd, VIBRATE.into(), button_state(on));
                    }
                    crate::ui::set_menu_theme(hwnd, s.theme.dark);
                    s.bg = CreateSolidBrush(s.theme.bg);
                    s.card = CreateSolidBrush(s.theme.card);
                    SendMessageW(hwnd, DM_SETDEFID, Some(WPARAM(SAVE.into())), None);
                }
                for (id, size, weight, face) in [(HEADING, 21.0, 600, Face::Display), (WARNING_ICON, 13.0, 400, Face::Icons)] {
                    if let Ok(child) = GetDlgItem(Some(hwnd), id.into()) {
                        let font = s.fonts.get(px(size), weight, face);
                        SendMessageW(child, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
                    }
                }
                if msg == WM_DPICHANGED {
                    return 0; // Windows scales the dialog and its controls.
                }
            }
            WM_ERASEBKGND => return s.paint_background(hwnd, HDC(wp.0 as *mut _), scale) as isize,
            WM_NOTIFY => {
                let Some(header) = (lp.0 as *const NMHDR).as_ref() else { return 0 };
                if header.code == NM_CUSTOMDRAW && matches!(header.idFrom as u16, NOTIFY | VIBRATE) {
                    let draw = &*(lp.0 as *const NMCUSTOMDRAW);
                    if draw.dwDrawStage == CDDS_PREPAINT
                        && s.paint_button(
                            hwnd,
                            header.idFrom as u16,
                            draw.hdc,
                            draw.rc,
                            draw.uItemState.0 & CDIS_FOCUS.0 != 0,
                            draw.uItemState.0 & CDIS_HOT.0 != 0,
                        )
                    {
                        SetWindowLongPtrW(hwnd, WINDOW_LONG_PTR_INDEX(0), CDRF_SKIPDEFAULT as isize);
                        return 1;
                    }
                }
                return 0;
            }
            WM_DRAWITEM => {
                let Some(draw) = (lp.0 as *const DRAWITEMSTRUCT).as_ref() else { return 0 };
                return s.paint_button(
                    hwnd,
                    draw.CtlID as u16,
                    draw.hDC,
                    draw.rcItem,
                    draw.itemState.0 & ODS_FOCUS.0 != 0,
                    draw.itemState.0 & (ODS_HOTLIGHT.0 | ODS_SELECTED.0) != 0,
                ) as isize;
            }
            WM_CTLCOLORDLG | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLOREDIT => {
                let id = GetDlgCtrlID(HWND(lp.0 as *mut _)) as u16;
                let on_card = matches!(id, LABEL | NOTIFY | VIBRATE);
                let (color, brush) = if on_card { (s.theme.card, s.card) } else { (s.theme.bg, s.bg) };
                let fg = if matches!(id, WARNING_ICON | WARNING_TEXT) { s.theme.dim } else { s.theme.text };
                let dc = HDC(wp.0 as *mut _);
                SetTextColor(dc, fg);
                SetBkColor(dc, color);
                return brush.0 as isize;
            }
            WM_COMMAND if is_edit(wp.0 as u16) && matches!((wp.0 >> 16) as u32, EN_SETFOCUS | EN_KILLFOCUS) => {
                let r = edit_frame(hwnd, HWND(lp.0 as *mut _), scale);
                let _ = InvalidateRect(Some(hwnd), Some(&r), true);
            }
            WM_COMMAND if wp.0 as u16 == SAVE => {
                let notify_threshold = match read_number(hwnd, NOTIFY_LEVEL, 0, Preferences::MAX_THRESHOLD) {
                    Ok(value) => value,
                    Err(field) => {
                        s.invalid_field(hwnd, field);
                        return 1;
                    }
                };
                let mut prefs = Preferences { notify: checked(hwnd, NOTIFY), notify_threshold, ..s.prefs };
                if let Some(product) = s.product {
                    let pattern = match read_pattern(hwnd) {
                        Ok(pattern) => pattern,
                        Err(field) => {
                            s.invalid_field(hwnd, field);
                            return 1;
                        }
                    };
                    prefs.vibration = Some(Vibration { product, enabled: checked(hwnd, VIBRATE), pattern });
                }
                if (s.save)(prefs) {
                    let _ = EndDialog(hwnd, SAVE as isize);
                } else {
                    s.set_feedback(hwnd, tr("Battery alert settings could not be saved."), false);
                }
            }
            WM_COMMAND if wp.0 as u16 == TEST && s.product.is_some() => {
                if s.result.is_none() {
                    let pattern = match read_pattern(hwnd) {
                        Ok(pattern) => pattern,
                        Err(field) => {
                            s.invalid_field(hwnd, field);
                            return 1;
                        }
                    };
                    match (s.preview)(pattern) {
                        Ok(result) => {
                            s.result = Some(result);
                            s.set_feedback(hwnd, tr("Testing vibration…"), false);
                            SetTimer(Some(hwnd), TEST_TIMER, 75, None);
                        }
                        Err(e) => s.set_feedback(hwnd, preview_message(Err(e)), false),
                    }
                }
            }
            WM_TIMER if wp.0 == TEST_TIMER => {
                if let Some(result) = &s.result {
                    let result = match result.try_recv() {
                        Ok(value) => value,
                        Err(TryRecvError::Empty) => return 1,
                        Err(TryRecvError::Disconnected) => Err(PlaybackError::Device),
                    };
                    s.result = None;
                    let _ = KillTimer(Some(hwnd), TEST_TIMER);
                    s.set_feedback(hwnd, preview_message(result), result.is_ok());
                }
            }
            WM_TIMER if wp.0 == FEEDBACK_TIMER => {
                let now = Instant::now();
                if let Some(start) = s.feedback.as_ref().and_then(|f| f.fade_from)
                    && now >= start
                {
                    if now >= start + FEEDBACK_FADE {
                        s.feedback = None;
                        let _ = KillTimer(Some(hwnd), FEEDBACK_TIMER);
                    }
                    let _ = InvalidateRect(Some(hwnd), Some(&feedback_area(hwnd, s.product.is_some())), true);
                }
            }
            WM_CLOSE => {
                let _ = EndDialog(hwnd, 0);
            }
            WM_COMMAND if wp.0 as u16 == CANCEL => {
                let _ = EndDialog(hwnd, 0);
            }
            _ => return 0,
        }
    }
    1
}

// Win32 standard dialog template. Coordinates are dialog units scaled by Windows for the font/DPI.
const BUTTON: u16 = 0x80;
const EDIT: u16 = 0x81;
const STATIC: u16 = 0x82;
const SS_ENDELLIPSIS: u32 = 0x4000;

fn template(name: &str, prefs: Preferences, product: Option<Product>) -> Vec<u32> {
    let gamepad = product.is_some();
    let bottom = footer_top(gamepad);
    let style = (WS_POPUP | WS_CAPTION | WS_SYSMENU).0 | (DS_CENTER | DS_MODALFRAME | DS_SETFONT) as u32;
    let mut data = vec![style as u16, (style >> 16) as u16, 0, 0, 0, 0, 0, 260, bottom + 27, 0, 0];
    data.extend(trf("Battery alerts for {name}", &[("name", name)]).encode_utf16().chain([0, 9]));
    data.extend("Segoe UI".encode_utf16().chain([0]));
    let mut count = 0;
    let mut item = |class, id, style: u32, [x, y, w, h]: [u16; 4], text: &str| {
        if data.len() % 2 != 0 {
            data.push(0);
        }
        let style = style | (WS_CHILD | WS_VISIBLE).0;
        data.extend([style as u16, (style >> 16) as u16, 0, 0, x, y, w, h, id, 0xFFFF, class]);
        data.extend(text.encode_utf16().chain([0, 0]));
        count += 1;
    };
    let tab = WS_TABSTOP.0;
    let edit = tab | (ES_NUMBER | ES_CENTER) as u32;
    let check = tab | BS_AUTOCHECKBOX as u32;
    let button = tab | BS_OWNERDRAW as u32;
    item(STATIC, HEADING, SS_ENDELLIPSIS, [12, 8, 236, 22], name);
    item(BUTTON, NOTIFY, check, [22, 40, 216, 15], &tr("Windows low-battery notification"));
    item(STATIC, LABEL, 0, [22, 62, 172, 11], &tr("Notification threshold (%)"));
    item(EDIT, NOTIFY_LEVEL, edit, [199, 62, 36, 11], &prefs.notify_threshold.to_string());
    if let Some(product) = product {
        let pattern = prefs.vibration.filter(|v| v.product == product).map(|v| v.pattern).unwrap_or_default();
        item(BUTTON, VIBRATE, check, [22, 94, 216, 15], &tr("Vibrate on low battery (XInput)"));
        for (i, (label, value)) in FIELDS.into_iter().zip(pattern.values()).enumerate() {
            let y = 113 + 17 * i as u16;
            item(STATIC, LABEL, 0, [22, y + 3, 172, 11], &tr(label));
            item(EDIT, FIRST_FIELD + i as u16, edit, [199, y + 3, 36, 11], &value.to_string());
        }
        item(BUTTON, TEST, button, [12, bottom, 78, 18], &tr("Test vibration"));
    }
    item(STATIC, WARNING_ICON, 0, [13, bottom - 47, 12, 12], &crate::ui::glyph::WARNING.to_string());
    item(STATIC, WARNING_TEXT, 0, [29, bottom - 47, 219, 19], &tr("If the device reports battery in steps, alerts may trigger later than expected."));
    item(BUTTON, SAVE, button, [130, bottom, 56, 18], &tr("Save"));
    item(BUTTON, CANCEL, button, [192, bottom, 56, 18], &tr("Cancel"));
    data[4] = count;
    if data.len() % 2 != 0 {
        data.push(0);
    }
    // The Win32 template pointer and each item must be aligned on a DWORD boundary.
    data.chunks_exact(2).map(|v| u32::from(v[0]) | (u32::from(v[1]) << 16)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_feedback_holds_then_fades_and_errors_stay_visible() {
        let now = Instant::now();
        let start = now + FEEDBACK_HOLD;
        let mut feedback = Feedback { text: String::new(), fade_from: Some(start) };
        assert_eq!(feedback.opacity(now), 1.0);
        assert_eq!(feedback.opacity(start), 1.0);
        assert!((feedback.opacity(start + FEEDBACK_FADE / 2) - 0.5).abs() < 0.01);
        assert_eq!(feedback.opacity(start + FEEDBACK_FADE), 0.0);
        feedback.fade_from = None;
        assert_eq!(feedback.opacity(start + FEEDBACK_FADE), 1.0);
    }

    #[test]
    fn win32_loads_notification_and_controller_templates() {
        for product in [None, Some((0x37D7, 0x2401))] {
            let template = template("Device", Preferences::default(), product);
            // The template has no WS_VISIBLE flag, so this verifies the real native controls
            // without showing a dialog or writing to the user's registry.
            unsafe {
                let hwnd = CreateDialogIndirectParamW(GetModuleHandleW(None).ok().map(Into::into), template.as_ptr().cast(), None, None, LPARAM(0)).unwrap();
                let notify = read_number(hwnd, NOTIFY_LEVEL, 0, Preferences::MAX_THRESHOLD);
                let pattern = product.map(|_| read_pattern(hwnd).unwrap());
                let has_test_button = GetDlgItem(Some(hwnd), TEST.into()).is_ok();
                let save = GetDlgItem(Some(hwnd), SAVE.into()).unwrap();
                assert_eq!(GetWindowLongW(save, GWL_STYLE) & BS_TYPEMASK, BS_OWNERDRAW);
                let edit = GetDlgItem(Some(hwnd), NOTIFY_LEVEL.into()).unwrap();
                assert_eq!(GetWindowLongW(edit, GWL_STYLE) & (WS_BORDER.0 as i32 | ES_CENTER), ES_CENTER);
                let save_frame = edit_frame(hwnd, save, 0.0);
                assert!(feedback_area(hwnd, product.is_some()).bottom < save_frame.top);
                let warning = GetDlgItem(Some(hwnd), WARNING_TEXT.into()).unwrap();
                assert!(GetWindowTextLengthW(warning) > 0);
                DestroyWindow(hwnd).unwrap();
                assert_eq!(notify.unwrap(), 5);
                assert_eq!(pattern, product.map(|_| Pattern::default()));
                assert_eq!(has_test_button, product.is_some());
            }
        }
    }
}
