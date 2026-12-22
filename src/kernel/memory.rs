//! Memory syscalls: thin wrappers over the process's `AddressSpace`.

use super::{Kernel, Mm, Process, Thread};
use crate::errno::*;
use crate::mm::{Backing, FAULT_READ, OnFork, PROT_ALL, Placement, SharedObject};
use crate::phys::PAGE;

/// The program's page size, which what it asks for is aligned to (mm::program_page_size).
fn page() -> u64 {
    crate::mm::program_page_size()
}

fn page_up(v: u64) -> u64 {
    v.saturating_add(page() - 1) & !(page() - 1)
}

const MAP_SHARED: u64 = 0x01;
const PROT_READ: u32 = 1;
const PROT_WRITE: u32 = 2;
const PROT_EXEC: u32 = 4;
const MAP_FIXED: u64 = 0x10;
const MAP_ANONYMOUS: u64 = 0x20;
const MAP_POPULATE: u64 = 0x8000;
const MAP_NONBLOCK: u64 = 0x1_0000;
const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;
const MREMAP_MAYMOVE: u64 = 1;
const MREMAP_FIXED: u64 = 2;
const MADV_DONTNEED: u64 = 4;
const MADV_FREE: u64 = 8;
const MADV_DONTFORK: u64 = 10;
const MADV_DOFORK: u64 = 11;
const MADV_WIPEONFORK: u64 = 18;
const MADV_KEEPONFORK: u64 = 19;
const MADV_POPULATE_READ: u64 = 22;
const MADV_POPULATE_WRITE: u64 = 23;
/// PROT_GROWSDOWN / PROT_GROWSUP / arm64 PROT_BTI and PROT_MTE.
const PROT_IGNORED: u32 = 0x0100_0000 | 0x0200_0000 | 0x10 | 0x20;

/// `AddressSpace::fault` with `proc`'s address space locked, except while a page it needs
/// is read in (see `mm::PageRead`). Each time round, the fault starts over: the mapping
/// may have changed while the lock was let go. Gives the lock back.
fn fault_in<'a>(proc: &'a Process, mut mm: Mm<'a>, addr: u64, write: bool, exec: bool) -> (Mm<'a>, Result<(), i32>) {
    loop {
        let faulted = mm.fault(addr, write, exec);
        let Some(mut read) = (faulted == Err(FAULT_READ)).then(|| mm.take_read()).flatten() else {
            mm.forget_read();
            return (mm, faulted);
        };
        drop(mm);
        read.run();
        mm = proc.mm();
        mm.give_read(read);
    }
}

impl Kernel {
    /// A guest page fault.
    pub(super) fn page_fault(&self, t: &Thread, addr: u64, write: bool, exec: bool) -> Result<(), i32> {
        fault_in(&t.proc, t.proc.mm(), addr, write, exec).1
    }

    /// MADV_POPULATE_READ/WRITE and MAP_POPULATE: faults in each page of [start, end) not
    /// mapped for the access yet, as touching it would, without a VM exit for each
    /// (madvise_populate in mm/madvise.c). Stops at the first page that can't be: EFAULT
    /// where touching it would have raised a signal. Lets go of the lock every 2 MB, so
    /// that a large range doesn't hold up the process's other threads. `force`: for
    /// MAP_POPULATE (AddressSpace::needs_populate).
    fn populate(&self, t: &Thread, start: u64, end: u64, write: bool, force: bool) -> Result<(), i64> {
        let mut mm = t.proc.mm();
        let mut at = start;
        while at < end {
            if mm.needs_populate(at, write, force)? {
                let faulted;
                (mm, faulted) = fault_in(&t.proc, mm, at, write, false);
                faulted.map_err(|_| EFAULT)?;
            }
            at += PAGE;
            if at.is_multiple_of(2 << 20) {
                drop(mm);
                mm = t.proc.mm();
            }
        }
        Ok(())
    }

    pub(super) fn sys_brk(&self, t: &Thread, want: u64) -> i64 {
        t.proc.mm().set_brk(want) as i64
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn sys_mmap(&self, t: &Thread, addr: u64, len: u64, prot: u32, flags: u64, fd: i64, offset: u64) -> i64 {
        if len == 0 || !offset.is_multiple_of(page()) {
            return -EINVAL;
        }
        let place = if flags & MAP_FIXED_NOREPLACE != 0 {
            Placement::NoReplace(addr)
        } else if flags & MAP_FIXED != 0 {
            Placement::Fixed(addr)
        } else {
            Placement::Hint(addr)
        };
        // A binder fd's receive area: read-only to the process, filled by the driver.
        // Bound first: a temporary fd table guard would live through the block,
        // and set_area takes the binder lock.
        let file = if flags & MAP_ANONYMOUS == 0 { t.files().get(fd).ok() } else { None };
        if let Some(f) = &file
            && let Some(b) = super::binder::mmap_area(f)
        {
            if prot & 2 != 0 {
                return -EPERM;
            }
            let len = len.min(super::binder::MAX_AREA);
            let mut mm = t.proc.mm();
            let a = match mm.map(place, len, 1, Backing::Anon) {
                Ok(a) => a,
                Err(e) => return -e,
            };
            mm.set_name(a, len, "/dev/binderfs/binder");
            // binder_mmap clears VM_MAYWRITE: the area never becomes writable.
            if super::perm::enforcing() {
                mm.limit_prot(a, len, PROT_ALL & !PROT_WRITE);
            }
            // VM_DONTCOPY on Linux: a child has no business with these buffers.
            let _ = mm.set_on_fork(a, len, OnFork::Drop);
            drop(mm);
            return match super::binder::set_area(b, a, len) {
                Ok(()) => a as i64,
                Err(e) => -e,
            };
        }
        // do_mmap's checks on the descriptor: any mapping needs it open for reading, a
        // shared writable one for writing too, and one of a read-only descriptor can't
        // be made writable later. A noexec mount's files can't be mapped executable.
        let mut max_prot = PROT_ALL;
        if flags & MAP_ANONYMOUS == 0 && super::perm::enforcing() {
            let Some(f) = &file else { return -EBADF };
            let (rw, noexec) = self.map_rights(f);
            let shared = flags & MAP_SHARED != 0;
            if let Some((readable, writable)) = rw {
                if shared && prot & PROT_WRITE != 0 && !writable {
                    return -EACCES;
                }
                if !readable {
                    return -EACCES;
                }
                if shared && !writable {
                    max_prot &= !PROT_WRITE;
                }
            }
            if noexec {
                if prot & PROT_EXEC != 0 {
                    return -EPERM;
                }
                max_prot &= !PROT_EXEC;
            }
        }
        if let Some(f) = &file {
            let mapped = match &f.kind {
                super::files::Kind::Drm(d) => Some(d.mmap(offset, len)),
                super::files::Kind::DmaBuf(b) => Some(b.mmap(offset, len, flags & MAP_SHARED != 0)),
                super::files::Kind::Bpf(o) => Some(super::bpf::mmap(o, &self.phys, offset, len, prot, flags & MAP_SHARED != 0, &mut max_prot)),
                super::files::Kind::Ashmem(a) => {
                    // ashmem_mmap clears the VM_MAY* bits its mask lacks, as at mmap.
                    if super::perm::enforcing() {
                        max_prot &= a.prot_mask();
                    }
                    Some(a.mmap(&self.phys, offset, len, prot, flags & MAP_SHARED != 0))
                }
                _ => None,
            };
            if let Some(mapped) = mapped {
                let backing = match mapped {
                    Ok(b) => b,
                    Err(e) => return -e,
                };
                let name = super::files::file_name(f);
                // Drivers map all there is at once (VM_DONTEXPAND); ashmem's is a tmpfs file.
                let fixed_size = !matches!(f.kind, super::files::Kind::Ashmem(_));
                let mut mm = t.proc.mm();
                return match mm.map(place, len, prot & !PROT_IGNORED, backing) {
                    Ok(a) => {
                        mm.set_name(a, len, &name);
                        if fixed_size {
                            mm.dont_expand(a, len);
                        }
                        if max_prot != PROT_ALL {
                            mm.limit_prot(a, len, max_prot);
                        }
                        a as i64
                    }
                    Err(e) => -e,
                };
            }
        }
        let shared = flags & MAP_SHARED != 0;
        // A memfd's seals, on the same open file that is mapped.
        let hold = match &file {
            Some(f) if shared => match super::files::map_shared_seals(f, prot, &mut max_prot) {
                Ok(h) => h,
                Err(e) => return -e,
            },
            _ => None,
        };
        let backing = if flags & MAP_ANONYMOUS != 0 {
            if shared { Backing::Shared { obj: SharedObject::new(self.phys.clone()), offset: 0 } } else { Backing::Anon }
        } else {
            let Some(f) = &file else { return -EBADF };
            match super::files::shared_object(f) {
                Some(obj) if shared => Backing::Shared { obj, offset },
                // Private mappings, and read-only image files, share pages until written.
                _ => match self.page_source(f) {
                    Ok(src) => Backing::File { src, offset },
                    Err(e) => return -e,
                },
            }
        };
        let name = if flags & MAP_ANONYMOUS == 0 { self.fd_name(t, fd) } else { None };
        let mut mm = t.proc.mm();
        let a = match mm.map(place, len, prot & !PROT_IGNORED, backing) {
            Ok(a) => a,
            Err(e) => return -e,
        };
        if let Some(n) = name {
            mm.set_name(a, len, &n);
        }
        if max_prot != PROT_ALL {
            mm.limit_prot(a, len, max_prot);
        }
        if let Some(h) = hold {
            mm.hold_writer(a, len, h);
        }
        drop(mm);
        // Best effort, as on Linux (populate_vma_page_range in mm/gup.c): a writable
        // private mapping is written, so that what a write would copy is copied now, and
        // any other mapping that allows some access is read, execute-only ones too.
        // MAP_NONBLOCK cancels it (do_mmap in mm/mmap.c).
        // Unlike Linux, a file's pages mapped here stay in memory as long as the mapping
        // does, touched or not (no reverse maps: see `AddressSpace::fault_around`). What
        // Android populates is 1 MB windows of APKs that system_server reads through
        // once to check their signatures and unmaps (MemoryMappedFileDataSource), about
        // 270 MB at boot: guest memory after opening seven apps was the same with or
        // without this, and those pages no longer fault one by one.
        if flags & (MAP_POPULATE | MAP_NONBLOCK) == MAP_POPULATE && prot & (PROT_READ | PROT_WRITE | PROT_EXEC) != 0 {
            let _ = self.populate(t, a, a + page_up(len), prot & PROT_WRITE != 0 && !shared, true);
        }
        a as i64
    }

    pub(super) fn sys_munmap(&self, t: &Thread, addr: u64, len: u64) -> i64 {
        // Nothing to unmap is EINVAL (do_vmi_munmap), after a start off a page.
        let start = crate::arch::untag(addr);
        if len == 0 {
            return -EINVAL;
        }
        match t.proc.mm().unmap(start, len) {
            Ok(()) => 0,
            Err(e) => -e,
        }
    }

    pub(super) fn sys_mprotect(&self, t: &Thread, addr: u64, len: u64, prot: u32) -> i64 {
        match t.proc.mm().protect(crate::arch::untag(addr), len, prot & !PROT_IGNORED) {
            Ok(()) => 0,
            Err(e) => -e,
        }
    }

    pub(super) fn sys_mremap(&self, t: &Thread, old: u64, old_len: u64, new_len: u64, flags: u64, new_addr: u64) -> i64 {
        const MREMAP_DONTUNMAP: u64 = 4;
        let may_move = flags & MREMAP_MAYMOVE != 0;
        if flags & !(MREMAP_MAYMOVE | MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 || (flags & (MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 && !may_move) {
            return -EINVAL;
        }
        let fixed = (flags & MREMAP_FIXED != 0).then_some(new_addr);
        match t.proc.mm().remap(crate::arch::untag(old), old_len, new_len, may_move, fixed, flags & MREMAP_DONTUNMAP != 0) {
            Ok(a) => a as i64,
            Err(e) => -e,
        }
    }

    /// Nothing to write back: writable files are memory, and shared mappings
    /// of them are that memory. dex2oat fails its compile if this fails.
    pub(super) fn sys_msync(&self, t: &Thread, addr: u64, len: u64, flags: u64) -> i64 {
        const MS_ASYNC: u64 = 1;
        const MS_INVALIDATE: u64 = 2;
        const MS_SYNC: u64 = 4;
        let start = crate::arch::untag(addr);
        if !start.is_multiple_of(page()) || flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0 || flags & (MS_ASYNC | MS_SYNC) == MS_ASYNC | MS_SYNC {
            return -EINVAL;
        }
        let end = start.saturating_add(page_up(len));
        if t.proc.mm().covered(start, end) { 0 } else { -ENOMEM }
    }

    /// mlock, munlock, mlock2: guest memory is never swapped, so only the range
    /// is checked. Nothing is faulted in, as PinnerService pins whole APKs.
    pub(super) fn sys_mlock(&self, t: &Thread, addr: u64, len: u64, flags: u64) -> i64 {
        const MLOCK_ONFAULT: u64 = 1;
        if flags & !MLOCK_ONFAULT != 0 {
            return -EINVAL;
        }
        let va = crate::arch::untag(addr);
        let start = va & !(page() - 1);
        let end = page_up(va.saturating_add(len));
        if t.proc.mm().covered(start, end) { 0 } else { -ENOMEM }
    }

    pub(super) fn sys_mlockall(&self, flags: u64) -> i64 {
        const MCL_CURRENT: u64 = 1;
        const MCL_FUTURE: u64 = 2;
        const MCL_ONFAULT: u64 = 4;
        if flags & !(MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT) != 0 || flags == 0 || flags == MCL_ONFAULT {
            return -EINVAL;
        }
        0
    }

    pub(super) fn sys_mincore(&self, t: &Thread, addr: u64, len: u64, vec: u64) -> i64 {
        let start = crate::arch::untag(addr);
        if !start.is_multiple_of(page()) {
            return -EINVAL;
        }
        let end = start.saturating_add(page_up(len));
        let mut mm = t.proc.mm();
        if !mm.covered(start, end) {
            return -ENOMEM;
        }
        let bytes = mm.residency(start, end);
        match mm.write(vec, &bytes) {
            Ok(()) => 0,
            Err(e) => -e,
        }
    }

    pub(super) fn sys_madvise(&self, t: &Thread, addr: u64, len: u64, advice: u64) -> i64 {
        // Whatever the advice, a start that isn't on a page is EINVAL (do_madvise).
        if !crate::arch::untag(addr).is_multiple_of(page()) {
            return -EINVAL;
        }
        let on_fork = match advice {
            MADV_DONTFORK => Some(OnFork::Drop),
            MADV_WIPEONFORK => Some(OnFork::Wipe),
            MADV_DOFORK | MADV_KEEPONFORK => Some(OnFork::Copy),
            _ => None,
        };
        if let Some(on_fork) = on_fork {
            return match t.proc.mm().set_on_fork(crate::arch::untag(addr), len, on_fork) {
                Ok(()) => 0,
                Err(e) => -e,
            };
        }
        if matches!(advice, MADV_POPULATE_READ | MADV_POPULATE_WRITE) {
            let start = crate::arch::untag(addr);
            let Some(end) = start.checked_add(page_up(len)).filter(|_| start.is_multiple_of(page())) else { return -EINVAL };
            return match self.populate(t, start, end, advice == MADV_POPULATE_WRITE, false) {
                Ok(()) => 0,
                Err(e) => -e,
            };
        }
        if matches!(advice, MADV_DONTNEED | MADV_FREE) {
            // Private mappings read back as zeros (or the file) afterwards.
            if let Err(e) = t.proc.mm().discard(crate::arch::untag(addr), len) {
                return -e;
            }
        }
        0
    }
}
