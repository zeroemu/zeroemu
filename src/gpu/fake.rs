//! A virtio-gpu backend with no renderer. `ZEROEMU_GPU=fake` (and the drm
//! unit tests) use it so guest ioctl tests run headless. Host blobs are
//! ordinary 16 KiB-aligned allocations; fences complete inline.

use super::{Blob, Display, Fence, GpuBackend, Iov, Resource3d, ResourceInfo, Transfer, BLOB_FLAG_USE_MAPPABLE, BLOB_MEM_GUEST, BLOB_MEM_HOST3D, BLOB_MEM_HOST3D_GUEST, CAPSET_GFXSTREAM_COMPOSER, CAPSET_GFXSTREAM_GLES, CAPSET_GFXSTREAM_VULKAN, CAPSET_VIRGL, CAPSET_VIRGL2};
use std::alloc::{Layout, alloc, dealloc};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

struct HostBuf {
    ptr: *mut u8,
    layout: Layout,
}

// The allocation outlives every resource_map pointer handed to the kernel.
unsafe impl Send for HostBuf {}
unsafe impl Sync for HostBuf {}

impl Drop for HostBuf {
    fn drop(&mut self) {
        unsafe { dealloc(self.ptr, self.layout) }
    }
}

struct Res {
    info: ResourceInfo,
    host: Option<HostBuf>,
    size: u64,
}

struct State {
    res: HashMap<u32, Res>,
    ctx: HashMap<u32, u32>,
    handler: Option<Arc<dyn Fn(Fence) + Send + Sync>>,
    /// What was done, in order, for the tests. Not kept otherwise: `ZEROEMU_GPU=fake`
    /// runs whole boots, where it would grow with every frame.
    #[cfg(test)]
    history: History,
    /// The bytes of guest pages each resource alive was given.
    backing: HashMap<u32, u64>,
    /// The context each resource was attached to last, whose pipe the renderer keeps for
    /// it until it is detached from any context or freed.
    pipe_of: HashMap<u32, u32>,
}

#[cfg(test)]
#[derive(Default)]
struct History {
    flushed: Vec<u32>,
    /// (context, resource) of each attach.
    attaches: Vec<(u32, u32)>,
    /// Attaches, detaches and context destroys.
    calls: Vec<(&'static str, u32, u32)>,
}

pub struct Fake {
    st: Mutex<State>,
    /// Called as a detach starts, for tests that catch the kernel in the middle of one.
    #[cfg(test)]
    on_detach: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Called as a submit starts, for tests that catch the kernel in the middle of one.
    #[cfg(test)]
    on_submit: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// The screen it says Android has, for the DRM mode, though nothing is drawn.
    display: Display,
}

impl Fake {
    pub fn new() -> Arc<Fake> {
        Fake::with_display(Display::DEFAULT)
    }

    pub fn with_display(display: Display) -> Arc<Fake> {
        Arc::new(Fake {
            st: Mutex::new(State {
                res: HashMap::new(),
                ctx: HashMap::new(),
                handler: None,
                #[cfg(test)]
                history: History::default(),
                backing: HashMap::new(),
                pipe_of: HashMap::new(),
            }),
            #[cfg(test)]
            on_detach: Mutex::new(None),
            #[cfg(test)]
            on_submit: Mutex::new(None),
            display,
        })
    }

    #[cfg(test)]
    pub fn flushed(&self) -> Vec<u32> {
        self.st.lock().unwrap().history.flushed.clone()
    }

    #[cfg(test)]
    pub fn attaches(&self) -> Vec<(u32, u32)> {
        self.st.lock().unwrap().history.attaches.clone()
    }

    /// ("attach" | "detach", context, resource) and ("destroy", context, 0), in order.
    #[cfg(test)]
    pub fn calls(&self) -> Vec<(&'static str, u32, u32)> {
        self.st.lock().unwrap().history.calls.clone()
    }

    #[cfg(test)]
    pub fn on_detach(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *self.on_detach.lock().unwrap() = Some(f);
    }

    #[cfg(test)]
    pub fn on_submit(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *self.on_submit.lock().unwrap() = Some(f);
    }

    /// Whether the renderer still has the resource: made and not yet unreferenced.
    #[cfg(test)]
    pub fn has_resource(&self, handle: u32) -> bool {
        self.st.lock().unwrap().res.contains_key(&handle)
    }

    /// How many contexts the renderer has.
    #[cfg(test)]
    pub fn contexts(&self) -> usize {
        self.st.lock().unwrap().ctx.len()
    }

    /// The resources alive that still hold this context's pipe.
    #[cfg(test)]
    pub fn on_pipe_of(&self, ctx: u32) -> Vec<u32> {
        let st = self.st.lock().unwrap();
        st.pipe_of.iter().filter(|&(r, c)| *c == ctx && st.res.contains_key(r)).map(|(r, _)| *r).collect()
    }

    /// The size the renderer was told the resource has, as it sizes its own copy of the
    /// guest pages by them.
    #[cfg(test)]
    pub fn backing_of(&self, handle: u32) -> Option<u64> {
        self.st.lock().unwrap().backing.get(&handle).copied()
    }
}

fn host_buf(size: u64) -> Result<HostBuf, i64> {
    let align = 16 << 10;
    let bytes = size.max(1).div_ceil(align) * align;
    let layout = Layout::from_size_align(bytes as usize, align as usize).map_err(|_| 12i64)?;
    let ptr = unsafe { alloc(layout) };
    if ptr.is_null() {
        return Err(12);
    }
    unsafe { ptr.write_bytes(0, bytes as usize) };
    Ok(HostBuf { ptr, layout })
}

impl GpuBackend for Fake {
    fn display(&self) -> Display {
        self.display
    }

    fn capset_info(&self, id: u32) -> Option<(u32, u32)> {
        match id {
            CAPSET_VIRGL | CAPSET_VIRGL2 => Some((1, 64)),
            CAPSET_GFXSTREAM_VULKAN => Some((1, 112)),
            CAPSET_GFXSTREAM_GLES | CAPSET_GFXSTREAM_COMPOSER => Some((1, 16)),
            _ => None,
        }
    }

    fn capset(&self, id: u32, _version: u32) -> Vec<u8> {
        let Some((_, n)) = self.capset_info(id) else { return Vec::new() };
        let mut v = vec![0u8; n as usize];
        // gfxstream puts blobAlignment at bytes 12..16 of the GLES/composer capsets.
        if matches!(id, CAPSET_GFXSTREAM_GLES | CAPSET_GFXSTREAM_COMPOSER) {
            v[12..16].copy_from_slice(&16384u32.to_le_bytes());
        }
        v
    }

    fn context_create(&self, ctx_id: u32, _name: &str, context_init: u32) -> Result<(), i64> {
        self.st.lock().unwrap().ctx.insert(ctx_id, context_init);
        Ok(())
    }

    fn context_destroy(&self, ctx_id: u32) {
        let mut st = self.st.lock().unwrap();
        st.ctx.remove(&ctx_id);
        #[cfg(test)]
        st.history.calls.push(("destroy", ctx_id, 0));
    }

    fn submit(&self, ctx_id: u32, _cmds: &[u8], _in_fences: &[u64]) -> Result<(), i64> {
        #[cfg(test)]
        if let Some(f) = self.on_submit.lock().unwrap().clone() {
            f();
        }
        if !self.st.lock().unwrap().ctx.contains_key(&ctx_id) {
            return Err(22);
        }
        Ok(())
    }

    fn create_fence(&self, fence: Fence) -> Result<(), i64> {
        let handler = self.st.lock().unwrap().handler.clone();
        if let Some(h) = handler {
            h(fence);
        }
        Ok(())
    }

    fn resource_create(&self, args: &Resource3d, iov: Iov, ctx_id: u32) -> Result<(), i64> {
        let size = (args.width as u64) * (args.height.max(1) as u64) * 4 * (args.depth.max(1) as u64) * (args.array_size.max(1) as u64);
        let info = ResourceInfo { virgl_format: args.format, width: args.width, height: args.height, depth: args.depth.max(1), flags: args.flags, stride: args.width.saturating_mul(4), drm_fourcc: 0 };
        let mut st = self.st.lock().unwrap();
        st.res.insert(args.handle, Res { info, host: None, size });
        if !iov.is_empty() {
            st.backing.insert(args.handle, iov.iter().map(|&(_, n)| n as u64).sum());
        }
        if ctx_id != 0 {
            st.pipe_of.insert(args.handle, ctx_id);
        }
        Ok(())
    }

    fn resource_create_blob(&self, ctx_id: u32, handle: u32, blob: &Blob, _iov: Iov, cmd: &[u8]) -> Result<(), i64> {
        if !cmd.is_empty() {
            self.submit(ctx_id, cmd, &[])?;
        }
        if !matches!(blob.blob_mem, BLOB_MEM_GUEST | BLOB_MEM_HOST3D | BLOB_MEM_HOST3D_GUEST) || blob.size == 0 {
            return Err(22);
        }
        let host = if blob.blob_mem != BLOB_MEM_GUEST && blob.blob_flags & BLOB_FLAG_USE_MAPPABLE != 0 { Some(host_buf(blob.size)?) } else { None };
        let info = ResourceInfo { width: 0, height: 0, depth: 1, stride: 0, ..ResourceInfo::default() };
        self.st.lock().unwrap().res.insert(handle, Res { info, host, size: blob.size });
        Ok(())
    }

    fn resource_unref(&self, handle: u32, _unmap: bool, _detach: bool) {
        let mut st = self.st.lock().unwrap();
        st.res.remove(&handle);
        st.backing.remove(&handle);
        st.pipe_of.remove(&handle);
    }

    fn attach_iov(&self, handle: u32, iov: Iov) -> Result<(), i64> {
        let mut st = self.st.lock().unwrap();
        if !st.res.contains_key(&handle) {
            return Err(22);
        }
        st.backing.insert(handle, iov.iter().map(|&(_, n)| n as u64).sum());
        Ok(())
    }

    fn detach_iov(&self, _handle: u32) {}

    fn ctx_attach_resource(&self, ctx_id: u32, handle: u32) {
        let mut st = self.st.lock().unwrap();
        #[cfg(test)]
        {
            st.history.attaches.push((ctx_id, handle));
            st.history.calls.push(("attach", ctx_id, handle));
        }
        st.pipe_of.insert(handle, ctx_id);
    }

    fn ctx_detach_resource(&self, _ctx_id: u32, handle: u32) {
        #[cfg(test)]
        if let Some(f) = self.on_detach.lock().unwrap().clone() {
            f();
        }
        let mut st = self.st.lock().unwrap();
        #[cfg(test)]
        st.history.calls.push(("detach", _ctx_id, handle));
        st.pipe_of.remove(&handle);
    }

    fn transfer_write(&self, handle: u32, _t: &Transfer) -> Result<(), i64> {
        if self.st.lock().unwrap().res.contains_key(&handle) { Ok(()) } else { Err(22) }
    }

    fn transfer_read(&self, handle: u32, t: &Transfer) -> Result<(), i64> {
        self.transfer_write(handle, t)
    }

    fn resource_info(&self, handle: u32) -> Option<ResourceInfo> {
        self.st.lock().unwrap().res.get(&handle).map(|r| r.info)
    }

    fn resource_map(&self, handle: u32) -> Result<(*mut u8, u64), i64> {
        let st = self.st.lock().unwrap();
        match st.res.get(&handle).and_then(|r| r.host.as_ref().map(|h| (h.ptr, r.size))) {
            Some(m) => Ok(m),
            None => Err(22),
        }
    }

    fn resource_unmap(&self, _handle: u32) {}

    fn map_info(&self, handle: u32) -> Option<u32> {
        self.st.lock().unwrap().res.contains_key(&handle).then_some(0)
    }

    fn flush(&self, _handle: u32) {
        #[cfg(test)]
        self.st.lock().unwrap().history.flushed.push(_handle);
    }

    fn set_fence_handler(&self, handler: Arc<dyn Fn(Fence) + Send + Sync>) {
        self.st.lock().unwrap().handler = Some(handler);
    }
}
