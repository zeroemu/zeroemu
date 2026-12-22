//! gfxstream, loaded from the Android emulator install and driven through its
//! `stream_renderer_*` C API. The renderer is a process-wide singleton; the
//! window it draws into has to be created on the main thread (AppKit), but
//! the virtio-gpu entry points are what crosvm calls from a device thread and
//! are safe to call from the guest's vCPU threads. `stream_renderer_init` and
//! `gfxstream_backend_setup_window` run on the thread that owns the window.

use super::window;
use super::{Blob, Box3, Display, Fence, GpuBackend, Iov, Resource3d, ResourceInfo, Transfer};
use std::ffi::{CStr, CString, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, mpsc};
use std::time::{Duration, Instant};

// This build's get_cap_set wrapper discards max_ver and only writes max_size
// (VirtioGpuFrontend::getCapset). create_blob's wrapper ignores its iov and
// always returns 0. resource_detach_iov only reads the handle.
// Confirmed against libgfxstream_backend.dylib (emulator 37.1.11) and the
// upstream header: the wrappers shift x0.. into the C++ method and drop the
// rest.

const PARAM_USER_DATA: u64 = 1;
const PARAM_RENDERER_FLAGS: u64 = 2;
const PARAM_RENDERER_FEATURES: u64 = 11;
const PARAM_FENCE_CALLBACK: u64 = 3;
const PARAM_WIN0_WIDTH: u64 = 4;
const PARAM_WIN0_HEIGHT: u64 = 5;
const PARAM_DEBUG_CALLBACK: u64 = 6;

// USE_GLES | USE_VK. The EGL bit (1<<0) segfaults in this macOS build.
const RENDERER_FLAGS: u64 = (1 << 4) | (1 << 5);

const DEBUG_ERROR: u32 = 1;

static LOG_MAX: AtomicU32 = AtomicU32::new(DEBUG_ERROR);

#[repr(C)]
struct Param {
    key: u64,
    value: u64,
}

#[repr(C)]
struct CFence {
    flags: u32,
    fence_id: u64,
    ctx_id: u32,
    ring_idx: u8,
}

#[repr(C)]
struct CDebug {
    debug_type: u32,
    message: *const i8,
}

#[repr(C)]
struct CResCreate {
    handle: u32,
    target: u32,
    format: u32,
    bind: u32,
    width: u32,
    height: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    flags: u32,
}

#[repr(C)]
struct CBox {
    x: u32,
    y: u32,
    z: u32,
    w: u32,
    h: u32,
    d: u32,
}

#[repr(C)]
struct CCommand {
    ctx_id: u32,
    cmd_size: u32,
    cmd: *mut u8,
    num_in_fences: u32,
    in_fences: *const u64,
}

#[repr(C)]
struct CBlob {
    blob_mem: u32,
    blob_flags: u32,
    blob_id: u64,
    size: u64,
}

#[repr(C)]
struct CHandle {
    os_handle: i64,
    handle_type: u32,
}

/// `stream_renderer_resource_info` from virtio-gpu-gfxstream-renderer-unstable.h.
#[repr(C)]
struct CInfo {
    handle: u32,
    virgl_format: u32,
    width: u32,
    height: u32,
    depth: u32,
    flags: u32,
    tex_id: u32,
    stride: u32,
    drm_fourcc: i32,
}

#[repr(C)]
struct Iovec {
    iov_base: *mut c_void,
    iov_len: usize,
}

const _: () = assert!(std::mem::offset_of!(CFence, fence_id) == 8);
const _: () = assert!(std::mem::offset_of!(CFence, ctx_id) == 16);
const _: () = assert!(std::mem::offset_of!(CFence, ring_idx) == 20);
const _: () = assert!(std::mem::offset_of!(CCommand, cmd) == 8);
const _: () = assert!(std::mem::offset_of!(CCommand, num_in_fences) == 16);
const _: () = assert!(std::mem::offset_of!(CCommand, in_fences) == 24);
const _: () = assert!(std::mem::size_of::<CInfo>() == 36);
const _: () = assert!(std::mem::offset_of!(CBlob, blob_id) == 8);

type FnInit = unsafe extern "C" fn(*mut Param, u64) -> i32;
type FnGetCap = unsafe extern "C" fn(u32, *mut u32, *mut u32);
type FnFill = unsafe extern "C" fn(u32, u32, *mut c_void);
type FnCtxCreate = unsafe extern "C" fn(u32, u32, *const i8, u32) -> i32;
type FnCtxDestroy = unsafe extern "C" fn(u32);
type FnSubmit = unsafe extern "C" fn(*mut CCommand) -> i32;
type FnCreateFence = unsafe extern "C" fn(*const CFence) -> i32;
type FnResCreate = unsafe extern "C" fn(*const CResCreate, *const Iovec, u32) -> i32;
type FnResUnref = unsafe extern "C" fn(u32);
type FnAttachIov = unsafe extern "C" fn(i32, *const Iovec, i32) -> i32;
type FnDetachIov = unsafe extern "C" fn(i32);
type FnCtxRes = unsafe extern "C" fn(i32, i32);
type FnXfer = unsafe extern "C" fn(u32, u32, u32, u32, u32, *const CBox, u64, *const Iovec, i32) -> i32;
type FnGetInfo = unsafe extern "C" fn(i32, *mut CInfo) -> i32;
type FnFlush = unsafe extern "C" fn(u32);
type FnCreateBlob = unsafe extern "C" fn(u32, u32, *const CBlob, *const Iovec, u32, *const CHandle) -> i32;
type FnMap = unsafe extern "C" fn(u32, *mut *mut c_void, *mut u64) -> i32;
type FnUnmap = unsafe extern "C" fn(u32) -> i32;
type FnMapInfo = unsafe extern "C" fn(u32, *mut u32) -> i32;
/// FrameBuffer::getFB(): the renderer's display, or null before init.
type FnGetFb = unsafe extern "C" fn() -> *mut c_void;
/// FrameBuffer::setupSubWindow(this, window, x, y, w, h, fb_w, fb_h, dpr, rotation,
/// delete_existing, hide): what gfxstream_backend_setup_window ends in, there with a
/// pixel ratio fixed at 1. True when the subwindow is up.
type FnSetupSubWindow = unsafe extern "C" fn(*mut c_void, *mut c_void, i32, i32, i32, i32, i32, i32, f32, f32, bool, bool) -> bool;
/// FrameBuffer::readColorBufferDeprecated(this, handle, x, y, w, h, GL format, GL type,
/// pixels, size): a color buffer's pixels, in GL's terms, which don't change between
/// renderer builds as its own format enum may.
type FnReadColorBuffer = unsafe extern "C" fn(*mut c_void, u32, i32, i32, i32, i32, u32, u32, *mut c_void, u64);
type FnTeardown = unsafe extern "C" fn();

struct Api {
    init: FnInit,
    get_cap_set: FnGetCap,
    fill_caps: FnFill,
    context_create: FnCtxCreate,
    context_destroy: FnCtxDestroy,
    submit_cmd: FnSubmit,
    create_fence: FnCreateFence,
    resource_create: FnResCreate,
    resource_unref: FnResUnref,
    attach_iov: FnAttachIov,
    detach_iov: FnDetachIov,
    ctx_attach: FnCtxRes,
    ctx_detach: FnCtxRes,
    transfer_read: FnXfer,
    transfer_write: FnXfer,
    get_info: FnGetInfo,
    flush: FnFlush,
    create_blob: FnCreateBlob,
    resource_map: FnMap,
    resource_unmap: FnUnmap,
    map_info: FnMapInfo,
    /// FrameBuffer::getFB and setupSubWindow, C++ methods this build exports.
    subwindow: Option<(FnGetFb, FnSetupSubWindow)>,
    /// FrameBuffer::readColorBufferDeprecated, where this build exports it.
    read_color_buffer: Option<FnReadColorBuffer>,
    teardown: FnTeardown,
}

/// The renderer's one thread, like a VMM's virtio-gpu worker. The renderer
/// makes its GL contexts current on whichever thread calls it, and ANGLE
/// crashes when a context moves between threads. Calls must not come from
/// the many host threads that run guest threads.
struct Worker {
    tx: Mutex<mpsc::Sender<Job>>,
    id: std::thread::ThreadId,
}

type Job = Box<dyn FnOnce() + Send>;

/// Calls handed to the worker from other threads, for ZEROEMU_GPU_STATS.
static WORKER_CALLS: AtomicU64 = AtomicU64::new(0);

impl Worker {
    fn spawn() -> Worker {
        let (tx, rx) = mpsc::channel::<Job>();
        let t = std::thread::Builder::new()
            .name("virtio-gpu".into())
            .spawn(move || {
                // Everything on screen waits for this thread, and the renderer's own
                // threads start out as urgent as whoever creates them: here.
                crate::hv::set_thread_urgency(crate::hv::Urgency::Display);
                for job in rx {
                    job();
                }
            })
            .expect("spawn the virtio-gpu thread");
        Worker { tx: Mutex::new(tx), id: t.thread().id() }
    }

    /// Runs `f` on the worker and waits for it.
    fn run<R>(&self, f: impl FnOnce() -> R) -> R {
        if std::thread::current().id() == self.id {
            return f();
        }
        let mut out = None;
        let slot = &mut out;
        let (done, wait) = mpsc::channel::<()>();
        // The job owns the sender: the caller may return (and its frame go)
        // while send() is still running on the worker.
        let job: Box<dyn FnOnce() + '_> = Box::new(move || {
            *slot = Some(f());
            let _ = done.send(());
        });
        // SAFETY: this returns only after the job has run (or was dropped
        // unrun), so what it borrows outlives it.
        let job: Job = unsafe { std::mem::transmute::<Box<dyn FnOnce() + '_>, Job>(job) };
        WORKER_CALLS.fetch_add(1, Ordering::Relaxed);
        if self.tx.lock().unwrap_or_else(|p| p.into_inner()).send(job).is_ok() {
            let _ = wait.recv();
        }
        out.expect("the virtio-gpu thread stopped")
    }
}

/// What zeroemu knows of a pipe resource.
#[derive(Clone)]
struct Pipe {
    /// The context it was attached to last, whose pipe the renderer sends its transfers
    /// through: VirtioGpuContext::AttachResource points the resource at the context's pipe,
    /// and the transfer's own context id is not passed on (stream_renderer_transfer_*_iov,
    /// VirtioGpuFrontend::transferReadIov). 0 once detached, when it has no pipe. Read only
    /// while the resource is not `alone`, when it is attached to one context at most, and
    /// a detach is from that one, which every renderer takes the pipe from
    /// (VirtioGpuResource::DetachFromContext).
    ctx: u32,
    /// The contexts it is attached to, as the renderer keeps them (VirtioGpuContext::
    /// AttachResource, DetachResource).
    ctxs: Vec<u32>,
    /// It has been attached to more than one context at once, so which pipe it transfers
    /// through is not certain: a renderer that replaces a context's pipe at its connect
    /// points every resource still attached to that context at the new one
    /// (VirtioGpuFrontend::resetPipe in upstream's main), whichever context attached it
    /// last; upstream's emu-main-dev does not, and keeps its route when a context other
    /// than the last is detached (VirtioGpuResource::DetachFromContext), where the SDK's
    /// build drops it. Rather than follow it through each, zeroemu leaves it, and every
    /// context it is attached to while so (`Stream::alone`), alone until it is freed: no
    /// part in a handshake through it, and none of its transfers on the calling thread.
    /// The guest's GL library never shares a pipe resource (VirtioGpuPipeStream makes its
    /// own).
    alone: bool,
    /// Made as the guest's GL library makes its streams (VirtioGpuPipeStream): R8, one
    /// row high (see `Pipes::handshake`).
    stock: bool,
    /// Its guest pages, every run of them, as the renderer gathers a transfer from them
    /// (TransferWithIov): where its context's connect and a process pipe's id are (see
    /// `ProcessPipe`). They live as long as the resource.
    iov: Arc<[(*mut u8, usize)]>,
}

/// What zeroemu knows of a context's pipe, which carries the transfers of every pipe
/// resource attached to the context last: the renderer keeps one pipe a context
/// (VirtioGpuContext's VirtioGpuPipe), connected by the first write through any of them,
/// and hands the reads of all of them what its service replies (VirtioGpuPipe::
/// TransferToHost, TransferFromHost). From the context's create to its destroy.
#[derive(Default)]
struct Stream {
    /// Its first write, the guest's connect, has been made.
    connected: bool,
    process: ProcessPipe,
    /// A process pipe's confirmation, its one write after the connect, has been made.
    confirmed: bool,
    /// A pipe resource `alone` has been attached to it, which may have connected its pipe,
    /// or may be pointed at the pipe its own connect makes, so zeroemu takes no part in its
    /// handshake and runs each of its pipe transfers with nothing else running, until it
    /// is destroyed. The price is the context's as before zeroemu replaced the id (what its
    /// process makes in the renderer is not freed when it goes) and slower transfers.
    alone: bool,
}

/// Where a pipe is in handing its process its id. The guest's GL library opens one
/// "pipe:GLProcessPipe" in each process and reads an 8-byte id from it, which every GL
/// thread of the process then gives its render thread (rcSetPuid). The renderer files a
/// thread's EGL contexts, surfaces, images and color buffer references under that id, and
/// frees them when a virtio-gpu context is destroyed, under the context's id
/// (VirtioGpuContext::Destroy). This build hands out ids from a counter of its own
/// (VirtioGpuProcessPipe::TransferFromHost), so what a process made was never freed, and a
/// context destroyed whose id was another process's would free that process's instead.
/// Newer renderers hand out -1, which rcSetPuid ignores, so that each render thread keeps
/// its context's id (RenderThread::main sets it first) and the context's destruction
/// frees what its thread made. zeroemu gives the guest -1 in their place.
#[derive(Clone, Copy, PartialEq, Default)]
enum ProcessPipe {
    /// Not connected yet, or not a process pipe.
    #[default]
    No,
    /// Connected as one: its next read of 8 bytes or more starts with the id. The SDK's
    /// library refuses a shorter one, and hands the id to the first longer one, in its
    /// first 8 bytes, once (VirtioGpuProcessPipe::TransferFromHost).
    Connected,
    /// The id has been read, and -1 put in its place unless it was read in a way the guest's
    /// library never does (`Miss`).
    Done,
}

/// The pipe resources and the pipes of the contexts they transfer through.
#[derive(Default)]
struct Pipes {
    /// By resource handle.
    res: std::collections::HashMap<u32, Pipe>,
    /// By context id.
    streams: std::collections::HashMap<u32, Stream>,
}

/// The service a process pipe connects to.
const PROCESS_PIPE: &[u8] = b"pipe:GLProcessPipe";

/// The service a GL thread's stream connects to. The renderer knows no other than these two
/// (VirtioGpuPipe::CreateUnderlyingPipe), and aborts, which would take zeroemu and the
/// whole device with it, on any other name.
const GL_PIPE: &[u8] = b"pipe:opengles";

/// What the guest's GL library writes to a process pipe once it is connected
/// (VirtioGpuProcessPipe::TransferToHost).
const CONFIRMATION: i32 = 100;

/// The id a process pipe hands out that rcSetPuid ignores (render_control.cpp, kInvalidPUID).
const NO_PROCESS_ID: [u8; 8] = [0xff; 8];

/// VIRGL_FORMAT_R8_UNORM, which the guest's GL library makes its streams as.
const R8_UNORM: u32 = 64;

/// Copies between bytes [at, at + len) of guest pages and a buffer of zeroemu's, run by
/// run, as the renderer gathers and scatters a transfer: `each(run, offset in the
/// buffer, bytes)`. With raw copies, as the guest may be touching the same pages. False,
/// and nothing copied, if the bytes end past the pages.
fn each_run(iov: &[(*mut u8, usize)], at: usize, len: usize, mut each: impl FnMut(*mut u8, usize, usize)) -> bool {
    if at.checked_add(len).is_none_or(|end| end > iov.iter().map(|r| r.1).sum()) {
        return false;
    }
    let (mut start, mut done) = (0, 0);
    for &(base, n) in iov {
        if done == len {
            break;
        }
        if at + done < start + n {
            let off = at + done - start;
            let k = (n - off).min(len - done);
            each(unsafe { base.add(off) }, done, k);
            done += k;
        }
        start += n;
    }
    true
}

/// Bytes [at, at + out.len()) of guest pages, into `out`.
fn gather(iov: &[(*mut u8, usize)], at: usize, out: &mut [u8]) -> bool {
    let to = out.as_mut_ptr();
    each_run(iov, at, out.len(), |run, i, k| unsafe { std::ptr::copy_nonoverlapping(run, to.add(i), k) })
}

/// `data` into bytes [at, at + data.len()) of guest pages.
fn scatter(iov: &[(*mut u8, usize)], at: usize, data: &[u8]) -> bool {
    each_run(iov, at, data.len(), |run, i, k| unsafe { std::ptr::copy_nonoverlapping(data.as_ptr().add(i), run, k) })
}

impl Pipe {
    fn new(ctx: u32, args: &Resource3d, iov: &Iov) -> Pipe {
        let ctxs = if ctx != 0 { vec![ctx] } else { Vec::new() };
        Pipe { ctx, ctxs, alone: false, stock: args.format == R8_UNORM && args.height == 1, iov: iov.as_slice().into() }
    }
}

impl Pipes {
    /// Whether a transfer by `ctx` through `p` may run on the calling thread, one at a
    /// time on its context's pipe: on the pipe of the one context it is attached to, the
    /// caller's, which is connected, neither of them left alone.
    fn own(&self, p: &Pipe, ctx: u32) -> bool {
        !p.alone && p.ctx != 0 && p.ctx == ctx && self.streams.get(&p.ctx).is_some_and(|s| s.connected && !s.alone)
    }

    /// Records an attach of a pipe resource as the renderer makes it: onto the pipe of the
    /// context it was attached to last. One that leaves it attached to more than one
    /// context leaves it and them alone (see `Pipe::alone`), as does one of a resource
    /// already so. The resource's contexts, if that leaves a context alone that was not.
    fn attached(&mut self, handle: u32, ctx: u32) -> Option<Vec<u32>> {
        let p = self.res.get_mut(&handle)?;
        if !p.ctxs.contains(&ctx) {
            p.ctxs.push(ctx);
        }
        p.ctx = ctx;
        p.alone |= p.ctxs.len() > 1;
        if !p.alone {
            return None;
        }
        let mut new = false;
        for c in &p.ctxs {
            if let Some(s) = self.streams.get_mut(c) {
                new |= !s.alone;
                s.alone = true;
            }
        }
        new.then(|| p.ctxs.clone())
    }

    /// Records a detach from `ctx`. Of a resource not `alone`, it is the one context it is
    /// attached to, and the renderer drops its pipe (VirtioGpuResource::DetachFromContext).
    fn detached(&mut self, handle: u32, ctx: u32) {
        if let Some(p) = self.res.get_mut(&handle) {
            p.ctxs.retain(|&c| c != ctx);
            p.ctx = 0;
        }
    }

    /// What zeroemu has to do around a transfer through pipe resource `handle` (see
    /// `ProcessPipe`), on the pipe of the context it was attached to last: None if
    /// nothing, else whether the transfer is that pipe's connect.
    #[cfg(test)]
    fn handshake(&self, handle: u32, t: &Transfer, write: bool) -> Option<Handshake> {
        self.handshake_on(self.res.get(&handle)?, t, write)
    }

    /// `handshake`, of the pipe resource `p`.
    fn handshake_on(&self, p: &Pipe, t: &Transfer, write: bool) -> Option<Handshake> {
        // None for a resource detached, which has no pipe, or on the pipe of a context
        // already destroyed, or either left alone (see `Pipe::alone`).
        let s = self.streams.get(&p.ctx).filter(|s| !p.alone && !s.alone)?;
        // The renderer addresses its copy of a pipe by x alone (ReadFromPipeToLinear,
        // WriteToPipeFromLinear), but picks the guest's bytes it copies by the format's
        // layout and x and y (TransferWithIov, virgl_format_to_linear_base). They are
        // [x, x + w) of the guest's pages only for one row of a one-byte format at y = 0,
        // as the guest's GL library makes and moves its streams (VirtioGpuPipeStream: an R8
        // PIPE_BUFFER one row high, transfers at y = 0, z = 0, one row and one layer deep
        // of level 0). Any other is left alone, as zeroemu would read and write bytes the
        // renderer didn't.
        let plain = p.stock && t.bx.y == 0 && t.bx.z == 0 && t.bx.h == 1 && t.bx.d == 1 && t.level == 0;
        let (ctx, x, w) = (p.ctx, t.bx.x as usize, t.bx.w as usize);
        // Whatever the renderer would abort on is refused here, so that an app that speaks
        // the pipe's protocol wrong gets an error and the device goes on. Everything the
        // guest wrote is judged by a copy of zeroemu's, which the renderer is handed as the
        // transfer's iovec (see `Window`), as the guest's pages stay writable to its other
        // threads meanwhile.
        let copy = |max: usize| (plain && w <= max && x + w <= WINDOW_END).then(|| Window::copy(&p.iov, x, w)).flatten();
        if !s.connected {
            if !write {
                return Some(Handshake::Refuse("a read before the pipe was connected"));
            }
            // The connect is the service's name, NUL-terminated. A longer write names none,
            // whatever its bytes, nor does one zeroemu can't read: the guest's library
            // connects at 0 with nothing but the name (VirtioGpuPipeStream::connect).
            let window = copy(PROCESS_PIPE.len() + 1);
            return Some(match window.as_ref().and_then(|win| names_process(&win.0[x..])).zip(window) {
                Some((process, window)) => Handshake::Connect { ctx, process, window },
                None => Handshake::Refuse("a connect to a service it doesn't have"),
            });
        }
        if s.process == ProcessPipe::No {
            return None;
        }
        if write {
            let window = copy(WINDOW_END).filter(|win| !s.confirmed && win.0[x..].starts_with(&CONFIRMATION.to_le_bytes()));
            return Some(match window {
                Some(window) => Handshake::Confirm { ctx, window },
                None => Handshake::Refuse("a process pipe's write that is not its one confirmation"),
            });
        }
        if s.process == ProcessPipe::Done || w < NO_PROCESS_ID.len() {
            return Some(Handshake::Refuse("a process pipe's read that is not its one id"));
        }
        Some(Handshake::Id { ctx, iov: plain.then(|| p.iov.clone()), at: x })
    }

    /// Records a transfer `handshake` asked for, once it has succeeded, giving the guest
    /// -1 for a process pipe's id in the first 8 bytes of the read and leaving the rest.
    /// Err if an id couldn't be replaced.
    fn handshook(&mut self, h: Handshake) -> Result<(), Miss> {
        match h {
            Handshake::Connect { ctx, process, .. } => {
                if let Some(s) = self.streams.get_mut(&ctx) {
                    s.connected = true;
                    if process {
                        s.process = ProcessPipe::Connected;
                    }
                }
                Ok(())
            }
            Handshake::Confirm { ctx, .. } => {
                if let Some(s) = self.streams.get_mut(&ctx) {
                    s.confirmed = true;
                }
                Ok(())
            }
            Handshake::Id { ctx, iov, at } => {
                let replaced = iov.is_some_and(|iov| scatter(&iov, at, &NO_PROCESS_ID));
                if let Some(s) = self.streams.get_mut(&ctx) {
                    s.process = ProcessPipe::Done;
                }
                if replaced { Ok(()) } else { Err(Miss) }
            }
            // Never made, so nothing to record.
            Handshake::Refuse(_) => Ok(()),
        }
    }

    /// The iovec the renderer is handed for a transfer `handshake` asked for: zeroemu's copy
    /// of a connect or a confirmation, else none, when the renderer gathers from the
    /// resource's own pages.
    fn handed(h: Option<&Handshake>) -> Vec<Iovec> {
        match h {
            Some(Handshake::Connect { window, .. } | Handshake::Confirm { window, .. }) => window.iov(),
            _ => Vec::new(),
        }
    }
}

/// Whether a connect's bytes name the process pipe or a GL thread's, as the renderer
/// compares them: after at most one trailing NUL (VirtioGpuPipe::CreateUnderlyingPipe).
/// None if neither.
fn names_process(b: &[u8]) -> Option<bool> {
    match b.strip_suffix(b"\0").unwrap_or(b) {
        PROCESS_PIPE => Some(true),
        GL_PIPE => Some(false),
        _ => None,
    }
}

/// How far into a pipe's pages a first write may end and still be copied (see `Window`).
const WINDOW_END: usize = 4096;

/// A first write's bytes [x, x + w) of a pipe's pages, copied once, at the same offsets
/// of a buffer x + w long, which is the iovec the renderer is handed: it copies bytes
/// [start, start + length) of a transfer from the same offsets of the iovec, counted from
/// its first entry (TransferWithIov), where start is x for one row of R8 at y = 0
/// (virgl_format_to_linear_base), and an iovec that ends with them is enough. The first x
/// bytes are zeros it passes over, there so that each address it forms is in the buffer.
struct Window(Box<[u8]>);

impl Window {
    /// None if the bytes end past the pages.
    fn copy(iov: &[(*mut u8, usize)], x: usize, w: usize) -> Option<Window> {
        let mut bytes = vec![0u8; x + w].into_boxed_slice();
        gather(iov, x, &mut bytes[x..]).then_some(Window(bytes))
    }

    fn iov(&self) -> Vec<Iovec> {
        vec![Iovec { iov_base: self.0.as_ptr() as *mut c_void, iov_len: self.0.len() }]
    }
}

/// A transfer zeroemu takes part in, on the pipe of context `ctx`: its connect, which says
/// whether it is a process pipe, or a process pipe's confirmation, each with the copy of its
/// bytes the renderer is handed; a process pipe's id (`iov` None if not where zeroemu writes
/// it); or one the renderer would abort on, and why, which is not made.
enum Handshake {
    Connect { ctx: u32, process: bool, window: Window },
    Confirm { ctx: u32, window: Window },
    Id { ctx: u32, iov: Option<Arc<[(*mut u8, usize)]>>, at: usize },
    Refuse(&'static str),
}

/// An id the guest got as the renderer gave it.
#[derive(Debug, PartialEq)]
struct Miss;

struct FenceSlot {
    handler: Option<Arc<dyn Fn(Fence) + Send + Sync>>,
    pending: Vec<Fence>,
}

pub struct Gfxstream {
    api: Api,
    worker: Worker,
    /// The renderer is up. Calls made on the calling thread rather than the worker hold
    /// it shared, so that teardown, which takes it exclusively, waits for them.
    live: std::sync::RwLock<bool>,
    /// The renderer's user-data cookie: it holds a reference of its own, never given
    /// back, as the renderer's threads can outlive this (see Drop).
    fences: Arc<Mutex<FenceSlot>>,
    /// The last scanout read back for the window.
    frame: Mutex<Vec<u8>>,
    /// The renderer draws scanouts into the window itself, rather than zeroemu
    /// reading them back to show.
    direct: AtomicBool,
    /// The resource last shown.
    scanout: AtomicU32,
    /// Resources that are a context's pipe to its render thread: the guest's GLES
    /// stream (emulation EGL sends it over the pipe, not ASG). Their transfers touch
    /// no GL state and a read waits for the render thread's reply, so they run on the
    /// calling thread, not the worker every other context waits on.
    pipes: Mutex<Pipes>,
    /// One pipe transfer at a time per context: gfxstream's pipe state has no lock.
    pipe_ctx: Mutex<std::collections::HashMap<u32, Arc<Mutex<()>>>>,
    /// The renderer's resource and context maps have no lock of their own. Calls
    /// that insert or erase entries hold this exclusively, on the worker; pipe
    /// transfers and calls made on the calling thread, which only look entries up,
    /// share it.
    maps: MapsLock,
    /// The renderer's subwindow is (or was) up: teardown must remove it first.
    subwindow: AtomicBool,
    /// The screen Android is given, whatever the window's size.
    display: Display,
    // Kept mapped for the process lifetime. dlclose races the renderer's threads.
    _lib: *mut c_void,
}

unsafe impl Send for Gfxstream {}
unsafe impl Sync for Gfxstream {}

#[cfg(target_os = "macos")]
#[repr(C)]
struct WindowOps {
    is_ui: unsafe extern "C" fn() -> i32,
    run_on_ui: unsafe extern "C" fn(unsafe extern "C" fn(*mut c_void), *mut c_void, i32),
    paint: unsafe extern "C" fn(u32, u32) -> i32,
    is_folded: unsafe extern "C" fn() -> i32,
    get_folded: unsafe extern "C" fn(*mut i32, *mut i32, *mut i32, *mut i32),
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn window_is_ui() -> i32 {
    unsafe { libc::pthread_main_np() }
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn window_run_on_ui(f: unsafe extern "C" fn(*mut c_void), data: *mut c_void, wait: i32) {
    window::run_on_ui_thread(f, data, wait != 0);
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn window_paint(_display: u32, _color_buffer: u32) -> i32 {
    0
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn window_is_folded() -> i32 {
    0
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn window_get_folded(x: *mut i32, y: *mut i32, w: *mut i32, h: *mut i32) {
    if !x.is_null() {
        unsafe { *x = 0 };
    }
    if !y.is_null() {
        unsafe { *y = 0 };
    }
    if !w.is_null() {
        unsafe { *w = 0 };
    }
    if !h.is_null() {
        unsafe { *h = 0 };
    }
}

#[cfg(target_os = "macos")]
static WINDOW_OPS: WindowOps = WindowOps {
    is_ui: window_is_ui,
    run_on_ui: window_run_on_ui,
    paint: window_paint,
    is_folded: window_is_folded,
    get_folded: window_get_folded,
};

#[cfg(target_os = "macos")]
fn install_window_ops(lib: *mut c_void) {
    let name = CString::new("_ZN9gfxstream4host31set_gfxstream_window_operationsERK20gfxstream_window_ops").unwrap();
    let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
    if p.is_null() {
        eprintln!("zeroemu: set_gfxstream_window_operations missing");
        return;
    }
    let set: unsafe extern "C" fn(*const WindowOps) = unsafe { std::mem::transmute(p) };
    unsafe { set(&WINDOW_OPS) };
}

/// ZEROEMU_GPU_LOG, else the renderer's errors: when the window stays black, they
/// are the only clue.
fn log_max_from_env() -> u32 {
    match std::env::var("ZEROEMU_GPU_LOG").ok().as_deref() {
        None => DEBUG_ERROR,
        Some("0" | "S" | "silent") => 0,
        Some("1" | "E" | "error") => 1,
        Some("2" | "W" | "warn") => 2,
        Some("3" | "I" | "info") => 3,
        Some("4" | "D" | "debug" | "V") => 4,
        Some(_) => DEBUG_ERROR,
    }
}

extern "C" fn on_debug(_user: *mut c_void, dbg: *const CDebug) {
    if dbg.is_null() {
        return;
    }
    let d = unsafe { &*dbg };
    if d.debug_type == 0 || d.debug_type > LOG_MAX.load(Ordering::Relaxed) || d.message.is_null() {
        return;
    }
    let msg = unsafe { CStr::from_ptr(d.message) }.to_string_lossy();
    if d.debug_type == DEBUG_ERROR && !explicit_log() && EVERY_BOOT.iter().any(|m| msg.contains(m)) {
        return;
    }
    eprintln!("gfxstream: {msg}");
}

/// Errors the renderer reports at every boot that works, which say nothing wrong: the
/// guest's driver asking for capability sets this renderer doesn't have. They print only
/// when ZEROEMU_GPU_LOG asks for the renderer's log.
const EVERY_BOOT: &[&str] = &["Incorrect capability set specified"];

fn explicit_log() -> bool {
    static SET: OnceLock<bool> = OnceLock::new();
    *SET.get_or_init(|| std::env::var_os("ZEROEMU_GPU_LOG").is_some())
}

/// ZEROEMU_GPU_STATS=1: every five seconds, how many frames went to the window and
/// what showing them cost the composer: reading each back, or handing it to the
/// renderer to draw (`frame` is None). A frame's budget is 16 ms.
fn flush_stats(took: Duration, frame: Option<&[u8]>) {
    struct Window {
        since: Instant,
        frames: u32,
        black: u32,
        total: Duration,
        worst: Duration,
        /// WORKER_CALLS when it started.
        calls: u64,
    }
    static ON: OnceLock<bool> = OnceLock::new();
    static STATS: Mutex<Option<Window>> = Mutex::new(None);
    if !*ON.get_or_init(|| std::env::var_os("ZEROEMU_GPU_STATS").is_some()) {
        return;
    }
    let mut g = STATS.lock().unwrap_or_else(|p| p.into_inner());
    let w = g.get_or_insert_with(|| Window {
        since: Instant::now(),
        frames: 0,
        black: 0,
        total: Duration::ZERO,
        worst: Duration::ZERO,
        calls: WORKER_CALLS.load(Ordering::Relaxed),
    });
    w.frames += 1;
    // A sample is plenty, as a frame is either wholly black or it isn't. Alpha aside.
    if frame.is_some_and(|f| f.chunks_exact(4).step_by(1009).all(|p| p[..3] == [0, 0, 0] || p[1..] == [0, 0, 0])) {
        w.black += 1;
    }
    w.total += took;
    w.worst = w.worst.max(took);
    let elapsed = w.since.elapsed();
    if elapsed >= Duration::from_secs(5) {
        let calls = WORKER_CALLS.load(Ordering::Relaxed) - w.calls;
        eprintln!(
            "zeroemu: display {:.1} fps, {} black, {} avg {:.1} ms, worst {:.1} ms, window {}; virtio-gpu thread {:.0} calls/s; {}; {}",
            w.frames as f64 / elapsed.as_secs_f64(),
            w.black,
            if frame.is_some() { "readback" } else { "post" },
            w.total.as_secs_f64() * 1000.0 / w.frames as f64,
            w.worst.as_secs_f64() * 1000.0,
            if window::on_screen() { "on screen" } else { "covered" },
            calls as f64 / elapsed.as_secs_f64(),
            crate::kernel::wakeup_stats(elapsed),
            crate::kernel::gpu_stats().unwrap_or_default()
        );
        *g = None;
    }
}

extern "C" fn on_fence(user: *mut c_void, fence: *const CFence) {
    if user.is_null() || fence.is_null() {
        return;
    }
    let fences = unsafe { &*(user as *const Mutex<FenceSlot>) };
    let f = unsafe { &*fence };
    let fence = Fence { flags: f.flags, fence_id: f.fence_id, ctx_id: f.ctx_id, ring_idx: f.ring_idx };
    let handler = {
        let mut slot = fences.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(h) = slot.handler.clone() {
            h
        } else {
            slot.pending.push(fence);
            return;
        }
    };
    let _ = catch_unwind(AssertUnwindSafe(|| handler(fence)));
}

fn ck(r: i32) -> Result<(), i64> {
    if r == 0 { Ok(()) } else { Err(r.unsigned_abs() as i64) }
}

fn iov_buf(iov: &Iov) -> Vec<Iovec> {
    iov.iter().map(|&(p, n)| Iovec { iov_base: p as *mut c_void, iov_len: n }).collect()
}

fn c_box(b: &Box3) -> CBox {
    CBox { x: b.x, y: b.y, z: b.z, w: b.w, h: b.h, d: b.d }
}

pub fn open(display: Display) -> Result<Arc<dyn GpuBackend>, String> {
    // Before the window: a missing renderer is an error with no window to show.
    let path = backend_path()?;
    window::open(display)?;
    let lib = load_backend(&path)?;
    let api = load_api(lib)?;
    let gfx = Arc::new(Gfxstream {
        api,
        worker: Worker::spawn(),
        live: std::sync::RwLock::new(false),
        fences: Arc::new(Mutex::new(FenceSlot { handler: None, pending: Vec::new() })),
        frame: Mutex::new(Vec::new()),
        direct: AtomicBool::new(false),
        scanout: AtomicU32::new(0),
        pipes: Mutex::new(Pipes::default()),
        pipe_ctx: Mutex::new(std::collections::HashMap::new()),
        maps: MapsLock::default(),
        subwindow: AtomicBool::new(false),
        display,
        _lib: lib,
    });
    gfx.start()?;
    Ok(gfx)
}

impl Gfxstream {
    fn start(self: &Arc<Self>) -> Result<(), String> {
        LOG_MAX.store(log_max_from_env(), Ordering::Relaxed);
        // This build's internal shaders are `#version 300 es` when it thinks the
        // host is GLES, and desktop GL rejects those, so the window stays black.
        // The emulator's ANGLE libs (found by the dlopen hook) are a GLES 3 host.
        #[cfg(target_os = "macos")]
        if std::env::var_os("ANDROID_EGL_ON_EGL").is_none()
            && SEARCH_DIRS.get().is_some_and(|dirs| {
                dirs.iter().any(|d| d.join("libEGL.dylib").is_file() && d.join("libGLESv2.dylib").is_file())
            })
        {
            unsafe { std::env::set_var("ANDROID_EGL_ON_EGL", "1") };
        }
        // ANGLE's default here is its OpenGL backend, which shares one CGL
        // context across threads: guest draws then randomly miss frames. Its
        // Metal backend keeps each context to itself.
        #[cfg(target_os = "macos")]
        if std::env::var_os("ANGLE_DEFAULT_PLATFORM").is_none() {
            unsafe { std::env::set_var("ANGLE_DEFAULT_PLATFORM", "metal") };
        }
        // The guest's gralloc is minigbm, as in the Android Emulator's
        // virtio-gpu mode; ZEROEMU_GPU_FEATURES overrides ("Name:enabled,...").
        let features = std::ffi::CString::new(std::env::var("ZEROEMU_GPU_FEATURES").unwrap_or_else(|_| "Minigbm:enabled".into())).unwrap_or_default();
        let user = Arc::into_raw(self.fences.clone()) as usize as u64;
        let mut params = [
            Param { key: PARAM_USER_DATA, value: user },
            Param { key: PARAM_RENDERER_FLAGS, value: RENDERER_FLAGS },
            Param { key: PARAM_FENCE_CALLBACK, value: on_fence as *const () as usize as u64 },
            // The framebuffer's size, which is the display Android finds
            // (FrameBuffer::initialize): the device's screen, not the window's. The
            // window shows it scaled, as the Android Emulator does (attach_window).
            Param { key: PARAM_WIN0_WIDTH, value: self.display.width as u64 },
            Param { key: PARAM_WIN0_HEIGHT, value: self.display.height as u64 },
            Param { key: PARAM_DEBUG_CALLBACK, value: on_debug as *const () as usize as u64 },
            Param { key: PARAM_RENDERER_FEATURES, value: features.as_ptr() as usize as u64 },
        ];
        let r = self.worker.run(|| unsafe { (self.api.init)(params.as_mut_ptr(), params.len() as u64) });
        if r != 0 {
            return Err(format!("stream_renderer_init returned {r}"));
        }
        // SAFETY: init has filled the table in, and nothing else calls the renderer yet.
        #[cfg(target_os = "macos")]
        if !lookup(self._lib, "_ZN9gfxstream4host2gl7s_gles2E").is_ok_and(|t| unsafe { super::reattach::install(t) }) {
            eprintln!("zeroemu: this renderer isn't one zeroemu knows: a screenshot or recording of a video may show old frames");
        }
        *self.live.write().unwrap_or_else(|p| p.into_inner()) = true;
        #[cfg(target_os = "macos")]
        install_window_ops(self._lib);
        #[cfg(target_os = "macos")]
        self.attach_window();
        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl Gfxstream {
    /// Has the renderer draw each scanout straight into the window, as the Android
    /// Emulator does, instead of zeroemu reading it back. gfxstream's own
    /// setup_window entry point fixes the pixel ratio at 1, which showed a magnified
    /// corner on Retina screens; the method it ends in takes the real ratio.
    /// ZEROEMU_READBACK=1 keeps the old way.
    fn attach_window(self: &Arc<Self>) {
        let Some((get_fb, setup)) = self.api.subwindow else { return };
        if std::env::var_os("ZEROEMU_READBACK").is_some() {
            return;
        }
        let me = Arc::downgrade(self);
        let attach = move |win: *mut c_void, p: window::Placement| {
            // The UI thread. The rectangle is the view's from its top left, in points;
            // the frame fills it, at p.dpr pixels per point. Not once the renderer is
            // going away.
            let Some(g) = me.upgrade() else { return };
            let fb = unsafe { get_fb() };
            if !fb.is_null() {
                g.subwindow.store(true, Ordering::Release);
            }
            // The frame size given here is the rectangle's, not the display's: the
            // renderer stretches the display's frame over that many points at p.dpr,
            // which scales the device's screen into the window as the Android Emulator
            // does. The display's own size there is the emulator's zoom, which shows
            // a magnified corner. A turned panel fills the rectangle turned: the
            // rectangle is the turned shape, as the renderer stretches the turned
            // frame over the whole viewport (texture_draw.cpp).
            let up = !fb.is_null() && unsafe { setup(fb, win, p.x, p.y, p.w, p.h, p.w, p.h, p.dpr, p.z_rotation(), false, false) };
            g.direct.store(up, Ordering::Release);
            window::set_drawing(up);
            if !up {
                eprintln!("zeroemu: the renderer can't draw into the window ({p:?}); reading frames back");
            }
        };
        let me = Arc::downgrade(self);
        let source = move || {
            let g = me.upgrade()?;
            g.read_frame(g.scanout.load(Ordering::Acquire))
        };
        window::attach_renderer(Box::new(attach), Box::new(source));
    }
}

impl Drop for Gfxstream {
    fn drop(&mut self) {
        let live = {
            let mut g = self.live.write().unwrap_or_else(|p| p.into_inner());
            let was = *g;
            *g = false;
            was
        };
        // Once it has drawn into the window, the renderer can't be torn down: its
        // teardown destroys the post worker that posts queued on the UI thread still
        // point at, and removes the subwindow off the UI thread. This only happens as
        // zeroemu exits, which frees everything anyway.
        if live && !self.subwindow.load(Ordering::Acquire) {
            self.exclusive(|| unsafe { (self.api.teardown)() });
        }
    }
}

impl GpuBackend for Gfxstream {
    fn display(&self) -> Display {
        self.display
    }

    fn capset_info(&self, id: u32) -> Option<(u32, u32)> {
        let mut ver = 0u32;
        let mut size = 0u32;
        self.worker.run(|| unsafe { (self.api.get_cap_set)(id, &mut ver, &mut size) });
        if size == 0 { None } else { Some((ver, size)) }
    }

    fn capset(&self, id: u32, version: u32) -> Vec<u8> {
        let Some((_, size)) = self.capset_info(id) else { return Vec::new() };
        let mut buf = vec![0u8; size as usize];
        self.worker.run(|| unsafe { (self.api.fill_caps)(id, version, buf.as_mut_ptr() as *mut c_void) });
        buf
    }

    fn context_create(&self, ctx_id: u32, name: &str, context_init: u32) -> Result<(), i64> {
        let c = CString::new(name).map_err(|_| 22i64)?;
        ck(self.exclusive(|| unsafe { (self.api.context_create)(ctx_id, c.as_bytes().len() as u32, c.as_ptr(), context_init) }))?;
        self.pipes.lock().unwrap_or_else(|p| p.into_inner()).streams.insert(ctx_id, Stream::default());
        Ok(())
    }

    fn context_destroy(&self, ctx_id: u32) {
        self.exclusive(|| unsafe { (self.api.context_destroy)(ctx_id) });
        self.pipes.lock().unwrap_or_else(|p| p.into_inner()).streams.remove(&ctx_id);
        self.pipe_ctx.lock().unwrap_or_else(|p| p.into_inner()).remove(&ctx_id);
    }

    fn submit(&self, ctx_id: u32, cmds: &[u8], in_fences: &[u64]) -> Result<(), i64> {
        let mut cmd = CCommand {
            ctx_id,
            cmd_size: cmds.len() as u32,
            cmd: cmds.as_ptr() as *mut u8,
            num_in_fences: in_fences.len() as u32,
            in_fences: if in_fences.is_empty() { std::ptr::null() } else { in_fences.as_ptr() },
        };
        if only_queues_a_wait(cmds) {
            return self.on_caller(|| unsafe { (self.api.submit_cmd)(&mut cmd) });
        }
        ck(self.worker.run(|| unsafe { (self.api.submit_cmd)(&mut cmd) }))
    }

    /// On the calling thread: stream_renderer_create_fence only queues the fence on its
    /// ring's timeline (VirtioGpuTimelines::enqueueFence, under the timelines' own
    /// mutex), behind whatever this thread queued there before. When nothing is pending
    /// it signals at once, on this thread; on_fence takes no lock a caller holds.
    fn create_fence(&self, fence: Fence) -> Result<(), i64> {
        let c = CFence { flags: fence.flags, fence_id: fence.fence_id, ctx_id: fence.ctx_id, ring_idx: fence.ring_idx };
        self.on_caller(|| unsafe { (self.api.create_fence)(&c) })
    }

    fn resource_create(&self, args: &Resource3d, iov: Iov, ctx_id: u32) -> Result<(), i64> {
        let c = CResCreate {
            handle: args.handle,
            target: args.target,
            format: args.format,
            bind: args.bind,
            width: args.width,
            height: args.height,
            depth: args.depth,
            array_size: args.array_size,
            last_level: args.last_level,
            nr_samples: args.nr_samples,
            flags: args.flags,
        };
        let buf = iov_buf(&iov);
        let ptr = if buf.is_empty() { std::ptr::null() } else { buf.as_ptr() };
        // One trip to the worker for both.
        ck(self.exclusive(|| unsafe {
            let r = (self.api.resource_create)(&c, ptr, buf.len() as u32);
            if r == 0 && ctx_id != 0 {
                (self.api.ctx_attach)(ctx_id as i32, args.handle as i32);
            }
            r
        }))?;
        // As the renderer tells them apart (GetResourceType).
        const PIPE_BUFFER: u32 = 0;
        const VIRGL_BIND_CUSTOM: u32 = 1 << 17;
        if args.target == PIPE_BUFFER && args.bind == VIRGL_BIND_CUSTOM {
            self.pipes.lock().unwrap_or_else(|p| p.into_inner()).res.insert(args.handle, Pipe::new(ctx_id, args, &iov));
        }
        Ok(())
    }

    fn resource_create_blob(&self, ctx_id: u32, handle: u32, blob: &Blob, iov: Iov, cmd: &[u8]) -> Result<(), i64> {
        let c = CBlob { blob_mem: blob.blob_mem, blob_flags: blob.blob_flags, blob_id: blob.blob_id, size: blob.size };
        let buf = iov_buf(&iov);
        let ptr = if buf.is_empty() { std::ptr::null() } else { buf.as_ptr() };
        let mut command = CCommand { ctx_id, cmd_size: cmd.len() as u32, cmd: cmd.as_ptr() as *mut u8, num_in_fences: 0, in_fences: std::ptr::null() };
        // One trip to the worker for all four.
        ck(self.exclusive(|| unsafe {
            if !cmd.is_empty() {
                let r = (self.api.submit_cmd)(&mut command);
                if r != 0 {
                    return r;
                }
            }
            let r = (self.api.create_blob)(ctx_id, handle, &c, ptr, buf.len() as u32, std::ptr::null());
            if r != 0 {
                return r;
            }
            // This build's create_blob wrapper ignores the iov, so a guest blob is
            // attached again explicitly.
            if !buf.is_empty() {
                let r = (self.api.attach_iov)(handle as i32, ptr, buf.len() as i32);
                if r != 0 {
                    (self.api.resource_unref)(handle);
                    return r;
                }
            }
            if ctx_id != 0 {
                (self.api.ctx_attach)(ctx_id as i32, handle as i32);
            }
            0
        }))
    }

    fn resource_unref(&self, handle: u32, unmap: bool, detach: bool) {
        self.pipes.lock().unwrap_or_else(|p| p.into_inner()).res.remove(&handle);
        self.exclusive(|| unsafe {
            if unmap {
                (self.api.resource_unmap)(handle);
            }
            if detach {
                (self.api.detach_iov)(handle as i32);
            }
            (self.api.resource_unref)(handle)
        });
    }

    fn attach_iov(&self, handle: u32, iov: Iov) -> Result<(), i64> {
        let buf = iov_buf(&iov);
        let ptr = if buf.is_empty() { std::ptr::null() } else { buf.as_ptr() };
        ck(self.for_resource(handle, || unsafe { (self.api.attach_iov)(handle as i32, ptr, buf.len() as i32) }))
    }

    fn detach_iov(&self, handle: u32) {
        self.for_resource(handle, || unsafe { (self.api.detach_iov)(handle as i32) });
    }

    fn ctx_attach_resource(&self, ctx_id: u32, handle: u32) {
        // Recorded in the same call, which no pipe transfer runs beside, so that none
        // sees the renderer's pipe and this one differ.
        self.for_resource(handle, || {
            unsafe { (self.api.ctx_attach)(ctx_id as i32, handle as i32) };
            if let Some(ctxs) = self.pipes.lock().unwrap_or_else(|p| p.into_inner()).attached(handle, ctx_id) {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("zeroemu: pipe resource {handle} is attached to contexts {ctxs:?} at once, so which one's pipe it transfers through is not certain: zeroemu leaves it and them out of the process-pipe handshake, and runs their pipe transfers one at a time, until they go; what those contexts make in the renderer is not freed when they go"));
            }
        });
    }

    fn ctx_detach_resource(&self, ctx_id: u32, handle: u32) {
        self.for_resource(handle, || {
            unsafe { (self.api.ctx_detach)(ctx_id as i32, handle as i32) };
            self.pipes.lock().unwrap_or_else(|p| p.into_inner()).detached(handle, ctx_id);
        });
    }

    fn transfer_write(&self, handle: u32, t: &Transfer) -> Result<(), i64> {
        self.xfer(self.api.transfer_write, handle, t, true)
    }

    fn transfer_read(&self, handle: u32, t: &Transfer) -> Result<(), i64> {
        self.xfer(self.api.transfer_read, handle, t, false)
    }

    fn resource_info(&self, handle: u32) -> Option<ResourceInfo> {
        let mut info = CInfo {
            handle: 0,
            virgl_format: 0,
            width: 0,
            height: 0,
            depth: 0,
            flags: 0,
            tex_id: 0,
            stride: 0,
            drm_fourcc: 0,
        };
        let r = self.worker.run(|| unsafe { (self.api.get_info)(handle as i32, &mut info) });
        if r != 0 {
            return None;
        }
        Some(ResourceInfo {
            virgl_format: info.virgl_format,
            width: info.width,
            height: info.height,
            depth: info.depth,
            flags: info.flags,
            stride: info.stride,
            drm_fourcc: info.drm_fourcc as u32,
        })
    }

    fn resource_map(&self, handle: u32) -> Result<(*mut u8, u64), i64> {
        let mut ptr = std::ptr::null_mut();
        let mut size = 0u64;
        ck(self.for_resource(handle, || unsafe { (self.api.resource_map)(handle, &mut ptr, &mut size) }))?;
        Ok((ptr as *mut u8, size))
    }

    fn resource_unmap(&self, handle: u32) {
        self.for_resource(handle, || unsafe { (self.api.resource_unmap)(handle) });
    }

    fn map_info(&self, handle: u32) -> Option<u32> {
        let mut info = 0u32;
        let r = self.worker.run(|| unsafe { (self.api.map_info)(handle, &mut info) });
        if r == 0 { Some(info) } else { None }
    }

    /// Shows a scanout: the renderer draws it into the window, or, when it can't,
    /// it's read back into host memory for the window to draw on the UI thread.
    fn flush(&self, handle: u32) {
        if self.direct.load(Ordering::Acquire) {
            // The renderer posts it to the window from the UI thread, and finishes the
            // flush's task on its global timeline when it has: the composer's present
            // fence then signals when the frame is up.
            self.scanout.store(handle, Ordering::Release);
            let _span = crate::kernel::trace::span("gpu flush (post)");
            let started = Instant::now();
            let size = self.worker.run(|| unsafe {
                let mut info = CInfo { handle: 0, virgl_format: 0, width: 0, height: 0, depth: 0, flags: 0, tex_id: 0, stride: 0, drm_fourcc: 0 };
                let size = ((self.api.get_info)(handle as i32, &mut info) == 0).then_some((info.width, info.height));
                (self.api.flush)(handle);
                size
            });
            if let Some((w, h)) = size {
                window::set_shown_size(w, h);
            }
            flush_stats(started.elapsed(), None);
            return;
        }
        let mut buf = self.frame.lock().unwrap_or_else(|p| p.into_inner());
        let started = Instant::now();
        if let Some((w, h, fourcc)) = self.read_frame_into(handle, &mut buf) {
            window::present(w, h, w * 4, fourcc, &buf);
        }
        flush_stats(started.elapsed(), Some(&buf));
    }

    fn read_pixels(&self, handle: u32) -> Option<(u32, u32, Vec<u8>)> {
        if self.pipes.lock().unwrap_or_else(|p| p.into_inner()).res.contains_key(&handle) {
            return None;
        }
        let info = self.resource_info(handle)?;
        let (w, h) = (info.width, info.height);
        if w == 0 || h == 0 || w > 8192 || h > 8192 {
            return None;
        }
        let mut buf = vec![0u8; w as usize * h as usize * 4];
        let iov = Iovec { iov_base: buf.as_mut_ptr() as *mut c_void, iov_len: buf.len() };
        let b = CBox { x: 0, y: 0, z: 0, w, h, d: 1 };
        (self.worker.run(|| unsafe { (self.api.transfer_read)(handle, 0, 0, w * 4, 0, &b, 0, &iov, 1) }) == 0).then_some((w, h, buf))
    }

    fn set_fence_handler(&self, handler: Arc<dyn Fn(Fence) + Send + Sync>) {
        let pending = {
            let mut slot = self.fences.lock().unwrap_or_else(|p| p.into_inner());
            slot.handler = Some(handler.clone());
            std::mem::take(&mut slot.pending)
        };
        for f in pending {
            let _ = catch_unwind(AssertUnwindSafe(|| handler(f)));
        }
    }
}

impl Gfxstream {
    /// A scanout's pixels: width, height, DRM fourcc and rows. A buffer only the GPU
    /// touches has no guest pages until it's mapped or transferred (drm's
    /// Resource::guest_pages), so the renderer has no copy of it for a transfer to read
    /// from (VirtioGpuResource::AttachIov sizes that copy): its color buffer is read
    /// instead, as the transfer itself would read it.
    fn read_frame(&self, handle: u32) -> Option<(u32, u32, u32, Vec<u8>)> {
        let mut px = Vec::new();
        let (w, h, fourcc) = self.read_frame_into(handle, &mut px)?;
        Some((w, h, fourcc, px))
    }

    /// `read_frame` into a buffer kept from frame to frame: width, height and fourcc.
    fn read_frame_into(&self, handle: u32, px: &mut Vec<u8>) -> Option<(u32, u32, u32)> {
        const GL_RGBA: u32 = 0x1908;
        const GL_UNSIGNED_BYTE: u32 = 0x1401;
        const DRM_FORMAT_ABGR8888: u32 = 0x3432_4241; // R, G, B, A bytes
        if self.pipes.lock().unwrap_or_else(|p| p.into_inner()).res.contains_key(&handle) {
            return None; // a pipe, not a picture
        }
        let info = self.resource_info(handle)?;
        let (w, h) = (info.width, info.height);
        if w == 0 || h == 0 || w > 8192 || h > 8192 {
            return None;
        }
        px.resize(w as usize * h as usize * 4, 0);
        let (ptr, len) = (px.as_mut_ptr() as *mut c_void, px.len() as u64);
        if let (Some(read), Some((get_fb, _))) = (self.api.read_color_buffer, self.api.subwindow) {
            let ok = self.worker.run(|| unsafe {
                let fb = get_fb();
                if !fb.is_null() {
                    read(fb, handle, 0, 0, w as i32, h as i32, GL_RGBA, GL_UNSIGNED_BYTE, ptr, len);
                }
                !fb.is_null()
            });
            if ok {
                return Some((w, h, DRM_FORMAT_ABGR8888));
            }
        }
        let iov = Iovec { iov_base: ptr, iov_len: len as usize };
        let b = CBox { x: 0, y: 0, z: 0, w, h, d: 1 };
        (self.worker.run(|| unsafe { (self.api.transfer_read)(handle, 0, 0, w * 4, 0, &b, 0, &iov, 1) }) == 0).then_some((w, h, info.drm_fourcc))
    }

    fn xfer(&self, f: FnXfer, handle: u32, t: &Transfer, write: bool) -> Result<(), i64> {
        // An empty iov: the renderer uses the iovec attached to the resource.
        let b = c_box(&t.bx);
        let call = |iov: &[Iovec]| unsafe {
            let ptr = if iov.is_empty() { std::ptr::null() } else { iov.as_ptr() };
            f(handle, t.ctx_id, t.level, t.stride, t.layer_stride, &b, t.offset, ptr, iov.len() as i32)
        };
        let found = {
            let pipes = self.pipes.lock().unwrap_or_else(|p| p.into_inner());
            pipes.res.get(&handle).map(|p| (pipes.own(p, t.ctx_id), p.ctx))
        };
        let Some((own, ctx)) = found else {
            #[cfg(target_os = "macos")]
            return ck(self.worker.run(|| super::reattach::uploading(|| call(&[]))));
            #[cfg(not(target_os = "macos"))]
            return ck(self.worker.run(|| call(&[])));
        };
        let run = || {
            let h = {
                let pipes = self.pipes.lock().unwrap_or_else(|p| p.into_inner());
                pipes.res.get(&handle).and_then(|p| pipes.handshake_on(p, t, write))
            };
            self.pipe_transfer(h, call)
        };
        if serial() {
            return ck(self.worker.run(run));
        }
        // Connected, and on the pipe of the one context it has been attached to: on the
        // calling thread, one transfer at a time on that pipe. Looked at again once that
        // holds, as an attach may have moved it meanwhile, under the same lock as what
        // zeroemu does around it. The first look can't be that one: the pipe's lock can
        // wait for a whole frame's reply, and the record would have to be held across it.
        if own {
            let one = self.pipe_ctx.lock().unwrap_or_else(|p| p.into_inner()).entry(ctx).or_default().clone();
            let _one = one.lock().unwrap_or_else(|p| p.into_inner());
            let _shared = self.maps.read();
            let pipes = self.pipes.lock().unwrap_or_else(|p| p.into_inner());
            let still = pipes.res.get(&handle).filter(|p| pipes.own(p, t.ctx_id) && p.ctx == ctx).map(|p| pipes.handshake_on(p, t, write));
            drop(pipes);
            if let Some(h) = still {
                return ck(self.pipe_transfer(h, call));
            }
        }
        // The first write on a context's pipe is the guest's connect, which makes the
        // renderer create its render channel. And a resource or context left alone (see
        // `Pipe::alone`), or a transfer from another context, may reach a pipe another
        // transfer is on. With nothing else running, reads and writes alike: on the
        // worker, where every other call runs that isn't on the calling thread, holding
        // the maps' lock for writing, which every call on the calling thread holds for
        // reading (above, and `on_caller`).
        ck(self.exclusive(run))
    }

    /// A pipe transfer, with zeroemu's part of a process pipe's handshake (see
    /// `ProcessPipe`), `h` from `Pipes::handshake`: run where no other transfer on the pipe
    /// runs, so that what it reads of the pipe is what the transfer itself sees, and the
    /// guest's bytes of a connect are those zeroemu read (see `Window`).
    fn pipe_transfer(&self, h: Option<Handshake>, call: impl FnOnce(&[Iovec]) -> i32) -> i32 {
        if let Some(Handshake::Refuse(why)) = h {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("zeroemu: refused an app's transfer that the renderer would abort on: {why} (said once)"));
            return -22; // EINVAL
        }
        let r = call(&Pipes::handed(h.as_ref()));
        if r != 0 {
            return r;
        }
        let Some(h) = h else { return r };
        match self.pipes.lock().unwrap_or_else(|p| p.into_inner()).handshook(h) {
            Ok(()) => {}
            Err(Miss) => {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("zeroemu: a process pipe's id could not be replaced with -1: what its process makes in the renderer is not freed when it goes"));
            }
        }
        r
    }

    /// A call that needs no GL context and changes none of the renderer's maps: on the
    /// calling thread, while the renderer is up. It shares the maps as a pipe transfer
    /// does, as the renderer may look the context up in them.
    fn on_caller(&self, f: impl FnOnce() -> i32) -> Result<(), i64> {
        if serial() {
            return ck(self.worker.run(f));
        }
        let live = self.live.read().unwrap_or_else(|p| p.into_inner());
        if !*live {
            return Err(19); // ENODEV
        }
        let _shared = self.maps.read();
        ck(f())
    }

    /// A call about one resource that changes no map: on the worker, and with no
    /// pipe transfer running if the resource is a pipe.
    fn for_resource<R>(&self, handle: u32, f: impl FnOnce() -> R) -> R {
        if self.pipes.lock().unwrap_or_else(|p| p.into_inner()).res.contains_key(&handle) {
            self.exclusive(f)
        } else {
            self.worker.run(f)
        }
    }

    /// Runs a call that inserts or erases entries in the renderer's maps: on the
    /// worker, with no pipe transfer looking at them.
    fn exclusive<R>(&self, f: impl FnOnce() -> R) -> R {
        self.worker.run(|| {
            let _only = self.maps.write();
            f()
        })
    }
}

/// The lock on the renderer's maps. Unlike std's RwLock, a reader doesn't queue behind a
/// writer that is only waiting for the readers to finish. A pipe read waits for its
/// render thread to reply, which for the sync object HWUI makes each frame means the
/// whole frame decoded, and a resource create queued behind one would otherwise stop
/// every GL thread in the system, SurfaceFlinger's included, until it is through. A
/// writer that has waited PATIENCE does make new readers wait, so a steady stream of
/// transfers can't keep it out for long.
#[derive(Default)]
struct MapsLock {
    st: Mutex<MapsState>,
    cv: Condvar,
}

#[derive(Default)]
struct MapsState {
    readers: u32,
    writer: bool,
    /// Since when a writer has waited for the readers to finish.
    waiting: Option<Instant>,
}

const PATIENCE: Duration = Duration::from_millis(4);

struct MapsRead<'a>(&'a MapsLock);
struct MapsWrite<'a>(&'a MapsLock);

impl MapsLock {
    fn state(&self) -> MutexGuard<'_, MapsState> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn read(&self) -> MapsRead<'_> {
        let mut st = self.state();
        while st.writer || st.waiting.is_some_and(|t| t.elapsed() >= PATIENCE) {
            st = self.cv.wait(st).unwrap_or_else(|p| p.into_inner());
        }
        st.readers += 1;
        MapsRead(self)
    }

    fn write(&self) -> MapsWrite<'_> {
        let mut st = self.state();
        let since = Instant::now();
        while st.writer || st.readers > 0 {
            st.waiting.get_or_insert(since);
            st = self.cv.wait(st).unwrap_or_else(|p| p.into_inner());
        }
        st.waiting = None;
        st.writer = true;
        MapsWrite(self)
    }
}

impl Drop for MapsRead<'_> {
    fn drop(&mut self) {
        let mut st = self.0.state();
        st.readers -= 1;
        if st.readers == 0 && st.waiting.is_some() {
            self.0.cv.notify_all();
        }
    }
}

impl Drop for MapsWrite<'_> {
    fn drop(&mut self) {
        self.0.state().writer = false;
        self.0.cv.notify_all();
    }
}

/// ZEROEMU_GPU_SERIAL=1: every call on the worker, as before calls ran elsewhere.
fn serial() -> bool {
    static SERIAL: OnceLock<bool> = OnceLock::new();
    *SERIAL.get_or_init(|| std::env::var_os("ZEROEMU_GPU_SERIAL").is_some())
}

/// Commands whose handling only queues work elsewhere, so they run on the calling
/// thread rather than wait their turn on the worker. In this renderer
/// (VirtioGpuFrontend::processCommand, checked in the 37.1.11 library), the sync
/// commands queue a task on the context's ring (VirtioGpuTimelines::enqueueTask, under
/// the timelines' own mutex) and hand the wait for the guest's sync object to the sync
/// thread (FrameBuffer::asyncWaitForGpu*WithCb, which looks the object up under a lock
/// of its own); none makes a GL context current or changes the frontend's maps of
/// contexts and resources. The rest stay on the worker: CONTEXT_CREATE starts a render
/// thread, which takes on its creator's priority; pings, RESOURCE_CREATE_3D and
/// ACQUIRE_SYNC read or change per-context state that has no lock.
/// The opcodes are gfxstream's VirtioGpuGfxstreamProtocol.h.
fn only_queues_a_wait(cmds: &[u8]) -> bool {
    const CREATE_EXPORT_SYNC: u32 = 0x9000;
    const CREATE_EXPORT_SYNC_VK: u32 = 0xa000;
    const CREATE_IMPORT_SYNC_VK: u32 = 0xa001;
    const CREATE_QSRI_EXPORT_VK: u32 = 0xa002;
    const PLACEHOLDER_COMMAND_VK: u32 = 0xf002;
    let Some(op) = cmds.get(..4) else { return false };
    matches!(
        u32::from_le_bytes(op.try_into().unwrap()),
        CREATE_EXPORT_SYNC | CREATE_EXPORT_SYNC_VK | CREATE_IMPORT_SYNC_VK | CREATE_QSRI_EXPORT_VK | PLACEHOLDER_COMMAND_VK
    )
}

/// The renderer library: ZEROEMU_GFXSTREAM, else the SDK's Android Emulator's.
fn backend_path() -> Result<std::path::PathBuf, String> {
    crate::sdk::require_renderer().map(|r| r.path).map_err(|p| p.to_string())
}

fn cast_sym<T>(p: *mut c_void, name: &str) -> Result<T, String> {
    if p.is_null() {
        return Err(format!("gfxstream: missing {name}"));
    }
    assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
    Ok(unsafe { std::mem::transmute_copy(&p) })
}

fn load_api(lib: *mut c_void) -> Result<Api, String> {
    Ok(Api {
        init: lookup(lib, "stream_renderer_init")?,
        get_cap_set: lookup(lib, "stream_renderer_get_cap_set")?,
        fill_caps: lookup(lib, "stream_renderer_fill_caps")?,
        context_create: lookup(lib, "stream_renderer_context_create")?,
        context_destroy: lookup(lib, "stream_renderer_context_destroy")?,
        submit_cmd: lookup(lib, "stream_renderer_submit_cmd")?,
        create_fence: lookup(lib, "stream_renderer_create_fence")?,
        resource_create: lookup(lib, "stream_renderer_resource_create")?,
        resource_unref: lookup(lib, "stream_renderer_resource_unref")?,
        attach_iov: lookup(lib, "stream_renderer_resource_attach_iov")?,
        detach_iov: lookup(lib, "stream_renderer_resource_detach_iov")?,
        ctx_attach: lookup(lib, "stream_renderer_ctx_attach_resource")?,
        ctx_detach: lookup(lib, "stream_renderer_ctx_detach_resource")?,
        transfer_read: lookup(lib, "stream_renderer_transfer_read_iov")?,
        transfer_write: lookup(lib, "stream_renderer_transfer_write_iov")?,
        get_info: lookup(lib, "stream_renderer_resource_get_info")?,
        flush: lookup(lib, "stream_renderer_flush")?,
        create_blob: lookup(lib, "stream_renderer_create_blob")?,
        resource_map: lookup(lib, "stream_renderer_resource_map")?,
        resource_unmap: lookup(lib, "stream_renderer_resource_unmap")?,
        map_info: lookup(lib, "stream_renderer_resource_map_info")?,
        subwindow: lookup(lib, "_ZN9gfxstream4host11FrameBuffer5getFBEv")
            .and_then(|get| Ok((get, lookup(lib, "_ZN9gfxstream4host11FrameBuffer14setupSubWindowEPviiiiiiffbb")?)))
            .ok(),
        read_color_buffer: lookup(lib, "_ZN9gfxstream4host11FrameBuffer25readColorBufferDeprecatedEjiiiijjPvy").ok(),
        teardown: lookup(lib, "stream_renderer_teardown")?,
    })
}

#[cfg(unix)]
fn lookup<T>(lib: *mut c_void, name: &str) -> Result<T, String> {
    let c = CString::new(name).unwrap();
    let p = unsafe { libc::dlsym(lib, c.as_ptr()) };
    cast_sym(p, name)
}

#[cfg(unix)]
fn load_backend(path: &std::path::Path) -> Result<*mut c_void, String> {
    let dir = path.parent().ok_or_else(|| format!("gfxstream: {} has no directory", path.display()))?;
    #[cfg(target_os = "macos")]
    install_library_search(dir);
    // Absolute dlopen does not search @rpath. A library already in the process
    // satisfies a later @rpath/libX.dylib dependency, so walk the dlerror chain
    // and preload each missing sibling before retrying.
    let mut stack = vec![path.to_path_buf()];
    let mut seen = Vec::new();
    let mut opened = Vec::new();
    let mut spins = 0;
    while let Some(cur) = stack.last().cloned() {
        spins += 1;
        if spins > 64 {
            return Err("gfxstream: dependency cycle while loading".into());
        }
        match dlopen_abs(&cur) {
            Ok(h) => {
                opened.push(h);
                stack.pop();
            }
            Err(msg) => {
                let Some(name) = missing_rpath(&msg) else {
                    return Err(format!("dlopen {}: {msg}", cur.display()));
                };
                let dep = dir.join(&name);
                if seen.iter().any(|p: &std::path::PathBuf| p == &dep) || !dep.exists() {
                    return Err(format!("dlopen {}: {msg}", cur.display()));
                }
                seen.push(dep.clone());
                stack.push(dep);
            }
        }
    }
    #[cfg(target_os = "macos")]
    rebind_imported_dlopen();
    opened.last().copied().ok_or_else(|| "gfxstream: dlopen produced no handle".into())
}

#[cfg(unix)]
fn dlopen_abs(path: &std::path::Path) -> Result<*mut c_void, String> {
    let c = CString::new(path.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    if h.is_null() {
        let err = unsafe { CStr::from_ptr(libc::dlerror()) }.to_string_lossy().into_owned();
        Err(err)
    } else {
        Ok(h)
    }
}

#[cfg(unix)]
fn missing_rpath(msg: &str) -> Option<String> {
    let rest = msg.split("@rpath/").nth(1)?;
    let name = rest.split_whitespace().next().unwrap_or("").trim_matches(|c| c == '\'' || c == '"');
    if name.is_empty() { None } else { Some(name.to_string()) }
}

#[cfg(windows)]
fn lookup<T>(lib: *mut c_void, name: &str) -> Result<T, String> {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    let c = CString::new(name).unwrap();
    let fp = unsafe { GetProcAddress(lib, c.as_ptr() as *const u8) };
    let p = fp.map(|f| f as usize as *mut c_void).unwrap_or(std::ptr::null_mut());
    cast_sym(p, name)
}

#[cfg(windows)]
fn load_backend(path: &std::path::Path) -> Result<*mut c_void, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::LibraryLoader::{LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let h = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
    if h.is_null() {
        Err(format!("LoadLibraryExW {}: error {}", path.display(), unsafe { GetLastError() }))
    } else {
        Ok(h)
    }
}

// gfxstream dlopens libshadertranslator.dylib, libEGL.dylib and libGLESv2.dylib
// by bare filename. dyld does not search DYLD_LIBRARY_PATH for an ad-hoc signed
// executable, so redirect those names into the emulator's lib64 (and its
// gles_angle/ and vulkan/ subdirectories) before the real dlopen.
#[cfg(target_os = "macos")]
fn install_library_search(dir: &std::path::Path) {
    let mut dirs = vec![dir.to_path_buf()];
    for sub in ["gles_angle", "vulkan"] {
        let p = dir.join(sub);
        if p.is_dir() {
            dirs.push(p);
        }
    }
    if std::env::var_os("VK_ICD_FILENAMES").is_none() {
        let icd = dir.join("vulkan/MoltenVK_icd.json");
        if icd.is_file() {
            unsafe { std::env::set_var("VK_ICD_FILENAMES", &icd) };
        }
    }
    let _ = SEARCH_DIRS.set(dirs);
    if REAL_DLOPEN.load(Ordering::Relaxed).is_null() {
        let name = CString::new("dlopen").unwrap();
        REAL_DLOPEN.store(unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) }, Ordering::Relaxed);
    }
}

#[cfg(target_os = "macos")]
static SEARCH_DIRS: std::sync::OnceLock<Vec<std::path::PathBuf>> = std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
static REAL_DLOPEN: std::sync::atomic::AtomicPtr<c_void> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

// dyld ignores __interpose in the main executable, so rewrite each loaded
// image's imported _dlopen slot. stream_renderer_init then resolves
// libshadertranslator / libEGL / libGLESv2 from the emulator tree.
#[cfg(target_os = "macos")]
fn rebind_imported_dlopen() {
    unsafe {
        let n = _dyld_image_count();
        for i in 1..n {
            rebind_image(_dyld_get_image_header(i), _dyld_get_image_vmaddr_slide(i));
        }
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn hooked_dlopen(path: *const libc::c_char, mode: libc::c_int) -> *mut c_void {
    let real = real_dlopen();
    if !path.is_null() {
        let raw = unsafe { CStr::from_ptr(path) }.to_bytes();
        let bare = raw.strip_prefix(b"./").unwrap_or(raw);
        if !bare.contains(&b'/')
            && let Some(dirs) = SEARCH_DIRS.get()
            && let Ok(name) = std::str::from_utf8(bare)
        {
            for d in dirs {
                let cand = d.join(name);
                if !cand.is_file() {
                    continue;
                }
                let Ok(c) = CString::new(cand.to_string_lossy().as_bytes()) else { continue };
                let h = unsafe { real(c.as_ptr(), mode) };
                if !h.is_null() {
                    rebind_imported_dlopen();
                    return h;
                }
            }
        }
    }
    unsafe { real(path, mode) }
}

#[cfg(target_os = "macos")]
fn real_dlopen() -> unsafe extern "C" fn(*const libc::c_char, libc::c_int) -> *mut c_void {
    let p = REAL_DLOPEN.load(Ordering::Relaxed);
    if p.is_null() {
        libc::dlopen
    } else {
        let f: unsafe extern "C" fn(*const libc::c_char, libc::c_int) -> *mut c_void = unsafe { std::mem::transmute(p) };
        f
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn _dyld_image_count() -> u32;
    fn _dyld_get_image_header(index: u32) -> *const MachHeader64;
    fn _dyld_get_image_vmaddr_slide(index: u32) -> isize;
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct MachHeader64 {
    magic: u32,
    cputype: u32,
    cpusubtype: u32,
    filetype: u32,
    ncmds: u32,
    sizeofcmds: u32,
    flags: u32,
    reserved: u32,
}

#[cfg(target_os = "macos")]
fn rebind_image(header: *const MachHeader64, slide: isize) -> u32 {
    if header.is_null() || unsafe { (*header).magic } != 0xfeedfacf {
        return 0;
    }
    let ncmds = unsafe { (*header).ncmds };
    let mut cmd = unsafe { header.add(1) as *const u8 };
    let mut symoff = 0u32;
    let mut nsyms = 0u32;
    let mut stroff = 0u32;
    let mut strsize = 0u32;
    let mut indirectoff = 0u32;
    let mut linkedit_vmaddr = 0u64;
    let mut linkedit_fileoff = 0u64;
    let mut have_linkedit = false;
    let mut sections: Vec<(u64, u64, u32)> = Vec::new();
    unsafe {
        for _ in 0..ncmds {
            let cmd_id = (cmd as *const u32).read_unaligned();
            let cmdsize = (cmd.add(4) as *const u32).read_unaligned();
            if cmdsize < 8 {
                return 0;
            }
            if cmd_id == 0x2 && cmdsize >= 24 {
                symoff = (cmd.add(8) as *const u32).read_unaligned();
                nsyms = (cmd.add(12) as *const u32).read_unaligned();
                stroff = (cmd.add(16) as *const u32).read_unaligned();
                strsize = (cmd.add(20) as *const u32).read_unaligned();
            } else if cmd_id == 0xb && cmdsize >= 64 {
                indirectoff = (cmd.add(56) as *const u32).read_unaligned();
            } else if cmd_id == 0x19 && cmdsize >= 72 {
                let name = std::slice::from_raw_parts(cmd.add(8), 16);
                let vmaddr = (cmd.add(24) as *const u64).read_unaligned();
                let fileoff = (cmd.add(40) as *const u64).read_unaligned();
                let nsects = (cmd.add(64) as *const u32).read_unaligned();
                if name.starts_with(b"__LINKEDIT") {
                    linkedit_vmaddr = vmaddr;
                    linkedit_fileoff = fileoff;
                    have_linkedit = true;
                }
                let mut sect = cmd.add(72);
                for _ in 0..nsects {
                    if sect.add(80) > cmd.add(cmdsize as usize) {
                        break;
                    }
                    let flags = (sect.add(64) as *const u32).read_unaligned();
                    let kind = flags & 0xff;
                    if kind == 0x6 || kind == 0x7 {
                        let addr = (sect.add(32) as *const u64).read_unaligned();
                        let size = (sect.add(40) as *const u64).read_unaligned();
                        let reserved1 = (sect.add(68) as *const u32).read_unaligned();
                        sections.push((addr, size, reserved1));
                    }
                    sect = sect.add(80);
                }
            }
            cmd = cmd.add(cmdsize as usize);
        }
    }
    if !have_linkedit || nsyms == 0 || strsize == 0 {
        return 0;
    }
    let base = (slide as u64).wrapping_add(linkedit_vmaddr).wrapping_sub(linkedit_fileoff);
    let strtab = base.wrapping_add(stroff as u64) as *const u8;
    let syms = base.wrapping_add(symoff as u64) as *const u8;
    let indirect = base.wrapping_add(indirectoff as u64) as *const u32;
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as usize;
    let mut patched = 0u32;
    for (addr, size, reserved1) in sections {
        let count = (size / 8) as u32;
        for i in 0..count {
            let sym_index = unsafe { indirect.add((reserved1 + i) as usize).read() };
            if sym_index & 0x80000000 != 0 || sym_index & 0x40000000 != 0 || sym_index >= nsyms {
                continue;
            }
            // nlist_64: n_strx at offset 0.
            let strx = unsafe { (syms.add(sym_index as usize * 16) as *const u32).read() };
            if strx >= strsize || strsize - strx < 8 {
                continue;
            }
            let symname = unsafe { std::slice::from_raw_parts(strtab.add(strx as usize), 8) };
            if symname != b"_dlopen\0" {
                continue;
            }
            let hook = hooked_dlopen as *const () as *mut c_void;
            let slot = (slide as usize).wrapping_add(addr as usize).wrapping_add(i as usize * 8) as *mut *mut c_void;
            unsafe {
                let page_start = (slot as usize) & !(page - 1);
                libc::mprotect(page_start as *mut c_void, page, libc::PROT_READ | libc::PROT_WRITE);
                if *slot != hook {
                    *slot = hook;
                    patched += 1;
                }
            }
        }
    }
    patched
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guest pages of 64 bytes in runs of 5, 7 and 52, so that the connect and the id
    /// both cross the end of a run. The runs lie apart, with sentinel bytes before, between
    /// and after them, as a run in the guest's pages ends where the host's address does
    /// not go on: code that took the first run's start for the whole would read and write
    /// the sentinels, which are checked untouched when the pages go. Touched only through
    /// `base`, into a Vec that is never touched again: a pointer into a Vec's buffer stays
    /// good when the Vec moves, where one from a Box does not (std::boxed, "Considerations
    /// for unsafe code").
    struct Pages {
        base: *mut u8,
        _mem: Vec<u8>,
    }

    const RUNS: [usize; 3] = [5, 7, 52];
    const GAP: usize = 4;
    const SENTINEL: u8 = 0xa5;

    impl Pages {
        fn new() -> Pages {
            let mut mem = vec![SENTINEL; RUNS.iter().sum::<usize>() + GAP * (RUNS.len() + 1)];
            let base = mem.as_mut_ptr();
            let pages = Pages { base, _mem: mem };
            pages.put(0, &[0; 64]);
            pages
        }

        /// Where each run starts in the buffer, and its length.
        fn runs() -> impl Iterator<Item = (usize, usize)> {
            RUNS.iter().scan(GAP, |at, &n| {
                let run = (*at, n);
                *at += n + GAP;
                Some(run)
            })
        }

        fn iov(&self) -> Iov {
            Pages::runs().map(|(at, n)| (unsafe { self.base.add(at) }, n)).collect()
        }

        /// Where byte `at` of the pages is in the buffer.
        fn place(at: usize) -> usize {
            let (mut start, mut i) = (0, 0);
            for (place, n) in Pages::runs() {
                if at < start + n {
                    return place + at - start;
                }
                start += n;
                i += 1;
            }
            panic!("byte {at} is past the {i} runs");
        }

        fn put(&self, at: usize, data: &[u8]) {
            for (i, &b) in data.iter().enumerate() {
                unsafe { *self.base.add(Pages::place(at + i)) = b };
            }
        }

        fn get(&self, at: usize, n: usize) -> Vec<u8> {
            (at..at + n).map(|i| unsafe { *self.base.add(Pages::place(i)) }).collect()
        }
    }

    impl Drop for Pages {
        fn drop(&mut self) {
            let mut at = 0;
            for (place, n) in Pages::runs().chain([(RUNS.iter().sum::<usize>() + GAP * (RUNS.len() + 1), 0)]) {
                let gap = unsafe { std::slice::from_raw_parts(self.base.add(at), place - at) };
                if !std::thread::panicking() {
                    assert!(gap.iter().all(|&b| b == SENTINEL), "the gap before byte {at} of the buffer was written: {gap:02x?}");
                }
                at = place + n;
            }
        }
    }

    /// The pipes of contexts `ctxs`, as made.
    fn contexts(ctxs: &[u32]) -> Pipes {
        let mut p = Pipes::default();
        for &c in ctxs {
            p.streams.insert(c, Stream::default());
        }
        p
    }

    /// A pipe resource `handle` made on context `ctx`, `width` x `height` R8, over `iov`.
    fn pipe(p: &mut Pipes, handle: u32, ctx: u32, width: u32, height: u32, iov: &Iov) {
        let args = Resource3d { handle, format: R8_UNORM, bind: 1 << 17, width, height, depth: 1, array_size: 1, ..Resource3d::default() };
        p.res.insert(handle, Pipe::new(ctx, &args, iov));
    }

    /// A transfer of [x, x + w) of row 0, as the guest's GL library makes them.
    fn row(x: u32, w: u32) -> Transfer {
        Transfer { bx: Box3 { x, y: 0, z: 0, w, h: 1, d: 1 }, ..Transfer::default() }
    }

    /// The transfer through `handle`, done: its handshake recorded.
    fn done(p: &mut Pipes, handle: u32, t: &Transfer, write: bool) -> Option<Result<(), Miss>> {
        let h = p.handshake(handle, t, write)?;
        Some(p.handshook(h))
    }

    /// Whether the transfer is kept from the renderer.
    fn refused(p: &Pipes, handle: u32, t: &Transfer, write: bool) -> bool {
        matches!(p.handshake(handle, t, write), Some(Handshake::Refuse(_)))
    }

    /// Connects resource `handle` to `name`, written at the start of its pages.
    fn connect(p: &mut Pipes, mem: &Pages, handle: u32, name: &[u8]) {
        mem.put(0, name);
        assert_eq!(done(p, handle, &row(0, name.len() as u32), true), Some(Ok(())), "the connect");
    }

    /// The guest's GL library connects its process pipe, confirms, and reads the id the
    /// renderer wrote into its pages: it reads -1, wherever the runs of its pages end.
    #[test]
    fn a_process_pipe_hands_the_guest_minus_one_across_runs_of_its_pages() {
        let mem = Pages::new();
        let iov = mem.iov();
        let mut p = contexts(&[1]);
        pipe(&mut p, 7, 1, 64, 1, &iov);
        connect(&mut p, &mem, 7, b"pipe:GLProcessPipe\0");
        assert!(p.streams[&1].connected && p.streams[&1].process == ProcessPipe::Connected);
        mem.put(19, &CONFIRMATION.to_le_bytes());
        assert_eq!(done(&mut p, 7, &row(19, 4), true), Some(Ok(())));
        assert!(p.streams[&1].confirmed);
        // The renderer's own id, from its counter.
        mem.put(0, &7u64.to_le_bytes());
        assert_eq!(done(&mut p, 7, &row(0, 8), false), Some(Ok(())));
        assert_eq!(mem.get(0, 8), NO_PROCESS_ID);
        assert!(p.streams[&1].process == ProcessPipe::Done);
        // It has nothing more to give, nor to take.
        assert!(refused(&p, 7, &row(0, 8), false) && refused(&p, 7, &row(19, 4), true));
    }

    /// The renderer hands the id to any first read of 8 bytes or more, in its first 8:
    /// a wider one gets -1 there, and the rest as the renderer gave it.
    #[test]
    fn a_wider_id_read_gets_minus_one_in_its_first_eight_bytes() {
        let mem = Pages::new();
        let iov = mem.iov();
        let mut p = contexts(&[1]);
        pipe(&mut p, 7, 1, 64, 1, &iov);
        connect(&mut p, &mem, 7, b"pipe:GLProcessPipe\0");
        mem.put(3, &7u64.to_le_bytes());
        mem.put(11, b"renderer");
        assert_eq!(done(&mut p, 7, &row(3, 16), false), Some(Ok(())));
        assert_eq!(mem.get(3, 8), NO_PROCESS_ID);
        assert_eq!(mem.get(11, 8), b"renderer");
        assert!(p.streams[&1].process == ProcessPipe::Done);
    }

    /// A pipe to another service is connected and left alone.
    #[test]
    fn another_pipe_is_left_alone() {
        let mem = Pages::new();
        let iov = mem.iov();
        let mut p = contexts(&[1]);
        pipe(&mut p, 7, 1, 64, 1, &iov);
        connect(&mut p, &mem, 7, b"pipe:opengles\0");
        assert!(p.streams[&1].connected && p.streams[&1].process == ProcessPipe::No);
        assert!(p.handshake(7, &row(0, 8), false).is_none());
    }

    /// What the renderer aborts on never reaches it: a read before the connect; a connect
    /// to a service it doesn't have, or laid out so that its name can't be read; a process
    /// pipe's id read short or twice; and its confirmation wrong, short or twice. Each
    /// leaves the pipe as it was, so the right transfer after it still goes through.
    #[test]
    fn what_the_renderer_aborts_on_is_refused() {
        let mem = Pages::new();
        let iov = mem.iov();
        let mut p = contexts(&[1]);
        pipe(&mut p, 7, 1, 64, 1, &iov);
        assert!(refused(&p, 7, &row(0, 8), false), "a read before the connect");
        for name in [&b"pipe:qemud:sensors\0"[..], b"pipe:opengles2\0", b"pipe:opengles\0\0", b"opengles\0", b"\0", b"", b"pipe:GLProcessPipe\0\0"] {
            mem.put(0, name);
            assert!(refused(&p, 7, &row(0, name.len() as u32), true), "{name:?}");
        }
        mem.put(0, b"pipe:opengles\0");
        let second = Transfer { bx: Box3 { x: 0, y: 1, z: 0, w: 14, h: 1, d: 1 }, ..Transfer::default() };
        assert!(refused(&p, 7, &second, true), "a name zeroemu can't read");
        assert!(!p.streams[&1].connected);
        connect(&mut p, &mem, 7, b"pipe:GLProcessPipe");
        assert!(refused(&p, 7, &row(0, 7), false), "a short id read");
        mem.put(0, &99i32.to_le_bytes());
        assert!(refused(&p, 7, &row(0, 4), true), "another confirmation");
        mem.put(0, &CONFIRMATION.to_le_bytes());
        assert!(refused(&p, 7, &row(0, 3), true), "a short confirmation");
        assert_eq!(done(&mut p, 7, &row(0, 4), true), Some(Ok(())));
        assert!(refused(&p, 7, &row(0, 4), true), "a second confirmation");
        assert_eq!(done(&mut p, 7, &row(0, 8), false), Some(Ok(())));
        assert!(refused(&p, 7, &row(0, 8), false), "a second id read");
    }

    /// An id that can't be replaced is the guest's as the renderer gave it, and was still
    /// the one there is.
    #[test]
    fn an_id_past_the_pages_is_missed() {
        let mem = Pages::new();
        let iov = mem.iov();
        let mut p = contexts(&[1]);
        p.streams.insert(1, Stream { connected: true, process: ProcessPipe::Connected, ..Stream::default() });
        pipe(&mut p, 7, 1, 64, 1, &iov);
        assert_eq!(done(&mut p, 7, &row(60, 8), false), Some(Err(Miss)));
        assert!(p.streams[&1].process == ProcessPipe::Done);
    }

    /// A context has one pipe, which every pipe resource attached to it last transfers
    /// through: a process pipe connected through one resource hands its id through
    /// another as -1 all the same.
    #[test]
    fn the_id_read_through_another_resource_of_the_context_is_minus_one() {
        let (one, two) = (Pages::new(), Pages::new());
        let (iov1, iov2) = (one.iov(), two.iov());
        let mut p = contexts(&[1]);
        pipe(&mut p, 7, 1, 64, 1, &iov1);
        pipe(&mut p, 8, 1, 64, 1, &iov2);
        connect(&mut p, &one, 7, b"pipe:GLProcessPipe\0");
        // Connected: the second resource's first write is no connect of its own.
        two.put(0, &CONFIRMATION.to_le_bytes());
        assert_eq!(done(&mut p, 8, &row(0, 4), true), Some(Ok(())));
        two.put(0, &7u64.to_le_bytes());
        assert_eq!(done(&mut p, 8, &row(0, 8), false), Some(Ok(())));
        assert_eq!(two.get(0, 8), NO_PROCESS_ID);
    }

    /// A resource connected as a process pipe, detached and then attached to another
    /// context transfers through that context's pipe: an ordinary GL stream there keeps its
    /// reads.
    #[test]
    fn a_process_pipe_attached_elsewhere_leaves_that_contexts_reads_alone() {
        let (one, two) = (Pages::new(), Pages::new());
        let (iov1, iov2) = (one.iov(), two.iov());
        let mut p = contexts(&[1, 2]);
        pipe(&mut p, 7, 1, 64, 1, &iov1);
        pipe(&mut p, 8, 2, 64, 1, &iov2);
        connect(&mut p, &one, 7, b"pipe:GLProcessPipe\0");
        connect(&mut p, &two, 8, b"pipe:opengles\0");
        p.detached(7, 1);
        assert!(p.attached(7, 2).is_none() && !p.res[&7].alone);
        one.put(0, b"GL reply");
        assert!(p.handshake(7, &row(0, 8), false).is_none());
        assert_eq!(one.get(0, 8), b"GL reply");
        // Context 1's pipe still hands its id through what is attached to it.
        assert!(p.streams[&1].process == ProcessPipe::Connected);
    }

    /// A transfer whose bytes the renderer takes from elsewhere in the guest's pages than
    /// [x, x + w) is left alone: a read of the second row of a resource two rows high
    /// goes to bytes 32 on, and its first 8 bytes are not rewritten, nor its own.
    #[test]
    fn a_transfer_off_the_first_row_is_left_alone() {
        let mem = Pages::new();
        let iov = mem.iov();
        let mut p = contexts(&[1]);
        p.streams.insert(1, Stream { connected: true, process: ProcessPipe::Connected, ..Stream::default() });
        pipe(&mut p, 7, 1, 32, 2, &iov);
        mem.put(0, b"row zero");
        mem.put(32, b"row one!");
        let t = Transfer { bx: Box3 { x: 0, y: 1, z: 0, w: 8, h: 1, d: 1 }, ..Transfer::default() };
        assert_eq!(done(&mut p, 7, &t, false), Some(Err(Miss)));
        assert_eq!((mem.get(0, 8), mem.get(32, 8)), (b"row zero".to_vec(), b"row one!".to_vec()));
        // Nor is a connect read from there: it can't be told for a service's, so it is refused.
        let mut p = contexts(&[1]);
        pipe(&mut p, 7, 1, 32, 2, &iov);
        mem.put(0, b"pipe:GLProcessPipe\0");
        assert!(refused(&p, 7, &row(0, 19), true) && !p.streams[&1].connected);
    }

    /// A pipe resource attached to two contexts may transfer through either's pipe, and
    /// through which differs between renderers (see `Pipe::alone`), so it and both contexts
    /// are left alone for good, whatever is detached after: after the first context's
    /// detach, a GL stream's connect through it, which upstream's emu-main-dev makes on the
    /// second's pipe (VirtioGpuResource::DetachFromContext keeps the route of a resource
    /// still attached elsewhere), leaves a GL write through the second's own resource whose
    /// bytes happen to be the process pipe's name no connect, and the reply read after it
    /// keeps its first 8 bytes. None of their transfers is on the calling thread.
    #[test]
    fn a_shared_resource_and_its_contexts_stay_left_alone_after_a_detach() {
        let (r, b) = (Pages::new(), Pages::new());
        let (iov_r, iov_b) = (r.iov(), b.iov());
        let mut p = contexts(&[1, 2]);
        pipe(&mut p, 7, 1, 64, 1, &iov_r);
        pipe(&mut p, 8, 2, 64, 1, &iov_b);
        p.attached(7, 2);
        p.detached(7, 1);
        r.put(0, b"pipe:opengles\0");
        assert!(done(&mut p, 7, &row(0, 14), true).is_none());
        b.put(0, b"pipe:GLProcessPipe\0");
        assert!(done(&mut p, 8, &row(0, 19), true).is_none(), "a GL write was taken for a connect");
        b.put(0, b"GL reply");
        assert!(done(&mut p, 8, &row(0, 8), false).is_none());
        assert_eq!(b.get(0, 8), b"GL reply");
        assert!(!p.own(&p.res[&8], 2) && !p.own(&p.res[&7], 2));
    }

    /// A context that was waiting for its process pipe's id when a resource it shares with
    /// another was attached gets the id as the renderer gave it, through its own resource.
    #[test]
    fn a_context_shared_while_it_waits_for_its_id_gets_its_reply_as_given() {
        let (one, two) = (Pages::new(), Pages::new());
        let (iov1, iov2) = (one.iov(), two.iov());
        let mut p = contexts(&[1, 2]);
        pipe(&mut p, 7, 1, 64, 1, &iov1);
        pipe(&mut p, 8, 2, 64, 1, &iov2);
        connect(&mut p, &one, 7, b"pipe:GLProcessPipe\0");
        p.attached(8, 1);
        one.put(0, &7u64.to_le_bytes());
        assert!(done(&mut p, 7, &row(0, 8), false).is_none());
        assert_eq!(one.get(0, 8), 7u64.to_le_bytes());
        assert!(!p.own(&p.res[&7], 1));
    }

    /// A context that shares no resource keeps its handshake and its transfers on the
    /// calling thread beside ones that do.
    #[test]
    fn a_context_beside_shared_ones_keeps_its_handshake() {
        let (r, mine) = (Pages::new(), Pages::new());
        let (iov_r, iov_mine) = (r.iov(), mine.iov());
        let mut p = contexts(&[1, 2, 4]);
        pipe(&mut p, 7, 1, 64, 1, &iov_r);
        pipe(&mut p, 10, 4, 64, 1, &iov_mine);
        p.attached(7, 2);
        r.put(0, b"pipe:opengles\0");
        assert!(done(&mut p, 7, &row(0, 14), true).is_none());
        assert!(!p.own(&p.res[&10], 4));
        connect(&mut p, &mine, 10, b"pipe:GLProcessPipe\0");
        assert!(p.streams[&4].connected && p.streams[&4].process == ProcessPipe::Connected);
        assert!(p.own(&p.res[&10], 4));
        mine.put(0, &7u64.to_le_bytes());
        assert_eq!(done(&mut p, 10, &row(0, 8), false), Some(Ok(())));
        assert_eq!(mine.get(0, 8), NO_PROCESS_ID);
        assert!(p.own(&p.res[&10], 4));
    }

    /// A Gfxstream with no renderer behind it, to drive its own code with: any call into the
    /// renderer but one a test hands it aborts.
    fn no_renderer() -> Gfxstream {
        macro_rules! never {
            ($($a:ty),* $(=> $r:ty)?) => {{
                unsafe extern "C" fn never($(_: $a),*) $(-> $r)? {
                    unreachable!("the renderer was called")
                }
                never
            }};
        }
        let api = Api {
            init: never!(*mut Param, u64 => i32),
            get_cap_set: never!(u32, *mut u32, *mut u32),
            fill_caps: never!(u32, u32, *mut c_void),
            context_create: never!(u32, u32, *const i8, u32 => i32),
            context_destroy: never!(u32),
            submit_cmd: never!(*mut CCommand => i32),
            create_fence: never!(*const CFence => i32),
            resource_create: never!(*const CResCreate, *const Iovec, u32 => i32),
            resource_unref: never!(u32),
            attach_iov: never!(i32, *const Iovec, i32 => i32),
            detach_iov: never!(i32),
            ctx_attach: never!(i32, i32),
            ctx_detach: never!(i32, i32),
            transfer_read: never!(u32, u32, u32, u32, u32, *const CBox, u64, *const Iovec, i32 => i32),
            transfer_write: never!(u32, u32, u32, u32, u32, *const CBox, u64, *const Iovec, i32 => i32),
            get_info: never!(i32, *mut CInfo => i32),
            flush: never!(u32),
            create_blob: never!(u32, u32, *const CBlob, *const Iovec, u32, *const CHandle => i32),
            resource_map: never!(u32, *mut *mut c_void, *mut u64 => i32),
            resource_unmap: never!(u32 => i32),
            map_info: never!(u32, *mut u32 => i32),
            subwindow: None,
            read_color_buffer: None,
            teardown: never!(),
        };
        Gfxstream {
            api,
            worker: Worker::spawn(),
            live: std::sync::RwLock::new(false),
            fences: Arc::new(Mutex::new(FenceSlot { handler: None, pending: Vec::new() })),
            frame: Mutex::new(Vec::new()),
            direct: AtomicBool::new(false),
            scanout: AtomicU32::new(0),
            pipes: Mutex::new(Pipes::default()),
            pipe_ctx: Mutex::new(std::collections::HashMap::new()),
            maps: MapsLock::default(),
            subwindow: AtomicBool::new(false),
            display: Display::DEFAULT,
            _lib: std::ptr::null_mut(),
        }
    }

    /// What `fake_write` does: the pipe's pages, by address, as a raw pointer isn't Sync;
    /// what another guest thread writes to them; and what it read.
    struct FakeWrite {
        pages: Vec<(usize, usize)>,
        after: Vec<u8>,
        read: Option<Vec<u8>>,
    }

    static FAKE_WRITE: Mutex<FakeWrite> = Mutex::new(FakeWrite { pages: Vec::new(), after: Vec::new(), read: None });

    /// A pipe write in the renderer, with another guest thread's write to the pages just
    /// before it: bytes [x, x + w) of the iovec it is handed, or of the resource's own pages
    /// if none, counted from the first entry (TransferWithIov). Refused if the renderer
    /// would form an address outside an entry it copies from: it adds the transfer's
    /// offset from the iovec's start to the entry's base before it takes away the entry's
    /// own, which C++ defines only within the entry.
    unsafe extern "C" fn fake_write(_: u32, _: u32, _: u32, _: u32, _: u32, b: *const CBox, _: u64, iov: *const Iovec, n: i32) -> i32 {
        let mut f = FAKE_WRITE.lock().unwrap_or_else(|p| p.into_inner());
        let own: Vec<(*mut u8, usize)> = f.pages.iter().map(|&(at, n)| (at as *mut u8, n)).collect();
        let (x, w) = unsafe { ((*b).x as usize, (*b).w as usize) };
        let handed: Vec<(*mut u8, usize)> = if iov.is_null() { own.clone() } else { unsafe { std::slice::from_raw_parts(iov, n as usize) }.iter().map(|v| (v.iov_base as *mut u8, v.iov_len)).collect() };
        let mut at = 0;
        for &(_, len) in &handed {
            if at < x + w && x < at + len && x.max(at) > len {
                return -14; // EFAULT
            }
            at += len;
        }
        let mut read = vec![0u8; w];
        if !scatter(&own, x, &f.after) || !gather(&handed, x, &mut read) {
            return -22; // EINVAL
        }
        f.read = Some(read);
        0
    }

    /// A connect is told from the bytes the renderer is handed, whatever another guest
    /// thread writes to the pages between zeroemu's read and the renderer's: a name put
    /// there after zeroemu read zeros connects nothing, as the transfer is refused, and zeros
    /// put over the name after zeroemu read it don't make the renderer abort, nor keep it
    /// from the process pipe zeroemu recorded. Off the start, across runs, as the renderer finds it by x, and
    /// further in than the name is long.
    #[test]
    fn a_connect_is_told_from_the_bytes_the_renderer_is_handed() {
        let g = no_renderer();
        for x in [3, 40] {
            for (before, after, process) in [(&[0u8; 19][..], &b"pipe:GLProcessPipe\0"[..], false), (b"pipe:GLProcessPipe\0", &[0; 19], true)] {
                let mem = Pages::new();
                let iov = mem.iov();
                let mut p = contexts(&[1]);
                pipe(&mut p, 7, 1, 64, 1, &iov);
                *g.pipes.lock().unwrap() = p;
                mem.put(x, before);
                *FAKE_WRITE.lock().unwrap() = FakeWrite { pages: iov.iter().map(|&(at, n)| (at as usize, n)).collect(), after: after.to_vec(), read: None };
                let made = g.xfer(fake_write, 7, &row(x as u32, 19), true);
                assert_eq!(made, if process { Ok(()) } else { Err(22) }, "at {x}");
                let read = FAKE_WRITE.lock().unwrap().read.take();
                assert_eq!(read.as_deref(), process.then_some(before), "at {x}: the renderer was handed other bytes than zeroemu told by");
                if process {
                    assert_eq!(mem.get(x, 19), after, "the guest's other thread did not write");
                }
                let p = g.pipes.lock().unwrap();
                assert!(p.streams[&1].connected == process && (p.streams[&1].process == ProcessPipe::Connected) == process);
            }
        }
    }

    /// Whether each call `on_worker` took was on the renderer's worker thread.
    static ON_WORKER: Mutex<Vec<bool>> = Mutex::new(Vec::new());

    /// A pipe transfer in the renderer that only notes where it ran.
    unsafe extern "C" fn on_worker(_: u32, _: u32, _: u32, _: u32, _: u32, _: *const CBox, _: u64, _: *const Iovec, _: i32) -> i32 {
        ON_WORKER.lock().unwrap_or_else(|p| p.into_inner()).push(std::thread::current().name() == Some("virtio-gpu"));
        0
    }

    /// A write through a resource attached to three contexts may connect any one of their
    /// pipes, and a connect can replace the context's pipe and repoint every resource
    /// attached to it (VirtioGpuFrontend::resetPipe in upstream's main), the shared one
    /// included: so the other two contexts' first writes through their own resources still
    /// run on the worker with nothing beside them, not each on its own thread at once.
    #[test]
    fn contexts_sharing_a_resource_make_their_connects_one_at_a_time() {
        let g = no_renderer();
        let (r, b, c) = (Pages::new(), Pages::new(), Pages::new());
        let (iov_r, iov_b, iov_c) = (r.iov(), b.iov(), c.iov());
        let mut p = contexts(&[1, 2, 3]);
        pipe(&mut p, 7, 2, 64, 1, &iov_r);
        pipe(&mut p, 8, 2, 64, 1, &iov_b);
        pipe(&mut p, 9, 3, 64, 1, &iov_c);
        p.attached(7, 3);
        p.attached(7, 1);
        *g.pipes.lock().unwrap() = p;
        ON_WORKER.lock().unwrap().clear();
        r.put(0, b"pipe:opengles\0");
        assert_eq!(g.xfer(on_worker, 7, &Transfer { ctx_id: 1, ..row(0, 14) }, true), Ok(()));
        for (handle, ctx, mem) in [(8, 2, &b), (9, 3, &c)] {
            let p = g.pipes.lock().unwrap();
            assert!(!p.own(&p.res[&handle], ctx), "context {ctx}'s first write may run on the calling thread");
            drop(p);
            mem.put(0, b"pipe:opengles\0");
            assert_eq!(g.xfer(on_worker, handle, &Transfer { ctx_id: ctx, ..row(0, 14) }, true), Ok(()));
        }
        assert_eq!(*ON_WORKER.lock().unwrap(), [true; 3], "a transfer ran on the calling thread");
    }
}
