//! The phone's frame in the window, and Device > Frame, which chooses it: the picture of
//! gpu/frames.rs over the renderer's view, its screen's opening on the screen, and
//! nothing behind the rest, so that the window has the phone's shape and shadow. The
//! title bar and toolbar keep their own background, rounded into a bar above the phone, as
//! Simulator's is above its bezels. Full screen, the phone is on black.
//!
//! The items send deviceAction: to the controls object, as the Location menu's do, and
//! it hands them here by their tags. A choice is the device's from then on, saved in its
//! device.ini (devices::save_chosen).

use super::super::controls;
use super::super::frames::{self, FRAMES, Frame, FrameChoice, Shape};
use super::*;

type Id = *mut c_void;

/// The items' tags, after the Location menu's: None, Show Punch Hole, and the frames,
/// from TAG_FRAME by their place in FRAMES.
const TAG_NONE: i64 = 500;
const TAG_HOLE: i64 = 501;
const TAG_FRAME: i64 = 600;

pub(super) fn is_tag(tag: i64) -> bool {
    tag == TAG_NONE || tag == TAG_HOLE || (TAG_FRAME..TAG_FRAME + FRAMES.len() as i64).contains(&tag)
}

/// The Device menu's Frame item and its submenu: None, each maker's phones, and Show
/// Punch Hole (UI thread).
pub(super) unsafe fn item(target: Id) -> Id {
    unsafe {
        let menu = msg_id_ret(msg0(cls("NSMenu"), sel("alloc")), sel("initWithTitle:"), ns_str("Frame"));
        let add = |title: &str, tag: i64| {
            let item = menu_item(title, "deviceAction:", "", 0, tag, target);
            msg_id(menu, sel("addItem:"), item);
            msg_void(item, sel("release"));
        };
        let line = || msg_id(menu, sel("addItem:"), msg0(cls("NSMenuItem"), sel("separatorItem")));
        add("None", TAG_NONE);
        let mut maker = "";
        for (f, tag) in FRAMES.iter().zip(TAG_FRAME..) {
            if f.maker != maker {
                line();
                maker = f.maker;
            }
            add(f.name, tag);
        }
        line();
        add("Show Punch Hole", TAG_HOLE);
        let top = menu_item("Frame", "", "", 0, 0, std::ptr::null_mut());
        // No action of its own: it only opens the submenu.
        msg_id(top, sel("setAction:"), std::ptr::null_mut());
        msg_id(top, sel("setSubmenu:"), menu);
        msg_void(menu, sel("release"));
        top
    }
}

/// As the menu opens (validateMenuItem:): the checkmarks, and whether the item can be
/// chosen: a frame that fits the device's screen, and the hole of a frame there is.
pub(super) unsafe fn validate(item: Id, tag: i64) -> bool {
    let look = frames::look();
    let framed = look.shown(display());
    let (on, enabled) = match tag {
        TAG_NONE => (framed.is_none(), true),
        TAG_HOLE => (framed.is_some() && look.hole, framed.is_some()),
        _ => {
            let f = &FRAMES[(tag - TAG_FRAME) as usize];
            (framed.is_some_and(|now| now.id == f.id), f.fits(display()))
        }
    };
    unsafe { msg_i64(item, sel("setState:"), on as i64) };
    enabled
}

/// A Frame item was chosen (UI thread).
pub(super) fn chosen(tag: i64) {
    let mut look = frames::look();
    match tag {
        TAG_NONE => look.frame = None,
        TAG_HOLE => look.hole = !look.hole,
        _ => look.frame = FRAMES.get((tag - TAG_FRAME) as usize),
    }
    let choice = look.frame.map_or(FrameChoice::None, FrameChoice::Phone);
    super::super::set_look(look);
    if let Err(e) = crate::devices::save_chosen(move |s| if tag == TAG_HOLE { s.punch_hole = Some(look.hole) } else { s.frame = Some(choice) }) {
        eprintln!("zeroemu: the frame wasn't saved: {e}");
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGBitmapContextCreate(data: *mut c_void, w: usize, h: usize, bits: usize, stride: usize, cs: *mut c_void, info: u32) -> *mut c_void;
    fn CGContextDrawImage(ctx: *mut c_void, r: NSRect, image: *mut c_void);
    fn CGContextRelease(ctx: *mut c_void);
    fn CGImageGetWidth(image: *mut c_void) -> usize;
    fn CGImageGetHeight(image: *mut c_void) -> usize;
}

#[link(name = "ImageIO", kind = "framework")]
unsafe extern "C" {
    fn CGImageSourceCreateWithData(data: *const c_void, options: *const c_void) -> *mut c_void;
    fn CGImageSourceCreateImageAtIndex(source: *mut c_void, index: usize, options: *const c_void) -> *mut c_void;
}

/// kCGImageAlphaPremultipliedLast: R, G, B, A bytes, the colours times A.
const RGBA: u32 = 1;

/// A frame's picture as top-down rows of premultiplied R, G, B, A, or None if it isn't
/// one, or not of the size the table says.
fn decode(f: &Frame) -> Option<Vec<u8>> {
    let (w, h) = (f.size.0 as usize, f.size.1 as usize);
    unsafe {
        let data = CFDataCreate(std::ptr::null(), f.art.as_ptr(), f.art.len() as isize);
        let source = CGImageSourceCreateWithData(data, std::ptr::null());
        CFRelease(data);
        if source.is_null() {
            return None;
        }
        let image = CGImageSourceCreateImageAtIndex(source, 0, std::ptr::null());
        CFRelease(source);
        if image.is_null() {
            return None;
        }
        let mut out = vec![0u8; w * h * 4];
        let ok = (CGImageGetWidth(image), CGImageGetHeight(image)) == (w, h) && {
            let cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
            let ctx = CGBitmapContextCreate(out.as_mut_ptr().cast(), w, h, 8, w * 4, cs, RGBA);
            CGColorSpaceRelease(cs);
            if !ctx.is_null() {
                CGContextDrawImage(ctx, NSRect { origin: NSPoint { x: 0.0, y: 0.0 }, size: NSSize { width: w as f64, height: h as f64 } }, image);
                CGContextRelease(ctx);
            }
            !ctx.is_null()
        };
        CGImageRelease(image);
        ok.then_some(out)
    }
}

/// The phone's picture, with its camera or without, as a CGImage, the caller's to release.
unsafe fn picture(f: &Frame, hole: bool) -> Option<*mut c_void> {
    let ((w, h), mut px) = (f.size, decode(f)?);
    if !hole {
        f.without_hole(&mut px);
    }
    unsafe {
        let data = CFDataCreate(std::ptr::null(), px.as_ptr(), px.len() as isize);
        let provider = CGDataProviderCreateWithCFData(data);
        let cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        let image = CGImageCreate(w as usize, h as usize, 8, 32, w as usize * 4, cs, RGBA, provider, std::ptr::null(), true, 0);
        CGColorSpaceRelease(cs);
        CGDataProviderRelease(provider);
        CFRelease(data);
        (!image.is_null()).then_some(image)
    }
}

/// The views, made once: BACK under the renderer's, black where the screen is, with
/// SCREEN, the layer that frames read back are shown in; and OVER above it, with BODY,
/// the layer that has the picture, upright and turned by its transform.
static BACK: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static SCREEN: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static OVER: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static BODY: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
/// A frame's id and the hole: what a picture is for.
type Pictured = (&'static str, bool);
/// What BODY has the picture for.
static PICTURED: Mutex<Option<Pictured>> = Mutex::new(None);

/// A view with a layer in it, both kept for good.
unsafe fn layered_view(view: &AtomicPtr<c_void>, layer: &AtomicPtr<c_void>) {
    unsafe {
        let v = msg0(msg0(cls("NSView"), sel("alloc")), sel("init"));
        msg_bool(v, sel("setWantsLayer:"), 1);
        let l = msg0(msg0(cls("CALayer"), sel("layer")), sel("retain"));
        msg_id(msg0(v, sel("layer")), sel("addSublayer:"), l);
        view.store(v, Ordering::Release);
        layer.store(l, Ordering::Release);
    }
}

unsafe fn set_f64(obj: Id, name: &str, v: f64) {
    let f: unsafe extern "C" fn(Id, Id, f64) = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, sel(name), v) }
}

unsafe fn set_rect(obj: Id, name: &str, r: NSRect) {
    let f: unsafe extern "C" fn(Id, Id, NSRect) = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, sel(name), r) }
}

/// The layer frames read back are shown in, when there's a frame around them.
pub(super) fn screen_layer() -> Option<Id> {
    let layer = SCREEN.load(Ordering::Acquire);
    (!layer.is_null() && framed().is_some()).then_some(layer)
}

/// The frame on show: the one chosen, if it fits the device's screen.
pub(super) fn framed() -> Option<&'static Frame> {
    frames::look().shown(display())
}

/// Puts the frame where the layout has it, after the renderer's view was put on the
/// screen, `at` in the content view from its top left (UI thread).
pub(super) unsafe fn lay_out(window: Id, l: &Layout, at: Placement) {
    // How far the black under the screen reaches past it: the renderer's view starts at a
    // whole point, the picture's opening anywhere, and is up to 3 of the panel's pixels
    // taller than the screen, whose sides are even. Nothing may show between them.
    let under = 1.5 + 3.0 * l.scale;
    unsafe {
        let content = msg0(window, sel("contentView"));
        let height = msg_rect(content, sel("bounds")).size.height;
        let Some(f) = framed() else {
            for v in [BACK.load(Ordering::Acquire), OVER.load(Ordering::Acquire)] {
                if !v.is_null() {
                    msg_bool(v, sel("setHidden:"), 1);
                }
            }
            round_screen(content, 0.0, None);
            return;
        };
        if BACK.load(Ordering::Acquire).is_null() {
            layered_view(&BACK, &SCREEN);
            layered_view(&OVER, &BODY);
            let black = CGColorCreateGenericGray(0.0, 1.0);
            msg_id(msg0(BACK.load(Ordering::Acquire), sel("layer")), sel("setBackgroundColor:"), black);
            CFRelease(black);
            // Shown at a third to a half of its size, mostly.
            msg_id(BODY.load(Ordering::Acquire), sel("setMinificationFilter:"), ns_str("trilinear"));
        }
        let (back, over) = (BACK.load(Ordering::Acquire), OVER.load(Ordering::Acquire));
        let (screen, body) = (SCREEN.load(Ordering::Acquire), BODY.load(Ordering::Acquire));
        // A layer that isn't a view's own moves and changes with an animation, unless told.
        let transaction = cls("CATransaction");
        msg_void(transaction, sel("begin"));
        msg_bool(transaction, sel("setDisableActions:"), 1);

        let corner = l.shape.corner * l.scale;
        let rect = |x: f64, top: f64, w: f64, h: f64| NSRect { origin: NSPoint { x, y: height - top - h }, size: NSSize { width: w, height: h } };
        // The screen, in the middle of the panel, which is what is `at` its place.
        let (across, down) = l.part();
        let (w, h) = (at.w as f64 * across, at.h as f64 * down);
        let (beside, above) = ((at.w as f64 - w) / 2.0, (at.h as f64 - h) / 2.0);
        let (x, y) = (at.x as f64 + beside, at.y as f64 + above);
        set_rect(back, "setFrame:", rect(x - under, y - under, w + 2.0 * under, h + 2.0 * under));
        set_f64(msg0(back, sel("layer")), "setCornerRadius:", corner + under);
        set_rect(screen, "setFrame:", NSRect { origin: NSPoint { x: under, y: under }, size: NSSize { width: w, height: h } });
        set_f64(screen, "setCornerRadius:", corner);
        msg_bool(screen, sel("setMasksToBounds:"), 1);
        let origin = |v: f64| (1.0 - v) / 2.0;
        set_rect(screen, "setContentsRect:", NSRect { origin: NSPoint { x: origin(across), y: origin(down) }, size: NSSize { width: across, height: down } });
        let part = NSRect { origin: NSPoint { x: beside, y: above }, size: NSSize { width: w, height: h } };
        round_screen(content, corner, ((across, down) != (1.0, 1.0)).then_some(part));

        // From where the screen is, as that is at whole points.
        let (b, s) = (l.shape.body, l.shape.screen);
        let (bw, bh) = (b.w * l.scale, b.h * l.scale);
        set_rect(over, "setFrame:", rect(x - (s.x - b.x) * l.scale, y - (s.y - b.y) * l.scale, bw, bh));
        let upright = if l.turns % 2 == 1 { NSSize { width: bh, height: bw } } else { NSSize { width: bw, height: bh } };
        set_rect(body, "setBounds:", NSRect { origin: NSPoint { x: 0.0, y: 0.0 }, size: upright });
        let point: unsafe extern "C" fn(Id, Id, NSPoint) = std::mem::transmute(objc_msgSend as *const ());
        point(body, sel("setPosition:"), NSPoint { x: bw / 2.0, y: bh / 2.0 });
        // Counterclockwise, as the view's y goes up.
        let (sin, cos) = [(0.0, 1.0), (1.0, 0.0), (0.0, -1.0), (-1.0, 0.0)][(l.turns % 4) as usize];
        let turn: unsafe extern "C" fn(Id, Id, [f64; 6]) = std::mem::transmute(objc_msgSend as *const ());
        turn(body, sel("setAffineTransform:"), [cos, sin, -sin, cos, 0.0, 0.0]);

        let want: Pictured = (f.id, frames::look().hole);
        let mut have = PICTURED.lock().unwrap_or_else(|p| p.into_inner());
        if *have != Some(want) {
            match picture(f, want.1) {
                Some(image) => {
                    msg_id(body, sel("setContents:"), image);
                    CGImageRelease(image);
                }
                None => {
                    eprintln!("zeroemu: the picture of the {} can't be read", f.name);
                    msg_id(body, sel("setContents:"), std::ptr::null_mut());
                }
            }
            *have = Some(want);
        }
        drop(have);

        // The renderer adds its view above what's there.
        let views = msg0(content, sel("subviews"));
        if msg0(views, sel("lastObject")) != over || msg0(views, sel("firstObject")) != back {
            let put: unsafe extern "C" fn(Id, Id, Id, i64, Id) = std::mem::transmute(objc_msgSend as *const ());
            put(content, sel("addSubview:positioned:relativeTo:"), back, -1, std::ptr::null_mut()); // NSWindowBelow
            put(content, sel("addSubview:positioned:relativeTo:"), over, 1, std::ptr::null_mut()); // NSWindowAbove
        }
        msg_bool(back, sel("setHidden:"), 0);
        msg_bool(over, sel("setHidden:"), 0);
        msg_void(transaction, sel("commit"));
        // The shadow is of what the window showed when it was last worked out.
        msg_void(window, sel("invalidateShadow"));
    }
}

/// The renderer's view, which isn't the frame's (there is none before it is made).
unsafe fn renderer_views(content: Id) -> Vec<Id> {
    unsafe {
        let views = msg0(content, sel("subviews"));
        let all = (0..msg_i64_ret(views, sel("count"))).map(|i| msg_i64_id_ret(views, sel("objectAtIndex:"), i));
        all.filter(|&v| v != BACK.load(Ordering::Acquire) && v != OVER.load(Ordering::Acquire)).collect()
    }
}

/// Rounds the renderer's view: at the phone's corners the screen's own would show outside
/// its body. Of a panel that Android uses only a `part` of, a rectangle of the view, the
/// rest is black, and would show there too: a mask leaves the part.
unsafe fn round_screen(content: Id, corner: f64, part: Option<NSRect>) {
    unsafe {
        for v in renderer_views(content) {
            let layer = msg0(v, sel("layer"));
            if layer.is_null() {
                continue;
            }
            let round = if part.is_none() { corner } else { 0.0 };
            set_f64(layer, "setCornerRadius:", round);
            msg_bool(layer, sel("setMasksToBounds:"), (round > 0.0) as i8);
            let Some(part) = part else {
                msg_id(layer, sel("setMask:"), std::ptr::null_mut());
                continue;
            };
            let mut mask = msg0(layer, sel("mask"));
            if mask.is_null() {
                mask = msg0(cls("CALayer"), sel("layer"));
                // What the mask is opaque in is shown.
                let black = CGColorCreateGenericGray(0.0, 1.0);
                msg_id(mask, sel("setBackgroundColor:"), black);
                CFRelease(black);
                msg_id(layer, sel("setMask:"), mask);
            }
            set_rect(mask, "setFrame:", part);
            set_f64(mask, "setCornerRadius:", corner);
        }
    }
}

/// Keeps the renderer's view `at` its place from the top. The renderer leaves it alone if
/// it is told the same place again, but it is placed from the bottom, and the window may
/// have become taller or shorter since (UI thread).
pub(super) unsafe fn keep_from_top(window: Id, at: Placement) {
    unsafe {
        let content = msg0(window, sel("contentView"));
        let y = msg_rect(content, sel("bounds")).size.height - (at.y + at.h) as f64;
        for v in renderer_views(content) {
            let now = msg_rect(v, sel("frame")).origin;
            if (now.y - y).abs() > 0.01 {
                let f: unsafe extern "C" fn(Id, Id, NSPoint) = std::mem::transmute(objc_msgSend as *const ());
                f(v, sel("setFrameOrigin:"), NSPoint { x: now.x, y });
            }
        }
    }
}

/// The window's own background, for a frame, or without one: none around the phone,
/// black around a bare screen that isn't the window's shape, and black full screen
/// (UI thread).
pub(super) unsafe fn dress(window: Id) {
    /// The title bar's corners, as macOS 26 rounds the window's own.
    const BAR_CORNER: f64 = 16.0;
    let clear = framed().is_some() && !full_screen();
    unsafe {
        let color = msg0(cls("NSColor"), sel(if clear { "clearColor" } else { "windowBackgroundColor" }));
        msg_bool(window, sel("setOpaque:"), !clear as i8);
        msg_id(window, sel("setBackgroundColor:"), color);
        let content = msg0(window, sel("contentView"));
        msg_bool(content, sel("setWantsLayer:"), 1);
        let back = CGColorCreateGenericGray(0.0, if clear { 0.0 } else { 1.0 });
        let layer = msg0(content, sel("layer"));
        msg_id(layer, sel("setBackgroundColor:"), back);
        CFRelease(back);
        if framed().is_some() {
            // The last frame read back, if any: from now on they go into SCREEN.
            msg_id(layer, sel("setContents:"), std::ptr::null_mut());
        }
        // The title bar: what holds the window's buttons, up to the window's own view.
        let top = msg0(content, sel("superview"));
        let mut bar = msg_i64_id_ret(window, sel("standardWindowButton:"), 0);
        while !bar.is_null() {
            let up = msg0(bar, sel("superview"));
            if up == top {
                break;
            }
            bar = up;
        }
        if !bar.is_null() && !top.is_null() {
            msg_bool(bar, sel("setWantsLayer:"), 1);
            let layer = msg0(bar, sel("layer"));
            set_f64(layer, "setCornerRadius:", if clear { BAR_CORNER } else { 0.0 });
            msg_id(layer, sel("setCornerCurve:"), ns_str("continuous"));
            msg_bool(layer, sel("setMasksToBounds:"), clear as i8);
        }
        msg_i64(window, sel("setTitlebarSeparatorStyle:"), if clear { 1 } else { 0 }); // none, or automatic
        msg_void(window, sel("invalidateShadow"));
    }
}

/// Whether a press at `at`, in the window's content view and not on the device's screen,
/// takes hold of the phone, to move the window by: anywhere but at the window's edges,
/// which resize it.
pub(super) fn grabs(window: Id, at: NSPoint) -> bool {
    const EDGE: f64 = 6.0;
    let all = unsafe { msg_rect(msg0(window, sel("contentView")), sel("bounds")) }.size;
    framed().is_some() && !full_screen() && (EDGE..all.width - EDGE).contains(&at.x) && (EDGE..all.height).contains(&at.y)
}

/// The window's shape now: the device's screen, turned as it is, in its frame.
pub(super) fn shape() -> Shape {
    Shape::new(frames::look(), display(), controls::turns())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_tags_are_their_own() {
        for tag in [TAG_NONE, TAG_HOLE, TAG_FRAME, TAG_FRAME + FRAMES.len() as i64 - 1] {
            assert!(is_tag(tag) && !location_menu::is_tag(tag) && Action::from_tag(tag).is_none());
        }
        assert!(!is_tag(TAG_FRAME + FRAMES.len() as i64) && !is_tag(0) && !is_tag(TAG_LIST));
    }

    /// Every picture can be read, is as large as the table says, and is where it says:
    /// clear where the screen is, black around it, and the camera in its hole and nowhere
    /// else.
    #[test]
    fn the_pictures_are_as_the_table_says() {
        for f in FRAMES {
            let art = decode(f).unwrap_or_else(|| panic!("{}: not {:?}", f.id, f.size));
            let (w, _) = (f.size.0 as usize, f.size.1 as usize);
            let at = |x: f64, y: f64| {
                let i = (y as usize * w + x as usize) * 4;
                [art[i], art[i + 1], art[i + 2], art[i + 3]]
            };
            let (sx, sy, sw, sh) = (f.screen.0 as f64, f.screen.1 as f64, f.screen.2 as f64, f.screen.3 as f64);
            let (mx, my) = (sx + sw / 2.0, sy + sh / 2.0);
            // The opening's edges, one pixel in and one out, at their middles.
            for (x, y) in [(sx, my), (sx + sw - 1.0, my), (sx + sw / 4.0, sy), (mx, sy + sh - 1.0)] {
                assert!(at(x, y)[3] < 128, "{}: the screen starts at {x},{y}", f.id);
            }
            for (x, y) in [(sx - 2.0, my), (sx + sw + 1.0, my), (sx + sw / 4.0, sy - 2.0), (mx, sy + sh + 1.0)] {
                assert!(at(x, y)[3] > 200, "{}: the body is at {x},{y}", f.id);
            }
            // Its corners: clear just inside the circle, not just outside it.
            let r = f.corner as f64;
            let diagonal = r * (1.0 - std::f64::consts::FRAC_1_SQRT_2);
            assert!(at(sx + diagonal + 4.0, sy + diagonal + 4.0)[3] < 128, "{}: corner {r} is too small", f.id);
            assert!(at(sx + diagonal - 4.0, sy + diagonal - 4.0)[3] > 128, "{}: corner {r} is too large", f.id);
            // The hole, and with it taken out, nothing in the screen.
            let (hx, hy, hd) = (sx + f.hole.0, sy + f.hole.1, f.hole.2 / 2.0);
            assert_eq!(at(hx, hy)[3], 255, "{}: the camera", f.id);
            for (dx, dy) in [(1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
                assert!(at(hx + dx * (hd - 3.0), hy + dy * (hd - 3.0))[3] > 200, "{}: the hole is {} across", f.id, f.hole.2);
                assert!(at(hx + dx * (hd + 4.0), hy + dy * (hd + 4.0))[3] < 60, "{}: the hole is {} across", f.id, f.hole.2);
            }
            let mut bare = art.clone();
            f.without_hole(&mut bare);
            for y in (f.screen.1 + f.corner / 2..f.screen.1 + 400).step_by(1) {
                for x in f.screen.0 + f.corner..f.screen.0 + f.screen.2 - f.corner {
                    assert!(bare[(y as usize * w + x as usize) * 4 + 3] < 8, "{}: something is left of the camera at {x},{y}", f.id);
                }
            }
        }
    }
}
