//! Updates the open native menu and restores its submenu when an action needs a new menu.
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow, ScreenToClient};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_RETURN, VK_RIGHT};
use windows::Win32::UI::WindowsAndMessaging::*;

const RESTORE_MENU_ROW: usize = 0xe000;
pub const WM_REFRESH_MENU: u32 = WM_APP + 34;

pub struct Bookmark {
    parents: Vec<i32>,
    command: usize,
}

impl Bookmark {
    pub fn for_submenu(root: HMENU, command: usize) -> Option<Self> {
        let mut parents = Vec::new();
        find_command(root, command, &mut parents).filter(|_| !parents.is_empty())?;
        Some(Self { parents, command })
    }
}

fn find_command(menu: HMENU, command: usize, parents: &mut Vec<i32>) -> Option<()> {
    let count = unsafe { GetMenuItemCount(Some(menu)) };
    for index in 0..count {
        let sub = unsafe { GetSubMenu(menu, index) };
        if sub == HMENU::default() {
            if unsafe { GetMenuItemID(menu, index) } as usize == command {
                return Some(());
            }
        } else {
            parents.push(index);
            if find_command(sub, command, parents).is_some() {
                return Some(());
            }
            parents.pop();
        }
    }
    None
}

struct Restore {
    owner: HWND,
    next_menu: HMENU,
    parents: VecDeque<i32>,
    command: usize,
}

thread_local! {
    static RESTORE: RefCell<Option<Restore>> = const { RefCell::new(None) };
    static LIVE_MENU: RefCell<Option<LiveMenu>> = const { RefCell::new(None) };
    static UPDATING: Cell<bool> = const { Cell::new(false) };
    static CHECK_FADE: Cell<Option<CheckFade>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Selection {
    menu: HMENU,
    command: u32,
}

type UpdateMenu = dyn Fn(Option<usize>, &[HMENU]) -> Option<windows::core::Result<batteryhub::ui::MenuRefresh>>;

struct LiveMenu {
    owner: HWND,
    update: Rc<UpdateMenu>,
    opened: Vec<HMENU>,
    selection: Option<Selection>,
    reopen: Option<Bookmark>,
    deferred: bool,
}

const CHECK_FADE_DURATION: Duration = Duration::from_millis(120);

#[derive(Clone, Copy)]
struct CheckFade {
    item: Selection,
    owner: HWND,
    window: HWND,
    timer: usize,
    started: Instant,
}

impl CheckFade {
    fn set(owner: HWND, item: Selection, window: HWND) {
        unsafe {
            let mut enabled = windows::core::BOOL(0);
            if SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some((&mut enabled as *mut windows::core::BOOL).cast()), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)).is_ok()
                && enabled.as_bool()
            {
                let timer = SetTimer(None, 0, 16, Some(draw_check_frame));
                if timer != 0 {
                    CHECK_FADE.set(Some(Self { item, owner, window, timer, started: Instant::now() }));
                }
            }
        }
    }

    fn take() -> Option<Self> {
        let fade = CHECK_FADE.take()?;
        let _ = unsafe { KillTimer(None, fade.timer) };
        Some(fade)
    }

    fn redraw(self) {
        unsafe {
            let Some(index) = command_index(self.item) else { return };
            let mut screen = RECT::default();
            if !IsWindowVisible(self.window).as_bool() || GetMenuItemRect(None, self.item.menu, index as u32, &mut screen).is_err() {
                return;
            }
            let mut start = POINT { x: screen.left, y: screen.top };
            let mut end = POINT { x: screen.right, y: screen.bottom };
            if ScreenToClient(self.window, &mut start).as_bool() && ScreenToClient(self.window, &mut end).as_bool() {
                let row = RECT { left: start.x, top: start.y, right: end.x, bottom: end.y };
                let _ = RedrawWindow(Some(self.window), Some(&row), None, RDW_INVALIDATE | RDW_UPDATENOW);
            }
        }
    }
}

unsafe extern "system" fn draw_check_frame(_: HWND, _: u32, timer: usize, _: u32) {
    let Some(fade) = CHECK_FADE.get().filter(|fade| fade.timer == timer) else { return };
    if fade.started.elapsed() >= CHECK_FADE_DURATION {
        CheckFade::take();
    }
    fade.redraw();
}

pub fn check_opacity(owner: HWND, menu: HMENU, command: u32) -> f32 {
    CHECK_FADE.get()
        .filter(|fade| fade.owner == owner && fade.item == (Selection { menu, command }))
        .map_or(1.0, |fade| {
            let progress = (fade.started.elapsed().as_secs_f32() / CHECK_FADE_DURATION.as_secs_f32()).min(1.0);
            0.32 + 0.68 * progress
        })
}

/// Called by the native menu while it moves the selection, for both mouse and keyboard.
pub fn selection_changed(owner: HWND, wparam: WPARAM, lparam: LPARAM) {
    LIVE_MENU.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(live) = slot.as_mut().filter(|live| live.owner == owner) else { return };
        let flags = (wparam.0 >> 16) as u32;
        let inactive = MF_POPUP.0 | MF_DISABLED.0 | MF_GRAYED.0 | MF_SEPARATOR.0;
        live.selection = (lparam.0 != 0 && flags != 0xffff && flags & inactive == 0).then_some(Selection {
            menu: HMENU(lparam.0 as *mut _),
            command: (wparam.0 & 0xffff) as u32,
        });
    });
}

fn command_index(selection: Selection) -> Option<i32> {
    unsafe {
        let count = GetMenuItemCount(Some(selection.menu));
        (0..count).find(|&index| GetMenuItemID(selection.menu, index) == selection.command)
    }
}

fn popup_window(menu: HMENU, index: i32) -> Option<HWND> {
    unsafe {
        let mut rect = RECT::default();
        GetMenuItemRect(None, menu, index as u32, &mut rect).ok()?;
        let window = WindowFromPoint(POINT { x: (rect.left + rect.right) / 2, y: (rect.top + rect.bottom) / 2 });
        let mut class = [0u16; 16];
        let len = GetClassNameW(window, &mut class) as usize;
        let same_thread = GetWindowThreadProcessId(window, None) == GetCurrentThreadId();
        (same_thread && windows::core::w!("#32768").as_wide() == &class[..len]).then_some(window)
    }
}

fn checked_at(menu: HMENU, index: i32) -> bool {
    let state = unsafe { GetMenuState(menu, index as u32, MF_BYPOSITION) };
    state != u32::MAX && state & MF_CHECKED.0 != 0
}

fn update_selection(message: &MSG) -> bool {
    if message.message != WM_LBUTTONUP && !(message.message == WM_KEYDOWN && message.wParam.0 == VK_RETURN.0 as usize) {
        return false;
    }
    let Some((owner, update, opened, selected)) = LIVE_MENU.with(|slot| {
        let slot = slot.borrow();
        let live = slot.as_ref()?;
        Some((live.owner, Rc::clone(&live.update), live.opened.clone(), live.selection?))
    }) else { return false };
    let Some(index) = command_index(selected) else { return false };
    unsafe {
        if message.message == WM_LBUTTONUP && MenuItemFromPoint(None, selected.menu, message.pt) != index {
            return false;
        }
        let Some(window) = popup_window(selected.menu, index) else { return false };
        let checked = checked_at(selected.menu, index);
        let visible = open_windows(&opened, Some((selected.menu, window)));
        let reopen = opened.first().and_then(|root| Bookmark::for_submenu(*root, selected.command as usize));
        let ancestors = &opened[..opened.iter().position(|menu| *menu == selected.menu).unwrap_or(0)];
        let Some(result) = update(Some(selected.command as usize), ancestors) else { return false };
        let Ok(refresh) = result else {
            LIVE_MENU.with(|live| {
                if let Some(live) = live.borrow_mut().as_mut() {
                    live.reopen = reopen;
                }
            });
            let _ = EndMenu();
            return true;
        };
        if let Some(previous) = CheckFade::take()
            && !refresh.changed.contains(&previous.item.menu)
        {
            previous.redraw();
        }
        if !checked && command_index(selected).is_some_and(|row| checked_at(selected.menu, row)) {
            CheckFade::set(owner, selected, window);
        }
        redraw_menus(visible, refresh);
        true
    }
}
fn open_windows(opened: &[HMENU], selected: Option<(HMENU, HWND)>) -> Vec<(HMENU, HWND)> {
    opened.iter().copied().filter_map(|menu| {
        let window = selected.filter(|(current, _)| *current == menu).map(|(_, window)| window)
            .or_else(|| popup_window(menu, 0))?;
        Some((menu, window))
    }).collect()
}

fn redraw_menus(visible: Vec<(HMENU, HWND)>, refresh: batteryhub::ui::MenuRefresh) {
    LIVE_MENU.with(|slot| {
        if let Some(live) = slot.borrow_mut().as_mut() {
            live.deferred = refresh.deferred;
        }
    });
    for (menu, window) in visible {
        if refresh.changed.contains(&menu) {
            let _ = unsafe { RedrawWindow(Some(window), None, None, RDW_INVALIDATE | RDW_UPDATENOW) };
        }
    }
}

pub fn refresh_pending(owner: HWND) {
    if UPDATING.get() {
        return;
    }
    let Some((update, opened)) = LIVE_MENU.with(|slot| {
        let slot = slot.borrow();
        let live = slot.as_ref().filter(|live| live.owner == owner && live.deferred)?;
        Some((Rc::clone(&live.update), live.opened.clone()))
    }) else { return };
    let Some((_, ancestors)) = opened.split_last() else { return };
    let visible = open_windows(&opened, None);
    if let Some(Ok(refresh)) = update(None, ancestors) {
        redraw_menus(visible, refresh);
    }
}

unsafe extern "system" fn filter_menu_input(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == MSGF_MENU as i32
        && let Some(message) = unsafe { (lparam.0 as *const MSG).as_ref() }
        && !UPDATING.replace(true)
    {
        let handled = update_selection(message);
        UPDATING.set(false);
        if handled {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// The first display follows the mouse. A restored popup opens without a second fade and
/// uses WM_MENUCHAR's documented MNC_SELECT reply to follow its saved path.
pub fn track(menu: HMENU, owner: HWND, origin: POINT, bookmark: Option<Bookmark>, update: Rc<UpdateMenu>) -> (usize, Option<Bookmark>) {
    let restoring = bookmark.is_some();
    RESTORE.with(|slot| {
        slot.replace(bookmark.map(|bookmark| Restore {
            owner,
            next_menu: menu,
            parents: bookmark.parents.into(),
            command: bookmark.command,
        }));
    });
    let mut flags = TPM_RETURNCMD | TPM_LEFTBUTTON | TPM_BOTTOMALIGN;
    if restoring {
        flags |= TPM_NOANIMATION;
    }
    let hook = unsafe { SetWindowsHookExW(WH_MSGFILTER, Some(filter_menu_input), None, GetCurrentThreadId()) }.ok();
    if hook.is_some() {
        LIVE_MENU.replace(Some(LiveMenu { owner, update, opened: vec![menu], selection: None, reopen: None, deferred: false }));
    }
    let cmd = unsafe { TrackPopupMenu(menu, flags, origin.x, origin.y, None, owner, None) };
    CheckFade::take();
    let reopen = LIVE_MENU.take().and_then(|live| live.reopen);
    if let Some(hook) = hook {
        let _ = unsafe { UnhookWindowsHookEx(hook) };
    }
    RESTORE.with(|slot| {
        slot.replace(None);
    });
    (cmd.0 as usize, reopen)
}

pub fn popup_opened(owner: HWND, wparam: WPARAM) {
    let menu = HMENU(wparam.0 as *mut _);
    LIVE_MENU.with(|slot| {
        if let Some(live) = slot.borrow_mut().as_mut().filter(|live| live.owner == owner)
            && !live.opened.contains(&menu)
        {
            live.opened.push(menu);
        }
    });
    if RESTORE.with(|slot| slot.borrow().as_ref().is_some_and(|state| state.owner == owner && state.next_menu == menu)) {
        let _ = unsafe { PostMessageW(Some(owner), WM_CHAR, WPARAM(RESTORE_MENU_ROW), LPARAM(0)) };
    }
}

pub fn popup_closed(owner: HWND, wparam: WPARAM) {
    let menu = HMENU(wparam.0 as *mut _);
    LIVE_MENU.with(|slot| {
        if let Some(live) = slot.borrow_mut().as_mut().filter(|live| live.owner == owner) {
            live.opened.retain(|handle| *handle != menu);
            if live.deferred && !live.opened.is_empty() {
                let _ = unsafe { PostMessageW(Some(owner), WM_REFRESH_MENU, WPARAM(0), LPARAM(0)) };
            }
        }
    });
    if CHECK_FADE.get().is_some_and(|fade| fade.owner == owner && fade.item.menu == menu) {
        CheckFade::take();
    }
}

pub fn select_row(owner: HWND, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    if wparam.0 & 0xffff != RESTORE_MENU_ROW {
        return None;
    }
    let menu = HMENU(lparam.0 as *mut _);
    RESTORE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let state = slot.as_mut().filter(|state| state.owner == owner && state.next_menu == menu)?;
        if let Some(index) = state.parents.pop_front() {
            state.next_menu = unsafe { GetSubMenu(menu, index) };
            if state.next_menu == HMENU::default() {
                return Some(LRESULT(0));
            }
            let _ = unsafe { PostMessageW(Some(owner), WM_KEYDOWN, WPARAM(VK_RIGHT.0 as usize), LPARAM(1)) };
            return Some(LRESULT((index as isize) | (MNC_SELECT as isize) << 16));
        }
        state.next_menu = HMENU::default();
        let count = unsafe { GetMenuItemCount(Some(menu)) };
        let choice = (0..count).find(|&index| unsafe { GetMenuItemID(menu, index) } as usize == state.command);
        Some(LRESULT(choice.map_or(0, |index| (index as isize) | (MNC_SELECT as isize) << 16)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_the_parent_path_and_command_for_a_nested_setting() {
        unsafe {
            let root = CreatePopupMenu().unwrap();
            let device = CreatePopupMenu().unwrap();
            let choices = CreatePopupMenu().unwrap();
            let label = windows::core::w!("Item");
            AppendMenuW(root, MF_STRING, 1, label).unwrap();
            AppendMenuW(root, MF_POPUP, device.0 as usize, label).unwrap();
            AppendMenuW(device, MF_STRING, 2, label).unwrap();
            AppendMenuW(device, MF_POPUP, choices.0 as usize, label).unwrap();
            AppendMenuW(choices, MF_STRING, 3, label).unwrap();

            let bookmark = Bookmark::for_submenu(root, 3).unwrap();
            assert_eq!(bookmark.parents, [1, 1]);
            assert_eq!(bookmark.command, 3);
            assert!(Bookmark::for_submenu(root, 1).is_none());
            assert!(Bookmark::for_submenu(root, 999).is_none());
            DestroyMenu(root).unwrap();
        }
    }
}
