//! The Win32 window: a bar with the device's name and buttons, and under it the phone,
//! with its screen in it, each scanout read back from the renderer and scaled to fit. The
//! renderer can't draw into it, as on macOS: the Windows build doesn't export what that
//! takes. It turns the mouse and keyboard into the device's touchscreen and keys.
//!
//! Windows has no menu bar at the top of the screen, and the window has no room for one:
//! what the Mac has there is in a menu that the bar's first button opens (menu.rs). The
//! window is the shape of what it shows, so it has no frame of Windows' own (draw.rs), and
//! can't be maximized, but it can fill the screen (`set_full`). skin.rs says where
//! everything in it is. list.rs is the list of devices, which shows before there is one.
//!
//! All but what is said to be called from any thread is the UI thread's, which opened
//! the window.

mod buttons;
mod dialog;
mod draw;
pub mod list;
mod menu;

use super::controls::{self, Action};
use super::frames::{self, MacScreen, Shape, Size};
use super::skin::{self, Button, Layout, Part, Px, Tools};
use crate::kernel::evdev::{self, Touch};
use std::cell::{Cell, RefCell};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicPtr, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    ClientToScreen, CreateDCW, DeleteDC, GetDeviceCaps, GetMonitorInfoW, HORZRES, HORZSIZE, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MONITORINFOEXW, MonitorFromWindow, ScreenToClient, VERTRES, VERTSIZE,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_DIVIDE, VK_F4, VK_NUMPAD0, VK_SPACE};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

static WINDOW: AtomicIsize = AtomicIsize::new(0);
static TITLE: Mutex<String> = Mutex::new(String::new());
/// What the bar says instead of the title for a moment, and since when.
static NOTICE: Mutex<Option<(String, Instant)>> = Mutex::new(None);
static TOUCHING: AtomicBool = AtomicBool::new(false);
static CLOSED: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
/// The user closed the window, perhaps before anyone was there to be told.
static CLOSING: AtomicBool = AtomicBool::new(false);
/// What pump_until waits for: a menu that is open is closed then.
static DONE: AtomicPtr<AtomicBool> = AtomicPtr::new(null_mut());
static DISPLAY: OnceLock<super::Display> = OnceLock::new();
/// Quit was chosen, rather than the window closed.
static QUIT: AtomicBool = AtomicBool::new(false);

struct Frame {
    w: u32,
    h: u32,
    stride: u32,
    fourcc: u32,
    data: Vec<u8>,
}
static FRAME: Mutex<Option<Frame>> = Mutex::new(None);
/// Whether FRAME_NEW is on its way: one is enough.
static FRAME_SENT: AtomicBool = AtomicBool::new(false);

/// Sent to the window: a new frame, the device turned, a new title or notice, and the
/// frame around the device changed.
const FRAME_NEW: u32 = WM_APP;
const TURNED: u32 = WM_APP + 1;
const RETITLED: u32 = WM_APP + 2;
const LOOK_CHANGED: u32 = WM_APP + 3;
const RESIZE: u32 = WM_APP + 4;

thread_local! {
    static DRAWING: RefCell<Option<draw::Drawing>> = const { RefCell::new(None) };
    /// Pixels of the PC's to one of the device's now, and what the user last made it:
    /// turning the device keeps to that where there's room.
    static SCALE: Cell<f64> = const { Cell::new(1.0) };
    static PREFERRED: Cell<f64> = const { Cell::new(1.0) };
    /// The size chosen for the window, until it's resized by its edge.
    static GIVEN: Cell<Option<Size>> = const { Cell::new(None) };
    static HOVER: Cell<Option<Button>> = const { Cell::new(None) };
    static PRESSED: Cell<Option<Button>> = const { Cell::new(None) };
    /// The button whose menu is open, and whether any is.
    static OPEN: Cell<Option<Button>> = const { Cell::new(None) };
    static MENU_UP: Cell<bool> = const { Cell::new(false) };
    /// The window and its scale as the user took hold of an edge, and whether they have
    /// moved it.
    static HELD: Cell<(RECT, f64)> = const { Cell::new((RECT { left: 0, top: 0, right: 0, bottom: 0 }, 1.0)) };
    static MOVING: Cell<bool> = const { Cell::new(false) };
    /// The screen the window was last sized for.
    static MONITOR: Cell<isize> = const { Cell::new(0) };
    static RESIZED: Cell<bool> = const { Cell::new(false) };
    /// The key of a shortcut, which Android doesn't see released either.
    static SHORTCUT_KEY: Cell<usize> = const { Cell::new(0) };
    static TIPS: Cell<HWND> = const { Cell::new(null_mut()) };
    /// The bar's buttons, as the user has them (tools_file).
    static TOOLS: RefCell<Option<Tools>> = const { RefCell::new(None) };
    /// Whether the window fills the screen, where it was before, whether its bar is out,
    /// until when it is at least, and how far down the pointer is.
    static FULL: Cell<bool> = const { Cell::new(false) };
    static WAS: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
    static BAR_OUT: Cell<bool> = const { Cell::new(false) };
    static BAR_UNTIL: Cell<Option<Instant>> = const { Cell::new(None) };
    static POINTER: Cell<i32> = const { Cell::new(i32::MAX) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn hwnd() -> Option<HWND> {
    match WINDOW.load(Ordering::Acquire) {
        0 => None,
        h => Some(h as HWND),
    }
}

/// Whether there was a window to send it to.
fn post(message: u32) -> bool {
    hwnd().is_some_and(|h| unsafe { PostMessageW(h, message, 0, 0) } != 0)
}

fn display() -> super::Display {
    DISPLAY.get().copied().unwrap_or(super::Display { width: 1, height: 1, dpi: 160 })
}

fn shape() -> Shape {
    Shape::new(frames::look(), display(), controls::turns())
}

/// Where the bar's buttons are saved: they are the user's, not a device's.
fn tools_file() -> Option<std::path::PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(crate::data_dirs()?.0.join("window.ini"))
}

fn saved_tools() -> Option<Tools> {
    std::fs::read_to_string(tools_file()?).ok().map(|s| Tools::parse(&s))
}

fn tools() -> Tools {
    TOOLS.with_borrow_mut(|t| t.get_or_insert_with(|| saved_tools().unwrap_or_default()).clone())
}

/// Takes what another device's window has changed since (as this one is turned to).
fn reread_tools(win: HWND) {
    if let Some(t) = saved_tools().filter(|t| *t != tools()) {
        TOOLS.set(Some(t));
        reshape(win);
    }
}

/// `change`s the bar's buttons as they are saved, for this window and the others.
fn set_tools(win: HWND, change: impl FnOnce(&mut Tools)) -> Result<(), String> {
    let mut t = saved_tools().unwrap_or_else(tools);
    change(&mut t);
    let text = t.text();
    TOOLS.set(Some(t));
    reshape(win);
    let path = tools_file().ok_or("LOCALAPPDATA isn't set")?;
    let folder = path.parent().map_or(Ok(()), std::fs::create_dir_all);
    folder.and_then(|()| std::fs::write(&path, text)).map_err(|e| format!("{}: {e}", path.display()))
}

/// Where everything in the window goes at this scale, or on the full screen.
fn layout(win: HWND, scale: f64) -> Layout {
    let tools = tools();
    if FULL.get() {
        let r = whole_screen(win);
        return Layout::full(&shape(), (r.right - r.left, r.bottom - r.top), unit(win), BAR_OUT.get().then_some(tools.now()));
    }
    Layout::new(&shape(), scale, unit(win), tools.now())
}

/// The scale at which the window fits `room`.
fn fitting(win: HWND, room: (f64, f64)) -> f64 {
    skin::fitting(&shape(), room, unit(win), tools().now().len())
}

/// Whether zeroemu's windows stay behind the user's (ZEROEMU_BACKGROUND).
pub fn background() -> bool {
    std::env::var_os("ZEROEMU_BACKGROUND").is_some()
}

/// A window for a device screen of `display`, scaled to fit the PC's. Main thread.
pub fn open(display: super::Display) -> Result<(), String> {
    let _ = DISPLAY.set(display);
    let class = wide("zeroemu");
    unsafe {
        // Real pixels: Windows would stretch the window on a scaled screen.
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let module = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(on_message),
            hInstance: module,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hIcon: app_icon(),
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let title = wide(&title());
        // Without WS_MAXIMIZEBOX nothing maximizes it. On the main screen until placed.
        let style = WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX;
        let h = CreateWindowExW(WS_EX_LAYERED | WS_EX_APPWINDOW, class.as_ptr(), title.as_ptr(), style, 0, 0, 100, 100, null_mut(), null_mut(), module, null());
        if h.is_null() {
            return Err(format!("CreateWindowExW: {}", std::io::Error::last_os_error()));
        }
        WINDOW.store(h as isize, Ordering::Release);
        let size = frames::first_size();
        GIVEN.set(size);
        let room = room(h);
        // A little less than there is room for, and no more than a pixel to a pixel, as more
        // only blurs the picture.
        let own = fitting(h, (room.0 * 0.94, room.1 * 0.94)).min(1.0);
        let scale = size.map_or(own, |s| scale_of(h, s));
        PREFERRED.set(scale);
        let work = work_area(h);
        place(h, scale, ((work.left + work.right) / 2, (work.top + work.bottom) / 2));
        beside_others(h, work);
        make_tips(h);
        // For a mouse wheel's finger, which lifts once the wheel is still.
        SetTimer(h, 1, 50, None);
        ShowWindow(h, if background() { SW_SHOWNOACTIVATE } else { SW_SHOW });
    }
    Ok(())
}

/// Moves a new window across so that it covers none that other zeroemus have on the
/// screen, the list's too, where there is room (place.rs).
fn beside_others(win: HWND, work: RECT) {
    unsafe extern "system" fn look(win: HWND, found: LPARAM) -> windows_sys::core::BOOL {
        unsafe {
            let (mut pid, mut class, mut r) = (0, [0u16; 64], RECT::default());
            GetWindowThreadProcessId(win, &mut pid);
            let n = GetClassNameW(win, class.as_mut_ptr(), 64).max(0) as usize;
            let ours = [String::from("zeroemu"), list::CLASS.into()].contains(&String::from_utf16_lossy(&class[..n]));
            if ours && pid != std::process::id() && IsWindowVisible(win) != 0 && IsIconic(win) == 0 && GetWindowRect(win, &mut r) != 0 {
                (*(found as *mut Vec<(u32, RECT)>)).push((pid, r));
            }
        }
        1
    }
    let plain = |r: &RECT| super::place::Rect { x: r.left as f64, y: r.top as f64, w: (r.right - r.left) as f64, h: (r.bottom - r.top) as f64 };
    let (mut others, mut own) = (Vec::<(u32, RECT)>::new(), RECT::default());
    unsafe {
        GetWindowRect(win, &mut own);
        let shown = || {
            EnumWindows(Some(look), &raw mut others as LPARAM);
            others.iter().map(|(pid, r)| (*pid, plain(r))).collect()
        };
        let pick = |others: &[super::place::Rect]| super::place::left_edge(plain(&work), plain(&own), others, 12.0 * unit(win), 32.0 * unit(win));
        let x = super::place::claim(crate::app::places_path().as_deref(), std::process::id(), plain(&own), shown, pick);
        SetWindowPos(win, null_mut(), x.round() as i32, own.top, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// zeroemu's icon, for the taskbar: the Mac's file has it as PNGs, which Windows takes.
fn app_icon() -> HICON {
    static ICONS: &[u8] = include_bytes!("../../packaging/macos/zeroemu.icns");
    let mut at = 8;
    while let Some(head) = ICONS.get(at..at + 8) {
        let n = u32::from_be_bytes(head[4..].try_into().unwrap()) as usize;
        if &head[..4] == b"ic07" {
            let png = &ICONS[at + 8..at + n];
            return unsafe { CreateIconFromResourceEx(png.as_ptr(), png.len() as u32, 1, 0x0003_0000, 0, 0, LR_DEFAULTCOLOR) };
        }
        at += n.max(8);
    }
    null_mut()
}

fn unit(win: HWND) -> f64 {
    unsafe { GetDpiForWindow(win) }.max(96) as f64 / 96.0
}

fn monitor(win: HWND) -> MONITORINFO {
    let screen = RECT { left: 0, top: 0, right: 1280, bottom: 720 };
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    if unsafe { GetMonitorInfoW(MonitorFromWindow(win, MONITOR_DEFAULTTONEAREST), &mut info) } == 0 {
        (info.rcMonitor, info.rcWork) = (screen, screen);
    }
    info
}

/// The part of the window's screen that the taskbar leaves.
fn work_area(win: HWND) -> RECT {
    monitor(win).rcWork
}

fn whole_screen(win: HWND) -> RECT {
    monitor(win).rcMonitor
}

fn room(win: HWND) -> (f64, f64) {
    let r = work_area(win);
    ((r.right - r.left).max(100) as f64, (r.bottom - r.top).max(100) as f64)
}

/// The window's screen as frames::Size takes it: a "point" is a pixel at 96 dots an inch.
fn screen_of(win: HWND) -> MacScreen {
    let dpr = unit(win);
    unsafe {
        let mut info: MONITORINFOEXW = std::mem::zeroed();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        GetMonitorInfoW(MonitorFromWindow(win, MONITOR_DEFAULTTONEAREST), (&raw mut info).cast());
        let dc = CreateDCW(info.szDevice.as_ptr(), null(), null(), null());
        let cap = |i: u32| GetDeviceCaps(dc, i as i32) as f64;
        let (px, mm) = (cap(HORZRES).hypot(cap(VERTRES)), cap(HORZSIZE).hypot(cap(VERTSIZE)));
        DeleteDC(dc);
        MacScreen { dpr, points_per_mm: if mm > 10.0 { px / mm / dpr } else { 96.0 / 25.4 } }
    }
}

fn scale_of(win: HWND, size: Size) -> f64 {
    let screen = screen_of(win);
    size.scale(display(), frames::look(), screen).map_or_else(|| fitting(win, room(win)), |s| s * screen.dpr)
}

/// Where a window of this size goes to be in `work` if it can, near `at`: else from its
/// top left on.
fn kept_on(work: RECT, at: (i32, i32), size: (i32, i32)) -> (i32, i32) {
    let keep = |v: i32, n: i32, lo: i32, hi: i32| v.min(hi - n).max(lo);
    (keep(at.0, size.0, work.left, work.right), keep(at.1, size.1, work.top, work.bottom))
}

/// Gives the window this scale, about this middle, or the whole screen.
fn place(win: HWND, scale: f64, middle: (i32, i32)) {
    if FULL.get() {
        let r = whole_screen(win);
        unsafe { SetWindowPos(win, null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE) };
        draw_all(win);
        return;
    }
    SCALE.set(scale);
    let (w, h) = layout(win, scale).size;
    let (x, y) = kept_on(work_area(win), (middle.0 - w / 2, middle.1 - h / 2), (w, h));
    unsafe { SetWindowPos(win, null_mut(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE) };
    draw_all(win);
}

fn middle_of(win: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    unsafe { GetWindowRect(win, &mut r) };
    ((r.left + r.right) / 2, (r.top + r.bottom) / 2)
}

/// Fills the screen with the phone, or goes back to where the window was. The bar stays
/// for a moment, as it says how to go back; then the pointer at the top edge brings it.
fn set_full(win: HWND, on: bool) {
    if FULL.get() == on {
        return;
    }
    lift();
    let middle = middle_of(win);
    FULL.set(on);
    BAR_OUT.set(on);
    if on {
        WAS.set(middle);
        POINTER.set(i32::MAX);
        BAR_UNTIL.set(Some(Instant::now() + Duration::from_secs(3)));
        notice("F11 leaves full screen");
        place(win, 1.0, middle);
    } else {
        NOTICE.lock().unwrap_or_else(|p| p.into_inner()).take();
        reshape_at(win, WAS.get());
    }
    over_the_taskbar(win, on);
}

/// Full, it is over the taskbar for as long as it's the window in use.
fn over_the_taskbar(win: HWND, over: bool) {
    let after = if over && !background() { HWND_TOPMOST } else { HWND_NOTOPMOST };
    unsafe { SetWindowPos(win, after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
}

/// Full, the bar comes out as the pointer reaches the top of the screen, and goes once it
/// has left the bar.
fn slide_bar(win: HWND) {
    let below = POINTER.get();
    let kept = MENU_UP.get() || PRESSED.get().is_some() || BAR_UNTIL.get().is_some_and(|t| t > Instant::now());
    let bar = with_drawing(|d| d.layout.bar.h + (8.0 * d.layout.unit) as i32).unwrap_or(0);
    let out = below <= 1 || CLOSING.load(Ordering::Relaxed) || (BAR_OUT.get() && (kept || below < bar));
    if BAR_OUT.replace(out) != out {
        BAR_UNTIL.set(None);
        draw_all(win);
    }
}

/// The size was chosen in the menu.
fn give_size(win: HWND, size: Size) {
    set_full(win, false);
    GIVEN.set(Some(size));
    let scale = scale_of(win, size);
    PREFERRED.set(scale);
    place(win, scale, middle_of(win));
}

/// The device's shape changed, or its screen's.
fn reshape(win: HWND) {
    reshape_at(win, middle_of(win));
}

fn reshape_at(win: HWND, middle: (i32, i32)) {
    let scale = match GIVEN.get() {
        Some(size) => scale_of(win, size),
        None => PREFERRED.get().min(fitting(win, room(win))),
    };
    place(win, scale, middle);
}

/// The bar's buttons' names, which show as the pointer rests on one.
fn make_tips(win: HWND) {
    use windows_sys::Win32::UI::Controls::{ICC_BAR_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, TOOLTIPS_CLASSW, TTS_ALWAYSTIP, TTS_NOPREFIX};
    unsafe {
        InitCommonControlsEx(&INITCOMMONCONTROLSEX { dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_BAR_CLASSES });
        let style = WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX;
        TIPS.set(dialog::styled(|| CreateWindowExW(WS_EX_TOPMOST, TOOLTIPS_CLASSW, null(), style, 0, 0, 0, 0, win, null_mut(), null_mut(), null())));
    }
    place_tips(win);
}

/// Puts them where the buttons are now.
fn place_tips(win: HWND) {
    use windows_sys::Win32::UI::Controls::{TTF_SUBCLASS, TTM_ADDTOOLW, TTM_DELTOOLW, TTTOOLINFOW};
    // Without its last field, which older controls don't know.
    const TIP_SIZE: u32 = (size_of::<TTTOOLINFOW>() - size_of::<usize>()) as u32;
    let tips = TIPS.get();
    let Some(buttons) = with_drawing(|d| d.layout.buttons.clone()).filter(|_| !tips.is_null()) else { return };
    // All there were: there may be fewer now.
    for id in 1..=Button::CHOICES.len() + 3 {
        let tool = TTTOOLINFOW { cbSize: TIP_SIZE, hwnd: win, uId: id, ..Default::default() };
        unsafe { SendMessageW(tips, TTM_DELTOOLW, 0, &raw const tool as LPARAM) };
    }
    for ((b, r), id) in buttons.into_iter().zip(1..) {
        let mut text = wide(match b {
            Button::Menu => "All options (Alt+Space, or right-click the phone's body)",
            Button::Minimize => "Minimize",
            Button::Close => "Shut Android down and close",
            Button::Location => "Where the device's GPS says it is",
            Button::Do(a) => a.tooltip(),
        });
        let tool = TTTOOLINFOW {
            cbSize: TIP_SIZE,
            uFlags: TTF_SUBCLASS,
            hwnd: win,
            uId: id,
            rect: RECT { left: r.x, top: r.y, right: r.x + r.w, bottom: r.y + r.h },
            lpszText: text.as_mut_ptr(),
            ..Default::default()
        };
        unsafe {
            SendMessageW(tips, TTM_ADDTOOLW, 0, &raw const tool as LPARAM);
        }
    }
}

fn with_drawing<T>(f: impl FnOnce(&mut draw::Drawing) -> T) -> Option<T> {
    DRAWING.with(|d| d.borrow_mut().as_mut().map(f))
}

fn draw_all(win: HWND) {
    let layout = layout(win, SCALE.get());
    if crate::kernel::verbose() {
        let (l, s) = (&layout, layout.screen);
        eprintln!("zeroemu: the window is {}x{} pixels, its screen {}x{} at {},{}", l.size.0, l.size.1, s.w, s.h, s.x, s.y);
    }
    DRAWING.with(|d| {
        let old = d.borrow_mut().take();
        let new = draw::all(layout, old);
        *d.borrow_mut() = new;
    });
    // Not while it's borrowed: Windows may answer with messages for the window.
    show(win, None);
    place_tips(win);
}

fn show(win: HWND, part: Option<Px>) {
    let taken = DRAWING.with(|d| d.borrow_mut().take());
    if let Some(mut now) = taken {
        now.show(win, part);
        save_window(&mut now);
        DRAWING.with(|d| {
            d.borrow_mut().get_or_insert(now);
        });
    }
}

fn draw_bar() {
    let Some(win) = hwnd() else { return };
    if let Some(bar) = with_drawing(|d| {
        d.bar();
        d.layout.bar
    })
    .filter(|bar| bar.h > 0)
    {
        show(win, Some(bar));
    }
}

fn draw_screen(win: HWND) {
    if let Some(screen) = with_drawing(|d| {
        d.screen();
        d.layout.screen
    }) {
        show(win, Some(screen));
    }
}

fn title() -> String {
    let t = TITLE.lock().unwrap_or_else(|p| p.into_inner());
    if t.is_empty() { "zeroemu".into() } else { t.clone() }
}

fn shown_title() -> String {
    let n = NOTICE.lock().unwrap_or_else(|p| p.into_inner());
    n.as_ref().map_or_else(title, |(text, _)| text.clone())
}

pub fn set_title(name: &str) {
    *TITLE.lock().unwrap_or_else(|p| p.into_inner()) = name.to_string();
    post(RETITLED);
}

/// Says something in the bar for a moment (any thread).
pub fn notice(text: &str) {
    *NOTICE.lock().unwrap_or_else(|p| p.into_inner()) = Some((text.to_string(), Instant::now()));
    post(RETITLED);
}

/// The device was turned (controls::turns): the window takes its shape (any thread).
pub fn turned() {
    post(TURNED);
}

/// The device was given another frame (frames::look), or none (any thread).
pub fn look_changed() {
    post(LOOK_CHANGED);
}

/// Quit rather than back to the list of devices.
fn quit() {
    QUIT.store(true, Ordering::Release);
    close();
}

/// Whether the device stopped as Quit was chosen or the user logged off, rather than its
/// window closed.
pub fn quit_chosen() -> bool {
    QUIT.load(Ordering::Acquire) || crate::kernel::session_ending()
}

/// Says why something failed, on top of what else is open, and asks whether to show the
/// log, if there's one: true to show it (any thread).
pub fn alert(title: &str, why: &str, has_log: bool) -> bool {
    let text = wide(&if has_log { format!("{why}\n\nShow the log?") } else { why.to_string() });
    let title = wide(title);
    let how = MB_ICONERROR | MB_SETFOREGROUND | if has_log { MB_YESNO } else { MB_OK };
    unsafe { MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), how) == IDYES }
}

/// Opens a page in the user's browser, a folder, or a file in what opens such files.
pub fn visit(what: &str) {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let (open, what) = (wide("open"), wide(what));
    unsafe { ShellExecuteW(null_mut(), open.as_ptr(), what.as_ptr(), null(), null(), SW_SHOWNORMAL) };
}

/// The window of this class of the zeroemu that is process `pid`, null if it has none.
fn window_of(pid: u32, class: &str) -> HWND {
    struct Wanted {
        pid: u32,
        class: Vec<u16>,
        found: HWND,
    }
    unsafe extern "system" fn look(win: HWND, wanted: LPARAM) -> windows_sys::core::BOOL {
        unsafe {
            let w = &mut *(wanted as *mut Wanted);
            let (mut pid, mut class) = (0, [0u16; 64]);
            GetWindowThreadProcessId(win, &mut pid);
            GetClassNameW(win, class.as_mut_ptr(), 64);
            if pid != w.pid || !class.starts_with(&w.class) {
                return 1;
            }
            w.found = win;
            0
        }
    }
    let mut wanted = Wanted { pid, class: wide(class), found: null_mut() };
    unsafe { EnumWindows(Some(look), &raw mut wanted as LPARAM) };
    wanted.found
}

/// Brings that window forward.
pub fn activate(pid: u32, class: &str) {
    let win = window_of(pid, class);
    if win.is_null() {
        return;
    }
    unsafe {
        if IsIconic(win) != 0 {
            ShowWindow(win, SW_RESTORE);
        }
        SetForegroundWindow(win);
    }
}

/// The window of the zeroemu that shows the list of devices.
pub fn activate_list(pid: u32) {
    activate(pid, list::CLASS);
}

pub fn on_closed(f: Box<dyn Fn() + Send + Sync>) {
    if CLOSED.set(f).is_ok() && CLOSING.load(Ordering::Acquire) {
        CLOSED.get().unwrap()();
    }
}

/// Called from any thread with a scanout's pixels.
pub fn present(w: u32, h: u32, stride: u32, fourcc: u32, pixels: &[u8]) {
    {
        let mut slot = FRAME.lock().unwrap_or_else(|p| p.into_inner());
        match slot.as_mut() {
            Some(f) if f.data.len() == pixels.len() => {
                f.data.copy_from_slice(pixels);
                (f.w, f.h, f.stride, f.fourcc) = (w, h, stride, fourcc);
            }
            _ => *slot = Some(Frame { w, h, stride, fourcc, data: pixels.to_vec() }),
        }
    }
    save_frame();
    if !FRAME_SENT.swap(true, Ordering::AcqRel) && !post(FRAME_NEW) {
        FRAME_SENT.store(false, Ordering::Release);
    }
}

/// Debugging: ZEROEMU_SAVE_FRAMES=<file> keeps the newest frame shown, at most one a
/// second, as a BMP.
fn save_frame() {
    static TO: OnceLock<Option<String>> = OnceLock::new();
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let Some(path) = TO.get_or_init(|| std::env::var("ZEROEMU_SAVE_FRAMES").ok()) else { return };
    let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
    if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
        *last = Some(Instant::now());
        if let Err(e) = super::save_shown_frame(path) {
            eprintln!("zeroemu: {path}: {e}");
        }
    }
}

const RED_FIRST: [u32; 2] = [0x3432_4241, 0x3432_4258]; // AB24, XB24: R, G, B, A bytes

/// Debugging: ZEROEMU_SAVE_WINDOW=<file> keeps the window's own picture the same way.
fn save_window(d: &mut draw::Drawing) {
    static TO: OnceLock<Option<String>> = OnceLock::new();
    if let Some(path) = TO.get_or_init(|| std::env::var("ZEROEMU_SAVE_WINDOW").ok()) {
        let (w, h, px) = d.picture();
        if let Err(e) = super::write_bmp(path, w, h, &px) {
            eprintln!("zeroemu: {path}: {e}");
        }
    }
}

/// The newest frame as top-down B,G,R,A rows, and its size.
pub fn shown_frame() -> Option<(u32, u32, Vec<u8>)> {
    let slot = FRAME.lock().unwrap_or_else(|p| p.into_inner());
    let f = slot.as_ref()?;
    let mut out = Vec::with_capacity(f.w as usize * f.h as usize * 4);
    for row in f.data.chunks_exact(f.stride as usize).take(f.h as usize) {
        for p in row.chunks_exact(4).take(f.w as usize) {
            out.extend_from_slice(&if RED_FIRST.contains(&f.fourcc) { [p[2], p[1], p[0], 255] } else { [p[0], p[1], p[2], 255] });
        }
    }
    Some((f.w, f.h, out))
}

/// How much of a panel of w by h pixels Android uses and the window shows: the middle.
pub fn part(w: u32, h: u32) -> (u32, u32) {
    let (pw, ph) = frames::look().part(display());
    (pw.min(w), ph.min(h))
}

/// Where Windows keeps screenshots: Pictures\Screenshots, wherever the user has it.
pub fn screenshot_folder() -> std::path::PathBuf {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Pictures, FOLDERID_Screenshots, KF_FLAG_CREATE, SHGetKnownFolderPath};
    for id in [FOLDERID_Screenshots, FOLDERID_Pictures] {
        unsafe {
            let mut path = null_mut();
            let r = SHGetKnownFolderPath(&id, KF_FLAG_CREATE as u32, null_mut(), &mut path);
            let mut n = 0;
            while r == 0 && *path.add(n) != 0 {
                n += 1;
            }
            let found = (r == 0).then(|| String::from_utf16_lossy(std::slice::from_raw_parts(path, n)));
            CoTaskMemFree(path.cast());
            if let Some(found) = found {
                return found.into();
            }
        }
    }
    std::env::temp_dir()
}

/// Writes top-down B, G, R, A rows as a PNG, with GDI+, which every Windows has.
pub fn write_png(path: &std::path::Path, w: u32, h: u32, pixels: &[u8]) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Graphics::GdiPlus::{
        GdipCreateBitmapFromScan0, GdipDisposeImage, GdipSaveImageToFile, GdiplusShutdown, GdiplusStartup, GdiplusStartupInput,
    };
    /// PixelFormat32bppRGB: the fourth byte says nothing.
    const RGB32: i32 = 0x0002_2009;
    const PNG: windows_sys::core::GUID = windows_sys::core::GUID::from_u128(0x557cf406_1a04_11d3_9a73_0000f81ef32e);
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        let start = GdiplusStartupInput { GdiplusVersion: 1, ..std::mem::zeroed() };
        let mut token = 0;
        let mut status = GdiplusStartup(&mut token, &start, null_mut());
        if status == 0 {
            let mut image = null_mut();
            status = GdipCreateBitmapFromScan0(w as i32, h as i32, w as i32 * 4, RGB32, pixels.as_ptr(), &mut image);
            if status == 0 {
                status = GdipSaveImageToFile(image.cast(), path.as_ptr(), &PNG, null());
                GdipDisposeImage(image.cast());
            }
            GdiplusShutdown(token);
        }
        if status == 0 { Ok(()) } else { Err(std::io::Error::other(format!("GDI+ status {status}"))) }
    }
}

/// Windows makes no sound for a screenshot: the bar says it was taken.
pub fn shutter_sound() {}

/// Only the renderer drawing into the window itself says this.
pub fn set_shown_size(_w: u32, _h: u32) {}

pub fn window_id() -> Option<u64> {
    None
}

/// Sizes what is under the bar, as wide as `w` or as high as `h`, for tests (any thread).
pub fn resize(w: f64, h: f64) {
    if let Some(win) = hwnd() {
        unsafe { PostMessageW(win, RESIZE, w as usize, h as isize) };
    }
}

/// Whether the window can be seen.
pub fn on_screen() -> bool {
    hwnd().is_some_and(|h| unsafe { IsWindowVisible(h) != 0 && IsIconic(h) == 0 })
}

pub fn pump_until(done: &AtomicBool) {
    DONE.store((&raw const *done).cast_mut(), Ordering::Release);
    while !done.load(Ordering::Acquire) {
        pump(Duration::from_millis(50));
    }
    DONE.store(null_mut(), Ordering::Release);
}

pub fn pump_for(secs: f64) {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        pump(left);
    }
}

/// Handles what has come for the window, waiting up to `most` for it.
fn pump(most: Duration) {
    unsafe {
        MsgWaitForMultipleObjectsEx(0, null(), most.as_millis().clamp(1, 1000) as u32, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        let mut m: MSG = std::mem::zeroed();
        while PeekMessageW(&mut m, null_mut(), 0, 0, PM_REMOVE) != 0 {
            if !dialog::took(&m) {
                TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        }
    }
}

/// A point of the window as one of the device's panel, each way from 0 to 1. One that is
/// off the picture is as the nearest on it.
fn on_panel(x: i32, y: i32) -> (f64, f64) {
    let (u, v) = with_drawing(|d| d.layout.on_picture(x, y)).unwrap_or_default();
    let (x, y) = controls::to_panel(controls::turns(), u.clamp(0.0, 1.0), v.clamp(0.0, 1.0));
    let (a, b) = shown_part();
    (0.5 + (x - 0.5) * a, 0.5 + (y - 0.5) * b)
}

/// The part of the panel that is shown, each way from 0 to 1.
fn shown_part() -> (f64, f64) {
    let d = display();
    let (w, h) = part(d.width, d.height);
    (w as f64 / d.width.max(1) as f64, h as f64 / d.height.max(1) as f64)
}

fn part_at(x: i32, y: i32) -> Part {
    with_drawing(|d| d.layout.at(x, y)).unwrap_or(Part::Grip)
}

/// Android's key for a key message's scan code. The PC's own (set 1) are Linux's up to
/// F12, and those with the E0 prefix are elsewhere (drivers/input/keyboard/atkbd.c), but
/// the image's qwerty2.kl has its own idea of some: Home and End are 452 and 453, as 102 is
/// the home screen and 107 hangs up, which puts Android to sleep, as F4 would. Escape is
/// BACK, F1 HOME and F2 the recent apps, as on the Mac. It has no keypad, so that is the
/// digits, or without Num Lock (`digits`) the keys that are on it too. None for the Windows
/// keys, which are the host's.
fn linux_key(scan: u16, extended: bool, digits: bool) -> Option<u16> {
    Some(match (scan, extended) {
        (0x01, false) => 158, // Escape: BACK
        (0x29, false) => 399, // `
        (0x3b, false) => 102, // F1: HOME
        (0x3c, false) => 580, // F2: APP_SWITCH
        (0x3d | 0x3e, false) => return None, // F3 and F4: CALL and ENDCALL
        (0x4a, false) => 12, // keypad -
        (0x47..=0x53, false) if digits => match scan {
            0x47..=0x49 => scan - 0x47 + 8, // 7 8 9
            0x4b..=0x4d => scan - 0x4b + 5, // 4 5 6
            0x4f..=0x51 => scan - 0x4f + 2, // 1 2 3
            0x52 => 11,                     // 0
            0x53 => 52,                     // .
            _ => return None,               // +
        },
        (0x01..=0x46 | 0x54..=0x58, false) => scan,
        (0x1c, true) => 28,  // keypad Enter
        (0x1d, true) => 97,  // right Ctrl
        (0x35, true) => 53,  // keypad /
        (0x38, true) => 100, // right Alt
        (0x47, _) => 452,    // Home
        (0x48, _) => 103,    // Up
        (0x49, _) => 104,    // Page Up
        (0x4b, _) => 105,    // Left
        (0x4d, _) => 106,    // Right
        (0x4f, _) => 453,    // End
        (0x50, _) => 108,    // Down
        (0x51, _) => 109,    // Page Down
        (0x52, _) => 110,    // Insert
        (0x53, _) => 111,    // Delete
        (0x5d, true) => 139, // Menu
        _ => return None,
    })
}

/// A finger that is down is lifted where it is, and the mouse let go.
fn lift() {
    if TOUCHING.swap(false, Ordering::Relaxed) {
        evdev::touch(Touch::Up, 0.0, 0.0);
        unsafe { ReleaseCapture() };
    }
}

fn let_go() {
    evdev::release_keys();
    evdev::scroll_cancel();
    PRESSED.set(None);
    lift();
}

fn close() {
    if !CLOSING.swap(true, Ordering::AcqRel) {
        notice("Shutting down…");
        if let Some(f) = CLOSED.get() {
            f();
        }
    }
}

/// The pointer is on this button now, or on none.
fn hover(b: Option<Button>) {
    if HOVER.replace(b) != b {
        draw_bar();
    }
}

/// Has Windows say when the pointer leaves the window (WM_MOUSELEAVE). Only as it moves
/// on it: asked with the pointer elsewhere, Windows says so at once.
fn tell_of_leaving(win: HWND) {
    let mut track = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: win, dwHoverTime: 0 };
    unsafe { TrackMouseEvent(&mut track) };
}

fn clicked(win: HWND, b: Button) {
    match b {
        Button::Minimize => unsafe {
            ShowWindow(win, SW_MINIMIZE);
        },
        Button::Close => unsafe {
            PostMessageW(win, WM_CLOSE, 0, 0);
        },
        Button::Do(a) => controls::perform(a),
        Button::Menu | Button::Location => {} // as they are pressed
    }
}

/// The user drags an edge: the window keeps the device's shape. `r` is where Windows
/// would have it.
fn sizing(win: HWND, edge: u32, r: &mut RECT) {
    let (from, scale) = HELD.get();
    let shape = shape();
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let across = scale + (w - (from.right - from.left)) as f64 / shape.size.0.max(1.0);
    let down = scale + (h - (from.bottom - from.top)) as f64 / shape.size.1.max(1.0);
    let want = match edge {
        WMSZ_LEFT | WMSZ_RIGHT => across,
        WMSZ_BOTTOM | WMSZ_TOP => down,
        _ => across.max(down),
    };
    // From a phone as wide as a few of the bar's buttons, to twice what there's room for.
    let least = 120.0 * unit(win) / shape.size.0.max(1.0);
    let scale = want.clamp(least, (2.0 * fitting(win, room(win))).max(least));
    let (w, h) = layout(win, scale).size;
    if matches!(edge, WMSZ_LEFT | WMSZ_BOTTOMLEFT | WMSZ_TOPLEFT) {
        r.left = r.right - w;
    } else {
        r.right = r.left + w;
    }
    r.bottom = r.top + h;
    SCALE.set(scale);
    RESIZED.set(true);
}

unsafe extern "system" fn on_message(win: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = (lp as i16 as i32, (lp >> 16) as i16 as i32);
    let in_window = || {
        let mut p = POINT { x, y };
        unsafe { ScreenToClient(win, &mut p) };
        (p.x, p.y)
    };
    match message {
        WM_ERASEBKGND => return 1,
        FRAME_NEW => {
            FRAME_SENT.store(false, Ordering::Release);
            if unsafe { IsIconic(win) } == 0 {
                draw_screen(win);
            }
        }
        // Another program may still ask for it; there's nothing to fill a screen with.
        WM_SIZE if wp as u32 == SIZE_MAXIMIZED => unsafe {
            ShowWindow(win, SW_RESTORE);
        },
        WM_SIZE if wp as u32 != SIZE_MINIMIZED => {
            // Resized by an edge, or back from being minimized.
            if with_drawing(|d| d.layout.size == (x, y)).unwrap_or(false) {
                draw_screen(win);
            } else if RESIZED.get() {
                let (from, scale) = HELD.get();
                if (from.right - from.left, from.bottom - from.top) == (x, y) {
                    SCALE.set(scale); // back to where it was: Escape
                }
                draw_all(win);
            } // else place() is about to
        }
        TURNED | LOOK_CHANGED => {
            // A finger down as the phone turns would land somewhere else.
            lift();
            evdev::scroll_cancel();
            reshape(win);
        }
        RESIZE => {
            set_full(win, false);
            let s = shape();
            let scale = (wp as f64 / s.size.0).min(lp as f64 / s.size.1).max(skin::SMALLEST);
            GIVEN.set(None);
            PREFERRED.set(scale);
            place(win, scale, middle_of(win));
        }
        RETITLED => {
            let title = wide(&title());
            unsafe { SetWindowTextW(win, title.as_ptr()) };
            draw_bar();
        }
        WM_NCHITTEST => {
            let (x, y) = in_window();
            return match part_at(x, y) {
                _ if FULL.get() => HTCLIENT, // there's nowhere to move it
                Part::Button(_) | Part::Screen => HTCLIENT,
                Part::Grip => HTCAPTION,
                Part::Left => HTLEFT,
                Part::Right => HTRIGHT,
                Part::Bottom => HTBOTTOM,
                Part::BottomLeft => HTBOTTOMLEFT,
                Part::BottomRight => HTBOTTOMRIGHT,
            } as LRESULT;
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => match part_at(x, y) {
            // The press that closed a menu is the button's too: it was to close it.
            Part::Button(b @ (Button::Menu | Button::Location)) => {
                if !menu::closed_by(b, unsafe { GetMessageTime() } as u32) {
                    menu::open(win, b, None);
                }
            }
            Part::Button(b) => {
                unsafe { SetCapture(win) };
                PRESSED.set(Some(b));
                draw_bar();
            }
            Part::Screen => {
                let (px, py) = on_panel(x, y);
                evdev::scroll_cancel(); // the slot's a finger's at a time
                unsafe { SetCapture(win) };
                TOUCHING.store(true, Ordering::Relaxed);
                evdev::touch(Touch::Down, px, py);
            }
            _ => {}
        },
        WM_MOUSEMOVE if TOUCHING.load(Ordering::Relaxed) => {
            let (px, py) = on_panel(x, y);
            evdev::touch(Touch::Move, px, py);
        }
        WM_MOUSEMOVE => {
            if FULL.get() {
                POINTER.set(y);
                slide_bar(win);
            }
            let on = match part_at(x, y) {
                Part::Button(b) => Some(b),
                _ => None,
            };
            // With one held, no other lights up.
            hover(on.filter(|&b| PRESSED.get().is_none_or(|p| p == b)));
            if on.is_some() || FULL.get() {
                tell_of_leaving(win);
            }
        }
        WM_MOUSELEAVE => {
            POINTER.set(i32::MAX);
            hover(None);
        }
        WM_LBUTTONUP if TOUCHING.swap(false, Ordering::Relaxed) => {
            let (px, py) = on_panel(x, y);
            evdev::touch(Touch::Up, px, py);
            unsafe { ReleaseCapture() };
        }
        WM_LBUTTONUP => {
            if let Some(b) = PRESSED.take() {
                unsafe { ReleaseCapture() };
                draw_bar();
                if part_at(x, y) == Part::Button(b) {
                    clicked(win, b);
                }
            }
        }
        // On the bar and the phone's body; on the screen the button is nobody's.
        WM_NCRBUTTONUP => menu::open(win, Button::Menu, Some((x, y))),
        WM_RBUTTONUP if FULL.get() && part_at(x, y) != Part::Screen => {
            let mut p = POINT { x, y };
            unsafe { ClientToScreen(win, &mut p) };
            menu::open(win, Button::Menu, Some((p.x, p.y)));
        }
        WM_COMMAND => menu::chosen(win, wp as i64),
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL if !TOUCHING.load(Ordering::Relaxed) => {
            let (x, y) = in_window();
            if part_at(x, y) == Part::Screen {
                let (px, py) = on_panel(x, y);
                let (a, b) = shown_part();
                // Clear of the edges of what is shown, where Android has gestures of its own.
                let inset = |v: f64, part: f64| {
                    let most = (0.5 - evdev::SCROLL_INSET) * part;
                    v.clamp(0.5 - most, 0.5 + most)
                };
                // A notch is 120, and a tenth of the screen.
                let by = (wp >> 16) as i16 as f64 / 1200.0;
                let (du, dv) = if message == WM_MOUSEWHEEL { (0.0, by) } else { (-by, 0.0) };
                let (dx, dy) = controls::delta_to_panel(controls::turns(), du, dv);
                evdev::scroll(evdev::Scroll::Wheel, inset(px, a), inset(py, b), dx * a, dy * b);
            }
        }
        WM_TIMER => {
            evdev::scroll_idle(Duration::from_millis(100));
            let over = {
                let mut n = NOTICE.lock().unwrap_or_else(|p| p.into_inner());
                n.take_if(|(_, at)| at.elapsed() > Duration::from_secs(4) && !CLOSING.load(Ordering::Relaxed)).is_some()
            };
            if over {
                draw_bar();
            }
            if FULL.get() {
                slide_bar(win);
            }
            // Android has stopped: a menu that is open would keep zeroemu from ending.
            let done = DONE.load(Ordering::Acquire);
            if !done.is_null() && unsafe { (*done).load(Ordering::Acquire) } {
                unsafe {
                    EndMenu();
                    SendMessageW(win, WM_CANCELMODE, 0, 0); // as would the window being moved
                }
            }
            // It went to another screen, or its screen changed: the size chosen is that of
            // this one.
            let monitor = unsafe { MonitorFromWindow(win, MONITOR_DEFAULTTONEAREST) } as isize;
            if !MOVING.get() && unsafe { IsIconic(win) } == 0 && MONITOR.replace(monitor) != monitor && (GIVEN.get().is_some() || FULL.get()) {
                reshape(win);
            }
        }
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
            let repeat = down && lp >> 30 & 1 != 0; // Android repeats keys itself
            let digits = (VK_NUMPAD0 as usize..=VK_DIVIDE as usize).contains(&wp);
            let key = linux_key((lp >> 16 & 0xff) as u16, lp >> 24 & 1 != 0, digits);
            if message == WM_SYSKEYDOWN && wp == VK_F4 as usize {
                return unsafe { DefWindowProcW(win, message, wp, lp) }; // Alt-F4 closes the window
            }
            if message == WM_SYSKEYDOWN && wp == VK_SPACE as usize && !repeat {
                menu::open(win, Button::Menu, None);
                return 0;
            }
            if SHORTCUT_KEY.get() == wp {
                if !down {
                    SHORTCUT_KEY.set(0);
                }
                return 0;
            }
            if down && !repeat && let Some(id) = menu::of_key(wp as u16) {
                SHORTCUT_KEY.set(wp);
                evdev::release_keys(); // Android had Ctrl and the other pressed
                menu::chosen(win, id);
                return 0;
            }
            if let Some(key) = key.filter(|_| !repeat) {
                evdev::key(key, down);
            }
        }
        // Something else took the mouse: its button comes up elsewhere.
        WM_CAPTURECHANGED => {
            if TOUCHING.swap(false, Ordering::Relaxed) {
                evdev::touch(Touch::Up, 0.0, 0.0);
            }
            if PRESSED.take().is_some() {
                draw_bar();
            }
        }
        WM_KILLFOCUS => {
            SHORTCUT_KEY.set(0);
            let_go();
        }
        WM_ACTIVATE => {
            let active = wp & 0xffff != WA_INACTIVE as usize;
            if FULL.get() {
                over_the_taskbar(win, active);
            }
            if active {
                reread_tools(win);
            }
            return unsafe { DefWindowProcW(win, message, wp, lp) };
        }
        WM_ENTERSIZEMOVE => {
            let mut r = RECT::default();
            unsafe { GetWindowRect(win, &mut r) };
            HELD.set((r, SCALE.get()));
            RESIZED.set(false);
            MOVING.set(true);
        }
        WM_SIZING => {
            sizing(win, wp as u32, unsafe { &mut *(lp as *mut RECT) });
            return 1;
        }
        WM_EXITSIZEMOVE => {
            MOVING.set(false);
            if RESIZED.replace(false) && SCALE.get() != HELD.get().1 {
                PREFERRED.set(SCALE.get());
                if GIVEN.take().is_some()
                    && let Err(e) = crate::devices::save_chosen(|s| s.size = None)
                {
                    eprintln!("zeroemu: the window's size wasn't saved: {e}");
                }
            }
        }
        // A size taller than the screen is as chosen.
        WM_GETMINMAXINFO => unsafe {
            (*(lp as *mut MINMAXINFO)).ptMaxTrackSize = POINT { x: 30_000, y: 30_000 };
        },
        WM_SYSCOMMAND if wp as u32 & 0xfff0 == SC_MAXIMIZE => {}
        WM_DPICHANGED => {
            // The same size to the eye on a screen of another density.
            if let Some(was) = with_drawing(|d| d.layout.unit) {
                PREFERRED.set(PREFERRED.get() * unit(win) / was);
            }
            reshape(win);
        }
        WM_DISPLAYCHANGE => MONITOR.set(0),
        WM_SETTINGCHANGE => draw_bar(), // light or dark
        WM_CLOSE => {
            let_go();
            close();
        }
        _ => return unsafe { DefWindowProcW(win, message, wp, lp) },
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_is_kept_on_its_screen() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        assert_eq!(kept_on(work, (100, 100), (400, 900)), (100, 100));
        assert_eq!(kept_on(work, (1800, 500), (400, 900)), (1520, 140));
        assert_eq!(kept_on(work, (-50, 10), (400, 2000)), (0, 0), "too tall: the bar is seen");
    }

    #[test]
    fn a_window_has_its_tips_and_keeps_its_shape() {
        use windows_sys::Win32::UI::Controls::TTM_GETTOOLCOUNT;
        open(super::super::Display { width: 1080, height: 2400, dpi: 420 }).unwrap();
        let win = hwnd().unwrap();
        let buttons = with_drawing(|d| d.layout.buttons.len()).unwrap();
        assert_eq!(unsafe { SendMessageW(TIPS.get(), TTM_GETTOOLCOUNT, 0, 0) } as usize, buttons);

        let size = |r: &RECT| (r.right - r.left, r.bottom - r.top);
        let mut now = RECT::default();
        unsafe { GetWindowRect(win, &mut now) };
        assert_eq!(Some(size(&now)), with_drawing(|d| d.layout.size));
        unsafe { ShowWindow(win, SW_MAXIMIZE) };
        assert_eq!((unsafe { GetWindowLongPtrW(win, GWL_STYLE) } as u32 & WS_MAXIMIZEBOX, unsafe { IsZoomed(win) }), (0, 0));

        // Dragged by its corner, it is as large as asked one way, and has the shape the other.
        unsafe { SendMessageW(win, WM_ENTERSIZEMOVE, 0, 0) };
        let mut r = RECT { right: now.right - 40, bottom: now.bottom - 90, ..now };
        unsafe { SendMessageW(win, WM_SIZING, WMSZ_BOTTOMRIGHT as usize, &raw mut r as LPARAM) };
        assert_eq!(size(&r), layout(win, SCALE.get()).size);
        assert!(r.bottom < now.bottom && (r.left, r.top) == (now.left, now.top));
        unsafe { SetWindowPos(win, null_mut(), 0, 0, size(&r).0, size(&r).1, SWP_NOMOVE | SWP_NOZORDER) };
        assert_eq!(with_drawing(|d| d.layout.size), Some(size(&r)), "it's drawn at that size");
        unsafe { SendMessageW(win, WM_EXITSIZEMOVE, 0, 0) };

        // Escape puts it back, and the size chosen is still its.
        let scale = SCALE.get();
        GIVEN.set(Some(Size::Fit));
        unsafe { SendMessageW(win, WM_ENTERSIZEMOVE, 0, 0) };
        let mut other = RECT { bottom: r.bottom - 60, ..r };
        unsafe {
            SendMessageW(win, WM_SIZING, WMSZ_BOTTOM as usize, &raw mut other as LPARAM);
            SetWindowPos(win, null_mut(), 0, 0, size(&other).0, size(&other).1, SWP_NOMOVE | SWP_NOZORDER);
            assert_ne!(SCALE.get(), scale);
            SetWindowPos(win, null_mut(), 0, 0, size(&r).0, size(&r).1, SWP_NOMOVE | SWP_NOZORDER);
            SendMessageW(win, WM_EXITSIZEMOVE, 0, 0);
        }
        assert_eq!((SCALE.get(), GIVEN.get(), with_drawing(|d| d.layout.size)), (scale, Some(Size::Fit), Some(size(&r))));

        // Full, it is the screen, with the bar out at first; and then back as it was.
        GIVEN.set(None);
        PREFERRED.set(SCALE.get());
        reshape(win);
        let was = middle_of(win);
        set_full(win, true);
        let now = || with_drawing(|d| (d.layout.size, d.layout.bar.h > 0)).unwrap();
        assert_eq!(now(), (size(&whole_screen(win)), true));
        BAR_UNTIL.set(None);
        POINTER.set(500);
        slide_bar(win);
        assert_eq!(now(), (size(&whole_screen(win)), false));
        assert!(with_drawing(|d| d.picture().2.chunks_exact(4).all(|p| p[3] == 255)).unwrap(), "nothing behind it is seen");
        unsafe { SendMessageW(win, WM_MOUSEMOVE, 0, 700) };
        assert!(now().1, "the pointer is at the top");
        // The pointer is elsewhere, and Windows says so once, not for ever.
        let left = (0..200).filter(|_| {
            let mut m = MSG::default();
            let any = unsafe { PeekMessageW(&mut m, win, WM_MOUSELEAVE, WM_MOUSELEAVE, PM_REMOVE) } != 0;
            if any {
                unsafe { DispatchMessageW(&m) };
            }
            any
        });
        assert!(left.count() <= 1);
        set_full(win, false);
        let back = middle_of(win);
        assert!((back.0 - was.0).abs() <= 1 && (back.1 - was.1).abs() <= 1 && !FULL.get());

        // Fewer buttons, or none, and their names are fewer too.
        TOOLS.set(Some(Tools { shown: false, ..Tools::default() }));
        reshape(win);
        assert_eq!(unsafe { SendMessageW(TIPS.get(), TTM_GETTOOLCOUNT, 0, 0) }, 3);
        TOOLS.set(None);
        unsafe { DestroyWindow(win) };
        WINDOW.store(0, Ordering::Release);
    }

    #[test]
    fn a_screenshot_is_a_png() {
        let path = std::env::temp_dir().join(format!("zeroemu-{}.png", std::process::id()));
        write_png(&path, 3, 2, &[7u8; 24]).unwrap();
        let png = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n") && png[16..24] == [0, 0, 0, 3, 0, 0, 0, 2]);
        assert!(screenshot_folder().is_dir());
        assert!(!app_icon().is_null());
    }

    #[test]
    fn scan_codes_are_linux_keys() {
        let key = |scan, extended| linux_key(scan, extended, false);
        assert_eq!(key(0x1e, false), Some(30)); // A
        assert_eq!((key(0x01, false), key(0x3b, false), key(0x3c, false)), (Some(158), Some(102), Some(580)), "Back, Home, Recents");
        assert_eq!((key(0x47, true), key(0x4f, true)), (Some(452), Some(453)), "Home and End");
        assert_eq!((key(0x48, true), key(0x48, false), linux_key(0x48, false, true)), (Some(103), Some(103), Some(9)), "Up and 8");
        assert_eq!([0x52, 0x4f, 0x4c, 0x49].map(|s| linux_key(s, false, true)), [Some(11), Some(2), Some(6), Some(10)], "0 1 5 9");
        assert_eq!((key(0x5b, true), key(0, false)), (None, None), "Windows");
        // Nothing hangs up (107, 62), whatever is pressed.
        for scan in 0..=255 {
            for (extended, digits) in [(false, false), (false, true), (true, false)] {
                assert!(!matches!(linux_key(scan, extended, digits), Some(62 | 107)), "{scan:#x}");
            }
        }
    }
}
