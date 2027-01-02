//! zeroemu.app (scripts/build-app.sh): started from Finder, the Dock, Launchpad or
//! Spotlight, zeroemu has no terminal. What it would print goes to a log file, and what
//! keeps a device from starting is said in an alert. Run from a terminal, even from
//! inside the bundle, it behaves as it always does. zeroemu.exe opened from Explorer is
//! the same.

use std::path::{Path, PathBuf};

/// Whether LaunchServices started this process from zeroemu.app: the binary is the
/// bundle's, its parent is launchd, which a shell or a script running the bundle's
/// binary never is, and nothing reads what it prints. On Windows, whether Explorer, or
/// another zeroemu's `open_list`, did: a program for the console gets one of its own then,
/// or none, where a shell shares its own.
pub fn opened_as_app() -> bool {
    #[cfg(target_os = "macos")]
    {
        static APP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *APP.get_or_init(|| {
            let in_bundle = std::env::current_exe().is_ok_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS/"));
            in_bundle && unsafe { libc::getppid() == 1 && libc::isatty(2) == 0 }
        })
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType};
        use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetStdHandle, STD_ERROR_HANDLE};
        // Asked once: start_log lets the console go.
        static APP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *APP.get_or_init(|| unsafe {
            let mut on_it = [0; 2];
            let alone = GetConsoleProcessList(on_it.as_mut_ptr(), 2) <= 1;
            alone && !matches!(GetFileType(GetStdHandle(STD_ERROR_HANDLE)), FILE_TYPE_DISK | FILE_TYPE_PIPE)
        })
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    false
}

/// zeroemu's arguments, without the one LaunchServices may put first for an app it
/// opens (`-psn_0_12345`, the old Carbon process serial number), which means nothing
/// to zeroemu.
pub fn args() -> impl Iterator<Item = String> {
    let mut args = std::env::args().skip(1).peekable();
    if opened_as_app() {
        args.next_if(|a| launch_services_arg(a));
    }
    args
}

fn launch_services_arg(arg: &str) -> bool {
    arg.starts_with("-psn_")
}

/// Where the app's output goes, where Console looks for apps' logs:
/// ~/Library/Logs/zeroemu/zeroemu.log, with the run before's beside it. On Windows, with
/// the devices. The list and each device it starts have a zeroemu of their own, and so a
/// log (`take_log`).
#[cfg(unix)]
fn log_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Logs/zeroemu/zeroemu.log"))
}

#[cfg(windows)]
fn log_path() -> Option<PathBuf> {
    Some(crate::data_dirs()?.0.join("zeroemu.log"))
}

/// What says that the log is this zeroemu's, while it has it.
static LOG_LOCK: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);

/// A log no running zeroemu writes to, and its lock: `first`, or else zeroemu-2.log and
/// so on beside it. What it held is kept as zeroemu.previous.log (zeroemu-2.previous.log).
/// An empty one held nothing: another zeroemu is between the renaming and the new log, or
/// ended there, and what it renamed is the last run's.
fn take_log(first: &Path) -> Option<(PathBuf, std::fs::File)> {
    let locked = |path: &Path| {
        let file = open_lock(path).ok()?;
        crate::hostfile::try_lock(&file).ok()?;
        // Another zeroemu may have renamed it meanwhile, and have the log there now.
        crate::devices::same_file(&file, path).ok()?.then_some(file)
    };
    (1..100).find_map(|n| {
        let path = if n == 1 { first.to_path_buf() } else { first.with_file_name(format!("zeroemu-{n}.log")) };
        let was = locked(&path)?;
        if was.metadata().is_ok_and(|m| m.len() == 0) {
            return Some((path, was));
        }
        let _ = std::fs::rename(&path, path.with_extension("previous.log"));
        let now = locked(&path)?;
        Some((path, now))
    })
}

/// Sends stdout and stderr to a log of this zeroemu's own, keeping the last run's as
/// zeroemu.previous.log. Returns the log's path, or None if it can't be written, when
/// what zeroemu prints goes nowhere, as it did.
pub fn start_log() -> Option<PathBuf> {
    // The console that came with it, an empty window, goes either way.
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Console::FreeConsole()
    };
    let (path, mine) = take_log(&log_path()?)?;
    *LOG_LOCK.lock().unwrap() = Some(mine);
    let file = std::fs::OpenOptions::new().append(true).open(&path).ok()?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::dup2(file.as_raw_fd(), 1);
            libc::dup2(file.as_raw_fd(), 2);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::IntoRawHandle;
        use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
        let file = file.into_raw_handle();
        unsafe {
            SetStdHandle(STD_OUTPUT_HANDLE, file);
            SetStdHandle(STD_ERROR_HANDLE, file);
        }
    }
    eprintln!("zeroemu {}, opened as an app", env!("CARGO_PKG_VERSION"));
    Some(path)
}

/// The bundle this zeroemu runs from: <x>.app, three folders up from the binary.
#[cfg_attr(windows, allow(dead_code))]
pub fn bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let bundle = exe.parent()?.parent()?.parent()?;
    (bundle.extension()? == "app").then(|| bundle.to_path_buf())
}

// ---- Which zeroemu shows the list of devices ----
//
// One zeroemu at a time shows the list, and holds zeroemu-list.lock beside its
// application data while it does, with its process id in it. The devices it starts run
// in zeroemus of their own, which find it by that lock (File > Show Device List).

fn list_lock_path() -> Option<PathBuf> {
    Some(crate::data_dirs()?.0.with_file_name("zeroemu-list.lock"))
}

pub(crate) fn open_lock(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)
}

/// The process id the zeroemu holding the lock wrote, if it has yet.
fn holder(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The list's lock, which the zeroemu showing the list holds until it drops it.
pub struct ListLock(std::fs::File);

impl Drop for ListLock {
    fn drop(&mut self) {
        let _ = self.0.set_len(0);
    }
}

/// Why this zeroemu isn't to show the list.
#[derive(Debug)]
pub enum NoList {
    /// Another shows it: its process id, if it said.
    Shown(Option<u32>),
    /// The lock can't be had: with a list shown all the same, others would show more, and
    /// devices couldn't find any of them. Devices have locks beside this one too.
    Failed(String),
}

/// Takes the list's lock for this zeroemu, which is to show the list. Tries for half a
/// second: one looking whether a list shows (`list_shown_by`) holds the lock for a moment.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub fn hold_list() -> Result<ListLock, NoList> {
    match list_lock_path() {
        Some(path) => hold_at(&path, 10),
        None => Err(NoList::Failed(format!("{} isn't set, so there's nowhere to keep them.", if cfg!(windows) { "LOCALAPPDATA" } else { "HOME" }))),
    }
}

fn hold_at(path: &Path, tries: u32) -> Result<ListLock, NoList> {
    use std::io::Write;
    let failed = |e: std::io::Error| NoList::Failed(format!("{}: {e}", path.display()));
    let mut file = open_lock(path).map_err(failed)?;
    for i in 1..=tries {
        match crate::hostfile::try_lock(&file) {
            Ok(()) => {
                let _ = file.set_len(0).and_then(|()| write!(file, "{}", std::process::id()));
                return Ok(ListLock(file));
            }
            Err(std::fs::TryLockError::WouldBlock) if i < tries => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => return Err(failed(e)),
        }
    }
    Err(NoList::Shown(holder(path)))
}

/// A device's New Device is asked of the list, as the form is the list's, by this file
/// beside its lock. So it isn't lost on a list that is opening, has a message up, or closes.
fn asked_path() -> Option<PathBuf> {
    Some(crate::data_dirs()?.0.with_file_name("zeroemu-new-device"))
}

/// Has the list open its form for a new device: the one that shows, whose process id this
/// returns if it said, or one opened now. The file is there before the look at the lock,
/// and a list that closes looks for it after letting the lock go (`list_closed`): one of
/// the two sees the other.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub fn ask_for_new() -> Result<Option<u32>, String> {
    let path = asked_path().ok_or("there's nowhere that devices are kept")?;
    open_lock(&path).and_then(|f| f.set_modified(std::time::SystemTime::now())).map_err(|e| format!("{}: {e}", path.display()))?;
    match list_shown_by() {
        Some(pid) => Ok(pid),
        None => open_list().map(|()| None),
    }
}

/// For the list: whether New Device was asked for since it last looked.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub fn new_asked() -> bool {
    asked_path().is_some_and(|p| asked_at(&p) && std::fs::remove_file(p).is_ok())
}

/// Not long ago: what a list that never came up left isn't for one opened much later.
fn asked_at(path: &Path) -> bool {
    let at = std::fs::metadata(path).and_then(|m| m.modified());
    at.is_ok_and(|at| at.elapsed().is_ok_and(|e| e < std::time::Duration::from_secs(60)))
}

/// The list is closed, and `lock` let go. New Device asked for meanwhile opens it again.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub fn list_closed(lock: ListLock) {
    drop(lock);
    if asked_path().is_some_and(|p| asked_at(&p))
        && let Err(e) = open_list()
    {
        eprintln!("zeroemu: the list of devices didn't open: {e}");
    }
}

/// Whether another zeroemu shows the list: Some, with its process id if it said.
/// Shared, so that two zeroemus looking at once (two devices closed together) don't
/// each take the other for a list.
pub fn list_shown_by() -> Option<Option<u32>> {
    shown_at(&list_lock_path()?)
}

fn shown_at(path: &Path) -> Option<Option<u32>> {
    let file = open_lock(path).ok()?;
    match crate::hostfile::try_lock_shared(&file) {
        Err(std::fs::TryLockError::WouldBlock) => Some(holder(path)),
        Ok(()) | Err(std::fs::TryLockError::Error(_)) => None,
    }
}

/// The device of a zeroemu the list started stopped, not by Quit: the list again,
/// brought forward if a zeroemu shows it still, or else opened in one of its own, as
/// this one's VM can't be made again. Two lists opened at once (two devices closed
/// together) end as one: the second to start finds the first's lock.
pub fn back_to_list() {
    if let Some(pid) = list_shown_by() {
        pid.into_iter().for_each(crate::gpu::activate_device_list);
        // One that is closing has its lock a moment longer than its window.
        std::thread::sleep(std::time::Duration::from_millis(500));
        if list_shown_by().is_some() {
            return;
        }
    }
    // This one is done: the next may have its log.
    LOG_LOCK.lock().unwrap().take();
    if let Err(e) = open_list() {
        eprintln!("zeroemu: the list of devices didn't open: {e}");
    }
}

/// Opens the app's list of devices in a zeroemu of its own, as this one runs a device,
/// or is about to exit.
pub fn open_list() -> Result<(), String> {
    open_another(&[])
}

/// What the list gives a zeroemu it starts a device in, before --device: that one goes
/// back to the list when its window is closed (`back_to_list`).
pub const FROM_LIST: &str = "--from-list";

/// Starts a device of the list in a zeroemu of its own: a process runs one device, as
/// Hypervisor.framework gives it one VM, and the list stays, to start others.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub fn start_device(id: &str) -> Result<(), String> {
    // A unit test's would be the test again.
    if !cfg!(test) {
        // By id, which --device takes as such: a name may be another device's id.
        open_another(&[FROM_LIST, "--device", &format!("id:{id}")])?;
    }
    starting().add(id);
    Ok(())
}

/// Opens another zeroemu.app with these arguments, as `open -n` does. What this one was
/// given of HOME, the SDK's variables and ZEROEMU_*'s goes with it, as LaunchServices
/// would give it launchd's: a test's scratch HOME and its FIFOs.
#[cfg(not(windows))]
fn open_another(args: &[&str]) -> Result<(), String> {
    let bundle = bundle().ok_or("zeroemu isn't running from zeroemu.app")?;
    open_bundle(&bundle, args)
}

#[cfg(not(windows))]
pub fn open_bundle(bundle: &Path, args: &[&str]) -> Result<(), String> {
    let mut open = std::process::Command::new("/usr/bin/open");
    open.arg("-n");
    if crate::gpu::in_background() {
        open.arg("-g"); // or LaunchServices brings it forward
    }
    for (k, v) in std::env::vars_os() {
        let name = k.to_string_lossy();
        if name.starts_with("ZEROEMU_") || ["HOME", "ANDROID_HOME", "ANDROID_SDK_ROOT"].contains(&&*name) {
            let mut pair = k.clone();
            pair.push("=");
            pair.push(&v);
            open.arg("--env").arg(pair);
        }
    }
    open.arg(bundle);
    if !args.is_empty() {
        open.arg("--args").args(args);
    }
    match open.status() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("open -n {} exited with {s}", bundle.display())),
        Err(e) => Err(format!("/usr/bin/open: {e}")),
    }
}

/// Opens another zeroemu with these arguments, as Explorer would.
#[cfg(windows)]
fn open_another(args: &[&str]) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::System::Threading::DETACHED_PROCESS;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let other = Command::new(&exe)
        .args(args)
        .creation_flags(DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{}: {e}", exe.display()))?;
    // This one is in use, so it may say who comes forward next.
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(other.id()) };
    Ok(())
}

/// Where zeroemus write down the places their windows take as they open
/// (gpu/place.rs), beside the application data, as the list's lock is.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub fn places_path() -> Option<PathBuf> {
    Some(crate::data_dirs()?.0.with_file_name("zeroemu-windows.lock"))
}

/// Devices this zeroemu started, from its list or its menu, whose zeroemus haven't got as
/// far as holding their /data, which is when they show as running
/// (devices::Device::running): not to be started again meanwhile.
#[derive(Default)]
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub struct Starting(Vec<(String, std::time::Instant)>);

static STARTING: std::sync::Mutex<Starting> = std::sync::Mutex::new(Starting(Vec::new()));

pub fn starting() -> std::sync::MutexGuard<'static, Starting> {
    STARTING.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
impl Starting {
    /// One that isn't running by now has failed, and said why itself: it may be started
    /// again. A zeroemu takes a second or two to get there, or several on a busy host.
    const LONGEST: std::time::Duration = std::time::Duration::from_secs(20);

    pub fn add(&mut self, id: &str) {
        self.0.push((id.to_string(), std::time::Instant::now()));
    }

    pub fn has(&self, id: &str) -> bool {
        self.0.iter().any(|(i, _)| i == id)
    }

    /// Forgets the devices that run now, or have had their time. Whether any was.
    pub fn settle(&mut self, runs: impl Fn(&str) -> bool) -> bool {
        let before = self.0.len();
        self.0.retain(|(id, since)| !runs(id) && since.elapsed() < Self::LONGEST);
        self.0.len() != before
    }
}

/// Why a boot of zeroemu.app ended that nobody asked to end, for an alert: None for a
/// quit, a power off, or a restart asked for in Android (its power menu's Restart is
/// "userrequested") or with `adb reboot` (no target), which zeroemu takes as a power
/// off. `code` is the boot's exit code, `reboot` what Android asked to restart into.
pub fn stopped_by_itself(code: i32, reboot: Option<&str>) -> Option<String> {
    match reboot {
        _ if code == 0 => None,
        Some("" | "userrequested") => None,
        Some(target) => Some(format!(
            "Android asked to restart into \"{target}\", as it does when a core part of it keeps crashing, \
             and zeroemu stops then. The log has init's account of it."
        )),
        None if code > 128 => Some(format!("Android's init was killed by signal {}.", code - 128)),
        None => Some(format!("Android's init exited with status {code}.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_launch_services_arguments_are_dropped() {
        assert!(launch_services_arg("-psn_0_1234567"));
        assert!(!launch_services_arg("--ephemeral"));
        assert!(!launch_services_arg("-psn"));
    }

    #[test]
    fn only_a_stop_nobody_asked_for_is_explained() {
        assert_eq!(stopped_by_itself(0, None), None);
        assert_eq!(stopped_by_itself(1, Some("userrequested")), None);
        assert_eq!(stopped_by_itself(1, Some("")), None);
        assert!(stopped_by_itself(1, Some("bootloader")).is_some_and(|w| w.contains("\"bootloader\"")));
        assert!(stopped_by_itself(137, None).is_some_and(|w| w.contains("signal 9")));
        assert!(stopped_by_itself(3, None).is_some_and(|w| w.contains("status 3")));
    }

    #[test]
    fn a_device_is_starting_until_it_runs_or_has_had_its_time() {
        let mut s = Starting::default();
        s.add("a");
        s.add("b");
        assert!(!s.settle(|_| false) && s.has("a") && s.has("b"));
        assert!(s.settle(|id| id == "a") && !s.has("a") && s.has("b"));
        s.0[0].1 -= Starting::LONGEST;
        assert!(s.settle(|_| false) && !s.has("b"));
    }

    #[test]
    fn each_zeroemu_has_a_log_of_its_own_and_keeps_the_last_runs() {
        let dir = lock_path("logs").with_file_name("logs");
        let first = dir.join("zeroemu.log");
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        let write = |path: &Path, text: &str| std::fs::write(path, text).unwrap();
        let (list, held) = take_log(&first).unwrap();
        write(&list, "list");
        let (a, held_a) = take_log(&first).unwrap();
        write(&a, "a");
        let (b, _held_b) = take_log(&first).unwrap();
        assert_eq!((&list, &a, &b), (&first, &dir.join("zeroemu-2.log"), &dir.join("zeroemu-3.log")));
        assert_eq!((read("zeroemu.log"), read("zeroemu-2.log")), ("list".into(), "a".into()), "nobody else's is touched");
        // Free once its zeroemu is gone, and what it had is kept.
        drop(held_a);
        assert_eq!(take_log(&first).unwrap().0, a);
        drop(held);
        assert_eq!(take_log(&first).unwrap().0, first);
        assert_eq!((read("zeroemu.previous.log"), read("zeroemu-2.previous.log")), ("list".into(), "a".into()));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn a_log_being_made_keeps_the_last_runs() {
        let dir = lock_path("rotate").with_file_name("logs");
        let first = dir.join("zeroemu.log");
        std::fs::create_dir_all(&dir).unwrap();
        let was = dir.join("zeroemu.previous.log");
        // Renamed by one that hasn't made its own yet.
        std::fs::write(&was, "last run").unwrap();
        let (path, _held) = take_log(&first).unwrap();
        assert_eq!((path, std::fs::read_to_string(&was).unwrap()), (first.clone(), "last run".into()));
        // And that one goes on to the next.
        assert_eq!(take_log(&first).unwrap().0, dir.join("zeroemu-2.log"));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn new_device_is_asked_for_only_just_now() {
        let path = lock_path("asked");
        assert!(!asked_at(&path));
        let file = open_lock(&path).unwrap();
        assert!(asked_at(&path));
        file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(600)).unwrap();
        assert!(!asked_at(&path));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn lock_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("zeroemu-list-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("list.lock")
    }

    #[test]
    fn the_list_shows_while_its_lock_is_held_and_not_after() {
        let path = lock_path("held");
        assert_eq!(shown_at(&path), None);
        let held = hold_at(&path, 1).unwrap();
        // A second list finds the first, and which zeroemu shows it.
        assert_eq!(shown_at(&path), Some(Some(std::process::id())));
        assert!(matches!(hold_at(&path, 2), Err(NoList::Shown(Some(pid))) if pid == std::process::id()));
        // Closed, or started a device: no list shows, and the next may.
        drop(held);
        assert_eq!(holder(&path), None);
        assert_eq!(shown_at(&path), None);
        assert!(hold_at(&path, 1).is_ok());
        // No lock to be had, here for a file in the folder's place: no list, and why.
        let under_a_file = path.join("list.lock");
        assert!(matches!(hold_at(&under_a_file, 1), Err(NoList::Failed(why)) if why.contains("list.lock")));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn zeroemus_looking_at_once_dont_take_each_other_for_a_list() {
        let path = lock_path("look");
        let looking = open_lock(&path).unwrap();
        crate::hostfile::try_lock_shared(&looking).unwrap();
        assert_eq!(shown_at(&path), None);
        // A list starting while one looks waits the look out.
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            drop(looking);
        });
        assert!(hold_at(&path, 10).is_ok());
        release.join().unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
