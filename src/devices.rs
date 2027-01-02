//! Devices, as zeroemu.app lists them and `--device` boots them: a name, an installed
//! system image, and a /data of their own, as the Android Emulator's AVDs are. Each is
//! a folder in zeroemu's application data, devices/<id>/, holding device.ini and
//! data.img. The id is the folder's name: the name the device was created with, then a
//! part no other device has had (`new_id`), so an id names one device for good. A
//! request made for a device that has since been deleted never reaches another made
//! after it under the same name. It stays when the device is renamed. Devices made
//! before ids had that part keep the ids they have.
//!
//! What changes devices, and a boot of one as it starts, takes devices/.lock first
//! (`Store::lock`), then checks that the device is still the one it was asked about
//! (`Store::current`): two zeroemu.apps, or one and `zeroemu --device`, take turns.
//!
//! A boot without --device keeps /data in a file per image (`default_data_image`). Such
//! a file is listed here as a device too (`adopt`), so what a terminal boot saved shows
//! in the app, and `zeroemu` and the device share that /data.

use crate::gpu::Display;
use crate::gpu::frames::{self, FrameChoice};
use crate::location::{self, Source};
use crate::sdk::{self, Image};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    /// Its folder's name.
    pub id: String,
    pub name: String,
    /// Its system image's SDK package path, system-images;<level>;<tag>;<abi>.
    pub package: String,
    /// Where its /data is kept: data.img in its folder, or the per-image file of
    /// terminal boots that it was made from.
    pub data: PathBuf,
    pub settings: Settings,
    dir: PathBuf,
}

/// What a device is like apart from its image, as an AVD's config.ini says
/// (hw.lcd.width, height and density, hw.ramSize, hw.cpu.ncore). None is zeroemu's
/// default, which `run` in main.rs fills in (the screen by `boot_display`), so that a
/// device made now follows a better default later.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    /// device.ini's screen= and density=.
    pub display: Option<Display>,
    /// ram=, in megabytes.
    pub ram_mb: Option<u64>,
    /// cpus=: how many cores Android sees and uses, kernel::MIN_CPUS at least. A device
    /// saved with fewer, as zeroemu once allowed, has that many.
    pub cpus: Option<usize>,
    /// network=on|off.
    pub network: Option<bool>,
    /// timezone=, an IANA name; else the Mac's.
    pub time_zone: Option<String>,
    /// location=, as location::Source::parse reads it; else the time zone's city.
    pub location: Option<Source>,
    /// frame=, a frame's id (gpu::frames) or none; else the one its screen has.
    pub frame: Option<FrameChoice>,
    /// punch-hole=on|off: whether the frame has its camera's hole; else it has.
    pub punch_hole: Option<bool>,
    /// size=, the window's, as its Window menu names them (gpu::frames::Size); else one
    /// that suits the Mac's screen.
    pub size: Option<frames::Size>,
    /// Lines this zeroemu doesn't know, from a newer one: kept as they were, so a rename
    /// or an edit here neither loses them nor reads an escape in one (`\n`) as the end
    /// of a line, which would make what follows a setting of its own. Only lines of keys it
    /// doesn't know: a value it doesn't, such as the frame of a later phone, is the default.
    pub(crate) others: Vec<String>,
}

/// The keys device.ini has.
const KEYS: [&str; 13] = ["name", "image", "data", "screen", "density", "ram", "cpus", "network", "timezone", "location", "frame", "punch-hole", "size"];

impl Settings {
    /// From device.ini's keys. A value that isn't valid reads as the default.
    fn read(props: &std::collections::HashMap<String, String>, text: &str) -> Settings {
        let get = |k: &str| props.get(k).map(|v| v.trim()).filter(|v| !v.is_empty());
        let display = match (get("screen").and_then(|s| Display::parse_size(s).ok()), get("density").and_then(|d| d.parse().ok())) {
            (Some((w, h)), Some(dpi)) => Display::new(w, h, dpi).ok(),
            _ => None,
        };
        // A line's key as sdk::properties reads it, escapes and all (net\work is
        // network): a known key's line is never kept, as it would win over the setting
        // written before it.
        let others = text
            .lines()
            .map(|l| l.trim_end_matches('\r'))
            .filter(|l| sdk::properties(l).keys().next().is_some_and(|k| !KEYS.contains(&k.as_str())))
            .map(str::to_string)
            .collect();
        Settings {
            display,
            ram_mb: get("ram").and_then(|v| v.parse().ok()).filter(|mb| check_ram(*mb).is_ok()),
            cpus: get("cpus").and_then(|v| v.parse().ok()).filter(|n| (1..=64).contains(n)).map(|n: usize| n.max(crate::kernel::MIN_CPUS)),
            network: on_off(get("network")),
            // As written, if it looks like one: a zone this host's database hasn't (a
            // newer one, from a newer Mac) is checked when it is used, at boot, and
            // isn't lost when the device is edited here.
            time_zone: get("timezone").filter(|z| zone_name_shape(z)).map(str::to_string),
            location: get("location").and_then(|l| Source::parse(l).ok()),
            frame: get("frame").and_then(|f| FrameChoice::parse(f).ok()),
            punch_hole: on_off(get("punch-hole")),
            size: get("size").and_then(frames::Size::by_id),
            others,
        }
    }

    /// device.ini's lines for what is set.
    fn lines(&self) -> String {
        let mut out = String::new();
        if let Some(d) = self.display {
            out += &format!("screen={}x{}\ndensity={}\n", d.width, d.height, d.dpi);
        }
        if let Some(mb) = self.ram_mb {
            out += &format!("ram={mb}\n");
        }
        if let Some(n) = self.cpus {
            out += &format!("cpus={n}\n");
        }
        if let Some(on) = self.network {
            out += &format!("network={}\n", if on { "on" } else { "off" });
        }
        if let Some(z) = &self.time_zone {
            out += &format!("timezone={}\n", escape(z));
        }
        if let Some(l) = &self.location {
            out += &format!("location={}\n", escape(&l.to_ini()));
        }
        if let Some(f) = &self.frame {
            out += &format!("frame={}\n", f.id());
        }
        if let Some(on) = self.punch_hole {
            out += &format!("punch-hole={}\n", if on { "on" } else { "off" });
        }
        if let Some(s) = self.size {
            out += &format!("size={}\n", s.id());
        }
        for line in &self.others {
            out += line;
            out.push('\n');
        }
        out
    }
}

fn on_off(value: Option<&str>) -> Option<bool> {
    match value {
        Some("on") => Some(true),
        Some("off") => Some(false),
        _ => None,
    }
}

/// Memory Android may be told it has, in megabytes: from 1 GB to what zeroemu maps.
pub fn check_ram(mb: u64) -> Result<u64, String> {
    let max = crate::phys::PHYS_MAX >> 20;
    if (1024..=max).contains(&mb) { Ok(mb) } else { Err(format!("memory is from 1024 to {max} MB, not {mb}")) }
}

/// An IANA time zone name, such as Asia/Kolkata, exactly as the tz database writes it:
/// Android's copy of the database (the tzdata APEX) looks names up with their case
/// (bionic's localtime.c, libcore's ZoneInfoDb) and falls back to GMT for any other,
/// so a name the database hasn't, or a file that is no zone's (posixrules, zone.tab),
/// is refused. The names are its zones and links: the host database's index
/// (tzdata.zi), which knows zones newer than zeroemu, else those zeroemu was built
/// with (tz-names.txt), as where there is no tz database (Windows).
pub fn check_time_zone(zone: &str) -> Result<(), String> {
    let index = zoneinfo_dir().and_then(|d| std::fs::read_to_string(d.join("tzdata.zi")).ok());
    if zone_name_shape(zone) && known_zone(zone, index.as_deref()) {
        Ok(())
    } else {
        Err(format!("{zone:?} isn't a time zone; they are named as Europe/Berlin and Asia/Kolkata are"))
    }
}

/// What a time zone name can look like, whether or not the database has it.
fn zone_name_shape(zone: &str) -> bool {
    !zone.is_empty() && !zone.starts_with('/') && !zone.split('/').any(|p| p.is_empty() || p == "." || p == "..") && !zone.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Whether `zone` is a zone ("Z name ...") or a link ("L target name") of the tz
/// database's index `index`, or without one, of those zeroemu was built with.
fn known_zone(zone: &str, index: Option<&str>) -> bool {
    // A zone for testing tz software, which Android's tzdata leaves out
    // (system/timezone's tzdata), so a device set to it would run on GMT.
    if zone == "Factory" {
        return false;
    }
    match index {
        Some(index) => index.lines().any(|l| {
            let mut f = l.split_whitespace();
            match f.next() {
                Some("Z") => f.next() == Some(zone),
                Some("L") => f.nth(1) == Some(zone),
                _ => false,
            }
        }),
        None => include_str!("tz-names.txt").lines().any(|l| !l.starts_with('#') && l == zone),
    }
}

/// The host's copy of the tz database, where it has one.
fn zoneinfo_dir() -> Option<PathBuf> {
    let dir = PathBuf::from("/usr/share/zoneinfo");
    dir.is_dir().then_some(dir)
}

/// The Mac's own time zone, as /etc/localtime links to it (…/zoneinfo/Asia/Kolkata),
/// or as TZ names it.
pub fn host_time_zone() -> Option<String> {
    let named = |z: &str| check_time_zone(z).is_ok().then(|| z.to_string());
    if let Some(tz) = std::env::var("TZ").ok().map(|t| t.trim_start_matches(':').to_string())
        && let Some(z) = named(&tz)
    {
        return Some(z);
    }
    #[cfg(windows)]
    if let Some(z) = windows_time_zone() {
        return named(&z);
    }
    let link = std::fs::read_link("/etc/localtime").ok()?;
    let link = link.to_string_lossy();
    let zone = link.split_once("zoneinfo/")?.1;
    named(zone.strip_prefix("posix/").or_else(|| zone.strip_prefix("right/")).unwrap_or(zone))
}

/// Windows has its own names for time zones (India Standard Time), and since Windows 10
/// 1903 ICU, which knows the one that everyone else has.
#[cfg(windows)]
fn windows_time_zone() -> Option<String> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    let dll: Vec<u16> = "icu.dll".encode_utf16().chain([0]).collect();
    unsafe {
        let icu = LoadLibraryExW(dll.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if icu.is_null() {
            return None;
        }
        let ask = GetProcAddress(icu, c"ucal_getDefaultTimeZone".as_ptr().cast())?;
        let ask: unsafe extern "C" fn(*mut u16, i32, *mut i32) -> i32 = std::mem::transmute(ask);
        let (mut name, mut status) = ([0u16; 128], 0);
        let n = ask(name.as_mut_ptr(), name.len() as i32, &mut status);
        (status <= 0 && (1..128).contains(&n)).then(|| String::from_utf16_lossy(&name[..n as usize]))
    }
}

/// The tz database's zones, for choosing one, by name: zone1970.tab's (one per region
/// where clocks have agreed since 1970) where the host has it, else zone.tab's (one or
/// more per country), as on macOS, and else those zeroemu was built with. For the form
/// that makes a device, which not all systems have yet.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub fn time_zones() -> Vec<String> {
    let Some(dir) = zoneinfo_dir() else {
        // Without the old names (US/Pacific), and those of no place.
        const OLD: [&str; 7] = ["Etc", "US", "Brazil", "Canada", "Chile", "Mexico", "SystemV"];
        let names = include_str!("tz-names.txt").lines().filter(|l| !l.starts_with('#'));
        return names.filter(|l| *l == "UTC" || l.split_once('/').is_some_and(|(area, _)| !OLD.contains(&area))).map(str::to_string).collect();
    };
    let text = std::fs::read_to_string(dir.join("zone1970.tab")).or_else(|_| std::fs::read_to_string(dir.join("zone.tab"))).unwrap_or_default();
    let mut zones: Vec<String> = text.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split('\t').nth(2)).map(str::to_string).collect();
    zones.sort();
    zones.dedup();
    zones
}

impl Device {
    /// The same device with `settings`: as Edit's form showed it, its defaults made
    /// none, for Store::edit to tell what the form changed. The list's, which not
    /// all systems have yet.
    #[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
    pub fn shown_as(&self, settings: Settings) -> Device {
        Device { settings, ..self.clone() }
    }

    /// Its device.ini, which is gone once it is deleted.
    pub fn ini(&self) -> PathBuf {
        self.dir.join("device.ini")
    }

    /// Its system image, if that is installed.
    pub fn image<'a>(&self, images: &'a [Image]) -> Option<&'a Image> {
        images.iter().find(|i| i.package() == self.package)
    }

    /// Takes devices/.lock for as long as the result is kept, if this is still the
    /// device it was when it was found: a boot of it, as it locks its /data, so that the
    /// device can't be deleted meanwhile (kernel::Persist).
    pub fn claim(&self) -> Result<Claim, String> {
        let store = Store { dir: self.dir.parent().ok_or("a device's folder has no parent")?.to_path_buf() };
        if !store.dir.is_dir() {
            return Err(gone(self));
        }
        let lock = store.lock()?;
        store.current(self)?;
        Ok(Claim(lock))
    }

    /// Whether a zeroemu is running it, and that zeroemu's process id if it says: the
    /// lock a boot holds on its /data (kernel::Persist), which has its id in it.
    pub fn running(&self) -> Option<Option<u32>> {
        let lock = lock_path(&self.data);
        let file = std::fs::File::open(&lock).ok()?;
        // Shared, so that two zeroemus looking at once don't each take the other for a boot.
        match crate::hostfile::try_lock_shared(&file) {
            // Free: let go at once. A boot that tries this very moment tries again.
            Ok(()) => None,
            Err(std::fs::TryLockError::WouldBlock) => Some(std::fs::read_to_string(&lock).ok().and_then(|s| s.trim().parse().ok())),
            Err(std::fs::TryLockError::Error(_)) => None,
        }
    }

    /// The image as people say it: "Android 16 · Google Play", or the package when
    /// it isn't installed.
    pub fn image_shown(&self, images: &[Image]) -> String {
        match self.image(images) {
            Some(i) => image_shown(i),
            None => format!("{} (not installed)", self.package.strip_prefix("system-images;").unwrap_or(&self.package).replace(';', "/")),
        }
    }
}

/// devices/.lock, held: see `Device::claim`.
pub struct Claim(#[allow(dead_code)] std::fs::File);

/// `<data>.lock`, as kernel::Persist names it.
fn lock_path(data: &Path) -> PathBuf {
    let mut s = data.as_os_str().to_owned();
    s.push(".lock");
    s.into()
}

/// The lock on a /data file, `<data>.lock`, taken: Ok(None) when someone else has it.
/// Tried twice, as zeroemu.app's list takes it for a moment to see whether a device is
/// running (`Device::running`). The file is never deleted while what it locks may be
/// used (only with a deleted device's folder, under devices/.lock), but should it be,
/// the lock taken on it is let go and taken again on the file there now, so that two
/// can never each hold one: what was locked must still be the file at that path.
pub(crate) fn lock_file(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    for _ in 0..10 {
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        let mut tries = 0;
        loop {
            match crate::hostfile::try_lock(&file) {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if tries == 0 => std::thread::sleep(Duration::from_millis(100)),
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
            tries += 1;
        }
        if same_file(&file, path)? {
            return Ok(Some(file));
        }
    }
    Err(std::io::Error::other(format!("{} keeps being replaced", path.display())))
}

/// Whether `path` is still the file `file` was opened as.
pub(crate) fn same_file(file: &std::fs::File, path: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let open = file.metadata()?;
        match std::fs::metadata(path) {
            Ok(now) => Ok(now.dev() == open.dev() && now.ino() == open.ino()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
    // Windows keeps an open file's name until the last handle is closed.
    #[cfg(not(unix))]
    {
        let _ = (file, path);
        Ok(true)
    }
}

/// The device this zeroemu runs, once it follows its device.ini's location
/// (`follow_location`, `followed`).
static FOLLOWED: Mutex<Option<Followed>> = Mutex::new(None);

/// What `follow_location` was given: the device this zeroemu boots, found once its
/// /data is this zeroemu's.
static WATCH: OnceLock<Watch> = OnceLock::new();

/// What the window's menus chose before there was a device to save it in: the window is
/// up a moment before zeroemu has the /data.
static UNSAVED: Mutex<Vec<Change>> = Mutex::new(Vec::new());

type Change = Box<dyn FnOnce(&mut Settings) + Send>;

struct Watch {
    /// The device booted (--device); else the one whose /data is `data`, which
    /// zeroemu.app's list may make of a terminal boot's /data at any time (Store::adopt).
    device: Option<Device>,
    data: PathBuf,
    /// Whether this zeroemu keeps that /data (kernel::keeps_data): a second zeroemu
    /// booted on it keeps nothing, and leaves the device's settings alone.
    keeps: fn() -> bool,
}

impl Watch {
    /// The device, if there is one now.
    fn find(&self) -> Option<Device> {
        self.device.clone().or_else(|| Store::open()?.with_data(&self.data))
    }
}

/// A running device, and the location its device.ini had when this zeroemu last read
/// or wrote it there.
struct Followed {
    device: Device,
    seen: Option<Source>,
}

impl Followed {
    /// device.ini's location, if it isn't the one seen: another zeroemu saved it, as
    /// Edit… in zeroemu.app's list does. It is the one seen from then on.
    fn changed(&mut self) -> Option<Option<Source>> {
        let now = read(&self.device.dir)?.settings.location;
        if now == self.seen {
            return None;
        }
        self.seen = now.clone();
        Some(now)
    }

    /// Saves what `change` does to the device's settings, under devices/.lock, if it is
    /// still the device: the rest of device.ini stays as it is now.
    fn save(&mut self, change: impl FnOnce(&mut Settings)) -> Result<(), String> {
        let store = Store { dir: self.device.dir.parent().ok_or("a device's folder has no parent")?.to_path_buf() };
        let _lock = store.lock()?;
        let mut now = store.current(&self.device)?;
        let was = now.settings.location.clone();
        change(&mut now.settings);
        write(&now)?;
        // As it reads back: coordinates are kept to six decimals (Source::to_ini), and
        // ones typed with more would otherwise read as another's change. One this didn't
        // change may be another's, still to be followed.
        if now.settings.location != was {
            self.seen = read(&self.device.dir).map_or(now.settings.location, |d| d.settings.location);
        }
        Ok(())
    }
}

/// The device followed, held: found first, if it hasn't been yet and this zeroemu
/// keeps its /data. A --device boot's is at the location it booted with, so that one
/// saved in device.ini since moves it; one the list made of a terminal boot's /data is
/// at the location its device.ini has when found, as the boot didn't start there.
fn followed() -> MutexGuard<'static, Option<Followed>> {
    let mut f = FOLLOWED.lock().unwrap_or_else(|p| p.into_inner());
    if f.is_none()
        && let Some(w) = WATCH.get()
        && (w.keeps)()
    {
        *f = w.find().map(|device| Followed { seen: device.settings.location.clone(), device });
        if let Some(f) = f.as_mut() {
            for change in UNSAVED.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
                if let Err(e) = f.save(change) {
                    eprintln!("zeroemu: what was chosen in the window as the device started wasn't saved: {e}");
                }
            }
        }
    }
    f
}

/// Saves `change` in the settings of the device followed, or as soon as there is one.
fn save_or_wait(f: &mut Option<Followed>, change: impl FnOnce(&mut Settings) + Send + 'static) -> Result<(), String> {
    match f {
        Some(f) => f.save(change),
        None => {
            if WATCH.get().is_some() {
                UNSAVED.lock().unwrap_or_else(|p| p.into_inner()).push(Box::new(change));
            }
            Ok(())
        }
    }
}

/// Has the device this zeroemu boots keep its location with its device.ini both ways:
/// `device` (--device), else the one whose /data is `data`, once there is one (the list
/// may make it of a terminal boot's /data while it runs), and only while `keeps` says
/// this zeroemu keeps that /data. What its window's Location menu chooses is saved
/// there (`choose_location`), so that it starts there next time. A location saved there
/// by another zeroemu, as Edit… in zeroemu.app's list saves one while it runs, moves it
/// at once: device.ini, a few lines, is read once a second for that. A location of none
/// is the main city of `zone`, the time zone the boot uses, as at the start.
pub fn follow_location(device: Option<Device>, data: PathBuf, zone: Option<String>, keeps: fn() -> bool) {
    if WATCH.set(Watch { device, data, keeps }).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new().name("device.ini".into()).spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(1));
            // Held while the device moves, so that a place chosen in the window
            // meanwhile (choose_location) comes after it, not before.
            let mut f = followed();
            let Some(f) = f.as_mut() else { continue };
            if let Some(now) = f.changed() {
                location::set(now.unwrap_or_else(|| location::default_for_zone(zone.as_deref())));
            }
        }
    });
    if let Err(e) = spawned {
        eprintln!("zeroemu: {e}: a location saved while the device runs moves it when it next starts");
    }
}

/// The device goes to `source`, chosen in its window, and that is saved as its
/// location if this zeroemu follows one (`follow_location`). Both under the one lock,
/// so that a location read from device.ini meanwhile can't move it after this and
/// leave it somewhere other than device.ini says.
pub fn choose_location(source: Source) -> Result<(), String> {
    let mut f = followed();
    location::set(source.clone());
    save_or_wait(&mut f, |s| s.location = Some(source))
}

/// Saves what the window's menus chose, `change`, in the settings of the device this
/// zeroemu follows, once it follows one: its frame, the hole and the window's size, which
/// it has from its next start on. Not followed the other way, as its location is: a frame
/// changed with Edit… in zeroemu.app's list waits for the next start, as all there but the
/// location does.
pub fn save_chosen(change: impl FnOnce(&mut Settings) + Send + 'static) -> Result<(), String> {
    save_or_wait(&mut followed(), change)
}

/// What a request about a device that is no longer there, or no longer the same, says.
fn gone(d: &Device) -> String {
    format!("“{}” was changed or deleted meanwhile; look at the list again", d.name)
}

/// An image's Android version and kind: "Android 16 · Google Play".
pub fn image_shown(img: &Image) -> String {
    let version = img.release().map(|r| format!("Android {r}")).unwrap_or_else(|| format!("API {}", img.api));
    format!("{version} · {}", tag_shown(&img.tag))
}

/// What the SDK Manager calls a system image's tag.
fn tag_shown(tag: &str) -> String {
    match tag {
        "google_apis_playstore" => "Google Play".into(),
        "google_apis" => "Google APIs".into(),
        "default" => "AOSP".into(),
        "android-automotive" | "android-automotive-playstore" => "Automotive".into(),
        "android-tv" | "google-tv" => "TV".into(),
        "android-wear" => "Wear OS".into(),
        "google_atd" | "aosp_atd" => "Automated Test Device".into(),
        other => other.replace(['_', '-'], " "),
    }
}

/// A new device's name: its image's Android version and kind, "Android 16 (Google
/// Play)", numbered after the first.
pub fn default_name(img: &Image, devices: &[Device]) -> String {
    let base = image_shown(img).replacen(" · ", " (", 1) + ")";
    let taken = |n: &str| devices.iter().any(|d| d.name.eq_ignore_ascii_case(n));
    if !taken(&base) {
        return base;
    }
    (2..).map(|i| format!("{base} {i}")).find(|n| !taken(n)).expect("some number is free")
}

/// The folder devices are kept in.
pub struct Store {
    dir: PathBuf,
}

// Making and changing devices is the list's (src/gpu/window_macos/list.rs and
// window_windows/list.rs), which other systems don't have yet.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
impl Store {
    /// devices/ in zeroemu's application data.
    pub fn open() -> Option<Store> {
        Some(Store { dir: crate::data_dirs()?.0.join("devices") })
    }

    #[cfg(test)]
    pub fn at(dir: &Path) -> Store {
        Store { dir: dir.to_path_buf() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// devices/.lock, which whatever changes devices holds while it looks and changes,
    /// and a boot of one while it locks its /data (`Device::claim`). Waits for it: those
    /// who hold it are quick.
    fn lock(&self) -> Result<std::fs::File, String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let path = self.dir.join(".lock");
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        file.lock().map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(file)
    }

    /// `d` as its device.ini says now, if it is still that device: there, of the same
    /// image and with the same /data. Its name may have changed. Under `lock`.
    fn current(&self, d: &Device) -> Result<Device, String> {
        let dir = self.dir.join(&d.id);
        match read(&dir) {
            Some(now) if dir == d.dir && now.package == d.package && now.data == d.data => Ok(now),
            _ => Err(gone(d)),
        }
    }

    /// The device whose /data is `data`.
    fn with_data(&self, data: &Path) -> Option<Device> {
        self.list().into_iter().find(|d| d.data == data)
    }

    /// Every device, by name.
    pub fn list(&self) -> Vec<Device> {
        let mut out: Vec<Device> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .filter_map(|e| read(&e.path()))
            .collect();
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
        out
    }

    /// Makes a device of each per-image /data file of terminal boots that none has
    /// yet: `data_for` says where an image's is.
    pub fn adopt(&self, images: &[Image], data_for: impl Fn(&Image) -> Option<PathBuf>) {
        let wanted: Vec<(&Image, PathBuf)> = images.iter().filter_map(|i| Some((i, data_for(i).filter(|d| saved(d))?))).collect();
        // Most of the time there is nothing to do, and nothing to wait for.
        let devices = self.list();
        if wanted.iter().all(|(_, data)| devices.iter().any(|d| d.data == *data)) {
            return;
        }
        let _lock = match self.lock() {
            Ok(l) => l,
            Err(e) => return eprintln!("zeroemu: {e}"),
        };
        // Under the lock: another zeroemu may have adopted it or deleted it.
        let mut devices = self.list();
        for (img, data) in wanted {
            if !saved(&data) || devices.iter().any(|d| d.data == data) {
                continue;
            }
            let name = default_name(img, &devices);
            match self.make(&name, img, Some(&data), &Settings::default()) {
                Ok(d) => devices.push(d),
                Err(e) => eprintln!("zeroemu: {}: {e}", data.display()),
            }
        }
    }

    /// A new device of `img`, with an empty /data and the default settings.
    pub fn create(&self, name: &str, img: &Image) -> Result<Device, String> {
        self.create_with(name, img, &Settings::default())
    }

    /// A new device of `img`, with an empty /data.
    pub fn create_with(&self, name: &str, img: &Image, settings: &Settings) -> Result<Device, String> {
        let _lock = self.lock()?;
        self.make(name, img, None, settings)
    }

    /// Under `lock`.
    fn make(&self, name: &str, img: &Image, data: Option<&Path>, settings: &Settings) -> Result<Device, String> {
        let devices = self.list();
        let name = check_name(name, &devices, None)?;
        let base = id_for(&name);
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        // A folder of its own, made here: never one that is, or was, another's.
        let (id, dir) = loop {
            let id = new_id(&base);
            let dir = self.dir.join(&id);
            match std::fs::create_dir(&dir) {
                Ok(()) => break (id, dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("{}: {e}", dir.display())),
            }
        };
        let d = Device { data: data.map_or_else(|| dir.join("data.img"), Path::to_path_buf), id, name, package: img.package(), settings: settings.clone(), dir };
        if let Err(e) = write(&d) {
            let _ = std::fs::remove_dir_all(&d.dir);
            return Err(e);
        }
        Ok(d)
    }

    /// The device with this name (any case), else this id; `id:<id>` is the id alone,
    /// as zeroemu.app's list passes it. Names first: a renamed device keeps the id its
    /// first name made, which may now be another device's name. No name starts with
    /// `id:` (`check_name`), so `id:` is never a name; a device named so before that
    /// was refused is found by its id, or renamed.
    pub fn find(&self, name: &str) -> Result<Device, String> {
        let devices = self.list();
        let found = match name.strip_prefix("id:") {
            Some(id) => devices.iter().find(|d| d.id == id),
            None => devices.iter().find(|d| d.name.eq_ignore_ascii_case(name)).or_else(|| devices.iter().find(|d| d.id == name)),
        };
        found
            .cloned()
            .ok_or_else(|| match devices.len() {
                0 => format!("there is no device {name:?}: none have been made yet ({} makes them)", if cfg!(windows) { "zeroemu's list of devices" } else { "zeroemu.app" }),
                _ => format!("there is no device {name:?}; zeroemu devices lists them"),
            })
    }

    /// Edit…: `d`'s name and settings at once, in one write, so that either both change
    /// or neither does: a name another device has is refused before anything is. `d` is
    /// the device as the form showed it: only what the form changed from that changes,
    /// and the rest is the file's as it is now, which may have changed meanwhile.
    pub fn edit(&self, d: &Device, name: &str, settings: &Settings) -> Result<Device, String> {
        let _lock = self.lock()?;
        let now = self.current(d)?;
        let name = if name.trim() == d.name { now.name.clone() } else { check_name(name, &self.list(), Some(&now.id))? };
        let (was, now_s) = (&d.settings, &now.settings);
        fn pick<T: Clone + PartialEq>(form: &T, was: &T, file: &T) -> T {
            if form != was { form.clone() } else { file.clone() }
        }
        let settings = Settings {
            display: pick(&settings.display, &was.display, &now_s.display),
            ram_mb: pick(&settings.ram_mb, &was.ram_mb, &now_s.ram_mb),
            cpus: pick(&settings.cpus, &was.cpus, &now_s.cpus),
            network: pick(&settings.network, &was.network, &now_s.network),
            time_zone: pick(&settings.time_zone, &was.time_zone, &now_s.time_zone),
            location: pick(&settings.location, &was.location, &now_s.location),
            frame: pick(&settings.frame, &was.frame, &now_s.frame),
            punch_hole: pick(&settings.punch_hole, &was.punch_hole, &now_s.punch_hole),
            size: pick(&settings.size, &was.size, &now_s.size),
            others: now_s.others.clone(),
        };
        let changed = Device { name, settings, ..now };
        write(&changed)?;
        Ok(changed)
    }

    /// Starts its /data over, at its next boot, if it is still there and not running.
    pub fn wipe(&self, d: &Device) -> Result<(), String> {
        let _lock = self.lock()?;
        let d = self.current(d)?;
        let _held = hold(&d)?;
        remove_data(&d.data)
    }

    /// The device and its /data, which is gone for good: the per-image file of
    /// terminal boots too, if it was made from one, as `adopt` would bring it back. Only
    /// if it is still there and not running.
    ///
    /// That file's lock stays: a boot without --device may have it open, waiting its
    /// turn, and must then get the lock that any zeroemu after it takes, not one on a
    /// file no longer there that another can't see (it is what every boot of the image
    /// leaves beside its /data anyway). One in the device's folder goes with the folder:
    /// only a boot of the device uses it, and it opens it only under devices/.lock, once
    /// it has seen the device is there (`Device::claim`).
    pub fn delete(&self, d: &Device) -> Result<(), String> {
        let _lock = self.lock()?;
        let d = self.current(d)?;
        let _held = hold(&d)?;
        if !d.data.starts_with(&d.dir) {
            remove_data(&d.data)?;
        }
        // device.ini first: if the rest fails, what is left is no device.
        std::fs::remove_file(d.ini()).map_err(|e| format!("{}: {e}", d.ini().display()))?;
        std::fs::remove_dir_all(&d.dir).map_err(|e| format!("{}: {e}", d.dir.display()))
    }
}

/// Whether a boot has kept a /data at `data`: in the file, or only in its checkpoint
/// log so far, if zeroemu stopped before its first save.
fn saved(data: &Path) -> bool {
    use crate::kernel::checkpoint::{Owner, log_path, owner};
    data.is_file() || owner(&log_path(data)).is_ok_and(|o| o == Owner::Zeroemu)
}

/// A /data file and its checkpoint log, if the file there is zeroemu's. The log first:
/// the file without it is an older /data, where the log without the file is the last one.
fn remove_data(data: &Path) -> Result<(), String> {
    use crate::kernel::checkpoint::{Owner, log_path, owner};
    let log = log_path(data);
    let ours = owner(&log).map_err(|e| format!("{}: {e}", log.display()))? == Owner::Zeroemu;
    for path in ours.then_some(log).into_iter().chain([data.to_path_buf()]) {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{}: {e}", path.display())),
            _ => {}
        }
    }
    Ok(())
}

/// The lock a boot of `d` would take, taken here for as long as the result is kept:
/// a zeroemu starting it meanwhile can't, and one running it already means no.
fn hold(d: &Device) -> Result<std::fs::File, String> {
    let lock = lock_path(&d.data);
    match lock_file(&lock) {
        Ok(Some(file)) => Ok(file),
        Ok(None) => Err(format!("{} is running; stop it first", d.name)),
        Err(e) => Err(format!("{}: {e}", lock.display())),
    }
}

/// A device's folder, if it holds one.
fn read(dir: &Path) -> Option<Device> {
    let text = std::fs::read_to_string(dir.join("device.ini")).ok()?;
    let props = sdk::properties(&text);
    let id = dir.file_name()?.to_str()?.to_string();
    let name = props.get("name").filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| id.clone());
    let package = props.get("image").filter(|p| !p.is_empty())?.clone();
    let data = props.get("data").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| dir.join("data.img"));
    Some(Device { id, name, package, data, settings: Settings::read(&props, &text), dir: dir.to_path_buf() })
}

/// A value as device.ini holds it: read as a .properties file (sdk::properties), which
/// takes a backslash as an escape, so a Windows path keeps its own as doubled ones,
/// and a line break or tab as \n or \t, which read back as the same.
fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n").replace('\t', "\\t")
}

/// Writes device.ini whole, then puts it in place, so a failure leaves the old one.
fn write(d: &Device) -> Result<(), String> {
    let mut text = format!("name={}\nimage={}\n", escape(&d.name), escape(&d.package));
    if d.data != d.dir.join("data.img") {
        text += &format!("data={}\n", escape(&d.data.to_string_lossy()));
    }
    text += &d.settings.lines();
    let path = d.dir.join("device.ini");
    let new = d.dir.join("device.ini.new");
    std::fs::write(&new, text).and_then(|()| std::fs::rename(&new, &path)).map_err(|e| format!("{}: {e}", path.display()))
}

/// A name for a device that isn't empty, fits on a line, and isn't another's.
fn check_name(name: &str, devices: &[Device], except: Option<&str>) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("a device needs a name".into());
    }
    if name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err("a device's name is one line of at most 64 characters".into());
    }
    // `--device id:<id>` is a device's id, as zeroemu.app's list starts one.
    if name.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("id:")) {
        return Err("a device's name can't start with \"id:\"".into());
    }
    if devices.iter().any(|d| Some(d.id.as_str()) != except && d.name.eq_ignore_ascii_case(name)) {
        return Err(format!("there is a device named {name:?} already"));
    }
    Ok(name.to_string())
}

/// A new device's id: `base`, then a dot and 16 hex digits, from the time and the
/// randomness the standard library seeds its hash maps with. Ids made before had no
/// dot (`id_for` makes none), so none of theirs is ever made again either.
fn new_id(base: &str) -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.write_u32(std::process::id());
    h.write_u64(COUNT.fetch_add(1, Ordering::Relaxed));
    format!("{base}.{:016x}", h.finish())
}

/// The start of a folder name, from a device's name: "Android 16 (Google Play)" is
/// android-16-google-play.
fn id_for(name: &str) -> String {
    let mut id = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            id.push(c);
        } else if !id.is_empty() && !id.ends_with('-') {
            id.push('-');
        }
    }
    let id: String = id.trim_end_matches('-').chars().take(40).collect();
    let id = id.trim_end_matches('-');
    if id.is_empty() { "device".into() } else { id.into() }
}

/// `zeroemu devices`: each device, its image, and whether it is running. The /data a
/// terminal boot keeps for an image becomes a device here too (`adopt`).
pub fn print_list() -> i32 {
    let Some(store) = Store::open() else {
        eprintln!("zeroemu: can't tell where devices are kept: HOME isn't set");
        return 1;
    };
    let images = sdk::find().filter(|s| s.exists()).map(|s| s.images()).unwrap_or_default();
    store.adopt(&images, |i| crate::default_data_image(&i.system_img()));
    let devices = store.list();
    println!("Devices: {}", store.dir().display());
    if devices.is_empty() {
        println!("\nNone yet. zeroemu.app makes them; a boot of an image without --device keeps one too.");
        return 0;
    }
    let rows: Vec<[String; 3]> = devices
        .iter()
        .map(|d| [d.name.clone(), d.image_shown(&images), if d.running().is_some() { "running".into() } else { String::new() }])
        .collect();
    let width = |c: usize| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0);
    let (w0, w1) = (width(0), width(1));
    println!();
    for r in &rows {
        println!("{}", format!("{:w0$}  {:w1$}  {}", r[0], r[1], r[2]).trim_end());
    }
    println!("\nzeroemu --device <name> boots one.");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(sdk: &Path, level: &str, tag: &str) -> Image {
        let dir = sdk.join("system-images").join(level).join(tag).join(sdk::host_abi());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("build.prop"), "ro.build.version.release=16\n").unwrap();
        Image::from_dir(&dir)
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("zeroemu-devices-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A device as a zeroemu before unique ids made it: its folder named for its name alone.
    fn legacy(store: &Store, id: &str, name: &str, img: &Image) -> Device {
        let dir = store.dir().join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("device.ini"), format!("name={name}\nimage={}\n", img.package())).unwrap();
        read(&dir).unwrap()
    }

    #[test]
    fn ids_come_from_names() {
        assert_eq!(id_for("Android 16 (Google Play)"), "android-16-google-play");
        assert_eq!(id_for("  ***  "), "device");
        assert_eq!(id_for("Pixel—Test"), "pixel-test");
        let (a, b) = (new_id("work"), new_id("work"));
        assert_ne!(a, b);
        let hex = a.strip_prefix("work.").unwrap();
        assert!(hex.len() == 16 && hex.bytes().all(|c| c.is_ascii_hexdigit()), "{a}");
        // Never one an older zeroemu made: those have no dot.
        assert!(!id_for(&a).contains('.'));
    }

    #[test]
    fn make_list_rename_and_delete() {
        let root = scratch("store");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let store = Store::at(&root.join("devices"));
        assert_eq!(default_name(&img, &[]), "Android 16 (Google Play)");
        let a = store.create("Android 16 (Google Play)", &img).unwrap();
        assert!(a.id.starts_with("android-16-google-play."), "{}", a.id);
        assert_eq!(a.data, root.join("devices").join(&a.id).join("data.img"));
        assert_eq!(default_name(&img, std::slice::from_ref(&a)), "Android 16 (Google Play) 2");
        assert!(store.create("android 16 (google play)", &img).is_err(), "names differ in more than case");
        assert!(store.create(" ", &img).is_err());
        let b = store.create("Work", &img).unwrap();
        assert_eq!(store.list(), vec![a.clone(), b.clone()]);
        let b = store.edit(&b, "A work phone", &b.settings).unwrap();
        assert_eq!(store.list().iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["A work phone", "Android 16 (Google Play)"]);
        assert_eq!(store.find(&b.id).unwrap(), b, "found by its id");
        assert_eq!(store.find("a WORK phone").unwrap(), b);
        // A device named as another's id: names win, and id: is the id alone.
        let c = store.create(&b.id, &img).unwrap();
        assert_eq!(store.find(&b.id).unwrap(), c);
        assert_eq!(store.find(&format!("id:{}", b.id)).unwrap(), b);
        store.delete(&c).unwrap();
        assert!(store.find("nothing").is_err());
        std::fs::write(&a.data, b"x").unwrap();
        store.wipe(&a).unwrap();
        assert!(!a.data.exists());
        store.delete(&a).unwrap();
        assert_eq!(store.list(), vec![b]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_request_about_a_deleted_device_never_reaches_one_made_after_it() {
        let root = scratch("stale");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let store = Store::at(&root.join("devices"));
        let old = store.create("Phone", &img).unwrap();
        // The list's row, as its confirmation was shown.
        let stale = old.clone();
        store.delete(&old).unwrap();
        let new = store.create("Phone", &img).unwrap();
        assert_ne!(new.id, old.id, "an id is never made twice");
        assert_ne!(new.dir, old.dir);
        std::fs::write(&new.data, b"kept").unwrap();
        assert!(store.wipe(&stale).is_err());
        assert!(store.delete(&stale).is_err());
        assert!(store.edit(&stale, "Other", &stale.settings).is_err());
        assert!(stale.claim().is_err(), "a boot of it doesn't start");
        assert!(store.find(&format!("id:{}", stale.id)).is_err(), "nor does the list's Start");
        assert!(!stale.dir.exists(), "and nothing makes its folder again");
        assert_eq!(std::fs::read(&new.data).unwrap(), b"kept");
        assert_eq!(store.list(), vec![new.clone()]);
        // Renamed meanwhile, it is the same device: the request is for it.
        let renamed = store.edit(&new, "Phone 2", &new.settings).unwrap();
        let again = store.edit(&new, "Phone 3", &new.settings).unwrap();
        assert_eq!((again.id.as_str(), again.name.as_str()), (renamed.id.as_str(), "Phone 3"));
        // Made of something else in the same folder: no longer the same device.
        let other = image(&root.join("sdk"), "android-35", "google_apis");
        write(&Device { package: other.package(), ..again.clone() }).unwrap();
        assert!(store.wipe(&again).is_err() && store.delete(&again).is_err() && again.claim().is_err());
        assert_eq!(std::fs::read(&new.data).unwrap(), b"kept");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn devices_made_before_unique_ids_still_work() {
        let root = scratch("legacy");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let store = Store::at(&root.join("devices"));
        let old = legacy(&store, "work", "Old phone", &img);
        assert_eq!(store.list(), vec![old.clone()]);
        assert_eq!(store.find("work").unwrap(), old);
        assert_eq!(store.find("id:work").unwrap(), old);
        assert!(old.claim().is_ok());
        let stale = old.clone();
        store.delete(&old).unwrap();
        // A new device named as the old one's id was made gets another id.
        let new = store.create("Work", &img).unwrap();
        assert_ne!(new.id, "work");
        assert!(store.delete(&stale).is_err() && store.find("id:work").is_err());
        assert_eq!(store.find("work").unwrap(), new, "by its name");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_name_reads_as_an_id() {
        let root = scratch("idprefix");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let store = Store::at(&root.join("devices"));
        for name in ["id:work", "ID:work", " Id:x"] {
            assert!(store.create(name, &img).is_err(), "{name}");
        }
        let d = store.create("Phone", &img).unwrap();
        assert!(store.edit(&d, "id:phone", &d.settings).is_err());
        assert!(store.create("Kid: one", &img).is_ok() && store.create("id", &img).is_ok());
        // One named so before that was refused: id: is still the id alone.
        let target = legacy(&store, "foo", "Foo", &img);
        let _named = legacy(&store, "bar", "id:foo", &img);
        assert_eq!(store.find("id:foo").unwrap(), target);
        assert_eq!(store.find("bar").unwrap().name, "id:foo");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn terminal_boots_data_is_adopted_once_and_deleted_with_the_device() {
        let root = scratch("adopt");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let other = image(&root.join("sdk"), "android-35", "google_apis");
        let store = Store::at(&root.join("devices"));
        let file = root.join("data-0123.img");
        std::fs::write(&file, b"data").unwrap();
        let data_for = |i: &Image| (i.package() == img.package()).then(|| file.clone());
        store.adopt(&[img.clone(), other.clone()], data_for);
        store.adopt(&[img.clone(), other], data_for);
        let devices = store.list();
        assert_eq!(devices.len(), 1, "{devices:?}");
        assert_eq!((devices[0].name.as_str(), devices[0].data.as_path()), ("Android 16 (Google Play)", file.as_path()));
        assert_eq!(devices[0].image(std::slice::from_ref(&img)).map(Image::package), Some(img.package()));
        let stale = devices[0].clone();
        store.delete(&devices[0]).unwrap();
        assert!(!file.exists() && store.list().is_empty());
        // A terminal boot saves the image's /data again, and it is adopted again: the
        // old device's request doesn't touch it.
        std::fs::write(&file, b"new").unwrap();
        store.adopt(std::slice::from_ref(&img), data_for);
        let again = store.list();
        assert_eq!(again.len(), 1);
        assert_ne!(again[0].id, stale.id);
        assert!(store.delete(&stale).is_err() && store.wipe(&stale).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn many_at_once_adopt_one_device_and_make_one_of_a_name() {
        let root = scratch("race");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let dir = root.join("devices");
        let file = root.join("data-0123.img");
        std::fs::write(&file, b"data").unwrap();
        for round in 0..5 {
            let barrier = std::sync::Barrier::new(8);
            let made = std::sync::atomic::AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..8 {
                    s.spawn(|| {
                        // Each a zeroemu of its own: a Store, and a lock file opened, of its own.
                        let store = Store::at(&dir);
                        barrier.wait();
                        store.adopt(std::slice::from_ref(&img), |_| Some(file.clone()));
                        if store.create(&format!("Same {round}"), &img).is_ok() {
                            made.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    });
                }
            });
            assert_eq!(made.into_inner(), 1);
            let list = Store::at(&dir).list();
            assert_eq!(list.iter().filter(|d| d.data == file).count(), 1, "{list:?}");
            assert_eq!(list.len(), round + 2);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn backslashes_survive_device_ini() {
        let root = scratch("escape");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let store = Store::at(&root.join("devices"));
        let file = PathBuf::from(r"C:\Users\tom\AppData\Local\zeroemu\data-1.img");
        let d = store.make(r"Tom\s phone", &img, Some(&file), &Settings::default()).unwrap();
        assert_eq!(store.list(), vec![d.clone()]);
        assert_eq!((d.name.as_str(), d.data.as_path()), (r"Tom\s phone", file.as_path()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_held_lock_is_running_with_its_process_id() {
        let root = scratch("lock");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let store = Store::at(&root.join("devices"));
        let d = store.create("Phone", &img).unwrap();
        assert_eq!(d.running(), None);
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(lock_path(&d.data)).unwrap();
        crate::hostfile::try_lock(&lock).unwrap();
        std::fs::write(lock_path(&d.data), "4242\n").unwrap();
        assert_eq!(d.running(), Some(Some(4242)));
        assert!(store.delete(&d).is_err() && store.wipe(&d).is_err());
        drop(lock);
        assert_eq!(d.running(), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What a boot of a device does as it starts (kernel::Kernel::new): claims it, locks
    /// its /data, lets the claim go.
    fn boot(d: &Device) -> Result<Option<std::fs::File>, String> {
        let claim = d.claim()?;
        let locked = lock_file(&lock_path(&d.data)).map_err(|e| e.to_string());
        drop(claim);
        locked
    }

    #[test]
    fn a_running_device_keeps_its_location_with_device_ini() {
        let root = scratch("follow");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let store = Store::at(&root.join("devices"));
        let d = store.create("Phone", &img).unwrap();
        let mut f = Followed { device: d.clone(), seen: d.settings.location.clone() };
        assert_eq!(f.changed(), None);
        // Edit… in the list saves a place: it is read once, then it is where the device is.
        let city_run = Settings { location: Some(Source::Preset("city-run")), ..Settings::default() };
        let d = store.edit(&d, "Phone", &city_run).unwrap();
        assert_eq!(f.changed(), Some(Some(Source::Preset("city-run"))));
        assert_eq!(f.changed(), None);
        // Set back to none: the time zone's city, which the caller works out.
        let d = store.edit(&d, "Phone", &Settings::default()).unwrap();
        assert_eq!(f.changed(), Some(None));
        // Renamed, with more memory, meanwhile: a place chosen in the window is saved over
        // device.ini as it is now, and isn't read back as another's change.
        let more = Settings { ram_mb: Some(2048), ..d.settings.clone() };
        store.edit(&d, "Renamed", &more).unwrap();
        let point = Source::Point { lat: 12.9716, lon: 77.5946 };
        f.save(|s| s.location = Some(point.clone())).unwrap();
        let now = store.find("Renamed").unwrap();
        assert_eq!((now.settings.location.clone(), now.settings.ram_mb), (Some(point), Some(2048)));
        assert_eq!(f.changed(), None);
        // Typed to more decimals than device.ini keeps: what it keeps is no change either.
        f.save(|s| s.location = Some(Source::Point { lat: 12.971612345, lon: 77.594612345 })).unwrap();
        assert_eq!(f.changed(), None);
        // A frame chosen in the window after the list saved another place: both hold, and
        // the place is still to be followed.
        let place = Settings { location: Some(Source::Off), ..now.settings.clone() };
        store.edit(&now, "Renamed", &place).unwrap();
        f.save(|s| (s.frame, s.size) = (Some(FrameChoice::None), Some(frames::Size::Pixel))).unwrap();
        let now = store.find("Renamed").unwrap();
        assert_eq!((now.settings.location.clone(), now.settings.frame, now.settings.size), (Some(Source::Off), Some(FrameChoice::None), Some(frames::Size::Pixel)));
        assert_eq!(f.changed(), Some(Some(Source::Off)));
        // Deleted: nothing is saved, nor its folder made again.
        store.delete(&now).unwrap();
        assert!(f.save(|s| s.location = None).is_err() && !now.dir.exists());
        assert_eq!(f.changed(), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The window is up before zeroemu has the device's /data: what its menus chose until
    /// then is saved once it has.
    #[test]
    fn what_is_chosen_as_the_device_starts_is_saved_once_it_is_followed() {
        static KEEPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let root = scratch("early");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let store = Store::at(&root.join("devices"));
        let d = store.create("Phone", &img).unwrap();
        let keeps = || KEEPS.load(std::sync::atomic::Ordering::Relaxed);
        assert!(WATCH.set(Watch { device: Some(d.clone()), data: d.data.clone(), keeps }).is_ok());
        save_chosen(|s| s.size = Some(frames::Size::Pixel)).unwrap();
        save_chosen(|s| s.frame = Some(FrameChoice::None)).unwrap();
        save_chosen(|s| s.size = Some(frames::Size::Fit)).unwrap();
        assert_eq!(store.find("Phone").unwrap().settings, d.settings, "not this zeroemu's yet");
        KEEPS.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(followed().is_some());
        let now = store.find("Phone").unwrap().settings;
        assert_eq!((now.size, now.frame), (Some(frames::Size::Fit), Some(FrameChoice::None)), "in the order chosen");
        assert!(UNSAVED.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_terminal_boot_follows_the_device_the_list_makes_of_its_data_once_there_is_one() {
        let root = scratch("watch");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let store = Store::at(&root.join("devices"));
        let data = root.join("data-of-the-image.img");
        // The list hasn't made a device of it: none to follow yet.
        assert_eq!(store.with_data(&data), None);
        std::fs::write(&data, "saved").unwrap();
        let made = store.make("Android 16", &img, Some(&data), &Settings::default()).unwrap();
        assert_eq!(store.with_data(&data), Some(made.clone()));
        // A --device boot's is the one it was given, found or not.
        let watch = Watch { device: Some(made.clone()), data: PathBuf::from("/nowhere"), keeps: || true };
        assert_eq!(watch.find(), Some(made));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_boot_and_a_delete_take_turns() {
        let root = scratch("turns");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let store = Store::at(&root.join("devices"));
        let d = store.create("Phone", &img).unwrap();
        // The boot first: the delete is refused.
        let running = boot(&d).unwrap().expect("free");
        assert!(store.delete(&d).unwrap_err().contains("running"));
        drop(running);
        // The delete first: the boot is refused, and makes nothing.
        store.delete(&d).unwrap();
        assert!(boot(&d).is_err());
        assert!(!d.dir.exists() && !lock_path(&d.data).exists());
        // A delete asked for while a boot holds its claim waits for it, and then
        // finds /data locked, whenever it was asked.
        let d = store.create("Phone", &img).unwrap();
        let (claimed_tx, claimed) = std::sync::mpsc::channel();
        let (stop_tx, stop) = std::sync::mpsc::channel::<()>();
        let booted = std::thread::spawn({
            let d = d.clone();
            move || {
                let claim = d.claim().unwrap();
                claimed_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(200));
                let data = lock_file(&lock_path(&d.data)).unwrap().expect("free");
                drop(claim);
                stop.recv().unwrap();
                drop(data);
            }
        });
        claimed.recv().unwrap();
        assert!(Store::at(&root.join("devices")).delete(&d).unwrap_err().contains("running"));
        stop_tx.send(()).unwrap();
        booted.join().unwrap();
        assert_eq!(store.list(), vec![d]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn deleting_an_adopted_device_keeps_its_lock_file() {
        let root = scratch("lockfile");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let store = Store::at(&root.join("devices"));
        let file = root.join("data-0123.img");
        std::fs::write(&file, b"data").unwrap();
        store.adopt(std::slice::from_ref(&img), |_| Some(file.clone()));
        let d = store.list().remove(0);
        // A terminal boot of the image has the lock file open, waiting its turn.
        let waiting = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(lock_path(&file)).unwrap();
        store.delete(&d).unwrap();
        assert!(!file.exists() && lock_path(&file).exists());
        // It gets the lock, and then no one else can: it is on the file they open too.
        crate::hostfile::try_lock(&waiting).unwrap();
        assert!(same_file(&waiting, &lock_path(&file)).unwrap());
        assert!(lock_file(&lock_path(&file)).unwrap().is_none());
        drop(waiting);
        assert!(lock_file(&lock_path(&file)).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_on_a_file_no_longer_there_is_no_lock() {
        let root = scratch("replaced");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("data.img.lock");
        let old = lock_file(&path).unwrap().unwrap();
        // Something deletes the file (an older zeroemu deleting a device did).
        std::fs::remove_file(&path).unwrap();
        assert!(!same_file(&old, &path).unwrap());
        // Then whoever locks the path gets the file there now; and a second can't.
        let now = lock_file(&path).unwrap().expect("the file there now is free");
        assert!(same_file(&now, &path).unwrap());
        assert!(lock_file(&path).unwrap().is_none());
        drop((old, now));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_are_kept_and_old_devices_get_the_defaults() {
        let root = scratch("settings");
        let img = image(&root.join("sdk"), "android-36.1", "google_apis_playstore");
        let store = Store::at(&root.join("devices"));
        // Made before settings: name, image, nothing else.
        let old = store.create("Old", &img).unwrap();
        assert_eq!(store.find("Old").unwrap().settings, Settings::default());
        let settings = Settings {
            display: Some(Display::new(720, 1280, 320).unwrap()),
            ram_mb: Some(2048),
            cpus: Some(4),
            network: Some(false),
            time_zone: Some("Asia/Kolkata".into()),
            location: Some(Source::Point { lat: 12.97, lon: 77.59 }),
            frame: FrameChoice::parse("pixel-10").ok(),
            punch_hole: Some(false),
            size: Some(frames::Size::Physical),
            others: Vec::new(),
        };
        let d = store.create_with("Small", &img, &settings).unwrap();
        assert_eq!(store.find("Small").unwrap().settings, settings);
        // A rename keeps them; set_settings changes them; a stale device can't.
        let d = store.edit(&d, "Small phone", &d.settings).unwrap();
        assert_eq!(store.find("Small phone").unwrap().settings, settings);
        let fewer = Settings { cpus: Some(2), ..settings.clone() };
        store.edit(&d, &d.name, &fewer).unwrap();
        assert_eq!(store.find("Small phone").unwrap().settings.cpus, Some(2));
        store.delete(&old).unwrap();
        assert!(store.edit(&old, &old.name, &fewer).is_err());
        // Nonsense reads as the default; keys from a newer zeroemu survive a rename.
        let ini = d.ini();
        let text = std::fs::read_to_string(&ini).unwrap() + "screen=7x9\nram=12\ncpus=0\nnetwork=maybe\nlocation=north\nframe=brick\npunch-hole=oval\nsize=huge\nfuture=yes\n";
        let text = text.replace("timezone=Asia/Kolkata", "timezone=Mars/Olympus");
        std::fs::write(&ini, text).unwrap();
        let now = store.find("Small phone").unwrap();
        assert_eq!((now.settings.ram_mb, now.settings.network), (None, None));
        assert_eq!((now.settings.frame, now.settings.punch_hole, now.settings.size), (None, None, None));
        // A zone this host's database hasn't is kept as written, for a host that has it.
        assert_eq!(now.settings.time_zone.as_deref(), Some("Mars/Olympus"));
        let renamed = store.edit(&now, "Again", &now.settings).unwrap();
        assert!(std::fs::read_to_string(renamed.ini()).unwrap().contains("future=yes\n"));
        assert!(std::fs::read_to_string(renamed.ini()).unwrap().contains("timezone=Mars/Olympus\n"));
        // A newer zeroemu's line with an escaped line break stays one line: what
        // follows the \n is no setting of this one's.
        let ini = renamed.ini();
        std::fs::write(&ini, std::fs::read_to_string(&ini).unwrap().replace("network=on\n", "") + "notes=first\\nnetwork=off\n").unwrap();
        let before = store.find("Again").unwrap();
        assert_eq!(before.settings.network, None);
        let again = store.edit(&before, "Once more", &before.settings).unwrap();
        let text = std::fs::read_to_string(again.ini()).unwrap();
        assert!(text.contains("notes=first\\nnetwork=off\n") && !text.lines().any(|l| l == "network=off"), "{text}");
        assert_eq!(store.find("Once more").unwrap().settings.network, None);
        // A known key spelled with an escape is the known key: not kept as a line of
        // its own, where it would win over the setting written before it.
        let ini = again.ini();
        std::fs::write(&ini, std::fs::read_to_string(&ini).unwrap() + "net\\work=off\n").unwrap();
        let spelled = store.find("Once more").unwrap();
        assert_eq!(spelled.settings.network, Some(false));
        let on = store.edit(&spelled, "Once more", &Settings { network: None, ..spelled.settings.clone() }).unwrap();
        assert_eq!(store.find("Once more").unwrap().settings.network, None, "{:?}", std::fs::read_to_string(on.ini()));
        // A setting changed in the file while the form was open stays, unless the form
        // changed it too.
        let opened = store.find("Once more").unwrap();
        std::fs::write(&ini, std::fs::read_to_string(&ini).unwrap() + "cpus=3\n").unwrap();
        let saved = store.edit(&opened, "Once more", &Settings { ram_mb: Some(2048), ..opened.settings.clone() }).unwrap();
        assert_eq!((saved.settings.cpus, saved.settings.ram_mb), (Some(3), Some(2048)));
        // Shown with its defaults made none (network=on as no setting), a field the form
        // left alone is unchanged though the file says it explicitly: a change made in
        // the file meanwhile stays.
        std::fs::write(&ini, std::fs::read_to_string(&ini).unwrap() + "network=on\n").unwrap();
        let explicit = store.find("Once more").unwrap();
        assert_eq!(explicit.settings.network, Some(true));
        let shown = explicit.shown_as(Settings { network: None, ..explicit.settings.clone() });
        std::fs::write(&ini, std::fs::read_to_string(&ini).unwrap() + "network=off\n").unwrap();
        let kept = store.edit(&shown, "Once more", &shown.settings).unwrap();
        assert_eq!(kept.settings.network, Some(false));
        let on = kept;
        // A line added while the form was open stays when it saves.
        std::fs::write(&ini, std::fs::read_to_string(&ini).unwrap() + "added=later\n").unwrap();
        store.edit(&on, "Once more", &on.settings).unwrap();
        assert!(std::fs::read_to_string(&ini).unwrap().contains("added=later\n"));
        let again = store.find("Once more").unwrap();
        // Edit changes the name and the settings together, or neither.
        let fewer = Settings { cpus: Some(2), ..again.settings.clone() };
        let other = store.create("Taken", &img).unwrap();
        assert!(store.edit(&again, "Taken", &fewer).is_err());
        assert_eq!(store.find("Once more").unwrap().settings.cpus, again.settings.cpus);
        let edited = store.edit(&again, "Edited", &fewer).unwrap();
        assert_eq!((edited.name.as_str(), store.find("Edited").unwrap().settings.cpus), ("Edited", Some(2)));
        // A device saved with one core, as zeroemu once allowed, has the fewest it can.
        std::fs::write(edited.ini(), std::fs::read_to_string(edited.ini()).unwrap().replace("cpus=2\n", "cpus=1\n")).unwrap();
        assert_eq!(store.find("Edited").unwrap().settings.cpus, Some(crate::kernel::MIN_CPUS));
        store.delete(&other).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn time_zones_are_checked_against_the_tz_database() {
        assert!(check_time_zone("../etc/passwd").is_err());
        assert!(check_time_zone("Asia Kolkata").is_err());
        if zoneinfo_dir().is_some() {
            assert!(check_time_zone("Asia/Kolkata").is_ok());
            assert!(check_time_zone("Mars/Olympus").is_err());
            // Android matches names with their case, and only zones are zones, with or
            // without the host's index.
            for index in [None, Some("Z Asia/Kolkata 5:53:28 - LMT 1854 J 28\nL America/New_York US/Eastern\n")] {
                assert!(known_zone("Asia/Kolkata", index), "{index:?}");
                assert!(known_zone("US/Eastern", index), "{index:?}");
                assert!(!known_zone("asia/kolkata", index) && !known_zone("posixrules", index) && !known_zone("Mars/Olympus", index), "{index:?}");
                assert!(!known_zone("Factory", index), "Android hasn't it");
            }
            assert!(check_time_zone("asia/kolkata").is_err());
            assert!(check_time_zone("zone.tab").is_err());
            assert!(check_time_zone("posix/Asia/Kolkata").is_err());
            // A zone file with no zone's name: the database's index doesn't list it.
            assert!(check_time_zone("posixrules").is_err());
            assert!(check_time_zone("US/Eastern").is_ok(), "a link is a name");
            assert!(time_zones().iter().any(|z| z == "Europe/Berlin"));
        }
    }
}
