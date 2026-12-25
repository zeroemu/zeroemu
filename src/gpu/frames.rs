//! Device frames: a phone's body drawn around the screen in zeroemu's window, with or
//! without its camera's punch hole, and the sizes the window can show a phone at. This
//! file decides which frames there are, how one fits a screen, and how large each size
//! is; the window draws them.
//!
//! A frame is a picture of the phone from the front, its screen left transparent, and
//! where things are in it. The picture always has the phone's own shape. The device's
//! screen may have more pixels than the phone's, or fewer, or another shape: then Android
//! uses the largest part of it that has the phone's (Frame::part), and that is what the
//! window shows.

use super::Display;
use super::controls;
use std::sync::Mutex;

/// A rectangle, from the top left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// A phone whose body can be drawn around the screen. Measures are in pixels of its
/// picture unless said otherwise.
pub struct Frame {
    /// Its name on the command line and in device.ini.
    pub id: &'static str,
    pub name: &'static str,
    pub maker: &'static str,
    /// The picture, WebP.
    pub art: &'static [u8],
    pub size: (u32, u32),
    /// The opening for the screen: left, top, width, height.
    pub screen: (u32, u32, u32, u32),
    /// The opening's corner radius.
    pub corner: u32,
    /// The camera's hole: its middle, from the opening's top left, and its diameter.
    pub hole: (f64, f64, f64),
    /// The phone's own screen.
    pub display: Display,
    /// Its screen's diagonal, in inches, were its corners square.
    pub inches: f64,
}

/// The Pixels' frames are the Android Open Source Project's (see NOTICE); the Galaxies'
/// are drawn by packaging/frames/galaxy.swift. Of phones with the same screen, a device
/// with that screen gets the first.
pub static FRAMES: &[Frame] = &[
    Frame {
        id: "pixel-8",
        name: "Pixel 8",
        maker: "Google",
        art: include_bytes!("../../packaging/frames/pixel_8.webp"),
        size: (1187, 2513),
        screen: (49, 55, 1080, 2400),
        corner: 89,
        hole: (540.5, 65.5, 65.0),
        display: Display { width: 1080, height: 2400, dpi: 420 },
        inches: 6.15,
    },
    Frame {
        id: "pixel-8-pro",
        name: "Pixel 8 Pro",
        maker: "Google",
        art: include_bytes!("../../packaging/frames/pixel_8_pro.webp"),
        size: (1469, 3104),
        screen: (58, 58, 1344, 2992),
        corner: 106,
        hole: (672.0, 76.0, 82.0),
        display: Display { width: 1344, height: 2992, dpi: 480 },
        inches: 6.7,
    },
    Frame {
        id: "pixel-9",
        name: "Pixel 9",
        maker: "Google",
        art: include_bytes!("../../packaging/frames/pixel_9.webp"),
        size: (1198, 2531),
        screen: (55, 58, 1080, 2424),
        corner: 143,
        hole: (540.0, 85.0, 82.0),
        display: Display { width: 1080, height: 2424, dpi: 420 },
        inches: 6.29,
    },
    Frame {
        id: "pixel-9-pro",
        name: "Pixel 9 Pro",
        maker: "Google",
        art: include_bytes!("../../packaging/frames/pixel_9_pro.webp"),
        size: (1408, 2974),
        screen: (60, 61, 1280, 2856),
        corner: 178,
        hole: (640.0, 101.5, 92.0),
        display: Display { width: 1280, height: 2856, dpi: 480 },
        inches: 6.32,
    },
    Frame {
        id: "pixel-9-pro-xl",
        name: "Pixel 9 Pro XL",
        maker: "Google",
        art: include_bytes!("../../packaging/frames/pixel_9_pro_xl.webp"),
        size: (1466, 3101),
        screen: (57, 56, 1344, 2992),
        corner: 171,
        hole: (672.0, 98.0, 92.0),
        display: Display { width: 1344, height: 2992, dpi: 480 },
        inches: 6.75,
    },
    Frame {
        id: "pixel-9a",
        name: "Pixel 9a",
        maker: "Google",
        art: include_bytes!("../../packaging/frames/pixel_9a.webp"),
        size: (1224, 2570),
        screen: (69, 73, 1080, 2424),
        corner: 143,
        hole: (539.0, 86.0, 80.0),
        display: Display { width: 1080, height: 2424, dpi: 420 },
        inches: 6.29,
    },
    Frame {
        id: "pixel-10",
        name: "Pixel 10",
        maker: "Google",
        art: include_bytes!("../../packaging/frames/pixel_10.webp"),
        size: (1205, 2535),
        screen: (59, 55, 1080, 2424),
        corner: 147,
        hole: (539.0, 89.0, 78.0),
        display: Display { width: 1080, height: 2424, dpi: 420 },
        inches: 6.29,
    },
    Frame {
        id: "pixel-10-pro",
        name: "Pixel 10 Pro",
        maker: "Google",
        art: include_bytes!("../../packaging/frames/pixel_10_pro.webp"),
        size: (1410, 2968),
        screen: (59, 60, 1280, 2856),
        corner: 178,
        hole: (640.5, 103.0, 92.0),
        display: Display { width: 1280, height: 2856, dpi: 480 },
        inches: 6.32,
    },
    Frame {
        id: "pixel-10-pro-xl",
        name: "Pixel 10 Pro XL",
        maker: "Google",
        art: include_bytes!("../../packaging/frames/pixel_10_pro_xl.webp"),
        size: (1472, 3111),
        screen: (60, 55, 1344, 2992),
        corner: 157,
        hole: (672.0, 104.0, 90.0),
        display: Display { width: 1344, height: 2992, dpi: 480 },
        inches: 6.75,
    },
    Frame {
        id: "pixel-10a",
        name: "Pixel 10a",
        maker: "Google",
        art: include_bytes!("../../packaging/frames/pixel_10a.webp"),
        size: (1218, 2553),
        screen: (65, 64, 1080, 2424),
        corner: 147,
        hole: (540.0, 87.0, 78.0),
        display: Display { width: 1080, height: 2424, dpi: 420 },
        inches: 6.29,
    },
    Frame {
        id: "galaxy-s25",
        name: "Galaxy S25",
        maker: "Samsung",
        art: include_bytes!("../../packaging/frames/galaxy_s25.webp"),
        size: (1169, 2420),
        screen: (41, 40, 1080, 2340),
        corner: 102,
        hole: (540.0, 58.0, 56.0),
        display: Display { width: 1080, height: 2340, dpi: 480 },
        inches: 6.16,
    },
    Frame {
        id: "galaxy-s25-plus",
        name: "Galaxy S25+",
        maker: "Samsung",
        art: include_bytes!("../../packaging/frames/galaxy_s25_plus.webp"),
        size: (1549, 3218),
        screen: (50, 49, 1440, 3120),
        corner: 151,
        hole: (720.0, 71.0, 70.0),
        display: Display { width: 1440, height: 3120, dpi: 600 },
        inches: 6.66,
    },
    Frame {
        id: "galaxy-s25-ultra",
        name: "Galaxy S25 Ultra",
        maker: "Samsung",
        art: include_bytes!("../../packaging/frames/galaxy_s25_ultra.webp"),
        size: (1539, 3212),
        screen: (45, 46, 1440, 3120),
        corner: 56,
        hole: (720.0, 69.0, 68.0),
        display: Display { width: 1440, height: 3120, dpi: 600 },
        inches: 6.86,
    },
    Frame {
        id: "galaxy-s26",
        name: "Galaxy S26",
        maker: "Samsung",
        art: include_bytes!("../../packaging/frames/galaxy_s26.webp"),
        size: (1167, 2420),
        screen: (40, 40, 1080, 2340),
        corner: 84,
        hole: (540.0, 61.0, 60.0),
        display: Display { width: 1080, height: 2340, dpi: 480 },
        inches: 6.27,
    },
    Frame {
        id: "galaxy-s26-ultra",
        name: "Galaxy S26 Ultra",
        maker: "Samsung",
        art: include_bytes!("../../packaging/frames/galaxy_s26_ultra.webp"),
        size: (1543, 3214),
        screen: (47, 47, 1440, 3120),
        corner: 105,
        hole: (720.0, 79.0, 78.0),
        display: Display { width: 1440, height: 3120, dpi: 600 },
        inches: 6.89,
    },
];

/// The Pixel Tablet, which has no frame: its screen, and its diagonal in inches.
const TABLET: (Display, f64) = (Display { width: 2560, height: 1600, dpi: 320 }, 10.95);

/// A frame around a screen, or a screen without one, in the screen's own pixels, turned
/// as the device is: what the window is the shape of.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape {
    /// All of it: (width, height).
    pub size: (f64, f64),
    /// Where the body is in it.
    pub body: Rect,
    /// Where the screen is in it.
    pub screen: Rect,
    /// Where the device's panel is, of which the screen is the middle: all of it, or the
    /// part that has the phone's shape.
    pub panel: Rect,
    /// The screen's corner radius.
    pub corner: f64,
}

/// Room between the window's title bar and the body, as a part of the screen's
/// narrower side.
const GAP: f64 = 0.022;

impl Shape {
    /// The device's screen `d`, unturned, in `look`'s frame.
    pub fn new(look: Look, d: Display, turns: u8) -> Shape {
        let Some(f) = look.shown(d) else {
            let (w, h) = controls::shown_size((d.width, d.height), turns);
            let all = Rect { x: 0.0, y: 0.0, w: w as f64, h: h as f64 };
            return Shape { size: (all.w, all.h), body: all, screen: all, panel: all, corner: 0.0 };
        };
        let part = f.part((d.width, d.height));
        let (w, h) = (part.0 as f64, part.1 as f64);
        let k = w / f.screen.2 as f64;
        let body = (f.size.0 as f64 * k, f.size.1 as f64 * k);
        let screen = Rect { x: f.screen.0 as f64 * k, y: f.screen.1 as f64 * k, w, h };
        let (pw, ph) = (d.width as f64, d.height as f64);
        let panel = Rect { x: screen.x - (pw - w) / 2.0, y: screen.y - (ph - h) / 2.0, w: pw, h: ph };
        let gap = GAP * w.min(h);
        let (size, at) = turn_rect(body, screen, turns);
        let (_, panel) = turn_rect(body, panel, turns);
        Shape {
            size: (size.0, size.1 + gap),
            body: Rect { x: 0.0, y: gap, w: size.0, h: size.1 },
            screen: Rect { y: at.y + gap, ..at },
            panel: Rect { y: panel.y + gap, ..panel },
            corner: f.corner as f64 * k,
        }
    }
}

/// A rectangle `r` of something `size` large, once that is turned `turns` quarter turns
/// counterclockwise (as controls::to_panel has it), and the size it then is.
fn turn_rect(size: (f64, f64), r: Rect, turns: u8) -> ((f64, f64), Rect) {
    let (w, h) = size;
    match turns % 4 {
        0 => (size, r),
        1 => ((h, w), Rect { x: r.y, y: w - r.x - r.w, w: r.h, h: r.w }),
        2 => (size, Rect { x: w - r.x - r.w, y: h - r.y - r.h, w: r.w, h: r.h }),
        _ => ((h, w), Rect { x: h - r.y - r.h, y: r.x, w: r.h, h: r.w }),
    }
}

impl Frame {
    pub fn by_id(id: &str) -> Option<&'static Frame> {
        FRAMES.iter().find(|f| f.id.eq_ignore_ascii_case(id))
    }

    /// The frame a device with this screen has until one is chosen: the phone's with that
    /// very screen, else the first whose shape it has. A screen of no phone's shape has
    /// none, as Android would lose a part of it that nobody asked to give up.
    pub fn for_display(d: Display) -> Option<&'static Frame> {
        let panel = (d.width, d.height);
        FRAMES.iter().find(|f| f.display == d).or_else(|| FRAMES.iter().find(|f| f.fits(d) && f.part(panel) == panel))
    }

    /// The height a screen of the phone's shape has at this width, and the width at this
    /// height: even numbers, as a screen's are (Display::new).
    pub fn height_at(&self, width: u32) -> u32 {
        even(width as f64 * self.screen.3 as f64 / self.screen.2 as f64)
    }

    pub fn width_at(&self, height: u32) -> u32 {
        even(height as f64 * self.screen.2 as f64 / self.screen.3 as f64)
    }

    /// The density at which a screen this wide shows as much as the phone's own, and all of
    /// it as large: a phone's resolution setting changes it the same way.
    pub fn density_at(&self, width: u32) -> u32 {
        (self.display.dpi as f64 * width as f64 / self.display.width as f64).round().clamp(120.0, 640.0) as u32
    }

    /// The part of a panel of `panel` pixels that Android uses in this frame: the largest
    /// of the phone's shape, in the middle, where Android puts a screen smaller than its
    /// panel (`wm size`). It is as wide as the panel or as tall, so its pixels stay the
    /// panel's. A panel that has the shape but for the rounding to even is used whole.
    pub fn part(&self, panel: (u32, u32)) -> (u32, u32) {
        let tall = self.height_at(panel.0);
        if tall.abs_diff(panel.1) <= 2 {
            panel
        } else if tall < panel.1 {
            (panel.0, tall)
        } else {
            (self.width_at(panel.1).min(panel.0), panel.1)
        }
    }

    /// Whether it can go around this screen: one as tall as a phone's, from 16:9 on (a
    /// tablet's is 16:10 or wider), with a part of the phone's shape that apps can still
    /// lay themselves out in.
    pub fn fits(&self, d: Display) -> bool {
        let tall = d.height as f64 / d.width.max(1) as f64;
        let part = self.part((d.width, d.height));
        (1.7..=3.0).contains(&tall) && Display::new(part.0, part.1, d.dpi).is_ok()
    }

    /// Millimetres to a pixel of a panel of `panel` pixels in it: the phone's own screen's
    /// width over that of the part used.
    fn mm_per_pixel(&self, panel: (u32, u32)) -> f64 {
        mm_wide(self.display, self.inches) / self.part(panel).0.max(1) as f64
    }

    /// Takes the camera out of `art`, its picture's rows of 4-byte pixels.
    pub fn without_hole(&self, art: &mut [u8]) {
        let row = self.size.0 as usize * 4;
        // A little more than the hole, for its soft edge.
        let (cx, cy, r) = (self.screen.0 as f64 + self.hole.0, self.screen.1 as f64 + self.hole.1, self.hole.2 / 2.0 + 4.0);
        for y in (cy - r).floor() as usize..=(cy + r).ceil() as usize {
            for x in (cx - r).floor() as usize..=(cx + r).ceil() as usize {
                if (x as f64 + 0.5 - cx).hypot(y as f64 + 0.5 - cy) <= r {
                    art[y * row + x * 4..][..4].fill(0);
                }
            }
        }
    }
}

fn even(v: f64) -> u32 {
    (v / 2.0).round() as u32 * 2
}

/// How many millimetres wide a screen is, from its diagonal in inches.
fn mm_wide(d: Display, inches: f64) -> f64 {
    let (w, h) = (d.width as f64, d.height as f64);
    inches * 25.4 * w / w.hypot(h)
}

/// How the window shows the device: in which frame, and whether that has its hole.
#[derive(Clone, Copy)]
pub struct Look {
    pub frame: Option<&'static Frame>,
    pub hole: bool,
}

impl Look {
    /// `frame` as device.ini and --frame name it: a frame's id, or "none". Unset, the one
    /// `display` has by default.
    pub fn new(frame: Option<&FrameChoice>, hole: bool, display: Display) -> Look {
        let frame = match frame {
            None => Frame::for_display(display),
            Some(FrameChoice::None) => None,
            Some(FrameChoice::Phone(f)) => Some(*f),
        };
        Look { frame, hole }
    }

    /// The frame around the screen `d`: this one, if it fits.
    pub fn shown(&self, d: Display) -> Option<&'static Frame> {
        self.frame.filter(|f| f.fits(d))
    }

    /// How much of the screen `d` Android uses, and the window shows: all of it, or the
    /// middle that has the phone's shape.
    pub fn part(&self, d: Display) -> (u32, u32) {
        let panel = (d.width, d.height);
        self.shown(d).map_or(panel, |f| f.part(panel))
    }

    /// The hole, the corners and the part of the screen used as src/kernel/cutout.sh takes
    /// them, for Android on the screen `d`: "X Y R KEEP BAND BAR CORNER W H" in its pixels,
    /// X from the screen's middle; W and H are 0 for the whole screen, and all are without a
    /// frame.
    fn cutout(&self, d: Display) -> String {
        let Some(f) = self.shown(d) else { return "0 0 0 0 0 0 0 0 0".into() };
        let part = self.part(d);
        let k = part.0 as f64 / f.screen.2 as f64;
        // Android takes the hole and the corners as those of the whole panel, and makes
        // them smaller for a part (DisplayUtils.getPhysicalPixelDisplaySizeRatio): so
        // they are given that much larger. It does so from the panel's left edge, after it
        // put the hole in the panel's middle, which leaves it `aside` of the part's if that
        // is as wide as the panel. The status bar's height it takes as it is.
        let up = 1.0 / (part.0 as f64 / d.width as f64).min(part.1 as f64 / d.height as f64);
        let aside = (part.0 as f64 * up - d.width as f64) / 2.0;
        let corner = (f.corner as f64 * k * up).round();
        let used = if part == (d.width, d.height) { "0 0".into() } else { format!("{} {}", part.0, part.1) };
        let (x, y, r) = (f.hole.0 * k - part.0 as f64 / 2.0, f.hole.1 * k, f.hole.2 * k / 2.0);
        // The hole is in the middle of the status bar, as Google has it on its Pixels but
        // the 9a and 10a, whose bar is a little lower. Turned, the hole is beside the bar,
        // which is 28 dp high then, as on the Pixel 8 (24 on the 9 and 10). Without the hole
        // it stays as high, as in one of Android's own height the clock would be under the
        // round corner.
        let band = (y * 2.0).ceil();
        if !self.hole {
            return format!("0 0 0 0 {band} {band} {corner} {used}");
        }
        let bar = (28.0 * d.dpi as f64 / 160.0).round();
        format!("{:.0} {:.0} {:.0} {:.0} {band} {bar} {corner} {used}", (x * up + aside).round() + 0.0, y * up, (r * up).ceil(), (band * up).round())
    }
}

impl PartialEq for Look {
    fn eq(&self, other: &Look) -> bool {
        self.frame.map(|f| f.id) == other.frame.map(|f| f.id) && self.hole == other.hole
    }
}

/// A frame chosen: a phone's, or none.
#[derive(Clone, Copy)]
pub enum FrameChoice {
    None,
    Phone(&'static Frame),
}

impl FrameChoice {
    pub fn parse(s: &str) -> Result<FrameChoice, String> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("none") {
            return Ok(FrameChoice::None);
        }
        Frame::by_id(s).map(FrameChoice::Phone).ok_or_else(|| {
            let ids: Vec<&str> = FRAMES.iter().map(|f| f.id).collect();
            format!("there's no frame {s:?}; it is none, or one of {}", ids.join(", "))
        })
    }

    pub fn id(&self) -> &'static str {
        match self {
            FrameChoice::None => "none",
            FrameChoice::Phone(f) => f.id,
        }
    }
}

impl PartialEq for FrameChoice {
    fn eq(&self, other: &FrameChoice) -> bool {
        self.id() == other.id()
    }
}

impl std::fmt::Debug for FrameChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

/// The size the window opens at, if the device has one saved.
static FIRST_SIZE: Mutex<Option<Size>> = Mutex::new(None);

pub fn first_size() -> Option<Size> {
    *FIRST_SIZE.lock().unwrap_or_else(|p| p.into_inner())
}

/// Before the window opens.
pub fn set_first_size(size: Option<Size>) {
    *FIRST_SIZE.lock().unwrap_or_else(|p| p.into_inner()) = size;
}

/// The device's screen, which Android is told of the frame's hole and corners in: None
/// for a device without a window.
static SCREEN: Mutex<Option<Display>> = Mutex::new(None);

/// Before the first gpu::set_look.
pub fn set_screen(d: Display) {
    *SCREEN.lock().unwrap_or_else(|p| p.into_inner()) = Some(d);
}

/// What Android is told of the phone it looks like now (Look::cutout).
pub fn cutout() -> Option<String> {
    let d = (*SCREEN.lock().unwrap_or_else(|p| p.into_inner()))?;
    Some(look().cutout(d))
}

static LOOK: Mutex<Look> = Mutex::new(Look { frame: None, hole: true });

/// How the window shows the device now.
pub fn look() -> Look {
    *LOOK.lock().unwrap_or_else(|p| p.into_inner())
}

/// From now on. The window is told by who changes it (gpu::set_look).
pub(super) fn set_look(look: Look) {
    *LOOK.lock().unwrap_or_else(|p| p.into_inner()) = look;
}

/// The window's sizes, those of Apple's Simulator, and as it names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    /// As large as the phone is.
    Physical,
    /// A dp of Android's is a point of the Mac's, the unit each lays its apps out in.
    Point,
    /// A pixel of the device's is a pixel of the Mac's.
    Pixel,
    /// As large as the Mac's screen has room for.
    Fit,
}

/// The Mac's screen, for sizing the window on it.
#[derive(Clone, Copy, Debug)]
pub struct MacScreen {
    /// Its pixels to a point.
    pub dpr: f64,
    /// Its points to a millimetre.
    pub points_per_mm: f64,
}

impl Size {
    pub const ALL: [Size; 4] = [Size::Physical, Size::Point, Size::Pixel, Size::Fit];

    /// Its name in device.ini.
    pub fn id(self) -> &'static str {
        match self {
            Size::Physical => "physical",
            Size::Point => "point",
            Size::Pixel => "pixel",
            Size::Fit => "fit",
        }
    }

    pub fn by_id(id: &str) -> Option<Size> {
        Size::ALL.into_iter().find(|s| s.id() == id)
    }

    /// Its menu item's title.
    pub fn title(self) -> &'static str {
        match self {
            Size::Physical => "Physical Size",
            Size::Point => "Point Accurate",
            Size::Pixel => "Pixel Accurate",
            Size::Fit => "Fit Screen",
        }
    }

    /// Points of the Mac's to a pixel of a device with this screen; None to fit it.
    pub fn scale(self, display: Display, look: Look, mac: MacScreen) -> Option<f64> {
        let panel = (display.width, display.height);
        let dpi = display.dpi.max(1) as f64;
        match self {
            // As large as in the phone drawn, or without one as the phone or tablet with
            // this screen has it. Of no such device, a screen is as large as its density says.
            Size::Physical => {
                let phone = look.shown(display).or_else(|| FRAMES.iter().find(|f| f.display == display));
                let mm = match phone {
                    Some(f) => f.mm_per_pixel(panel),
                    None if display == TABLET.0 => mm_wide(TABLET.0, TABLET.1) / panel.0 as f64,
                    None => 25.4 / dpi,
                };
                Some(mm * mac.points_per_mm)
            }
            Size::Point => Some(160.0 / dpi),
            Size::Pixel => Some(1.0 / mac.dpr.max(1.0)),
            Size::Fit => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Look = Look { frame: None, hole: true };

    fn frame(id: &str) -> &'static Frame {
        Frame::by_id(id).unwrap_or_else(|| panic!("no frame {id}"))
    }

    #[test]
    fn the_table_is_whole() {
        for (i, f) in FRAMES.iter().enumerate() {
            let d = f.display;
            assert_eq!(Display::new(d.width, d.height, d.dpi), Ok(d), "{}: a screen Android can have", f.id);
            assert_eq!((f.screen.2, f.screen.3), (d.width, d.height), "{}: drawn at its screen's own size", f.id);
            assert!(f.screen.0 + f.screen.2 < f.size.0 && f.screen.1 + f.screen.3 < f.size.1, "{}: the body is around it", f.id);
            assert!(f.fits(d) && f.part((d.width, d.height)) == (d.width, d.height), "{}", f.id);
            assert!((5.5..7.5).contains(&f.inches));
            assert_eq!((f.density_at(d.width), f.density_at(1), f.density_at(9999)), (d.dpi, 120, 640));
            assert!(!FRAMES[..i].iter().any(|g| g.id == f.id || g.name == f.name), "{} twice", f.id);
            // Makers' phones together, as the menu has them.
            assert!(i == 0 || FRAMES[i - 1].maker == f.maker || !FRAMES[..i].iter().any(|g| g.maker == f.maker));
            assert_eq!(FrameChoice::parse(&f.id.to_uppercase()), Ok(FrameChoice::Phone(f)));
        }
        assert_eq!(FrameChoice::parse(" none "), Ok(FrameChoice::None));
        assert!(FrameChoice::parse("brick").unwrap_err().contains(FRAMES[0].id));
    }

    fn screen(width: u32, height: u32, dpi: u32) -> Display {
        Display { width, height, dpi }
    }

    /// Unless one is chosen: the phone's whose screen it is, else one of its shape, and
    /// none around a screen of no phone's, which stays as it is.
    #[test]
    fn a_screen_gets_the_frame_of_its_phone() {
        let of = |w, h, dpi| Frame::for_display(screen(w, h, dpi)).map(|f| f.id);
        assert_eq!(Frame::for_display(Display::DEFAULT).map(|f| f.id), Some("pixel-8"));
        assert_eq!(of(1080, 2424, 420), Some("pixel-9"));
        assert_eq!(of(1080, 2340, 480), Some("galaxy-s25"));
        assert_eq!(of(1080, 2424, 400), Some("pixel-9"), "another density");
        assert_eq!((of(720, 1600, 320), of(1440, 3200, 560)), (Some("pixel-8"), Some("pixel-8")), "other pixels");
        assert_eq!((of(1080, 1920, 420), of(1080, 2280, 420), of(720, 1280, 320)), (None, None, None), "no phone's shape");
        assert_eq!((of(2560, 1600, 320), of(1600, 2560, 320)), (None, None));
        let d = Display::DEFAULT;
        assert_eq!(Look::new(None, true, d).frame.map(|f| f.id), Some("pixel-8"));
        assert!(Look::new(Some(&FrameChoice::None), true, d).frame.is_none());
        assert_eq!(Look::new(Some(&FrameChoice::Phone(frame("galaxy-s25"))), true, d).frame.map(|f| f.id), Some("galaxy-s25"));
    }

    /// In a frame, Android has the phone's shape, whatever the panel's: as much of the
    /// panel as has it, in the middle, on whole pixels.
    #[test]
    fn a_phone_keeps_its_shape_on_any_panel() {
        let (nine, s25) = (frame("pixel-9"), frame("galaxy-s25"));
        assert_eq!((s25.part((1080, 2400)), nine.part((1080, 2400))), ((1080, 2340), (1070, 2400)));
        assert_eq!((s25.part((1440, 3200)), s25.part((1080, 1920))), ((1440, 3120), (886, 1920)));
        for f in FRAMES {
            let own = f.screen.3 as f64 / f.screen.2 as f64;
            for w in (720..=1440).step_by(2) {
                for h in [w * 16 / 9 / 2 * 2, w * 2, w * 20 / 9 / 2 * 2, w * 5 / 2 / 2 * 2] {
                    let (pw, ph) = f.part((w, h));
                    assert!(pw <= w && ph <= h && (pw == w || ph == h) && pw % 2 == 0 && ph % 2 == 0, "{}: {pw}x{ph} of {w}x{h}", f.id);
                    assert!((ph as f64 - pw as f64 * own).abs() < 4.5, "{}: {pw}x{ph} of {w}x{h}", f.id);
                    assert_eq!(f.part((pw, ph)), (pw, ph), "{}: a part has the shape", f.id);
                }
                // As the form has it: the other side of a width or a height typed.
                let (tall, wide) = ((w, f.height_at(w)), (f.width_at(2 * w), 2 * w));
                assert_eq!((f.part(tall), f.part(wide)), (tall, wide), "{}", f.id);
                assert!(Display::new(w, tall.1, f.density_at(w)).is_ok(), "{}: {w} wide", f.id);
            }
        }
    }

    /// Android is told of the hole where the picture has it, in the screen's own pixels.
    #[test]
    fn android_hears_of_the_hole_and_the_corners() {
        let told = |id, hole, w, h, dpi| Look { frame: Some(frame(id)), hole }.cutout(screen(w, h, dpi));
        // Google has a circle of 42 at 86.5 for the Pixel 9 itself, a rectangle down to 173
        // and corners of 132.
        assert_eq!(told("pixel-9", true, 1080, 2424, 420), "0 85 41 170 170 74 143 0 0");
        // And for the Pixel 8: 36 at 66, down to 132, and 102.
        assert_eq!(told("pixel-8", true, 1080, 2400, 420), "1 66 33 131 131 74 89 0 0");
        assert_eq!(told("pixel-9", true, 540, 1212, 210), "0 42 21 85 85 37 72 0 0");
        assert_eq!(told("pixel-9", false, 1080, 2424, 420), "0 0 0 0 170 170 143 0 0", "the status bar as it was");
        // A part of the panel: 0.975 of it, which Android makes the hole smaller by.
        assert_eq!(told("galaxy-s25", true, 1080, 2400, 420), "14 59 29 119 116 74 105 1080 2340");
        assert_eq!(told("pixel-9", true, 1080, 2400, 420), "0 85 41 171 169 74 143 1070 2400", "as tall as the panel");
        assert_eq!(told("galaxy-s25", false, 1080, 2400, 420), "0 0 0 0 116 116 105 1080 2340");
        assert_eq!(told("pixel-9", true, 2560, 1600, 320), "0 0 0 0 0 0 0 0 0", "no frame fits a tablet");
        assert_eq!(Look { frame: None, hole: true }.cutout(Display::DEFAULT), "0 0 0 0 0 0 0 0 0");
        for f in FRAMES {
            let n: Vec<i64> = told(f.id, true, f.display.width, f.display.height, f.display.dpi).split(' ').map(|n| n.parse().unwrap()).collect();
            let [x, y, r, keep, band, bar, corner, 0, 0] = n[..] else { panic!("{}: {n:?}", f.id) };
            assert!(x.abs() <= 1 && r > 20 && y > r && keep == band && band > y + r && bar < band && corner > 50, "{}: {n:?}", f.id);
        }
    }

    #[test]
    fn a_frame_fits_phones_not_tablets() {
        for f in FRAMES {
            for (w, h, dpi) in [(1080, 2400, 420), (1080, 2340, 420), (720, 1600, 320), (1440, 3120, 560), (1080, 1920, 420), (1080, 3000, 420)] {
                assert!(f.fits(screen(w, h, dpi)), "{}: {w}x{h}", f.id);
            }
            // The last but one is a phone's, but too few dp are left in a frame's shape.
            for (w, h, dpi) in [(2560, 1600, 320), (1600, 2560, 320), (1000, 1000, 320), (720, 1280, 320), (0, 0, 0)] {
                assert!(!f.fits(screen(w, h, dpi)), "{}: {w}x{h}", f.id);
            }
        }
    }

    /// Without a frame, the shape is the screen; with one, the body is around the screen,
    /// both turned as the device is, and below a gap.
    #[test]
    fn shapes_turn_with_the_device() {
        let d = Display::DEFAULT;
        let bare = Shape::new(NONE, d, 0);
        assert_eq!((bare.size, bare.screen, bare.corner), ((1080.0, 2400.0), Rect { x: 0.0, y: 0.0, w: 1080.0, h: 2400.0 }, 0.0));
        assert_eq!(Shape::new(NONE, d, 1).size, (2400.0, 1080.0));
        let f = frame("pixel-9");
        let look = Look { frame: Some(f), hole: true };
        let gap = GAP * 1080.0;
        let at = |turns| Shape::new(look, f.display, turns);
        let close = |a: Rect, b: Rect| (a.x - b.x).abs() + (a.y - b.y).abs() + (a.w - b.w).abs() + (a.h - b.h).abs() < 1e-6;
        // As in the picture: 55 from the left and 58 from the top of 1198 by 2531.
        assert_eq!(at(0).size, (1198.0, 2531.0 + gap));
        assert!(close(at(0).screen, Rect { x: 55.0, y: 58.0 + gap, w: 1080.0, h: 2424.0 }), "{:?}", at(0));
        // Its top to the left, its right side, with the buttons, up.
        assert_eq!(at(1).size, (2531.0, 1198.0 + gap));
        assert!(close(at(1).screen, Rect { x: 58.0, y: 1198.0 - 55.0 - 1080.0 + gap, w: 2424.0, h: 1080.0 }), "{:?}", at(1));
        assert!(close(at(2).screen, Rect { x: 1198.0 - 55.0 - 1080.0, y: 2531.0 - 58.0 - 2424.0 + gap, w: 1080.0, h: 2424.0 }), "{:?}", at(2));
        assert!(close(at(3).screen, Rect { x: 2531.0 - 58.0 - 2424.0, y: 55.0 + gap, w: 2424.0, h: 1080.0 }), "{:?}", at(3));
        assert!((0..4).all(|t| close(at(t).panel, at(t).screen)), "all of the panel");
        // On a screen of half the pixels: half the size.
        let small = Shape::new(look, screen(540, 1212, 210), 0);
        assert!((small.body.w - 599.0).abs() < 1e-6 && (small.body.h - 1265.5).abs() < 1e-6, "{small:?}");
        assert_eq!((small.screen.w, small.screen.h, small.corner), (540.0, 1212.0, f.corner as f64 / 2.0));
        // On a panel of another shape the phone has its own, and the panel is 30 more above
        // the screen and below it, or beside it once turned.
        let s25 = frame("galaxy-s25");
        let on = |d, turns| Shape::new(Look { frame: Some(s25), hole: true }, d, turns);
        for turns in 0..4 {
            let (own, part) = (on(s25.display, turns), on(d, turns));
            assert_eq!((part.size, part.body, part.screen, part.corner), (own.size, own.body, own.screen, own.corner));
            let (more_x, more_y) = if turns % 2 == 1 { (30.0, 0.0) } else { (0.0, 30.0) };
            let s = part.screen;
            assert!(close(part.panel, Rect { x: s.x - more_x, y: s.y - more_y, w: s.w + 2.0 * more_x, h: s.h + 2.0 * more_y }), "{turns}: {part:?}");
        }
        // Around a tablet's, there is none.
        let tablet = screen(2560, 1600, 320);
        assert_eq!(Shape::new(look, tablet, 0), Shape::new(NONE, tablet, 0));
    }

    /// The camera, and nothing else, is taken out when there is no hole.
    #[test]
    fn the_hole_is_taken_out() {
        for f in [frame("pixel-9"), frame("galaxy-s25")] {
            let art = vec![255u8; (f.size.0 * f.size.1 * 4) as usize];
            let mut bare = art.clone();
            f.without_hole(&mut bare);
            let middle = ((f.screen.1 + f.hole.1 as u32) * f.size.0 + f.screen.0 + f.hole.0 as u32) as usize * 4;
            assert_eq!(bare[middle..][..4], [0; 4], "no camera");
            let changed = bare.chunks(4).zip(art.chunks(4)).filter(|(a, b)| a != b).count() as f64;
            let circle = std::f64::consts::PI * (f.hole.2 / 2.0 + 4.0).powi(2);
            assert!((changed - circle).abs() < circle * 0.03, "{}: {changed} pixels for {circle}", f.id);
        }
    }

    #[test]
    fn sizes_are_what_they_say() {
        // A MacBook's: 254 pixels an inch, 127 points.
        let mac = MacScreen { dpr: 2.0, points_per_mm: 127.0 / 25.4 };
        let near = |a: Option<f64>, b: f64| assert!(a.is_some_and(|a| (a - b).abs() < 1e-3), "{a:?}, not {b}");
        let f = frame("pixel-9");
        let look = Look { frame: Some(f), hole: true };
        near(Size::Pixel.scale(f.display, look, mac), 0.5);
        near(Size::Pixel.scale(f.display, look, MacScreen { dpr: 1.0, ..mac }), 1.0);
        near(Size::Point.scale(f.display, look, mac), 160.0 / 420.0);
        assert_eq!(Size::Fit.scale(f.display, look, mac), None);
        // 6.29 inches of 2653.7 pixels are 421.9 pixels an inch.
        near(Size::Physical.scale(f.display, look, mac), 127.0 / 421.9);
        // A screen of more pixels in the same phone is as large.
        let fine = Display { width: 1620, height: 3636, dpi: 640 };
        near(Size::Physical.scale(fine, look, mac), 127.0 / 632.85);
        // On a panel of another shape, what is used of it is as wide as the phone's screen.
        near(Size::Physical.scale(Display { width: 1080, height: 2400, dpi: 420 }, look, mac), 127.0 / 421.9 * 1080.0 / 1070.0);
        // Without its frame it is as large, and so is the Pixel Tablet, which has none:
        // 10.95 inches of 3018.9 pixels are 275.7 pixels an inch.
        near(Size::Physical.scale(f.display, NONE, mac), 127.0 / 421.9);
        assert!(Display::PRESETS.iter().any(|p| p.1 == TABLET.0));
        near(Size::Physical.scale(TABLET.0, look, mac), 127.0 / 275.7);
        // Another screen: as large as its density says.
        near(Size::Physical.scale(Display { width: 720, height: 1280, dpi: 320 }, NONE, mac), 127.0 / 320.0);
        for s in Size::ALL {
            assert_eq!(Size::by_id(s.id()), Some(s));
        }
        assert_eq!(Size::by_id("huge"), None);
    }
}
