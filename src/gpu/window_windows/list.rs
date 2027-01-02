//! The list of devices (src/devices.rs), which zeroemu shows when it is opened from
//! Explorer with nothing to do: make a device from an installed system image, start one,
//! and edit, wipe or delete one, as zeroemu.app's does (window_macos/list.rs). Each
//! device runs in a zeroemu of its own (app::start_device), so the list stays, and can
//! start several. form.rs is the form (New Device, Edit).

mod form;

use super::super::form::*;
use super::dialog::{SS_CENTER, SS_ENDELLIPSIS, SS_RIGHT};
use super::*;
use crate::devices::{self, Device, Store};
use crate::sdk::{self, Image, Support};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus, VK_CONTROL};

pub(super) const CLASS: &str = "zeroemu-list";

/// Its controls. Those from NEW on are a row's menu's items too.
const VIEW: i32 = 10;
const EMPTY: i32 = 11;
const NEW: i32 = 20;
const START: i32 = 21; // and Show, for one that runs
const EDIT: i32 = 22;
const WIPE: i32 = 23;
const FILES: i32 = 24;
const DELETE: i32 = 25;

struct List {
    win: HWND,
    view: HWND,
    store: Store,
    images: Vec<Image>,
    /// Whether each image can boot, worked out the first time the form wants it: that
    /// reads every image's partitions.
    supports: Option<Vec<Support>>,
    devices: Vec<Device>,
    running: Vec<Option<Option<u32>>>,
}

thread_local! {
    static LIST: RefCell<Option<List>> = const { RefCell::new(None) };
    /// The list is done with.
    static OVER: Cell<bool> = const { Cell::new(false) };
    /// The list is being filled: what its controls say of it isn't the user's doing.
    static FILLING: Cell<bool> = const { Cell::new(false) };
}

/// `f` with the list, if there is one. It must send its controls nothing that they answer
/// by asking for the list.
fn with_list<T>(f: impl FnOnce(&mut List) -> T) -> Option<T> {
    LIST.with_borrow_mut(|l| l.as_mut().map(f))
}

/// The list's window until it is closed. When another zeroemu shows the list already, this
/// brings that forward instead: one list at a time (app::hold_list).
pub fn show() {
    let lock = match crate::app::hold_list() {
        Ok(lock) => lock,
        Err(crate::app::NoList::Shown(pid)) => return pid.into_iter().for_each(crate::gpu::activate_device_list),
        Err(crate::app::NoList::Failed(why)) => {
            eprintln!("zeroemu can't keep devices: {why}");
            return crate::gpu::alert_failure("zeroemu can't keep devices", &why, None);
        }
    };
    let Some(store) = Store::open() else { return };
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let Some(win) = open_with(store) else { return };
    dialog::show(win);
    if !background() {
        unsafe { SetForegroundWindow(win) };
    }
    // Nothing to start, or opened by a device's New Device: the form at once.
    let new = crate::app::new_asked();
    if !background() && (new || with_list(|l| l.devices.is_empty()) == Some(true)) {
        unsafe { PostMessageW(win, WM_COMMAND, NEW as usize, 0) };
    }
    let mut updates = crate::updates::Updates::new(lock);
    while !OVER.get() {
        use crate::updates::Outcome;
        if !form::is_open() {
            match updates.poll(|version| ask_update(win, version)) {
                Ok(Outcome::Restart) => break,
                Ok(Outcome::Waiting) => say(win, "A device is running", "Close your devices. The update will install the next time zeroemu opens."),
                Ok(Outcome::Continue) => {}
                Err(e) => say(win, "Could not update zeroemu", &e.to_string()),
            }
        }
        pump(Duration::from_millis(250));
        // Chosen in a device's menu. Not seen while a message is up, which runs its own
        // loop: the form comes after it. An open form is what comes forward.
        if !OVER.get() && crate::app::new_asked() && !background() && !form::is_open() {
            act(win, NEW);
        }
    }
    unsafe { DestroyWindow(win) };
    LIST.set(None);
    updates.list_closed();
}

fn ask_update(owner: HWND, version: &str) -> Option<bool> {
    thread_local! {
        static ANSWER: Cell<Option<bool>> = const { Cell::new(None) };
    }
    unsafe extern "system" fn handle(win: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe {
            match msg {
                WM_COMMAND if matches!((wp & 0xffff) as i32, IDOK | IDCANCEL) => {
                    ANSWER.set(Some((wp & 0xffff) as i32 == IDOK));
                    DestroyWindow(win);
                }
                WM_CLOSE => { DestroyWindow(win); }
                WM_DESTROY => dialog::gone(win),
                _ => return DefWindowProcW(win, msg, wp, lp),
            }
            0
        }
    }
    let title = format!("Install zeroemu {version}?");
    let win = dialog::window("zeroemu-update", &title, WS_POPUP | WS_CAPTION | WS_SYSMENU, (390, 134), owner, Some(handle), |k| {
        k.label(crate::updates::PROMPT, -1, (16, 16, 358, 66));
        k.add("BUTTON", "Update Now", WS_TABSTOP | BS_DEFPUSHBUTTON as u32, IDOK, (164, 90, 110, 28));
        k.add("BUTTON", "Later", WS_TABSTOP, IDCANCEL, (282, 90, 92, 28));
    })?;
    ANSWER.set(None);
    unsafe {
        EnableWindow(owner, 0);
        dialog::show(win);
        SetFocus(GetDlgItem(win, IDOK));
        while IsWindow(win) != 0 && !OVER.get() {
            pump(Duration::from_millis(100));
        }
        EnableWindow(owner, 1);
        SetForegroundWindow(owner);
    }
    ANSWER.take()
}

fn open_with(store: Store) -> Option<HWND> {
    OVER.set(false);
    unsafe {
        InitCommonControlsEx(&INITCOMMONCONTROLSEX { dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES });
    }
    let win = dialog::window(CLASS, "zeroemu", WS_OVERLAPPEDWINDOW & !WS_MAXIMIZEBOX | WS_CLIPCHILDREN, (690, 400), null_mut(), Some(on_message), |k| {
        let buttons = [(NEW, "New Device…"), (START, "Start"), (EDIT, "Edit…"), (WIPE, "Wipe Data…"), (FILES, "Show Files"), (DELETE, "Delete…")];
        for (i, (id, title)) in buttons.into_iter().enumerate() {
            let look = if id == START { BS_DEFPUSHBUTTON } else { BS_PUSHBUTTON } as u32;
            k.add("BUTTON", title, WS_TABSTOP | look, id, (12 + 112 * i as i32, 12, 106, 30));
        }
        // Clipped: what it says when empty is over it.
        let style = WS_TABSTOP | WS_BORDER | WS_CLIPSIBLINGS | LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS | LVS_NOSORTHEADER;
        let view = k.add("SysListView32", "", style, VIEW, (12, 54, 666, 334));
        unsafe {
            SetWindowTheme(view, wide("Explorer").as_ptr(), null());
            let look = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
            SendMessageW(view, LVM_SETEXTENDEDLISTVIEWSTYLE, look as usize, look as isize);
            for (i, (title, w)) in [("Device", 260), ("System image", 290), ("", 90)].into_iter().enumerate() {
                let mut title = wide(title);
                let c = LVCOLUMNW { mask: LVCF_TEXT | LVCF_WIDTH, cx: k.px(w), pszText: title.as_mut_ptr(), ..Default::default() };
                SendMessageW(view, LVM_INSERTCOLUMNW, i, &raw const c as LPARAM);
            }
        }
        k.add("STATIC", "No devices yet.\n\nNew Device makes one from a system image of your Android SDK.", SS_CENTER, EMPTY, (60, 190, 570, 80));
    })?;
    let view = unsafe { GetDlgItem(win, VIEW) };
    LIST.set(Some(List { win, view, store, images: Vec::new(), supports: None, devices: Vec::new(), running: Vec::new() }));
    refresh(None);
    arrange(win);
    // Running devices change in other zeroemus: looked at every two seconds.
    unsafe {
        SetTimer(win, 1, 2000, None);
        if !background() {
            SetFocus(view);
        }
    }
    Some(win)
}

/// The list takes the room that the window has.
fn arrange(win: HWND) {
    let (mut r, k) = (RECT::default(), unit(win));
    let px = |v: i32| (v as f64 * k).round() as i32;
    unsafe {
        GetClientRect(win, &mut r);
        let (w, h) = ((r.right - px(24)).max(1), (r.bottom - px(66)).max(1));
        SetWindowPos(GetDlgItem(win, VIEW), null_mut(), px(12), px(54), w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        SetWindowPos(GetDlgItem(win, EMPTY), HWND_TOP, px(24), px(54) + h / 3, w - px(24), px(80).min(h / 2), SWP_NOACTIVATE);
    }
}

/// The row that is selected.
fn selected() -> Option<usize> {
    let view = with_list(|l| l.view)?;
    usize::try_from(unsafe { SendMessageW(view, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize) }).ok()
}

/// Reads the devices again and shows them, keeping `select` (an id) or the selected
/// device selected.
fn refresh(select: Option<&str>) {
    let row = selected();
    let images = installed_images();
    let Some((win, view, rows, row)) = with_list(|l| {
        let keep = select.map(str::to_string).or_else(|| Some(l.devices.get(row?)?.id.clone()));
        if images.iter().map(Image::package).ne(l.images.iter().map(Image::package)) {
            l.supports = None;
        }
        l.images = images;
        // What a terminal boot saved since, as a device too.
        l.store.adopt(&l.images, |i| crate::default_data_image(&i.system_img()));
        l.devices = l.store.list();
        l.running = l.devices.iter().map(Device::running).collect();
        settle(l);
        let row = keep.and_then(|id| l.devices.iter().position(|d| d.id == id)).unwrap_or(0);
        let state = |d: &Device, running: bool| if running { "Running" } else if crate::app::starting().has(&d.id) { "Starting…" } else { "" };
        let rows: Vec<[String; 3]> = l.devices.iter().zip(&l.running).map(|(d, r)| [d.name.clone(), d.image_shown(&l.images), state(d, r.is_some()).into()]).collect();
        (l.win, l.view, rows, row)
    }) else {
        return;
    };
    FILLING.set(true);
    unsafe {
        SendMessageW(view, WM_SETREDRAW, 0, 0);
        SendMessageW(view, LVM_DELETEALLITEMS, 0, 0);
        for (i, texts) in rows.iter().enumerate() {
            for (n, text) in texts.iter().enumerate() {
                let mut text = wide(text);
                let item = LVITEMW { mask: LVIF_TEXT, iItem: i as i32, iSubItem: n as i32, pszText: text.as_mut_ptr(), ..Default::default() };
                SendMessageW(view, if n == 0 { LVM_INSERTITEMW } else { LVM_SETITEMW }, 0, &raw const item as LPARAM);
            }
        }
        let on = LVITEMW { state: LVIS_SELECTED | LVIS_FOCUSED, stateMask: LVIS_SELECTED | LVIS_FOCUSED, ..Default::default() };
        SendMessageW(view, LVM_SETITEMSTATE, row, &raw const on as LPARAM);
        SendMessageW(view, LVM_ENSUREVISIBLE, row, 0);
        SendMessageW(view, WM_SETREDRAW, 1, 0);
        ShowWindow(GetDlgItem(win, EMPTY), if rows.is_empty() { SW_SHOWNA } else { SW_HIDE });
    }
    FILLING.set(false);
    set_buttons();
}

/// Forgets the devices that were starting and run now, or failed to. Whether any was.
fn settle(l: &mut List) -> bool {
    let List { devices, running, .. } = l;
    crate::app::starting().settle(|id| devices.iter().zip(running.iter()).any(|(d, r)| d.id == id && r.is_some()))
}

/// The device in `row`, and its process id if it is running in some zeroemu.
fn device_at(row: usize) -> Option<(Device, Option<Option<u32>>)> {
    with_list(|l| Some((l.devices.get(row)?.clone(), l.running.get(row).copied().flatten()))).flatten()
}

/// Whether what `id` does can be done with a device, or with none selected.
fn can(id: i32, device: Option<&(Device, Option<Option<u32>>)>) -> bool {
    let starting = || device.is_some_and(|(d, _)| crate::app::starting().has(&d.id));
    match id {
        NEW => true,
        START => device.is_some() && !starting(),
        WIPE | DELETE => device.is_some_and(|(_, running)| running.is_none()) && !starting(),
        _ => device.is_some(),
    }
}

/// The buttons offer what can be done with the selected device.
fn set_buttons() {
    let now = selected().and_then(device_at);
    let Some(win) = with_list(|l| l.win) else { return };
    dialog::set_text(win, START, if now.as_ref().is_some_and(|(_, r)| r.is_some()) { "Show" } else { "Start" });
    for id in START..=DELETE {
        unsafe { EnableWindow(GetDlgItem(win, id), can(id, now.as_ref()) as i32) };
    }
}

/// The row's menu, for a right click.
fn row_menu(win: HWND) {
    let Some(now) = selected().and_then(device_at) else { return };
    let (device, running) = &now;
    let m = menu::Menu::new();
    let items = [(START, if running.is_some() { "Show" } else { "Start" }), (EDIT, "Edit…"), (WIPE, "Wipe Data…"), (FILES, "Show Files"), (DELETE, "Delete…")];
    for (id, title) in items {
        if id == EDIT || id == DELETE {
            m.line();
        }
        m.add(id as i64, title, false, can(id, Some(&now)));
    }
    let mut p = POINT::default();
    let id = unsafe {
        GetCursorPos(&mut p);
        let id = TrackPopupMenuEx(m.0, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, win, null());
        DestroyMenu(m.0);
        id
    };
    // The list may have changed meanwhile: only for the device that the menu was of.
    if id != 0 && selected().and_then(device_at).is_some_and(|(d, _)| d.id == device.id) {
        act(win, id);
    }
}

/// Does what a button or a row's menu item is for.
fn act(win: HWND, id: i32) {
    if form::is_open() {
        return;
    }
    if id == NEW {
        return new_device(win);
    }
    let Some((d, running)) = selected().and_then(device_at) else { return };
    // It may have started or stopped since the list last looked.
    let running = if id == START { running.or_else(|| d.running()) } else { running };
    let now = (d, running);
    if !can(id, Some(&now)) {
        return;
    }
    let (d, running) = now;
    match id {
        START => start(win, d, running),
        EDIT => form::edit(win, d, running.is_some()),
        WIPE => {
            let text = "Its apps, accounts, settings and files are deleted, and it starts as new. This can't be undone.";
            if sure(win, &format!("Wipe the data of “{}”?", d.name), text)
                && let Some(Err(e)) = with_list(|l| l.store.wipe(&d))
            {
                say(win, "The data wasn't wiped", &e);
            }
            refresh(None);
        }
        FILES => show_files(&d),
        DELETE => {
            let text = "The device and its apps, accounts, settings and files are deleted. This can't be undone.";
            if sure(win, &format!("Delete “{}”?", d.name), text)
                && let Some(Err(e)) = with_list(|l| l.store.delete(&d))
            {
                say(win, "The device wasn't deleted", &e);
            }
            refresh(None);
        }
        _ => {}
    }
}

/// Starts the device, or brings forward the zeroemu running it.
fn start(win: HWND, d: Device, running: Option<Option<u32>>) {
    if let Some(pid) = running {
        return pid.into_iter().for_each(|pid| activate(pid, "zeroemu"));
    }
    let installed = || with_list(|l| d.image(&l.images).is_some()) == Some(true);
    if !installed() {
        refresh(None); // it may be by now
    }
    if !installed() {
        let title = format!("{}'s system image isn't installed", d.name);
        return match sdk::find() {
            Some(s) => {
                let fix = s.sdkmanager(&d.package);
                offer(win, &title, &format!("{}\n\nInstall it with:\n{fix}", d.package), &fix);
            }
            None => say(win, &title, &d.package),
        };
    }
    match crate::app::start_device(&d.id) {
        Ok(()) => refresh(Some(&d.id)),
        Err(e) => say(win, &format!("{} didn't start", d.name), &e),
    }
}

/// Its /data in Explorer, or its folder before its first start.
fn show_files(d: &Device) {
    if !d.data.exists() {
        return visit(&d.data.parent().unwrap_or(&d.data).to_string_lossy());
    }
    use std::os::windows::process::CommandExt;
    // Explorer reads this its own way: std's quotes would be around all of it.
    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", d.data.display())).spawn();
}

fn new_device(win: HWND) {
    refresh(None);
    let have = with_list(|l| {
        l.supports = None;
        !l.images.is_empty()
    });
    if have == Some(true) {
        return form::make(win);
    }
    match sdk::require() {
        Err(p) => say(win, "There's no Android SDK", &p.to_string()),
        Ok(s) => {
            let command = s.sdkmanager(&sdk::tested_package());
            offer(win, "No system images are installed", &format!("Install the one zeroemu is tested with, then make a device again:\n\n{command}"), &command);
        }
    }
}

/// Whether each of the list's images can boot.
fn supports() -> Vec<Support> {
    with_list(|l| l.supports.get_or_insert_with(|| l.images.iter().map(sdk::classify).collect()).clone()).unwrap_or_default()
}

#[cfg(test)]
thread_local! {
    /// What tests were told, and what they answer.
    static SAID: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn message(win: HWND, title: &str, text: &str, how: u32) -> i32 {
    #[cfg(test)]
    {
        let _ = (win, how);
        SAID.with_borrow_mut(|s| s.push(format!("{title}: {text}")));
        IDYES
    }
    #[cfg(not(test))]
    {
        let (caption, text) = (wide("zeroemu"), wide(&format!("{title}\n\n{text}")));
        unsafe { MessageBoxW(win, text.as_ptr(), caption.as_ptr(), how) }
    }
}

fn say(win: HWND, title: &str, text: &str) {
    message(win, title, text, MB_OK | MB_ICONWARNING);
}

/// Asks before something that can't be undone; No is what Enter answers.
fn sure(win: HWND, title: &str, text: &str) -> bool {
    message(win, title, text, MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2) == IDYES
}

/// Says to run a command, and copies it if asked to.
fn offer(win: HWND, title: &str, text: &str, command: &str) {
    if message(win, title, &format!("{text}\n\nCopy the command, to paste in Command Prompt?"), MB_YESNO | MB_ICONINFORMATION) == IDYES {
        copy(win, command);
    }
}

fn copy(win: HWND, text: &str) {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    if cfg!(test) {
        return;
    }
    let text = wide(text);
    unsafe {
        if OpenClipboard(win) == 0 {
            return;
        }
        EmptyClipboard();
        let to = GlobalAlloc(GMEM_MOVEABLE, text.len() * 2);
        let at = GlobalLock(to);
        if !at.is_null() {
            at.cast::<u16>().copy_from_nonoverlapping(text.as_ptr(), text.len());
            GlobalUnlock(to);
            SetClipboardData(13, to); // CF_UNICODETEXT; it is the clipboard's now
        }
        CloseClipboard();
    }
}

unsafe extern "system" fn on_message(win: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match message {
            WM_COMMAND => match (wp & 0xffff) as i32 {
                IDOK => act(win, START), // Enter
                id @ NEW..=DELETE => act(win, id),
                _ => {}
            },
            WM_NOTIFY if (*(lp as *const NMHDR)).idFrom == VIEW as usize && !FILLING.get() => match (*(lp as *const NMHDR)).code {
                LVN_ITEMCHANGED => set_buttons(),
                NM_DBLCLK => act(win, START),
                NM_RCLICK => row_menu(win),
                LVN_KEYDOWN => {
                    let key = (*(lp as *const NMLVKEYDOWN)).wVKey;
                    if key == b'N' as u16 && GetKeyState(VK_CONTROL as i32) < 0 {
                        act(win, NEW);
                    }
                }
                _ => {}
            },
            // Devices that started or stopped, or that another zeroemu made.
            WM_TIMER => {
                let changed = with_list(|l| {
                    let now = l.store.list();
                    now.iter().map(Device::running).collect::<Vec<_>>() != l.running || now != l.devices || settle(l)
                });
                if changed == Some(true) {
                    refresh(None);
                }
            }
            WM_ACTIVATE if wp & 0xffff != WA_INACTIVE as usize => {
                let r = DefWindowProcW(win, message, wp, lp);
                refresh(None); // an image may have been installed
                if let Some(view) = with_list(|l| l.view) {
                    SetFocus(view);
                }
                return r;
            }
            WM_SIZE => arrange(win),
            WM_GETMINMAXINFO => {
                let k = unit(win);
                (*(lp as *mut MINMAXINFO)).ptMinTrackSize = POINT { x: (706.0 * k) as i32, y: (260.0 * k) as i32 };
            }
            // Closing the list quits: devices run in zeroemus of their own.
            WM_CLOSE => OVER.set(true),
            WM_DESTROY => dialog::gone(win),
            _ => return DefWindowProcW(win, message, wp, lp),
        }
        0
    }
}

/// ZEROEMU_LIST_SNAPSHOT=<dir>: draws the list and its forms into list.png and so on
/// there, without showing them, for looking at their layout.
pub fn snapshot(dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let win = open_with(Store::open().ok_or("LOCALAPPDATA isn't set")?).ok_or("no window")?;
    let draw = |win: HWND, name: &str| draw::window(win).and_then(|(w, h, px)| write_png(&dir.join(name), w, h, &px).ok()).ok_or(format!("{name} wasn't drawn"));
    draw(win, "list.png")?;
    form::make(win);
    for (more, name) in [(false, "new-device.png"), (true, "new-device-advanced.png")] {
        if let Some(form) = form::shown(more) {
            draw(form, name)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(i: usize) -> Vec<String> {
        let view = with_list(|l| l.view).unwrap();
        (0..3)
            .map(|n| {
                let mut text = [0u16; 200];
                let item = LVITEMW { iSubItem: n, pszText: text.as_mut_ptr(), cchTextMax: 200, ..Default::default() };
                let n = unsafe { SendMessageW(view, LVM_GETITEMTEXTW, i, &raw const item as LPARAM) } as usize;
                String::from_utf16_lossy(&text[..n])
            })
            .collect()
    }

    #[test]
    fn devices_are_listed_started_and_deleted() {
        let dir = std::env::temp_dir().join(format!("zeroemu-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // A version no SDK has: one installed here would start rather than be missed.
        let img = dir.join("sdk/system-images/android-0/google_apis_playstore").join(sdk::host_abi());
        std::fs::create_dir_all(&img).unwrap();
        std::fs::write(img.join("build.prop"), "ro.build.version.release=16\n").unwrap();
        let img = Image::from_dir(&img);
        let store = Store::at(&dir.join("devices"));
        let b = store.create("B", &img).unwrap();
        store.create("A", &img).unwrap();

        let win = open_with(Store::at(&dir.join("devices"))).unwrap();
        assert_eq!((row(0)[0].as_str(), row(1)[0].as_str(), row(0)[2].as_str()), ("A", "B", ""));
        let enabled = |id| unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(GetDlgItem(win, id)) } != 0;
        assert!(selected() == Some(0) && enabled(START) && enabled(DELETE));

        // One that runs is shown, not started, and isn't deleted.
        let held = devices::lock_file(std::path::Path::new(&format!("{}.lock", b.data.display()))).unwrap().unwrap();
        refresh(Some(&b.id));
        assert_eq!((row(1)[2].as_str(), dialog::text(win, START).as_str(), enabled(DELETE), enabled(EDIT)), ("Running", "Show", false, true));
        drop(held);
        unsafe { SendMessageW(win, WM_TIMER, 1, 0) };
        assert_eq!((row(1)[2].as_str(), selected(), enabled(DELETE)), ("", Some(1), true));

        // Its image isn't installed: it says so. With it, the device starts, once, and the
        // list stays. It can't be deleted from then on.
        act(win, START);
        assert!(SAID.take()[0].contains("isn't installed"));
        with_list(|l| l.images = vec![img.clone()]);
        act(win, START);
        assert_eq!((row(1)[2].as_str(), enabled(START), enabled(DELETE), OVER.get()), ("Starting…", false, false, false));
        let held = devices::lock_file(std::path::Path::new(&format!("{}.lock", b.data.display()))).unwrap().unwrap();
        unsafe { SendMessageW(win, WM_TIMER, 1, 0) };
        assert_eq!((row(1)[2].as_str(), enabled(START), enabled(DELETE)), ("Running", true, false));
        drop(held);
        unsafe { SendMessageW(win, WM_TIMER, 1, 0) };
        assert_eq!((row(1)[2].as_str(), enabled(START), enabled(DELETE)), ("", true, true));

        // Edited: its name and settings, in the form.
        act(win, EDIT);
        form::tests::edit_as("Bee", &b);
        assert_eq!(row(1)[0], "Bee");
        let now = store.find("Bee").unwrap();
        assert_eq!((now.settings.ram_mb, now.settings.network, now.id == b.id), (Some(2048), Some(false), true));

        act(win, DELETE);
        assert!(SAID.take()[0].starts_with("Delete “Bee”?"));
        assert_eq!((store.list().len(), row(0)[0].as_str()), (1, "A"));

        form::tests::makes_a_device(win, &img, &store);
        unsafe { DestroyWindow(win) };
        LIST.set(None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
