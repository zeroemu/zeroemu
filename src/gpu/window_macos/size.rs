//! Window > Physical Size, Point Accurate, Pixel Accurate and Fit Screen, with the
//! shortcuts Simulator gives them (⌘1 to ⌘4): the window made as large as gpu/frames.rs
//! says each is on the Mac's screen, also if that is more than the screen has room for.
//! The one the window has is checked, until it is resized another way. The window keeps
//! it as the device turns, gets another frame, or goes to another of the Mac's screens. It
//! is saved in the device's device.ini, and the window opens so next time. Once the
//! window's edge is dragged, it is forgotten.

use super::super::frames::{MacScreen, Size};
use super::*;

type Id = *mut c_void;

/// The items' tags, after the Frame menu's, by their place in Size::ALL.
const TAG_SIZE: i64 = 700;

pub(super) fn is_tag(tag: i64) -> bool {
    of_tag(tag).is_some()
}

fn of_tag(tag: i64) -> Option<Size> {
    Size::ALL.get(usize::try_from(tag.checked_sub(TAG_SIZE)?).ok()?).copied()
}

/// A size the window was given: the points to a pixel of the device's, for a device of
/// this shape, and its content's size then, which it has for as long as nothing else
/// resizes it.
#[derive(Clone, Copy, Debug)]
struct Given {
    size: Size,
    shape: Shape,
    scale: f64,
    content: (f64, f64),
}

static GIVEN: Mutex<Option<Given>> = Mutex::new(None);

fn given(content: (f64, f64)) -> Option<Given> {
    let g = (*GIVEN.lock().unwrap_or_else(|p| p.into_inner()))?;
    ((g.content.0 - content.0).abs() < 0.5 && (g.content.1 - content.1).abs() < 0.5).then_some(g)
}

/// The scale of the size a window with this content has, if it has one: exactly, where
/// the content's size, in whole points, would give it only nearly. None for a device of
/// another shape: turned in full screen, it is in the window it had before for a moment.
pub(super) fn exact(content: (f64, f64), shape: &Shape) -> Option<f64> {
    given(content).filter(|g| g.shape == *shape).map(|g| g.scale)
}

/// The size a window with this content has, if one was chosen for it.
pub(super) fn now(content: (f64, f64)) -> Option<Size> {
    given(content).map(|g| g.size)
}

fn content_size(window: Id) -> (f64, f64) {
    let r = unsafe { msg_rect_rect(window, sel("contentRectForFrameRect:"), msg_rect(window, sel("frame"))) };
    (r.size.width, r.size.height)
}

/// The Window menu's items (UI thread).
pub(super) unsafe fn items(target: Id) -> Vec<Id> {
    Size::ALL
        .iter()
        .zip(TAG_SIZE..)
        .map(|(s, tag)| unsafe { menu_item(s.title(), "deviceAction:", &(tag - TAG_SIZE + 1).to_string(), COMMAND_MASK, tag, target) })
        .collect()
}

/// As the menu opens (validateMenuItem:): the checkmark, and whether there is a window to
/// size. Full screen has a size of its own.
pub(super) unsafe fn validate(item: Id, tag: i64) -> bool {
    let window = WINDOW.load(Ordering::Acquire);
    let on = !window.is_null() && !full_screen() && now(content_size(window)) == of_tag(tag);
    unsafe { msg_i64(item, sel("setState:"), on as i64) };
    !window.is_null() && !full_screen()
}

/// A size was chosen (UI thread).
pub(super) fn chosen(tag: i64) {
    let window = WINDOW.load(Ordering::Acquire);
    let Some(size) = of_tag(tag).filter(|_| !window.is_null() && !full_screen()) else { return };
    unsafe { apply(window, size) };
    relayout();
    save(Some(size));
}

fn save(size: Option<Size>) {
    if let Err(e) = crate::devices::save_chosen(move |s| s.size = size) {
        eprintln!("zeroemu: the window's size wasn't saved: {e}");
    }
}

/// Gives the window this size (UI thread).
pub(super) unsafe fn apply(window: Id, size: Size) {
    unsafe {
        let g = work_out(window, size, &frame::shape());
        // Before the window has it: AppKit asks for its frame as it is set
        // (constrainFrameRect:toScreen:).
        *GIVEN.lock().unwrap_or_else(|p| p.into_inner()) = Some(g);
        set_content_size(window, g.content);
        if crate::kernel::verbose() {
            eprintln!("zeroemu: {}: {:.4} points to a pixel, {:.0}x{:.0} points", size.title(), g.scale, g.content.0, g.content.1);
        }
    }
}

/// The content size a new window starts with, if the device has a size saved (before it
/// is shown).
pub(super) unsafe fn at_first(window: Id, shape: &Shape) -> Option<(f64, f64)> {
    let size = frames::first_size()?;
    let g = unsafe { work_out(window, size, shape) };
    *GIVEN.lock().unwrap_or_else(|p| p.into_inner()) = Some(g);
    Some(g.content)
}

/// What `size` is for a device of this shape on the window's screen.
unsafe fn work_out(window: Id, size: Size, shape: &Shape) -> Given {
    let display = display();
    let (w, h) = (shape.size.0.max(1.0), shape.size.1.max(1.0));
    unsafe {
        let screen = screen_of(window);
        let room = screen.map_or((w, h), |(_, vis)| {
            let r = msg_rect_rect(window, sel("contentRectForFrameRect:"), vis);
            (r.size.width.max(100.0), r.size.height.max(100.0))
        });
        let fit = (room.0 / w).min(room.1 / h);
        let scale = screen.and_then(|(s, _)| size.scale(display, frames::look(), mac_screen(s))).unwrap_or(fit);
        // Whole points, with all of the device in them; not one more for a rounding error.
        let up = |v: f64| (v - 1e-6).ceil().max(1.0);
        Given { size, shape: *shape, scale, content: (up(w * scale), up(h * scale)) }
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    /// In millimetres, 0 if the display doesn't say.
    fn CGDisplayScreenSize(display: u32) -> NSSize;
}

unsafe fn mac_screen(screen: Id) -> MacScreen {
    /// What most of Apple's displays have, for one that doesn't say how large it is.
    const POINTS_PER_INCH: f64 = 110.0;
    unsafe {
        let number = msg_id_ret(msg0(screen, sel("deviceDescription")), sel("objectForKey:"), ns_str("NSScreenNumber"));
        let mm = if number.is_null() { NSSize { width: 0.0, height: 0.0 } } else { CGDisplayScreenSize(msg_i64_ret(number, sel("unsignedIntValue")) as u32) };
        // By their diagonals, as a display that stands on its side is measured lying.
        let points = msg_rect(screen, sel("frame")).size;
        let (points, mm) = (points.width.hypot(points.height), mm.width.hypot(mm.height));
        MacScreen { dpr: msg_f64_ret(screen, sel("backingScaleFactor")), points_per_mm: if mm > 10.0 { points / mm } else { POINTS_PER_INCH / 25.4 } }
    }
}

/// Whether the user has hold of the window's edge.
static BY_EDGE: AtomicBool = AtomicBool::new(false);

/// The window begins to be resized (windowWillStartLiveResize:). AppKit says so of its own
/// resizing too, for a Zoom and when the toolbar is hidden or shown, but then the mouse's
/// button is up: a double click on the title bar zooms as it is let go.
pub(super) extern "C" fn resize_begins(_this: Id, _cmd: Id, _note: Id) {
    BY_EDGE.store(unsafe { msg_i64_ret(cls("NSEvent"), sel("pressedMouseButtons")) } & 1 != 0, Ordering::Relaxed);
}

/// And it is done (windowDidEndLiveResize:). The user let go of the edge: the window has a
/// size of its own now, and none of these. Back from a Zoom, it has the one it had, but
/// for what AppKit rounds to keep its shape.
pub(super) extern "C" fn resize_ended(_this: Id, _cmd: Id, _note: Id) {
    let by_edge = BY_EDGE.swap(false, Ordering::Relaxed);
    let window = WINDOW.load(Ordering::Acquire);
    let have = *GIVEN.lock().unwrap_or_else(|p| p.into_inner());
    let Some(g) = have.filter(|_| !window.is_null() && !full_screen()) else { return };
    let (w, h) = content_size(window);
    let off = (g.content.0 - w).abs().max((g.content.1 - h).abs());
    if off < 0.5 {
        return;
    }
    if by_edge {
        *GIVEN.lock().unwrap_or_else(|p| p.into_inner()) = None;
        save(None);
    } else if off < 1.5 {
        unsafe { apply(window, g.size) };
        relayout();
    }
}

/// The window went to another screen, or its screen changed.
static SCREEN_CHANGED: AtomicBool = AtomicBool::new(false);

pub(super) extern "C" fn screen_changed(_this: Id, _cmd: Id, _note: Id) {
    SCREEN_CHANGED.store(true, Ordering::Relaxed);
}

/// Sizes the window for the screen it went to, if it has one of these sizes, once the
/// mouse has let go of it (UI thread).
pub(super) fn follow_screen() {
    let window = WINDOW.load(Ordering::Acquire);
    if !SCREEN_CHANGED.load(Ordering::Relaxed) || window.is_null() || full_screen() || unsafe { msg_i64_ret(cls("NSEvent"), sel("pressedMouseButtons")) } != 0 {
        return;
    }
    SCREEN_CHANGED.store(false, Ordering::Relaxed);
    let Some(have) = given(content_size(window)) else { return };
    unsafe {
        let want = work_out(window, have.size, &frame::shape());
        if (want.scale - have.scale).abs() > 1e-9 {
            apply(window, have.size);
        }
    }
}

/// A new window, centred on its screen, that is larger than it: from its title bar down
/// and its left edge on.
pub(super) unsafe fn on_screen_from_top(window: Id, vis: NSRect) {
    let f: unsafe extern "C" fn(Id, Id, NSPoint) = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(window, sel("setFrameOrigin:"), kept_on(vis, msg_rect(window, sel("frame")))) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_tags_are_their_own() {
        for (i, s) in Size::ALL.into_iter().enumerate() {
            let tag = TAG_SIZE + i as i64;
            assert_eq!(of_tag(tag), Some(s));
            assert!(!location_menu::is_tag(tag) && !frame::is_tag(tag) && Action::from_tag(tag).is_none());
        }
        assert!(!is_tag(TAG_SIZE + 4) && !is_tag(TAG_SIZE - 1) && !is_tag(0));
    }

    /// The size holds for the content it was given, and no other, and its scale for the
    /// device's shape too.
    #[test]
    fn a_size_is_the_window_s_until_it_is_resized() {
        let shape = |turns| Shape::new(frames::Look { frame: None, hole: true }, crate::gpu::Display { width: 1198, height: 2580, dpi: 420 }, turns);
        let upright = shape(0);
        *GIVEN.lock().unwrap() = Some(Given { size: Size::Pixel, shape: upright, scale: 0.5, content: (599.0, 1290.0) });
        assert_eq!((now((599.0, 1290.0)), exact((599.0, 1290.0), &upright)), (Some(Size::Pixel), Some(0.5)));
        assert_eq!((now((600.0, 1290.0)), exact((599.0, 1200.0), &upright)), (None, None));
        assert_eq!((now((599.0, 1290.0)), exact((599.0, 1290.0), &shape(1))), (Some(Size::Pixel), None), "turned");
        *GIVEN.lock().unwrap() = None;
        assert_eq!(now((599.0, 1290.0)), None);
    }
}
