//! Windows notification-area minimization without hiding the native window.
//! Keep its normal minimized state so eframe can still pump the existing
//! transfer queue. Remove only the taskbar button using ITaskbarList.
#![cfg(windows)]

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::cell::Cell;
use std::ffi::c_void;
use std::rc::Rc;
use std::{mem, ptr};

type Handle = *mut c_void;
type SubclassProc = unsafe extern "system" fn(Handle, u32, usize, isize, usize, usize) -> isize;

const SUBCLASS_ID: usize = 0x454E52; // "ENR"
const ICON_ID: u32 = 1;
const WM_SIZE: u32 = 0x0005;
const WM_CLOSE: u32 = 0x0010;
const WM_NULL: u32 = 0;
const WM_NCDESTROY: u32 = 0x0082;
const WM_GETICON: u32 = 0x007F;
const WM_CONTEXTMENU: u32 = 0x007B;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const WM_RBUTTONUP: u32 = 0x0205;
const NIN_SELECT: u32 = 0x0400;
const NIN_KEYSELECT: u32 = 0x0401;
const NIM_ADD: u32 = 0;
const NIM_DELETE: u32 = 2;
const NIF_MESSAGE: u32 = 1;
const NIF_ICON: u32 = 2;
const NIF_TIP: u32 = 4;
const SW_RESTORE: i32 = 9;
const MENU_OPEN: usize = 1;
const MENU_EXIT: usize = 2;
const TPM_RETURNCMD: u32 = 0x0100;
const TPM_NONOTIFY: u32 = 0x0080;
const TPM_RIGHTBUTTON: u32 = 0x0002;

#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const fn taskbar_guid(data1: u32) -> Guid {
    Guid {
        data1, data2: 0xfd6d, data3: 0x11d0,
        data4: [0x95, 0x8a, 0, 0x60, 0x97, 0xc9, 0xa0, 0x90],
    }
}
const CLSID_TASKBAR_LIST: Guid = taskbar_guid(0x56fdf344);
const IID_ITASKBAR_LIST: Guid = taskbar_guid(0x56fdf342);

#[repr(C)]
struct NotifyIconData {
    size: u32,
    hwnd: Handle,
    id: u32,
    flags: u32,
    callback_message: u32,
    icon: Handle,
    tip: [u16; 128],
    state: u32,
    state_mask: u32,
    info: [u16; 256],
    timeout_or_version: u32,
    info_title: [u16; 64],
    info_flags: u32,
    guid: Guid,
    balloon_icon: Handle,
}

#[repr(C)]
struct Point { x: i32, y: i32 }

#[repr(C)]
struct TaskbarList {
    vtable: *const TaskbarVtable,
}

#[repr(C)]
struct TaskbarVtable {
    query_interface: unsafe extern "system" fn(*mut TaskbarList, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut TaskbarList) -> u32,
    release: unsafe extern "system" fn(*mut TaskbarList) -> u32,
    hr_init: unsafe extern "system" fn(*mut TaskbarList) -> i32,
    add_tab: unsafe extern "system" fn(*mut TaskbarList, Handle) -> i32,
    delete_tab: unsafe extern "system" fn(*mut TaskbarList, Handle) -> i32,
    // Remaining methods are not used.
}

#[link(name = "comctl32")]
extern "system" {
    fn SetWindowSubclass(hwnd: Handle, proc: SubclassProc, id: usize, data: usize) -> i32;
    fn RemoveWindowSubclass(hwnd: Handle, proc: SubclassProc, id: usize) -> i32;
    fn DefSubclassProc(hwnd: Handle, message: u32, wparam: usize, lparam: isize) -> isize;
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(message: u32, data: *mut NotifyIconData) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
    fn CoUninitialize();
    fn CoCreateInstance(clsid: *const Guid, outer: *mut c_void, clsctx: u32,
        iid: *const Guid, object: *mut *mut c_void) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn RegisterWindowMessageW(name: *const u16) -> u32;
    fn IsIconic(hwnd: Handle) -> i32;
    fn ShowWindow(hwnd: Handle, command: i32) -> i32;
    fn SetForegroundWindow(hwnd: Handle) -> i32;
    fn SendMessageW(hwnd: Handle, message: u32, wparam: usize, lparam: isize) -> isize;
    fn PostMessageW(hwnd: Handle, message: u32, wparam: usize, lparam: isize) -> i32;
    fn LoadIconW(instance: Handle, name: *const u16) -> Handle;
    fn GetCursorPos(point: *mut Point) -> i32;
    fn CreatePopupMenu() -> Handle;
    fn AppendMenuW(menu: Handle, flags: u32, id: usize, text: *const u16) -> i32;
    fn TrackPopupMenu(menu: Handle, flags: u32, x: i32, y: i32, reserved: i32,
        hwnd: Handle, rect: *const c_void) -> i32;
    fn DestroyMenu(menu: Handle) -> i32;
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn registered_message(name: &str) -> u32 {
    unsafe { RegisterWindowMessageW(wide(name).as_ptr()) }
}

// ITaskbarList only changes the shell's taskbar registration. It does not
// hide, destroy or reparent the application's minimized HWND.
fn taskbar_tab(hwnd: Handle, add: bool) -> bool {
    unsafe {
        // UI thread may already use COM (e.g. the file dialog). Balance
        // successful initialization, including S_FALSE, but not changed mode.
        let initialized = CoInitializeEx(ptr::null_mut(), 2);
        if initialized < 0 && initialized != 0x80010106u32 as i32 { return false; }
        let mut object: *mut c_void = ptr::null_mut();
        let hr = CoCreateInstance(&CLSID_TASKBAR_LIST, ptr::null_mut(), 1, &IID_ITASKBAR_LIST, &mut object);
        let mut success = false;
        if hr >= 0 && !object.is_null() {
            let taskbar = object.cast::<TaskbarList>();
            let vtable = &*(*taskbar).vtable;
            if (vtable.hr_init)(taskbar) >= 0 {
                success = if add {
                    (vtable.add_tab)(taskbar, hwnd) >= 0
                } else {
                    (vtable.delete_tab)(taskbar, hwnd) >= 0
                };
            }
            (vtable.release)(taskbar);
        }
        if initialized >= 0 { CoUninitialize(); }
        success
    }
}

struct TrayState {
    hwnd: Handle,
    callback: u32,
    taskbar_created: u32,
    button_created: u32,
    enabled: Cell<bool>,
    attached: Cell<bool>,
    icon_present: Cell<bool>,
    tab_removed: Cell<bool>,
    transition: Cell<bool>,
}

impl TrayState {
    fn icon_data(&self) -> NotifyIconData {
        // All unused fields are zero: the SDK struct uses a discriminated
        // union for timeout/version, represented here as a single u32.
        let mut data: NotifyIconData = unsafe { mem::zeroed() };
        data.size = mem::size_of::<NotifyIconData>() as u32;
        data.hwnd = self.hwnd;
        data.id = ICON_ID;
        data
    }

    fn add_icon(&self) -> bool {
        if self.icon_present.get() { return true; }
        let mut data = self.icon_data();
        data.flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.callback_message = self.callback;
        data.icon = unsafe {
            // Borrow the application's small icon if available. The system
            // fallback is shared; neither handle is owned by this object.
            let icon = SendMessageW(self.hwnd, WM_GETICON, 2, 0) as Handle;
            if icon.is_null() {
                LoadIconW(ptr::null_mut(), 32512usize as *const u16)
            } else { icon }
        };
        if data.icon.is_null() { return false; }
        let tip = wide("Enricher - click to restore");
        data.tip[..tip.len()].copy_from_slice(&tip);
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &mut data) != 0 };
        self.icon_present.set(added);
        added
    }

    fn remove_icon(&self) {
        if !self.icon_present.get() { return; }
        let mut data = self.icon_data();
        if unsafe { Shell_NotifyIconW(NIM_DELETE, &mut data) != 0 } {
            self.icon_present.set(false);
        }
    }

    fn parked(&self) -> bool {
        self.tab_removed.get() && self.icon_present.get()
    }

    fn park(&self) {
        if !self.enabled.get() || !self.attached.get() || self.parked() || self.transition.replace(true) { return; }
        // Never remove the normal recovery route before the tray icon exists.
        if self.add_icon() && self.attached.get() {
            if taskbar_tab(self.hwnd, false) {
                self.tab_removed.set(true);
            } else if !self.tab_removed.get() {
                self.remove_icon();
            }
        }
        self.transition.set(false);
        // Shell/COM calls can dispatch messages. If the user restored the
        // window during registration, don't leave its taskbar entry removed.
        if self.attached.get() && self.tab_removed.get() && unsafe { IsIconic(self.hwnd) == 0 } {
            self.unpark();
        }
    }

    fn unpark(&self) {
        if self.transition.replace(true) { return; }
        if self.tab_removed.get() && taskbar_tab(self.hwnd, true) {
            self.tab_removed.set(false);
        }
        // Keep the notification icon as a backup if adding the tab failed.
        if !self.tab_removed.get() { self.remove_icon(); }
        self.transition.set(false);
    }

    fn restore(&self) {
        if !self.attached.get() { return; }
        self.unpark();
        if !self.attached.get() { return; }
        // Restore the actual native window even if eframe hasn't painted
        // recently. This also handles a restore after an Explorer restart.
        unsafe {
            ShowWindow(self.hwnd, SW_RESTORE);
            SetForegroundWindow(self.hwnd);
        }
    }

    fn shell_restarted(&self) {
        self.icon_present.set(false); // Explorer lost our previous icon.
        if !self.tab_removed.get() || !self.attached.get() { return; }
        if self.transition.get() { return; }
        if self.enabled.get() && unsafe { IsIconic(self.hwnd) != 0 } {
            self.transition.set(true);
            let recovered = self.add_icon() && self.attached.get() && taskbar_tab(self.hwnd, false);
            self.transition.set(false);
            if recovered && unsafe { IsIconic(self.hwnd) != 0 } { return; }
        }
        // If recovery fails, explicitly try to re-register the taskbar tab
        // and restore the window; do not rely on Explorer to recreate it.
        self.restore();
    }

    fn context_menu(&self) {
        unsafe {
            let mut point = Point { x: 0, y: 0 };
            if GetCursorPos(&mut point) == 0 { return; }
            let menu = CreatePopupMenu();
            if menu.is_null() { return; }
            AppendMenuW(menu, 0, MENU_OPEN, wide("Open Enricher").as_ptr());
            AppendMenuW(menu, 0, MENU_EXIT, wide("Exit").as_ptr());
            SetForegroundWindow(self.hwnd);
            let result = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                point.x, point.y, 0, self.hwnd, ptr::null());
            DestroyMenu(menu);
            // Recommended shell menu cleanup; without this, a subsequent
            // notification-area menu may fail to dismiss correctly.
            PostMessageW(self.hwnd, WM_NULL, 0, 0);
            match result as usize {
                MENU_OPEN => self.restore(),
                MENU_EXIT => {
                    self.restore();
                    // Use the ordinary close path, including the busy-job
                    // protection. Never terminate TDL or the process here.
                    PostMessageW(self.hwnd, WM_CLOSE, 0, 0);
                }
                _ => {}
            }
        }
    }
}

unsafe extern "system" fn subclass(hwnd: Handle, message: u32, wparam: usize, lparam: isize,
    _id: usize, data: usize) -> isize
{
    // All callbacks and the owning App run on the window's UI thread. Cell
    // permits re-entrant native messages without aliasing &mut references.
    // Hold a strong reference across calls that may dispatch nested Windows
    // messages, including destruction. The subclass owns another reference.
    let raw = data as *const TrayState;
    Rc::increment_strong_count(raw);
    let state = Rc::from_raw(raw);
    if message == WM_NCDESTROY {
        state.attached.set(false);
        state.enabled.set(false);
        state.remove_icon();
        if RemoveWindowSubclass(hwnd, subclass, SUBCLASS_ID) != 0 {
            // Release the subclass-owned reference, not this invocation's.
            Rc::decrement_strong_count(raw);
        }
        return DefSubclassProc(hwnd, message, wparam, lparam);
    }
    if message == state.callback && wparam == ICON_ID as usize {
        match lparam as u32 {
            WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT | NIN_KEYSELECT => state.restore(),
            WM_RBUTTONUP | WM_CONTEXTMENU => state.context_menu(),
            _ => {}
        }
        return 0;
    }
    if message == state.taskbar_created {
        state.shell_restarted();
    }
    if message == state.button_created && state.parked() && IsIconic(hwnd) != 0
        && !state.transition.replace(true)
    {
        // Explorer can recreate the taskbar button asynchronously.
        let removed = taskbar_tab(hwnd, false);
        state.transition.set(false);
        if !removed || IsIconic(hwnd) == 0 { state.restore(); }
    }
    let result = DefSubclassProc(hwnd, message, wparam, lparam);
    if message == WM_SIZE && state.attached.get() {
        if IsIconic(hwnd) != 0 {
            state.park();
        } else if state.tab_removed.get() {
            state.unpark();
        }
    }
    result
}

pub struct Tray {
    state: Rc<TrayState>,
}

impl Tray {
    pub fn new(cc: &eframe::CreationContext<'_>, enabled: bool) -> Option<Self> {
        let handle = cc.window_handle().ok()?;
        let RawWindowHandle::Win32(win32) = handle.as_raw() else { return None; };
        let hwnd = win32.hwnd.get() as Handle;
        let callback = registered_message("Enricher.NotificationArea.Callback.v1");
        let taskbar_created = registered_message("TaskbarCreated");
        let button_created = registered_message("TaskbarButtonCreated");
        if callback == 0 || taskbar_created == 0 || button_created == 0 { return None; }
        let state = Rc::new(TrayState {
            hwnd, callback, taskbar_created, button_created,
            enabled: Cell::new(enabled), attached: Cell::new(false),
            icon_present: Cell::new(false), tab_removed: Cell::new(false),
            transition: Cell::new(false),
        });
        let raw = Rc::into_raw(Rc::clone(&state));
        if unsafe { SetWindowSubclass(hwnd, subclass, SUBCLASS_ID, raw as usize) == 0 } {
            unsafe { Rc::decrement_strong_count(raw); }
            return None;
        }
        state.attached.set(true);
        Some(Self { state })
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.state.enabled.set(enabled);
        if !enabled {
            if self.state.tab_removed.get() { self.state.restore(); }
            else { self.state.remove_icon(); }
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        let state = &self.state;
        state.enabled.set(false);
        state.remove_icon();
        if state.attached.get() && unsafe { RemoveWindowSubclass(state.hwnd, subclass, SUBCLASS_ID) != 0 } {
            state.attached.set(false);
            // Release the reference created by into_raw on attachment.
            unsafe { Rc::decrement_strong_count(Rc::as_ptr(state)); }
        }
        // On failed detach, the subclass still owns its reference until
        // WM_NCDESTROY; a failed teardown must never leave a dangling pointer.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_structures_match_windows_x64_abi() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(mem::size_of::<Guid>(), 16);
            assert_eq!(mem::size_of::<NotifyIconData>(), 976);
            assert_eq!(mem::size_of::<TaskbarVtable>(), 48);
        }
    }
}
