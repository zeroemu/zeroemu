//! The menu: all that the Mac has in its menu bar, in one menu that the bar's first
//! button opens, as do a right click on the bar or the phone's body and Alt+Space. And
//! the bar's Location menu, which is a part of it. An item is known by its number, as
//! on the Mac by its tag. What is chosen is saved in the device's settings
//! (devices::save_chosen, choose_location).

use super::super::form;
use super::super::frames::{self, FRAMES, FrameChoice, Size};
use super::*;
use crate::location::{self, Kind, PRESETS, Source};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_DOWN, VK_F11, VK_LEFT, VK_MENU, VK_OEM_4, VK_RIGHT, VK_SHIFT, VK_UP};

/// Items' numbers. Those of actions are their tags, from 1.
const MINIMIZE: i64 = 100;
const CLOSE: i64 = 101;
const ABOUT: i64 = 102;
const HELP: i64 = 103;
const GAPS: i64 = 104;
const FOLDER: i64 = 105;
const FULL_SCREEN: i64 = 106;
const TOOLBAR: i64 = 107;
const BUTTONS: i64 = 108;
const LIST: i64 = 109;
const QUIT_ALL: i64 = 110;
const NEW_DEVICE: i64 = 111;
const OFF: i64 = 200;
const CUSTOM: i64 = 201;
const PRESET: i64 = 300;
const NO_FRAME: i64 = 500;
const HOLE: i64 = 501;
const FRAME: i64 = 600;
const SIZE: i64 = 700;
/// The devices of the Start Device menu, by their place in STARTS.
const START: i64 = 1000;

const HELP_PAGE: &str = "https://github.com/zeroemu/zeroemu#readme";
const GAPS_PAGE: &str = "https://github.com/zeroemu/zeroemu/blob/main/docs/KNOWN-GAPS.md";

pub(super) struct Menu(pub HMENU);

impl Menu {
    pub fn new() -> Menu {
        Menu(unsafe { CreatePopupMenu() })
    }

    pub fn add(&self, id: i64, title: &str, checked: bool, enabled: bool) {
        // An & would underline the next letter.
        let title = wide(&title.replace('&', "&&"));
        let how = MF_STRING | if checked { MF_CHECKED } else { 0 } | if enabled { 0 } else { MF_GRAYED };
        unsafe { AppendMenuW(self.0, how, id as usize, title.as_ptr()) };
    }

    fn item(&self, id: i64, title: &str) {
        self.add(id, title, false, true);
    }

    /// One with its shortcut, if it has one.
    fn keyed(&self, id: i64, title: &str, checked: bool) {
        let keys = shortcut_of(id).map(|s| format!("\t{}", s.shown())).unwrap_or_default();
        self.add(id, &format!("{title}{keys}"), checked, true);
    }

    fn action(&self, a: Action) {
        self.keyed(a.tag(), a.title(), false);
    }

    pub fn line(&self) {
        unsafe { AppendMenuW(self.0, MF_SEPARATOR, 0, null()) };
    }

    /// `menu` is this one's from here on.
    fn submenu(&self, title: &str, menu: Menu) {
        let title = wide(title);
        unsafe { AppendMenuW(self.0, MF_POPUP, menu.0 as usize, title.as_ptr()) };
    }
}

fn location_menu() -> Menu {
    let m = Menu::new();
    let now = location::current();
    m.add(OFF, "None", now == Source::Off, true);
    m.add(CUSTOM, "Custom Location…", matches!(now, Source::Point { .. }), true);
    for routes in [false, true] {
        m.line();
        for (p, id) in PRESETS.iter().zip(PRESET..).filter(|(p, _)| matches!(p.kind, Kind::Route { .. }) == routes) {
            m.add(id, p.name, now == Source::Preset(p.id), true);
        }
    }
    m
}

fn frame_menu() -> Menu {
    let m = Menu::new();
    let look = frames::look();
    let now = look.shown(display());
    m.add(NO_FRAME, "None", now.is_none(), true);
    let mut maker = "";
    for (f, id) in FRAMES.iter().zip(FRAME..) {
        if f.maker != maker {
            m.line();
            maker = f.maker;
        }
        m.add(id, f.name, now.is_some_and(|n| n.id == f.id), f.fits(display()));
    }
    m.line();
    m.add(HOLE, "Show Punch Hole", now.is_some() && look.hole, now.is_some());
    m
}

fn size_menu() -> Menu {
    let m = Menu::new();
    for (s, id) in Size::ALL.into_iter().zip(SIZE..) {
        m.keyed(id, s.title(), GIVEN.get() == Some(s) && !FULL.get());
    }
    m
}

thread_local! {
    /// The ids of the devices in the Start Device menu made last.
    static STARTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// The list's devices: one that runs has a checkmark, and comes forward when chosen.
fn start_menu(devices: Vec<form::StartItem>) -> Menu {
    let m = Menu::new();
    if devices.is_empty() {
        m.add(0, "No Devices", false, false);
    }
    for (d, id) in devices.iter().zip(START..) {
        m.add(id, &d.name, d.running, d.can);
    }
    STARTS.set(devices.into_iter().map(|d| d.id).collect());
    m
}

fn start(id: &str) {
    if let Err(e) = form::start_or_show(id, |pid| activate(pid, "zeroemu")) {
        eprintln!("zeroemu: the device didn't start: {e}");
        notice("The device didn't start");
    }
}

/// The list's form, as it would hold up the device here: in the list that shows already,
/// or in one opened for it.
fn new_device() {
    match crate::app::ask_for_new() {
        Ok(pid) => pid.into_iter().for_each(activate_list),
        Err(e) => {
            eprintln!("zeroemu: the list of devices didn't open: {e}");
            notice("The list of devices didn't open");
        }
    }
}

fn whole() -> Menu {
    use Action::*;
    let m = Menu::new();
    let of = |title: &str, actions: &[Action]| {
        let s = Menu::new();
        actions.iter().for_each(|&a| s.action(a));
        m.submenu(title, s);
    };
    [Back, Home, Recents].iter().for_each(|&a| m.action(a));
    m.line();
    [Notifications, Settings].iter().for_each(|&a| m.action(a));
    m.line();
    of("Volume", &[VolumeUp, VolumeDown, Mute]);
    of("Power", &[Power, Lock, PowerMenu]);
    of("Rotate", &[RotateLeft, RotateRight]);
    m.submenu("Location", location_menu());
    m.line();
    m.action(Screenshot);
    m.item(FOLDER, "Open Screenshots Folder");
    m.action(AndroidScreenshot);
    m.line();
    m.submenu("Phone Frame", frame_menu());
    m.submenu("Window Size", size_menu());
    m.keyed(FULL_SCREEN, "Full Screen", FULL.get());
    m.keyed(TOOLBAR, "Show Buttons", tools().shown);
    m.item(BUTTONS, "Choose Buttons…");
    m.item(MINIMIZE, "Minimize");
    m.line();
    m.item(NEW_DEVICE, "New Device…");
    m.submenu("Start Device", start_menu(form::start_items()));
    m.keyed(LIST, "Show Device List", false);
    let help = Menu::new();
    help.item(HELP, "zeroemu Help");
    help.item(GAPS, "Known Gaps");
    help.line();
    help.item(ABOUT, "About zeroemu");
    m.submenu("Help", help);
    m.item(CLOSE, "Shut Down and Close\tAlt+F4");
    // Closing the window goes back to the list, if that opened it.
    if crate::app::opened_as_app() {
        m.item(QUIT_ALL, "Shut Down and Quit zeroemu");
    }
    m
}

thread_local! {
    /// The button whose menu closed last, and when (GetTickCount).
    static LAST: Cell<Option<(Button, u32)>> = const { Cell::new(None) };
}

/// Whether the press of `b` at `time` is the one that closed its menu: Windows closes a
/// menu for a press anywhere else, and then has the press do what it would have.
pub(super) fn closed_by(b: Button, time: u32) -> bool {
    LAST.take().is_some_and(|(last, closed)| last == b && time.wrapping_sub(closed) as i32 <= 30)
}

/// Opens the menu under `under`, one of the bar's buttons, or at `at` on the screen, and
/// does what is chosen. Returns once it's closed; the window is drawn meanwhile.
pub(super) fn open(win: HWND, under: Button, at: Option<(i32, i32)>) {
    if MENU_UP.replace(true) {
        return;
    }
    let_go();
    let menu = if under == Button::Location { location_menu() } else { whole() };
    let r = with_drawing(|d| d.layout.button(under)).unwrap_or_default();
    let mut p = POINT { x: r.x, y: r.y + r.h };
    unsafe { ClientToScreen(win, &mut p) };
    let (x, y) = at.unwrap_or((p.x, p.y));
    if at.is_none() {
        OPEN.set(Some(under));
        draw_bar();
    }
    let id = unsafe {
        // Without this a click elsewhere wouldn't close it.
        SetForegroundWindow(win);
        let id = TrackPopupMenuEx(menu.0, TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN, x, y, win, null());
        DestroyMenu(menu.0); // and its submenus
        id
    };
    MENU_UP.set(false);
    LAST.set(OPEN.take().filter(|_| id == 0).map(|b| (b, unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount() })));
    HOVER.set(None);
    draw_bar();
    if id != 0 {
        chosen(win, id as i64);
    }
}

/// Does what the item `id` is for.
pub(super) fn chosen(win: HWND, id: i64) {
    let within = |from: i64, n: usize| usize::try_from(id - from).ok().filter(|&i| i < n);
    if let Some(a) = Action::from_tag(id) {
        controls::perform(a);
    } else if let Some(i) = within(PRESET, PRESETS.len()) {
        go_to(Source::Preset(PRESETS[i].id));
    } else if let Some(i) = within(FRAME, FRAMES.len()) {
        dress(id, Some(&FRAMES[i]));
    } else if let Some(i) = within(SIZE, Size::ALL.len()) {
        let size = Size::ALL[i];
        give_size(win, size);
        saved("size", crate::devices::save_chosen(move |s| s.size = Some(size)));
    } else if let Some(device) = usize::try_from(id - START).ok().and_then(|i| STARTS.with_borrow(|s| s.get(i).cloned())) {
        start(&device);
    } else {
        match id {
            MINIMIZE => unsafe {
                ShowWindow(win, SW_MINIMIZE);
            },
            CLOSE => unsafe {
                PostMessageW(win, WM_CLOSE, 0, 0);
            },
            ABOUT => about(),
            HELP => visit(HELP_PAGE),
            GAPS => visit(GAPS_PAGE),
            FOLDER => visit(&screenshot_folder().to_string_lossy()),
            OFF => go_to(Source::Off),
            CUSTOM => dialog::ask(win),
            FULL_SCREEN => set_full(win, !FULL.get()),
            TOOLBAR => {
                let show = !tools().shown;
                saved("choice", set_tools(win, |t| t.shown = show));
            }
            BUTTONS => buttons::choose(win),
            LIST => show_list(),
            NEW_DEVICE => new_device(),
            QUIT_ALL => quit(),
            NO_FRAME | HOLE => dress(id, None),
            _ => {}
        }
    }
}

pub(super) fn go_to(source: Source) {
    saved("location", crate::devices::choose_location(source));
}

fn dress(id: i64, frame: Option<&'static frames::Frame>) {
    let mut look = frames::look();
    match id {
        HOLE => look.hole = !look.hole,
        _ => look.frame = frame,
    }
    let choice = look.frame.map_or(FrameChoice::None, FrameChoice::Phone);
    super::super::set_look(look);
    saved("frame", crate::devices::save_chosen(move |s| if id == HOLE { s.punch_hole = Some(look.hole) } else { s.frame = Some(choice) }));
}

pub(super) fn saved(what: &str, r: Result<(), String>) {
    if let Err(e) = r {
        eprintln!("zeroemu: the {what} wasn't saved: {e}");
        notice(&format!("The {what} wasn't saved"));
    }
}

/// The list of devices, beside this one: the one another zeroemu shows, or a new one.
fn show_list() {
    match crate::app::list_shown_by() {
        Some(pid) => pid.into_iter().for_each(activate_list),
        None => {
            if let Err(e) = crate::app::open_list() {
                eprintln!("zeroemu: the list of devices didn't open: {e}");
                notice("The list of devices didn't open");
            }
        }
    }
}

/// On a thread of its own: it would keep zeroemu from ending.
fn about() {
    let text = wide(&format!("zeroemu {}\n\nRuns Android's own system image with no guest kernel.\nhttps://github.com/zeroemu/zeroemu", env!("CARGO_PKG_VERSION")));
    let title = wide("About zeroemu");
    let _ = std::thread::Builder::new().name("about".into()).spawn(move || unsafe {
        MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_SETFOREGROUND);
    });
}

/// The menu's shortcuts are the Mac's letters with Ctrl and Shift, as Android's apps have
/// those with Ctrl alone; arrows are with Ctrl and Alt, as Ctrl and Shift select text.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Shortcut {
    vk: u16,
    key: &'static str,
    with: With,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum With {
    CtrlShift,
    CtrlAlt,
    Nothing,
}

impl Shortcut {
    fn shown(&self) -> String {
        let with = match self.with {
            With::CtrlShift => "Ctrl+Shift+",
            With::CtrlAlt => "Ctrl+Alt+",
            With::Nothing => "",
        };
        format!("{with}{}", self.key)
    }
}

fn shortcut_of(id: i64) -> Option<Shortcut> {
    let of = |vk: u16, key, alt| Some(Shortcut { vk, key, with: if alt { With::CtrlAlt } else { With::CtrlShift } });
    if let Some(a) = Action::from_tag(id) {
        return match a {
            Action::Back => of(VK_OEM_4, "[", false),
            Action::Home => of(b'H' as u16, "H", false),
            Action::Recents => of(b'R' as u16, "R", false),
            Action::Notifications => of(b'N' as u16, "N", false),
            Action::Settings => of(b'I' as u16, "I", false),
            Action::Power => of(b'P' as u16, "P", false),
            Action::Lock => of(b'L' as u16, "L", false),
            Action::Screenshot => of(b'S' as u16, "S", false),
            Action::VolumeUp => of(VK_UP, "Up", true),
            Action::VolumeDown => of(VK_DOWN, "Down", true),
            Action::RotateLeft => of(VK_LEFT, "Left", true),
            Action::RotateRight => of(VK_RIGHT, "Right", true),
            Action::Mute | Action::PowerMenu | Action::AndroidScreenshot => None,
        };
    }
    match id {
        FULL_SCREEN => return Some(Shortcut { vk: VK_F11, key: "F11", with: With::Nothing }),
        TOOLBAR => return of(b'T' as u16, "T", false),
        LIST => return of(b'D' as u16, "D", false),
        _ => {}
    }
    match id - SIZE {
        0 => of(b'1' as u16, "1", false),
        1 => of(b'2' as u16, "2", false),
        2 => of(b'3' as u16, "3", false),
        3 => of(b'4' as u16, "4", false),
        _ => None,
    }
}

/// The item that the key `vk` is the shortcut of, with what is held down now.
pub(super) fn of_key(vk: u16) -> Option<i64> {
    let held = |k: u16| unsafe { GetKeyState(k as i32) } < 0;
    let (ctrl, shift, alt) = (held(VK_CONTROL), held(VK_SHIFT), held(VK_MENU));
    let with = match (ctrl, shift, alt) {
        (true, true, false) => With::CtrlShift,
        (true, false, true) => With::CtrlAlt,
        (false, false, false) => With::Nothing,
        _ => return None,
    };
    ids_with_keys().find(|&id| shortcut_of(id).is_some_and(|s| s.vk == vk && s.with == with))
}

/// The items that may have shortcuts.
fn ids_with_keys() -> impl Iterator<Item = i64> {
    Action::ALL.iter().map(|a| a.tag()).chain([FULL_SCREEN, TOOLBAR, LIST]).chain(SIZE..SIZE + Size::ALL.len() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_shortcut_and_number_is_one_item_s() {
        let keys: Vec<Shortcut> = ids_with_keys().filter_map(shortcut_of).collect();
        for (i, k) in keys.iter().enumerate() {
            assert!(!keys[..i].contains(k), "{k:?} twice");
        }
        // As the Mac's: whatever has one there has one here.
        assert!(Action::ALL.iter().all(|a| a.shortcut().is_some() == shortcut_of(a.tag()).is_some()));
        assert!(Action::ALL.len() < MINIMIZE as usize && PRESETS.len() < 200 && FRAMES.len() < 100);
    }

    #[test]
    fn shortcuts_are_known_by_what_is_held() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetKeyboardState;
        let holding = |keys: &[u16], vk: u16| {
            let mut state = [0u8; 256];
            keys.iter().for_each(|&k| state[k as usize] = 0x80);
            unsafe { SetKeyboardState(state.as_ptr()) };
            of_key(vk)
        };
        let s = b'S' as u16;
        assert_eq!(holding(&[VK_CONTROL, VK_SHIFT], s), Some(Action::Screenshot.tag()));
        assert_eq!(holding(&[VK_CONTROL, VK_SHIFT], b'4' as u16), Some(SIZE + 3));
        assert_eq!(holding(&[VK_CONTROL, VK_MENU], VK_LEFT), Some(Action::RotateLeft.tag()));
        assert_eq!((holding(&[], VK_F11), holding(&[VK_SHIFT], VK_F11)), (Some(FULL_SCREEN), None));
        // These are Android's.
        assert_eq!((holding(&[VK_CONTROL], s), holding(&[VK_SHIFT], s), holding(&[], s)), (None, None, None));
        assert_eq!((holding(&[VK_CONTROL, VK_SHIFT], VK_LEFT), holding(&[VK_CONTROL, VK_MENU], s)), (None, None));
    }

    #[test]
    fn a_press_that_closed_a_menu_doesnt_open_it_again() {
        let closed = |at| LAST.set(Some((Button::Menu, at)));
        closed(5000);
        assert!(closed_by(Button::Menu, 4990), "the press came first, then the menu closed");
        assert!(!closed_by(Button::Menu, 4990), "once");
        closed(5000);
        assert!(!closed_by(Button::Menu, 5200), "another press");
        closed(5000);
        assert!(!closed_by(Button::Location, 4990), "another button: its menu opens");
        closed(5);
        assert!(closed_by(Button::Menu, u32::MAX - 3), "the clock wrapped");
    }

    #[test]
    fn every_menu_is_made() {
        let count = |m: &Menu| unsafe { GetMenuItemCount(m.0) };
        for (m, n) in [(location_menu(), PRESETS.len() + 4), (size_menu(), 4)] {
            assert_eq!(count(&m) as usize, n);
            unsafe { DestroyMenu(m.0) };
        }
        let item = |name: &str, running, can| form::StartItem { id: format!("id-{name}"), name: name.into(), running, can };
        let m = start_menu(vec![item("A", true, true), item("B", false, false)]);
        let state = |id: i64| unsafe { GetMenuState(m.0, id as u32, MF_BYCOMMAND) };
        assert_eq!((count(&m), state(START) & MF_CHECKED != 0, state(START + 1) & MF_GRAYED != 0), (2, true, true));
        assert_eq!(STARTS.take(), ["id-A", "id-B"]);
        unsafe { DestroyMenu(m.0) };
        let m = whole();
        assert!(count(&m) > 17 && unsafe { GetMenuState(m.0, CLOSE as u32, MF_BYCOMMAND) } != u32::MAX);
        unsafe { DestroyMenu(m.0) };
    }
}
