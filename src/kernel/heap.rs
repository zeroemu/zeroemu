//! /dev/dma_heap: where Android gets the buffers its codecs, cameras and gralloc pass
//! around by descriptor (libdmabufheap, over BINDER or a socket). An ioctl on a heap's
//! node hands out a dma-buf, whose memory every mapping of it shares (drivers/dma-buf/
//! dma-heap.c). Each device here is a part of zeroemu and sees memory as the CPU does, so
//! the uncached heap's buffers are the cached one's, and nothing needs its cache synced.

use super::block::makedev;
use super::drm::{DmaBuf, Io, O_ACCMODE_FLAGS, O_CLOEXEC_FLAG};
use crate::errno::*;
use crate::mm::{Backing, SharedObject};
use crate::phys::{self, PhysMem};
use crate::vfs::FileSystem;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Linux gives the class a free major (alloc_chrdev_region): one nothing else here has.
const HEAP_MAJOR: u32 = 249;

/// Those of an Android kernel, by minor.
const HEAPS: [&str; 2] = ["system", "system-uncached"];

/// DMA_HEAP_IOCTL_ALLOC's number, and struct dma_heap_allocation_data's size.
const ALLOC_NR: u32 = 0;
const ALLOC_SIZE: usize = 24;

/// A heap's node, open.
pub struct Heap {
    minor: u32,
}

/// A heap buffer's memory. Its pages are made as they are first touched, where Linux
/// makes them all at once: a program can't tell, as either way they start as zeros.
pub struct Pages {
    obj: Arc<SharedObject>,
    size: u64,
    /// Its inode number: Android tells buffers apart by it (libdmabufinfo).
    ino: u64,
}

pub fn open(rdev: u64) -> Option<Heap> {
    (0..HEAPS.len() as u32).find(|&m| makedev(HEAP_MAJOR, m) == rdev).map(|minor| Heap { minor })
}

/// The nodes and what sysfs says of them.
pub fn publish(dev: &dyn FileSystem, sys: &dyn FileSystem) {
    let dir = super::drm::mkdir_p(dev, "dma_heap");
    for (minor, name) in HEAPS.iter().enumerate() {
        let rdev = makedev(HEAP_MAJOR, minor as u32);
        // ueventd.rc: /dev/dma_heap/system 0444 system system, and the uncached one the same.
        let _ = super::perm::device_node(dev, dir, name, 0o020444, rdev, (super::perm::AID_SYSTEM, super::perm::AID_SYSTEM));
        super::drm::put_file(sys, &format!("class/dma_heap/{name}/dev"), &format!("{HEAP_MAJOR}:{minor}\n"));
        super::drm::put_file(sys, &format!("class/dma_heap/{name}/uevent"), &format!("MAJOR={HEAP_MAJOR}\nMINOR={minor}\nDEVNAME=dma_heap/{name}\n"));
    }
}

impl Heap {
    pub fn rdev(&self) -> u64 {
        makedev(HEAP_MAJOR, self.minor)
    }

    pub fn path(&self) -> String {
        format!("/dev/dma_heap/{}", HEAPS[self.minor as usize])
    }

    /// dma_heap_ioctl: the command is told by its number alone, and the argument may be
    /// shorter or longer than the kernel's.
    pub fn ioctl(&self, phys: &Arc<PhysMem>, cmd: u64, arg: u64, io: &mut dyn Io) -> Result<i64, i64> {
        const IOC_WRITE: u64 = 1 << 30;
        const IOC_READ: u64 = 2 << 30;
        if cmd as u32 & 0xff != ALLOC_NR {
            return Err(EINVAL);
        }
        let size = (cmd >> 16) as usize & 0x3fff;
        let mut b = if cmd & IOC_WRITE != 0 { io.read_mem(arg, size)? } else { Vec::new() };
        let n = b.len().max(size).max(ALLOC_SIZE);
        b.resize(n, 0);
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        let (len, fd, fd_flags, heap_flags) = (u64_at(0), u32_at(8), u32_at(12), u64_at(16));
        if fd != 0 || fd_flags & !(O_CLOEXEC_FLAG | O_ACCMODE_FLAGS) != 0 || heap_flags != 0 {
            return Err(EINVAL);
        }
        // PAGE_ALIGN, which wraps to nothing at the top.
        let page = crate::mm::program_page_size();
        let len = len.wrapping_add(page - 1) & !(page - 1);
        if len == 0 {
            return Err(EINVAL);
        }
        if len > phys::ram() {
            return Err(ENOMEM);
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let pages = Pages { obj: SharedObject::new(phys.clone()), size: len, ino: NEXT.fetch_add(1, Ordering::Relaxed) };
        let fd = io.add_dma(DmaBuf::of_heap(pages, fd_flags & O_ACCMODE_FLAGS), fd_flags & O_CLOEXEC_FLAG != 0)?;
        b[8..12].copy_from_slice(&(fd as u32).to_le_bytes());
        if cmd & IOC_READ != 0 {
            io.write_mem(arg, &b[..size])?;
        }
        Ok(0)
    }
}

impl Pages {
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn ino(&self) -> u64 {
        self.ino
    }

    /// dma_buf_mmap_internal, then system_heap_mmap.
    pub fn mmap(&self, offset: u64, len: u64, shared: bool) -> Result<Backing, i64> {
        if offset.checked_add(len).is_none_or(|end| end > self.size) {
            return Err(EINVAL);
        }
        // It maps page by page, and remap_pfn_range takes only the whole of a private mapping.
        if !shared && len > crate::mm::program_page_size() {
            return Err(EINVAL);
        }
        let obj = self.obj.clone();
        Ok(if shared { Backing::Shared { obj, offset } } else { Backing::File { src: obj, offset } })
    }
}
