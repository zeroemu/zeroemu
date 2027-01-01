//! The GPU behind zeroemu's virtio-gpu device: an interface the kernel's
//! DRM driver (src/kernel/drm) calls, implemented on the host by Google's
//! gfxstream renderer, the one the Android Emulator itself uses, loaded from
//! the installed emulator (libgfxstream_backend.dylib / gfxstream_backend.dll).
//!
//! The methods mirror gfxstream's `stream_renderer_*` C API (the virtio-gpu
//! backend interface crosvm and QEMU call) one to one, so the kernel side
//! speaks virtio-gpu semantics and stays independent of the host OS.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub mod controls;
pub(crate) mod fake;
#[cfg(any(target_os = "macos", windows))]
mod form;
pub mod frames;
mod gfxstream;
#[cfg(any(target_os = "macos", windows, test))]
mod place;
#[cfg(target_os = "macos")]
mod reattach;
#[cfg(any(windows, test))]
mod skin;
#[cfg(target_os = "macos")]
mod window_macos;
#[cfg(windows)]
mod window_windows;
#[cfg(target_os = "macos")]
use window_macos as window;
#[cfg(windows)]
use window_windows as window;

/// Writes the frame the window is showing to a BMP file, for tests: what Android
/// sent, with no window system in between.
#[cfg(any(target_os = "macos", windows))]
pub fn save_shown_frame(path: &str) -> std::io::Result<()> {
    let Some((w, h, pixels)) = window::shown_frame() else {
        return Err(std::io::Error::other("no frame yet"));
    };
    write_bmp(path, w, h, &pixels)
}

/// Writes top-down B, G, R, A rows as a BMP file.
#[cfg(any(target_os = "macos", windows))]
fn write_bmp(path: &str, w: u32, h: u32, pixels: &[u8]) -> std::io::Result<()> {
    let size = pixels.len() as u32;
    let mut bmp = Vec::with_capacity(54 + pixels.len());
    bmp.extend_from_slice(b"BM");
    for v in [54 + size, 0, 54, 40, w] {
        bmp.extend_from_slice(&v.to_le_bytes());
    }
    bmp.extend_from_slice(&h.to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes()); // planes
    bmp.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    for v in [0, size, 2835, 2835, 0, 0u32] {
        bmp.extend_from_slice(&v.to_le_bytes());
    }
    // BMP rows go from the bottom up.
    for row in pixels.chunks_exact(w as usize * 4).rev() {
        bmp.extend_from_slice(row);
    }
    std::fs::write(path, bmp)
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn save_shown_frame(_path: &str) -> std::io::Result<()> {
    Err(std::io::Error::other("no window on this host"))
}

/// Resizes the window's content to `w` x `h` points, as a user dragging its edge
/// would (for tests: ZEROEMU_INPUT_FIFO's `resize`).
pub fn resize_window(w: f64, h: f64) {
    #[cfg(any(target_os = "macos", windows))]
    window::resize(w, h);
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = (w, h);
}

/// `f` runs when the user closes the window or quits. It is called on the UI thread,
/// or on the caller's if the user quit before this was called.
pub fn on_window_closed(f: Box<dyn Fn() + Send + Sync>) {
    #[cfg(any(target_os = "macos", windows))]
    window::on_closed(f);
    #[cfg(not(any(target_os = "macos", windows)))]
    drop(f);
}

/// zeroemu.app's list of devices, until it is closed or quits. Each device it starts
/// runs in a zeroemu of its own (app::start_device). Main thread.
pub fn show_device_list() {
    #[cfg(any(target_os = "macos", windows))]
    window::list::show();
}

/// Whether zeroemu's windows stay behind the user's (ZEROEMU_BACKGROUND).
pub fn in_background() -> bool {
    #[cfg(any(target_os = "macos", windows))]
    return window::background();
    #[cfg(not(any(target_os = "macos", windows)))]
    false
}

pub fn activate_device_list(pid: u32) {
    #[cfg(target_os = "macos")]
    if !window::background() {
        window::activate_pid(pid);
    }
    #[cfg(windows)]
    if !window::background() {
        window::activate_list(pid);
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = pid;
}

/// Brings forward the zeroemu with this process id, which runs a device.
pub fn activate_device(pid: u32) {
    #[cfg(target_os = "macos")]
    if !window::background() {
        window::activate_pid(pid);
    }
    #[cfg(windows)]
    if !window::background() {
        window::activate(pid, "zeroemu");
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = pid;
}

/// ZEROEMU_LIST_SNAPSHOT: the list and its form, drawn into PNGs in `dir` unshown.
pub fn snapshot_list(dir: &std::path::Path) -> Result<(), String> {
    #[cfg(any(target_os = "macos", windows))]
    return window::list::snapshot(dir);
    #[cfg(not(any(target_os = "macos", windows)))]
    Err(format!("{}: there's no list of devices on this system", dir.display()))
}

/// Whether the device stopped because Quit was chosen, rather than its window closed.
pub fn quit_chosen() -> bool {
    #[cfg(any(target_os = "macos", windows))]
    return window::quit_chosen();
    #[cfg(not(any(target_os = "macos", windows)))]
    false
}

/// The device's name, for its window's title.
pub fn set_title(name: &str) {
    #[cfg(any(target_os = "macos", windows))]
    window::set_title(name);
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = name;
}

/// zeroemu.app couldn't run Android, or Android stopped: says why in an alert, as there
/// is no terminal to, and offers to show the log. Main thread. Not for tests run behind
/// someone's work (ZEROEMU_BACKGROUND).
pub fn alert_failure(title: &str, why: &str, log: Option<&std::path::Path>) {
    #[cfg(target_os = "macos")]
    if !window::background() && window::alert(title, why, log.is_some()) && let Some(log) = log {
        window::open_file(log);
    }
    #[cfg(windows)]
    if !window::background() && window::alert(title, why, log.is_some()) && let Some(log) = log {
        window::visit(&log.to_string_lossy());
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = (title, why, log);
}

/// zeroemu.app panicked, on whatever thread: says so before it exits, as it would
/// otherwise just vanish. The first panic's thread shows the alert; another's waits
/// for that one to exit.
pub fn alert_crash(log: Option<&std::path::Path>) {
    #[cfg(any(target_os = "macos", windows))]
    {
        static SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if window::background() {
            return;
        }
        if SHOWN.swap(true, std::sync::atomic::Ordering::SeqCst) {
            loop {
                std::thread::park();
            }
        }
        let text = "A bug in zeroemu stopped it, and /data wasn't saved: what changed since this boot started is lost. \
                    The log says where the bug is; a report at github.com/zeroemu/zeroemu/issues with it helps.";
        #[cfg(target_os = "macos")]
        if window::alert_any_thread("zeroemu stopped", text, log.is_some()) && let Some(log) = log {
            window::open_file(log);
        }
        #[cfg(windows)]
        if window::alert("zeroemu stopped", text, log.is_some()) && let Some(log) = log {
            window::visit(&log.to_string_lossy());
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = log;
}

/// The device was turned (controls::turns): the window shows it so.
fn turned() {
    #[cfg(any(target_os = "macos", windows))]
    window::turned();
}

/// The window shows the device in this frame from now on, or in none (frames::look), and
/// Android is told of the camera's hole in its screen. Before the window opens too.
pub fn set_look(look: frames::Look) {
    frames::set_look(look);
    if let Some(cutout) = frames::cutout() {
        crate::kernel::vsock::set_cutout(cutout);
    }
    #[cfg(any(target_os = "macos", windows))]
    window::look_changed();
}

/// Saves the screen, or the part of it that the frame has, turned upright for a device
/// turned `turns` times, as a PNG where the computer keeps screenshots. Returns where.
#[cfg(any(target_os = "macos", windows))]
fn save_screenshot(turns: u8) -> std::io::Result<std::path::PathBuf> {
    let Some((w, h, pixels)) = window::shown_frame() else {
        return Err(std::io::Error::other("there's nothing on the screen yet"));
    };
    let (w, h, pixels) = controls::middle(w, h, pixels, window::part(w, h));
    let (w, h, pixels) = controls::rotate_pixels(w, h, &pixels, turns);
    // ZEROEMU_SCREENSHOTS=<dir>: somewhere else, for tests.
    let folder = std::env::var_os("ZEROEMU_SCREENSHOTS").map(std::path::PathBuf::from).unwrap_or_else(window::screenshot_folder);
    // As the Mac names its own, so they sort among them: "... 2026-11-19 at 10.15.32".
    let t = local_time();
    let stamp = format!("{}-{:02}-{:02} at {:02}.{:02}.{:02}", t[0], t[1], t[2], t[3], t[4], t[5]);
    // One at a time from naming to renaming: two in the same second get two names.
    static SAVING: Mutex<()> = Mutex::new(());
    let _one = SAVING.lock().unwrap_or_else(|p| p.into_inner());
    let mut path = folder.join(format!("zeroemu Screenshot {stamp}.png"));
    for n in 2.. {
        if !path.exists() {
            break;
        }
        path = folder.join(format!("zeroemu Screenshot {stamp} ({n}).png"));
    }
    // Under another name until it's whole, so nothing picks up half a file.
    let partial = folder.join(format!(".{}.partial", path.file_name().unwrap().to_string_lossy()));
    let saved = window::write_png(&partial, w, h, &pixels).and_then(|()| std::fs::rename(&partial, &path));
    if saved.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    saved?;
    // Not for tests run behind someone's work (ZEROEMU_BACKGROUND).
    if !window::background() {
        window::shutter_sound();
    }
    Ok(path)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn save_screenshot(_turns: u8) -> std::io::Result<std::path::PathBuf> {
    Err(std::io::Error::other("no window on this host"))
}

/// The user's clock: year, month, day, hour, minute, second.
#[cfg(target_os = "macos")]
fn local_time() -> [i32; 6] {
    let mut t: libc::tm = unsafe { std::mem::zeroed() };
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    unsafe { libc::localtime_r(&now, &mut t) };
    [t.tm_year + 1900, t.tm_mon + 1, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec]
}

#[cfg(windows)]
fn local_time() -> [i32; 6] {
    let mut t = unsafe { std::mem::zeroed() };
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
    [t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond].map(i32::from)
}

/// Tells the user of something done, where the window has a place for it.
fn notice(_text: &str) {
    #[cfg(windows)]
    window::notice(_text);
}

/// A test FIFO line for the device controls (ZEROEMU_INPUT_FIFO, src/kernel/evdev.rs):
/// `action NAME` does what a toolbar item or Device menu item does
/// (controls::Action::name); `menu Menu/Item` chooses a menu item by its titles;
/// `toolbar NAME` clicks a toolbar item; `keyeq MODS KEYCODE CHARS` types a key with
/// modifiers into the window, for its shortcut; `click U V` clicks the shown picture;
/// `window` says what the window is like: its size, frame and where its screen is;
/// `location off|LAT,LON|PRESET` moves the device as Device > Location does
/// (crate::location::Source::parse).
pub fn control_line(line: &str) {
    let line = line.trim();
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    let rest = rest.trim();
    match word {
        "action" => match controls::Action::from_name(rest) {
            Some(a) => controls::perform(a),
            None => eprintln!("zeroemu: no action {rest:?}"),
        },
        "location" => match crate::location::Source::parse(rest) {
            Ok(source) => crate::location::set(source),
            Err(e) => eprintln!("zeroemu: {e}"),
        },
        #[cfg(target_os = "macos")]
        "menu" => window::choose_menu_item(rest),
        #[cfg(target_os = "macos")]
        "toolbar" => window::click_toolbar_item(rest),
        #[cfg(target_os = "macos")]
        "window" => window::report(),
        #[cfg(target_os = "macos")]
        "click" => {
            let mut w = rest.split_whitespace().map(|n| n.parse::<f64>());
            match (w.next(), w.next()) {
                (Some(Ok(u)), Some(Ok(v))) => window::post_click(u, v),
                _ => eprintln!("zeroemu: click wants U V, not {rest:?}"),
            }
        }
        #[cfg(target_os = "macos")]
        "keyeq" => {
            let mut w = rest.split_whitespace();
            match (w.next(), w.next().and_then(|k| k.parse().ok()), w.next()) {
                (Some(mods), Some(code), Some(chars)) => window::post_key(mods, code, chars),
                _ => eprintln!("zeroemu: keyeq wants MODS KEYCODE CHARS, not {rest:?}"),
            }
        }
        _ => eprintln!("zeroemu: {word} needs the macOS window"),
    }
}

/// virtio-gpu capability set ids.
pub const CAPSET_VIRGL: u32 = 1;
pub const CAPSET_VIRGL2: u32 = 2;
pub const CAPSET_GFXSTREAM_VULKAN: u32 = 3;
pub const CAPSET_GFXSTREAM_GLES: u32 = 8;
pub const CAPSET_GFXSTREAM_COMPOSER: u32 = 9;

/// virtio-gpu blob memory types and flags.
pub const BLOB_MEM_GUEST: u32 = 1;
pub const BLOB_MEM_HOST3D: u32 = 2;
pub const BLOB_MEM_HOST3D_GUEST: u32 = 3;
pub const BLOB_FLAG_USE_MAPPABLE: u32 = 1;
pub const BLOB_FLAG_USE_SHAREABLE: u32 = 2;
pub const BLOB_FLAG_USE_CROSS_DEVICE: u32 = 4;

/// `struct stream_renderer_resource_create_args` (virtio_gpu_resource_create_3d).
#[derive(Clone, Copy, Debug, Default)]
pub struct Resource3d {
    pub handle: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
}

/// `struct stream_renderer_box`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Box3 {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

/// A transfer between a resource and its guest backing (`transfer_*_iov`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Transfer {
    pub ctx_id: u32,
    pub level: u32,
    pub stride: u32,
    pub layer_stride: u32,
    pub bx: Box3,
    pub offset: u64,
}

/// `struct stream_renderer_create_blob`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Blob {
    pub blob_mem: u32,
    pub blob_flags: u32,
    pub blob_id: u64,
    pub size: u64,
}

/// `struct stream_renderer_resource_info`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceInfo {
    pub virgl_format: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub flags: u32,
    pub stride: u32,
    pub drm_fourcc: u32,
}

/// A fence the renderer signals once the commands before it complete
/// (`struct stream_renderer_fence`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fence {
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub ring_idx: u8,
}

/// Host memory the guest sees as a resource's backing: guest RAM pages,
/// given as host addresses (stable for the resource's lifetime).
pub type Iov = Vec<(*mut u8, usize)>;

/// The screen Android is given: its size in pixels and its density, as an AVD's
/// hw.lcd.width, hw.lcd.height and hw.lcd.density say. The window shows it scaled to
/// fit; Android draws at this size whatever the window's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Display {
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
}

impl Display {
    /// Android Studio's Medium Phone: a 411 dp wide phone, as the tested image's own
    /// AVD config has it.
    pub const DEFAULT: Display = Display { width: 1080, height: 2400, dpi: 420 };

    /// Android Studio's hardware profiles that zeroemu offers besides the phones it has
    /// frames of (frames::FRAMES): (name, screen).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub const PRESETS: &'static [(&'static str, Display)] = &[
        ("Medium Phone", Display::DEFAULT),
        ("Small Phone", Display { width: 720, height: 1280, dpi: 320 }),
        ("Pixel Tablet", Display { width: 2560, height: 1600, dpi: 320 }),
    ];

    /// A screen of this size and density, if Android and zeroemu can show it: each side
    /// from 320 to 4096 pixels and even (MediaCodec, and so screenrecord, want even
    /// sizes; the KMS mode holds 16 bits), a density from 120 to 640, and at least
    /// 320 dp across, under which apps lay themselves out badly.
    pub fn new(width: u32, height: u32, dpi: u32) -> Result<Display, String> {
        for (what, v) in [("width", width), ("height", height)] {
            if !(320..=4096).contains(&v) || v % 2 != 0 {
                return Err(format!("a screen's {what} is an even number of pixels from 320 to 4096, not {v}"));
            }
        }
        if !(120..=640).contains(&dpi) {
            return Err(format!("a screen's density is from 120 to 640 dpi, not {dpi}"));
        }
        let d = Display { width, height, dpi };
        if d.dp().0.min(d.dp().1) < 320 {
            return Err(format!("{width}x{height} at {dpi} dpi is {} dp across; apps want at least 320", d.dp().0.min(d.dp().1)));
        }
        Ok(d)
    }

    /// "1080x2400" (or with ×) as (width, height).
    pub fn parse_size(s: &str) -> Result<(u32, u32), String> {
        let bad = || format!("a screen size is <width>x<height> in pixels, such as 1080x2400, not {s:?}");
        let (w, h) = s.trim().split_once(['x', 'X', '×']).ok_or_else(bad)?;
        Ok((w.trim().parse().map_err(|_| bad())?, h.trim().parse().map_err(|_| bad())?))
    }

    /// Its size in density-independent pixels, as apps lay out: (width, height).
    pub fn dp(&self) -> (u32, u32) {
        (self.width * 160 / self.dpi, self.height * 160 / self.dpi)
    }

    /// Its size in millimetres at its density, for the KMS connector.
    pub fn mm(&self) -> (u32, u32) {
        let mm = |px: u32| (px as f64 * 25.4 / self.dpi as f64).round() as u32;
        (mm(self.width), mm(self.height))
    }
}

/// Errors are Linux errnos, as everywhere in the kernel.
pub trait GpuBackend: Send + Sync {
    /// The screen Android is given.
    fn display(&self) -> Display {
        Display::DEFAULT
    }

    /// (max_version, size) of a capability set, None if unsupported.
    fn capset_info(&self, id: u32) -> Option<(u32, u32)>;
    fn capset(&self, id: u32, version: u32) -> Vec<u8>;

    fn context_create(&self, ctx_id: u32, name: &str, context_init: u32) -> Result<(), i64>;
    fn context_destroy(&self, ctx_id: u32);
    /// One execbuffer's command stream; `in_fences` are fence ids the
    /// commands wait for.
    fn submit(&self, ctx_id: u32, cmds: &[u8], in_fences: &[u64]) -> Result<(), i64>;
    fn create_fence(&self, fence: Fence) -> Result<(), i64>;

    /// Creates a resource backed by `iov` and, unless `ctx_id` is 0, attaches it to that
    /// context, in one call: the kernel does both for every buffer it creates.
    fn resource_create(&self, args: &Resource3d, iov: Iov, ctx_id: u32) -> Result<(), i64>;
    /// Submits `cmd` to the context first when there is one (gfxstream's guest describes
    /// the blob it is about to create that way), then creates the blob, backs it with
    /// `iov`, and attaches it to the context unless `ctx_id` is 0.
    fn resource_create_blob(&self, ctx_id: u32, handle: u32, blob: &Blob, iov: Iov, cmd: &[u8]) -> Result<(), i64>;
    /// Frees a resource, unmapping its host memory first when it was mapped (`unmap`)
    /// and detaching its guest backing when it has one (`detach`).
    fn resource_unref(&self, handle: u32, unmap: bool, detach: bool);
    fn attach_iov(&self, handle: u32, iov: Iov) -> Result<(), i64>;
    fn detach_iov(&self, handle: u32);
    fn ctx_attach_resource(&self, ctx_id: u32, handle: u32);
    fn ctx_detach_resource(&self, ctx_id: u32, handle: u32);
    fn transfer_write(&self, handle: u32, t: &Transfer) -> Result<(), i64>;
    fn transfer_read(&self, handle: u32, t: &Transfer) -> Result<(), i64>;
    fn resource_info(&self, handle: u32) -> Option<ResourceInfo>;

    /// Host memory of a mappable blob: (address, size). The kernel maps it
    /// into the guest; it stays valid until `resource_unmap`.
    fn resource_map(&self, handle: u32) -> Result<(*mut u8, u64), i64>;
    fn resource_unmap(&self, handle: u32);
    /// VIRTIO_GPU_MAP_CACHE_* for a mapped blob.
    fn map_info(&self, handle: u32) -> Option<u32>;

    /// Shows a resource on the display (a scanout update or page flip).
    fn flush(&self, handle: u32);
    /// Debugging: a resource's current pixels as the host renderer sees them.
    fn read_pixels(&self, _handle: u32) -> Option<(u32, u32, Vec<u8>)> {
        None
    }
    /// Where completed fences go; set once, before any submission.
    fn set_fence_handler(&self, handler: Arc<dyn Fn(Fence) + Send + Sync>);
}

/// Load gfxstream and show a window for a guest screen of `display`. Must run on the
/// main thread.
pub fn open(display: Display) -> Result<Arc<dyn GpuBackend>, String> {
    gfxstream::open(display)
}

/// In-memory backend (`ZEROEMU_GPU=fake`): no renderer, no window.
pub fn fake(display: Display) -> Arc<dyn GpuBackend> {
    fake::Fake::with_display(display)
}

/// Block the main thread in the native event loop until `done` is set.
pub fn pump_until(done: &AtomicBool) {
    window::pump_until(done);
}

pub fn pump_for(secs: f64) {
    window::pump_for(secs);
}

const FB_W: u32 = 1080;
const FB_H: u32 = 2400;
const PIPE_TEXTURE_2D: u32 = 2;
const VIRGL_FORMAT_B8G8R8A8_UNORM: u32 = 1;
const BIND_RENDER_TARGET: u32 = 1 << 1;
const BIND_SCANOUT: u32 = 1 << 18;

/// Opens the renderer and window, uploads a colored 1080x2400 scanout, and
/// holds it on screen, until the window is closed if ZEROEMU_INPUT_FIFO works it.
/// Exit status is 0 when that path succeeds.
pub fn selftest() -> Result<i32, String> {
    let gpu = open(Display::DEFAULT)?;
    let main_tok = thread_token();
    let cb_tok = Arc::new(AtomicU64::new(0));
    let cb = cb_tok.clone();
    gpu.set_fence_handler(Arc::new(move |f| {
        cb.store(thread_token(), Ordering::Relaxed);
        eprintln!("zeroemu: fence {} ctx {} flags {:#x} ring {}", f.fence_id, f.ctx_id, f.flags, f.ring_idx);
    }));
    // The guest calls these from a vCPU thread. The present is bounced onto
    // this thread through the window ops, so pump while the worker runs.
    let slot: Arc<Mutex<Option<Result<String, String>>>> = Arc::new(Mutex::new(None));
    let slot2 = slot.clone();
    let gpu2 = gpu.clone();
    let drawn = Arc::new(AtomicBool::new(false));
    let drawn2 = drawn.clone();
    std::thread::spawn(move || {
        let worker = thread_token();
        let r = exercise(&*gpu2).map(|s| format!("worker-thread {worker}\n{s}"));
        *slot2.lock().unwrap_or_else(|p| p.into_inner()) = Some(r);
        drawn2.store(true, Ordering::Release);
    });
    let start = Instant::now();
    while !drawn.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(30) {
        pump_for(0.05);
    }
    pump_for(3.0);
    screenshot();
    let report = slot.lock().unwrap_or_else(|p| p.into_inner()).take().unwrap_or_else(|| Err("gpu selftest thread failed".into()))?;
    eprintln!("zeroemu: main-thread {main_tok}");
    eprintln!("zeroemu: fence-callback-thread {}", cb_tok.load(Ordering::Relaxed));
    eprintln!("{report}");
    if std::env::var_os("ZEROEMU_INPUT_FIFO").is_some() {
        let closed = Arc::new(AtomicBool::new(false));
        let c = closed.clone();
        on_window_closed(Box::new(move || c.store(true, Ordering::Release)));
        crate::kernel::evdev::start_input_fifo();
        while !closed.load(Ordering::Acquire) {
            pump_for(0.05);
        }
    }
    Ok(0)
}

fn thread_token() -> u64 {
    thread_local! {
        static TOKEN: u64 = {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            NEXT.fetch_add(1, Ordering::Relaxed)
        };
    }
    TOKEN.with(|t| *t)
}

fn exercise(gpu: &dyn GpuBackend) -> Result<String, String> {
    let mut lines = Vec::new();
    for id in [CAPSET_GFXSTREAM_VULKAN, CAPSET_GFXSTREAM_GLES, CAPSET_GFXSTREAM_COMPOSER] {
        match gpu.capset_info(id) {
            Some((ver, size)) => {
                let caps = gpu.capset(id, ver);
                let align = caps.get(12..16).map(|b| u32::from_le_bytes(b.try_into().unwrap())).unwrap_or(0);
                lines.push(format!("capset {id}: version {ver} size {size} blob_align {align}"));
            }
            None => lines.push(format!("capset {id}: unsupported")),
        }
    }
    let mut pixels = vec![0u8; (FB_W as usize) * (FB_H as usize) * 4];
    fill_pattern(&mut pixels, FB_W, FB_H);
    let iov: Iov = vec![(pixels.as_mut_ptr(), pixels.len())];
    let args = Resource3d {
        handle: 1,
        target: PIPE_TEXTURE_2D,
        format: VIRGL_FORMAT_B8G8R8A8_UNORM,
        bind: BIND_RENDER_TARGET | BIND_SCANOUT,
        width: FB_W,
        height: FB_H,
        depth: 1,
        array_size: 1,
        last_level: 0,
        nr_samples: 0,
        flags: 0,
    };
    gpu.resource_create(&args, iov, 0).map_err(|e| format!("resource_create errno {e}"))?;
    if let Some(info) = gpu.resource_info(1) {
        lines.push(format!(
            "resource info format {} {}x{} stride {} fourcc {:#x}",
            info.virgl_format, info.width, info.height, info.stride, info.drm_fourcc
        ));
    }
    let transfer = Transfer {
        ctx_id: 0,
        level: 0,
        stride: FB_W * 4,
        layer_stride: 0,
        bx: Box3 { x: 0, y: 0, z: 0, w: FB_W, h: FB_H, d: 1 },
        offset: 0,
    };
    gpu.transfer_write(1, &transfer).map_err(|e| format!("transfer_write errno {e}"))?;
    gpu.flush(1);
    // A global-ring fence. The callback's thread is the renderer's, not ours,
    // unless the ring is empty and the timeline completes inline.
    gpu.create_fence(Fence { flags: 0, fence_id: 1, ctx_id: 0, ring_idx: 0 }).map_err(|e| format!("create_fence errno {e}"))?;
    lines.push(probe_blob(gpu));
    lines.push(probe_process_pipe(gpu)?);
    Ok(lines.join("\n"))
}

/// The handshake of the guest GL library's process pipe, through the backend as the
/// kernel drives it: connect to "pipe:GLProcessPipe", confirm, read the 8-byte id. The
/// backend must hand back -1 (see gfxstream's `ProcessPipe`), here from guest pages in
/// runs that lie apart and that both the name and the id cross the end of. Then again on a
/// second context, 3 bytes in, with a 16-byte read, which the renderer hands the id to as
/// well, in its first 8 bytes.
fn probe_process_pipe(gpu: &dyn GpuBackend) -> Result<String, String> {
    let eight = process_pipe(gpu, 2, 3, 0, 8)?;
    let sixteen = process_pipe(gpu, 4, 5, 3, 16)?;
    Ok(format!("process pipe: id {eight}; read of 16 at 3: {sixteen}"))
}

/// One process pipe's handshake on context `ctx` through resource `res`, at byte `at` of
/// its pages, its id read `read` bytes wide: the first 8 bytes of the read, and the rest if
/// any.
fn process_pipe(gpu: &dyn GpuBackend, ctx: u32, res: u32, at: usize, read: u32) -> Result<String, String> {
    const LEN: usize = 4096;
    const NAME: &[u8] = b"pipe:GLProcessPipe\0";
    // Runs of 5, 7 and the rest, apart in the buffer with sentinel bytes before, between
    // and after them, as a run of guest pages ends where the host's address does not go on.
    const GAP: usize = 16;
    const SENTINEL: u8 = 0xa5;
    let runs = [(GAP, 5), (2 * GAP + 5, 7), (3 * GAP + 12, LEN - 12)];
    gpu.context_create(ctx, "zeroemu-selftest", CAPSET_GFXSTREAM_GLES).map_err(|e| format!("process pipe: context_create errno {e}"))?;
    let mut pages = vec![SENTINEL; LEN + 4 * GAP].into_boxed_slice();
    let base = pages.as_mut_ptr();
    let place = |i: usize| {
        let (mut start, mut found) = (0, None);
        for &(off, n) in &runs {
            if found.is_none() && i < start + n {
                found = Some(off + i - start);
            }
            start += n;
        }
        found.expect("a byte of the pages")
    };
    let put = |at: usize, data: &[u8]| (0..data.len()).for_each(|i| unsafe { *base.add(place(at + i)) = data[i] });
    let get = |at: usize, n: usize| (at..at + n).map(|i| unsafe { *base.add(place(i)) }).collect::<Vec<u8>>();
    put(0, &[0; LEN]);
    let iov: Iov = runs.iter().map(|&(off, n)| (unsafe { base.add(off) }, n)).collect();
    let args = Resource3d { handle: res, target: 0, format: 64, bind: 1 << 17, width: LEN as u32, height: 1, depth: 1, array_size: 1, ..Resource3d::default() };
    let xfer = |x: usize, w: usize| Transfer { ctx_id: ctx, bx: Box3 { x: x as u32, y: 0, z: 0, w: w as u32, h: 1, d: 1 }, ..Transfer::default() };
    let r = (|| {
        gpu.resource_create(&args, iov, ctx).map_err(|e| format!("resource_create errno {e}"))?;
        put(at, NAME);
        gpu.transfer_write(res, &xfer(at, NAME.len())).map_err(|e| format!("connect errno {e}"))?;
        put(at + NAME.len(), &100i32.to_le_bytes());
        gpu.transfer_write(res, &xfer(at + NAME.len(), 4)).map_err(|e| format!("confirm errno {e}"))?;
        put(at, &vec![0; read as usize]);
        gpu.transfer_read(res, &xfer(at, read as usize)).map_err(|e| format!("id read errno {e}"))?;
        let got = get(at, read as usize);
        let id = u64::from_le_bytes(got[..8].try_into().unwrap());
        if id != u64::MAX {
            return Err(format!("the guest was handed id {id:#x}, not -1"));
        }
        // The renderer reads a pipe into its copy of the pages at x and hands the guest
        // that copy's [x, x + w) (ReadFromPipeToLinear, TransferWithIov). The process pipe
        // fills only the id's 8 bytes of it, whatever the width asked for
        // (VirtioGpuProcessPipe::TransferFromHost in upstream's emu-main-dev, and seen on
        // the SDK's 37.1.11 library), so the rest is what the copy last held there: the
        // connect's name, from its byte 8 on, as the confirmation went after it. So the
        // name there also shows that the renderer took the connect at x and as wide as the
        // box says. Not whether it took it from the backend's copy or from the pages, which
        // hold the same bytes: any other bytes in either would make it abort on a service it
        // doesn't know (gfxstream's tests cover what the copy is handed as).
        if read > 8 && got[8..] != NAME[8..read as usize] {
            return Err(format!("the read's bytes past the id are {:02x?}, not the connect's {:02x?}", &got[8..], &NAME[8..read as usize]));
        }
        Ok(if read > 8 { format!("{id:#x} then {:02x?}", &got[8..]) } else { format!("{id:#x}") })
    })();
    gpu.resource_unref(res, false, true);
    gpu.context_destroy(ctx);
    let mut at = 0;
    let mut gaps = Ok(());
    for &(off, n) in runs.iter().chain([&(LEN + 4 * GAP, 0)]) {
        if pages[at..off].iter().any(|&b| b != SENTINEL) {
            gaps = Err(format!("bytes {at}..{off} between the runs were written: {:02x?}", &pages[at..off]));
        }
        at = off + n;
    }
    drop(pages);
    r.and_then(|s| gaps.map(|()| s)).map_err(|e| format!("process pipe: {e}"))
}

fn probe_blob(gpu: &dyn GpuBackend) -> String {
    if let Err(e) = gpu.context_create(1, "zeroemu", 0) {
        return format!("blob: context_create errno {e}");
    }
    let blob = Blob { blob_mem: BLOB_MEM_HOST3D, blob_flags: BLOB_FLAG_USE_MAPPABLE, blob_id: 0, size: 65536 };
    if let Err(e) = gpu.resource_create_blob(1, 2, &blob, Vec::new(), &[]) {
        return format!("blob: create errno {e}");
    }
    match gpu.resource_map(2) {
        Ok((ptr, size)) => {
            let addr = ptr as usize;
            format!(
                "blob map {ptr:?} size {size} align4k {} align16k {}",
                addr & (4096 - 1) == 0,
                addr & (16384 - 1) == 0
            )
        }
        Err(e) => format!("blob: map errno {e}"),
    }
}

/// BGRA bands: red, green, blue, white, with a yellow strip down the left.
fn fill_pattern(pixels: &mut [u8], w: u32, h: u32) {
    for y in 0..h {
        let band = y * 4 / h;
        let (b, g, r) = match band {
            0 => (0u8, 0, 255),
            1 => (0, 255, 0),
            2 => (255, 0, 0),
            _ => (255, 255, 255),
        };
        for x in 0..w {
            let (b, g, r) = if x < 80 { (0u8, 255, 255) } else { (b, g, r) };
            let i = ((y * w + x) * 4) as usize;
            pixels[i] = b;
            pixels[i + 1] = g;
            pixels[i + 2] = r;
            pixels[i + 3] = 255;
        }
    }
}

fn screenshot() {
    #[cfg(target_os = "macos")]
    {
        let Some(id) = window::window_id() else {
            eprintln!("zeroemu: no window id for screencapture");
            return;
        };
        let path = "/tmp/zeroemu-gpu-selftest.png";
        match std::process::Command::new("screencapture").args(["-l", &id.to_string(), "-o", "-x", path]).status() {
            Ok(s) if s.success() => eprintln!("zeroemu: wrote {path}"),
            Ok(s) => eprintln!("zeroemu: screencapture exited {s}"),
            Err(e) => eprintln!("zeroemu: screencapture: {e}"),
        }
    }
    // What the window was given: it may be on no screen, as over ssh.
    #[cfg(not(target_os = "macos"))]
    {
        let path = std::env::temp_dir().join("zeroemu-gpu-selftest.bmp");
        match save_shown_frame(&path.to_string_lossy()) {
            Ok(()) => eprintln!("zeroemu: wrote {}", path.display()),
            Err(e) => eprintln!("zeroemu: {}: {e}", path.display()),
        }
    }
}
