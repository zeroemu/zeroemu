//! A fault in the renderer that video shows, put right from outside it.
//!
//! The renderer turns a YUV upload into RGB by drawing into the buffer's texture through
//! a framebuffer it makes on the first upload and keeps (ColorBufferGl::subUpdate). ANGLE's
//! Metal backend can give a texture new storage when it's first sampled: when its highest
//! mip level has been lowered, as Skia does (TextureMtl::onBaseMaxLevelsChanged, whose
//! comments tell of framebuffers left behind). The kept one goes on drawing into the old
//! storage: every later upload is lost, and each buffer of a video shows the picture it
//! had when Android first drew it as a texture, for a screenshot, a recording or an app.
//! ANGLE looks a framebuffer's storage up again when a texture is attached, so that is
//! done each time the renderer binds a framebuffer inside an upload of ours, by standing
//! in for one entry of its GL function table.
//!
//! Only uploads that come through zeroemu are covered, which are all that Android's gralloc
//! here (minigbm) makes. The renderer has two more ways into the same code, on threads of
//! its own: the older gralloc's rcUpdateColorBuffer, and copies of a buffer that Vulkan
//! drew.
//!
//! The entries are found by the names of the functions in them. In a library where they
//! can't be, nothing is changed.

use std::cell::Cell;
use std::ffi::{CStr, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering};

type FnBind = unsafe extern "C" fn(u32, u32);
type FnAttach = unsafe extern "C" fn(u32, u32, u32, u32, i32);
type FnAttachment = unsafe extern "C" fn(u32, u32, u32, *mut i32);

struct Gl {
    bind: FnBind,
    attach: FnAttach,
    attachment: FnAttachment,
}

static GL: OnceLock<Gl> = OnceLock::new();

thread_local! {
    static UPLOADING: Cell<bool> = const { Cell::new(false) };
}

/// Runs an upload, with the framebuffers the renderer binds in it attached afresh.
pub fn uploading<R>(f: impl FnOnce() -> R) -> R {
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            UPLOADING.set(false);
        }
    }
    UPLOADING.set(true);
    let _done = Done;
    f()
}

unsafe extern "C" fn bind_framebuffer(target: u32, framebuffer: u32) {
    const COLOR_ATTACHMENT0: u32 = 0x8ce0;
    const OBJECT_TYPE: u32 = 0x8cd0;
    const OBJECT_NAME: u32 = 0x8cd1;
    const TEXTURE: i32 = 0x1702;
    const TEXTURE_2D: u32 = 0x0de1;
    // Set before the table's entry is.
    let Some(gl) = GL.get() else { return };
    unsafe {
        (gl.bind)(target, framebuffer);
        if framebuffer == 0 || !UPLOADING.get() {
            return;
        }
        // One just made has nothing attached yet: the renderer does that next.
        let (mut kind, mut name) = (0, 0);
        (gl.attachment)(target, COLOR_ATTACHMENT0, OBJECT_TYPE, &mut kind);
        if kind != TEXTURE {
            return;
        }
        (gl.attachment)(target, COLOR_ATTACHMENT0, OBJECT_NAME, &mut name);
        if name != 0 {
            (gl.attach)(target, COLOR_ATTACHMENT0, TEXTURE_2D, 0, 0);
            (gl.attach)(target, COLOR_ATTACHMENT0, TEXTURE_2D, name as u32, 0);
        }
    }
}

/// Finds the three functions in the renderer's table (gfxstream::host::gl::s_gles2,
/// filled in by stream_renderer_init) and stands in for the first. `table` is that
/// table's address. Before anything else calls the renderer. False when they aren't
/// there.
///
/// # Safety
/// `table` must be the address of the library's symbol of that name. How long the table
/// is is looked up, as another version's may be shorter.
pub unsafe fn install(table: *mut c_void) -> bool {
    /// More than any has: about 400 in the emulator's 37.1.11.
    const MOST: usize = 1024;
    let table = table as *const AtomicPtr<c_void>;
    if table.is_null() || !table.is_aligned() {
        return false;
    }
    // The symbol an address belongs to is the last one that starts at or before it.
    let in_table = |i: &usize| {
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        unsafe { libc::dladdr(table.wrapping_add(*i) as *const c_void, &mut info) != 0 && info.dli_saddr as *const _ == table }
    };
    let entries = (0..MOST).take_while(in_table).count();
    let find = |name: &CStr| {
        (0..entries).map(|i| unsafe { &*table.add(i) }).find(|e| {
            let f = e.load(Ordering::Acquire);
            let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
            !f.is_null()
                && unsafe { libc::dladdr(f, &mut info) } != 0
                && info.dli_saddr == f
                && !info.dli_sname.is_null()
                && unsafe { CStr::from_ptr(info.dli_sname) } == name
        })
    };
    let (Some(bind), Some(attach), Some(attachment)) = (
        find(c"_ZN10translator5gles217glBindFramebufferEjj"),
        find(c"_ZN10translator5gles222glFramebufferTexture2DEjjjji"),
        find(c"_ZN10translator5gles237glGetFramebufferAttachmentParameterivEjjjPi"),
    ) else {
        return false;
    };
    // SAFETY: the functions of those names, whose types their mangled names give.
    let gl = unsafe {
        Gl {
            bind: std::mem::transmute::<*mut c_void, FnBind>(bind.load(Ordering::Acquire)),
            attach: std::mem::transmute::<*mut c_void, FnAttach>(attach.load(Ordering::Acquire)),
            attachment: std::mem::transmute::<*mut c_void, FnAttachment>(attachment.load(Ordering::Acquire)),
        }
    };
    if GL.set(gl).is_err() {
        return false;
    }
    bind.store(bind_framebuffer as FnBind as *mut c_void, Ordering::Release);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static CALLS: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
    }

    // Framebuffer 5 has texture 9 attached, and 6 has nothing.
    unsafe extern "C" fn bind(_: u32, framebuffer: u32) {
        CALLS.with_borrow_mut(|c| c.push((0, framebuffer)));
    }
    unsafe extern "C" fn attach(_: u32, _: u32, _: u32, texture: u32, _: i32) {
        CALLS.with_borrow_mut(|c| c.push((1, texture)));
    }
    unsafe extern "C" fn attachment(_: u32, _: u32, what: u32, out: *mut i32) {
        let bound = CALLS.with_borrow(|c| c.iter().rev().find(|c| c.0 == 0).unwrap().1);
        unsafe {
            *out = match (bound, what) {
                (5, 0x8cd0) => 0x1702,
                (5, 0x8cd1) => 9,
                _ => 0,
            }
        };
    }

    #[test]
    fn a_framebuffer_bound_in_an_upload_is_attached_again() {
        let _ = GL.set(Gl {
            bind,
            attach,
            attachment,
        });
        let calls = |f: &dyn Fn()| {
            CALLS.take();
            f();
            CALLS.take()
        };
        let bound = |fb| move || unsafe { bind_framebuffer(0x8d40, fb) };
        assert_eq!(calls(&|| uploading(bound(5))), [(0, 5), (1, 0), (1, 9)]);
        assert_eq!(
            calls(&|| uploading(bound(6))),
            [(0, 6)],
            "nothing attached yet"
        );
        assert_eq!(calls(&|| uploading(bound(0))), [(0, 0)]);
        assert_eq!(calls(&bound(5)), [(0, 5)], "outside an upload");
    }

    // A symbol of its own, for dladdr to find: the table's length comes from that.
    #[unsafe(no_mangle)]
    static ZEROEMU_TEST_TABLE: [AtomicPtr<c_void>; 8] = [const { AtomicPtr::new(std::ptr::null_mut()) }; 8];

    #[test]
    fn a_table_without_the_functions_is_left_alone() {
        let known = libc::malloc as *mut c_void;
        for e in ZEROEMU_TEST_TABLE.iter().step_by(2) {
            e.store(known, Ordering::Relaxed);
        }
        let table = ZEROEMU_TEST_TABLE.as_ptr() as *mut c_void;
        assert!(!unsafe { install(table) });
        assert!(!unsafe { install(table.wrapping_byte_add(1)) }, "not aligned");
        assert!(!unsafe { install(std::ptr::null_mut()) });
        for (i, e) in ZEROEMU_TEST_TABLE.iter().enumerate() {
            assert_eq!(e.load(Ordering::Relaxed), if i % 2 == 0 { known } else { std::ptr::null_mut() });
        }
        // One on the heap belongs to no symbol, so nothing is read from it.
        assert!(!unsafe { install(Box::into_raw(Box::new([0usize; 1])) as *mut c_void) });
    }
}
