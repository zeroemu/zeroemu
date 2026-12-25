//! virtio-gpu as a Linux DRM device: /dev/dri/card0 and renderD128, the
//! virtgpu ioctls minigbm and gfxstream's guest issue, dma-buf and sync_file
//! fds, and a single KMS pipeline for composer3-ranchu, the size of the backend's
//! display. The host renderer sits behind `GpuBackend`; nothing here calls a host API.

use super::block::{self, makedev};
use super::wait::EVENTS;

/// What a waiter on any GPU file watches in EVENTS. They all come to the same few
/// threads, the compositor's and the renderers'.
pub const GPU_KEY: usize = 0x6770_7500;
use super::{ERESTARTSYS, POLL, Thread};
use crate::errno::*;
use crate::gpu::{self, Blob, Box3, Fence, GpuBackend, Resource3d, Transfer};
use crate::mm::{Backing, DevMem};
use crate::phys::{self, PhysMem};
use crate::vfs::FileSystem;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

const DRM_MAJOR: u32 = 226;

const ID_CONN: u32 = 1;
const ID_ENC: u32 = 2;
const ID_CRTC: u32 = 3;
const ID_PLANE: u32 = 4;
const P_TYPE: u32 = 20;
const P_FB_ID: u32 = 21;
const P_CRTC_ID: u32 = 22;
const P_CRTC_X: u32 = 23;
const P_CRTC_Y: u32 = 24;
const P_CRTC_W: u32 = 25;
const P_CRTC_H: u32 = 26;
const P_SRC_X: u32 = 27;
const P_SRC_Y: u32 = 28;
const P_SRC_W: u32 = 29;
const P_SRC_H: u32 = 30;
const P_IN_FENCE: u32 = 31;
const P_ACTIVE: u32 = 32;
const P_MODE_ID: u32 = 33;
const P_OUT_FENCE: u32 = 34;
const P_DPMS: u32 = 35;
const P_LINK: u32 = 36;

const PROP_ATOMIC: u32 = 0x8000_0000;
const PROP_RANGE: u32 = 1 << 1;
const PROP_IMMUTABLE: u32 = 1 << 2;
const PROP_ENUM: u32 = 1 << 3;
const PROP_BLOB: u32 = 1 << 4;
const PROP_OBJECT: u32 = 1 << 6;
const PROP_SIGNED: u32 = 2 << 6;

const OBJ_CRTC: u32 = 0xcccc_cccc;
#[allow(dead_code)]
const OBJ_CONNECTOR: u32 = 0xc0c0_c0c0;
#[allow(dead_code)]
const OBJ_ENCODER: u32 = 0xe0e0_e0e0;
const OBJ_FB: u32 = 0xfbfb_fbfb;
#[allow(dead_code)]
const OBJ_PLANE: u32 = 0xeeee_eeee;

const VIRTGPU_EVENT_FENCE: u32 = 0x8000_0000;
const DRM_EVENT_FLIP: u32 = 0x02;
const PAGE_FLIP_EVENT: u32 = 0x01;
const ATOMIC_TEST: u32 = 0x0100;
const ATOMIC_NONBLOCK: u32 = 0x0200;
const ATOMIC_ALLOW_MODESET: u32 = 0x0400;
const EXEC_FENCE_IN: u32 = 0x01;
const EXEC_FENCE_OUT: u32 = 0x02;
const EXEC_RING: u32 = 0x04;
pub const O_CLOEXEC_FLAG: u32 = 0x80000;
pub const O_ACCMODE_FLAGS: u32 = 3;
const DRM_RDWR: u32 = 2;

/// What an ioctl may do to the caller's memory and file table.
pub trait Io {
    fn read_mem(&mut self, addr: u64, n: usize) -> Result<Vec<u8>, i64>;
    fn write_mem(&mut self, addr: u64, data: &[u8]) -> Result<(), i64>;
    fn add_sync(&mut self, sync: SyncFile, cloexec: bool) -> Result<i64, i64>;
    /// `access` is the descriptor's O_ACCMODE bits, which its mappings are held to.
    fn add_dma(&mut self, dma: DmaBuf, cloexec: bool) -> Result<i64, i64>;
    fn sync_of(&mut self, fd: i64) -> Result<SyncFile, i64>;
    fn dma_of(&mut self, fd: i64) -> Result<DmaBuf, i64>;
    fn comm(&self) -> String;
    /// The calling thread's pid and tid, for ZEROEMU_TRACE.
    fn ids(&self) -> (i32, i32) {
        (0, 0)
    }
    fn wait_until(&mut self, pred: &mut dyn FnMut() -> bool) -> Result<(), i64>;
}

pub fn is_node(rdev: u64) -> bool {
    block::major(rdev) == DRM_MAJOR && matches!(block::minor(rdev), 0 | 128)
}

pub fn card_rdev() -> u64 {
    makedev(DRM_MAJOR, 0)
}

pub fn render_rdev() -> u64 {
    makedev(DRM_MAJOR, 128)
}

fn ru32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn ru64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn wu32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn wu64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
fn ioc_nr(cmd: u64) -> u32 {
    (cmd & 0xff) as u32
}
fn ioc_size(cmd: u64) -> usize {
    ((cmd >> 16) & 0x3fff) as usize
}
fn ioc_type(cmd: u64) -> u32 {
    ((cmd >> 8) & 0xff) as u32
}

/// CLOCK_MONOTONIC, as DRM_CAP_TIMESTAMP_MONOTONIC promises: fence signal times,
/// vblank and page-flip events. SurfaceFlinger models vsync from present fences'
/// signal times, and HWUI times frames by them.
fn now_ns() -> u64 {
    super::monotonic_ns()
}

/// The one mode, `struct drm_mode_modeinfo`: the display's size at 60 Hz. Its
/// refresh rate is clock * 1000 / (htotal * vtotal), as drm_mode_vrefresh
/// (drm_modes.c) and a DRM-mode composer (composer3-ranchu's
/// DrmConnector::getRefreshRate; the tested image's takes its rate from the
/// renderer) work it out,
/// with the clock in whole kHz. So a few lines of vertical blanking, where the size
/// needs them, make htotal * vtotal a multiple of 50 and the rate exactly 60: the
/// 1080x2400 panel needs none.
fn modeinfo(d: gpu::Display) -> [u8; 68] {
    let (w, h) = (d.width, d.height);
    let vtotal = (h..h + 50).find(|&v| (w as u64 * v as u64).is_multiple_of(50)).unwrap_or(h);
    let mut m = [0u8; 68];
    wu32(&mut m, 0, (w as u64 * vtotal as u64 * 60 / 1000) as u32);
    for (i, v) in [w, w, w, w, 0].iter().enumerate() {
        m[4 + i * 2..6 + i * 2].copy_from_slice(&(*v as u16).to_le_bytes());
    }
    for (i, v) in [h, h, h, vtotal, 0].iter().enumerate() {
        m[14 + i * 2..16 + i * 2].copy_from_slice(&(*v as u16).to_le_bytes());
    }
    wu32(&mut m, 24, 60);
    wu32(&mut m, 28, 1 | 4); // PHSYNC | PVSYNC
    wu32(&mut m, 32, (1 << 3) | (1 << 6)); // PREFERRED | DRIVER
    // name[32] starts at byte 36, as drm_mode_set_name writes it: "1080x2400".
    let name = format!("{w}x{h}");
    let n = name.len().min(31);
    m[36..36 + n].copy_from_slice(&name.as_bytes()[..n]);
    m
}

struct Evq {
    q: Mutex<VecDeque<Vec<u8>>>,
}

impl Evq {
    fn push(&self, ev: Vec<u8>) {
        self.q.lock().unwrap().push_back(ev);
        EVENTS.bump_key(self.key());
    }

    /// What this file's event readers and pollers watch.
    fn key(&self) -> usize {
        self as *const Evq as usize
    }

    fn take(&self, max: usize) -> Result<Option<Vec<u8>>, i64> {
        let mut q = self.q.lock().unwrap();
        if q.is_empty() {
            return Ok(None);
        }
        if q.front().unwrap().len() > max {
            return Err(EINVAL);
        }
        let mut out = Vec::new();
        while q.front().is_some_and(|e| out.len() + e.len() <= max) {
            out.extend_from_slice(&q.pop_front().unwrap());
        }
        Ok(Some(out))
    }

    fn ready(&self) -> bool {
        !self.q.lock().unwrap().is_empty()
    }
}

pub struct SyncPoint {
    signaled: AtomicBool,
    ns: AtomicU64,
    /// Renderer fence id, or 0 when this point is not a virtio-gpu fence.
    fence: u64,
}

impl SyncPoint {
    fn new(fence: u64) -> Arc<SyncPoint> {
        Arc::new(SyncPoint { signaled: AtomicBool::new(false), ns: AtomicU64::new(0), fence })
    }

    fn signal(&self) {
        if self.signaled.load(Ordering::Acquire) {
            return;
        }
        // The time first: whoever sees the point signaled (Acquire) sees when. A second
        // signal racing this one keeps the first time.
        let _ = self.ns.compare_exchange(0, now_ns().max(1), Ordering::Relaxed, Ordering::Relaxed);
        if self.signaled.swap(true, Ordering::AcqRel) {
            return;
        }
        // Pollers of a sync file watch its points; waits inside the kernel watch them all.
        EVENTS.bump_key(self as *const SyncPoint as usize);
        EVENTS.bump_key(GPU_KEY);
    }

    fn ready(&self) -> bool {
        self.signaled.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
pub struct SyncFile {
    points: Vec<Arc<SyncPoint>>,
}

impl SyncFile {
    fn ready(&self) -> bool {
        self.points.iter().all(|p| p.ready())
    }

    pub fn poll(&self) -> u16 {
        if self.ready() { 1 } else { 0 } // POLLIN once every point has signaled
    }

    /// What a poller of this watches: its points.
    pub fn mask(&self) -> super::wait::Mask {
        self.points.iter().fold(super::wait::Mask::plain(), |m, p| m | super::wait::key_mask(Arc::as_ptr(p) as usize))
    }
}

/// Live counts of what the guest holds of the GPU, for ZEROEMU_GPU_STATS and
/// ZEROEMU_MEMSTAT: resources and their bytes, handles and dma-bufs.
static RES_ALIVE: AtomicU64 = AtomicU64::new(0);
static RES_BYTES: AtomicU64 = AtomicU64::new(0);
static HANDLES: AtomicU64 = AtomicU64::new(0);
static DMABUFS: AtomicU64 = AtomicU64::new(0);
/// The device, for `stats`.
static DEVICE: Mutex<Weak<Device>> = Mutex::new(Weak::new());

/// Which contexts the renderer has a resource attached to, as zeroemu has told it.
#[derive(Default)]
struct Attached {
    ctxs: Vec<u32>,
    /// The one it attached to last, whose pipe the renderer points the resource at; 0 if
    /// none (see `Resource::attach`).
    last: u32,
}

struct Resource {
    id: u32,
    size: u64,
    blob_mem: u32,
    /// Its guest pages, which the renderer has as its backing. A buffer made with
    /// RESOURCE_CREATE gets them only when first mapped or transferred (`lazy`).
    guest: Mutex<Option<Arc<crate::mm::SharedObject>>>,
    /// Its guest pages are made on first use (see `guest_pages`).
    lazy: bool,
    /// The width, height, and depth times array size of the image a resource made with
    /// RESOURCE_CREATE other than a pipe was declared as, which its transfers stay in (see
    /// `virt_transfer`). None for a pipe, a blob or a dumb buffer.
    image: Option<(u32, u32, u64)>,
    mapped: Mutex<Weak<DevMem>>,
    mapped_once: AtomicBool,
    /// Behind an Arc of its own, so that `stats` can read it without holding the
    /// resource, and so never be the one that frees it.
    attached: Arc<Mutex<Attached>>,
    /// The dma-buf it is exported as, while a descriptor, a mapping or a file's handle
    /// holds that (see `Gems::export`).
    dma: Mutex<Weak<Export>>,
    gpu: Arc<dyn GpuBackend>,
    phys: Arc<PhysMem>,
}

impl Drop for Resource {
    fn drop(&mut self) {
        // Pages (and any GPA map) are still alive: field drops run after this,
        // and a VMA may still hold the shared object. Unmap the renderer
        // view before the resource itself goes.
        let backed = self.guest.get_mut().unwrap_or_else(|p| p.into_inner()).is_some();
        self.gpu.resource_unref(self.id, self.mapped_once.load(Ordering::Acquire), backed);
        RES_ALIVE.fetch_sub(1, Ordering::Relaxed);
        RES_BYTES.fetch_sub(self.size, Ordering::Relaxed);
    }
}

impl Resource {
    /// Attaches it to a context, as Linux does whenever a file gets a handle to it
    /// (virtio_gpu_gem_object_open, drivers/gpu/drm/virtio/virtgpu_gem.c): the composer
    /// imports the buffer it is about to show every frame. The renderer
    /// (VirtioGpuContext::AttachResource) adds it to two sets and points it at the
    /// context's pipe, letting go of the pipe it pointed at before. Only a pipe resource
    /// reads that, but the reference keeps the context's pipe alive, and with it the
    /// context's render thread, until the resource is detached from that context or
    /// freed (see `detach`). So a repeat by the context that attached it last is the
    /// only attach that changes nothing.
    fn attach(&self, ctx: u32) {
        if ctx == 0 {
            return;
        }
        // Held across the call, so that the renderer's last attach is the one recorded.
        let mut a = self.attached.lock().unwrap();
        if a.last != ctx {
            self.gpu.ctx_attach_resource(ctx, self.id);
            a.last = ctx;
            if !a.ctxs.contains(&ctx) {
                a.ctxs.push(ctx);
            }
        }
    }

    /// Detaches it from a context, as Linux does when a file closes its last handle to
    /// it (virtio_gpu_gem_object_close, drivers/gpu/drm/virtio/virtgpu_gem.c), which a
    /// closing file does for every handle before its context goes (drm_release runs
    /// drm_gem_release before virtio_gpu_driver_postclose). The renderer then lets go
    /// of whichever pipe the resource points at, the detached context's or not
    /// (VirtioGpuResource::DetachFromContext clears it every time). Without a detach, a
    /// buffer that outlives the process that attached it last (one SurfaceFlinger, the
    /// launcher or a task snapshot still holds) keeps the dead context's pipe, and with
    /// it that context's render thread, which the renderer waits for before it frees
    /// what the context made (FrameBuffer::cleanupGuestProcess).
    /// So a pipe resource that two files share through PRIME stops carrying transfers for
    /// either when one of them closes its handle, until an import or execbuffer attaches it
    /// again, as a TRANSFER doesn't. Linux does the same with this renderer: its transfer
    /// ioctls attach nothing (virtgpu_ioctl.c), and the SDK's 37.1.11 library clears the
    /// pipe in DetachFromContext as upstream does. No guest code is known to share one.
    fn detach(&self, ctx: u32) {
        if ctx == 0 {
            return;
        }
        let mut a = self.attached.lock().unwrap();
        let Some(i) = a.ctxs.iter().position(|&c| c == ctx) else { return };
        a.ctxs.swap_remove(i);
        self.gpu.ctx_detach_resource(ctx, self.id);
        // The renderer points it at no pipe now, even if another context attached it
        // last, so the next attach must be made whichever context makes it.
        a.last = 0;
    }

    fn host_mem(self: &Arc<Self>) -> Result<Arc<DevMem>, i64> {
        if let Some(m) = self.mapped.lock().unwrap().upgrade() {
            return Ok(m);
        }
        let (ptr, reported) = self.gpu.resource_map(self.id)?;
        self.mapped_once.store(true, Ordering::Release);
        let gpa = self.phys.map_external(ptr, reported)?;
        let len = reported.div_ceil(phys::DEV_ALIGN) * phys::DEV_ALIGN;
        let keep = self.clone();
        let phys = self.phys.clone();
        let mem = DevMem::new(gpa, len, move || {
            phys.unmap_external(gpa);
            drop(keep);
        });
        let mut slot = self.mapped.lock().unwrap();
        if let Some(existing) = slot.upgrade() {
            // Another mmap won. Dropping `mem` unmaps only our GPA.
            drop(mem);
            return Ok(existing);
        }
        *slot = Arc::downgrade(&mem);
        Ok(mem)
    }

    fn backing(self: &Arc<Self>, delta: u64, len: u64) -> Result<Backing, i64> {
        let end = delta.checked_add(len).ok_or(EINVAL)?;
        if self.size == 0 || end > self.size.next_multiple_of(crate::mm::program_page_size()) {
            return Err(EINVAL);
        }
        if self.blob_mem == gpu::BLOB_MEM_HOST3D || self.blob_mem == gpu::BLOB_MEM_HOST3D_GUEST {
            let mem = self.host_mem()?;
            return Ok(Backing::Dev { mem, offset: delta });
        }
        let obj = self.guest_pages()?;
        Ok(Backing::Shared { obj, offset: delta })
    }

    /// Its guest pages, made and attached as the renderer's backing first if this is
    /// their first use. Linux backs every buffer at once (virtio_gpu_object_create,
    /// drivers/gpu/drm/virtio/virtgpu_object.c), but most of what gralloc makes are
    /// buffers only the GPU touches: windows, SurfaceFlinger's targets, hardware
    /// bitmaps. Backing a full-screen one costs 10 MB of guest pages, plus as much again
    /// for the renderer's copy of them (VirtioGpuResource::AttachIov), that nothing
    /// ever reads. The guest can't tell: it sees the same size, and the contents are
    /// zeros until it writes them either way.
    fn guest_pages(&self) -> Result<Arc<crate::mm::SharedObject>, i64> {
        // Held while the backing is made, so that a transfer racing this one waits for it.
        let mut g = self.guest.lock().unwrap();
        if let Some(obj) = g.as_ref() {
            return Ok(obj.clone());
        }
        if !self.lazy {
            return Err(ENODEV);
        }
        let (obj, iov) = guest_backing(&self.phys, self.size)?;
        self.gpu.attach_iov(self.id, iov)?;
        *g = Some(obj.clone());
        Ok(obj)
    }
}

struct Gem {
    res: Arc<Resource>,
    mmap_off: u64,
}

/// A dma-buf, whose clones are all the one buffer: counted once, however many an import
/// or a map holds of it.
#[derive(Clone)]
pub struct DmaBuf(Arc<Export>);

struct Export {
    mem: Exported,
    /// The access mode (O_ACCMODE) of its descriptors, all of them one open file in Linux.
    access: u32,
    /// DMA_BUF_SET_NAME's.
    name: Mutex<String>,
}

/// Whose memory a dma-buf is.
enum Exported {
    Gem(Arc<Gem>),
    Heap(super::heap::Pages),
}

impl DmaBuf {
    /// The dma-buf of a GPU buffer: the one it already has, whatever `access` that was
    /// made with, or a new one (drm_gem_prime_handle_to_dmabuf, drivers/gpu/drm/drm_prime.c).
    fn of_gem(gem: &Arc<Gem>, access: u32) -> DmaBuf {
        let mut slot = gem.res.dma.lock().unwrap();
        if let Some(e) = slot.upgrade() {
            return DmaBuf(e);
        }
        let dma = DmaBuf::new(Exported::Gem(gem.clone()), access);
        *slot = Arc::downgrade(&dma.0);
        dma
    }

    pub fn of_heap(pages: super::heap::Pages, access: u32) -> DmaBuf {
        DmaBuf::new(Exported::Heap(pages), access)
    }

    fn new(mem: Exported, access: u32) -> DmaBuf {
        DMABUFS.fetch_add(1, Ordering::Relaxed);
        DmaBuf(Arc::new(Export { mem, access, name: Mutex::new(String::new()) }))
    }

    pub fn access(&self) -> u32 {
        self.0.access
    }

    pub fn mmap(&self, offset: u64, len: u64, shared: bool) -> Result<Backing, i64> {
        match &self.0.mem {
            Exported::Gem(gem) => gem.res.backing(offset, len),
            Exported::Heap(pages) => pages.mmap(offset, len, shared),
        }
    }

    pub fn size(&self) -> u64 {
        match &self.0.mem {
            Exported::Gem(gem) => gem.res.size,
            Exported::Heap(pages) => pages.size(),
        }
    }

    /// Its inode number, no other dma-buf's.
    pub fn ino(&self) -> u64 {
        match &self.0.mem {
            Exported::Gem(gem) => gem.res.id as u64,
            Exported::Heap(pages) => 1 << 32 | pages.ino(),
        }
    }

    /// What its descriptors and mappings are called (dmabuffs_dname).
    pub fn file_name(&self) -> String {
        format!("/dmabuf:{}", self.0.name.lock().unwrap())
    }
}

impl Drop for Export {
    fn drop(&mut self) {
        DMABUFS.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Fb {
    res: Arc<Resource>,
    /// The open file it was made through: closing that takes it away too.
    owner: usize,
    #[allow(dead_code)]
    width: u32,
    #[allow(dead_code)]
    height: u32,
}

struct FenceRec {
    point: Arc<SyncPoint>,
    ctx: u32,
    ring: u8,
}

struct Watch {
    ev: Weak<Evq>,
    mask: u32,
}

struct Kms {
    fbs: HashMap<u32, Fb>,
    blobs: HashMap<u32, Vec<u8>>,
    next_fb: u32,
    next_blob: u32,
    fb: u32,
    crtc_active: bool,
    seq: u32,
}

struct Inner {
    next_res: u32,
    next_ctx: u32,
    next_fence: u64,
    /// Those alive, for a debugging dump and `stats`. Handles and dma-bufs keep them so.
    resources: HashMap<u32, Tracked>,
    fences: HashMap<u64, FenceRec>,
    ctxs: HashMap<u32, Watch>,
    /// The contexts the renderer has, for `stats`: each from just before it is created
    /// until its destroy has returned, where `ctxs` lets go of it before its resources
    /// are detached.
    made: std::collections::HashSet<u32>,
    kms: Kms,
}

/// A resource as `stats` sees it, which holds nothing of the resource but its
/// attachment record.
struct Tracked {
    res: Weak<Resource>,
    size: u64,
    attached: Arc<Mutex<Attached>>,
}

pub struct Device {
    gpu: Arc<dyn GpuBackend>,
    /// The screen the backend gives Android, which the KMS mode, connector and plane
    /// describe.
    display: gpu::Display,
    phys: Arc<PhysMem>,
    /// Bit i set when capset i exists. Cached: probing virgl on this renderer logs an error.
    capsets: u64,
    inner: Mutex<Inner>,
}

impl Device {
    pub fn new(gpu: Arc<dyn GpuBackend>, phys: Arc<PhysMem>) -> Arc<Device> {
        let dev = Arc::new(Device {
            gpu: gpu.clone(),
            display: gpu.display(),
            phys,
            capsets: capset_mask(gpu.as_ref()),
            inner: Mutex::new(Inner {
                next_res: 0,
                next_ctx: 0,
                next_fence: 0,
                resources: HashMap::new(),
                fences: HashMap::new(),
                ctxs: HashMap::new(),
                made: std::collections::HashSet::new(),
                kms: Kms { fbs: HashMap::new(), blobs: HashMap::new(), next_fb: 1000, next_blob: 2000, fb: 0, crtc_active: false, seq: 0 },
            }),
        });
        *DEVICE.lock().unwrap() = Arc::downgrade(&dev);
        let weak = Arc::downgrade(&dev);
        gpu.set_fence_handler(Arc::new(move |f| {
            if let Some(d) = weak.upgrade() {
                d.on_fence(f);
            }
        }));
        dev
    }

    pub fn publish(&self, dev: &dyn FileSystem, sys: &dyn FileSystem) {
        let root = dev.root().unwrap_or(1);
        let dri = mkdir_p(dev, "dri");
        // The vendor's ueventd.rc: card0 0660, renderD128 0666, both system:graphics.
        let owner = (crate::kernel::perm::AID_SYSTEM, crate::kernel::perm::AID_GRAPHICS);
        let _ = crate::kernel::perm::device_node(dev, dri, "card0", 0o020660, card_rdev(), owner);
        let _ = crate::kernel::perm::device_node(dev, dri, "renderD128", 0o020666, render_rdev(), owner);
        let _ = root;
        put_file(sys, "class/drm/card0/dev", "226:0\n");
        put_file(sys, "class/drm/card0/uevent", "MAJOR=226\nMINOR=0\nDEVNAME=dri/card0\nDEVTYPE=drm_minor\n");
        put_file(sys, "class/drm/card0/device/uevent", "DRIVER=virtio_gpu\nMODALIAS=virtio:d00000010v00001AF4\n");
        put_file(sys, "class/drm/renderD128/dev", "226:128\n");
        put_file(sys, "class/drm/renderD128/uevent", "MAJOR=226\nMINOR=128\nDEVNAME=dri/renderD128\nDEVTYPE=drm_minor\n");
        put_file(sys, "class/drm/renderD128/device/uevent", "DRIVER=virtio_gpu\nMODALIAS=virtio:d00000010v00001AF4\n");
        put_file(sys, "bus/virtio/drivers/virtio_gpu/uevent", "DRIVER=virtio_gpu\n");
        link_new(sys, "class/drm/card0/device", "driver", "../../../../bus/virtio/drivers/virtio_gpu");
        link_new(sys, "class/drm/renderD128/device", "driver", "../../../../bus/virtio/drivers/virtio_gpu");
        link_new(sys, "dev/char", "226:0", "../../class/drm/card0");
        link_new(sys, "dev/char", "226:128", "../../class/drm/renderD128");
    }

    pub fn open(self: &Arc<Self>, rdev: u64) -> Open {
        Open {
            dev: self.clone(),
            card: block::minor(rdev) == 0,
            st: Mutex::new(OpenSt { ctx: 0, capset: 0, poll_mask: 0, atomic_cap: false }),
            gems: Mutex::new(Gems { next: 1, off: crate::mm::program_page_size(), map: HashMap::new(), by_res: HashMap::new(), prime: HashMap::new() }),
            attaching: Mutex::new(()),
            creating: Mutex::new(()),
            events: Arc::new(Evq { q: Mutex::new(VecDeque::new()) }),
            name: if block::minor(rdev) == 0 { "/dev/dri/card0" } else { "/dev/dri/renderD128" },
            #[cfg(test)]
            on_close: Mutex::new(None),
        }
    }

    fn on_fence(&self, f: Fence) {
        let rec = self.inner.lock().unwrap().fences.remove(&f.fence_id);
        if trace() {
            eprintln!("[drm] fence {} ctx {} ring {} flags {:#x} signaled (known: {})", f.fence_id, f.ctx_id, f.ring_idx, f.flags, rec.is_some());
        }
        let Some(rec) = rec else { return };
        rec.point.signal();
        let watch = self.inner.lock().unwrap().ctxs.get(&rec.ctx).map(|w| (w.ev.clone(), w.mask));
        if let Some((ev, mask)) = watch
            && mask & (1 << rec.ring.min(31)) != 0
            && let Some(ev) = ev.upgrade()
        {
            let mut b = vec![0u8; 16];
            wu32(&mut b, 0, VIRTGPU_EVENT_FENCE);
            wu32(&mut b, 4, 16);
            wu64(&mut b, 8, f.fence_id);
            ev.push(b);
        }
    }

    fn alloc_res(&self) -> u32 {
        let mut g = self.inner.lock().unwrap();
        g.next_res = g.next_res.wrapping_add(1).max(1);
        g.next_res
    }

    fn alloc_fence(&self) -> u64 {
        let mut g = self.inner.lock().unwrap();
        g.next_fence = g.next_fence.wrapping_add(1).max(1);
        g.next_fence
    }

    fn track_res(&self, res: &Arc<Resource>) {
        let mut g = self.inner.lock().unwrap();
        // Now and then, so that the map stays the size of what is alive.
        if g.resources.len().is_power_of_two() {
            g.resources.retain(|_, t| t.res.strong_count() > 0);
        }
        g.resources.insert(res.id, Tracked { res: Arc::downgrade(res), size: res.size, attached: res.attached.clone() });
    }
}

/// What the guest holds of the GPU, for ZEROEMU_GPU_STATS and ZEROEMU_MEMSTAT. Besides
/// the resources alive, it counts those the renderer still has attached to a context
/// that is gone: the renderer keeps a context's pipe, and with it the render thread and
/// all the GL objects of that context, for as long as a resource it attached last lives.
/// It runs on the presenting thread and in a memory dump, so it waits for nothing that
/// waits for the renderer: an attachment record an attach or detach holds across its
/// renderer call is skipped and counted as busy, and if the device itself is held, only
/// the counts kept outside it are given. And it holds no resource, so it never frees one.
/// The device lives as long as the kernel.
pub fn stats() -> Option<String> {
    let dev = DEVICE.lock().unwrap().upgrade()?;
    Some(dev.stats())
}

impl Device {
    /// See `stats`.
    fn stats(&self) -> String {
        // A context is gone if the renderer had destroyed it when this looked: made by then
        // (ids only grow) and no longer in `made`. One being created or closed meanwhile is
        // still in it, and its resources are detached before it leaves.
        const MB: u64 = 1 << 20;
        let counts = format!(
            "gpu objects: {} resources ({} MB), {} handles, {} dma-bufs",
            RES_ALIVE.load(Ordering::Relaxed),
            RES_BYTES.load(Ordering::Relaxed) / MB,
            HANDLES.load(Ordering::Relaxed),
            DMABUFS.load(Ordering::Relaxed)
        );
        let (made, last_made, fbs, records) = {
            let g = match self.inner.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return format!("{counts}; device busy"),
            };
            let records: Vec<(Weak<Resource>, u64, Arc<Mutex<Attached>>)> =
                g.resources.values().filter(|t| t.res.strong_count() > 0).map(|t| (t.res.clone(), t.size, t.attached.clone())).collect();
            (g.made.clone(), g.next_ctx, g.kms.fbs.len(), records)
        };
        let gone = |c: u32| c <= last_made && !made.contains(&c);
        let (mut to_dead, mut dead_bytes, mut on_dead_pipe, mut busy) = (0, 0, 0, 0);
        let mut dead = std::collections::HashSet::new();
        let mut attachments = 0;
        for (res, size, a) in &records {
            let a = match a.try_lock() {
                Ok(a) => a,
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    busy += 1;
                    continue;
                }
            };
            // Freed since: the renderer has let go of it.
            if res.strong_count() == 0 {
                continue;
            }
            attachments += a.ctxs.len();
            let to: Vec<u32> = a.ctxs.iter().copied().filter(|&c| gone(c)).collect();
            if !to.is_empty() {
                to_dead += 1;
                dead_bytes += size;
                dead.extend(to);
            }
            if a.last != 0 && gone(a.last) {
                on_dead_pipe += 1;
            }
        }
        format!(
            "{counts}, {} contexts, {} fbs; renderer attachments {}, {} resources ({} MB) still attached to {} contexts that are gone, {} on a gone context's pipe{}",
            made.len(),
            fbs,
            attachments,
            to_dead,
            dead_bytes / MB,
            dead.len(),
            on_dead_pipe,
            if busy > 0 { format!("; {busy} busy, not counted") } else { String::new() }
        )
    }
}

struct Gems {
    next: u32,
    off: u64,
    map: HashMap<u32, Arc<Gem>>,
    /// The handle each resource in `map` has here, by the resource's id. A file has one
    /// handle to a buffer, however often it imports it (drm_gem_prime_fd_to_handle,
    /// drivers/gpu/drm/drm_prime.c): minigbm imports each plane of a picture by itself
    /// and refuses the picture unless every plane gave the same handle.
    by_res: HashMap<u32, u32>,
    /// The dma-bufs of the handles that were exported or imported, which keep them, with
    /// their name and access mode, once their descriptors are closed.
    prime: HashMap<u32, DmaBuf>,
}

impl Gems {
    fn alloc_off(&mut self, size: u64) -> u64 {
        let off = self.off;
        self.off = off + size.next_multiple_of(crate::mm::program_page_size());
        off
    }

    fn insert(&mut self, res: Arc<Resource>) -> (u32, Arc<Gem>) {
        let handle = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        let gem = Arc::new(Gem { mmap_off: self.alloc_off(res.size), res });
        self.map.insert(handle, gem.clone());
        self.by_res.insert(gem.res.id, handle);
        HANDLES.fetch_add(1, Ordering::Relaxed);
        (handle, gem)
    }

    /// The handle's dma-buf, made if its buffer has none, and whether this is the first
    /// export or import of the handle.
    fn export(&mut self, handle: u32, access: u32) -> Result<(DmaBuf, bool), i64> {
        let gem = self.map.get(&handle).ok_or(ENOENT)?;
        let new = !self.prime.contains_key(&handle);
        Ok((self.prime.entry(handle).or_insert_with(|| DmaBuf::of_gem(gem, access)).clone(), new))
    }

    /// The handle's object and dma-buf, for the caller to drop without this locked: the
    /// last hold on a buffer waits for the renderer.
    fn remove(&mut self, handle: u32) -> Option<(Arc<Gem>, Option<DmaBuf>)> {
        let gem = self.map.remove(&handle)?;
        HANDLES.fetch_sub(1, Ordering::Relaxed);
        self.by_res.remove(&gem.res.id);
        Some((gem, self.prime.remove(&handle)))
    }
}

impl Drop for Gems {
    fn drop(&mut self) {
        HANDLES.fetch_sub(self.map.len() as u64, Ordering::Relaxed);
    }
}

struct OpenSt {
    ctx: u32,
    capset: u32,
    poll_mask: u32,
    atomic_cap: bool,
}

pub struct Open {
    dev: Arc<Device>,
    card: bool,
    st: Mutex<OpenSt>,
    gems: Mutex<Gems>,
    /// Held while a handle comes or goes together with the renderer attachment that
    /// follows it, and while an execbuffer looks its objects up and attaches them, so that
    /// the renderer's attachments are always those of the handles this file has: a close
    /// can't detach an object an import on another thread has just given a handle again,
    /// and an execbuffer can't attach one whose last handle a close has just let go of,
    /// which nothing would detach. A create needs no hold: nothing can reach its object
    /// before its handle is in. The file's context is read under it, as CONTEXT_INIT may
    /// publish one meanwhile. Order: this, then `st` or `gems` (neither held across a
    /// renderer call, so that other ioctls' lookups don't wait for the renderer) or the
    /// resource's `attached`, then the renderer's own locks. The device's lock is never taken under
    /// it, and the renderer's fence callbacks, which take that, take none of these.
    attaching: Mutex<()>,
    /// Held while CONTEXT_INIT checks the file has no context, creates one and publishes
    /// it, as Linux holds `vfpriv->context_lock` (virtio_gpu_context_init_ioctl,
    /// virtgpu_ioctl.c): two threads that both saw none made two, and the file kept and
    /// destroyed only one. A lock of its own, not `attaching`, as it is held across
    /// taking the device's lock, which `attaching` never is, and so that an import or
    /// close doesn't wait for a context the renderer is creating. Order: this, then `st`
    /// or the device's lock, one at a time, then the renderer's own locks; nothing takes
    /// it holding another lock.
    creating: Mutex<()>,
    events: Arc<Evq>,
    name: &'static str,
    /// Called as GEM_CLOSE is about to take `attaching`, for tests that publish a context
    /// only once a close has got there.
    #[cfg(test)]
    on_close: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Drop for Open {
    fn drop(&mut self) {
        let ctx = self.st.lock().unwrap().ctx;
        let me = self as *const Open as usize;
        let mut k = self.dev.inner.lock().unwrap();
        if ctx != 0 {
            k.ctxs.remove(&ctx);
        }
        // As Linux does when a file goes: a composer that dies leaves no framebuffers.
        let mine: Vec<u32> = k.kms.fbs.iter().filter(|(_, f)| f.owner == me).map(|(id, _)| *id).collect();
        let gone: Vec<Fb> = mine.iter().filter_map(|id| k.kms.fbs.remove(id)).collect();
        if mine.contains(&k.kms.fb) {
            k.kms.fb = 0;
        }
        // Not under this lock: the last hold on a resource waits for the renderer,
        // whose fence callbacks take it.
        drop(k);
        drop(gone);
        // As Linux closes a file (drm_release): its handles first, each detaching its
        // object from the file's context (see Resource::detach), then the context.
        let gems = self.gems.get_mut().unwrap_or_else(|p| p.into_inner());
        let (map, prime) = (std::mem::take(&mut gems.map), std::mem::take(&mut gems.prime));
        HANDLES.fetch_sub(map.len() as u64, Ordering::Relaxed);
        for g in map.values() {
            g.res.detach(ctx);
        }
        drop((map, prime));
        if ctx != 0 {
            self.dev.gpu.context_destroy(ctx);
            self.dev.inner.lock().unwrap().made.remove(&ctx);
        }
    }
}

impl Open {
    pub fn path(&self) -> &'static str {
        self.name
    }

    pub fn rdev(&self) -> u64 {
        if self.card { card_rdev() } else { render_rdev() }
    }

    /// What a poller or reader of this file's events watches.
    pub fn key(&self) -> usize {
        self.events.key()
    }

    pub fn poll_bits(&self) -> u16 {
        // POLLIN when a fence or flip event is queued; the node is always writable.
        (if self.events.ready() { 1 } else { 0 }) | 4
    }

    pub fn read_events(&self, t: &Thread, max: usize, nonblock: bool) -> Result<Vec<u8>, i64> {
        loop {
            let seen = EVENTS.watch_key(self.events.key());
            if let Some(b) = self.events.take(max)? {
                return Ok(b);
            }
            if nonblock {
                return Err(EAGAIN);
            }
            if t.interrupted() {
                return Err(ERESTARTSYS);
            }
            EVENTS.wait(seen, POLL);
        }
    }

    pub fn mmap(&self, offset: u64, len: u64) -> Result<Backing, i64> {
        let gems = self.gems.lock().unwrap();
        let gem = gems
            .map
            .values()
            .find(|g| offset >= g.mmap_off && offset - g.mmap_off < g.res.size.next_multiple_of(crate::mm::program_page_size()))
            .cloned()
            .ok_or(EINVAL)?;
        let delta = offset - gem.mmap_off;
        drop(gems);
        gem.res.backing(delta, len)
    }

    fn gem(&self, handle: u32) -> Result<Arc<Gem>, i64> {
        self.gems.lock().unwrap().map.get(&handle).cloned().ok_or(ENOENT)
    }
}

/// ZEROEMU_DRM_TRACE=1 logs every DRM ioctl and fence.
fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("ZEROEMU_DRM_TRACE").is_some())
}

pub fn ioctl(o: &Open, cmd: u64, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let span = super::trace::enabled().then(|| {
        let (pid, tid) = io.ids();
        super::trace::guest_span(pid, tid, &format!("drm {}", ioctl_name(cmd)))
    });
    let r = dispatch(o, cmd, arg, io);
    drop(span);
    let shown = match &r {
        Ok(v) => v.to_string(),
        Err(e) => format!("-{e}"),
    };
    if trace() {
        eprintln!("[drm] {} {} = {shown}", io.comm(), ioctl_name(cmd));
    }
    r
}

fn ioctl_name(cmd: u64) -> String {
    let (t, n) = (ioc_type(cmd), ioc_nr(cmd));
    if t == b'd' as u32 {
        let name = match n {
            0x00 => "VERSION",
            0x01 => "GET_UNIQUE",
            0x02 => "GET_MAGIC",
            0x07 => "SET_VERSION",
            0x09 => "GEM_CLOSE",
            0x0a => "GEM_FLINK",
            0x0b => "GEM_OPEN",
            0x0c => "GET_CAP",
            0x0d => "SET_CLIENT_CAP",
            0x11 => "AUTH_MAGIC",
            0x1e => "SET_MASTER",
            0x1f => "DROP_MASTER",
            0x2d => "PRIME_HANDLE_TO_FD",
            0x2e => "PRIME_FD_TO_HANDLE",
            0x3a => "WAIT_VBLANK",
            0x3b => "CRTC_GET_SEQUENCE",
            0x41 => "VIRTGPU_MAP",
            0x42 => "VIRTGPU_EXECBUFFER",
            0x43 => "VIRTGPU_GETPARAM",
            0x44 => "VIRTGPU_RESOURCE_CREATE",
            0x45 => "VIRTGPU_RESOURCE_INFO",
            0x46 => "VIRTGPU_TRANSFER_FROM_HOST",
            0x47 => "VIRTGPU_TRANSFER_TO_HOST",
            0x48 => "VIRTGPU_WAIT",
            0x49 => "VIRTGPU_GET_CAPS",
            0x4a => "VIRTGPU_RESOURCE_CREATE_BLOB",
            0x4b => "VIRTGPU_CONTEXT_INIT",
            0xa0 => "MODE_GETRESOURCES",
            0xa1 => "MODE_GETCRTC",
            0xa2 => "MODE_SETCRTC",
            0xa6 => "MODE_GETENCODER",
            0xa7 => "MODE_GETCONNECTOR",
            0xaa => "MODE_GETPROPERTY",
            0xac => "MODE_GETPROPBLOB",
            0xaf => "MODE_RMFB",
            0xb0 => "MODE_PAGE_FLIP",
            0xb2 => "MODE_CREATE_DUMB",
            0xb3 => "MODE_MAP_DUMB",
            0xb4 => "MODE_DESTROY_DUMB",
            0xb5 => "MODE_GETPLANERESOURCES",
            0xb6 => "MODE_GETPLANE",
            0xb8 => "MODE_ADDFB2",
            0xb9 => "MODE_OBJ_GETPROPERTIES",
            0xbc => "MODE_ATOMIC",
            0xbd => "MODE_CREATEPROPBLOB",
            0xbe => "MODE_DESTROYPROPBLOB",
            _ => return format!("DRM_{n:#x}"),
        };
        return name.into();
    }
    format!("ioctl({t:#x},{n:#x})")
}

fn dispatch(o: &Open, cmd: u64, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    if ioc_type(cmd) != b'd' as u32 {
        return Err(ENOTTY);
    }
    match ioc_nr(cmd) {
        0x00 => version(arg, io),
        0x01 => unique(arg, io),
        0x02 => magic(arg, io),
        0x07 | 0x1e | 0x1f | 0x11 => Ok(0), // SET_VERSION, master, AUTH_MAGIC
        0x09 => gem_close(o, arg, io),
        0x0c => get_cap(arg, io),
        0x0d => set_client_cap(o, arg, io),
        0x2d => prime_handle_to_fd(o, arg, io),
        0x2e => prime_fd_to_handle(o, arg, io),
        0x3a => wait_vblank(o, arg, io),
        0x3b => crtc_sequence(o, arg, io),
        0x41 => virt_map(o, arg, io),
        0x42 => virt_exec(o, cmd, arg, io),
        0x43 => virt_getparam(o, arg, io),
        0x44 => virt_res_create(o, arg, io),
        0x45 => virt_res_info(o, arg, io),
        0x46 | 0x47 => virt_transfer(o, cmd, arg, io),
        0x48 => virt_wait(o, arg, io),
        0x49 => virt_get_caps(o, arg, io),
        0x4a => virt_create_blob(o, arg, io),
        0x4b => virt_context_init(o, arg, io),
        0xa0 => mode_resources(o, arg, io),
        0xa1 => mode_getcrtc(o, arg, io),
        0xa2 => mode_setcrtc(o, arg, io),
        0xa6 => mode_encoder(o, arg, io),
        0xa7 => mode_connector(o, arg, io),
        0xaa => mode_property(o, arg, io),
        0xac => mode_blob_get(o, arg, io),
        0xaf => mode_rmfb(o, arg, io),
        0xb0 => mode_page_flip(o, arg, io),
        0xb2 => mode_create_dumb(o, arg, io),
        0xb3 => mode_map_dumb(o, arg, io),
        0xb4 => gem_close(o, arg, io),
        0xb5 => mode_plane_res(o, arg, io),
        0xb6 => mode_plane(o, arg, io),
        0xb8 => mode_addfb2(o, arg, io),
        0xb9 => mode_obj_props(o, arg, io),
        0xbc => mode_atomic(o, arg, io),
        0xbd => mode_blob_create(o, arg, io),
        0xbe => mode_blob_destroy(o, arg, io),
        _ => Err(ENOTTY),
    }
}

fn load(io: &mut dyn Io, arg: u64, cmd: u64, min: usize) -> Result<Vec<u8>, i64> {
    // Callers pass either a full ioctl command or just its number. A bare
    // number has a zero size field. A shorter guest struct (an older uapi)
    // is zero-extended so fields it doesn't have stay 0.
    let sized = ioc_size(cmd);
    if sized == 0 {
        return io.read_mem(arg, min);
    }
    let mut b = io.read_mem(arg, sized.min(4096))?;
    if b.len() < min {
        b.resize(min, 0);
    }
    Ok(b)
}

fn store(io: &mut dyn Io, arg: u64, buf: &[u8]) -> Result<(), i64> {
    io.write_mem(arg, buf)
}

fn version(arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    // LP64 drm_version: 3xi32, pad4, then (len, ptr) three times. 64 bytes.
    let mut b = io.read_mem(arg, 64)?;
    wu32(&mut b, 0, 0);
    wu32(&mut b, 4, 1);
    wu32(&mut b, 8, 0);
    copy_str(io, &mut b, 16, "virtio_gpu")?;
    copy_str(io, &mut b, 32, "0")?;
    copy_str(io, &mut b, 48, "zeroemu virtio GPU")?;
    store(io, arg, &b)?;
    Ok(0)
}

fn copy_str(io: &mut dyn Io, b: &mut [u8], len_at: usize, text: &str) -> Result<(), i64> {
    let want = ru64(b, len_at) as usize;
    let ptr = ru64(b, len_at + 8);
    let n = text.len().min(want);
    if ptr != 0 && n > 0 {
        io.write_mem(ptr, &text.as_bytes()[..n])?;
    }
    wu64(b, len_at, text.len() as u64);
    Ok(())
}

fn unique(arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let mut b = io.read_mem(arg, 16)?;
    copy_str(io, &mut b, 0, "virtio_gpu")?;
    store(io, arg, &b)?;
    Ok(0)
}

fn magic(arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let mut b = io.read_mem(arg, 4)?;
    wu32(&mut b, 0, 1);
    store(io, arg, &b)?;
    Ok(0)
}

fn get_cap(arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let mut b = io.read_mem(arg, 16)?;
    let cap = ru64(&b, 0);
    let value = match cap {
        0x1 => 1,                               // DUMB_BUFFER
        0x2 => 1,                               // VBLANK_HIGH_CRTC
        0x3 => 32,                              // DUMB_PREFERRED_DEPTH
        0x4 => 0,                               // DUMB_PREFER_SHADOW
        0x5 => 3,                               // PRIME import|export
        0x6 => 1,                               // TIMESTAMP_MONOTONIC
        0x10 => 1,                              // ADDFB2_MODIFIERS
        0x12 => 1,                              // CRTC_IN_VBLANK_EVENT
        0x13 | 0x14 => 0,                       // SYNCOBJ / TIMELINE: not provided
        _ => return Err(EINVAL),
    };
    wu64(&mut b, 8, value);
    store(io, arg, &b)?;
    Ok(0)
}

fn set_client_cap(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let b = io.read_mem(arg, 16)?;
    match ru64(&b, 0) {
        2 => {} // UNIVERSAL_PLANES: the one primary plane is always there
        3 => o.st.lock().unwrap().atomic_cap = ru64(&b, 8) != 0,
        1 | 4 | 5 => {}
        _ => return Err(EINVAL),
    }
    Ok(0)
}

fn gem_close(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let b = io.read_mem(arg, 4)?;
    #[cfg(test)]
    if let Some(f) = o.on_close.lock().unwrap().clone() {
        f();
    }
    let _attaching = o.attaching.lock().unwrap();
    // Read under `attaching`: one read before could be 0 for a buffer made before
    // CONTEXT_INIT that an execbuffer then attached to the new context, and detach nothing.
    let ctx = o.st.lock().unwrap().ctx;
    let gone = o.gems.lock().unwrap().remove(ru32(&b, 0)).ok_or(EINVAL)?;
    gone.0.res.detach(ctx);
    Ok(0)
}

fn prime_handle_to_fd(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let mut b = io.read_mem(arg, 12)?;
    let (handle, flags) = (ru32(&b, 0), ru32(&b, 4));
    if flags & !(O_CLOEXEC_FLAG | DRM_RDWR) != 0 {
        return Err(EINVAL);
    }
    let (dma, new) = o.gems.lock().unwrap().export(handle, flags & O_ACCMODE_FLAGS)?;
    let fd = io.add_dma(dma, flags & O_CLOEXEC_FLAG != 0).inspect_err(|_| {
        // No descriptor, no export: the next one sets the access mode.
        let undone = new.then(|| o.gems.lock().unwrap().prime.remove(&handle));
        drop(undone);
    })?;
    wu32(&mut b, 8, fd as u32);
    store(io, arg, &b)?;
    Ok(0)
}

fn prime_fd_to_handle(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let mut b = io.read_mem(arg, 12)?;
    let dma = io.dma_of(ru32(&b, 8) as i32 as i64)?;
    // Another exporter's memory: virtio-gpu takes none (virtgpu_gem_prime_import_sg_table).
    let Exported::Gem(gem) = &dma.0.mem else { return Err(ENODEV) };
    let attaching = o.attaching.lock().unwrap();
    let known = o.gems.lock().unwrap().by_res.get(&gem.res.id).copied();
    let handle = match known {
        Some(handle) => handle,
        None => {
            let ctx = o.st.lock().unwrap().ctx;
            gem.res.attach(ctx);
            let mut gems = o.gems.lock().unwrap();
            let (handle, _) = gems.insert(gem.res.clone());
            gems.prime.insert(handle, dma.clone());
            handle
        }
    };
    drop(attaching);
    wu32(&mut b, 0, handle);
    store(io, arg, &b)?;
    Ok(0)
}

fn capset_mask(gpu: &dyn GpuBackend) -> u64 {
    let mut m = 0u64;
    for id in [gpu::CAPSET_VIRGL, gpu::CAPSET_VIRGL2, gpu::CAPSET_GFXSTREAM_VULKAN, gpu::CAPSET_GFXSTREAM_GLES, gpu::CAPSET_GFXSTREAM_COMPOSER] {
        if id < 64 && gpu.capset_info(id).is_some() {
            m |= 1u64 << id;
        }
    }
    m
}

fn virt_getparam(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let b = io.read_mem(arg, 16)?;
    let param = ru64(&b, 0);
    let ptr = ru64(&b, 8);
    let mask = o.dev.capsets;
    let value = match param {
        1 => u64::from(mask & (1 << 1 | 1 << 3 | 1 << 8) != 0), // 3D_FEATURES
        2..=6 => 1, // capset fix, blob, host visible, cross device, context init
        7 => mask,                                              // SUPPORTED_CAPSET_IDs
        _ => return Err(EINVAL),
    };
    if ptr != 0 {
        io.write_mem(ptr, &value.to_le_bytes())?;
    }
    Ok(0)
}

fn virt_get_caps(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let b = load(io, arg, 0x49, 24)?;
    let id = ru32(&b, 0);
    let ver = ru32(&b, 4);
    let addr = ru64(&b, 8);
    let size = ru32(&b, 16) as usize;
    if o.dev.capsets & (1u64 << id.min(63)) == 0 {
        return Err(EINVAL);
    }
    let caps = o.dev.gpu.capset(id, ver);
    let n = size.min(caps.len());
    if addr != 0 && n > 0 {
        io.write_mem(addr, &caps[..n])?;
    }
    Ok(0)
}

fn virt_context_init(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let _creating = o.creating.lock().unwrap();
    if o.st.lock().unwrap().ctx != 0 {
        return Err(EEXIST);
    }
    let b = io.read_mem(arg, 16)?;
    let n = ru32(&b, 0) as usize;
    let ptr = ru64(&b, 8);
    if n > 16 {
        return Err(EINVAL);
    }
    let raw = if n == 0 { Vec::new() } else { io.read_mem(ptr, n * 16)? };
    let mut capset = 0u32;
    let mut rings = 0u32;
    let mut mask = 0u32;
    let mut name = "zeroemu".to_string();
    for i in 0..n {
        let param = ru64(&raw, i * 16);
        let value = ru64(&raw, i * 16 + 8);
        match param {
            1 => capset = value as u32, // CAPSET_ID
            2 => rings = value as u32,
            3 => mask = value as u32,
            4 => {
                // DEBUG_NAME is a guest pointer.
                if value != 0 {
                    let bytes = io.read_mem(value, 64).unwrap_or_default();
                    let end = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
                    if end > 0 {
                        name = String::from_utf8_lossy(&bytes[..end]).into_owned();
                    }
                }
            }
            _ => return Err(EINVAL),
        }
    }
    if capset != 0 && o.dev.capsets & (1u64 << capset.min(63)) == 0 {
        return Err(EINVAL);
    }
    if rings > 64 {
        return Err(EINVAL);
    }
    let mut g = o.dev.inner.lock().unwrap();
    g.next_ctx = g.next_ctx.wrapping_add(1).max(1);
    let ctx = g.next_ctx;
    g.made.insert(ctx);
    drop(g);
    if let Err(e) = o.dev.gpu.context_create(ctx, &name, capset) {
        o.dev.inner.lock().unwrap().made.remove(&ctx);
        return Err(e);
    }
    // The fence watch first: another ioctl uses the context once it sees it in `st`, and
    // a fence it makes there that signals before the watch is in sends no event.
    o.dev.inner.lock().unwrap().ctxs.insert(ctx, Watch { ev: Arc::downgrade(&o.events), mask });
    {
        let mut st = o.st.lock().unwrap();
        st.ctx = ctx;
        st.capset = capset;
        st.poll_mask = mask;
    }
    let _ = rings;
    Ok(0)
}

fn guest_backing(phys: &Arc<PhysMem>, size: u64) -> Result<(Arc<crate::mm::SharedObject>, gpu::Iov), i64> {
    let obj = crate::mm::SharedObject::new(phys.clone());
    let pages = size.div_ceil(phys::PAGE) as usize;
    let mut iov: gpu::Iov = Vec::new();
    for i in 0..pages {
        let gpa = obj.frame(i)?;
        let n = (phys::PAGE as usize).min(size as usize - i * phys::PAGE as usize);
        let host = phys.host(gpa);
        // Frames come in blocks that are contiguous on the host too: one entry for each
        // run rather than each page, as the renderer walks the list from the start on
        // every transfer (VirtioGpuResource::TransferWithIov).
        match iov.last_mut() {
            Some((p, len)) if p.wrapping_add(*len) == host => *len += n,
            _ => iov.push((host, n)),
        }
    }
    Ok((obj, iov))
}

/// `ctx` is the context it was created attached to, if any; `image` its declared image
/// (see `Resource::image`).
/// A resource with neither guest pages nor host memory gets its guest pages on first use.
fn new_res(dev: &Device, id: u32, size: u64, blob_mem: u32, guest: Option<Arc<crate::mm::SharedObject>>, ctx: u32, image: Option<(u32, u32, u64)>) -> Arc<Resource> {
    RES_ALIVE.fetch_add(1, Ordering::Relaxed);
    RES_BYTES.fetch_add(size, Ordering::Relaxed);
    Arc::new(Resource {
        id,
        size,
        blob_mem,
        lazy: guest.is_none() && blob_mem == 0,
        image,
        guest: Mutex::new(guest),
        mapped: Mutex::new(Weak::new()),
        mapped_once: AtomicBool::new(false),
        attached: Arc::new(Mutex::new(if ctx == 0 { Attached::default() } else { Attached { ctxs: vec![ctx], last: ctx } })),
        dma: Mutex::new(Weak::new()),
        gpu: dev.gpu.clone(),
        phys: dev.phys.clone(),
    })
}

/// A resource that is a context's pipe to its render thread, which carries the guest's
/// GLES stream, as the renderer tells them apart (GetResourceType): a PIPE_BUFFER bound
/// VIRGL_BIND_CUSTOM.
fn is_pipe(args: &Resource3d) -> bool {
    const PIPE_BUFFER: u32 = 0;
    const VIRGL_BIND_CUSTOM: u32 = 1 << 17;
    args.target == PIPE_BUFFER && args.bind == VIRGL_BIND_CUSTOM
}

/// The bytes a pixel of a packed virgl format takes, as the renderer works out what a
/// transfer touches (GetTransferSize). Four for any format not listed, which is what
/// zeroemu took for every format before it honoured the guest's size.
fn bytes_per_pixel(virgl_format: u32) -> u32 {
    match virgl_format {
        64 => 1,                // R8_UNORM, which pipes and blobs are made as
        7 | 16 | 48 | 65 => 2,  // B5G6R5, Z16, R16, R8G8
        66 => 3,                // R8G8B8
        94 | 126 => 8,          // R16G16B16A16_FLOAT, Z32_FLOAT_S8X24_UINT
        _ => 4,
    }
}

/// The bytes a transfer of a whole image of a virgl format touches in the renderer's copy
/// of the guest pages, as the renderer works it out (GetTransferSize in the SDK's 37.1.11
/// library, the same layouts as upstream's virgl_format_to_total_xfer_len in
/// VirtioGpuFormatUtils.h): rows of `bytes_per_pixel` for a packed format, and for the
/// YUV formats a luma plane and chroma planes half its height, NV12 and P010 one of
/// interleaved pairs, YV12 two of half its width with its luma rows padded to a multiple
/// of 32 pixels. The renderer transfers no other format, which gets four bytes a pixel.
fn image_size(virgl_format: u32, width: u32, height: u32) -> Option<u64> {
    const YV12: u32 = 163;
    const NV12: u32 = 166;
    const P010: u32 = 314;
    let (w, h) = (width as u64, height as u64);
    // (bytes of a luma row, bytes of all the chroma rows of one luma row pair)
    let (luma, chroma) = match virgl_format {
        NV12 => (w, w),
        P010 => (2 * w, 2 * w),
        YV12 => (w.next_multiple_of(32), w.next_multiple_of(32)),
        f => return (bytes_per_pixel(f) as u64).checked_mul(w)?.checked_mul(h),
    };
    luma.checked_mul(h)?.checked_add(chroma.checked_mul(h / 2)?)
}

fn virt_res_create(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let mut b = load(io, arg, 0x44, 56)?;
    let width = ru32(&b, 12);
    let height = ru32(&b, 16);
    let depth = ru32(&b, 20).max(1);
    let array = ru32(&b, 24).max(1);
    // Checked: a product that wrapped to something small would back the resource with
    // less than the renderer is about to be told it has.
    let least = image_size(ru32(&b, 4), width, height)
        .and_then(|s| s.checked_mul(depth as u64))
        .and_then(|s| s.checked_mul(array as u64))
        .ok_or(EINVAL)?;
    // Refused before it is rounded: a product near u64::MAX rounds up past it, to 0, and
    // the reply could not give it anyway.
    if least > u32::MAX as u64 {
        return Err(EINVAL);
    }
    // The guest's size, as Linux backs the object with (virtio_gpu_resource_create_ioctl,
    // virtgpu_ioctl.c): minigbm and gfxstream's pipes say what they need there. But never
    // less than the renderer may touch, as its transfers are bounded by the resource's
    // format and size alone and run inside this process. Page-aligned, as Linux's object
    // is (drm_gem_shmem_create).
    let size = (ru32(&b, 48) as u64).max(least).next_multiple_of(crate::mm::program_page_size());
    if trace() {
        let (format, bind) = (ru32(&b, 4), ru32(&b, 8));
        eprintln!("[drm] {} res_create format {format} {width}x{height}x{depth} bind {bind:#x} asked {} least {least} size {size}", io.comm(), ru32(&b, 48));
    }
    // The reply and RESOURCE_INFO give the size in 32 bits: 4 GiB would read as none.
    if least == 0 || size > u32::MAX as u64 {
        return Err(EINVAL);
    }
    let id = o.dev.alloc_res();
    let args = Resource3d {
        handle: id,
        target: ru32(&b, 0),
        format: ru32(&b, 4),
        bind: ru32(&b, 8),
        width,
        height,
        depth,
        array_size: array,
        last_level: ru32(&b, 28),
        nr_samples: ru32(&b, 32),
        flags: ru32(&b, 36),
    };
    // A pipe is written from the start. Anything else gets its guest pages when first
    // mapped or transferred (Resource::guest_pages).
    let pipe = is_pipe(&args);
    let (guest, iov) = if pipe {
        let (g, iov) = guest_backing(&o.dev.phys, size)?;
        (Some(g), iov)
    } else {
        (None, Vec::new())
    };
    // Opening a handle attaches the object to the file's context (drm_gem_handle_create).
    let ctx = o.st.lock().unwrap().ctx;
    o.dev.gpu.resource_create(&args, iov, ctx)?;
    let res = new_res(&o.dev, id, size, 0, guest, ctx, (!pipe).then_some((width, height, depth as u64 * array as u64)));
    o.dev.track_res(&res);
    let (handle, _) = o.gems.lock().unwrap().insert(res);
    wu32(&mut b, 40, handle);
    wu32(&mut b, 44, id);
    // Linux writes back only the two handles (virtio_gpu_resource_create_ioctl). The size
    // is the object's, never less than the guest asked, which gfxstream's guest library
    // maps (LinuxVirtGpuDevice::createResource). The stride is left as the guest gave it:
    // neither that library nor minigbm reads it back, and one row's bytes don't describe
    // a planar format.
    wu32(&mut b, 48, size as u32);
    store(io, arg, &b)?;
    Ok(0)
}

fn virt_create_blob(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let mut b = load(io, arg, 0x4a, 48)?;
    let mem = ru32(&b, 0);
    let flags = ru32(&b, 4);
    let size = ru64(&b, 16);
    let cmd_size = ru32(&b, 28) as usize;
    let cmd_ptr = ru64(&b, 32);
    let blob_id = ru64(&b, 40);
    if size == 0 || size > (1 << 32) || !matches!(mem, gpu::BLOB_MEM_GUEST | gpu::BLOB_MEM_HOST3D | gpu::BLOB_MEM_HOST3D_GUEST) {
        return Err(EINVAL);
    }
    let (guest, iov) = if mem == gpu::BLOB_MEM_HOST3D {
        (None, Vec::new())
    } else {
        let (g, iov) = guest_backing(&o.dev.phys, size)?;
        (Some(g), iov)
    };
    let ctx = o.st.lock().unwrap().ctx;
    let cmd = if cmd_size > 0 {
        if ctx == 0 {
            return Err(EINVAL);
        }
        io.read_mem(cmd_ptr, cmd_size.min(16 << 20))?
    } else {
        Vec::new()
    };
    let id = o.dev.alloc_res();
    let blob = Blob { blob_mem: mem, blob_flags: flags, blob_id, size };
    // Host blobs have no guest pages.
    o.dev.gpu.resource_create_blob(ctx, id, &blob, iov, &cmd)?;
    let res = new_res(&o.dev, id, size, mem, guest, ctx, None);
    o.dev.track_res(&res);
    let (handle, _) = o.gems.lock().unwrap().insert(res);
    wu32(&mut b, 8, handle);
    wu32(&mut b, 12, id);
    store(io, arg, &b)?;
    Ok(0)
}

fn virt_map(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let mut b = load(io, arg, 0x41, 16)?;
    let gem = o.gem(ru32(&b, 8))?;
    wu64(&mut b, 0, gem.mmap_off);
    store(io, arg, &b)?;
    Ok(0)
}

fn virt_res_info(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let mut b = load(io, arg, 0x45, 16)?;
    let gem = o.gem(ru32(&b, 0))?;
    if trace() {
        eprintln!("[drm] {} res_info gem {} -> res {} size {}", io.comm(), ru32(&b, 0), gem.res.id, gem.res.size);
    }
    wu32(&mut b, 4, gem.res.id);
    wu32(&mut b, 8, gem.res.size as u32);
    wu32(&mut b, 12, gem.res.blob_mem);
    store(io, arg, &b)?;
    Ok(0)
}

fn virt_transfer(o: &Open, cmd: u64, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let b = load(io, arg, cmd, 44)?;
    let gem = o.gem(ru32(&b, 0))?;
    let t = Transfer {
        ctx_id: o.st.lock().unwrap().ctx,
        level: ru32(&b, 28),
        stride: ru32(&b, 36),
        layer_stride: ru32(&b, 40),
        bx: Box3 { x: ru32(&b, 4), y: ru32(&b, 8), z: ru32(&b, 12), w: ru32(&b, 16), h: ru32(&b, 20), d: ru32(&b, 24) },
        offset: ru32(&b, 32) as u64,
    };
    if trace() {
        let dir = if ioc_nr(cmd) == 0x46 { "FROM_HOST" } else { "TO_HOST" };
        eprintln!("[drm] {} xfer {dir} res {} {}x{} at {},{} off {} size {}", io.comm(), gem.res.id, t.bx.w, t.bx.h, t.bx.x, t.bx.y, t.offset, gem.res.size);
    }
    // A pipe transfer moves bytes [x, x + w) of the renderer's copy of the guest pages,
    // which is the resource's size. The SDK's 37.1.11 library checks a read against the
    // copy (ReadFromPipeToLinear) with x + w added in 32 bits, so a sum that wraps
    // passes and the render thread's reply lands past the copy, in this process. A write
    // is checked against the width and the copy as it is taken from the guest's pages
    // (TransferWithIov). No transfer the guest means goes past the resource: a row of
    // any resource is at most its size.
    if t.bx.x as u64 + t.bx.w as u64 > gem.res.size {
        return Err(EINVAL);
    }
    // A transfer of a resource made as an image also stays in the image. The renderer
    // checks the first row against the height, and the last row's end only against its
    // copy of the guest pages (TransferWithIov), which the guest's size can make larger
    // than the image, so a box past the last row would otherwise be taken. Linux leaves it
    // to the host. Level 0's image, as a smaller level's box is within it.
    if let Some((width, height, layers)) = gem.res.image
        && (t.bx.x as u64 + t.bx.w as u64 > width as u64 || t.bx.y as u64 + t.bx.h as u64 > height as u64 || t.bx.z as u64 + t.bx.d as u64 > layers)
    {
        return Err(EINVAL);
    }
    if gem.res.lazy {
        gem.res.guest_pages()?;
    }
    let xfer = if ioc_nr(cmd) == 0x46 { o.dev.gpu.transfer_read(gem.res.id, &t) } else { o.dev.gpu.transfer_write(gem.res.id, &t) };
    if let Err(e) = xfer {
        eprintln!(
            "[drm] transfer res {} ctx {} box {}x{}x{} at {},{},{} level {} stride {} off {} ioctl {} bytes",
            gem.res.id, t.ctx_id, t.bx.w, t.bx.h, t.bx.d, t.bx.x, t.bx.y, t.bx.z, t.level, t.stride, t.offset, ioc_size(cmd)
        );
        return Err(e);
    }
    Ok(0)
}

fn virt_wait(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let b = load(io, arg, 0x48, 8)?;
    o.gem(ru32(&b, 0))?;
    Ok(0) // transfers complete before they return
}

fn virt_exec(o: &Open, cmd: u64, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let ctx = o.st.lock().unwrap().ctx;
    if ctx == 0 {
        return Err(EINVAL);
    }
    // As long as the caller's struct is: ring_idx comes after the first 32 bytes, and
    // an older one doesn't have it.
    let mut b = load(io, arg, cmd, 32)?;
    let flags = ru32(&b, 0);
    let size = ru32(&b, 4) as usize;
    let cmd_ptr = ru64(&b, 8);
    let bos = ru64(&b, 16);
    let nbo = ru32(&b, 24) as usize;
    let fence_fd = ru32(&b, 28) as i32;
    let ring = if flags & EXEC_RING != 0 && b.len() >= 36 { ru32(&b, 32) as u8 } else { 0 };
    if size > (16 << 20) || nbo > 4096 {
        return Err(EINVAL);
    }
    let cmd = if size == 0 { Vec::new() } else { io.read_mem(cmd_ptr, size)? };
    let mut in_fences = Vec::new();
    if flags & EXEC_FENCE_IN != 0 {
        let sync = io.sync_of(fence_fd as i64)?;
        for p in &sync.points {
            if p.fence == 0 && !p.ready() {
                let pp = p.clone();
                io.wait_until(&mut || pp.ready())?;
            } else if p.fence != 0 {
                in_fences.push(p.fence);
            }
        }
    }
    // Held until the renderer has the command, as Linux holds a reference to each object
    // on the command until it completes (virtio_gpu_array_from_handles in
    // virtio_gpu_init_submit_buflist, virtgpu_submit.c, let go in
    // virtio_gpu_dequeue_ctrl_func, virtgpu_vq.c): a close of the last handle on another
    // thread meanwhile can't free a resource the command names. The renderer looks those
    // up while it handles the submit (VirtioGpuFrontend::SubmitCmd), before it returns.
    // Only the lifetime is held, not the attachment: in Linux a close after the lookup
    // queues its detach on the control queue the submit goes to next, so the renderer
    // may see the detach first, and `attaching` is let go of before the submit as well.
    // The context read at the start is the one to attach to, though read outside
    // `attaching`: it is not 0, and a file that has a context keeps it until it closes
    // (CONTEXT_INIT refuses a second).
    let mut named = Vec::with_capacity(nbo);
    if nbo > 0 {
        let raw = io.read_mem(bos, nbo * 4)?;
        let _attaching = o.attaching.lock().unwrap();
        for i in 0..nbo {
            let gem = o.gem(ru32(&raw, i * 4))?;
            gem.res.attach(ctx);
            named.push(gem);
        }
    }
    let submitted = o.dev.gpu.submit(ctx, &cmd, &in_fences);
    // Not before: the last hold on a resource frees it in the renderer.
    drop(named);
    submitted?;
    if flags & EXEC_FENCE_OUT != 0 {
        let fd = make_fence(&o.dev, ctx, ring, io, true)?;
        wu32(&mut b, 28, fd as u32);
        store(io, arg, &b)?;
    }
    Ok(0)
}

fn make_fence(dev: &Device, ctx: u32, ring: u8, io: &mut dyn Io, cloexec: bool) -> Result<i64, i64> {
    let id = dev.alloc_fence();
    let point = SyncPoint::new(id);
    dev.inner.lock().unwrap().fences.insert(id, FenceRec { point: point.clone(), ctx, ring });
    if trace() {
        eprintln!("[drm] fence {id} ctx {ctx} ring {ring} created");
    }
    // As Linux does for contexts made with CONTEXT_INIT: the fence belongs to
    // the context's ring, so it signals after that ring's queued work. Without
    // RING_IDX the renderer puts it on the global timeline, where it signals
    // before the context's rendering is done.
    const FLAG_FENCE: u32 = 1;
    const FLAG_INFO_RING_IDX: u32 = 2;
    let flags = if ctx == 0 { FLAG_FENCE } else { FLAG_FENCE | FLAG_INFO_RING_IDX };
    if let Err(e) = dev.gpu.create_fence(Fence { flags, fence_id: id, ctx_id: ctx, ring_idx: ring }) {
        dev.inner.lock().unwrap().fences.remove(&id);
        point.signal();
        let _ = e;
    }
    io.add_sync(SyncFile { points: vec![point] }, cloexec)
}

fn card(o: &Open) -> Result<(), i64> {
    if o.card { Ok(()) } else { Err(EINVAL) }
}

fn mode_resources(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xa0, 64)?;
    let fbs: Vec<u32> = o.dev.inner.lock().unwrap().kms.fbs.keys().copied().collect();
    write_ids(io, ru64(&b, 0), ru32(&b, 32), &fbs)?;
    write_ids(io, ru64(&b, 8), ru32(&b, 36), &[ID_CRTC])?;
    write_ids(io, ru64(&b, 16), ru32(&b, 40), &[ID_CONN])?;
    write_ids(io, ru64(&b, 24), ru32(&b, 44), &[ID_ENC])?;
    wu32(&mut b, 32, fbs.len() as u32);
    wu32(&mut b, 36, 1);
    wu32(&mut b, 40, 1);
    wu32(&mut b, 44, 1);
    wu32(&mut b, 48, 0);
    wu32(&mut b, 52, 16384);
    wu32(&mut b, 56, 0);
    wu32(&mut b, 60, 16384);
    store(io, arg, &b)?;
    Ok(0)
}

fn write_ids(io: &mut dyn Io, ptr: u64, count: u32, ids: &[u32]) -> Result<(), i64> {
    if ptr == 0 || count < ids.len() as u32 {
        return Ok(());
    }
    let mut raw = Vec::with_capacity(ids.len() * 4);
    for id in ids {
        raw.extend_from_slice(&id.to_le_bytes());
    }
    io.write_mem(ptr, &raw)
}

fn mode_getcrtc(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xa1, 104)?;
    // Not held across the store, which takes the address space's lock, which a thread can
    // hold across a resource's last unmap and so across a renderer call: `stats` takes it.
    let (fb, active) = {
        let k = &o.dev.inner.lock().unwrap().kms;
        (k.fb, k.crtc_active)
    };
    wu32(&mut b, 12, ID_CRTC);
    wu32(&mut b, 16, fb);
    wu32(&mut b, 32, u32::from(active));
    if active {
        b[36..36 + 68].copy_from_slice(&modeinfo(o.dev.display));
    }
    store(io, arg, &b)?;
    Ok(0)
}

fn mode_setcrtc(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let b = load(io, arg, 0xa2, 104)?;
    let fb = ru32(&b, 16);
    let valid = ru32(&b, 32) != 0;
    present(o, if valid { fb } else { 0 }, 0, false)?;
    Ok(0)
}

fn mode_encoder(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xa6, 20)?;
    wu32(&mut b, 0, ID_ENC);
    wu32(&mut b, 4, 5); // VIRTUAL
    wu32(&mut b, 8, ID_CRTC);
    wu32(&mut b, 12, 1); // possible_crtcs bit 0
    wu32(&mut b, 16, 0);
    store(io, arg, &b)?;
    Ok(0)
}

fn mode_connector(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xa7, 80)?;
    let mode = modeinfo(o.dev.display);
    write_bytes(io, ru64(&b, 8), ru32(&b, 32), &mode, 1)?;
    let props = [P_CRTC_ID, P_DPMS, P_LINK];
    let values = [ID_CRTC as u64, 0, 0];
    write_ids(io, ru64(&b, 16), ru32(&b, 36), &props)?;
    write_u64s(io, ru64(&b, 24), ru32(&b, 36), &values)?;
    write_ids(io, ru64(&b, 0), ru32(&b, 40), &[ID_ENC])?;
    wu32(&mut b, 32, 1);
    wu32(&mut b, 36, props.len() as u32);
    wu32(&mut b, 40, 1);
    wu32(&mut b, 44, ID_ENC);
    wu32(&mut b, 48, ID_CONN);
    wu32(&mut b, 52, 15); // VIRTUAL
    wu32(&mut b, 56, 1);
    wu32(&mut b, 60, 1); // CONNECTED
    // Its size in mm at the display's density, as a DRM-mode composer works out xdpi
    // from it (composer3-ranchu's DrmConnector::getDpiX, with
    // androidboot.hardware.hwcomposer.display_finder_mode=drm). The tested image's
    // composer uses its goldfish finder instead, which takes the size, xdpi and rate
    // from the renderer (rcGetFBParam): see docs/KNOWN-GAPS.md.
    let (mm_w, mm_h) = o.dev.display.mm();
    wu32(&mut b, 64, mm_w);
    wu32(&mut b, 68, mm_h);
    store(io, arg, &b)?;
    Ok(0)
}

fn write_bytes(io: &mut dyn Io, ptr: u64, count: u32, one: &[u8], n: u32) -> Result<(), i64> {
    if ptr == 0 || count < n {
        return Ok(());
    }
    io.write_mem(ptr, one)
}

fn write_u64s(io: &mut dyn Io, ptr: u64, count: u32, vals: &[u64]) -> Result<(), i64> {
    if ptr == 0 || count < vals.len() as u32 {
        return Ok(());
    }
    let mut raw = Vec::with_capacity(vals.len() * 8);
    for v in vals {
        raw.extend_from_slice(&v.to_le_bytes());
    }
    io.write_mem(ptr, &raw)
}

struct PropInfo {
    name: &'static str,
    flags: u32,
    values: &'static [u64],
    enums: &'static [(u64, &'static str)],
}

fn prop_info(id: u32) -> Option<PropInfo> {
    const R: &[u64] = &[0, u64::MAX];
    const SIGNED: &[u64] = &[(-1i64) as u64, i32::MAX as u64];
    Some(match id {
        P_TYPE => PropInfo { name: "type", flags: PROP_ENUM | PROP_IMMUTABLE, values: &[], enums: &[(1, "Primary")] },
        P_FB_ID => PropInfo { name: "FB_ID", flags: PROP_ATOMIC | PROP_OBJECT, values: &[OBJ_FB as u64], enums: &[] },
        P_CRTC_ID => PropInfo { name: "CRTC_ID", flags: PROP_ATOMIC | PROP_OBJECT, values: &[OBJ_CRTC as u64], enums: &[] },
        P_CRTC_X => PropInfo { name: "CRTC_X", flags: PROP_ATOMIC | PROP_SIGNED, values: SIGNED, enums: &[] },
        P_CRTC_Y => PropInfo { name: "CRTC_Y", flags: PROP_ATOMIC | PROP_SIGNED, values: SIGNED, enums: &[] },
        P_CRTC_W => PropInfo { name: "CRTC_W", flags: PROP_ATOMIC | PROP_RANGE, values: R, enums: &[] },
        P_CRTC_H => PropInfo { name: "CRTC_H", flags: PROP_ATOMIC | PROP_RANGE, values: R, enums: &[] },
        P_SRC_X => PropInfo { name: "SRC_X", flags: PROP_ATOMIC | PROP_RANGE, values: R, enums: &[] },
        P_SRC_Y => PropInfo { name: "SRC_Y", flags: PROP_ATOMIC | PROP_RANGE, values: R, enums: &[] },
        P_SRC_W => PropInfo { name: "SRC_W", flags: PROP_ATOMIC | PROP_RANGE, values: R, enums: &[] },
        P_SRC_H => PropInfo { name: "SRC_H", flags: PROP_ATOMIC | PROP_RANGE, values: R, enums: &[] },
        P_IN_FENCE => PropInfo { name: "IN_FENCE_FD", flags: PROP_ATOMIC | PROP_SIGNED, values: SIGNED, enums: &[] },
        P_ACTIVE => PropInfo { name: "ACTIVE", flags: PROP_ATOMIC | PROP_RANGE, values: &[0, 1], enums: &[] },
        P_MODE_ID => PropInfo { name: "MODE_ID", flags: PROP_ATOMIC | PROP_BLOB, values: &[], enums: &[] },
        P_OUT_FENCE => PropInfo { name: "OUT_FENCE_PTR", flags: PROP_ATOMIC | PROP_RANGE, values: R, enums: &[] },
        P_DPMS => PropInfo { name: "DPMS", flags: PROP_ENUM, values: &[], enums: &[(0, "On"), (3, "Off")] },
        P_LINK => PropInfo { name: "link-status", flags: PROP_ENUM, values: &[], enums: &[(0, "Good"), (1, "Bad")] },
        _ => return None,
    })
}

fn mode_property(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xaa, 64)?;
    let info = prop_info(ru32(&b, 16)).ok_or(ENOENT)?;
    wu32(&mut b, 20, info.flags);
    b[24..24 + info.name.len()].copy_from_slice(info.name.as_bytes());
    write_u64s(io, ru64(&b, 0), ru32(&b, 56), info.values)?;
    if !info.enums.is_empty() && ru64(&b, 8) != 0 && ru32(&b, 60) >= info.enums.len() as u32 {
        let mut raw = vec![0u8; info.enums.len() * 40];
        for (i, (val, name)) in info.enums.iter().enumerate() {
            wu64(&mut raw, i * 40, *val);
            raw[i * 40 + 8..i * 40 + 8 + name.len()].copy_from_slice(name.as_bytes());
        }
        io.write_mem(ru64(&b, 8), &raw)?;
    }
    wu32(&mut b, 56, info.values.len() as u32);
    wu32(&mut b, 60, info.enums.len() as u32);
    store(io, arg, &b)?;
    Ok(0)
}

fn mode_plane_res(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xb5, 16)?;
    write_ids(io, ru64(&b, 0), ru32(&b, 8), &[ID_PLANE])?;
    wu32(&mut b, 8, 1);
    store(io, arg, &b)?;
    Ok(0)
}

fn mode_plane(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xb6, 32)?;
    let formats = [0x3432_5241u32, 0x3432_4258u32, 0x3432_5242u32, 0x3432_4252u32]; // AR24 XR24 AB24 XB24
    let fb = o.dev.inner.lock().unwrap().kms.fb;
    wu32(&mut b, 0, ID_PLANE);
    wu32(&mut b, 4, ID_CRTC);
    wu32(&mut b, 8, fb);
    wu32(&mut b, 12, 1);
    write_ids(io, ru64(&b, 24), ru32(&b, 20), &formats)?;
    wu32(&mut b, 20, formats.len() as u32);
    store(io, arg, &b)?;
    Ok(0)
}

fn obj_props(id: u32, d: gpu::Display) -> Option<(&'static [u32], Vec<u64>)> {
    let (w, h) = (d.width as u64, d.height as u64);
    match id {
        ID_CONN => Some((&[P_CRTC_ID, P_DPMS, P_LINK], vec![ID_CRTC as u64, 0, 0])),
        ID_CRTC => Some((&[P_ACTIVE, P_MODE_ID, P_OUT_FENCE], vec![1, 0, 0])),
        ID_PLANE => Some((
            &[P_TYPE, P_FB_ID, P_CRTC_ID, P_CRTC_X, P_CRTC_Y, P_CRTC_W, P_CRTC_H, P_SRC_X, P_SRC_Y, P_SRC_W, P_SRC_H, P_IN_FENCE],
            vec![1, 0, ID_CRTC as u64, 0, 0, w, h, 0, 0, w << 16, h << 16, u64::MAX],
        )),
        _ => None,
    }
}

fn mode_obj_props(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xb9, 32)?;
    let id = ru32(&b, 20);
    let (props, mut values) = obj_props(id, o.dev.display).ok_or(ENOENT)?;
    if id == ID_PLANE || id == ID_CRTC {
        let fb = o.dev.inner.lock().unwrap().kms.fb as u64;
        if id == ID_PLANE {
            values[1] = fb;
        }
    }
    write_ids(io, ru64(&b, 0), ru32(&b, 16), props)?;
    write_u64s(io, ru64(&b, 8), ru32(&b, 16), &values)?;
    wu32(&mut b, 16, props.len() as u32);
    store(io, arg, &b)?;
    Ok(0)
}

fn mode_blob_create(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xbd, 16)?;
    let ptr = ru64(&b, 0);
    let len = ru32(&b, 8) as usize;
    if len > (1 << 20) {
        return Err(EINVAL);
    }
    let data = if len == 0 { Vec::new() } else { io.read_mem(ptr, len)? };
    let mut k = o.dev.inner.lock().unwrap();
    k.kms.next_blob += 1;
    let id = k.kms.next_blob;
    k.kms.blobs.insert(id, data);
    drop(k);
    wu32(&mut b, 12, id);
    store(io, arg, &b)?;
    Ok(0)
}

fn mode_blob_get(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xac, 20)?;
    // drm_mode_get_blob: blob_id u32, length u32, data ptr. 16 bytes, callers pass >= 16.
    let id = ru32(&b, 0);
    let data = o.dev.inner.lock().unwrap().kms.blobs.get(&id).cloned().ok_or(ENOENT)?;
    if b.len() >= 16 {
        write_bytes(io, ru64(&b, 8), ru32(&b, 4), &data, 1)?;
        wu32(&mut b, 4, data.len() as u32);
    }
    store(io, arg, &b)?;
    Ok(0)
}

fn mode_blob_destroy(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let b = io.read_mem(arg, 4)?;
    o.dev.inner.lock().unwrap().kms.blobs.remove(&ru32(&b, 0));
    Ok(0)
}

fn mode_addfb2(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xb8, 104)?;
    let handle = ru32(&b, 20); // handles[0], after 5xu32
    let gem = o.gem(handle)?;
    let mut k = o.dev.inner.lock().unwrap();
    k.kms.next_fb += 1;
    let id = k.kms.next_fb;
    k.kms.fbs.insert(id, Fb { res: gem.res.clone(), owner: o as *const Open as usize, width: ru32(&b, 4), height: ru32(&b, 8) });
    drop(k);
    wu32(&mut b, 0, id);
    store(io, arg, &b)?;
    Ok(0)
}

fn mode_rmfb(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let b = io.read_mem(arg, 4)?;
    let id = ru32(&b, 0);
    let mut k = o.dev.inner.lock().unwrap();
    let Some(gone) = k.kms.fbs.remove(&id) else { return Err(ENOENT) };
    if k.kms.fb == id {
        k.kms.fb = 0;
    }
    // Not under this lock: the last hold on a resource waits for the renderer,
    // whose fence callbacks take it.
    drop(k);
    drop(gone);
    Ok(0)
}

fn present(o: &Open, fb: u32, user: u64, event: bool) -> Result<(), i64> {
    // Debugging: ZEROEMU_DUMP_RES=<dir> saves, on every 40th flip, each
    // display-sized resource as the host renderer sees it.
    static DUMP: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    if let Some(dir) = DUMP.get_or_init(|| std::env::var("ZEROEMU_DUMP_RES").ok()) {
        static FLIPS: AtomicU64 = AtomicU64::new(0);
        let n = FLIPS.fetch_add(1, Ordering::Relaxed);
        if n % 40 == 20 && n < 400 {
            let ids: Vec<u32> = o.dev.inner.lock().unwrap().resources.keys().copied().collect();
            let scan = o.dev.inner.lock().unwrap().kms.fbs.get(&fb).map(|f| f.res.id).unwrap_or(0);
            for id in ids {
                if let Some((w, h, px)) = o.dev.gpu.read_pixels(id)
                    && w * h >= 400 * 800
                {
                    let tag = if id == scan { "scanout" } else { "res" };
                    let _ = std::fs::write(format!("{dir}/flip{n:03}_{tag}{id}_{w}x{h}.raw"), px);
                }
            }
        }
    }
    let mut k = o.dev.inner.lock().unwrap();
    if fb != 0 && !k.kms.fbs.contains_key(&fb) {
        return Err(ENOENT);
    }
    let res = fb.checked_sub(0).and_then(|_| k.kms.fbs.get(&fb)).map(|f| f.res.id);
    k.kms.fb = fb;
    k.kms.crtc_active = fb != 0;
    k.kms.seq = k.kms.seq.wrapping_add(1);
    let seq = k.kms.seq;
    drop(k);
    if let Some(id) = res {
        o.dev.gpu.flush(id);
    }
    if event {
        let mut ev = vec![0u8; 32];
        wu32(&mut ev, 0, DRM_EVENT_FLIP);
        wu32(&mut ev, 4, 32);
        wu64(&mut ev, 8, user);
        let ns = now_ns();
        wu32(&mut ev, 16, (ns / 1_000_000_000) as u32);
        wu32(&mut ev, 20, ((ns / 1000) % 1_000_000) as u32);
        wu32(&mut ev, 24, seq);
        wu32(&mut ev, 28, ID_CRTC);
        o.events.push(ev);
    }
    Ok(())
}

fn mode_page_flip(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let b = load(io, arg, 0xb0, 24)?;
    present(o, ru32(&b, 4), ru64(&b, 16), ru32(&b, 8) & PAGE_FLIP_EVENT != 0)?;
    Ok(0)
}

fn mode_create_dumb(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xb2, 32)?;
    let height = ru32(&b, 0);
    let width = ru32(&b, 4);
    let bpp = ru32(&b, 8);
    if width == 0 || height == 0 || bpp == 0 || bpp > 64 {
        return Err(EINVAL);
    }
    let stride = width.saturating_mul(bpp.div_ceil(8));
    let size = (stride as u64).saturating_mul(height as u64);
    if size == 0 || size > (1 << 32) {
        return Err(EINVAL);
    }
    let (guest, iov) = guest_backing(&o.dev.phys, size)?;
    let id = o.dev.alloc_res();
    let args = Resource3d {
        handle: id,
        target: 2,
        format: 1,
        bind: (1 << 1) | (1 << 18),
        width,
        height,
        depth: 1,
        array_size: 1,
        last_level: 0,
        nr_samples: 0,
        flags: 0,
    };
    o.dev.gpu.resource_create(&args, iov, 0)?;
    let res = new_res(&o.dev, id, size, 0, Some(guest), 0, None);
    o.dev.track_res(&res);
    let (handle, _) = o.gems.lock().unwrap().insert(res);
    wu32(&mut b, 16, handle);
    wu32(&mut b, 20, stride);
    wu64(&mut b, 24, size);
    store(io, arg, &b)?;
    Ok(0)
}

fn mode_map_dumb(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0xb3, 16)?;
    let gem = o.gem(ru32(&b, 0))?;
    wu64(&mut b, 8, gem.mmap_off);
    store(io, arg, &b)?;
    Ok(0)
}

fn mode_atomic(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    if !o.st.lock().unwrap().atomic_cap {
        return Err(EINVAL);
    }
    let b = load(io, arg, 0xbc, 56)?;
    let flags = ru32(&b, 0);
    let nobj = ru32(&b, 4) as usize;
    if flags & !(PAGE_FLIP_EVENT | ATOMIC_TEST | ATOMIC_NONBLOCK | ATOMIC_ALLOW_MODESET | 0x02 | 0x04 | 0x08) != 0 || nobj > 64 {
        return Err(EINVAL);
    }
    let counts = read_u32s(io, ru64(&b, 16), nobj)?;
    let total: usize = counts.iter().map(|&c| c as usize).sum();
    if total > 4096 {
        return Err(EINVAL);
    }
    let props = read_u32s(io, ru64(&b, 24), total)?;
    let values = read_u64s(io, ru64(&b, 32), total)?;
    let mut cursor = 0usize;
    let mut fb = None;
    let mut out_ptr = 0u64;
    let mut in_fd = -1i32;
    for &count in counts.iter().take(nobj) {
        let n = count as usize;
        for (&p, &v) in props[cursor..cursor + n].iter().zip(&values[cursor..cursor + n]) {
            match p {
                P_FB_ID => fb = Some(v as u32),
                P_OUT_FENCE => out_ptr = v,
                P_IN_FENCE => in_fd = v as i32,
                P_ACTIVE => {}
                _ => {}
            }
        }
        cursor += n;
    }
    if in_fd >= 0 {
        let _span = super::trace::span("drm commit: wait in-fence");
        let sync = io.sync_of(in_fd as i64)?;
        for p in sync.points {
            if !p.ready() {
                let pp = p.clone();
                io.wait_until(&mut || pp.ready())?;
            }
        }
    }
    if flags & ATOMIC_TEST == 0 {
        if let Some(id) = fb {
            present(o, id, ru64(&b, 48), flags & PAGE_FLIP_EVENT != 0)?;
        } else if flags & PAGE_FLIP_EVENT != 0 {
            let shown = o.dev.inner.lock().unwrap().kms.fb;
            present(o, shown, ru64(&b, 48), true)?;
        }
        if out_ptr != 0 {
            let fd = make_fence(&o.dev, 0, 0, io, true)?;
            io.write_mem(out_ptr, &(fd as i32).to_le_bytes())?;
        }
    }
    Ok(0)
}

fn read_u32s(io: &mut dyn Io, ptr: u64, n: usize) -> Result<Vec<u32>, i64> {
    if n == 0 {
        return Ok(Vec::new());
    }
    let raw = io.read_mem(ptr, n * 4)?;
    Ok((0..n).map(|i| ru32(&raw, i * 4)).collect())
}

fn read_u64s(io: &mut dyn Io, ptr: u64, n: usize) -> Result<Vec<u64>, i64> {
    if n == 0 {
        return Ok(Vec::new());
    }
    let raw = io.read_mem(ptr, n * 8)?;
    Ok((0..n).map(|i| ru64(&raw, i * 8)).collect())
}

fn wait_vblank(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    // union drm_wait_vblank: request type at 0, sequence at 4, signal at 8, then reply sec/usec.
    let mut b = load(io, arg, 0x3a, 24)?;
    let seq = {
        let mut k = o.dev.inner.lock().unwrap();
        k.kms.seq = k.kms.seq.wrapping_add(1);
        k.kms.seq
    };
    wu32(&mut b, 4, seq);
    let ns = now_ns();
    // The union's reply: { u32 type, u32 sequence, long tval_sec, long tval_usec }.
    if b.len() >= 24 {
        wu64(&mut b, 8, ns / 1_000_000_000);
        wu64(&mut b, 16, (ns / 1000) % 1_000_000);
    }
    store(io, arg, &b)?;
    Ok(0)
}

fn crtc_sequence(o: &Open, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    card(o)?;
    let mut b = load(io, arg, 0x3b, 24)?;
    let seq = o.dev.inner.lock().unwrap().kms.seq as u64;
    wu64(&mut b, 8, seq);
    if b.len() >= 24 {
        wu64(&mut b, 16, now_ns());
    }
    store(io, arg, &b)?;
    Ok(0)
}

pub fn sync_ioctl(s: &SyncFile, cmd: u64, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    if ioc_type(cmd) != b'>' as u32 {
        return Err(ENOTTY);
    }
    match ioc_nr(cmd) {
        3 => sync_merge(s, arg, io),
        4 => sync_info(s, arg, io),
        _ => Err(ENOTTY),
    }
}

fn sync_merge(s: &SyncFile, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let mut b = io.read_mem(arg, 48)?;
    let fd2 = ru32(&b, 32) as i32;
    let other = io.sync_of(fd2 as i64)?;
    let fd = io.add_sync(SyncFile { points: merged(&s.points, &other.points) }, true)?;
    wu32(&mut b, 36, fd as u32);
    store(io, arg, &b)?;
    Ok(0)
}

/// The points of a merged sync file. Like Linux, it stays bounded however
/// often fences are merged (SurfaceFlinger merges every frame): duplicates
/// go, signaled points add nothing while others are pending, and once all
/// have signaled only the latest is kept, for the signal timestamp.
fn merged(a: &[Arc<SyncPoint>], b: &[Arc<SyncPoint>]) -> Vec<Arc<SyncPoint>> {
    let mut out: Vec<Arc<SyncPoint>> = Vec::new();
    for p in a.iter().chain(b) {
        if !p.ready() && !out.iter().any(|q| Arc::ptr_eq(p, q)) {
            out.push(p.clone());
        }
    }
    if out.is_empty()
        && let Some(last) = a.iter().chain(b).max_by_key(|p| p.ns.load(Ordering::Relaxed))
    {
        out.push(last.clone());
    }
    out
}

fn sync_info(s: &SyncFile, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    let mut b = io.read_mem(arg, 56)?;
    let status: i32 = if s.ready() { 1 } else { 0 };
    wu32(&mut b, 32, status as u32);
    let n = s.points.len() as u32;
    let ptr = ru64(&b, 48);
    if ptr != 0 && ru32(&b, 40) >= n {
        let mut raw = vec![0u8; s.points.len() * 80];
        for (i, p) in s.points.iter().enumerate() {
            let base = i * 80;
            // struct sync_fence_info: obj_name[32], driver_name[32], status, flags, timestamp_ns
            raw[base..base + 5].copy_from_slice(b"fence");
            raw[base + 32..base + 32 + 10].copy_from_slice(b"virtio_gpu");
            let st: i32 = if p.ready() { 1 } else { 0 };
            wu32(&mut raw, base + 64, st as u32);
            wu64(&mut raw, base + 72, p.ns.load(Ordering::Relaxed));
        }
        io.write_mem(ptr, &raw)?;
    }
    wu32(&mut b, 40, n);
    store(io, arg, &b)?;
    Ok(0)
}

/// A dma-buf descriptor's ioctls (dma_buf_ioctl in drivers/dma-buf/dma-buf.c).
pub fn dma_ioctl(dma: &DmaBuf, cmd: u64, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
    const DMA_BUF_IOCTL_SYNC: u64 = 0x4008_6200;
    // The two differ in the size their numbers were made with, on a 32-bit and a 64-bit
    // system; both are given a string.
    const DMA_BUF_SET_NAME_A: u64 = 0x4004_6201;
    const DMA_BUF_SET_NAME_B: u64 = 0x4008_6201;
    const SYNC_RW: u64 = 3;
    const SYNC_END: u64 = 4;
    const NAME_LEN: u64 = 32;
    match cmd {
        // Nothing to do: guest and host memory are coherent.
        DMA_BUF_IOCTL_SYNC => {
            let flags = u64::from_le_bytes(io.read_mem(arg, 8)?.try_into().map_err(|_| EFAULT)?);
            if flags & !(SYNC_RW | SYNC_END) != 0 || flags & SYNC_RW == 0 { Err(EINVAL) } else { Ok(0) }
        }
        DMA_BUF_SET_NAME_A | DMA_BUF_SET_NAME_B => {
            // A byte at a time: the string may end just before a page that isn't there.
            let mut name = Vec::new();
            loop {
                match io.read_mem(arg.checked_add(name.len() as u64).ok_or(EFAULT)?, 1)?[0] {
                    0 => break,
                    c => name.push(c),
                }
                if name.len() as u64 == NAME_LEN {
                    return Err(EINVAL);
                }
            }
            *dma.0.name.lock().unwrap() = String::from_utf8_lossy(&name).into_owned();
            Ok(0)
        }
        _ => Err(ENOTTY),
    }
}

pub(super) fn mkdir_p(fs: &dyn FileSystem, path: &str) -> u64 {
    let mut d = fs.root().unwrap_or(1);
    for part in path.split('/').filter(|p| !p.is_empty()) {
        d = match fs.lookup(d, part).ok().flatten() {
            Some(i) => i,
            None => fs.mkdir(d, part, 0o755).unwrap_or(d),
        };
    }
    d
}

pub(super) fn put_file(fs: &dyn FileSystem, path: &str, content: &str) {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    let d = mkdir_p(fs, dir);
    let ino = match fs.lookup(d, name).ok().flatten() {
        Some(i) => i,
        None => match fs.create(d, name, 0o100644, 0) {
            Ok(i) => i,
            Err(_) => return,
        },
    };
    if let Some(f) = fs.mem_file(ino) {
        let _ = f.truncate(0);
        let _ = f.write_at(0, content.as_bytes());
    }
}

fn link_new(fs: &dyn FileSystem, dir: &str, name: &str, target: &str) {
    let d = mkdir_p(fs, dir);
    if fs.lookup(d, name).ok().flatten().is_none() {
        let _ = fs.symlink(d, name, target);
    }
}

#[cfg(test)]
mod tests {
    use super::{merged, SyncPoint};

    #[test]
    fn merging_sync_files_stays_bounded() {
        let pending = SyncPoint::new(1);
        let done = SyncPoint::new(2);
        done.signal();
        // Merging an accumulated fence with itself every frame must not grow.
        let mut acc = vec![pending.clone(), done.clone()];
        for _ in 0..64 {
            acc = merged(&acc, &acc);
        }
        assert_eq!(acc.len(), 1);
        assert!(std::sync::Arc::ptr_eq(&acc[0], &pending));
        pending.signal();
        let acc = merged(&acc, &[done.clone()]);
        assert_eq!(acc.len(), 1, "all signaled: only the latest stays");
        assert!(std::sync::Arc::ptr_eq(&acc[0], &pending));
    }

    use super::*;
    use crate::hv::{CpuState, Hypervisor, KernelPage, PageTableRoot, Vcpu};

    struct NoHv;
    impl Hypervisor for NoHv {
        fn map_ram(&self, _: *mut u8, _: u64, _: u64) -> Result<(), String> {
            Ok(())
        }
        fn unmap_ram(&self, _: u64, _: u64) -> Result<(), String> {
            Ok(())
        }
        fn kernel_pages(&self, _: &mut dyn FnMut() -> (u64, *mut u8)) -> Vec<KernelPage> {
            Vec::new()
        }
        fn create_vcpu(&self, _: PageTableRoot, _: &CpuState) -> Result<Box<dyn Vcpu>, String> {
            Err("no vcpu".into())
        }
        fn max_vcpus(&self) -> usize {
            0
        }
    }

    struct Mem {
        buf: Vec<u8>,
        syncs: Vec<SyncFile>,
        dmas: Vec<DmaBuf>,
    }

    impl Io for Mem {
        fn read_mem(&mut self, addr: u64, n: usize) -> Result<Vec<u8>, i64> {
            self.buf.get(addr as usize..addr as usize + n).map(|s| s.to_vec()).ok_or(EFAULT)
        }
        fn write_mem(&mut self, addr: u64, data: &[u8]) -> Result<(), i64> {
            self.buf.get_mut(addr as usize..addr as usize + data.len()).ok_or(EFAULT)?.copy_from_slice(data);
            Ok(())
        }
        fn add_sync(&mut self, sync: SyncFile, _: bool) -> Result<i64, i64> {
            self.syncs.push(sync);
            Ok(self.syncs.len() as i64)
        }
        fn add_dma(&mut self, dma: DmaBuf, _: bool) -> Result<i64, i64> {
            self.dmas.push(dma);
            Ok(100 + self.dmas.len() as i64)
        }
        fn sync_of(&mut self, fd: i64) -> Result<SyncFile, i64> {
            self.syncs.get(fd as usize - 1).cloned().ok_or(EBADF)
        }
        fn dma_of(&mut self, fd: i64) -> Result<DmaBuf, i64> {
            self.dmas.get((fd - 100) as usize - 1).cloned().ok_or(EBADF)
        }
        fn comm(&self) -> String {
            "test".into()
        }
        fn wait_until(&mut self, pred: &mut dyn FnMut() -> bool) -> Result<(), i64> {
            if pred() { Ok(()) } else { Err(ETIMEDOUT) }
        }
    }

    fn ioc(dir: u32, nr: u32, size: u32) -> u64 {
        ((dir as u64) << 30) | ((size as u64) << 16) | ((b'd' as u64) << 8) | nr as u64
    }

    #[test]
    fn sync_file_info_like_libsync() {
        let done = SyncPoint::new(7);
        done.signal();
        let s = SyncFile { points: vec![done, SyncPoint::new(8)] };
        let mut m = Mem { buf: vec![0u8; 4096], syncs: Vec::new(), dmas: Vec::new() };
        let info = ((3u64) << 30) | (56 << 16) | ((b'>' as u64) << 8) | 4;
        // First call: how many fences.
        sync_ioctl(&s, info, 0, &mut m).unwrap();
        assert_eq!((ru32(&m.buf, 32), ru32(&m.buf, 40)), (0, 2), "pending, two fences");
        // Second call: the fence array, 80 bytes each.
        wu64(&mut m.buf, 48, 0x100);
        sync_ioctl(&s, info, 0, &mut m).unwrap();
        assert_eq!(&m.buf[0x100..0x105], b"fence");
        assert_eq!(&m.buf[0x100 + 32..0x100 + 42], b"virtio_gpu");
        assert_eq!(ru32(&m.buf, 0x100 + 64), 1, "first fence signaled");
        assert_eq!(ru32(&m.buf, 0x150 + 64), 0, "second pending");
    }

    /// Every preset's mode is its size at exactly 60 Hz, as the refresh rate is worked
    /// out from the clock, and the default panel's is the mode it always was.
    #[test]
    fn modes_are_the_display_at_sixty_hz() {
        let u16_at = |m: &[u8], o: usize| u16::from_le_bytes([m[o], m[o + 1]]) as u64;
        for d in gpu::Display::PRESETS.iter().map(|p| p.1).chain(gpu::frames::FRAMES.iter().map(|f| f.display)) {
            let m = modeinfo(d);
            let (htotal, vtotal) = (u16_at(&m, 10), u16_at(&m, 20));
            assert_eq!((u16_at(&m, 4), u16_at(&m, 14)), (d.width as u64, d.height as u64));
            assert!(htotal >= d.width as u64 && vtotal >= d.height as u64 && vtotal < d.height as u64 + 50);
            assert_eq!(ru32(&m, 0) as u64 * 1000, htotal * vtotal * 60, "{}x{}", d.width, d.height);
            assert_eq!(ru32(&m, 24), 60);
            let name = format!("{}x{}", d.width, d.height);
            assert_eq!(&m[36..36 + name.len()], name.as_bytes());
            assert_eq!(m[36 + name.len()], 0);
        }
        let m = modeinfo(gpu::Display::DEFAULT);
        assert_eq!((ru32(&m, 0), u16_at(&m, 10), u16_at(&m, 20)), (155_520, 1080, 2400));
    }

    /// A tablet's KMS pipeline is the tablet's screen: the connector's mode and size
    /// in mm, and the plane's size, come from the backend's display.
    #[test]
    fn kms_describes_the_backends_display() {
        let tablet = gpu::Display { width: 2560, height: 1600, dpi: 320 };
        let dev = Device::new(gpu::fake::Fake::with_display(tablet), PhysMem::new(Arc::new(NoHv)));
        let card = dev.open(card_rdev());
        let mut m = Mem { buf: vec![0u8; 4096], syncs: Vec::new(), dmas: Vec::new() };

        // GETCONNECTOR: one mode, written to 0x200.
        wu64(&mut m.buf, 8, 0x200);
        wu32(&mut m.buf, 32, 1);
        ioctl(&card, ioc(3, 0xa7, 80), 0, &mut m).unwrap();
        assert_eq!(&m.buf[0x200..0x200 + 68], &modeinfo(tablet));
        assert_eq!(u16::from_le_bytes([m.buf[0x204], m.buf[0x205]]), 2560);
        assert_eq!(u16::from_le_bytes([m.buf[0x20e], m.buf[0x20f]]), 1600);
        assert_eq!(&m.buf[0x200 + 36..0x200 + 46], b"2560x1600\0");
        assert_eq!((ru32(&m.buf, 64), ru32(&m.buf, 68)), (203, 127), "mm at 320 dpi");

        // OBJ_GETPROPERTIES of the plane: CRTC_W/H and SRC_W/H (16.16).
        m.buf[..32].fill(0);
        wu64(&mut m.buf, 0, 0x300);
        wu64(&mut m.buf, 8, 0x400);
        wu32(&mut m.buf, 16, 12);
        wu32(&mut m.buf, 20, ID_PLANE);
        ioctl(&card, ioc(3, 0xb9, 32), 0, &mut m).unwrap();
        let prop = |m: &Mem, id: u32| {
            let i = (0..12).find(|&i| ru32(&m.buf, 0x300 + i * 4) == id).unwrap();
            ru64(&m.buf, 0x400 + i * 8)
        };
        assert_eq!((prop(&m, P_CRTC_W), prop(&m, P_CRTC_H)), (2560, 1600));
        assert_eq!((prop(&m, P_SRC_W), prop(&m, P_SRC_H)), (2560 << 16, 1600 << 16));
    }

    #[test]
    fn attach_again_when_another_context_attached_last() {
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), PhysMem::new(Arc::new(NoHv)));
        // Made attached to context 1, then imported by 2 every frame, once by 3 (which
        // then dies), and again by 2. The renderer must see 2 attach it after 3 did, or
        // it keeps 3's pipe alive.
        let res = new_res(&dev, 5, 4096, 0, None, 1, None);
        for ctx in [1, 2, 2, 2, 3, 2, 2, 0] {
            res.attach(ctx);
        }
        assert_eq!(fake.attaches(), vec![(2, 5), (3, 5), (2, 5)]);
    }

    /// A render node with a gfxstream GLES context.
    fn render_with_context(dev: &Arc<Device>, m: &mut Mem) -> (Open, u32) {
        let f = dev.open(render_rdev());
        m.buf[..16].fill(0);
        wu64(&mut m.buf, 0x300, 1);
        wu64(&mut m.buf, 0x308, gpu::CAPSET_GFXSTREAM_GLES as u64);
        wu32(&mut m.buf, 0, 1);
        wu64(&mut m.buf, 8, 0x300);
        ioctl(&f, ioc(3, 0x4b, 16), 0, m).unwrap();
        let ctx = f.st.lock().unwrap().ctx;
        (f, ctx)
    }

    /// RESOURCE_CREATE: (bo handle, resource id).
    fn res_create(f: &Open, m: &mut Mem, format: u32, bind: u32, width: u32, height: u32, size: u32) -> (u32, u32) {
        m.buf[..56].fill(0);
        wu32(&mut m.buf, 4, format);
        wu32(&mut m.buf, 8, bind);
        wu32(&mut m.buf, 12, width);
        wu32(&mut m.buf, 16, height);
        wu32(&mut m.buf, 48, size);
        ioctl(f, ioc(3, 0x44, 56), 0, m).unwrap();
        (ru32(&m.buf, 40), ru32(&m.buf, 44))
    }

    /// A file that closes lets go of its context's pipe in every resource that outlives
    /// it, as Linux detaches each of its handles before it destroys the context. A
    /// buffer the app drew into last, and that SurfaceFlinger still holds, kept the
    /// app's pipe, render thread and GL objects in the renderer for good.
    #[test]
    fn closing_a_file_detaches_its_resources_before_its_context_goes() {
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), PhysMem::new(Arc::new(NoHv)));
        let mut m = Mem { buf: vec![0u8; 1 << 16], syncs: Vec::new(), dmas: Vec::new() };
        let (app, app_ctx) = render_with_context(&dev, &mut m);
        let (sf, sf_ctx) = render_with_context(&dev, &mut m);

        // The app makes a window buffer and its pipe; SurfaceFlinger imports the buffer.
        let (buf, buf_id) = res_create(&app, &mut m, 67, 0, 64, 64, 64 * 64 * 4);
        let (_, pipe_id) = res_create(&app, &mut m, 64, 1 << 17, 1 << 20, 1, 1 << 20);
        m.buf[..12].fill(0);
        wu32(&mut m.buf, 0, buf);
        ioctl(&app, ioc(3, 0x2d, 12), 0, &mut m).unwrap();
        let fd = ru32(&m.buf, 8);
        m.buf[..12].fill(0);
        wu32(&mut m.buf, 8, fd);
        ioctl(&sf, ioc(3, 0x2e, 12), 0, &mut m).unwrap();
        let sf_buf = ru32(&m.buf, 0);
        assert_eq!(fake.on_pipe_of(sf_ctx), vec![buf_id]);

        // The app draws into it last: an execbuffer naming it.
        wu32(&mut m.buf, 0x500, buf);
        m.buf[..48].fill(0);
        wu64(&mut m.buf, 16, 0x500);
        wu32(&mut m.buf, 24, 1);
        ioctl(&app, ioc(3, 0x42, 48), 0, &mut m).unwrap();
        let mut pipes = fake.on_pipe_of(app_ctx);
        pipes.sort();
        assert_eq!(pipes, vec![buf_id, pipe_id]);

        // The app dies. SurfaceFlinger (and the exported fd) still hold the buffer.
        drop(app);
        assert!(fake.on_pipe_of(app_ctx).is_empty(), "a live resource keeps the dead context's pipe");
        let calls = fake.calls();
        let destroyed = calls.iter().position(|c| *c == ("destroy", app_ctx, 0)).unwrap();
        let detached = calls.iter().position(|c| *c == ("detach", app_ctx, buf_id)).unwrap();
        assert!(detached < destroyed, "detached before the context went: {calls:?}");

        // SurfaceFlinger closes its handle: the buffer is no longer attached to it.
        m.buf[..8].fill(0);
        wu32(&mut m.buf, 0, sf_buf);
        ioctl(&sf, ioc(3, 0x09, 8), 0, &mut m).unwrap();
        assert!(fake.calls().contains(&("detach", sf_ctx, buf_id)));
    }

    /// RESOURCE_CREATE: (bo handle, resource id, size), or the error.
    fn try_res_create(f: &Open, m: &mut Mem, format: u32, bind: u32, width: u32, height: u32, size: u32) -> Result<(u32, u32, u32), i64> {
        m.buf[..56].fill(0);
        wu32(&mut m.buf, 4, format);
        wu32(&mut m.buf, 8, bind);
        wu32(&mut m.buf, 12, width);
        wu32(&mut m.buf, 16, height);
        wu32(&mut m.buf, 48, size);
        ioctl(f, ioc(3, 0x44, 56), 0, m)?;
        Ok((ru32(&m.buf, 40), ru32(&m.buf, 44), ru32(&m.buf, 48)))
    }

    /// A TRANSFER_TO_HOST (or FROM_HOST) of [x, x + w) of a resource's first row.
    fn transfer(f: &Open, m: &mut Mem, handle: u32, to_host: bool, x: u32, w: u32) -> Result<i64, i64> {
        m.buf[..48].fill(0);
        wu32(&mut m.buf, 0, handle);
        wu32(&mut m.buf, 4, x);
        wu32(&mut m.buf, 16, w);
        wu32(&mut m.buf, 20, 1);
        wu32(&mut m.buf, 24, 1);
        ioctl(f, ioc(1, if to_host { 0x47 } else { 0x46 }, 48), 0, m)
    }

    /// RESOURCE_CREATE backs a resource with the size the guest asks for, as Linux does,
    /// and never with less than its format and size take: gfxstream's 1 MiB pipe is 1 MiB
    /// of R8, not 4.
    #[test]
    fn resource_create_honours_the_guests_size() {
        let phys = PhysMem::new(Arc::new(NoHv));
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), phys);
        let mut m = Mem { buf: vec![0u8; 1 << 16], syncs: Vec::new(), dmas: Vec::new() };
        let (f, _) = render_with_context(&dev, &mut m);
        let info = |m: &mut Mem, handle: u32| {
            m.buf[..16].fill(0);
            wu32(&mut m.buf, 0, handle);
            ioctl(&f, ioc(3, 0x45, 16), 0, m).unwrap();
            ru32(&m.buf, 8)
        };
        let (pipe, pipe_id) = res_create(&f, &mut m, 64, 1 << 17, 1 << 20, 1, 1 << 20);
        assert_eq!(info(&mut m, pipe), 1 << 20);
        assert_eq!(fake.backing_of(pipe_id), Some(1 << 20), "the renderer's copy is the pipe's size");
        // More than the format takes: the reply, RESOURCE_INFO and the backing all say so.
        let (big, big_id, size) = try_res_create(&f, &mut m, 64, 1 << 17, 1 << 20, 1, 2 << 20).unwrap();
        assert_eq!((size, info(&mut m, big), fake.backing_of(big_id)), (2 << 20, 2 << 20, Some(2 << 20)));
        // The renderer forgets it once it is freed.
        gem_close(&f, big);
        assert_eq!(fake.backing_of(big_id), None);
        // And for a buffer that gets its guest pages on first use.
        let (lazy, lazy_id, size) = try_res_create(&f, &mut m, 67, 0, 64, 64, 1 << 16).unwrap();
        assert_eq!((size, info(&mut m, lazy)), (1 << 16, 1 << 16));
        transfer(&f, &mut m, lazy, true, 0, 64).unwrap();
        assert_eq!(fake.backing_of(lazy_id), Some(1 << 16));
        // Too small a size, or none, gets what the format takes.
        let (rgba, _) = res_create(&f, &mut m, 67, 0, 64, 64, 4096);
        assert_eq!(info(&mut m, rgba), 64 * 64 * 4);
        let (fp16, _) = res_create(&f, &mut m, 94, 0, 64, 64, 0);
        assert_eq!(info(&mut m, fp16), 64 * 64 * 8);
        // A transfer past the end of the pipe is refused before the renderer sees it (the
        // fake takes any): here one whose x + w wraps in 32 bits, which the SDK's
        // renderer's own check of a pipe read passes.
        assert_eq!(transfer(&f, &mut m, pipe, false, 0xffff_fff8, 16), Err(EINVAL));
        assert_eq!(transfer(&f, &mut m, pipe, true, (1 << 20) - 8, 16), Err(EINVAL));
    }

    /// A transfer stays in the image the resource was declared as, whatever size the guest
    /// backed it with: the renderer checks only a transfer's first row against the height,
    /// and its end against the backing, so two rows from the last of a 64x64 image with 64
    /// KiB behind it went through.
    #[test]
    fn a_transfer_past_the_declared_image_is_refused() {
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), PhysMem::new(Arc::new(NoHv)));
        let mut m = Mem { buf: vec![0u8; 1 << 16], syncs: Vec::new(), dmas: Vec::new() };
        let (f, _) = render_with_context(&dev, &mut m);
        let (img, img_id, size) = try_res_create(&f, &mut m, 67, 0, 64, 64, 1 << 16).unwrap();
        assert_eq!(size, 1 << 16);
        let xfer = |m: &mut Mem, handle: u32, (x, y, z): (u32, u32, u32), (w, h, d): (u32, u32, u32)| {
            m.buf[..48].fill(0);
            for (at, v) in [(0, handle), (4, x), (8, y), (12, z), (16, w), (20, h), (24, d)] {
                wu32(&mut m.buf, at, v);
            }
            ioctl(&f, ioc(1, 0x47, 48), 0, m)
        };
        assert_eq!(xfer(&mut m, img, (0, 62, 0), (64, 2, 1)), Ok(0));
        assert_eq!(xfer(&mut m, img, (0, 63, 0), (64, 2, 1)), Err(EINVAL));
        assert_eq!(xfer(&mut m, img, (1, 0, 0), (64, 1, 1)), Err(EINVAL));
        assert_eq!(xfer(&mut m, img, (0, 0, 1), (64, 1, 1)), Err(EINVAL));
        assert_eq!(xfer(&mut m, img, (0, u32::MAX, 0), (64, 2, 1)), Err(EINVAL));
        // A box the guest pages couldn't take is refused before any are made.
        let (lazy, lazy_id, _) = try_res_create(&f, &mut m, 67, 0, 64, 64, 1 << 16).unwrap();
        assert_eq!(xfer(&mut m, lazy, (0, 64, 0), (64, 1, 1)), Err(EINVAL));
        assert_eq!(fake.backing_of(lazy_id), None);
        assert_eq!(fake.backing_of(img_id), Some(1 << 16));
    }

    /// The YUV formats are as big as the renderer lays them out (GetTransferSize): a
    /// 1080p NV12 video frame is 1.5 bytes a pixel, not 4, and a narrow YV12 one has its
    /// rows padded to 32 pixels.
    #[test]
    fn resource_create_sizes_yuv_as_the_renderer_does() {
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), PhysMem::new(Arc::new(NoHv)));
        let mut m = Mem { buf: vec![0u8; 1 << 16], syncs: Vec::new(), dmas: Vec::new() };
        let (f, _) = render_with_context(&dev, &mut m);
        let page = crate::mm::program_page_size() as u32;
        let (_, _, nv12) = try_res_create(&f, &mut m, 166, 0, 1920, 1080, 3_110_400).unwrap();
        assert_eq!(nv12, 3_110_400u32.next_multiple_of(page));
        // 32 * 2 of luma and 16 * 1 of each chroma plane.
        assert_eq!(image_size(163, 8, 2), Some(96));
        // 32 * 2048 of luma and 16 * 1024 of each chroma plane, where rows of 8 pixels
        // would be 24 KiB and four bytes a pixel 64 KiB: on other pages at 4 and 16 KiB.
        assert_eq!(image_size(163, 8, 2048), Some(98_304));
        let (_, _, yv12) = try_res_create(&f, &mut m, 163, 0, 8, 2048, 0).unwrap();
        assert_eq!(yv12, 98_304u32.next_multiple_of(page));
        let (_, _, p010) = try_res_create(&f, &mut m, 314, 0, 16, 256, 0).unwrap();
        assert_eq!(p010, 12288u32.next_multiple_of(page));
    }

    /// RESOURCE_CREATE's reply leaves the stride as the guest gave it, as Linux does, and
    /// gives the size the object has: a 1080p NV12 frame with its 1,920-byte luma rows was
    /// told rows of 7,680 bytes, which times its height is more than it has, and a packed
    /// buffer made as minigbm makes one, with no stride, was told one.
    #[test]
    fn resource_create_leaves_the_stride_and_gives_the_size() {
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), PhysMem::new(Arc::new(NoHv)));
        let mut m = Mem { buf: vec![0u8; 1 << 16], syncs: Vec::new(), dmas: Vec::new() };
        let (f, _) = render_with_context(&dev, &mut m);
        let page = crate::mm::program_page_size() as u32;
        let create = |m: &mut Mem, format: u32, width: u32, height: u32, size: u32, stride: u32| {
            m.buf[..56].fill(0);
            for (at, v) in [(4, format), (12, width), (16, height), (48, size), (52, stride)] {
                wu32(&mut m.buf, at, v);
            }
            ioctl(&f, ioc(3, 0x44, 56), 0, m).unwrap();
            (ru32(&m.buf, 48), ru32(&m.buf, 52))
        };
        assert_eq!(create(&mut m, 166, 1920, 1080, 3_110_400, 1920), (3_110_400u32.next_multiple_of(page), 1920));
        assert_eq!(create(&mut m, 67, 64, 64, 0, 0), ((64 * 64 * 4u32).next_multiple_of(page), 0));
    }

    /// RESOURCE_CREATE refuses a size its 32-bit reply can't give, as 4 GiB would read as 0.
    #[test]
    fn resource_create_refuses_four_gib() {
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), PhysMem::new(Arc::new(NoHv)));
        let mut m = Mem { buf: vec![0u8; 1 << 16], syncs: Vec::new(), dmas: Vec::new() };
        let (f, _) = render_with_context(&dev, &mut m);
        // In the last page below 4 GiB, which rounds up to it. Not a pipe, so not backed.
        assert_eq!(try_res_create(&f, &mut m, 64, 0, 16, 1, 0xffff_f001), Err(EINVAL));
        let (_, _, size) = try_res_create(&f, &mut m, 64, 0, 16, 1, 0x8000_0000).unwrap();
        assert_eq!(size, 0x8000_0000);
        // R8 641 x 6,700,417 x u32::MAX is 2^64 - 1 bytes, which page rounding would wrap to 0.
        m.buf[..56].fill(0);
        wu32(&mut m.buf, 4, 64);
        wu32(&mut m.buf, 12, 641);
        wu32(&mut m.buf, 16, 6_700_417);
        wu32(&mut m.buf, 20, u32::MAX);
        wu32(&mut m.buf, 24, 1);
        assert_eq!(ioctl(&f, ioc(3, 0x44, 56), 0, &mut m), Err(EINVAL));
    }

    /// PRIME_HANDLE_TO_FD then the fd's DmaBuf.
    fn export(f: &Open, m: &mut Mem, handle: u32) -> DmaBuf {
        m.buf[..12].fill(0);
        wu32(&mut m.buf, 0, handle);
        ioctl(f, ioc(3, 0x2d, 12), 0, m).unwrap();
        let fd = ru32(&m.buf, 8);
        m.dma_of(fd as i64).unwrap()
    }

    /// PRIME_FD_TO_HANDLE of a dma-buf, in a memory of its own: the handle.
    fn import(f: &Open, dma: &DmaBuf) -> u32 {
        let mut m = Mem { buf: vec![0u8; 64], syncs: Vec::new(), dmas: vec![dma.clone()] };
        wu32(&mut m.buf, 8, 101);
        ioctl(f, ioc(3, 0x2e, 12), 0, &mut m).unwrap();
        ru32(&m.buf, 0)
    }

    fn gem_close(f: &Open, handle: u32) {
        let mut m = Mem { buf: vec![0u8; 64], syncs: Vec::new(), dmas: Vec::new() };
        wu32(&mut m.buf, 0, handle);
        ioctl(f, ioc(3, 0x09, 8), 0, &mut m).unwrap();
    }

    /// A file has one handle to a buffer, its own or an import's, until it closes that, and
    /// a buffer one dma-buf, which its handles keep, with the first export's access mode.
    #[test]
    fn a_file_has_one_handle_to_a_buffer() {
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), PhysMem::new(Arc::new(NoHv)));
        let mut m = Mem { buf: vec![0u8; 1 << 16], syncs: Vec::new(), dmas: Vec::new() };
        let (maker, _) = render_with_context(&dev, &mut m);
        let (user, ctx) = render_with_context(&dev, &mut m);
        let (made, id) = res_create(&maker, &mut m, 67, 0, 64, 64, 0);
        let (other, _) = res_create(&maker, &mut m, 67, 0, 64, 64, 0);
        // A picture's planes, each exported and imported by itself.
        let planes: Vec<DmaBuf> = (0..3).map(|_| export(&maker, &mut m, made)).collect();
        assert!(planes.iter().all(|p| Arc::ptr_eq(&p.0, &planes[0].0)));
        assert_eq!(import(&maker, &planes[0]), made);
        let handle = import(&user, &planes[0]);
        assert!(planes.iter().all(|p| import(&user, p) == handle));
        let second = export(&maker, &mut m, other);
        assert_ne!(import(&user, &second), handle);
        assert!(fake.on_pipe_of(ctx).contains(&id));
        // The importer's own export is the same dma-buf, and so it is with no descriptor left.
        *planes[0].0.name.lock().unwrap() = "picture".into();
        drop(planes);
        m.dmas.clear();
        let again = export(&user, &mut m, handle);
        assert_eq!(again.file_name(), "/dmabuf:picture");
        // One close lets go of it, however many imports there were.
        gem_close(&user, handle);
        assert!(!fake.on_pipe_of(ctx).contains(&id));
        assert_ne!(import(&user, &again), handle);
        assert!(fake.on_pipe_of(ctx).contains(&id));
        drop((again, second));
        m.dmas.clear();
        drop((maker, user));
        assert!(!fake.has_resource(id), "the buffer outlived all that held it");
    }

    /// Two threads of one process, released together as often as it takes. A failed
    /// check stops them both.
    fn race(rounds: usize, mut before: impl FnMut(), a: impl Fn() + Sync, b: impl Fn() + Sync, mut after: impl FnMut(usize)) {
        use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
        let go = std::sync::Barrier::new(3);
        let done = std::sync::Barrier::new(3);
        let stop = AtomicBool::new(false);
        let failed = Mutex::new(None);
        std::thread::scope(|s| {
            for f in [&a as &(dyn Fn() + Sync), &b] {
                let (go, done, stop, failed) = (&go, &done, &stop, &failed);
                s.spawn(move || {
                    loop {
                        go.wait();
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        if let Err(e) = catch_unwind(AssertUnwindSafe(f)) {
                            failed.lock().unwrap().get_or_insert(e);
                        }
                        done.wait();
                    }
                });
            }
            for i in 0..rounds {
                before();
                go.wait();
                done.wait();
                if let Err(e) = catch_unwind(AssertUnwindSafe(|| after(i))) {
                    failed.lock().unwrap().get_or_insert(e);
                }
                if failed.lock().unwrap().is_some() {
                    break;
                }
            }
            stop.store(true, Ordering::Relaxed);
            go.wait();
        });
        if let Some(e) = failed.into_inner().unwrap() {
            resume_unwind(e);
        }
    }

    /// A close of a file's last handle to a buffer and an import of the same buffer on
    /// another thread leave the renderer with the buffer attached to the file's context,
    /// if that has a handle to it: an import that goes first gets the handle being closed,
    /// and leaves none, and one that goes second gets a new one, which the close's detach
    /// never lands after.
    #[test]
    fn a_close_racing_an_import_leaves_the_buffer_attached() {
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), PhysMem::new(Arc::new(NoHv)));
        let mut m = Mem { buf: vec![0u8; 1 << 16], syncs: Vec::new(), dmas: Vec::new() };
        let (f, ctx) = render_with_context(&dev, &mut m);
        let (first, id) = res_create(&f, &mut m, 67, 0, 64, 64, 0);
        let dma = export(&f, &mut m, first);
        let closing = AtomicU64::new(first as u64);
        let imported = AtomicU64::new(0);
        race(
            20_000,
            || {},
            || gem_close(&f, closing.load(Ordering::Relaxed) as u32),
            || imported.store(import(&f, &dma) as u64, Ordering::Relaxed),
            |i| {
                let (was, new) = (closing.load(Ordering::Relaxed), imported.load(Ordering::Relaxed));
                let left: Vec<u64> = f.gems.lock().unwrap().map.keys().map(|&h| h as u64).collect();
                assert_eq!(left, if new == was { vec![] } else { vec![new] }, "round {i}");
                assert_eq!(fake.on_pipe_of(ctx).contains(&id), new != was, "round {i}: the renderer's attachment isn't the file's handle");
                closing.store(if new == was { import(&f, &dma) as u64 } else { new }, Ordering::Relaxed);
            },
        );
    }

    /// Threads of one process that race CONTEXT_INIT on one file make one context: one
    /// succeeds, the rest get EEXIST, and once the file closes the renderer has none left.
    /// Two that both saw no context made two, and the file destroyed only the one it kept.
    #[test]
    fn racing_context_inits_make_one_context() {
        const THREADS: usize = 8;
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), PhysMem::new(Arc::new(NoHv)));
        for round in 0..500 {
            let f = dev.open(render_rdev());
            let go = std::sync::Barrier::new(THREADS);
            let results: Vec<Result<i64, i64>> = std::thread::scope(|s| {
                let threads: Vec<_> = (0..THREADS)
                    .map(|_| {
                        let (f, go) = (&f, &go);
                        s.spawn(move || {
                            let mut m = Mem { buf: vec![0u8; 1 << 12], syncs: Vec::new(), dmas: Vec::new() };
                            wu64(&mut m.buf, 0x300, 1);
                            wu64(&mut m.buf, 0x308, gpu::CAPSET_GFXSTREAM_GLES as u64);
                            wu32(&mut m.buf, 0, 1);
                            wu64(&mut m.buf, 8, 0x300);
                            go.wait();
                            ioctl(f, ioc(3, 0x4b, 16), 0, &mut m)
                        })
                    })
                    .collect();
                threads.into_iter().map(|t| t.join().unwrap()).collect()
            });
            assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "round {round}: {results:?}");
            assert_eq!(results.iter().filter(|r| **r == Err(EEXIST)).count(), THREADS - 1, "round {round}: {results:?}");
            drop(f);
            assert_eq!(fake.contexts(), 0, "round {round}: a context outlived its file");
            let g = dev.inner.lock().unwrap();
            assert!(g.made.is_empty() && g.ctxs.is_empty(), "round {round}: made {:?}, {} watched", g.made, g.ctxs.len());
        }
    }

    /// A resource an execbuffer names is still in the renderer when the submit runs, even
    /// if another thread closes the file's last handle to it once it has been looked up,
    /// as Linux holds the objects on the command. The close still detaches it, as Linux's
    /// does, and the resource goes once the submit has returned.
    #[test]
    fn an_execbuffer_keeps_what_it_names_through_the_submit() {
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), PhysMem::new(Arc::new(NoHv)));
        let mut m = Mem { buf: vec![0u8; 1 << 16], syncs: Vec::new(), dmas: Vec::new() };
        let (f, ctx) = render_with_context(&dev, &mut m);
        let (handle, id) = res_create(&f, &mut m, 67, 0, 64, 64, 0);
        let (in_submit, wait) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        // Holds the submit until `release` is gone, which every path below lets go of
        // before it joins anything.
        fake.on_submit(Arc::new(move || {
            let _ = in_submit.send(());
            let _ = released.lock().unwrap().recv();
        }));
        let f = &f;
        let (submitted, closed, alive, exec) = std::thread::scope(|s| {
            let exec = s.spawn(move || {
                let mut m = Mem { buf: vec![0u8; 1 << 12], syncs: Vec::new(), dmas: Vec::new() };
                wu32(&mut m.buf, 0x500, handle);
                wu64(&mut m.buf, 16, 0x500);
                wu32(&mut m.buf, 24, 1);
                ioctl(f, ioc(3, 0x42, 48), 0, &mut m)
            });
            let submitted = wait.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
            // The submit has started: the handle was looked up. Close it on another thread.
            let (closing, closed, alive) = if submitted {
                let (closed_tx, done) = std::sync::mpsc::channel();
                let closing = s.spawn(move || {
                    gem_close(f, handle);
                    let _ = closed_tx.send(());
                });
                let closed = done.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
                (Some(closing), closed, fake.has_resource(id))
            } else {
                (None, false, false)
            };
            drop(release);
            if let Some(closing) = closing {
                closing.join().unwrap();
            }
            (submitted, closed, alive, exec.join().unwrap())
        });
        assert!(submitted, "the execbuffer never submitted");
        assert!(closed, "the close waited for the submit");
        assert!(alive, "the resource was freed before the submit that names it");
        assert_eq!(exec, Ok(0));
        assert!(fake.calls().contains(&("detach", ctx, id)));
        assert!(!fake.has_resource(id), "the submit's hold outlived it");
    }

    /// The stats line waits for no attach or detach in the renderer, and doesn't call a
    /// context gone while its file is closing: the file's resources are detached before
    /// its context is destroyed, and a sample in between saw one still attached to a
    /// context it took for dead.
    #[test]
    fn stats_neither_waits_for_the_renderer_nor_calls_a_closing_context_gone() {
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), PhysMem::new(Arc::new(NoHv)));
        let mut m = Mem { buf: vec![0u8; 1 << 16], syncs: Vec::new(), dmas: Vec::new() };
        let (app, _) = render_with_context(&dev, &mut m);
        let (sf, _) = render_with_context(&dev, &mut m);
        // Two buffers the app made and SurfaceFlinger holds too, so they outlive the app.
        let mut held = Vec::new();
        for _ in 0..2 {
            let (h, _) = res_create(&app, &mut m, 67, 0, 64, 64, 0);
            held.push(import(&sf, &export(&app, &mut m, h)));
        }
        m.dmas.clear();
        // The app's file closes, and its first detach is in the renderer.
        let (in_detach, wait) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let once = AtomicBool::new(false);
        // Holds the first detach until `release` is gone, which every path below lets go
        // of before it joins the close.
        fake.on_detach(Arc::new(move || {
            if !once.swap(true, Ordering::SeqCst) {
                let _ = in_detach.send(());
                let _ = released.lock().unwrap().recv();
            }
        }));
        let closing = std::thread::spawn(move || drop(app));
        // The first detach, or the close over without one.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let detaching = loop {
            match wait.recv_timeout(std::time::Duration::from_millis(10)) {
                Ok(()) => break true,
                Err(_) if closing.is_finished() || std::time::Instant::now() >= deadline => break wait.try_recv().is_ok(),
                Err(_) => {}
            }
        };
        let line = detaching.then(|| {
            let (line, got) = std::sync::mpsc::channel();
            let d = dev.clone();
            std::thread::spawn(move || {
                let _ = line.send(d.stats());
            });
            got.recv_timeout(std::time::Duration::from_secs(5))
        });
        drop(release);
        closing.join().unwrap();
        assert!(detaching, "the closing file detached nothing");
        let line = line.unwrap().expect("the stats waited for a detach in the renderer");
        assert!(line.contains("0 resources (0 MB) still attached to 0 contexts that are gone, 0 on a gone context's pipe; 1 busy"), "{line}");
        // Once it has closed, nothing is attached to it.
        let line = dev.stats();
        assert!(line.contains("0 resources (0 MB) still attached to 0 contexts that are gone"), "{line}");
        drop(sf);
    }

    /// Guest memory that notes whether the device was held by a write to it: the write's
    /// address-space lock can be held across a renderer call (see `mode_getcrtc`).
    struct Watched<'a> {
        mem: Mem,
        dev: &'a Device,
        held: bool,
    }

    impl Io for Watched<'_> {
        fn read_mem(&mut self, addr: u64, n: usize) -> Result<Vec<u8>, i64> {
            self.mem.read_mem(addr, n)
        }
        fn write_mem(&mut self, addr: u64, data: &[u8]) -> Result<(), i64> {
            self.held |= self.dev.inner.try_lock().is_err();
            self.mem.write_mem(addr, data)
        }
        fn add_sync(&mut self, sync: SyncFile, cloexec: bool) -> Result<i64, i64> {
            self.mem.add_sync(sync, cloexec)
        }
        fn add_dma(&mut self, dma: DmaBuf, cloexec: bool) -> Result<i64, i64> {
            self.mem.add_dma(dma, cloexec)
        }
        fn sync_of(&mut self, fd: i64) -> Result<SyncFile, i64> {
            self.mem.sync_of(fd)
        }
        fn dma_of(&mut self, fd: i64) -> Result<DmaBuf, i64> {
            self.mem.dma_of(fd)
        }
        fn comm(&self) -> String {
            self.mem.comm()
        }
        fn wait_until(&mut self, pred: &mut dyn FnMut() -> bool) -> Result<(), i64> {
            self.mem.wait_until(pred)
        }
    }

    /// GETCRTC writes its reply with the device let go, which `stats` takes: a write that
    /// waits for the renderer would otherwise hold up the stats line behind it.
    #[test]
    fn getcrtc_lets_go_of_the_device_before_it_writes_its_reply() {
        let dev = Device::new(gpu::fake::Fake::new(), PhysMem::new(Arc::new(NoHv)));
        let card = dev.open(card_rdev());
        let mut m = Watched { mem: Mem { buf: vec![0u8; 4096], syncs: Vec::new(), dmas: Vec::new() }, dev: &dev, held: false };
        ioctl(&card, ioc(3, 0xa1, 104), 0, &mut m).unwrap();
        assert_eq!(ru32(&m.mem.buf, 12), ID_CRTC);
        assert!(!m.held, "GETCRTC held the device while it wrote its reply");
    }

    /// The stats line doesn't wait for the device either: held, it gives the counts kept
    /// outside it and says the device is busy.
    #[test]
    fn stats_say_the_device_is_busy_rather_than_wait_for_it() {
        let dev = Device::new(gpu::fake::Fake::new(), PhysMem::new(Arc::new(NoHv)));
        let held = dev.inner.lock().unwrap();
        let (line, got) = std::sync::mpsc::channel();
        let d = dev.clone();
        std::thread::spawn(move || {
            let _ = line.send(d.stats());
        });
        let line = got.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        let line = line.expect("the stats waited for the device");
        assert!(line.starts_with("gpu objects: ") && line.ends_with(" dma-bufs; device busy"), "{line}");
    }

    /// A close of a buffer's last handle detaches it from the file's context when that
    /// context came while the close waited for `attaching`, and an execbuffer attached the
    /// buffer to it first: a close that read the context before waiting read none and
    /// detached nothing, and the buffer, outliving the file through its dma-buf, kept the
    /// context's pipe once the context was gone.
    #[test]
    fn a_close_detaches_from_a_context_made_while_it_waited() {
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), PhysMem::new(Arc::new(NoHv)));
        let mut m = Mem { buf: vec![0u8; 1 << 16], syncs: Vec::new(), dmas: Vec::new() };
        let f = dev.open(render_rdev());
        // Made and exported before CONTEXT_INIT, so attached to no context.
        let (handle, id) = res_create(&f, &mut m, 67, 0, 64, 64, 0);
        let dma = export(&f, &mut m, handle);
        let file = &f;
        let (at_close, closing_reached) = std::sync::mpsc::channel();
        *file.on_close.lock().unwrap() = Some(Arc::new(move || {
            let _ = at_close.send(());
        }));
        let ctx = std::thread::scope(|s| {
            let attaching = file.attaching.lock().unwrap();
            let closing = s.spawn(move || gem_close(file, handle));
            // The close has got as far as taking `attaching`, which this holds, and only
            // then is the context made: a close that read it before is sure to read none.
            if closing_reached.recv_timeout(std::time::Duration::from_secs(10)).is_err() {
                drop(attaching);
                let _ = closing.join();
                panic!("the close never got to `attaching`");
            }
            m.buf[..16].fill(0);
            wu64(&mut m.buf, 0x300, 1);
            wu64(&mut m.buf, 0x308, gpu::CAPSET_GFXSTREAM_GLES as u64);
            wu32(&mut m.buf, 0, 1);
            wu64(&mut m.buf, 8, 0x300);
            ioctl(file, ioc(3, 0x4b, 16), 0, &mut m).unwrap();
            let ctx = file.st.lock().unwrap().ctx;
            // What an execbuffer naming the buffer does under `attaching` (virt_exec),
            // done here, as a real one couldn't be made to go before the waiting close.
            file.gem(handle).unwrap().res.attach(ctx);
            drop(attaching);
            closing.join().unwrap();
            ctx
        });
        assert_eq!(fake.calls(), vec![("attach", ctx, id), ("detach", ctx, id)]);
        drop(f);
        assert!(fake.on_pipe_of(ctx).is_empty(), "the buffer outlived its file attached to its gone context");
        drop(dma);
    }

    #[test]
    fn virtgpu_blob_map_prime_and_flip() {
        let phys = PhysMem::new(Arc::new(NoHv));
        let fake = gpu::fake::Fake::new();
        let dev = Device::new(fake.clone(), phys.clone());
        let render = dev.open(render_rdev());
        let card = dev.open(card_rdev());
        card.st.lock().unwrap().atomic_cap = true;
        let mut m = Mem { buf: vec![0u8; 1 << 16], syncs: Vec::new(), dmas: Vec::new() };

        // VERSION: name pointer at 0x100, len slot large.
        wu64(&mut m.buf, 16, 64);
        wu64(&mut m.buf, 24, 0x100);
        ioctl(&render, ioc(3, 0x00, 64), 0, &mut m).unwrap();
        assert_eq!(&m.buf[0x100..0x100 + 10], b"virtio_gpu");

        // GETPARAM supported capsets (param 7) written to 0x200.
        wu64(&mut m.buf, 0, 7);
        wu64(&mut m.buf, 8, 0x200);
        ioctl(&render, ioc(3, 0x43, 16), 0, &mut m).unwrap();
        let mask = u64::from_le_bytes(m.buf[0x200..0x208].try_into().unwrap());
        assert_ne!(mask & (1 << 8), 0, "gfxstream GLES capset");
        assert_ne!(mask & (1 << 9), 0, "composer capset");

        // CONTEXT_INIT capset 8.
        wu64(&mut m.buf, 0x300, 1);
        wu64(&mut m.buf, 0x308, 8);
        wu32(&mut m.buf, 0, 1);
        wu64(&mut m.buf, 8, 0x300);
        ioctl(&render, ioc(3, 0x4b, 16), 0, &mut m).unwrap();
        assert_eq!(render.st.lock().unwrap().capset, 8);

        // Guest blob, 4096 bytes.
        m.buf[..48].fill(0);
        wu32(&mut m.buf, 0, gpu::BLOB_MEM_GUEST);
        wu32(&mut m.buf, 4, gpu::BLOB_FLAG_USE_MAPPABLE);
        wu64(&mut m.buf, 16, 4096);
        ioctl(&render, ioc(3, 0x4a, 48), 0, &mut m).unwrap();
        let guest_handle = ru32(&m.buf, 8);
        wu32(&mut m.buf, 8, guest_handle);
        ioctl(&render, ioc(3, 0x41, 16), 0, &mut m).unwrap();
        let off = ru64(&m.buf, 0);
        let backing = render.mmap(off, 4096).unwrap();
        let Backing::Shared { obj, .. } = &backing else { panic!("guest blob is shared ram") };
        obj.write(0, b"guest-pixel").unwrap();
        let mut got = [0u8; 11];
        obj.read(0, &mut got);
        assert_eq!(&got, b"guest-pixel");

        // Host blob, mapped above RAM and visible through phys.host.
        m.buf[..48].fill(0);
        wu32(&mut m.buf, 0, gpu::BLOB_MEM_HOST3D);
        wu32(&mut m.buf, 4, gpu::BLOB_FLAG_USE_MAPPABLE);
        wu64(&mut m.buf, 16, 16384);
        ioctl(&render, ioc(3, 0x4a, 48), 0, &mut m).unwrap();
        let host_handle = ru32(&m.buf, 8);
        wu32(&mut m.buf, 8, host_handle);
        ioctl(&render, ioc(3, 0x41, 16), 0, &mut m).unwrap();
        let hoff = ru64(&m.buf, 0);
        let hb = render.mmap(hoff, 16384).unwrap();
        let Backing::Dev { mem, .. } = &hb else { panic!("host blob is device memory") };
        assert!(mem.gpa >= phys::PHYS_MAX);
        assert_eq!(mem.gpa & (phys::DEV_ALIGN - 1), 0);
        unsafe { phys.host(mem.gpa).write_bytes(0x5a, 16) };
        assert_eq!(unsafe { *phys.host(mem.gpa) }, 0x5a);

        // PRIME export and import onto the card node.
        m.buf[..12].fill(0);
        wu32(&mut m.buf, 0, host_handle);
        ioctl(&render, ioc(3, 0x2d, 12), 0, &mut m).unwrap();
        let dma_fd = ru32(&m.buf, 8) as i64;
        assert!(m.dma_of(dma_fd).is_ok());
        wu32(&mut m.buf, 8, dma_fd as u32);
        ioctl(&card, ioc(3, 0x2e, 12), 0, &mut m).unwrap();
        let imported = ru32(&m.buf, 0);
        assert!(imported >= 1);

        // Execbuffer fence-out is signaled (fake completes fences inline).
        m.buf[..40].fill(0);
        wu32(&mut m.buf, 0, EXEC_FENCE_OUT);
        ioctl(&render, ioc(3, 0x42, 40), 0, &mut m).unwrap();
        let sfd = ru32(&m.buf, 28) as i64;
        let sync = m.sync_of(sfd).unwrap();
        assert!(sync.ready());

        // Dumb buffer + ADDFB2 + atomic commit presents it.
        m.buf[..32].fill(0);
        wu32(&mut m.buf, 0, 4);
        wu32(&mut m.buf, 4, 4);
        wu32(&mut m.buf, 8, 32);
        ioctl(&card, ioc(3, 0xb2, 32), 0, &mut m).unwrap();
        let dumb = ru32(&m.buf, 16);
        m.buf[..104].fill(0);
        wu32(&mut m.buf, 4, 4);
        wu32(&mut m.buf, 8, 4);
        wu32(&mut m.buf, 20, dumb);
        ioctl(&card, ioc(3, 0xb8, 104), 0, &mut m).unwrap();
        let fb = ru32(&m.buf, 0);
        // one object, one prop FB_ID.
        wu32(&mut m.buf, 0x400, ID_PLANE);
        wu32(&mut m.buf, 0x410, 1);
        wu32(&mut m.buf, 0x420, P_FB_ID);
        wu64(&mut m.buf, 0x430, fb as u64);
        m.buf[..56].fill(0);
        wu32(&mut m.buf, 4, 1);
        wu64(&mut m.buf, 8, 0x400);
        wu64(&mut m.buf, 16, 0x410);
        wu64(&mut m.buf, 24, 0x420);
        wu64(&mut m.buf, 32, 0x430);
        wu32(&mut m.buf, 0, ATOMIC_ALLOW_MODESET);
        ioctl(&card, ioc(3, 0xbc, 56), 0, &mut m).unwrap();
        assert!(fake.flushed().contains(&card.gem(dumb).unwrap().res.id));
    }
}
