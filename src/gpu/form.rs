//! What the list of devices and its form (New Device, Edit) offer, and what is typed in
//! the form as a device's settings and back: the same on every host. The windows showing
//! them are window_macos/list.rs and window_windows/list.rs.

use super::Display;
use super::frames::{FRAMES, Frame, FrameChoice};
use crate::app;
use crate::devices::{self, Settings, Store};
use crate::kernel::MIN_CPUS;
use crate::location::{self, Source};
use crate::sdk::{self, Image, Support};

/// The SDK's images now: the list looks again whenever it shows, as the way to get one
/// it gives is to install it.
pub fn installed_images() -> Vec<Image> {
    sdk::find().filter(|s| s.exists()).map(|s| s.images()).unwrap_or_default()
}

/// A device in the Start Device menu.
pub struct StartItem {
    pub id: String,
    pub name: String,
    /// It has a checkmark, and choosing it brings its window forward.
    pub running: bool,
    /// Its image is installed, and it isn't on its way up already.
    pub can: bool,
}

/// What the Start Device menu has now: the list's devices, in its order.
pub fn start_items() -> Vec<StartItem> {
    // A unit test's would be the user's own devices.
    let Some(store) = Store::open().filter(|_| !cfg!(test)) else { return Vec::new() };
    let images = installed_images();
    store.adopt(&images, |i| crate::default_data_image(&i.system_img()));
    let devices: Vec<_> = store.list().into_iter().map(|d| (d.running().is_some(), d)).collect();
    let mut starting = app::starting();
    starting.settle(|id| devices.iter().any(|(running, d)| *running && d.id == id));
    let item = |(running, d): (bool, devices::Device)| StartItem { can: running || d.image(&images).is_some() && !starting.has(&d.id), id: d.id, name: d.name, running };
    devices.into_iter().map(item).collect()
}

/// Starts the device `id`, chosen in that menu, or has `show` bring forward the zeroemu
/// that runs it by now.
pub fn start_or_show(id: &str, show: impl FnMut(u32)) -> Result<(), String> {
    let store = Store::open().ok_or("there's nowhere that devices are kept")?;
    let d = store.find(&format!("id:{id}"))?;
    match d.running() {
        Some(pid) => pid.into_iter().for_each(show),
        None if app::starting().has(id) => {}
        None => app::start_device(id)?,
    }
    Ok(())
}

/// The image the form chooses first: the tested one, or else the first that boots.
/// None when none of them boots, when there's nothing to create.
pub fn default_image(supports: &[Support]) -> Option<usize> {
    supports.iter().position(|s| *s == Support::Tested).or_else(|| supports.iter().position(Support::boots))
}

/// The SDK's command installing the tested image, when there's an SDK.
pub fn install_command() -> Option<String> {
    sdk::find().filter(|s| s.exists()).map(|s| s.sdkmanager(&sdk::tested_package()))
}

/// What the form says when images are installed but none of them can boot: what to
/// install, and why the tested image can't if it is one of them (then it is to be
/// installed again). `command` installs it.
pub fn cant_start_text(tested_why: Option<&str>, command: Option<&str>) -> String {
    let mut text = match tested_why {
        Some(why) => format!(
            "The image zeroemu is tested with is installed but can't start ({why}). Remove it in SDK Manager, then install it again and make a device"
        ),
        None => "Those installed are listed below, with why the one shown can't start. Install the image zeroemu is tested with, then make a device".to_string(),
    };
    match command {
        Some(c) => text += &format!(":\n\n{c}"),
        None => text += &format!(": {}.", sdk::tested_package()),
    }
    text
}

/// What the form calls each image: its Android version and kind, with its level, then
/// its ABI, where two would otherwise read the same (android-36 and android-36.1 are
/// both Android 16).
pub fn image_titles(images: &[Image]) -> Vec<String> {
    let mut titles: Vec<String> = images.iter().map(devices::image_shown).collect();
    for more in [|i: &Image| format!(" · API {}", i.api), |i: &Image| format!(" · {}", i.abi)] {
        let same: Vec<bool> = titles.iter().map(|t| titles.iter().filter(|u| *u == t).count() > 1).collect();
        for (i, same) in same.into_iter().enumerate() {
            if same {
                titles[i] += &more(&images[i]);
            }
        }
    }
    titles
}

/// Memory a device can be given, in MB: as Android Studio offers, up to what zeroemu
/// maps. The default, 4096, is stored as no setting.
const RAM_CHOICES: [u64; 11] = [1024, 1536, 2048, 3072, 4096, 6144, 8192, 12288, 16384, 24576, 32768];
pub const RAM_DEFAULT: u64 = 4096;

/// What the form's location popup offers, in order (separators aside).
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    /// No setting: its time zone's city (location::default_for_zone).
    ZoneCity,
    Fixed(Source),
    /// Coordinates typed in the field below.
    Custom,
}

pub fn places() -> Vec<Place> {
    let mut out = vec![Place::ZoneCity, Place::Fixed(Source::Off)];
    out.extend(location::PRESETS.iter().map(|p| Place::Fixed(Source::Preset(p.id))));
    out.push(Place::Custom);
    out
}

/// The location popup's items, each an index into `places()` and its title, or None for a
/// line: before the places, before the routes, and before Custom.
pub fn place_items() -> Vec<Option<(usize, String)>> {
    let route = |p: &Place| matches!(p, Place::Fixed(Source::Preset(id)) if location::PRESETS.iter().any(|q| q.id == *id && matches!(q.kind, location::Kind::Route { .. })));
    let all = places();
    let mut items = Vec::new();
    for (i, p) in all.iter().enumerate() {
        if i == 2 || (route(p) && !all[..i].iter().any(route)) || *p == Place::Custom {
            items.push(None);
        }
        let title = match p {
            Place::ZoneCity => "Its time zone's main city".to_string(),
            Place::Fixed(Source::Off) => "None (no GPS signal)".to_string(),
            Place::Fixed(s) if route(p) => format!("{} (moving)", s.shown()),
            Place::Fixed(s) => s.shown(),
            Place::Custom => "Custom coordinates".to_string(),
        };
        items.push(Some((i, title)));
    }
    items
}

/// What the form's Device popup offers, in order: sizes of no phone in particular, then
/// the phones there are frames of, by maker. Choosing one gives the device its screen, and
/// its frame.
pub struct Model {
    pub name: &'static str,
    pub display: Display,
    pub phone: Option<&'static Frame>,
}

pub fn models() -> Vec<Model> {
    let sizes = Display::PRESETS.iter().map(|&(name, display)| Model { name, display, phone: None });
    sizes.chain(FRAMES.iter().map(|f| Model { name: f.name, display: f.display, phone: Some(f) })).collect()
}

/// The popup's items: an index into `models()`, or None for a line between makers; and
/// last, for Custom, the index after theirs.
pub fn model_items(models: &[Model]) -> Vec<Option<usize>> {
    let maker = |i: usize| models.get(i).map(|m| m.phone.map(|f| f.maker));
    let mut out = Vec::new();
    for i in 0..=models.len() {
        if i > 0 && maker(i) != maker(i - 1) {
            out.push(None);
        }
        out.push(Some(i));
    }
    out
}

/// What the Device popup calls the one at `i`, an item of model_items.
pub fn model_title(models: &[Model], i: usize) -> String {
    models.get(i).map_or("Custom".into(), |m| format!("{} · {} × {} · {} dpi", m.name, m.display.width, m.display.height, m.display.dpi))
}

/// The densities the form suggests, Android's own.
pub const DENSITIES: [u32; 13] = [120, 160, 213, 240, 280, 320, 360, 400, 420, 440, 480, 560, 640];

/// What the form says of the screen typed: its size as apps see it.
pub fn dp_shown(d: Option<Display>) -> String {
    d.map_or("not a screen Android can have".into(), |d| format!("{} × {} dp", d.dp().0, d.dp().1))
}

/// The memory popup's items, in MB, with the `now` a device has.
pub fn ram_choices(now: u64) -> Vec<u64> {
    let mut all: Vec<u64> = RAM_CHOICES.iter().copied().filter(|mb| devices::check_ram(*mb).is_ok()).collect();
    if !all.contains(&now) {
        all.push(now);
        all.sort();
    }
    all
}

/// The cores popup's items: cpus_item and item_cpus say which is which. `now` is what a
/// device has. The last is the most, which cpus_item takes.
pub fn cpus_items(now: usize) -> (Vec<String>, usize) {
    let host = crate::kernel::host_cpus();
    let most = host.max(now).max(MIN_CPUS);
    (std::iter::once(format!("All of {}'s ({host})", sdk::host_name())).chain((MIN_CPUS..=most).map(|n| n.to_string())).collect(), most)
}

/// The model a device with this screen and frame is: the phone, if it has its frame and a
/// screen of its shape, of however many pixels, else the first with the screen. A phone's
/// screen in another phone's frame is neither phone.
pub fn model_of(models: &[Model], display: Display, frame: Option<FrameChoice>) -> Option<usize> {
    let panel = (display.width, display.height);
    let phone = models.iter().position(|m| m.phone.is_some_and(|f| frame == Some(FrameChoice::Phone(f)) && f.part(panel) == panel));
    let framed = matches!(frame, Some(FrameChoice::Phone(_)));
    phone.or_else(|| models.iter().position(|m| m.display == display && !(framed && m.phone.is_some())))
}

/// The other side of a phone's screen, in its shape, for a width or a height typed: a
/// phone in a frame keeps its shape. None if that isn't a number.
pub fn other_side(phone: &Frame, typed: &str, width: bool) -> Option<u32> {
    let n = typed.trim().parse::<u32>().ok().filter(|n| (1..=9999).contains(n))?;
    Some(if width { phone.height_at(n) } else { phone.width_at(n) })
}

/// The settings as the form's controls hold them, before they are checked: what a
/// refused form opens again with.
#[derive(Clone, Debug, PartialEq)]
pub struct Raw {
    pub width: String,
    pub height: String,
    pub dpi: String,
    /// The device's, until Device is changed: a phone has its own, and anything else no
    /// phone's.
    pub frame: Option<FrameChoice>,
    /// Device says that frame's phone, whose screen keeps its shape.
    pub phone: bool,
    pub ram_mb: u64,
    /// 0 for all of the host's.
    pub cpus: usize,
    pub network: bool,
    /// Empty for the host's.
    pub zone: String,
    pub place: Place,
    pub coords: String,
    /// The time zone box's entry for the host's, as the form showed it: the host's zone
    /// may change while it shows.
    pub mine: String,
    /// Device says Custom, though the size and density may still be a model's: it
    /// was chosen, and Advanced Settings opened for them.
    pub custom: bool,
}

impl Raw {
    /// The screen the fields hold, if it can be one.
    pub fn display(&self) -> Option<Display> {
        Display::new(self.width.trim().parse().ok()?, self.height.trim().parse().ok()?, self.dpi.trim().parse().ok()?).ok()
    }

    pub fn from_settings(s: &Settings) -> Raw {
        let d = s.display.unwrap_or(Display::DEFAULT);
        let (place, coords) = match &s.location {
            None => (Place::ZoneCity, String::new()),
            // As saved (to_ini's six decimals), so that an edit that doesn't touch
            // them doesn't move the device.
            Some(Source::Point { lat, lon }) => (Place::Custom, format!("{}, {}", trim_decimals(*lat), trim_decimals(*lon))),
            Some(other) => (Place::Fixed(other.clone()), String::new()),
        };
        // One with a phone's screen and no frame of its own set has that phone's.
        let models = models();
        // In the frame of a phone of another shape, chosen as the device ran, the screen is
        // the part of it that Android has then: the form only has a phone in its own shape.
        let d = match s.frame {
            Some(FrameChoice::Phone(f)) if f.fits(d) => {
                let (width, height) = f.part((d.width, d.height));
                Display { width, height, ..d }
            }
            _ => d,
        };
        let model = model_of(&models, d, s.frame);
        let phone = model.and_then(|i| models[i].phone).map(FrameChoice::Phone);
        let frame = s.frame.or(phone);
        Raw {
            width: d.width.to_string(),
            height: d.height.to_string(),
            dpi: d.dpi.to_string(),
            frame,
            phone: phone.is_some() && frame == phone,
            ram_mb: s.ram_mb.unwrap_or(RAM_DEFAULT),
            cpus: s.cpus.unwrap_or(0),
            network: s.network != Some(false),
            zone: s.time_zone.clone().unwrap_or_default(),
            place,
            coords,
            mine: same_zone_label(),
            custom: model.is_none(),
        }
    }

    /// The settings, or what is wrong with them. Defaults are stored as no setting, so
    /// the device follows them if they change. What `base` (the device's settings
    /// before) has that the form doesn't show stays.
    pub fn to_settings(&self, base: &Settings) -> Result<Settings, String> {
        let num = |what: &str, v: &str| v.trim().parse::<u32>().map_err(|_| format!("the screen's {what} is a number, not {:?}", v.trim()));
        let display = Display::new(num("width", &self.width)?, num("height", &self.height)?, num("density", &self.dpi)?)?;
        let zone = self.zone.trim();
        let time_zone = if zone.is_empty() || zone == self.mine {
            None
        } else {
            // One saved as it was (perhaps on a newer computer) stays; one typed is checked.
            if base.time_zone.as_deref() != Some(zone) {
                devices::check_time_zone(zone)?;
            }
            Some(zone.to_string())
        };
        let location = match &self.place {
            Place::ZoneCity => None,
            Place::Fixed(s) => Some(s.clone()),
            Place::Custom => match Source::parse(&self.coords)? {
                p @ Source::Point { .. } => Some(p),
                _ => return Err(format!("coordinates are a latitude and a longitude, such as 28.6129, 77.2295, not {:?}", self.coords.trim())),
            },
        };
        // As from_settings had it: a phone's own screen, without its frame said, is that phone.
        let models = models();
        let usual = model_of(&models, display, None).and_then(|i| models[i].phone).map(FrameChoice::Phone);
        let frame = if base.frame.is_none() && self.frame == usual { None } else { self.frame };
        Ok(Settings {
            display: (display != Display::DEFAULT).then_some(display),
            ram_mb: (self.ram_mb != RAM_DEFAULT).then_some(devices::check_ram(self.ram_mb)?),
            cpus: (self.cpus != 0).then_some(self.cpus),
            network: (!self.network).then_some(false),
            time_zone,
            location,
            frame,
            punch_hole: base.punch_hole,
            size: base.size,
            others: base.others.clone(),
        })
    }
}

/// A coordinate to six decimals (about 10 cm), without the zeros at the end.
pub fn trim_decimals(v: f64) -> String {
    let s = format!("{v:.6}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// What the time zone box says for no setting, before the host's zone.
fn same_zone() -> String {
    format!("Same as {}", sdk::host_name())
}

/// The time zone box's entry for no setting, exactly: only it means the host's (text
/// that merely starts the same is a zone, and checked as one).
pub fn same_zone_label() -> String {
    format!("{} ({})", same_zone(), devices::host_time_zone().unwrap_or_else(|| "unknown".into()))
}

/// The cores popup's item for `cpus` (0 for all of the host's), whose last item is
/// `most`: the first is all of the host's, then MIN_CPUS and up.
pub fn cpus_item(cpus: usize, most: usize) -> usize {
    match cpus {
        0 => 0,
        n => n.clamp(MIN_CPUS, most) - MIN_CPUS + 1,
    }
}

/// The cores the popup's item `i` stands for: cpus_item's other way round.
pub fn item_cpus(i: usize) -> usize {
    match i {
        0 => 0,
        i => i + MIN_CPUS - 1,
    }
}

/// Memory as the form shows it: "4 GB", "1.5 GB", or in MB when it isn't a half.
pub fn ram_shown(mb: u64) -> String {
    match mb % 1024 {
        0 => format!("{} GB", mb / 1024),
        512 => format!("{}.5 GB", mb / 1024),
        _ => format!("{mb} MB"),
    }
}

/// What Advanced Settings holds that isn't the default, for when it is closed.
/// Location is shown always, so not said here.
pub fn advanced_summary(raw: &Raw) -> String {
    let mut parts = Vec::new();
    // A model's screen shows in Device; one chosen as Custom, though it is a model's
    // size, is said here, as Device says only Custom, and so is a phone's of another size
    // than its own.
    let models = models();
    let shown = |d: Display| model_of(&models, d, raw.frame).is_some_and(|i| models[i].display == d);
    if let Some(d) = raw.display().filter(|d| raw.custom || !shown(*d)) {
        parts.push(format!("{} × {} at {} dpi", d.width, d.height, d.dpi));
    }
    if raw.ram_mb != RAM_DEFAULT {
        parts.push(ram_shown(raw.ram_mb));
    }
    if raw.cpus != 0 {
        parts.push(format!("{} cores", raw.cpus));
    }
    if !raw.network {
        parts.push("no network".into());
    }
    let zone = raw.zone.trim();
    if !zone.is_empty() && zone != raw.mine {
        parts.push(zone.to_string());
    }
    if parts.is_empty() { "(defaults)".into() } else { format!("({})", parts.join(", ")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::frames::Look;

    fn image(sdk: &std::path::Path, level: &str, tag: &str, release: &str) -> Image {
        let dir = sdk.join("system-images").join(level).join(tag).join(sdk::host_abi());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("build.prop"), format!("ro.build.version.release={release}\n")).unwrap();
        Image::from_dir(&dir)
    }

    #[test]
    fn the_cores_popup_starts_at_the_fewest_a_device_can_have() {
        // All of the Mac's, then 2, 3, ... up to the Mac's.
        assert_eq!((cpus_item(0, 10), item_cpus(0)), (0, 0));
        assert_eq!((cpus_item(MIN_CPUS, 10), item_cpus(1)), (1, MIN_CPUS));
        assert_eq!((cpus_item(10, 10), item_cpus(10 - MIN_CPUS + 1)), (10 - MIN_CPUS + 1, 10));
        for n in MIN_CPUS..=10 {
            assert_eq!(item_cpus(cpus_item(n, 10)), n);
        }
        // Fewer than it can have shows as the fewest, more than the list as its last.
        assert_eq!((cpus_item(1, 10), cpus_item(12, 10)), (1, 10 - MIN_CPUS + 1));
    }

    #[test]
    fn the_form_reads_back_what_a_device_has() {
        // Nothing set: the form shows the defaults, and saves nothing.
        let none = Raw::from_settings(&Settings::default());
        assert_eq!((none.width.as_str(), none.height.as_str(), none.dpi.as_str(), none.ram_mb, none.cpus), ("1080", "2400", "420", 4096, 0));
        assert_eq!(none.to_settings(&Settings::default()).unwrap(), Settings::default());
        // Everything set comes back the same.
        let all = Settings {
            display: Some(Display::new(720, 1280, 320).unwrap()),
            ram_mb: Some(2048),
            cpus: Some(4),
            network: Some(false),
            time_zone: Some("Asia/Kolkata".into()),
            location: Some(Source::Point { lat: 12.9716, lon: 77.5946 }),
            frame: Some(FrameChoice::None),
            punch_hole: Some(false),
            size: Some(crate::gpu::frames::Size::Pixel),
            others: vec!["future=yes".into()],
        };
        // A phone's own screen, with nothing said of a frame, as before there were any: that
        // phone, whose shape a size typed keeps. Its frame is only saved once it's needed.
        let nine = Settings { display: Some(Display::new(1080, 2424, 420).unwrap()), ..Settings::default() };
        let raw = Raw::from_settings(&nine);
        assert_eq!((raw.phone, raw.frame, raw.custom), (true, FrameChoice::parse("pixel-9").ok(), false));
        assert_eq!(raw.to_settings(&nine).unwrap(), nine);
        let large = Raw { width: "1200".into(), height: "2694".into(), ..raw };
        assert_eq!(large.to_settings(&nine).unwrap().frame, FrameChoice::parse("pixel-9").ok());
        // Bare, it stays bare, and a phone with a preset's size stays that phone.
        for frame in ["none", "pixel-9", "pixel-10"] {
            let s = Settings { frame: FrameChoice::parse(frame).ok(), ..nine.clone() };
            let raw = Raw::from_settings(&s);
            assert_eq!((raw.phone, raw.to_settings(&s).unwrap()), (frame.starts_with("pixel"), s), "{frame}");
        }
        // In another phone's frame it is that phone, with the part of the screen it has, and
        // unchanged if nothing is typed: Store::edit compares it with itself.
        let s = Settings { frame: FrameChoice::parse("galaxy-s26").ok(), ..nine.clone() };
        let raw = Raw::from_settings(&s);
        assert_eq!((raw.phone, raw.custom, raw.width.as_str(), raw.height.as_str()), (true, false, "1080", "2340"));
        assert_eq!((raw.frame, raw.to_settings(&s).unwrap().display), (s.frame, Display::new(1080, 2340, 420).ok()));
        let eight = Raw { frame: FrameChoice::parse("pixel-8").ok(), phone: true, ..none };
        assert_eq!(eight.to_settings(&Settings::default()).unwrap().frame, FrameChoice::parse("pixel-8").ok());
        let raw = Raw::from_settings(&all);
        assert_eq!(raw.place, Place::Custom);
        assert_eq!(raw.to_settings(&all).unwrap(), all);
        // What can't be: said, not saved.
        let bad = Raw { width: "7".into(), ..raw.clone() };
        assert!(bad.to_settings(&all).is_err());
        let bad = Raw { coords: "north".into(), ..raw.clone() };
        assert!(bad.to_settings(&all).is_err());
        let mine = Raw { zone: same_zone_label(), place: Place::Fixed(Source::Off), ..raw.clone() };
        let s = mine.to_settings(&all).unwrap();
        assert_eq!((s.time_zone, s.location), (None, Some(Source::Off)));
        let typo = Raw { zone: format!("{} typo", same_zone()), ..raw };
        assert!(typo.to_settings(&all).is_err(), "not the Mac's: a zone, and none");
    }

    /// A phone chosen with Device has its screen and its frame, and is the one Device says
    /// when the form opens again.
    #[test]
    fn a_phone_is_its_screen_and_its_frame() {
        let models = models();
        for (i, m) in models.iter().enumerate() {
            let frame = m.phone.map(FrameChoice::Phone);
            assert_eq!(model_of(&models, m.display, frame).map(|i| models[i].name), Some(m.name));
            let look = Look::new(frame.as_ref(), true, m.display);
            if let Some(f) = m.phone {
                assert_eq!(look.frame.map(|f| f.id), Some(f.id), "{}", m.name);
            } else {
                assert_eq!(frame, None, "{}: the usual one", m.name);
            }
            // A device without a frame is still that model, or another of its screen.
            assert_eq!(model_of(&models, m.display, Some(FrameChoice::None)).map(|i| models[i].display), Some(m.display));
            assert!(i < models.len());
        }
        assert_eq!(model_of(&models, Display { width: 1234, height: 2468, dpi: 420 }, None), None);
        // A phone of more pixels is that phone, in its shape: the side not typed follows.
        for f in FRAMES {
            let d = f.display;
            assert_eq!((other_side(f, &d.width.to_string(), true), other_side(f, &d.height.to_string(), false)), (Some(d.height), Some(d.width)), "{}", f.id);
            let large = Display { width: 1200, height: other_side(f, " 1200 ", true).unwrap(), dpi: 420 };
            assert_eq!(model_of(&models, large, Some(FrameChoice::Phone(f))).map(|i| models[i].name), Some(f.name));
            assert_eq!(model_of(&models, large, None), None);
            assert_eq!((other_side(f, "", true), other_side(f, "12x", true), other_side(f, "99999999", false)), (None, None, None));
        }
        // In another phone's frame, a size is still that size, but a phone not that phone.
        let s26 = FrameChoice::parse("galaxy-s26").ok();
        let of = |display, frame| model_of(&models, display, frame).map(|i| models[i].name);
        assert_eq!(of(Display::DEFAULT, s26), Some("Medium Phone"));
        let nine = Display { width: 1080, height: 2424, dpi: 420 };
        assert_eq!((of(nine, None), of(nine, Some(FrameChoice::None)), of(nine, s26)), (Some("Pixel 9"), Some("Pixel 9"), None));
        // Lines between the sizes, each maker's phones and Custom, and nowhere else.
        let items = model_items(&models);
        let makers = FRAMES.iter().map(|f| f.maker).collect::<std::collections::BTreeSet<_>>().len();
        assert_eq!(items.iter().filter(|i| i.is_none()).count(), makers + 1);
        assert_eq!(items.last(), Some(&Some(models.len())));
        assert!(items.windows(2).all(|w| w[0].is_some() || w[1].is_some()));
    }

    #[test]
    fn closed_advanced_settings_say_what_isnt_the_default() {
        let defaults = Raw::from_settings(&Settings::default());
        assert_eq!(advanced_summary(&defaults), "(defaults)");
        // A model's screen shows in Device, so isn't repeated.
        let tablet = Raw { width: "2560".into(), height: "1600".into(), dpi: "320".into(), ..defaults.clone() };
        assert_eq!(advanced_summary(&tablet), "(defaults)");
        // Custom, though a model's size: said, as Device says only Custom.
        let custom = Raw { width: "1080".into(), height: "2424".into(), dpi: "420".into(), custom: true, ..defaults.clone() };
        assert_eq!(advanced_summary(&custom), "(1080 × 2424 at 420 dpi)");
        // A phone of another size than its own, though another phone's: said, as Device
        // says the phone's own.
        let s25 = Raw { frame: FrameChoice::parse("galaxy-s25").ok(), width: "1440".into(), height: "3120".into(), dpi: "600".into(), ..defaults.clone() };
        assert_eq!(advanced_summary(&s25), "(1440 × 3120 at 600 dpi)");
        let changed = Raw {
            width: "1440".into(),
            height: "3120".into(),
            dpi: "560".into(),
            ram_mb: 2048,
            cpus: 2,
            network: false,
            zone: "Europe/Berlin".into(),
            place: Place::Fixed(Source::Preset("city-run")),
            ..defaults
        };
        // The location isn't: it shows with Device, outside Advanced Settings.
        assert_eq!(advanced_summary(&changed), "(1440 × 3120 at 560 dpi, 2 GB, 2 cores, no network, Europe/Berlin)");
    }

    #[test]
    fn images_that_read_the_same_get_their_level() {
        let sdk = std::env::temp_dir().join(format!("zeroemu-titles-{}", std::process::id()));
        let images = [
            image(&sdk, "android-36.1", "google_apis", "16"),
            image(&sdk, "android-36.1", "google_apis_playstore", "16"),
            image(&sdk, "android-36", "google_apis", "16"),
        ];
        assert_eq!(image_titles(&images), [
            "Android 16 · Google APIs · API 36.1",
            "Android 16 · Google Play",
            "Android 16 · Google APIs · API 36",
        ]);
        let _ = std::fs::remove_dir_all(&sdk);
    }

    #[test]
    fn the_form_chooses_the_tested_image_else_the_first_that_boots() {
        let no = || Support::Unsupported("needs Android 10 or newer".into());
        assert_eq!(default_image(&[no(), Support::Untested, Support::Tested]), Some(2));
        assert_eq!(default_image(&[no(), Support::Untested, Support::Untested]), Some(1));
        // None boots: nothing to create, the form shows them from the first.
        assert_eq!(default_image(&[no(), no()]), None);
        assert_eq!(default_image(&[]), None);
    }

    #[test]
    fn images_none_of_which_boot_say_what_to_install() {
        let other = cant_start_text(None, Some("sdkmanager \"x\""));
        assert!(other.contains("Install the image zeroemu is tested with") && other.ends_with(":\n\nsdkmanager \"x\""));
        let tested = cant_start_text(Some("not fully installed"), Some("sdkmanager \"x\""));
        assert!(tested.contains("(not fully installed)") && tested.contains("Remove it in SDK Manager, then install it again"));
        // No sdkmanager command to give: the package, to install it some other way.
        assert!(cant_start_text(None, None).ends_with(&format!(": {}.", sdk::tested_package())));
    }
}
