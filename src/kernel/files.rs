//! File descriptors: the open files of a process, pipes, and the file and
//! directory syscalls over the read-only VFS.

use super::binder::{self, BinderFile};
use super::block;
use super::epoll::Epoll;
use super::netlink::{self, Netlink};
use super::specialfd::{EventFd, SignalFd, TimerFd};
use super::unix::{self, Socket};
use super::wait::EVENTS;
use std::sync::OnceLock;
use super::inet;
use super::inotify;
use super::{BACKSTOP, ERESTARTSYS, Kernel, Thread, int};
use crate::arch::Sysno;
use crate::errno::*;
use crate::mm::{SharedObject, WriteHold};
use crate::phys;
use crate::tmpfs::{F_ALL_SEALS, F_SEAL_EXEC, F_SEAL_FUTURE_WRITE, F_SEAL_SEAL, F_SEAL_WRITE, MemFile};
use crate::vfs::{Dirent, Node, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, Stat};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) const AT_FDCWD: i64 = -100;
const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_EMPTY_PATH: u64 = 0x1000;
const O_ACCMODE: u32 = 3;
const O_WRONLY: u32 = 1;
const O_RDWR: u32 = 2;
const O_CREAT: u64 = 0o100;
const O_EXCL: u64 = 0o200;
const O_TRUNC: u64 = 0o1000;
const O_TMPFILE: u64 = 0o20000000;
const O_PATH: u64 = 0o10000000;
const AT_REMOVEDIR: u64 = 0x200;
const S_IFCHR: u32 = 0o020000;
const S_IFBLK: u32 = 0o060000;
const O_APPEND: u32 = 0o2000;
const O_NONBLOCK: u32 = 0o4000;
const O_CLOEXEC: u64 = 0o2000000;
const F_DUPFD: u64 = 0;
const F_GETFD: u64 = 1;
const F_SETFD: u64 = 2;
const F_GETFL: u64 = 3;
const F_SETFL: u64 = 4;
const F_GETLK: u64 = 5;
const F_SETLK: u64 = 6;
const F_SETLKW: u64 = 7;
const F_OFD_GETLK: u64 = 36;
const F_OFD_SETLK: u64 = 37;
const F_OFD_SETLKW: u64 = 38;
const F_RDLCK: i16 = 0;
const F_WRLCK: i16 = 1;
const F_UNLCK: i16 = 2;
const F_DUPFD_CLOEXEC: u64 = 1030;
const F_SETPIPE_SZ: u64 = 1031;
const F_GETPIPE_SZ: u64 = 1032;
const F_ADD_SEALS: u64 = 1033;
const F_GET_SEALS: u64 = 1034;
const FD_CLOEXEC: u64 = 1;
/// A new pipe's capacity, which F_SETPIPE_SZ changes: 16 pages (PIPE_DEF_BUFFERS), of the program's page size.
fn pipe_cap() -> usize {
    16 * crate::mm::program_page_size() as usize
}
/// Largest single read/write we copy at once (Linux caps at ~2 GiB).
const IO_MAX: u64 = 16 << 20;

pub fn handles(no: Sysno) -> bool {
    use Sysno::*;
    matches!(
        no,
        openat | close | read | pread64 | readv | write | writev | pwrite64 | lseek | fstat | newfstatat | statx | faccessat
            | faccessat2 | readlinkat | getdents64 | getcwd | chdir | fchdir | dup | dup2 | dup3 | fcntl | ioctl | statfs
            | fstatfs | umask | pipe2 | ppoll | eventfd2 | epoll_create1 | epoll_ctl | epoll_pwait | epoll_pwait2 | timerfd_create | userfaultfd
            | timerfd_settime | timerfd_gettime | signalfd4 | mknodat | mkdirat | unlinkat | symlinkat | linkat | renameat
            | renameat2 | truncate | ftruncate | fallocate | fchmod | fchmodat | fchmodat2 | fchown | fchownat | sync | fsync
            | fdatasync | utimensat | memfd_create | flock | pselect6 | sendfile | copy_file_range | splice | inotify_init1 | inotify_add_watch | inotify_rm_watch
    )
}

// Inode flags and the quota project id (inode_flags_ioctl).
const FS_IOC_GETFLAGS: u64 = 0x8008_6601;
const FS_IOC_SETFLAGS: u64 = 0x4008_6602;
const FS_IOC32_GETFLAGS: u64 = 0x8004_6601;
const FS_IOC32_SETFLAGS: u64 = 0x4004_6602;
const FS_IOC_FSGETXATTR: u64 = 0x801c_581f;
const FS_IOC_FSSETXATTR: u64 = 0x401c_5820;
const INODE_FLAG_IOCTLS: [u64; 6] = [FS_IOC_GETFLAGS, FS_IOC_SETFLAGS, FS_IOC32_GETFLAGS, FS_IOC32_SETFLAGS, FS_IOC_FSGETXATTR, FS_IOC_FSSETXATTR];

pub enum Kind {
    Stdin,
    Stdout,
    Stderr,
    Null,
    Zero,
    Random,
    /// The kernel log: writes go to the host's stderr.
    Kmsg,
    /// tracefs's trace_marker: see trace.rs.
    TraceMarker,
    Node(Mutex<NodeFile>),
    /// A writable regular file (tmpfs or memfd): live contents.
    Mem(MemOpen),
    Pipe(PipeEnd),
    Event(EventFd),
    Timer(TimerFd),
    Signal(SignalFd),
    Epoll(Epoll),
    Socket(Arc<Socket>),
    Netlink(Arc<Netlink>),
    /// AF_INET / AF_INET6 (inet.rs): no network yet.
    Inet(Arc<super::inet::Inet>),
    /// An /dev/ashmem region (ashmem.rs).
    Ashmem(super::ashmem::Ashmem),
    Inotify(Arc<super::inotify::Inotify>),
    /// AF_VSOCK to the emulator's host services (vsock.rs).
    Vsock(Arc<super::vsock::Vsock>),
    /// /dev/tun (net.rs).
    Tun(super::net::Tun),
    /// /dev/fuse (fuse.rs).
    Fuse(super::fuse::Dev),
    /// /dev/input/event* (evdev.rs).
    Evdev(Arc<super::evdev::Client>),
    /// userfaultfd (uffd.rs).
    Uffd(Arc<super::uffd::Uffd>),
    Binder(BinderFile),
    /// A loop or device-mapper device (block.rs).
    Block(BlockOpen),
    LoopControl,
    DmControl,
    Special(SpecialOpen),
    /// A pseudo-terminal master or slave (pty.rs).
    Pty(super::pty::End),
    /// An eBPF map or program (bpf.rs).
    Bpf(Arc<super::bpf::BpfObj>),
    /// virtio-gpu card0 or renderD128 (drm.rs).
    Drm(super::drm::Open),
    /// A heap of /dev/dma_heap (heap.rs).
    Heap(super::heap::Heap),
    /// A dma-buf, exported from a GEM object or allocated from a heap.
    DmaBuf(super::drm::DmaBuf),
    /// A sync_file, the fd libsync waits on.
    Sync(super::drm::SyncFile),
}

/// A file whose contents a kernel subsystem computes (selinuxfs,
/// /proc/<pid>/attr). Reads see `contents` from the file position; writes
/// leave the position alone, so a selinuxfs transaction (write a request,
/// read the answer on the same fd) reads from offset 0.
pub trait SpecialFile: Send + Sync {
    fn contents(&self, t: &Thread) -> Result<Vec<u8>, i64>;
    fn write(&self, t: &Thread, data: &[u8]) -> Result<usize, i64>;
}

pub struct SpecialOpen {
    node: Node,
    file: Box<dyn SpecialFile>,
    pos: Mutex<u64>,
    readable: bool,
    writable: bool,
}

pub struct BlockOpen {
    devt: u64,
    pos: Mutex<u64>,
}

/// An open file description, shared by dup'd and inherited descriptors.
pub struct File {
    pub kind: Kind,
    flags: AtomicU32,
    /// O_RDONLY, O_WRONLY or O_RDWR, if open(2) made this.
    opened_for: OnceLock<u32>,
    /// Opened with O_PATH: a descriptor for the path alone.
    path_only: AtomicBool,
    /// The /dev node a device file was opened from, which fstat describes, and its
    /// stat then: what is left to say once its last name is gone.
    device: OnceLock<(Node, Stat)>,
}

impl File {
    pub(super) fn new(kind: Kind, flags: u32) -> Arc<File> {
        Arc::new(File { kind, flags: AtomicU32::new(flags), opened_for: OnceLock::new(), path_only: AtomicBool::new(false), device: OnceLock::new() })
    }

    /// The inode advisory locks are on. Every BPF fd shares one, as Linux's
    /// anon inode; pipes, sockets and the like stand alone.
    pub fn lock_key(self: &Arc<Self>) -> super::locks::Key {
        match &self.kind {
            Kind::Node(n) => {
                let n = n.lock().unwrap();
                (n.node.fs_id(), n.node.ino)
            }
            Kind::Mem(m) => (Arc::as_ptr(&m.file) as usize, 0),
            Kind::Bpf(_) => (1, 0),
            _ => (Arc::as_ptr(self) as usize, 0),
        }
    }

    /// The canonical path of an opened file or directory.
    pub fn node_path(&self) -> Option<String> {
        match &self.kind {
            Kind::Node(n) => Some(n.lock().unwrap().node.path.clone()),
            _ => None,
        }
    }
    pub(super) fn nonblock(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & O_NONBLOCK != 0
    }
}

pub struct MemOpen {
    /// None for memfds, which have no name in the namespace.
    node: Option<Node>,
    /// As it was when opened: all that's left to say once its last name is gone.
    opened: Stat,
    name: String,
    pub file: Arc<MemFile>,
    pos: Mutex<u64>,
    readable: bool,
    writable: bool,
}

pub struct NodeFile {
    node: Node,
    stat: Stat,
    pos: u64,
    data: Option<Arc<[u8]>>,
    /// Where the bytes of a file on an image come from.
    cached: Option<Arc<crate::pagecache::CachedFile>>,
    dents: Option<Vec<Dirent>>,
    /// A kernel file (sysctl, cgroup control file) opened for writing.
    writable: bool,
    /// For files that report changes (/proc/mounts): the counter and the value last seen.
    event: Option<(Arc<std::sync::atomic::AtomicU64>, u64)>,
    /// Poll bits for a change: a PSI trigger's differ from a mount table's.
    event_bits: u16,
}

impl NodeFile {
    fn open(vfs: &crate::vfs::Vfs, node: Node, stat: Stat, writable: bool) -> Mutex<NodeFile> {
        let event = vfs.changes(&node).map(|c| {
            let seen = c.load(Ordering::Relaxed);
            (c, seen)
        });
        Mutex::new(NodeFile { node, stat, pos: 0, data: None, cached: None, dents: None, writable, event, event_bits: POLLERR | POLLPRI })
    }

    /// Whether epoll may watch it (Linux refuses regular files).
    pub(super) fn pollable(&self) -> bool {
        self.event.is_some()
    }
}

#[derive(Clone)]
struct Entry {
    file: Arc<File>,
    cloexec: bool,
}

/// The open file description is gone: so are its OFD and flock locks, a written
/// file's watchers hear IN_CLOSE_WRITE, and a unix socket is closed (unix_release),
/// whoever else still holds the socket itself.
impl Drop for File {
    fn drop(&mut self) {
        super::locks::LOCKS.release(super::locks::Owner::File(self as *const File as usize));
        if let Kind::Socket(s) = &self.kind {
            s.release();
        }
        if let Kind::Mem(m) = &self.kind
            && m.writable
            && let Some(n) = &m.node
        {
            inotify::notify(&n.path, inotify::IN_CLOSE_WRITE, 0);
        }
    }
}

/// RLIMIT_NOFILE's initial soft limit.
pub const NOFILE_DEFAULT: usize = 1024;

#[derive(Clone)]
pub struct FdTable {
    fds: Vec<Option<Entry>>,
    /// The process's RLIMIT_NOFILE soft limit: fds must stay below it.
    limit: usize,
    /// ZEROEMU_FD_TRACE: the pid whose table this is, when traced.
    traced: Option<i32>,
}

thread_local! {
    /// (pid, tid, syscall number) of the syscall this host thread runs, for fd traces.
    pub(super) static CURRENT: std::cell::Cell<(i32, i32, u64)> = const { std::cell::Cell::new((0, 0, 0)) };
}

/// ZEROEMU_FD_TRACE=<name>: log every descriptor added to or removed from
/// the tables of programs whose path contains it (with who did it).
pub(super) fn fd_trace_wanted(exe: &str) -> bool {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| std::env::var("ZEROEMU_FD_TRACE").ok().filter(|v| !v.is_empty())).as_deref().is_some_and(|n| exe.contains(n))
}

fn fd_log(owner: Option<i32>, what: &str, fd: usize, f: Option<&Arc<File>>) {
    if let Some(pid) = owner {
        let (by, tid, nr) = CURRENT.with(|c| c.get());
        eprintln!("[fd] {pid}: {what}{fd} {} (by {by}/{tid} syscall {nr})", f.map(|f| file_name(f)).unwrap_or_default());
    }
}

impl FdTable {
    pub fn stdio() -> FdTable {
        let e = |k| Some(Entry { file: File::new(k, 0), cloexec: false });
        FdTable { fds: vec![e(Kind::Stdin), e(Kind::Stdout), e(Kind::Stderr)], limit: NOFILE_DEFAULT, traced: None }
    }

    pub fn empty() -> FdTable {
        FdTable { fds: Vec::new(), limit: NOFILE_DEFAULT, traced: None }
    }

    pub(super) fn set_traced(&mut self, pid: Option<i32>) {
        self.traced = pid;
    }

    /// A forked child's copy: traced as the child, if the parent was.
    pub(super) fn fork_copy(&self, child: i32) -> FdTable {
        let mut t = self.clone();
        t.traced = self.traced.map(|_| child);
        t
    }

    pub(super) fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }

    pub(super) fn get(&self, fd: i64) -> Result<Arc<File>, i64> {
        usize::try_from(fd).ok().and_then(|i| self.fds.get(i)).and_then(|e| e.as_ref()).map(|e| e.file.clone()).ok_or(EBADF)
    }

    fn entry_mut(&mut self, fd: i64) -> Result<&mut Entry, i64> {
        usize::try_from(fd).ok().and_then(|i| self.fds.get_mut(i)).and_then(|e| e.as_mut()).ok_or(EBADF)
    }

    /// Whether a descriptor could be had now.
    pub(super) fn has_room(&self) -> bool {
        (0..).find(|&i| self.fds.get(i).is_none_or(|s| s.is_none())).unwrap() < self.limit
    }

    pub(super) fn alloc(&mut self, file: Arc<File>, cloexec: bool, min: usize) -> Result<i64, i64> {
        let slot = (min..).find(|&i| self.fds.get(i).is_none_or(|s| s.is_none())).unwrap();
        if slot >= self.limit {
            return Err(EMFILE);
        }
        if self.fds.len() <= slot {
            self.fds.resize_with(slot + 1, || None);
        }
        fd_log(self.traced, "+", slot, Some(&file));
        self.fds[slot] = Some(Entry { file, cloexec });
        Ok(slot as i64)
    }

    pub(super) fn close(&mut self, fd: i64) {
        if let Some(slot) = usize::try_from(fd).ok().and_then(|i| self.fds.get_mut(i)) {
            fd_log(self.traced, "-", fd as usize, slot.as_ref().map(|e| &e.file));
            *slot = None;
        }
    }

    /// Gives back a descriptor `alloc` made for `file`, unless another thread has closed
    /// it since, or put something else there.
    pub(super) fn give_back(&mut self, fd: i64, file: &Arc<File>) {
        if self.get(fd).is_ok_and(|f| Arc::ptr_eq(&f, file)) {
            self.close(fd);
        }
    }

    fn put(&mut self, fd: usize, file: Arc<File>, cloexec: bool) {
        if self.fds.len() <= fd {
            self.fds.resize_with(fd + 1, || None);
        }
        fd_log(self.traced, "=", fd, Some(&file));
        self.fds[fd] = Some(Entry { file, cloexec });
    }

    /// Open descriptors, in order.
    pub(super) fn list(&self) -> Vec<(i64, Arc<File>)> {
        self.fds.iter().enumerate().filter_map(|(i, e)| e.as_ref().map(|e| (i as i64, e.file.clone()))).collect()
    }

    pub fn close_on_exec(&mut self) {
        for (i, slot) in self.fds.iter_mut().enumerate() {
            if slot.as_ref().is_some_and(|e| e.cloexec) {
                fd_log(self.traced, "-exec ", i, slot.as_ref().map(|e| &e.file));
                *slot = None;
            }
        }
    }
}

// ---- pipes ----

pub struct Pipe {
    st: Mutex<PipeState>,
    cv: super::park::WaitQueue,
}

struct PipeState {
    buf: VecDeque<u8>,
    readers: usize,
    writers: usize,
    cap: usize,
    /// Room splices into the pipe hold for what they are reading (Room).
    reserved: usize,
    /// A splice out of the pipe is giving its output the bytes at the front (Held),
    /// which stay in the buffer until the output has them.
    held: bool,
}

impl PipeState {
    /// What a write may add now: room a splice holds counts as taken.
    fn room(&self) -> usize {
        self.cap.saturating_sub(self.buf.len() + self.reserved)
    }
}

pub struct PipeEnd {
    pipe: Arc<Pipe>,
    write: bool,
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        let mut st = self.pipe.st.lock().unwrap();
        if self.write {
            st.writers -= 1;
        } else {
            st.readers -= 1;
        }
        self.pipe.cv.notify_all();
        drop(st);
        EVENTS.bump_key(Arc::as_ptr(&self.pipe) as usize);
    }
}

impl Pipe {
    fn read(&self, t: &Thread, max: usize, nonblock: bool) -> Result<Vec<u8>, i64> {
        // A null read succeeds before pipe_read takes the pipe's mutex.
        if max == 0 {
            return Ok(Vec::new());
        }
        let mut st = self.st.lock().unwrap();
        let mut yielded = false;
        loop {
            // pipe_read takes pipe->mutex before it looks at the buffer, at the writers or
            // at O_NONBLOCK, so even a nonblocking read waits for a splice that holds the
            // read side, and then finds what that splice's output didn't take, never an
            // end of file before those bytes.
            if st.held {
                st = self.wait_held(t, st, &mut yielded)?;
                continue;
            }
            if !st.buf.is_empty() {
                let n = max.min(st.buf.len());
                let out: Vec<u8> = st.buf.drain(..n).collect();
                self.cv.notify_all();
                drop(st);
                EVENTS.bump_key(self as *const Self as usize);
                return Ok(out);
            }
            if st.writers == 0 {
                return Ok(Vec::new());
            }
            if nonblock {
                return Err(EAGAIN);
            }
            if t.interrupted() {
                return Err(ERESTARTSYS);
            }
            if !yielded {
                st = self.yield_vcpu(st);
                yielded = true;
                continue;
            }
            st = t.sleep(&self.cv, &self.st, st, super::IDLE);
            yielded = false;
        }
    }

    /// vcpus::blocking() without the pipe's lock, which the other end wants, as giving
    /// the vCPU back can take a while. The caller looks again before it sleeps.
    fn yield_vcpu<'a>(&'a self, st: std::sync::MutexGuard<'a, PipeState>) -> std::sync::MutexGuard<'a, PipeState> {
        drop(st);
        super::vcpus::blocking();
        self.st.lock().unwrap()
    }

    /// One wait for a splice out of the pipe to let go of its read side (Held), as for
    /// pipe->mutex, which pipe_read and the splices take with mutex_lock: no signal
    /// ends that wait, so no caught, ignored or blocked one ends this one, and a
    /// nonblocking caller waits too. Dying does, and so does a pending signal whose
    /// default action ends the process, which Linux would have made a group exit when it
    /// was sent (complete_signal) but which ends the group here only once this thread
    /// delivers it: what the call returns then never reaches the program. The holder
    /// lets go once its output has written or failed, and a signal to the holder ends
    /// its output's wait. The caller looks again after each.
    fn wait_held<'a>(
        &'a self, t: &Thread, st: std::sync::MutexGuard<'a, PipeState>, yielded: &mut bool,
    ) -> Result<std::sync::MutexGuard<'a, PipeState>, i64> {
        let seen = t.told();
        if t.dying.load(Ordering::Acquire) || t.fatal_signal_pending() {
            return Err(ERESTARTSYS);
        }
        if !*yielded {
            *yielded = true;
            return Ok(self.yield_vcpu(st));
        }
        // A pending signal can become one that ends the process with nobody telling this
        // thread: another thread sets its action back to the default. So it looks again
        // soon. The wait is rare, and short unless the splice's output is stuck.
        const LOOK: std::time::Duration = std::time::Duration::from_millis(10);
        let st = t.wait_for_turn(seen, &self.cv, &self.st, st, LOOK);
        *yielded = false;
        Ok(st)
    }

    /// What a splice out of the pipe gives its output, once there is something: a copy
    /// of up to `max` bytes from the front, which stay in the pipe, its read side held
    /// (Held), until the output has written. Linux's splice_to_socket and
    /// iter_file_splice_write hold pipe->mutex across the output's write and then move
    /// the pipe's tail past what the output accepted, so no other reader gets in
    /// meanwhile, and what the output doesn't take never leaves the pipe: no reader sees
    /// an end of file before those bytes, or later bytes before them. Writers aren't held
    /// up, though pipe_write takes the mutex too: they only add behind bytes that keep
    /// their room by still being in the buffer. It waits for input as
    /// splice_from_pipe_next does, without the hold. None when there is nothing to give:
    /// nothing asked for, or empty with no writers.
    fn hold(&self, t: &Thread, max: usize, nonblock: bool) -> Result<Option<(Held<'_>, Vec<u8>)>, i64> {
        if max == 0 {
            return Ok(None);
        }
        let mut st = self.st.lock().unwrap();
        let mut yielded = false;
        loop {
            // Another splice out of it has the read side: waited for as pipe_lock waits.
            if st.held {
                st = self.wait_held(t, st, &mut yielded)?;
                continue;
            }
            // splice_to_socket and splice_from_pipe_next look for a signal first, so that
            // a pipe that always has bytes can't keep the thread from it.
            if t.interrupted() {
                return Err(ERESTARTSYS);
            }
            if !st.buf.is_empty() {
                let n = max.min(st.buf.len());
                let data = st.buf.range(..n).copied().collect();
                st.held = true;
                return Ok(Some((Held { pipe: self, n, settled: false }, data)));
            }
            if st.writers == 0 {
                return Ok(None);
            }
            if nonblock {
                return Err(EAGAIN);
            }
            if !yielded {
                st = self.yield_vcpu(st);
                yielded = true;
                continue;
            }
            st = t.sleep(&self.cv, &self.st, st, super::IDLE);
            yielded = false;
        }
    }

    /// The room the pipe has, up to `max`, once it has room for anything: what a
    /// splice into it may move (wait_for_space in fs/splice.c). Linux holds the pipe's
    /// lock from there until what it read from the input is in the pipe
    /// (splice_file_to_pipe); the room is held for the caller instead, so that the
    /// input's read can wait without the lock while no write takes the room meanwhile,
    /// and what was taken from the input always fits. EPIPE with no readers.
    fn reserve(&self, t: &Thread, max: usize, nonblock: bool) -> Result<Room<'_>, i64> {
        let mut st = self.st.lock().unwrap();
        let mut yielded = false;
        loop {
            if st.readers == 0 {
                return Err(EPIPE);
            }
            let room = st.room().min(max);
            if room > 0 {
                st.reserved += room;
                return Ok(Room { pipe: self, n: room });
            }
            if nonblock {
                return Err(EAGAIN);
            }
            if t.interrupted() {
                return Err(ERESTARTSYS);
            }
            if !yielded {
                st = self.yield_vcpu(st);
                yielded = true;
                continue;
            }
            st = t.sleep(&self.cv, &self.st, st, super::IDLE);
            yielded = false;
        }
    }

    fn write(&self, t: &Thread, data: &[u8], nonblock: bool) -> Result<usize, i64> {
        let mut st = self.st.lock().unwrap();
        let mut done = 0;
        let mut yielded = false;
        loop {
            if st.readers == 0 {
                return Err(EPIPE);
            }
            let room = st.room();
            if room > 0 {
                let n = room.min(data.len() - done);
                st.buf.extend(&data[done..done + n]);
                done += n;
                self.cv.notify_all();
                EVENTS.bump_key(self as *const Self as usize);
                if done == data.len() {
                    return Ok(done);
                }
            }
            if nonblock {
                return if done > 0 { Ok(done) } else { Err(EAGAIN) };
            }
            if t.interrupted() {
                return if done > 0 { Ok(done) } else { Err(ERESTARTSYS) };
            }
            if !yielded {
                st = self.yield_vcpu(st);
                yielded = true;
                continue;
            }
            st = t.sleep(&self.cv, &self.st, st, super::IDLE);
            yielded = false;
        }
    }

    /// A splice from this pipe into another (splice_pipe_to_pipe): both locks held,
    /// taken in address order as Linux takes them, so the bytes go straight across.
    /// It waits as ipipe_prep and opipe_prep do: for input while the input is empty and
    /// has writers, then for room while the output is full and has readers. EPIPE
    /// (for the caller to signal) when the output has no readers, before the input's end.
    /// An input whose read side a splice out of it holds is waited for only once the move
    /// could go ahead, as pipe_double_lock waits for its mutex after ipipe_prep and
    /// opipe_prep, which look without the input's: those see the held bytes, which are
    /// still the input's, so a full output is EAGAIN under SPLICE_F_NONBLOCK, or waited
    /// for as a signal may end, whoever has the input. Both pipes are looked at again
    /// once the hold ends. The output may be held by a splice out of it: this only adds
    /// behind, as a write does.
    fn splice_to(&self, out: &Pipe, t: &Thread, max: usize, nonblock: bool) -> Result<usize, i64> {
        debug_assert!(!std::ptr::eq(self, out), "the caller refuses a pipe into itself");
        let mut yielded = false;
        loop {
            let (mut i, mut o) = if (self as *const Pipe) < (out as *const Pipe) {
                let i = self.st.lock().unwrap();
                (i, out.st.lock().unwrap())
            } else {
                let o = out.st.lock().unwrap();
                (self.st.lock().unwrap(), o)
            };
            let wait_on = if i.buf.is_empty() && i.writers > 0 {
                Some(self)
            } else if o.room() == 0 && o.readers > 0 {
                Some(out)
            } else {
                None
            };
            let Some(p) = wait_on else {
                if o.readers == 0 {
                    return Err(EPIPE);
                }
                if i.held {
                    drop(o);
                    drop(self.wait_held(t, i, &mut yielded)?);
                    continue;
                }
                let n = max.min(i.buf.len()).min(o.room());
                if n == 0 {
                    return Ok(0); // empty, and nothing more will come
                }
                o.buf.extend(i.buf.drain(..n));
                self.cv.notify_all();
                out.cv.notify_all();
                drop((i, o));
                EVENTS.bump_key(self as *const Self as usize);
                EVENTS.bump_key(out as *const Self as usize);
                return Ok(n);
            };
            if nonblock {
                return Err(EAGAIN);
            }
            if t.interrupted() {
                return Err(ERESTARTSYS);
            }
            if !yielded {
                drop((i, o));
                super::vcpus::blocking();
                yielded = true;
                continue;
            }
            // Asleep on the one it waits for, with the other's lock let go.
            let g = if std::ptr::eq(p, self) {
                drop(o);
                i
            } else {
                drop(i);
                o
            };
            drop(t.sleep(&p.cv, &p.st, g, super::IDLE));
            yielded = false;
        }
    }
}

/// Room held in a pipe for a splice into it (Pipe::reserve).
struct Room<'a> {
    pipe: &'a Pipe,
    n: usize,
}

impl Room<'_> {
    /// Puts what the splice read into the room held for it: no wait, and never short
    /// for lack of room. Nor EPIPE when the readers went meanwhile: Linux holds the
    /// pipe's lock from wait_for_space's reader check until the bytes are in
    /// (splice_file_to_pipe), and pipe_release waits for that lock, so a last reader's
    /// close takes effect after this splice; the next one, or a write, sees EPIPE.
    fn fill(mut self, data: &[u8]) -> usize {
        let mut st = self.pipe.st.lock().unwrap();
        let n = data.len().min(self.n);
        st.buf.extend(&data[..n]);
        st.reserved -= self.n;
        self.n = 0;
        self.pipe.cv.notify_all();
        drop(st);
        EVENTS.bump_key(self.pipe as *const Pipe as usize);
        n
    }
}

/// What wasn't used is anyone's again, and a writer waiting for it is woken.
impl Drop for Room<'_> {
    fn drop(&mut self) {
        if self.n > 0 {
            let mut st = self.pipe.st.lock().unwrap();
            st.reserved -= self.n;
            self.pipe.cv.notify_all();
            drop(st);
            EVENTS.bump_key(self.pipe as *const Pipe as usize);
        }
    }
}

/// A pipe's read side, held by a splice out of it while its output writes the `n`
/// bytes at the pipe's front (Pipe::hold).
struct Held<'a> {
    pipe: &'a Pipe,
    n: usize,
    settled: bool,
}

impl Held<'_> {
    /// The output took the first `used` bytes: they leave the pipe, as Linux moves the
    /// tail past them, and the read side is free again. Those waiting for it (readers,
    /// splices out of the pipe or from it into another) and, when bytes left, writers
    /// waiting for room all sleep on the wait queue. Pollers hear only of bytes leaving: the
    /// hold itself changes nothing they look at, as pipe_poll takes no mutex.
    fn settle(&mut self, used: usize) {
        if std::mem::replace(&mut self.settled, true) {
            return;
        }
        let mut st = self.pipe.st.lock().unwrap();
        debug_assert!(st.held && st.buf.len() >= self.n);
        // Nothing else took from the front meanwhile: writers only add behind.
        let used = used.min(self.n);
        st.buf.drain(..used);
        st.held = false;
        self.pipe.cv.notify_all();
        drop(st);
        if used > 0 {
            EVENTS.bump_key(self.pipe as *const Pipe as usize);
        }
    }
}

/// Unsettled, the output took none of it: the thread was interrupted, or the output
/// failed, before or during its write. The bytes stay where they are, and the hold
/// ends on every such path.
impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.settle(0);
    }
}

const POLLIN: u16 = 0x1;
const POLLPRI: u16 = 0x2;
const POLLOUT: u16 = 0x4;
const POLLERR: u16 = 0x8;
const POLLHUP: u16 = 0x10;
const POLLNVAL: u16 = 0x20;

/// What a thread waiting for this file to change should watch in EVENTS: what each
/// kind bumps. Those with no key of their own only ever get a plain bump.
pub(super) fn poll_mask(f: &File, t: &Thread, depth: u32) -> super::wait::Mask {
    use super::wait::{Mask, key_mask as key_bit};
    match &f.kind {
        Kind::Event(e) => key_bit(e.key()),
        Kind::Timer(tf) => key_bit(tf.key()),
        Kind::Signal(_) => key_bit(Arc::as_ptr(&t.proc) as usize),
        Kind::Epoll(ep) => ep.mask(t, depth),
        Kind::Socket(s) => s.mask(),
        Kind::Pipe(end) => key_bit(Arc::as_ptr(&end.pipe) as usize),
        Kind::Binder(b) => key_bit(binder::poll_key(b.id)),
        Kind::Evdev(c) => key_bit(Arc::as_ptr(c) as usize),
        Kind::Vsock(v) => v.mask(),
        Kind::Inet(s) => key_bit(s.key()),
        Kind::Inotify(i) => key_bit(Arc::as_ptr(i) as usize),
        Kind::Netlink(n) => key_bit(n.key()),
        Kind::Pty(p) => key_bit(p.key()),
        Kind::Drm(d) => key_bit(d.key()),
        Kind::Sync(s) => s.mask(),
        Kind::DmaBuf(_) => key_bit(super::drm::GPU_KEY),
        Kind::Fuse(d) => d.key().map_or_else(Mask::plain, key_bit),
        _ => Mask::plain(),
    }
}

/// Current poll(2) readiness of an open file. `depth` bounds nested epolls.
pub(super) fn poll_ready(f: &File, t: &Thread, depth: u32) -> u16 {
    match &f.kind {
        Kind::Event(e) => (if e.ready_in() { POLLIN } else { 0 }) | if e.ready_out() { POLLOUT } else { 0 },
        Kind::Timer(tf) => if tf.ready_in() { POLLIN } else { 0 },
        Kind::Signal(sf) => if sf.ready_in(t) { POLLIN } else { 0 },
        Kind::Epoll(ep) => if ep.is_ready(t, depth) { POLLIN } else { 0 },
        Kind::Socket(s) => s.poll(),
        Kind::Pty(p) => p.poll(),
        Kind::Bpf(_) => 0,
        Kind::Netlink(n) => n.poll(),
        Kind::Inet(s) => s.poll(),
        Kind::Inotify(i) => if i.pending() > 0 { POLLIN } else { 0 },
        Kind::Vsock(v) => v.poll(),
        Kind::Tun(_) => POLLOUT,
        Kind::Fuse(d) => d.poll(),
        Kind::Evdev(c) => POLLOUT | if c.readable() { POLLIN } else { 0 },
        Kind::Uffd(_) => 0, // no events: it works in SIGBUS mode
        Kind::Binder(b) => {
            (if binder::readable(b, t.tid) { POLLIN } else { 0 }) | POLLOUT
        }
        Kind::Stdin => POLLIN,
        Kind::Stdout | Kind::Stderr => POLLOUT,
        // /proc/mounts: POLLERR | POLLPRI once per change of the mount table.
        Kind::Node(nf) => {
            let mut nf = nf.lock().unwrap();
            let bits = nf.event_bits;
            match &mut nf.event {
                Some((counter, seen)) => {
                    let now = counter.load(Ordering::Relaxed);
                    if now == *seen {
                        POLLIN
                    } else {
                        *seen = now;
                        POLLIN | bits
                    }
                }
                None => POLLIN | POLLOUT,
            }
        }
        Kind::Null | Kind::Zero | Kind::Random | Kind::Mem(_) | Kind::Block(_) | Kind::LoopControl | Kind::DmControl | Kind::Special(_) | Kind::DmaBuf(_) | Kind::Ashmem(_) | Kind::Heap(_) => POLLIN | POLLOUT,
        Kind::Drm(d) => d.poll_bits(),
        Kind::Sync(s) => s.poll(),
        Kind::Kmsg | Kind::TraceMarker => POLLOUT,
        Kind::Pipe(end) => {
            let st = end.pipe.st.lock().unwrap();
            if end.write {
                if st.readers == 0 { POLLERR } else if st.room() > 0 { POLLOUT } else { 0 }
            } else {
                let mut r = if st.buf.is_empty() { 0 } else { POLLIN };
                if st.writers == 0 {
                    r |= POLLHUP;
                }
                r
            }
        }
    }
}

// ---- syscalls ----

impl Kernel {
    /// fcntl's record locks: struct flock in, a conflicting lock out (GETLK).
    fn record_lock(&self, t: &Arc<Thread>, fd: i64, f: &Arc<File>, cmd: u64, arg: u64) -> Result<i64, i64> {
        use super::locks::{LOCKS, Owner, Range};
        let mut raw = [0u8; 32]; // struct flock (LP64)
        t.proc.mm().read(arg, &mut raw)?;
        let ty = i16::from_le_bytes([raw[0], raw[1]]);
        let whence = i16::from_le_bytes([raw[2], raw[3]]);
        let start = i64::from_le_bytes(raw[8..16].try_into().unwrap());
        let len = i64::from_le_bytes(raw[16..24].try_into().unwrap());
        let ofd = matches!(cmd, F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW);
        if ofd && i32::from_le_bytes(raw[24..28].try_into().unwrap()) != 0 {
            return Err(EINVAL); // OFD requests must leave l_pid zero
        }
        if !matches!(ty, F_RDLCK | F_WRLCK | F_UNLCK) {
            return Err(EINVAL);
        }
        let base = match whence {
            0 => 0,
            1 => self.file_syscall(Sysno::lseek, t, [fd as u64, 0, 1, 0, 0, 0])?,
            2 => self.fd_stat(t, fd)?.size as i64,
            _ => return Err(EINVAL),
        };
        let from = base.checked_add(start).ok_or(EINVAL)?;
        let (lo, hi) = match len {
            0 => (from, u64::MAX),
            l if l > 0 => (from, from.checked_add(l).ok_or(EINVAL)? as u64),
            l => (from + l, from as u64),
        };
        if lo < 0 {
            return Err(EINVAL);
        }
        let owner = if ofd { Owner::File(Arc::as_ptr(f) as usize) } else { Owner::Process(t.proc.pid) };
        let want = Range { owner, write: ty == F_WRLCK, start: lo as u64, end: hi, pid: if ofd { -1 } else { t.proc.pid } };
        let key = f.lock_key();
        if matches!(cmd, F_GETLK | F_OFD_GETLK) {
            if ty == F_UNLCK {
                return Err(EINVAL);
            }
            let mut out = raw;
            match LOCKS.conflict(key, &want) {
                Some(l) => {
                    out[0..2].copy_from_slice(&(if l.write { F_WRLCK } else { F_RDLCK }).to_le_bytes());
                    out[2..4].copy_from_slice(&0i16.to_le_bytes());
                    out[8..16].copy_from_slice(&(l.start as i64).to_le_bytes());
                    out[16..24].copy_from_slice(&(if l.end == u64::MAX { 0 } else { (l.end - l.start) as i64 }).to_le_bytes());
                    out[24..28].copy_from_slice(&l.pid.to_le_bytes());
                }
                None => out[0..2].copy_from_slice(&F_UNLCK.to_le_bytes()),
            }
            t.proc.mm().write(arg, &out)?;
            return Ok(0);
        }
        LOCKS.set(t, key, want, ty == F_UNLCK, matches!(cmd, F_SETLKW | F_OFD_SETLKW))?;
        Ok(0)
    }

    pub(super) fn file_syscall(&self, no: Sysno, t: &Arc<Thread>, a: [u64; 6]) -> Result<i64, i64> {
        use Sysno::*;
        match no {
            openat => self.openat(t, int(a[0]), a[1], a[2], a[3]),
            close => {
                let entry = {
                    let mut files = t.files();
                    let traced = files.traced;
                    let slot = usize::try_from(int(a[0])).ok().and_then(|i| files.fds.get_mut(i));
                    match slot.and_then(|s| s.take()) {
                        Some(e) => {
                            fd_log(traced, "-", int(a[0]) as usize, Some(&e.file));
                            e
                        }
                        None => {
                            fd_log(traced, "EBADF close ", int(a[0]) as usize, None);
                            return Err(EBADF);
                        }
                    }
                };
                // POSIX record locks go with any close of the file.
                super::locks::LOCKS.release_on(entry.file.lock_key(), t.proc.pid);
                if let Kind::Binder(b) = &entry.file.kind {
                    super::binder::flush(b);
                }
                Ok(0)
            }
            flock => {
                const LOCK_SH: u32 = 1;
                const LOCK_EX: u32 = 2;
                const LOCK_NB: u32 = 4;
                const LOCK_UN: u32 = 8;
                const LOCK_MAND: u32 = 32;
                // In the order of fs/locks.c: mandatory locks are gone, and taking one does
                // nothing, whatever the descriptor.
                let cmd = a[1] as u32;
                if cmd & LOCK_MAND != 0 {
                    return Ok(0);
                }
                let op = match cmd & !LOCK_NB {
                    LOCK_SH => Some(false),
                    LOCK_EX => Some(true),
                    LOCK_UN => None,
                    _ => return Err(EINVAL),
                };
                let f = t.files().get(int(a[0]))?;
                if f.path_only.load(Ordering::Relaxed) {
                    return Err(EBADF);
                }
                super::locks::LOCKS.flock(t, f.lock_key(), Arc::as_ptr(&f) as usize, op, cmd & LOCK_NB == 0)?;
                Ok(0)
            }
            read => self.read(t, int(a[0]), a[1], a[2], None),
            pread64 => self.read(t, int(a[0]), a[1], a[2], Some(a[3])),
            // One read (or write) for all the buffers, so a datagram or a
            // kmsg record stays one message.
            readv => {
                let iov = self.iovecs(t, a[1], a[2])?;
                let data = self.read_vec(t, int(a[0]), iov.iter().map(|v| v.1).sum(), None)?;
                let (mut mm, mut off) = (t.proc.mm(), 0);
                for (base, len) in iov {
                    let n = (len as usize).min(data.len() - off);
                    mm.write(base, &data[off..off + n])?;
                    off += n;
                }
                Ok(data.len() as i64)
            }
            write => self.write(t, int(a[0]), a[1], a[2]),
            pwrite64 => self.write_at(t, int(a[0]), a[1], a[2], Some(a[3])),
            writev => {
                let mut data = Vec::new();
                for (base, len) in self.iovecs(t, a[1], a[2])? {
                    data.extend(t.proc.mm().read_vec(base, len.min(IO_MAX - data.len() as u64) as usize)?);
                }
                self.write_vec(t, int(a[0]), data, None)
            }
            lseek => {
                let f = t.files().get(int(a[0]))?;
                if let Kind::Mem(m) = &f.kind {
                    let mut pos = m.pos.lock().unwrap();
                    let base = match a[2] {
                        0 => 0,
                        1 => *pos as i64,
                        2 => m.file.size() as i64,
                        _ => return Err(EINVAL),
                    };
                    let new = base.checked_add(a[1] as i64).filter(|&n| n >= 0).ok_or(EINVAL)?;
                    *pos = new as u64;
                    return Ok(new);
                }
                // dma-buf: lseek(SEEK_END, 0) is how minigbm learns the size. No position is kept.
                if let Kind::DmaBuf(b) = &f.kind {
                    if a[1] != 0 {
                        return Err(EINVAL);
                    }
                    return match a[2] {
                        0 => Ok(0),
                        2 => Ok(b.size() as i64),
                        _ => Err(EINVAL),
                    };
                }
                if let Kind::Block(b) = &f.kind {
                    let len = self.blocks.device(b.devt).map_or(0, |d| d.len());
                    let mut pos = b.pos.lock().unwrap();
                    let base = match a[2] {
                        0 => 0,
                        1 => *pos as i64,
                        2 => len as i64,
                        _ => return Err(EINVAL),
                    };
                    let new = base.checked_add(a[1] as i64).filter(|&n| n >= 0).ok_or(EINVAL)?;
                    *pos = new as u64;
                    return Ok(new);
                }
                let Kind::Node(nf) = &f.kind else { return Err(ESPIPE) };
                let mut nf = nf.lock().unwrap();
                let base = match a[2] {
                    0 => 0,
                    1 => nf.pos as i64,
                    2 => nf.stat.size as i64,
                    _ => return Err(EINVAL),
                };
                let new = base.checked_add(a[1] as i64).filter(|&n| n >= 0).ok_or(EINVAL)?;
                nf.pos = new as u64;
                // A rewind re-lists a directory, and regenerates a generated
                // file (/proc, cgroups: size 0) like seq_file does.
                if new == 0 {
                    nf.dents = None;
                    if nf.stat.size == 0 {
                        nf.data = None;
                    }
                }
                Ok(new)
            }
            fstat => {
                let st = self.fd_stat(t, int(a[0]))?;
                t.proc.mm().write(a[1], &self.arch.encode_stat(&st))?;
                Ok(0)
            }
            newfstatat => {
                let st = self.path_stat(t, int(a[0]), a[1], a[3])?;
                t.proc.mm().write(a[2], &self.arch.encode_stat(&st))?;
                Ok(0)
            }
            statx => {
                let st = self.path_stat(t, int(a[0]), a[1], a[2])?;
                t.proc.mm().write(a[4], &statx_bytes(&st))?;
                Ok(0)
            }
            faccessat | faccessat2 => {
                const AT_EACCESS: u64 = 0x200;
                let flags = if no == faccessat2 { a[3] } else { 0 };
                if a[2] & !7 != 0 || flags & !(AT_EACCESS | AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
                    return Err(EINVAL);
                }
                if a[1] == 0 {
                    return Err(EFAULT); // target() would take this to mean the descriptor
                }
                let node = self.target(t, int(a[0]), a[1], flags)?;
                let vfs = self.vfs()?;
                if a[2] & 2 != 0 && !vfs.writable(&node) {
                    return Err(EROFS);
                }
                // Files and directories answer as Linux would. ART refuses to load a
                // dex file its app could write, and only this tells it the app can't.
                // Kernel files keep their synthetic modes out of it: nothing has set
                // those up for their real owners (perm.rs says which those are).
                let st = vfs.stat(&node)?;
                let real = super::perm::applies(vfs, &node) || matches!(vfs.fs_type(&node), "tmpfs" | "ext4" | "erofs") && matches!(st.mode & S_IFMT, S_IFREG | S_IFDIR);
                if real && !self.creds(t).may_access(&st, a[2] as u32, flags & AT_EACCESS != 0) {
                    return Err(EACCES);
                }
                Ok(0)
            }
            readlinkat => self.readlinkat(t, int(a[0]), a[1], a[2], a[3]),
            getdents64 => self.getdents64(t, int(a[0]), a[1], a[2]),
            getcwd => {
                let mut s = t.proc.cwd.lock().unwrap().clone().into_bytes();
                s.push(0);
                if s.len() as u64 > a[1] {
                    return Err(ERANGE);
                }
                t.proc.mm().write(a[0], &s)?;
                Ok(s.len() as i64)
            }
            chdir => {
                let path = t.proc.mm().read_cstr(a[0])?;
                let node = self.resolve(t, AT_FDCWD, &path, true)?;
                let st = self.vfs()?.stat(&node)?;
                if st.mode & S_IFMT != S_IFDIR {
                    return Err(ENOTDIR);
                }
                self.permission(t, &self.creds(t), &node, &st, super::perm::MAY_EXEC)?;
                *t.proc.cwd.lock().unwrap() = node.path;
                Ok(0)
            }
            fchdir => {
                let dir = self.dir_path(t, int(a[0]))?;
                if let Ok(node) = self.target(t, int(a[0]), 0, 0) {
                    self.node_permission(t, &self.creds(t), &node, super::perm::MAY_EXEC)?;
                }
                *t.proc.cwd.lock().unwrap() = dir;
                Ok(0)
            }
            dup => {
                let mut files = t.files();
                let f = files.get(int(a[0]))?;
                files.alloc(f, false, 0)
            }
            dup2 | dup3 => {
                let (old, new) = (int(a[0]), int(a[1]));
                let flags = if no == dup3 { a[2] } else { 0 };
                let mut files = t.files();
                let f = files.get(old)?;
                if old == new {
                    return if no == dup3 { Err(EINVAL) } else { Ok(new) };
                }
                if !(0..files.limit as i64).contains(&new) {
                    return Err(EBADF);
                }
                files.put(new as usize, f, flags & O_CLOEXEC != 0);
                Ok(new)
            }
            fcntl => {
                let fd = int(a[0]);
                let mut files = t.files();
                match a[1] {
                    F_DUPFD | F_DUPFD_CLOEXEC => {
                        let f = files.get(fd)?;
                        files.alloc(f, a[1] == F_DUPFD_CLOEXEC, a[2] as usize)
                    }
                    F_GETFD => Ok(if files.entry_mut(fd)?.cloexec { FD_CLOEXEC as i64 } else { 0 }),
                    F_SETFD => {
                        files.entry_mut(fd)?.cloexec = a[2] & FD_CLOEXEC != 0;
                        Ok(0)
                    }
                    F_GETFL => {
                        let f = files.get(fd)?;
                        Ok((access_mode(&f) | f.flags.load(Ordering::Relaxed)) as i64)
                    }
                    F_ADD_SEALS | F_GET_SEALS => {
                        let f = files.get(fd)?;
                        drop(files);
                        self.seals(&f, a[1], a[2] as u32)
                    }
                    F_SETFL => {
                        let f = files.get(fd)?;
                        f.flags.store(a[2] as u32 & (O_NONBLOCK | O_APPEND), Ordering::Relaxed);
                        Ok(0)
                    }
                    F_GETLK | F_SETLK | F_SETLKW | F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW => {
                        let f = files.get(fd)?;
                        drop(files);
                        self.record_lock(t, fd, &f, a[1], a[2])
                    }
                    F_GETPIPE_SZ | F_SETPIPE_SZ => {
                        let f = files.get(fd)?;
                        drop(files);
                        let Kind::Pipe(end) = &f.kind else { return Err(EBADF) };
                        let mut st = end.pipe.st.lock().unwrap();
                        if a[1] == F_SETPIPE_SZ {
                            // A power-of-two number of pages, at least one.
                            let want = a[2] as u32 as usize;
                            if want > 1 << 31 {
                                return Err(EINVAL);
                            }
                            let size = want.max(crate::mm::program_page_size() as usize).next_power_of_two();
                            if size > st.cap && size > self.sysctl.pipe_max_size() && !self.creds(t).capable(super::creds::CAP_SYS_RESOURCE) {
                                return Err(EPERM);
                            }
                            if size < st.buf.len() + st.reserved {
                                return Err(EBUSY);
                            }
                            st.cap = size;
                            end.pipe.cv.notify_all();
                            // Pollers too, as pipe_resize_ring wakes the write waitqueue:
                            // one that saw the pipe full may have room now.
                            drop(st);
                            EVENTS.bump_key(Arc::as_ptr(&end.pipe) as usize);
                            return Ok(size as i64);
                        }
                        Ok(st.cap as i64)
                    }
                    _ => Err(EINVAL),
                }
            }
            ioctl => {
                let f = t.files().get(int(a[0]))?;
                let cmd = a[1] as u32 as u64;
                match &f.kind {
                    Kind::Drm(d) => return super::drm::ioctl(d, cmd, a[2], &mut DrmIo { t }),
                    Kind::DmaBuf(d) => return super::drm::dma_ioctl(d, cmd, a[2], &mut DrmIo { t }),
                    Kind::Heap(h) => return h.ioctl(&self.phys, cmd, a[2], &mut DrmIo { t }),
                    Kind::Sync(s) => return super::drm::sync_ioctl(s, cmd, a[2], &mut DrmIo { t }),
                    Kind::Binder(b) => return self.binder_ioctl(t, &f, b, cmd, a[2]),
                    Kind::Ashmem(m) => return m.ioctl(cmd, a[2], &mut AshmemIo { t }),
                    Kind::Tun(n) => return n.ioctl(cmd, a[2], &mut AshmemIo { t }),
                    // FUSE_DEV_IOC_CLONE names the descriptor whose connection to join.
                    Kind::Fuse(d) => {
                        let other = if cmd == 0x8004_e500 { Some(t.files().get(t.proc.mm().read_u32(a[2])? as i32 as i64)?) } else { None };
                        let other = match other.as_deref().map(|o| &o.kind) {
                            Some(Kind::Fuse(o)) => Some(o),
                            Some(_) => return Err(EINVAL),
                            None => None,
                        };
                        return d.ioctl(cmd, other);
                    }
                    Kind::Uffd(u) => return u.ioctl(t, cmd, a[2]),
                    Kind::Evdev(c) => {
                        let (ret, bytes) = c.ioctl(cmd, || t.proc.mm().read_u32(a[2]).map(|v| v as i32))?;
                        if !bytes.is_empty() {
                            t.proc.mm().write(a[2], &bytes)?;
                        }
                        return Ok(ret);
                    }
                    Kind::Inotify(i) if cmd == 0x541b => {
                        t.proc.mm().write_u32(a[2], i.pending() as u32)?; // FIONREAD
                        return Ok(0);
                    }
                    // FIONREAD (SIOCINQ on a socket): what a read would find now. Java's
                    // available() asks this of whatever it is reading.
                    Kind::Pipe(end) if cmd == 0x541b => {
                        let n = if end.write { 0 } else { end.pipe.st.lock().unwrap().buf.len() };
                        t.proc.mm().write_u32(a[2], n.min(i32::MAX as usize) as u32)?;
                        return Ok(0);
                    }
                    Kind::Socket(s) if cmd == 0x541b => {
                        t.proc.mm().write_u32(a[2], s.unread().min(i32::MAX as usize) as u32)?;
                        return Ok(0);
                    }
                    Kind::Vsock(v) if cmd == 0x541b => {
                        t.proc.mm().write_u32(a[2], v.unread().min(i32::MAX as usize) as u32)?;
                        return Ok(0);
                    }
                    Kind::Block(b) => {
                        self.block_ioctl_allowed(t, &f, cmd)?;
                        return self.blocks.ioctl(b.devt, cmd, a[2], &mut BlockCaller { k: self, t });
                    }
                    Kind::LoopControl => return self.blocks.loop_control(cmd, a[2]),
                    // dm-ioctl.c: "only root can play with this".
                    Kind::DmControl => {
                        self.need_cap(t, super::creds::CAP_SYS_ADMIN, "a device-mapper ioctl", EACCES)?;
                        return self.blocks.dm_ioctl(cmd, a[2], &mut BlockCaller { k: self, t });
                    }
                    Kind::Pty(p) if cmd == super::pty::TIOCGPTPEER => {
                        let file = File::new(Kind::Pty(p.peer()?), (a[2] & O_NONBLOCK as u64) as u32);
                        return t.files().alloc(file, a[2] & O_CLOEXEC != 0, 0);
                    }
                    Kind::Pty(p) if !matches!(a[1], 0x5450 | 0x5451 | 0x5421) => return p.ioctl(t, cmd, a[2]),
                    // FIONREAD, SIOCOUTQ, SIOCATMARK, SIOCGSTAMP: its own queues.
                    Kind::Inet(s) if matches!(cmd, 0x541b | 0x5411 | 0x8905 | 0x8906) => return self.inet_queue_ioctl(t, s, cmd, a[2]),
                    // Socket ioctls (SIOC*): the interfaces.
                    Kind::Inet(_) if (0x8900..0x89ff).contains(&cmd) => return self.inet_ioctl(t, cmd, a[2]),
                    Kind::Node(_) | Kind::Mem(_) if INODE_FLAG_IOCTLS.contains(&cmd) => {
                        let node = match &f.kind {
                            Kind::Node(nf) => nf.lock().unwrap().node.clone(),
                            Kind::Mem(m) => m.node.clone().ok_or(ENOTTY)?,
                            _ => unreachable!(),
                        };
                        return self.inode_flags_ioctl(t, &node, cmd, a[2]);
                    }
                    _ => {}
                }
                const FIONCLEX: u64 = 0x5450;
                const FIOCLEX: u64 = 0x5451;
                const FIONBIO: u64 = 0x5421;
                let fd = int(a[0]);
                let mut files = t.files();
                match a[1] {
                    FIOCLEX | FIONCLEX => {
                        files.entry_mut(fd)?.cloexec = a[1] == FIOCLEX;
                        Ok(0)
                    }
                    FIONBIO => {
                        let f = files.get(fd)?;
                        let on = t.proc.mm().read_u32(a[2])? != 0;
                        if on { f.flags.fetch_or(O_NONBLOCK, Ordering::Relaxed) } else { f.flags.fetch_and(!O_NONBLOCK, Ordering::Relaxed) };
                        Ok(0)
                    }
                    _ => files.get(fd).and(Err(ENOTTY)), // nothing is a terminal yet
                }
            }
            fstatfs => {
                let f = t.files().get(int(a[0]))?;
                let node = match &f.kind {
                    Kind::Node(nf) => Some(nf.lock().unwrap().node.clone()),
                    Kind::Mem(m) => m.node.clone(),
                    Kind::Special(s) => Some(s.node.clone()),
                    _ => None,
                };
                let bytes = match node {
                    Some(n) => super::mount::statfs_node(self.vfs()?, &n),
                    None => super::mount::statfs_bytes(if matches!(f.kind, Kind::Mem(_)) { "tmpfs" } else { "pipefs" }, 0),
                };
                t.proc.mm().write(a[1], &bytes)?;
                Ok(0)
            }
            statfs => {
                let path = t.proc.mm().read_cstr(a[0])?;
                let node = self.resolve(t, AT_FDCWD, &path, true)?;
                t.proc.mm().write(a[1], &super::mount::statfs_node(self.vfs()?, &node))?;
                Ok(0)
            }
            umask => Ok(t.proc.umask.swap(a[0] as u32 & 0o777, Ordering::Relaxed) as i64),
            pipe2 => {
                let st = PipeState { buf: VecDeque::new(), readers: 1, writers: 1, cap: pipe_cap(), reserved: 0, held: false };
                let shared = Arc::new(Pipe { st: Mutex::new(st), cv: Default::default() });
                let flags = a[1] as u32 & O_NONBLOCK;
                let cloexec = a[1] & O_CLOEXEC != 0;
                let r = File::new(Kind::Pipe(PipeEnd { pipe: shared.clone(), write: false }), flags);
                let w = File::new(Kind::Pipe(PipeEnd { pipe: shared, write: true }), flags);
                let (rfd, wfd) = {
                    let mut files = t.files();
                    let rfd = files.alloc(r, cloexec, 0)?;
                    match files.alloc(w, cloexec, 0) {
                        Ok(wfd) => (rfd, wfd),
                        Err(e) => {
                            files.fds[rfd as usize] = None;
                            return Err(e);
                        }
                    }
                };
                let mut fds = [0u8; 8];
                fds[..4].copy_from_slice(&(rfd as i32).to_le_bytes());
                fds[4..].copy_from_slice(&(wfd as i32).to_le_bytes());
                if let Err(e) = t.proc.mm().write(a[0], &fds) {
                    let mut files = t.files();
                    files.fds[rfd as usize] = None;
                    files.fds[wfd as usize] = None;
                    return Err(e);
                }
                Ok(0)
            }
            ppoll => self.ppoll(t, a[0], a[1], a[2], a[3]),
            pselect6 => self.pselect6(t, a),
            sendfile => {
                let (out_fd, in_fd, off, count) = (int(a[0]), int(a[1]), a[2], a[3]);
                let out = t.files().get(out_fd)?;
                if out.flags.load(Ordering::Relaxed) & O_APPEND != 0 {
                    return Err(EINVAL);
                }
                let input = t.files().get(in_fd)?;
                // A pipe can't be read from: do_sendfile reads with do_splice_read, which is
                // EINVAL for a file with no splice_read, and pipefifo_fops has none. With an
                // offset it is ESPIPE first, as a pipe has no FMODE_PREAD. Either before
                // anything is held or waited for, so that only splice holds a pipe's read
                // side. Linux waits for room in an output pipe before it finds the EINVAL.
                if matches!(&input.kind, Kind::Pipe(end) if !end.write) {
                    return Err(if off != 0 { ESPIPE } else if may_write(&out) { EINVAL } else { EBADF });
                }
                let at = if off == 0 { None } else { Some(t.proc.mm().read_u64(off)?) };
                self.copy_between(t, &input, at, &out, None, count, off, false, None)
            }
            // Android copies into install sessions with this. No page moves, which
            // nothing can tell apart from a copy but for the time it takes. In do_splice's
            // order: offsets on pipes, then access, then each case's own checks, all
            // before anything waits or moves.
            splice => {
                const SPLICE_F_ALL: u64 = 0xf; // MOVE, NONBLOCK, MORE, GIFT
                const SPLICE_F_NONBLOCK: u64 = 2;
                let (fd_in, off_in, fd_out, off_out, count, flags) = (int(a[0]), a[1], int(a[2]), a[3], a[4], a[5]);
                // Nothing to move is 0 before anything else is looked at, as on Linux.
                if count == 0 {
                    return Ok(0);
                }
                if flags & !SPLICE_F_ALL != 0 {
                    return Err(EINVAL);
                }
                // The open files, for the whole call: another thread may close or dup2
                // over either number while this waits, and Linux keeps the files it found.
                let input = t.files().get(fd_in)?;
                let output = t.files().get(fd_out)?;
                let (ipipe, opipe) = (pipe_of(&input), pipe_of(&output));
                // Pipes have no offsets.
                if (off_in != 0 && ipipe.is_some()) || (off_out != 0 && opipe.is_some()) {
                    return Err(ESPIPE);
                }
                let at = if off_in == 0 { None } else { Some(t.proc.mm().read_u64(off_in)?) };
                let to = if off_out == 0 { None } else { Some(t.proc.mm().read_u64(off_out)?) };
                if !may_read(&input) || !may_write(&output) {
                    return Err(EBADF);
                }
                let nonblock = flags & SPLICE_F_NONBLOCK != 0;
                let sigpipe = |e| {
                    if e == EPIPE {
                        self.send_thread_signal(t, super::signal::SIGPIPE, super::signal::SigInfo::user(super::signal::SIGPIPE, t.proc.pid));
                    }
                    e
                };
                match (ipipe, opipe) {
                    (Some(ip), Some(op)) => {
                        // "Splicing to self would be fun, but...": the same pipe, through
                        // any two of its descriptors, is EINVAL.
                        if std::ptr::eq(ip, op) {
                            return Err(EINVAL);
                        }
                        // Either end's O_NONBLOCK counts as the flag.
                        let nonblock = nonblock || input.nonblock() || output.nonblock();
                        ip.splice_to(op, t, count.min(IO_MAX) as usize, nonblock).map(|n| n as i64).map_err(sigpipe)
                    }
                    (Some(_), None) => {
                        // Into a file or socket: an offset only where it can take one,
                        // never appending, and a range that fits (rw_verify_area).
                        if to.is_some() && !positional(&output) {
                            return Err(EINVAL);
                        }
                        if output.flags.load(Ordering::Relaxed) & O_APPEND != 0 {
                            return Err(EINVAL);
                        }
                        verify_area(to.or_else(|| file_pos(&output)).unwrap_or(0), count)?;
                        if !splice_writes(&output) {
                            return Err(EINVAL);
                        }
                        // The input pipe waits by the flag or its own O_NONBLOCK (copy_between);
                        // the output by its own alone (splice_to_socket's MSG_DONTWAIT).
                        let n = self.copy_between(t, &input, None, &output, to, count, 0, nonblock, None)?;
                        if let Some(o) = to {
                            t.proc.mm().write_u64(off_out, o + n as u64)?;
                        }
                        Ok(n)
                    }
                    (None, Some(op)) => {
                        // From a file or socket: an offset only where it can take one, and
                        // a range that fits (rw_verify_area).
                        if at.is_some() && !positional(&input) {
                            return Err(EINVAL);
                        }
                        verify_area(at.or_else(|| file_pos(&input)).unwrap_or(0), count)?;
                        // Linux finds this in do_splice_read, after wait_for_space; it is
                        // refused here before the room is held, so that nothing waits for,
                        // or holds the pipe for, a splice that can't happen.
                        if !splice_reads(&input) {
                            return Err(EINVAL);
                        }
                        // The output pipe's O_NONBLOCK counts as the flag. The input goes
                        // by its own, and a unix stream by the flag too (read_file).
                        let nonblock = nonblock || output.nonblock();
                        // Into a pipe, Linux moves only what the pipe has room for, once it
                        // has room for anything, and holds it while it reads the input:
                        // what is read here is gone from the input, and must not then wait
                        // in the pipe for a reader that may be this thread. Android's
                        // streamed install (adb install) splices a socket into a pipe and
                        // then the pipe into a file, 512 KiB asked for at a time, on one thread.
                        let room = op.reserve(t, count.min(IO_MAX) as usize, nonblock).map_err(sigpipe)?;
                        let n = room.n as u64;
                        self.copy_between(t, &input, at, &output, None, n, off_in, nonblock, Some(room))
                    }
                    (None, None) => Err(EINVAL),
                }
            }
            copy_file_range => {
                if a[5] != 0 {
                    return Err(EINVAL);
                }
                let (in_off, out_off) = (a[1], a[3]);
                let at = if in_off == 0 { None } else { Some(t.proc.mm().read_u64(in_off)?) };
                let to = if out_off == 0 { None } else { Some(t.proc.mm().read_u64(out_off)?) };
                let input = t.files().get(int(a[0]))?;
                let output = t.files().get(int(a[2]))?;
                // Regular files only, a pipe at either end being EINVAL before access is
                // looked at (generic_file_rw_checks), and before anything is held or waited
                // for: a copy from a full pipe into itself would wait in its write for
                // readers that wait for its own hold.
                if pipe_of(&input).is_some() || pipe_of(&output).is_some() {
                    return Err(EINVAL);
                }
                let n = self.copy_between(t, &input, at, &output, to, a[4], in_off, false, None)?;
                if let Some(o) = to {
                    t.proc.mm().write_u64(out_off, o + n as u64)?;
                }
                Ok(n)
            }
            mknodat | mkdirat | unlinkat | symlinkat | linkat | renameat | renameat2 | truncate | ftruncate | fallocate | fchmod
            | fchmodat | fchmodat2 | fchown | fchownat | sync | fsync | fdatasync | utimensat | memfd_create => self.change_syscall(no, t, a),
            inotify_init1 => {
                const IN_NONBLOCK: u64 = 0o4000;
                const IN_CLOEXEC: u64 = 0o2000000;
                if a[0] & !(IN_NONBLOCK | IN_CLOEXEC) != 0 {
                    return Err(EINVAL);
                }
                let f = File::new(Kind::Inotify(super::inotify::Inotify::new()), (a[0] & IN_NONBLOCK) as u32);
                t.files().alloc(f, a[0] & IN_CLOEXEC != 0, 0)
            }
            inotify_add_watch | inotify_rm_watch => {
                let f = t.files().get(int(a[0]))?;
                let Kind::Inotify(i) = &f.kind else { return Err(EINVAL) };
                if no == inotify_rm_watch {
                    return i.rm_watch(a[1] as i32);
                }
                let mask = a[2] as u32;
                let path = t.proc.mm().read_cstr(a[1])?;
                let node = self.resolve(t, AT_FDCWD, &path, super::inotify::follow(mask))?;
                self.node_permission(t, &self.creds(t), &node, super::perm::MAY_READ)?;
                let is_dir = self.vfs()?.stat(&node)?.mode & S_IFMT == S_IFDIR;
                i.add_watch(&node.path, is_dir, mask)
            }
            eventfd2 => {
                // Only O_CLOEXEC, O_NONBLOCK and EFD_SEMAPHORE (do_eventfd). Chromium's
                // mojo asks with every bit set and expects EINVAL to say eventfd is
                // there; a descriptor instead fails its CHECK and kills the process.
                if a[1] as u32 & !(O_CLOEXEC as u32 | O_NONBLOCK | 1) != 0 {
                    return Err(EINVAL);
                }
                let f = File::new(Kind::Event(EventFd::new(a[0] as u32 as u64, a[1])), a[1] as u32 & O_NONBLOCK);
                t.files().alloc(f, a[1] & O_CLOEXEC != 0, 0)
            }
            epoll_create1 => {
                if a[0] & !O_CLOEXEC != 0 {
                    return Err(EINVAL);
                }
                let f = File::new(Kind::Epoll(Epoll::default()), 0);
                t.files().alloc(f, a[0] & O_CLOEXEC != 0, 0)
            }
            epoll_ctl => {
                let (ep, target) = {
                    let files = t.files();
                    (files.get(int(a[0]))?, files.get(int(a[2]))?)
                };
                let Kind::Epoll(epoll) = &ep.kind else { return Err(EINVAL) };
                if Arc::ptr_eq(&ep, &target) {
                    return Err(EINVAL);
                }
                let (events, data) = if a[1] == 2 {
                    (0, 0) // EPOLL_CTL_DEL ignores the event
                } else {
                    let (size, data_off) = self.arch.epoll_event_layout();
                    let b = t.proc.mm().read_vec(a[3], size)?;
                    (u32::from_le_bytes(b[0..4].try_into().unwrap()), u64::from_le_bytes(b[data_off..data_off + 8].try_into().unwrap()))
                };
                epoll.ctl(a[1], int(a[2]) as i32, &target, events, data).map(|_| 0)
            }
            epoll_pwait => self.epoll_pwait(t, int(a[0]), a[1], int(a[2]), int(a[3]), a[4]),
            // Same wait as epoll_pwait; the timeout is a timespec (NULL blocks).
            // libgui's BLASTBufferQueue waits this way for a buffer release.
            epoll_pwait2 => {
                let ms = epoll_timespec_ms(t, a[3])?;
                self.epoll_pwait(t, int(a[0]), a[1], int(a[2]), ms, a[4])
            }
            userfaultfd => {
                let f = File::new(Kind::Uffd(super::uffd::create(a[0])?), a[0] as u32 & O_NONBLOCK);
                t.files().alloc(f, a[0] & O_CLOEXEC != 0, 0)
            }
            timerfd_create => {
                let tf = TimerFd::new(a[0], self.boot)?;
                let f = File::new(Kind::Timer(tf), a[1] as u32 & O_NONBLOCK);
                t.files().alloc(f, a[1] & O_CLOEXEC != 0, 0)
            }
            timerfd_settime => {
                let f = t.files().get(int(a[0]))?;
                let Kind::Timer(tf) = &f.kind else { return Err(EINVAL) };
                let new = t.proc.mm().read_vec(a[2], 32)?;
                let old = tf.settime(a[1], &new);
                if a[3] != 0 {
                    t.proc.mm().write(a[3], &old)?;
                }
                Ok(0)
            }
            timerfd_gettime => {
                let f = t.files().get(int(a[0]))?;
                let Kind::Timer(tf) = &f.kind else { return Err(EINVAL) };
                t.proc.mm().write(a[1], &tf.gettime())?;
                Ok(0)
            }
            signalfd4 => {
                let mask = t.proc.mm().read_u64(a[1])? & !((1 << 8) | (1 << 18)); // never SIGKILL/SIGSTOP
                if int(a[0]) != -1 {
                    let f = t.files().get(int(a[0]))?;
                    let Kind::Signal(sf) = &f.kind else { return Err(EINVAL) };
                    sf.mask.store(mask, Ordering::Relaxed);
                    return Ok(int(a[0]));
                }
                let f = File::new(Kind::Signal(SignalFd { mask: AtomicU64::new(mask) }), a[3] as u32 & O_NONBLOCK);
                t.files().alloc(f, a[3] & O_CLOEXEC != 0, 0)
            }
            _ => Err(ENOSYS),
        }
    }

    fn vfs(&self) -> Result<&crate::vfs::Vfs, i64> {
        self.vfs.as_deref().ok_or(ENOENT)
    }

    pub(super) fn dir_path(&self, t: &Thread, dirfd: i64) -> Result<String, i64> {
        if dirfd == AT_FDCWD {
            return Ok(t.proc.cwd.lock().unwrap().clone());
        }
        let f = t.files().get(dirfd)?;
        let Kind::Node(nf) = &f.kind else { return Err(ENOTDIR) };
        let nf = nf.lock().unwrap();
        if nf.stat.mode & S_IFMT != S_IFDIR {
            return Err(ENOTDIR);
        }
        Ok(nf.node.path.clone())
    }

    pub(super) fn resolve(&self, t: &Thread, dirfd: i64, path: &str, follow: bool) -> Result<Node, i64> {
        // /proc/self and /proc/thread-self name the caller.
        let rewritten;
        let path = if let Some(rest) = path.strip_prefix("/proc/self").filter(|r| r.is_empty() || r.starts_with('/')) {
            rewritten = format!("/proc/{}{rest}", t.proc.pid);
            rewritten.as_str()
        } else if let Some(rest) = path.strip_prefix("/proc/thread-self").filter(|r| r.is_empty() || r.starts_with('/')) {
            rewritten = format!("/proc/{}/task/{}{rest}", t.proc.pid, t.tid);
            rewritten.as_str()
        } else {
            path
        };
        // Magic links: reopening the file itself, not its name.
        let self_pid = format!("/proc/{}/", t.proc.pid);
        let proc_rel = path.strip_prefix("/proc/self/").or_else(|| path.strip_prefix(self_pid.as_str()));
        if let Some(rel) = proc_rel.filter(|_| follow) {
            if rel == "exe" {
                let exe = t.proc.exe.lock().unwrap().clone();
                return self.vfs()?.resolve("/", &exe, true);
            }
            if let Some(fd) = rel.strip_prefix("fd/").and_then(|n| n.parse::<i64>().ok()) {
                let f = t.files().get(fd).map_err(|_| ENOENT)?;
                return match &f.kind {
                    Kind::Node(nf) => Ok(nf.lock().unwrap().node.clone()),
                    Kind::Mem(m) => m.node.clone().ok_or(ENOENT),
                    _ => Err(ENOENT),
                };
            }
        }
        let base = if path.starts_with('/') { "/".to_string() } else { self.dir_path(t, dirfd)? };
        self.walk(t, &base, path, follow)
    }

    /// A caller's path walk from `base`: search permission on each directory it looks in.
    pub(super) fn walk(&self, t: &Thread, base: &str, path: &str, follow: bool) -> Result<Node, i64> {
        let vfs = self.vfs()?;
        match self.searcher(t) {
            Some(s) => vfs.resolve_as(base, path, follow, Some(&s)),
            None => vfs.resolve(base, path, follow),
        }
    }

    /// A caller's walk to the directory a path's last name is in (see walk).
    pub(super) fn walk_parent(&self, t: &Thread, base: &str, path: &str) -> Result<(Node, String), i64> {
        let vfs = self.vfs()?;
        match self.searcher(t) {
            Some(s) => vfs.resolve_parent_as(base, path, Some(&s)),
            None => vfs.resolve_parent(base, path),
        }
    }

    fn openat(&self, t: &Arc<Thread>, dirfd: i64, path: u64, flags: u64, mode: u64) -> Result<i64, i64> {
        let path = t.proc.mm().read_cstr(path)?;
        let cloexec = flags & O_CLOEXEC != 0;
        let status = flags as u32 & (O_NONBLOCK | O_APPEND);
        let access = flags as u32 & O_ACCMODE;
        let of = self.arch.open_flags();
        if flags & O_TMPFILE == O_TMPFILE {
            return Err(EOPNOTSUPP);
        }
        let creating = flags & O_CREAT != 0;
        let exclusive = creating && flags & O_EXCL != 0;
        let mut lost_races = 0;
        let mut created = false;
        let node = loop {
            match self.resolve(t, dirfd, &path, flags & of.nofollow == 0) {
                Ok(_) if exclusive => return Err(EEXIST),
                Ok(n) => break n,
                Err(ENOENT) if creating => {
                    let (dir, name) = self.parent(t, dirfd, &path)?;
                    if super::perm::enforcing() {
                        self.may_create(t, &self.creds(t), &dir)?;
                    }
                    let asked = self.strip_sgid(t, &dir, S_IFREG | (mode as u32 & 0o7777));
                    let (owner, _) = self.new_owner(t, &dir)?;
                    match self.vfs()?.create_as(&dir, &name, asked & !t.proc.umask.load(Ordering::Relaxed), 0, owner) {
                        Ok(node) => {
                            inotify::notify(&inotify::join(&dir.path, &name), inotify::IN_CREATE, 0);
                            created = true;
                            break node;
                        }
                        // Another thread made it since the lookup: without O_EXCL,
                        // open that one (SQLite falls back to read-only otherwise).
                        // Bounded, as a dangling symlink stays ENOENT, then EEXIST.
                        Err(EEXIST) if !exclusive && lost_races < 8 => lost_races += 1,
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            }
        };
        let vfs = self.vfs()?;
        let stat = vfs.stat(&node)?;
        // A file open() made is the caller's to use however it asked; a path-only
        // descriptor opens nothing. Links and directories opened for writing fail below first.
        let refused_anyway = stat.mode & S_IFMT == S_IFLNK || (stat.mode & S_IFMT == S_IFDIR && access != 0);
        // Truncating needs a writable mount whatever the access mode (do_open's
        // mnt_want_write).
        if flags & O_TRUNC != 0 && flags & O_PATH == 0 && !created && stat.mode & S_IFMT == S_IFREG && vfs.readonly(&node) {
            return Err(EROFS);
        }
        if !created && flags & O_PATH == 0 && !refused_anyway {
            self.may_open(t, &node, &stat, access, flags & O_TRUNC != 0)?;
        }
        let device = (matches!(stat.mode & S_IFMT, S_IFCHR | S_IFBLK) && flags & O_PATH == 0).then(|| (node.clone(), stat.clone()));
        let kind = match stat.mode & S_IFMT {
            // A path-only descriptor: nothing behind it is opened.
            _ if flags & O_PATH != 0 => Kind::Node(NodeFile::open(vfs, node, stat, false)),
            // Only O_NOFOLLOW leaves a link here, and a link can't be opened.
            S_IFLNK => return Err(ELOOP),
            S_IFCHR => match stat.rdev {
                0x103 => Kind::Null,
                0x105 => Kind::Zero,
                0x108 | 0x109 => Kind::Random,
                0x10b => Kind::Kmsg,
                super::trace::MARKER_RDEV => Kind::TraceMarker,
                super::pty::PTMX => Kind::Pty(super::pty::open_master(self.vfs.clone())?),
                r if super::pty::is_slave(r) => Kind::Pty(super::pty::open_slave(r)?),
                r if r == block::makedev(block::MISC_MAJOR, block::LOOP_CONTROL_MINOR) => Kind::LoopControl,
                r if r == block::makedev(block::MISC_MAJOR, block::DM_CONTROL_MINOR) => Kind::DmControl,
                r if super::drm::is_node(r) => Kind::Drm(self.drm.as_ref().ok_or(ENXIO)?.open(r)),
                r if super::heap::open(r).is_some() => Kind::Heap(super::heap::open(r).ok_or(ENODEV)?),
                r if r == super::ashmem::rdev() => Kind::Ashmem(super::ashmem::Ashmem::new()),
                r if r == super::net::tun_rdev() => Kind::Tun(super::net::Tun::new()),
                r if r == super::fuse::rdev() => Kind::Fuse(super::fuse::Dev::new()),
                r if block::major(r) == super::evdev::INPUT_MAJOR => Kind::Evdev(super::evdev::open(r).ok_or(ENXIO)?),
                rdev => binder::file_for(t, rdev).ok_or(ENXIO)?,
            },
            S_IFBLK if self.blocks.device(stat.rdev).is_some() => Kind::Block(BlockOpen { devt: stat.rdev, pos: Mutex::new(0) }),
            S_IFBLK => return Err(ENXIO),
            unix::S_IFSOCK if flags & O_PATH == 0 => return Err(ENXIO),
            S_IFDIR if access != 0 => return Err(EISDIR),
            _ if flags & of.directory != 0 && stat.mode & S_IFMT != S_IFDIR => return Err(ENOTDIR),
            S_IFREG if super::selinux::is_special(vfs, &node) => Kind::Special(SpecialOpen {
                file: super::selinux::open(self, vfs, &node)?,
                node,
                pos: Mutex::new(0),
                readable: access != O_WRONLY,
                writable: access == O_WRONLY || access == O_RDWR,
            }),
            // Kernel files take each write as a value, so they keep no open contents.
            S_IFREG if vfs.write_ok(&node) => Kind::Node(NodeFile::open(vfs, node, stat, access != 0)),
            S_IFREG if vfs.writable(&node) => {
                let file = vfs.mem_file(&node).ok_or(EIO)?;
                // O_RDONLY | O_TRUNC truncates too, as on Linux: may_open asked
                // for write permission. A file open just made isn't truncated.
                if flags & O_TRUNC != 0 && !created {
                    // No descriptor, no truncation (Linux takes the slot first).
                    if !t.files().has_room() {
                        return Err(EMFILE);
                    }
                    self.remove_privs(t, &node, &file)?;
                    file.truncate(0)?;
                }
                Kind::Mem(MemOpen {
                    name: node.path.clone(),
                    node: Some(node),
                    opened: stat,
                    file,
                    pos: Mutex::new(0),
                    readable: access != O_WRONLY,
                    writable: access == O_WRONLY || access == O_RDWR,
                })
            }
            _ if access != 0 => return Err(EROFS),
            // Through a read-only mount it's still the same live file.
            S_IFREG if vfs.mem_file(&node).is_some() => Kind::Mem(MemOpen {
                name: node.path.clone(),
                file: vfs.mem_file(&node).ok_or(EIO)?,
                node: Some(node),
                opened: stat,
                pos: Mutex::new(0),
                readable: true,
                writable: false,
            }),
            _ => Kind::Node(NodeFile::open(vfs, node, stat, false)),
        };
        let file = File::new(kind, status);
        let _ = file.opened_for.set(access);
        file.path_only.store(flags & O_PATH != 0, Ordering::Relaxed);
        if let Some(device) = device {
            let _ = file.device.set(device);
        }
        t.files().alloc(file, cloexec, 0)
    }

    /// (directory, final name) of a path relative to `dirfd`.
    fn parent(&self, t: &Thread, dirfd: i64, path: &str) -> Result<(Node, String), i64> {
        let base = if path.starts_with('/') { "/".to_string() } else { self.dir_path(t, dirfd)? };
        self.walk_parent(t, &base, path)
    }

    /// The (uid, gid) of what is about to be made in `dir`, and the mode bits a new
    /// subdirectory gets besides its own. A new node belongs to its creator; a set-gid
    /// directory passes on its group, and to subdirectories the bit itself
    /// (inode_init_owner). Not in a cgroup, whose directories are always their maker's
    /// (cgroup_kn_set_ugid). On a fuse mount the creator is the daemon, which makes the
    /// file on the lower filesystem.
    pub(super) fn new_owner(&self, t: &Thread, dir: &Node) -> Result<((u32, u32), u32), i64> {
        const S_ISGID: u32 = 0o2000;
        let vfs = self.vfs()?;
        let parent = vfs.stat(dir)?;
        let c = self.creds(t);
        let (fsuid, fsgid) = super::fuse::conn_of(dir).and_then(|c| c.daemon()).unwrap_or((c.fsuid, c.fsgid));
        let inherited = if vfs.fs_type(dir).starts_with("cgroup") { 0 } else { parent.mode & S_ISGID };
        Ok(((fsuid, if inherited != 0 { parent.gid } else { fsgid }), inherited))
    }

    /// mode_strip_sgid, on the mode asked for before the umask: a file asked to
    /// be set-gid and group-executable in a set-gid directory, by someone neither
    /// in the directory's group nor holding CAP_FSETID, isn't set-gid.
    fn strip_sgid(&self, t: &Thread, dir: &Node, mode: u32) -> u32 {
        const S_ISGID: u32 = 0o2000;
        if mode & (S_ISGID | 0o010) != S_ISGID | 0o010 || mode & S_IFMT == S_IFDIR {
            return mode;
        }
        let Ok(parent) = self.vfs().and_then(|v| v.stat(dir)) else { return mode };
        let c = self.creds(t);
        if parent.mode & S_ISGID == 0 || c.in_group(parent.gid) || c.capable(super::perm::CAP_FSETID) {
            return mode;
        }
        mode & !S_ISGID
    }

    /// The working directory itself: no walk, so no search permission.
    fn cwd_node(&self, t: &Thread) -> Result<Node, i64> {
        let cwd = t.proc.cwd.lock().unwrap().clone();
        self.vfs()?.resolve("/", &cwd, true)
    }

    /// The node a path-or-fd syscall (fchmodat, utimensat…) refers to.
    pub(super) fn target(&self, t: &Thread, dirfd: i64, path: u64, flags: u64) -> Result<Node, i64> {
        let p = if path == 0 { String::new() } else { t.proc.mm().read_cstr(path)? };
        if path != 0 && p.is_empty() && flags & AT_EMPTY_PATH != 0 && dirfd == AT_FDCWD {
            return self.cwd_node(t);
        }
        if p.is_empty() && (path == 0 || flags & AT_EMPTY_PATH != 0) {
            let f = t.files().get(dirfd)?;
            return match &f.kind {
                Kind::Node(nf) => Ok(nf.lock().unwrap().node.clone()),
                Kind::Mem(m) => m.node.clone().ok_or(EBADF),
                _ => Err(EBADF),
            };
        }
        self.resolve(t, dirfd, &p, flags & AT_SYMLINK_NOFOLLOW == 0)
    }

    fn mem(&self, t: &Thread, fd: i64) -> Result<Arc<File>, i64> {
        let f = t.files().get(fd)?;
        match &f.kind {
            Kind::Mem(_) => Ok(f),
            Kind::Node(_) => Err(EINVAL),
            _ => Err(EINVAL),
        }
    }

    /// FS_IOC_GETFLAGS and FS_IOC_SETFLAGS, FS_IOC_FSGETXATTR and FS_IOC_FSSETXATTR on
    /// a file of /data's tmpfs, which stands in for ext4: vold marks each app's
    /// directories in shared storage with a quota project id its files inherit.
    fn inode_flags_ioctl(&self, t: &Thread, node: &Node, cmd: u64, arg: u64) -> Result<i64, i64> {
        const FS_XFLAG_PROJINHERIT: u32 = 0x200;
        let vfs = self.vfs()?;
        // A fuse daemon would be asked, and MediaProvider's answers no ioctls.
        if super::fuse::is_fuse(vfs, node) {
            return Err(ENOTTY);
        }
        let (flags, projid) = vfs.fs_flags(node)?;
        let projinherit = crate::tmpfs::FS_PROJINHERIT_FL;
        match cmd {
            FS_IOC_GETFLAGS | FS_IOC32_GETFLAGS => t.proc.mm().write_u32(arg, flags).map(|_| 0),
            FS_IOC_FSGETXATTR => {
                let mut fsx = [0u8; 28];
                fsx[0..4].copy_from_slice(&(if flags & projinherit != 0 { FS_XFLAG_PROJINHERIT } else { 0 }).to_le_bytes());
                fsx[12..16].copy_from_slice(&projid.to_le_bytes());
                t.proc.mm().write(arg, &fsx).map(|_| 0)
            }
            _ => {
                // inode_owner_or_capable, as for chmod.
                if super::perm::enforcing() && super::perm::applies(vfs, node) && !self.creds(t).owns(&vfs.stat(node)?) {
                    return Err(EPERM);
                }
                if cmd == FS_IOC_FSSETXATTR {
                    let mut fsx = [0u8; 28];
                    t.proc.mm().read(arg, &mut fsx)?;
                    let xflags = u32::from_le_bytes(fsx[0..4].try_into().unwrap());
                    let projid = u32::from_le_bytes(fsx[12..16].try_into().unwrap());
                    let flags = flags & !projinherit | if xflags & FS_XFLAG_PROJINHERIT != 0 { projinherit } else { 0 };
                    return vfs.set_fs_flags(node, flags, projid).map(|_| 0);
                }
                let new = t.proc.mm().read_u32(arg)?;
                // Kept, though nothing acts on them; immutable and append-only would need enforcing.
                const SETTABLE: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x40 | 0x80 | 0x1_0000 | 0x2_0000 | 0x8_0000 | 0x2000_0000 | 0x4000_0000;
                if new & !SETTABLE != 0 {
                    return Err(EOPNOTSUPP);
                }
                vfs.set_fs_flags(node, new, projid).map(|_| 0)
            }
        }
    }

    /// chmod of `node`, with perm.rs's rules.
    fn chmod(&self, t: &Thread, node: &Node, mode: u32) -> Result<(), i64> {
        let vfs = self.vfs()?;
        if vfs.readonly(node) {
            return Err(EROFS);
        }
        // MediaProvider's daemon never changes a mode or owner, and says it did.
        if super::fuse::is_fuse(vfs, node) {
            return Ok(());
        }
        let mode = if super::perm::enforcing() { self.chmod_mode(t, node, mode)? } else { mode };
        vfs.set_attr(node, Some(mode), None, None)
    }

    /// chown of `node`, with perm.rs's rules: a non-directory loses set-uid and maybe set-gid.
    fn chown(&self, t: &Thread, node: &Node, uid: u32, gid: u32) -> Result<(), i64> {
        let vfs = self.vfs()?;
        if vfs.readonly(node) {
            return Err(EROFS);
        }
        if super::fuse::is_fuse(vfs, node) {
            return Ok(());
        }
        self.chown_check(t, node, uid, gid)?;
        if !super::perm::enforcing() || vfs.stat(node)?.mode & S_IFMT == S_IFDIR {
            return vfs.set_attr(node, None, Some((uid, gid)), None);
        }
        // One step on tmpfs (notify_change): set-uid goes, set-gid as
        // setattr_should_drop_sgid says, decided on the mode as it is then so a
        // chmod meanwhile isn't undone; the capabilities go; the owner changes.
        // A mode rewritten so keeps set-gid only for a group the caller is in
        // (setattr_copy, with the new group).
        use super::perm::{CAP_FSETID, S_ISGID, S_ISUID};
        let c = self.creds(t);
        let fsetid = c.capable(CAP_FSETID);
        let kill = |mode: u32, cur: u32| {
            let mut bits = mode & S_ISUID;
            if mode & S_ISGID != 0 && (mode & 0o010 != 0 || !(c.in_group(cur) || fsetid)) {
                bits |= S_ISGID;
            }
            let new = if gid == u32::MAX { cur } else { gid };
            if bits != 0 && !(c.in_group(new) || fsetid) {
                bits |= S_ISGID;
            }
            bits
        };
        vfs.remove_privs(node, &kill, Some((uid, gid)))
    }

    /// file_remove_privs, when `node` is written or truncated: unless the writer
    /// has CAP_FSETID, set-uid goes, and set-gid if the file's group can run it or
    /// the writer isn't in that group (setattr_should_drop_suidgid); file
    /// capabilities always go. So new contents don't run with the old file's
    /// privileges. Nothing to look up for a file without them (tmpfs keeps
    /// track). Another writer may have taken them already; and a file whose
    /// last name is gone can't be run by name, while its descriptors still
    /// write it.
    fn remove_privs(&self, t: &Thread, node: &Node, file: &crate::tmpfs::MemFile) -> Result<(), i64> {
        use super::perm::{S_ISGID, S_ISUID};
        if !file.privileged() {
            return Ok(());
        }
        let c = self.creds(t);
        let fsetid = c.capable(super::perm::CAP_FSETID);
        // Decided on the mode and group as they are when tmpfs clears the bits,
        // under its lock, so a chmod meanwhile isn't undone.
        let kill = |mode: u32, gid: u32| -> u32 {
            if fsetid {
                return 0;
            }
            let sgid = mode & S_ISGID != 0 && (mode & 0o010 != 0 || !c.in_group(gid));
            mode & S_ISUID | if sgid { S_ISGID } else { 0 }
        };
        match self.vfs()?.remove_privs(node, &kill, None) {
            Err(ENOENT) => Ok(()),
            r => r,
        }
    }

    /// may_linkat with fs.protected_hardlinks: a hard link to someone else's file
    /// needs CAP_FOWNER, or a plain file the caller could read and write.
    fn may_link(&self, t: &Thread, c: &super::creds::Creds, old: &Node) -> Result<(), i64> {
        let vfs = self.vfs()?;
        if self.sysctl.get("fs/protected_hardlinks").trim() != "1" || !super::perm::applies(vfs, old) {
            return Ok(());
        }
        let st = vfs.stat(old)?;
        if c.owns(&st) {
            return Ok(());
        }
        let setid = st.mode & super::perm::S_ISUID != 0 || st.mode & (super::perm::S_ISGID | 0o010) == super::perm::S_ISGID | 0o010;
        let safe = st.mode & S_IFMT == S_IFREG && !setid && c.may_access(&st, super::perm::MAY_READ | super::perm::MAY_WRITE, true);
        if safe {
            return Ok(());
        }
        Err(self.denied(t, c, &old.path, &st, "a hard link to another's file", EPERM))
    }

    /// Namespace-changing and attribute syscalls over the writable mounts.
    fn change_syscall(&self, no: Sysno, t: &Arc<Thread>, a: [u64; 6]) -> Result<i64, i64> {
        use Sysno::*;
        let vfs = self.vfs()?;
        let enforcing = super::perm::enforcing();
        match no {
            mknodat | mkdirat => {
                let path = t.proc.mm().read_cstr(a[1])?;
                let (dir, name) = self.parent(t, int(a[0]), &path)?;
                if enforcing {
                    vfs.creatable(&dir, &name)?;
                    self.may_create(t, &self.creds(t), &dir)?;
                    if no == mknodat {
                        self.may_mknod(t, a[2] as u32)?;
                    }
                }
                let mask = t.proc.umask.load(Ordering::Relaxed);
                let (owner, inherited) = self.new_owner(t, &dir)?;
                if no == mkdirat {
                    // vfs_mkdir: only the permission bits and the sticky one can be asked for.
                    vfs.mkdir_as(&dir, &name, a[2] as u32 & 0o1777 & !mask | inherited, owner)?;
                } else {
                    vfs.create_as(&dir, &name, self.strip_sgid(t, &dir, a[2] as u32) & !mask, a[3], owner)?;
                }
                let isdir = if no == mkdirat { inotify::IN_ISDIR } else { 0 };
                inotify::notify(&inotify::join(&dir.path, &name), inotify::IN_CREATE | isdir, 0);
                Ok(0)
            }
            unlinkat => {
                let path = t.proc.mm().read_cstr(a[1])?;
                let (dir, name) = self.parent(t, int(a[0]), &path)?;
                let victim = vfs.resolve(&dir.path, &name, false);
                if let Ok(v) = &victim
                    && enforcing
                    && !vfs.readonly(&dir)
                {
                    self.may_delete(t, &self.creds(t), &dir, v)?;
                }
                vfs.unlink(&dir, &name, a[2] & AT_REMOVEDIR != 0)?;
                if let Ok(v) = victim {
                    unix::unlinked(vfs, &v);
                }
                let isdir = if a[2] & AT_REMOVEDIR != 0 { inotify::IN_ISDIR } else { 0 };
                inotify::notify(&inotify::join(&dir.path, &name), inotify::IN_DELETE | isdir, 0);
                Ok(0)
            }
            symlinkat => {
                let target = t.proc.mm().read_cstr(a[0])?;
                let path = t.proc.mm().read_cstr(a[2])?;
                let (dir, name) = self.parent(t, int(a[1]), &path)?;
                if enforcing {
                    vfs.creatable(&dir, &name)?;
                    self.may_create(t, &self.creds(t), &dir)?;
                }
                vfs.symlink_as(&dir, &name, &target, self.new_owner(t, &dir)?.0)?;
                inotify::notify(&inotify::join(&dir.path, &name), inotify::IN_CREATE, 0);
                Ok(0)
            }
            linkat => {
                if a[1] == 0 {
                    return Err(EFAULT);
                }
                let old = self.target(t, int(a[0]), a[1], a[4] ^ AT_SYMLINK_NOFOLLOW)?; // no-follow by default
                let path = t.proc.mm().read_cstr(a[3])?;
                let (dir, name) = self.parent(t, int(a[2]), &path)?;
                if enforcing {
                    vfs.creatable(&dir, &name)?;
                    // do_linkat asks may_linkat before vfs_link's may_create.
                    let c = self.creds(t);
                    self.may_link(t, &c, &old)?;
                    self.may_create(t, &c, &dir)?;
                }
                vfs.link(&old, &dir, &name)?;
                inotify::notify(&inotify::join(&dir.path, &name), inotify::IN_CREATE, 0);
                Ok(0)
            }
            renameat | renameat2 => {
                const RENAME_NOREPLACE: u64 = 1;
                let flags = if no == renameat2 { a[4] } else { 0 };
                if flags & !RENAME_NOREPLACE != 0 {
                    return Err(EINVAL);
                }
                let (op, np) = {
                    let mut mm = t.proc.mm();
                    (mm.read_cstr(a[1])?, mm.read_cstr(a[3])?)
                };
                let (odir, oname) = self.parent(t, int(a[0]), &op)?;
                let (ndir, nname) = self.parent(t, int(a[2]), &np)?;
                let victim = vfs.resolve(&ndir.path, &nname, false);
                let moving = if enforcing && odir.mount().id == ndir.mount().id && !vfs.readonly(&odir) {
                    Some(vfs.resolve(&odir.path, &oname, false)?)
                } else {
                    None
                };
                // vfs_rename: a name onto another for the same inode succeeds before any check.
                let same = matches!((&moving, &victim), (Some(m), Ok(v)) if m.ino == v.ino);
                if let Some(moving) = moving.filter(|_| !same) {
                    let c = self.creds(t);
                    self.may_delete(t, &c, &odir, &moving)?;
                    match &victim {
                        Ok(v) => self.may_delete(t, &c, &ndir, v)?,
                        Err(_) => self.may_create(t, &c, &ndir)?,
                    }
                    // A directory moving to another parent has its ".." rewritten.
                    if odir.path != ndir.path && vfs.stat(&moving)?.mode & S_IFMT == S_IFDIR {
                        self.node_permission(t, &c, &moving, super::perm::MAY_WRITE)?;
                    }
                }
                vfs.rename(&odir, &oname, &ndir, &nname, flags & RENAME_NOREPLACE != 0)?;
                if let Ok(v) = victim {
                    unix::unlinked(vfs, &v);
                }
                let cookie = inotify::cookie();
                inotify::notify(&inotify::join(&odir.path, &oname), inotify::IN_MOVED_FROM, cookie);
                inotify::notify(&inotify::join(&ndir.path, &nname), inotify::IN_MOVED_TO, cookie);
                Ok(0)
            }
            truncate => {
                let path = t.proc.mm().read_cstr(a[0])?;
                let node = self.resolve(t, AT_FDCWD, &path, true)?;
                if vfs.write_ok(&node) {
                    return Ok(0); // kernel files have no length to change
                }
                if vfs.readonly(&node) {
                    return Err(EROFS);
                }
                if (a[1] as i64) < 0 {
                    return Err(EINVAL);
                }
                let st = vfs.stat(&node)?;
                if st.mode & S_IFMT == S_IFDIR {
                    return Err(EISDIR);
                }
                self.permission(t, &self.creds(t), &node, &st, super::perm::MAY_WRITE)?;
                let file = vfs.mem_file(&node).ok_or(EISDIR)?;
                crate::tmpfs::MemFile::fits(a[1], true)?;
                self.remove_privs(t, &node, &file)?;
                file.truncate(a[1])?;
                inotify::notify(&node.path, inotify::IN_MODIFY, 0);
                Ok(0)
            }
            ftruncate | fallocate => {
                let f = self.mem(t, int(a[0]))?;
                let Kind::Mem(m) = &f.kind else { unreachable!() };
                if !m.writable {
                    return Err(EINVAL);
                }
                if let Some(n) = &m.node
                    && vfs.readonly(n)
                {
                    return Err(EROFS);
                }
                if no == ftruncate {
                    if (a[1] as i64) < 0 {
                        return Err(EINVAL);
                    }
                    if let Some(n) = &m.node {
                        crate::tmpfs::MemFile::fits(a[1], true)?;
                        self.remove_privs(t, n, &m.file)?;
                    }
                    m.file.truncate(a[1])?;
                } else if (a[2] as i64) < 0 || (a[3] as i64) <= 0 {
                    return Err(EINVAL);
                } else if a[1] & !1 != 0 {
                    // A hole can't be punched in a file sealed against writing (it can't be
                    // here at all). FALLOC_FL_PUNCH_HOLE (2) comes with FALLOC_FL_KEEP_SIZE.
                    if a[1] == 3 && m.file.seals() & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 {
                        return Err(EPERM);
                    }
                    return Err(EOPNOTSUPP); // punching holes and so on: say so, and they cope
                } else {
                    m.file.allocate(a[2].saturating_add(a[3]), a[1] & 1 != 0)?; // FALLOC_FL_KEEP_SIZE (1)
                    // After it succeeds, as shmem_fallocate calls file_modified.
                    if let Some(n) = &m.node {
                        self.remove_privs(t, n, &m.file)?;
                    }
                }
                if let Some(n) = &m.node {
                    inotify::notify(&n.path, inotify::IN_MODIFY, 0);
                }
                Ok(0)
            }
            fchmod | fchown => {
                // A socket has an inode too, whose owner nothing here reads. The resolver
                // gives each probe socket to its caller, and treats failure as no network.
                let fd_kind = t.files().get(int(a[0]))?;
                if matches!(fd_kind.kind, Kind::Socket(_) | Kind::Netlink(_) | Kind::Inet(_) | Kind::Vsock(_)) {
                    return Ok(0);
                }
                let node = self.target(t, int(a[0]), 0, 0)?;
                if no == fchmod {
                    self.chmod(t, &node, a[1] as u32)?;
                } else {
                    self.chown(t, &node, a[1] as u32, a[2] as u32)?;
                }
                inotify::notify(&node.path, inotify::IN_ATTRIB, 0);
                Ok(0)
            }
            fchmodat | fchmodat2 => {
                // fchmodat2 is fchmodat with flags (bionic's fchmodat uses it from
                // Android 17); a symlink's mode can't be changed (notify_change).
                let flags = if no == fchmodat2 { a[3] as u32 as u64 } else { 0 };
                if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
                    return Err(EINVAL);
                }
                if a[1] == 0 {
                    return Err(EFAULT);
                }
                let node = self.target(t, int(a[0]), a[1], flags)?;
                let vfs = self.vfs()?;
                // On a read-only mount chmod's EROFS comes first (chmod_common).
                if !vfs.readonly(&node) && vfs.stat(&node)?.mode & S_IFMT == S_IFLNK {
                    return Err(EOPNOTSUPP);
                }
                self.chmod(t, &node, a[2] as u32)?;
                inotify::notify(&node.path, inotify::IN_ATTRIB, 0);
                Ok(0)
            }
            fchownat => {
                if a[1] == 0 {
                    return Err(EFAULT);
                }
                let node = self.target(t, int(a[0]), a[1], a[4])?;
                self.chown(t, &node, a[2] as u32, a[3] as u32)?;
                inotify::notify(&node.path, inotify::IN_ATTRIB, 0);
                Ok(0)
            }
            utimensat => {
                const UTIME_NOW: u64 = (1 << 30) - 1;
                const UTIME_OMIT: u64 = (1 << 30) - 2;
                let node = self.target(t, int(a[0]), a[1], a[3])?;
                let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                let (atime_ns, mtime_ns) = if a[2] == 0 {
                    (UTIME_NOW, UTIME_NOW)
                } else {
                    let mut mm = t.proc.mm();
                    (mm.read_u64(a[2] + 8)?, mm.read_u64(a[2] + 24)?)
                };
                // Both now (or no times at all) asks for write permission; any time given
                // asks for ownership; now with the other omitted asks nothing (vfs_utimes).
                let explicit = [atime_ns, mtime_ns].iter().any(|&n| n != UTIME_NOW && n != UTIME_OMIT);
                let touch = atime_ns == UTIME_NOW && mtime_ns == UTIME_NOW;
                if (explicit || touch) && !vfs.readonly(&node) {
                    self.may_set_times(t, &node, explicit)?;
                }
                // Only mtime is kept: times[1], unless it says UTIME_OMIT.
                let mtime = if a[2] == 0 {
                    now()
                } else {
                    let mut mm = t.proc.mm();
                    match mtime_ns {
                        UTIME_OMIT => return Ok(0),
                        UTIME_NOW => now(),
                        _ => mm.read_u64(a[2] + 16)?,
                    }
                };
                match vfs.set_attr(&node, None, None, Some(mtime)) {
                    // The image readers have no timestamps to update; a remounted tmpfs does.
                    Err(EROFS) if matches!(vfs.fs_type(&node), "erofs" | "ext4") => Ok(0),
                    r => r.map(|_| 0),
                }
            }
            sync | fsync | fdatasync => Ok(0),
            memfd_create => {
                const MFD_CLOEXEC: u64 = 0x1;
                const MFD_ALLOW_SEALING: u64 = 0x2;
                const MFD_HUGETLB: u64 = 0x4;
                const MFD_NOEXEC_SEAL: u64 = 0x8;
                const MFD_EXEC: u64 = 0x10;
                /// With MFD_HUGETLB, the huge page size's log2.
                const MFD_HUGE_MASK: u64 = 0x3f << 26;
                // Checked as mm/memfd.c does, flags (an unsigned int) first.
                let flags = a[1] as u32 as u64;
                let known = MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_HUGETLB | MFD_NOEXEC_SEAL | MFD_EXEC;
                let known = if flags & MFD_HUGETLB != 0 { known | MFD_HUGE_MASK } else { known };
                if flags & !known != 0 || flags & (MFD_EXEC | MFD_NOEXEC_SEAL) == MFD_EXEC | MFD_NOEXEC_SEAL {
                    return Err(EINVAL);
                }
                // MFD_NAME_MAX_LEN: NAME_MAX less the "memfd:" it is shown with.
                let name = match t.proc.mm().read_cstr(a[0]) {
                    Err(ENAMETOOLONG) => return Err(EINVAL),
                    r => r?,
                };
                if name.len() > 249 {
                    return Err(EINVAL);
                }
                // MFD_HUGETLB gets ordinary pages: nothing here can tell them apart.
                let file = MemFile::new(self.phys.clone());
                // Without MFD_NOEXEC_SEAL it is executable, as with vm.memfd_noexec's
                // default 0. With it, it can be sealed even without MFD_ALLOW_SEALING.
                let mode = if flags & MFD_NOEXEC_SEAL != 0 {
                    file.start_seals(F_SEAL_EXEC);
                    0o666
                } else {
                    if flags & MFD_ALLOW_SEALING != 0 {
                        file.start_seals(0);
                    }
                    0o777
                };
                let opened = Stat { mode: S_IFREG | mode, ..Stat::default() };
                let m = MemOpen { node: None, opened, name: format!("/memfd:{name} (deleted)"), file, pos: Mutex::new(0), readable: true, writable: true };
                t.files().alloc(File::new(Kind::Mem(m), 0), flags & MFD_CLOEXEC != 0, 0)
            }
            _ => Err(ENOSYS),
        }
    }

    /// The block ioctls that change a device: blkdev_ioctl's want CAP_SYS_ADMIN
    /// (EACCES); lo_ioctl's settings want the device open for writing or that (EPERM).
    fn block_ioctl_allowed(&self, t: &Thread, f: &File, cmd: u64) -> Result<(), i64> {
        const BLKROSET: u64 = 0x125d;
        const BLKFLSBUF: u64 = 0x1261;
        const BLKRASET: u64 = 0x1262;
        const BLKBSZSET: u64 = 0x4008_1271;
        const LOOP_SET_STATUS: u64 = 0x4C02;
        const LOOP_SET_STATUS64: u64 = 0x4C04;
        const LOOP_SET_CAPACITY: u64 = 0x4C07;
        const LOOP_SET_DIRECT_IO: u64 = 0x4C08;
        const LOOP_SET_BLOCK_SIZE: u64 = 0x4C09;
        let admin = super::creds::CAP_SYS_ADMIN;
        match cmd {
            BLKROSET | BLKFLSBUF | BLKRASET | BLKBSZSET => self.need_cap(t, admin, "a block device ioctl", EACCES),
            LOOP_SET_STATUS | LOOP_SET_STATUS64 | LOOP_SET_CAPACITY | LOOP_SET_DIRECT_IO | LOOP_SET_BLOCK_SIZE
                if !matches!(f.opened_for.get(), Some(&O_WRONLY) | Some(&O_RDWR)) =>
            {
                self.need_cap(t, admin, "a loop setting on a read-only descriptor", EPERM)
            }
            _ => Ok(()),
        }
    }

    /// The path of a mapped file, for /proc/<pid>/maps.
    pub(super) fn fd_name(&self, t: &Thread, fd: i64) -> Option<String> {
        let f = t.files().get(fd).ok()?;
        Some(file_name(&f))
    }

    /// For mmap: whether the descriptor is open for reading and for writing (None
    /// for kinds open() didn't make, which carry no access mode), and whether its
    /// file is on a noexec mount.
    pub(super) fn map_rights(&self, f: &File) -> (Option<(bool, bool)>, bool) {
        let rw = match &f.kind {
            Kind::Mem(m) => Some((m.readable, m.writable)),
            _ => f.opened_for.get().map(|&a| (a == 0 || a == O_RDWR, a == O_WRONLY || a == O_RDWR)),
        };
        let node = match &f.kind {
            Kind::Node(nf) => Some(nf.lock().unwrap().node.clone()),
            Kind::Mem(m) => m.node.clone(),
            _ => None,
        };
        let noexec = node.is_some_and(|n| self.vfs().is_ok_and(|v| v.mount_flags(&n) & crate::vfs::MS_NOEXEC != 0));
        (rw, noexec)
    }

    /// fcntl's F_GET_SEALS and F_ADD_SEALS (memfd_fcntl in mm/memfd.c). Only tmpfs
    /// files have seals, and one that wasn't made by memfd_create can't be given more.
    fn seals(&self, f: &File, cmd: u64, add: u32) -> Result<i64, i64> {
        let m = match &f.kind {
            Kind::Mem(m) if m.node.as_ref().is_none_or(|n| self.vfs().is_ok_and(|v| v.fs_type(n) == "tmpfs")) => Some(m),
            _ => None,
        };
        if cmd == F_GET_SEALS {
            return m.map(|m| m.file.seals() as i64).ok_or(EINVAL);
        }
        // In memfd_add_seals' order: write access first, so a read-only descriptor of
        // anything gets EPERM.
        if !matches!(access_mode(f), O_WRONLY | O_RDWR) {
            return Err(EPERM);
        }
        if add & !F_ALL_SEALS != 0 {
            return Err(EINVAL);
        }
        let m = m.ok_or(EINVAL)?;
        m.file.add_seals(add, m.opened.mode & 0o111 != 0)?;
        Ok(0)
    }

    fn node_data(&self, nf: &mut NodeFile) -> Result<Arc<[u8]>, i64> {
        if nf.stat.mode & S_IFMT == S_IFDIR {
            return Err(EISDIR);
        }
        if nf.data.is_none() {
            nf.data = Some(self.vfs()?.read_all(&nf.node)?);
        }
        Ok(nf.data.clone().unwrap())
    }

    /// The page cache's copy of the file, if it is on an image.
    fn node_cached(&self, nf: &mut NodeFile) -> Result<Option<Arc<crate::pagecache::CachedFile>>, i64> {
        if nf.cached.is_none() {
            nf.cached = self.vfs()?.cached(&nf.node)?;
        }
        Ok(nf.cached.clone())
    }

    /// Where a private mapping of the regular file behind `fd` gets its pages.
    pub(super) fn page_source(&self, f: &File) -> Result<Arc<dyn crate::pagecache::PageSource>, i64> {
        if let Kind::Mem(m) = &f.kind {
            return Ok(m.file.obj.clone());
        }
        let Kind::Node(nf) = &f.kind else { return Err(ENODEV) };
        let mut nf = nf.lock().unwrap();
        if nf.stat.mode & S_IFMT == S_IFDIR {
            return Err(ENODEV);
        }
        if let Some(file) = self.node_cached(&mut nf)? {
            return Ok(file);
        }
        let data = self.node_data(&mut nf)?;
        Ok(Arc::new(crate::pagecache::Bytes::new(self.phys.clone(), data)))
    }

    /// An iovec array, its total length capped at IO_MAX.
    fn iovecs(&self, t: &Thread, iov: u64, n: u64) -> Result<Vec<(u64, u64)>, i64> {
        let mut mm = t.proc.mm();
        let mut out = Vec::new();
        let mut total = 0;
        for i in 0..n.min(1024) {
            let (base, len) = (mm.read_u64(iov + i * 16)?, mm.read_u64(iov + i * 16 + 8)?);
            let len = len.min(IO_MAX - total);
            total += len;
            out.push((base, len));
        }
        Ok(out)
    }

    fn read(&self, t: &Thread, fd: i64, buf: u64, count: u64, at: Option<u64>) -> Result<i64, i64> {
        let data = self.read_vec(t, fd, count, at)?;
        t.proc.mm().write(buf, &data)?;
        Ok(data.len() as i64)
    }

    fn read_vec(&self, t: &Thread, fd: i64, count: u64, at: Option<u64>) -> Result<Vec<u8>, i64> {
        let f = t.files().get(fd)?;
        self.read_file(t, &f, count, at, false)
    }

    /// read_vec on an open file. `splice_nonblock`: a splice's SPLICE_F_NONBLOCK, which
    /// the kinds whose splice_read goes by it wait by as well as by their own O_NONBLOCK:
    /// a pipe (splice_from_pipe_next) and a unix stream (unix_stream_splice_read).
    fn read_file(&self, t: &Thread, f: &File, count: u64, at: Option<u64>, splice_nonblock: bool) -> Result<Vec<u8>, i64> {
        let count = count.min(IO_MAX) as usize;
        let data = match &f.kind {
            Kind::Stdin => {
                let mut v = vec![0; count.min(64 << 10)];
                let n = std::io::stdin().read(&mut v).map_err(|_| EIO)?;
                v.truncate(n);
                v
            }
            Kind::Null | Kind::Kmsg => Vec::new(),
            Kind::TraceMarker => return Err(EINVAL),
            Kind::Zero => vec![0; count],
            Kind::Random => {
                let mut v = vec![0; count];
                phys::random_bytes(&mut v);
                v
            }
            Kind::Pipe(end) if !end.write => end.pipe.read(t, count, f.nonblock() || splice_nonblock)?,
            Kind::Pty(p) => p.read(t, count, f.nonblock())?,
            Kind::Event(e) => {
                if count < 8 {
                    return Err(EINVAL);
                }
                e.read(t, f.nonblock())?.to_le_bytes().to_vec()
            }
            Kind::Timer(tf) => {
                if count < 8 {
                    return Err(EINVAL);
                }
                tf.read(t, f.nonblock())?.to_le_bytes().to_vec()
            }
            Kind::Signal(sf) => sf.read(t, count, f.nonblock())?,
            Kind::Drm(d) => d.read_events(t, count, f.nonblock())?,
            Kind::Mem(m) => {
                if !m.readable {
                    return Err(EBADF);
                }
                let mut pos = m.pos.lock().unwrap();
                let off = at.unwrap_or(*pos);
                let data = m.file.read_at(off, count)?;
                if at.is_none() {
                    *pos += data.len() as u64;
                }
                data
            }
            Kind::Socket(sock) => unix::read(sock, t, count, f.nonblock() || (splice_nonblock && sock.is_stream()))?,
            Kind::Netlink(nl) => netlink::read(nl, t, count, f.nonblock())?,
            Kind::Inet(s) => inet::read(s, t, count, f.nonblock())?,
            Kind::Inotify(i) => i.read(t, count, f.nonblock())?,
            Kind::Vsock(v) => v.read(t, count, f.nonblock())?,
            Kind::Evdev(c) => c.read(t, count, f.nonblock())?,
            Kind::Uffd(_) => return Err(EAGAIN), // nothing ever waits to be read
            // No packets ever come in.
            Kind::Fuse(d) => d.read(t, count, f.nonblock())?,
            Kind::Tun(_) if f.nonblock() => return Err(EAGAIN),
            Kind::Tun(_) => loop {
                if t.interrupted() {
                    return Err(ERESTARTSYS);
                }
                super::vcpus::blocking();
                t.nap(super::IDLE);
            },
            Kind::Block(b) => {
                let dev = self.blocks.device(b.devt).ok_or(ENXIO)?;
                let mut pos = b.pos.lock().unwrap();
                let off = at.unwrap_or(*pos);
                let n = dev.len().saturating_sub(off).min(count as u64) as usize;
                let data = dev.read_vec(off, n).map_err(|_| EIO)?;
                if at.is_none() {
                    *pos += n as u64;
                }
                data
            }
            Kind::Node(nf) => {
                let mut nf = nf.lock().unwrap();
                if let Some(file) = self.node_cached(&mut nf)? {
                    let data = file.read(at.unwrap_or(nf.pos), count)?;
                    if at.is_none() {
                        nf.pos += data.len() as u64;
                    }
                    return Ok(data);
                }
                // A generated file (size 0) read from its start is made afresh, by pread as
                // much as after a rewind: lmkd keeps /proc/meminfo open and rereads it so.
                if at == Some(0) && nf.stat.size == 0 {
                    nf.data = None;
                }
                let data = self.node_data(&mut nf)?;
                let pos = at.unwrap_or(nf.pos) as usize;
                let n = data.len().saturating_sub(pos).min(count);
                if at.is_none() {
                    nf.pos += n as u64;
                }
                data[pos.min(data.len())..pos.min(data.len()) + n].to_vec()
            }
            Kind::Special(s) if s.readable => {
                let data = s.file.contents(t)?;
                let mut pos = s.pos.lock().unwrap();
                let off = (at.unwrap_or(*pos) as usize).min(data.len());
                let n = (data.len() - off).min(count);
                if at.is_none() {
                    *pos += n as u64;
                }
                data[off..off + n].to_vec()
            }
            // Neither has one of its own (vfs_read), after the descriptor's mode is asked.
            Kind::DmaBuf(_) | Kind::Heap(_) if may_read(f) => return Err(EINVAL),
            _ => return Err(EBADF),
        };
        Ok(data)
    }

    fn write(&self, t: &Arc<Thread>, fd: i64, buf: u64, count: u64) -> Result<i64, i64> {
        self.write_at(t, fd, buf, count, None)
    }

    fn write_at(&self, t: &Arc<Thread>, fd: i64, buf: u64, count: u64, at: Option<u64>) -> Result<i64, i64> {
        // A file in memory takes all of a longer write, as Linux's does up to its
        // MAX_RW_COUNT: hwui parcels a bitmap with one write, and gives up on a short
        // one. It is copied from the caller IO_MAX at a time.
        const MAX_RW_COUNT: u64 = 0x7fff_f000;
        if count <= IO_MAX || !matches!(t.files().get(fd)?.kind, Kind::Mem(_)) {
            let data = t.proc.mm().read_vec(buf, count.min(IO_MAX) as usize)?;
            return self.write_vec(t, fd, data, at);
        }
        let count = count.min(MAX_RW_COUNT);
        let mut done = 0;
        while done < count {
            let want = (count - done).min(IO_MAX);
            // The address space is let go before the write, which takes the files
            // table: FIONBIO takes the table and then the address space.
            let data = t.proc.mm().read_vec(buf.wrapping_add(done), want as usize);
            match data.and_then(|data| self.write_vec(t, fd, data, at.map(|o| o + done))) {
                Ok(n) => {
                    done += n as u64;
                    if (n as u64) < want {
                        break;
                    }
                }
                // What was written stays written: say how much, as Linux does.
                Err(e) if done == 0 => return Err(e),
                Err(_) => break,
            }
        }
        Ok(done as i64)
    }

    fn write_vec(&self, t: &Arc<Thread>, fd: i64, data: Vec<u8>, at: Option<u64>) -> Result<i64, i64> {
        let f = t.files().get(fd)?;
        self.write_file(t, &f, data, at)
    }

    /// write_vec on an open file.
    fn write_file(&self, t: &Arc<Thread>, f: &File, data: Vec<u8>, at: Option<u64>) -> Result<i64, i64> {
        let n = match &f.kind {
            Kind::Stdout => std::io::stdout().write_all(&data).and_then(|_| std::io::stdout().flush()).map(|_| data.len()).map_err(|_| EIO)?,
            Kind::Stderr => std::io::stderr().write_all(&data).map(|_| data.len()).map_err(|_| EIO)?,
            Kind::Null | Kind::Zero | Kind::Random => data.len(),
            Kind::TraceMarker => {
                super::trace::marker(t.proc.pid, t.tid, &data);
                data.len()
            }
            Kind::Kmsg => {
                // "<prio>tag: message" records, one per write.
                let text = String::from_utf8_lossy(&data);
                // Only a "<priority>" prefix: a message may itself start with digits.
                let (level, text) = match text.strip_prefix('<').and_then(|r| r.split_once('>')) {
                    Some((prio, rest)) if prio.chars().all(|c| c.is_ascii_digit()) => (prio.parse().ok(), rest),
                    _ => (None, &*text),
                };
                if super::logd::shows_kmsg(level) {
                    eprintln!("[kmsg] {}", text.trim_end());
                }
                data.len()
            }
            Kind::Pipe(end) if end.write => match end.pipe.write(t, &data, f.nonblock()) {
                Err(EPIPE) => {
                    self.send_thread_signal(t, super::signal::SIGPIPE, super::signal::SigInfo::user(super::signal::SIGPIPE, t.proc.pid));
                    return Err(EPIPE);
                }
                r => r?,
            },
            Kind::Event(e) => {
                if data.len() < 8 {
                    return Err(EINVAL);
                }
                e.write(t, u64::from_le_bytes(data[..8].try_into().unwrap()), f.nonblock())?;
                8
            }
            // Only unix_stream_sendmsg raises SIGPIPE; a datagram's or seqpacket's EPIPE
            // comes alone.
            Kind::Socket(sock) => match unix::write(sock, t, data, f.nonblock()) {
                Err(EPIPE) if sock.is_stream() => {
                    self.send_thread_signal(t, super::signal::SIGPIPE, super::signal::SigInfo::user(super::signal::SIGPIPE, t.proc.pid));
                    return Err(EPIPE);
                }
                r => r?,
            },
            Kind::Netlink(nl) => netlink::write(nl, t, data, f.nonblock())?,
            Kind::Inet(s) => match inet::write(self, s, t, &data, f.nonblock()) {
                Err(EPIPE) if s.is_stream() => {
                    self.send_thread_signal(t, super::signal::SIGPIPE, super::signal::SigInfo::user(super::signal::SIGPIPE, t.proc.pid));
                    return Err(EPIPE);
                }
                r => r?,
            },
            Kind::Vsock(v) => match v.write(t, &data, f.nonblock()) {
                Err(EPIPE) if v.is_stream() => {
                    self.send_thread_signal(t, super::signal::SIGPIPE, super::signal::SigInfo::user(super::signal::SIGPIPE, t.proc.pid));
                    return Err(EPIPE);
                }
                r => r?,
            },
            Kind::Tun(_) => data.len(), // sent nowhere
            Kind::Fuse(d) => d.write(&data)?,
            Kind::Evdev(_) => data.len(), // LEDs and the like: there are none
            Kind::Uffd(_) => return Err(EINVAL),
            Kind::Pty(p) => p.write(t, &data, f.nonblock())?,
            Kind::Mem(m) => {
                if !m.writable {
                    return Err(EBADF);
                }
                // Remount,ro applies to descriptors already open, as mnt_want_write does.
                if let Some(n) = &m.node
                    && self.vfs()?.readonly(n)
                {
                    return Err(EROFS);
                }
                let mut pos = m.pos.lock().unwrap();
                let append = f.flags.load(Ordering::Relaxed) & O_APPEND != 0;
                let off = match at {
                    Some(o) => o,
                    None if append => m.file.size(),
                    None => *pos,
                };
                // Before the write, and again after it: there is no inode lock
                // to hold across both, and privileges given while the data went in
                // mustn't apply to it. Ones given after the second look stay, as
                // Linux keeps those given after a write. A write that can't happen
                // takes nothing away.
                if let Some(n) = &m.node
                    && !data.is_empty()
                {
                    crate::tmpfs::MemFile::fits(off, false)?;
                    self.remove_privs(t, n, &m.file)?;
                }
                let n = m.file.write_at(off, &data)?;
                if at.is_none() {
                    *pos = off + n as u64;
                }
                drop(pos);
                if let Some(node) = &m.node
                    && n > 0
                {
                    let _ = self.remove_privs(t, node, &m.file);
                }
                if let Some(node) = &m.node {
                    inotify::notify(&node.path, inotify::IN_MODIFY, 0);
                }
                n
            }
            Kind::Node(nf) => {
                let mut nf = nf.lock().unwrap();
                if !nf.writable {
                    return Err(EBADF); // opened read-only
                }
                nf.data = None;
                let vfs = self.vfs()?;
                let n = vfs.write(&nf.node, &data)?;
                if let Some(counter) = vfs.trigger(&nf.node, &data) {
                    let seen = counter.load(Ordering::Relaxed);
                    nf.event = Some((counter, seen));
                    nf.event_bits = POLLPRI;
                }
                n
            }
            Kind::Special(s) if s.writable => s.file.write(t, &data)?,
            Kind::DmaBuf(_) | Kind::Heap(_) if may_write(f) => return Err(EINVAL), // as reading them
            _ => return Err(EBADF),
        };
        Ok(n as i64)
    }

    fn fd_stat(&self, t: &Thread, fd: i64) -> Result<Stat, i64> {
        let chr = |rdev| Stat { mode: 0o020620, rdev, nlink: 1, ..Default::default() };
        let f = t.files().get(fd)?;
        let st = match &f.kind {
            Kind::Stdin | Kind::Stdout | Kind::Stderr => chr(0x8800), // /dev/pts/0
            Kind::Null => chr(0x0103),
            Kind::Zero => chr(0x0105),
            Kind::Random => chr(0x0109),
            Kind::Kmsg => chr(0x010b),
            Kind::TraceMarker => Stat { mode: 0o020222, nlink: 1, rdev: super::trace::MARKER_RDEV, ..Default::default() },
            Kind::Pipe(_) => Stat { mode: 0o010600, nlink: 1, ..Default::default() },
            Kind::Socket(_) | Kind::Netlink(_) | Kind::Inet(_) | Kind::Vsock(_) => Stat { mode: 0o140777, nlink: 1, ..Default::default() },
            Kind::Event(_) | Kind::Timer(_) | Kind::Signal(_) | Kind::Epoll(_) | Kind::Bpf(_) | Kind::Sync(_) | Kind::Inotify(_) | Kind::Uffd(_) => Stat { mode: 0o600, nlink: 1, ..Default::default() }, // anon_inode
            Kind::Drm(d) => Stat { mode: 0o020666, rdev: d.rdev(), nlink: 1, ..Default::default() },
            Kind::Ashmem(a) => Stat { mode: 0o020666, rdev: super::ashmem::rdev(), nlink: 1, size: a.size(), ..Default::default() },
            Kind::Evdev(_) => Stat { mode: 0o020660, nlink: 1, ..Default::default() },
            Kind::Tun(_) => Stat { mode: 0o020660, rdev: super::net::tun_rdev(), nlink: 1, ..Default::default() },
            Kind::Fuse(_) => Stat { mode: 0o020600, rdev: super::fuse::rdev(), nlink: 1, ..Default::default() },
            Kind::DmaBuf(b) => Stat { mode: 0o600, nlink: 1, size: b.size(), ino: b.ino(), ..Default::default() },
            Kind::Heap(h) => Stat { mode: 0o020444, rdev: h.rdev(), nlink: 1, ..Default::default() },
            Kind::Binder(_) => Stat { mode: 0o020666, nlink: 1, rdev: 0xa36, ..Default::default() },
            Kind::Block(b) => Stat { mode: S_IFBLK | 0o600, nlink: 1, rdev: b.devt, ..Default::default() },
            Kind::LoopControl => chr(block::makedev(block::MISC_MAJOR, block::LOOP_CONTROL_MINOR)),
            Kind::DmControl => chr(block::makedev(block::MISC_MAJOR, block::DM_CONTROL_MINOR)),
            Kind::Pty(p) => Stat { mode: if p.master { 0o020666 } else { 0o020620 }, rdev: p.rdev(), nlink: 1, ..Default::default() },
            Kind::Node(nf) => {
                let (node, opened) = {
                    let nf = nf.lock().unwrap();
                    (nf.node.clone(), nf.stat.clone())
                };
                // On a filesystem that changes, as it is now: a directory's times, mode
                // and owner move after it is opened. An image's never do.
                match self.vfs().ok().filter(|v| v.fs_arc(&node).writable()).map(|v| v.stat(&node)) {
                    Some(Ok(st)) => st,
                    _ => opened,
                }
            }
            Kind::Special(s) => self.vfs()?.stat(&s.node)?,
            Kind::Mem(m) => match &m.node {
                Some(n) => match self.vfs()?.stat(n) {
                    // Its last name is gone, and it lives on for those who have it open.
                    Err(ENOENT) => Stat { nlink: 0, size: m.file.size(), ..m.opened.clone() },
                    other => other?,
                },
                // A memfd: the mode it was made with.
                None => Stat { mode: m.opened.mode, nlink: 1, size: m.file.size(), ..Default::default() },
            },
        };
        // A device file opened by path is that /dev inode, as on Linux (vfs_fstat
        // stats the inode the open file pins): its st_dev, st_ino, st_rdev, mode and
        // owner are the node's. Chromium tells an ashmem fd from others by comparing
        // st_dev with stat("/dev/ashmem")'s (IsAshmemFd), and a 0 there failed its
        // CHECKs on every shared memory region it was handed. The node as it is now
        // while it is still the inode that was opened; once its last name is gone, as
        // it was then, with no links. The size stays what the file says (ashmem's).
        if let Some((node, opened)) = f.device.get() {
            let same = |at: &Stat| at.dev == opened.dev && at.ino == opened.ino && at.mode & S_IFMT == opened.mode & S_IFMT && at.rdev == opened.rdev;
            let at = match self.vfs().and_then(|v| v.stat(node)) {
                Ok(at) if same(&at) => at,
                _ => Stat { nlink: 0, ..opened.clone() },
            };
            return Ok(Stat { size: st.size, ..at });
        }
        Ok(st)
    }

    fn path_stat(&self, t: &Thread, dirfd: i64, path: u64, flags: u64) -> Result<Stat, i64> {
        let path = t.proc.mm().read_cstr(path)?;
        if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
            if dirfd == AT_FDCWD {
                return self.vfs()?.stat(&self.cwd_node(t)?);
            }
            return self.fd_stat(t, dirfd);
        }
        let node = self.resolve(t, dirfd, &path, flags & AT_SYMLINK_NOFOLLOW == 0)?;
        self.vfs()?.stat(&node)
    }

    fn readlinkat(&self, t: &Thread, dirfd: i64, path: u64, buf: u64, size: u64) -> Result<i64, i64> {
        let path = t.proc.mm().read_cstr(path)?;
        let self_fd = path.strip_prefix("/proc/self/fd/").and_then(|n| n.parse::<i64>().ok());
        let target = if path == "/proc/self/exe" {
            t.proc.exe.lock().unwrap().clone().into_bytes()
        } else if let Some(fd) = self_fd {
            let f = t.files().get(fd).map_err(|_| ENOENT)?;
            file_name(&f).into_bytes()
        } else {
            let node = self.resolve(t, dirfd, &path, false)?;
            let vfs = self.vfs()?;
            if vfs.stat(&node)?.mode & S_IFMT != S_IFLNK {
                return Err(EINVAL);
            }
            vfs.read_all(&node)?.to_vec()
        };
        let n = target.len().min(size as usize);
        t.proc.mm().write(buf, &target[..n])?;
        Ok(n as i64)
    }

    fn getdents64(&self, t: &Thread, fd: i64, buf: u64, count: u64) -> Result<i64, i64> {
        let f = t.files().get(fd)?;
        let Kind::Node(nf) = &f.kind else { return Err(ENOTDIR) };
        let mut guard = nf.lock().unwrap();
        if guard.stat.mode & S_IFMT != S_IFDIR {
            return Err(ENOTDIR);
        }
        if guard.dents.is_none() {
            // Listing may need this very file's lock (procfs names every open
            // descriptor, including this directory), so list without holding it.
            let node = guard.node.clone();
            drop(guard);
            let dents = self.vfs()?.readdir(&node)?;
            guard = nf.lock().unwrap();
            guard.dents.get_or_insert(dents);
        }
        let mut nf = guard;
        let mut out = Vec::new();
        let mut idx = nf.pos as usize;
        let dents = nf.dents.as_ref().unwrap();
        while let Some(d) = dents.get(idx) {
            let reclen = (19 + d.name.len() + 1).next_multiple_of(8);
            if (out.len() + reclen) as u64 > count {
                break;
            }
            let mut rec = vec![0u8; reclen];
            rec[0..8].copy_from_slice(&d.ino.max(1).to_le_bytes());
            rec[8..16].copy_from_slice(&((idx + 1) as u64).to_le_bytes());
            rec[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
            rec[18] = d.dtype;
            rec[19..19 + d.name.len()].copy_from_slice(d.name.as_bytes());
            out.extend(rec);
            idx += 1;
        }
        if out.is_empty() && idx < dents.len() {
            return Err(EINVAL); // buffer too small for one entry
        }
        nf.pos = idx as u64;
        drop(nf);
        t.proc.mm().write(buf, &out)?;
        Ok(out.len() as i64)
    }

    /// Applies a temporary signal mask for ppoll/epoll_pwait; returns the old one.
    fn swap_mask(&self, t: &Thread, sigmask: u64) -> Result<Option<u64>, i64> {
        if sigmask == 0 {
            return Ok(None);
        }
        let m = t.proc.mm().read_u64(sigmask)? & !((1 << 8) | (1 << 18));
        Ok(Some(t.set_mask(m)))
    }

    /// Ends a wait that ran under a temporary mask. On EINTR the handler runs
    /// first under that mask, then sigreturn restores the original.
    fn restore_mask(&self, t: &Thread, old: Option<u64>, r: &Result<i64, i64>) {
        if let Some(m) = old {
            if matches!(r, Err(EINTR)) {
                t.saved_mask.put(m);
            } else {
                t.set_mask(m);
            }
        }
    }

    fn ppoll(&self, t: &Thread, fds: u64, nfds: u64, timeout: u64, sigmask: u64) -> Result<i64, i64> {
        if nfds > 1024 {
            return Err(EINVAL);
        }
        let deadline = if timeout == 0 {
            None
        } else {
            let mut mm = t.proc.mm();
            let (s, ns) = (mm.read_u64(timeout)?, mm.read_u64(timeout + 8)?);
            Some(super::wait::instant_after(super::wait::guest_timespec(s, ns)?))
        };
        let raw = t.proc.mm().read_vec(fds, nfds as usize * 8)?;
        let old = self.swap_mask(t, sigmask)?;
        let r = self.ppoll_wait(t, fds, raw, deadline);
        self.restore_mask(t, old, &r);
        r
    }

    /// sendfile, copy_file_range and splice: one read, one write, on the open files
    /// the call found. Short counts are legal and every caller loops. An explicit input
    /// offset is advanced in the caller's memory (`off_ptr`) by what was actually
    /// written. `splice_nonblock` is for read_file; `room`, held in an output pipe, is
    /// where what is read goes.
    #[allow(clippy::too_many_arguments)]
    fn copy_between(
        &self, t: &Arc<Thread>, input: &File, at: Option<u64>, output: &File, to: Option<u64>, count: u64, off_ptr: u64, splice_nonblock: bool,
        room: Option<Room<'_>>,
    ) -> Result<i64, i64> {
        // Before anything is read: the input open for reading and the output for
        // writing (EBADF in do_splice, sendfile and copy_file_range alike).
        if !may_read(input) || !may_write(output) {
            return Err(EBADF);
        }
        // Reading moves the input's position; note where it was, for a short write.
        let start = if at.is_none() { file_pos(input) } else { None };
        // From a pipe, which only splice gives it, the output writes a copy while the
        // bytes stay in the pipe, its read side held, and only what the output took then
        // leaves it (Held). Every
        // other reader of the pipe waits meanwhile, as on Linux, so a thread that
        // splices a pipe into a full socket whose only reader is itself waiting to read
        // that pipe waits until a signal ends the splice's write, as it would there.
        let (data, mut held) = match &input.kind {
            Kind::Pipe(end) if !end.write => match end.pipe.hold(t, count.min(IO_MAX) as usize, input.nonblock() || splice_nonblock)? {
                Some((held, data)) => (data, Some(held)),
                None => (Vec::new(), None),
            },
            _ => (self.read_file(t, input, count, at, splice_nonblock)?, None),
        };
        if data.is_empty() {
            return Ok(0);
        }
        let want = data.len() as i64;
        let n = match room {
            Some(room) => room.fill(&data) as i64,
            None => {
                // An error, an interrupted write included, drops the hold with nothing taken.
                let n = self.write_file(t, output, data, to)?;
                if let Some(h) = held.as_mut() {
                    h.settle(n as usize);
                }
                n
            }
        };
        if let Some(o) = at {
            t.proc.mm().write_u64(off_ptr, o + n as u64)?;
        } else if let (Some(s), true) = (start, n < want) {
            set_file_pos(input, s + n as u64);
        }
        Ok(n)
    }

    /// select(2) over ppoll's readiness: fd_set bitmaps in, the ready bits out.
    fn pselect6(&self, t: &Thread, a: [u64; 6]) -> Result<i64, i64> {
        let nfds = a[0] as usize;
        if nfds > 1024 {
            return Err(EINVAL);
        }
        let words = nfds.div_ceil(64);
        let (sets, deadline, sigmask) = {
            let mut mm = t.proc.mm();
            let mut sets = [Vec::new(), Vec::new(), Vec::new()];
            for (i, &p) in [a[1], a[2], a[3]].iter().enumerate() {
                if p != 0 {
                    sets[i] = (0..words).map(|w| mm.read_u64(p + w as u64 * 8)).collect::<Result<_, _>>()?;
                }
            }
            let deadline = if a[4] == 0 {
                None
            } else {
                let (s, ns) = (mm.read_u64(a[4])?, mm.read_u64(a[4] + 8)?);
                Some(super::wait::instant_after(super::wait::guest_timespec(s, ns)?))
            };
            // The sixth argument points at { const sigset_t *ss; size_t ss_len }.
            let sigmask = if a[5] == 0 { 0 } else { mm.read_u64(a[5])? };
            (sets, deadline, sigmask)
        };
        let old = self.swap_mask(t, sigmask)?;
        let r = self.pselect6_wait(t, nfds, [a[1], a[2], a[3]], &sets, deadline);
        self.restore_mask(t, old, &r);
        r
    }

    /// Apart, as ppoll_wait is: the temporary mask goes whichever way this ends.
    fn pselect6_wait(&self, t: &Thread, nfds: usize, to: [u64; 3], sets: &[Vec<u64>; 3], deadline: Option<Instant>) -> Result<i64, i64> {
        const POLLPRI: u16 = 0x2;
        let words = nfds.div_ceil(64);
        let wanted = |fd: usize, s: &Vec<u64>| !s.is_empty() && s[fd / 64] & 1 << (fd % 64) != 0;
        let mut watching = super::wait::Mask::plain();
        let mut fell_back = false;
        loop {
            // As the last pass found them. A descriptor closed and reopened since is
            // a surprise this finds out about from its timeout.
            let seen = EVENTS.watch(&watching);
            let mut out = [vec![0u64; words], vec![0u64; words], vec![0u64; words]];
            let mut mask = super::wait::Mask::plain();
            let mut count = 0;
            let mut timer: Option<Instant> = None;
            {
                for fd in 0..nfds {
                    if !(0..3).any(|i| wanted(fd, &sets[i])) {
                        continue;
                    }
                    // Not held across the poll: a binder fd takes the binder lock,
                    // whose holder may be installing a descriptor in this table.
                    let f = t.files().get(fd as i64);
                    let f = f?;
                    timer = timer.into_iter().chain(timer_deadline(&f)).min();
                    mask |= poll_mask(&f, t, 0);
                    let r = poll_ready(&f, t, 0);
                    for (i, mask) in [POLLIN | POLLHUP | POLLERR, POLLOUT | POLLERR, POLLPRI].iter().enumerate() {
                        if wanted(fd, &sets[i]) && r & mask != 0 {
                            out[i][fd / 64] |= 1 << (fd % 64);
                            count += 1;
                        }
                    }
                }
            }
            if count > 0 && fell_back && late_wake_log() {
                eprintln!("[zeroemu] late wake: tid {} select: only the fallback timeout noticed {count} ready descriptors", t.tid);
            }
            if count > 0 || deadline.is_some_and(|d| Instant::now() >= d) {
                let mut mm = t.proc.mm();
                for (i, &p) in to.iter().enumerate() {
                    if p != 0 {
                        let bytes: Vec<u8> = out[i].iter().flat_map(|w| w.to_le_bytes()).collect();
                        mm.write(p, &bytes[..nfds.div_ceil(8)])?;
                    }
                }
                return Ok(count);
            }
            if t.interrupted() {
                return Err(EINTR);
            }
            // Something this pass was the first to watch may have changed before it looked.
            if mask != watching {
                watching = mask;
                continue;
            }
            let nap = nap(deadline, timer);
            fell_back = EVENTS.wait(seen, nap) && nap == BACKSTOP;
        }
    }

    fn ppoll_wait(&self, t: &Thread, fds: u64, mut raw: Vec<u8>, deadline: Option<Instant>) -> Result<i64, i64> {
        let mut watching = super::wait::Mask::plain();
        let mut fell_back = false;
        loop {
            let seen = EVENTS.watch(&watching);
            let mut ready = 0;
            let mut mask = super::wait::Mask::plain();
            let mut timer: Option<Instant> = None;
            {
                for p in raw.chunks_exact_mut(8) {
                    let fd = i32::from_le_bytes(p[0..4].try_into().unwrap());
                    let events = u16::from_le_bytes(p[4..6].try_into().unwrap());
                    let revents = if fd < 0 {
                        0
                    } else {
                        // Not held across the poll, as in pselect6.
                        let f = t.files().get(fd as i64);
                        match f {
                            Ok(f) => {
                                timer = timer.into_iter().chain(timer_deadline(&f)).min();
                                mask |= poll_mask(&f, t, 0);
                                poll_ready(&f, t, 0) & (events | POLLERR | POLLHUP)
                            }
                            Err(_) => POLLNVAL,
                        }
                    };
                    p[6..8].copy_from_slice(&revents.to_le_bytes());
                    if revents != 0 {
                        ready += 1;
                    }
                }
            }
            if ready > 0 && fell_back && late_wake_log() {
                eprintln!("[zeroemu] late wake: tid {} ppoll: only the fallback timeout noticed {ready} ready descriptors", t.tid);
            }
            if ready > 0 || deadline.is_some_and(|d| Instant::now() >= d) {
                // Only revents goes back, as do_sys_poll's __put_user has it (fs/select.c):
                // another thread may change an entry's events while this one waits, as
                // Java's poll selector does when it wants to write, and the next call has
                // to see that.
                let mut mm = t.proc.mm();
                for (i, p) in raw.chunks_exact(8).enumerate() {
                    mm.write(fds + i as u64 * 8 + 6, &p[6..8])?;
                }
                return Ok(ready);
            }
            if t.interrupted() {
                return Err(EINTR);
            }
            if mask != watching {
                watching = mask;
                continue;
            }
            let nap = nap(deadline, timer);
            fell_back = EVENTS.wait(seen, nap) && nap == BACKSTOP;
        }
    }

    fn epoll_pwait(&self, t: &Thread, epfd: i64, events: u64, max: i64, timeout_ms: i64, sigmask: u64) -> Result<i64, i64> {
        if max <= 0 {
            return Err(EINVAL);
        }
        let f = t.files().get(epfd)?;
        let Kind::Epoll(ep) = &f.kind else { return Err(EINVAL) };
        let deadline = (timeout_ms >= 0).then(|| Instant::now() + Duration::from_millis(timeout_ms as u64));
        let old = self.swap_mask(t, sigmask)?;
        let mut fell_back = false;
        let r = loop {
            let seen = EVENTS.watch(&ep.mask(t, 0));
            let ready = ep.collect(t, max.min(1024) as usize, 0);
            if !ready.is_empty() {
                if fell_back && late_wake_log() {
                    eprintln!("[zeroemu] late wake: tid {} epoll fd {epfd}: only the fallback timeout noticed {} ready events", t.tid, ready.len());
                }
                let (size, data_off) = self.arch.epoll_event_layout();
                let mut out = vec![0u8; ready.len() * size];
                for (i, (ev, data)) in ready.iter().enumerate() {
                    out[i * size..i * size + 4].copy_from_slice(&ev.to_le_bytes());
                    out[i * size + data_off..i * size + data_off + 8].copy_from_slice(&data.to_le_bytes());
                }
                break t.proc.mm().write(events, &out).map(|_| ready.len() as i64);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                break Ok(0);
            }
            if t.interrupted() {
                break Err(EINTR);
            }
            let nap = nap(deadline, ep.deadline());
            fell_back = EVENTS.wait(seen, nap) && nap == BACKSTOP;
        };
        self.restore_mask(t, old, &r);
        r
    }
}

/// `epoll_pwait2`'s timeout: NULL waits forever, and a positive timespec rounds
/// up to the next millisecond so a sub-millisecond wait does not become a poll.
fn epoll_timespec_ms(t: &Thread, ts: u64) -> Result<i64, i64> {
    if ts == 0 {
        return Ok(-1);
    }
    let b = t.proc.mm().read_vec(ts, 16)?;
    let sec = i64::from_le_bytes(b[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(b[8..16].try_into().unwrap());
    if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
        return Err(EINVAL);
    }
    Ok(sec.saturating_mul(1000).saturating_add((nsec + 999_999) / 1_000_000))
}

/// When a timerfd behind `f` next fires: its own, or the first of an epoll's, nested
/// ones too. On Linux the timer's hrtimer wakes the pollers when it fires
/// (timerfd_tmrproc in fs/timerfd.c), and through an epoll, ep_poll_callback in
/// fs/eventpoll.c passes that on to those polling the epoll. Here nothing announces it
/// (the timer counts when somebody looks), so a poller sleeps no later than this.
fn timer_deadline(f: &File) -> Option<Instant> {
    match &f.kind {
        Kind::Timer(tf) => tf.deadline(),
        Kind::Epoll(ep) => ep.deadline(),
        _ => None,
    }
}

/// How long a poller may sleep: until its deadline or the next timer. Changes,
/// signals and exits all wake it, each under the lock of its EVENTS slot, so the limit
/// is only a backstop, and at hundreds of threads in epoll it had better be a long one.
fn nap(deadline: Option<Instant>, timer: Option<Instant>) -> Duration {
    let until = deadline.into_iter().chain(timer).min();
    until.map_or(BACKSTOP, |d| d.saturating_duration_since(Instant::now()).min(BACKSTOP)).max(Duration::from_micros(50))
}

/// ZEROEMU_LATEWAKE=1: reports readiness nothing announced with EVENTS.bump, and
/// futex waits that only the fallback timeout ended. Those work, but only as fast as
/// that timeout.
pub(super) fn late_wake_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("ZEROEMU_LATEWAKE").is_some())
}

/// The namespace node behind an open file, if it keeps one.
pub(super) fn node_of(f: &File) -> Option<Node> {
    match &f.kind {
        Kind::Node(nf) => Some(nf.lock().unwrap().node.clone()),
        Kind::Mem(m) => m.node.clone(),
        _ => None,
    }
}

/// The access mode F_GETFL reports. bionic's fdopen goes by it: it refuses "r+" on
/// a descriptor that's not O_RDWR, and a socket always is. getaddrinfo needs that.
fn access_mode(f: &File) -> u32 {
    match &f.kind {
        _ if f.opened_for.get().is_some() => *f.opened_for.get().unwrap(),
        Kind::Stdout | Kind::Stderr => O_WRONLY,
        Kind::Pipe(p) if p.write => O_WRONLY,
        Kind::Mem(m) if m.writable => O_RDWR, // made, not opened: a memfd
        Kind::Socket(_) | Kind::Netlink(_) | Kind::Inet(_) | Kind::Vsock(_) | Kind::Event(_) | Kind::Timer(_) | Kind::Signal(_) | Kind::Epoll(_) | Kind::Pty(_) | Kind::Binder(_) => O_RDWR,
        _ => 0,
    }
}

/// FMODE_READ and FMODE_WRITE: what the access mode gives (OPEN_FMODE), so a
/// pipe's write end can't be read nor its read end written. An O_PATH descriptor has
/// neither, whatever access it asked for: do_dentry_open gives it FMODE_PATH alone.
fn may_read(f: &File) -> bool {
    !f.path_only.load(Ordering::Relaxed) && matches!(access_mode(f), 0 | O_RDWR) // O_RDONLY is 0
}
fn may_write(f: &File) -> bool {
    !f.path_only.load(Ordering::Relaxed) && matches!(access_mode(f), O_WRONLY | O_RDWR)
}

/// The pipe behind either of its ends (get_pipe_info).
fn pipe_of(f: &File) -> Option<&Pipe> {
    match &f.kind {
        Kind::Pipe(end) => Some(&*end.pipe),
        _ => None,
    }
}

/// Whether a read or write can be given an offset (FMODE_PREAD, FMODE_PWRITE):
/// files, block devices and the character devices that don't make themselves
/// streams, but not pipes, sockets, terminals or event files.
fn positional(f: &File) -> bool {
    matches!(
        f.kind,
        Kind::Mem(_) | Kind::Node(_) | Kind::Block(_) | Kind::Special(_) | Kind::Null | Kind::Zero | Kind::Random | Kind::Kmsg | Kind::TraceMarker
    )
}

/// Whether splice can take from it into a pipe: its file operations have a
/// splice_read, without which do_splice_read is EINVAL. /dev/null has none (mem.c's
/// null_fops), nor /dev/kmsg, trace_marker, eventfd, timerfd, signalfd, epoll,
/// inotify, tun, evdev, userfaultfd, binder, bpf, drm, dma-buf, sync_file, loop-control,
/// mapper/control or the selinuxfs and /proc/<pid>/attr files. The others have
/// one: sockets (sock_splice_read, which falls back to copy_splice_read), ttys,
/// /dev/zero and /dev/random, tmpfs, block devices and /dev/fuse; files on other
/// filesystems vary and are let through. No directory has one: tmpfs's
/// (simple_offset_dir_operations), ext4's, erofs's, fuse's, kernfs's and procfs's
/// directory operations are reading the directory and nothing more.
fn splice_reads(f: &File) -> bool {
    match &f.kind {
        Kind::Null => false,
        Kind::Node(nf) if nf.lock().unwrap().stat.mode & S_IFMT == S_IFDIR => false,
        _ => splice_writes(f),
    }
}

/// Whether splice can give it what is in a pipe: its file operations have a
/// splice_write, without which do_splice_from is EINVAL. The same as splice_reads
/// but for /dev/null, which has one (splice_write_null).
fn splice_writes(f: &File) -> bool {
    !matches!(
        f.kind,
        Kind::Kmsg
            | Kind::TraceMarker
            | Kind::Event(_)
            | Kind::Timer(_)
            | Kind::Signal(_)
            | Kind::Epoll(_)
            | Kind::Inotify(_)
            | Kind::Tun(_)
            | Kind::Evdev(_)
            | Kind::Uffd(_)
            | Kind::Binder(_)
            | Kind::Bpf(_)
            | Kind::Drm(_)
            | Kind::DmaBuf(_)
            | Kind::Heap(_)
            | Kind::Sync(_)
            | Kind::LoopControl
            | Kind::DmControl
            | Kind::Special(_)
    )
}

/// rw_verify_area's range check (fs/read_write.c): a count too big for a signed
/// size, a negative offset, or one whose end passes the largest is EINVAL.
fn verify_area(pos: u64, count: u64) -> Result<(), i64> {
    if (count as i64) < 0 || (pos as i64) < 0 || (pos as i64).checked_add(count as i64).is_none() {
        return Err(EINVAL);
    }
    Ok(())
}

/// The position a read or write without an offset starts at, for the kinds that keep one.
fn file_pos(f: &File) -> Option<u64> {
    match &f.kind {
        Kind::Mem(m) => Some(*m.pos.lock().unwrap()),
        Kind::Block(b) => Some(*b.pos.lock().unwrap()),
        Kind::Node(nf) => Some(nf.lock().unwrap().pos),
        _ => None,
    }
}

fn set_file_pos(f: &File, pos: u64) {
    match &f.kind {
        Kind::Mem(m) => *m.pos.lock().unwrap() = pos,
        Kind::Block(b) => *b.pos.lock().unwrap() = pos,
        Kind::Node(nf) => nf.lock().unwrap().pos = pos,
        _ => {}
    }
}

/// For MAP_SHARED of a file: the shared pages behind it, if it is in memory.
pub(super) fn shared_object(f: &File) -> Option<Arc<SharedObject>> {
    match &f.kind {
        Kind::Mem(m) => Some(m.file.obj.clone()),
        _ => None,
    }
}

/// For MAP_SHARED of a file in memory: its write seals (Linux's seal_check_write),
/// which are the file's and not DAC, so they hold with ZEROEMU_DAC=0 too. No new
/// shared mapping may write it, and one that can't now never may (`max_prot`).
/// One that may write a memfd that can still be sealed is counted while it lasts
/// (the hold), so that F_SEAL_WRITE can refuse while there is one. That is how
/// Linux 6.7 counts; 6.6 also counted read-only ones, and refused them once sealed,
/// which is why hwui and ART seal with F_SEAL_FUTURE_WRITE instead.
pub(super) fn map_shared_seals(f: &File, prot: u32, max_prot: &mut u32) -> Result<Option<WriteHold>, i64> {
    const PROT_WRITE: u32 = 2;
    let Kind::Mem(m) = &f.kind else { return Ok(None) };
    let seals = m.file.seals();
    if seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 {
        if prot & PROT_WRITE != 0 {
            return Err(EPERM);
        }
        *max_prot &= !PROT_WRITE;
        return Ok(None);
    }
    if seals & F_SEAL_SEAL != 0 || !m.writable || *max_prot & PROT_WRITE == 0 {
        return Ok(None);
    }
    m.file.obj.hold_writable().map(Some)
}

/// What /proc/<pid>/fd/<n> points at.
pub(super) fn file_name(f: &File) -> String {
    match &f.kind {
        Kind::Node(nf) => nf.lock().unwrap().node.path.clone(),
        Kind::Mem(m) => m.name.clone(),
        Kind::Special(s) => s.node.path.clone(),
        Kind::Null => "/dev/null".into(),
        Kind::Zero => "/dev/zero".into(),
        Kind::Random => "/dev/urandom".into(),
        Kind::Kmsg => "/dev/kmsg".into(),
        Kind::TraceMarker => "/sys/kernel/tracing/trace_marker".into(),
        Kind::Pipe(p) => format!("pipe:[{}]", Arc::as_ptr(&p.pipe) as usize % 100_000),
        Kind::Socket(s) => format!("socket:[{}]", Arc::as_ptr(s) as usize % 100_000),
        Kind::Netlink(s) => format!("socket:[{}]", Arc::as_ptr(s) as usize % 100_000),
        Kind::Inet(s) => format!("socket:[{}]", Arc::as_ptr(s) as usize % 100_000),
        Kind::Ashmem(a) => a.map_name(),
        Kind::Inotify(_) => "anon_inode:inotify".into(),
        Kind::Tun(_) => "/dev/tun".into(),
        Kind::Fuse(_) => "/dev/fuse".into(),
        Kind::Evdev(_) => "/dev/input/event".into(),
        Kind::Vsock(v) => format!("socket:[{}]", Arc::as_ptr(v) as usize % 100_000),
        Kind::Event(_) => "anon_inode:[eventfd]".into(),
        Kind::Timer(_) => "anon_inode:[timerfd]".into(),
        Kind::Uffd(_) => "anon_inode:[userfaultfd]".into(),
        Kind::Signal(_) => "anon_inode:[signalfd]".into(),
        Kind::Epoll(_) => "anon_inode:[eventpoll]".into(),
        Kind::Binder(_) => "/dev/binder".into(),
        Kind::Bpf(o) => super::bpf::file_name(o).into(),
        Kind::Pty(p) if p.master => "/dev/ptmx".into(),
        Kind::Pty(p) => format!("/dev/pts/{}", p.pty.index),
        Kind::Block(b) => format!("/dev/block/{}", block::name(b.devt)),
        Kind::LoopControl => "/dev/loop-control".into(),
        Kind::DmControl => "/dev/device-mapper".into(),
        Kind::Drm(d) => d.path().into(),
        Kind::DmaBuf(d) => d.file_name(),
        Kind::Heap(h) => h.path(),
        Kind::Sync(_) => "anon_inode:sync_file".into(),
        Kind::Stdin | Kind::Stdout | Kind::Stderr => "/dev/pts/0".into(),
    }
}

struct DrmIo<'a> {
    t: &'a Thread,
}

impl super::drm::Io for DrmIo<'_> {
    fn read_mem(&mut self, addr: u64, n: usize) -> Result<Vec<u8>, i64> {
        self.t.proc.mm().read_vec(addr, n)
    }
    fn write_mem(&mut self, addr: u64, data: &[u8]) -> Result<(), i64> {
        self.t.proc.mm().write(addr, data)
    }
    fn add_sync(&mut self, sync: super::drm::SyncFile, cloexec: bool) -> Result<i64, i64> {
        self.t.files().alloc(File::new(Kind::Sync(sync), 0), cloexec, 0)
    }
    fn add_dma(&mut self, dma: super::drm::DmaBuf, cloexec: bool) -> Result<i64, i64> {
        let access = dma.access();
        let file = File::new(Kind::DmaBuf(dma), access);
        let _ = file.opened_for.set(access);
        self.t.files().alloc(file, cloexec, 0)
    }
    fn sync_of(&mut self, fd: i64) -> Result<super::drm::SyncFile, i64> {
        match &self.t.files().get(fd)?.kind {
            Kind::Sync(s) => Ok(s.clone()),
            _ => Err(EINVAL),
        }
    }
    fn dma_of(&mut self, fd: i64) -> Result<super::drm::DmaBuf, i64> {
        match &self.t.files().get(fd)?.kind {
            Kind::DmaBuf(d) => Ok(d.clone()),
            _ => Err(EINVAL),
        }
    }
    fn ids(&self) -> (i32, i32) {
        (self.t.proc.pid, self.t.tid)
    }
    fn comm(&self) -> String {
        let c = self.t.attrs.lock().unwrap().comm.clone();
        if c.is_empty() { self.t.proc.exe.lock().unwrap().rsplit('/').next().unwrap_or("?").to_string() } else { c }
    }
    fn wait_until(&mut self, pred: &mut dyn FnMut() -> bool) -> Result<(), i64> {
        loop {
            let seen = super::wait::EVENTS.watch_key(super::drm::GPU_KEY);
            if pred() {
                return Ok(());
            }
            if self.t.interrupted() {
                return Err(super::ERESTARTSYS);
            }
            super::wait::EVENTS.wait(seen, super::POLL);
        }
    }
}

/// Guest memory and open files, for block.rs's ioctls.
struct BlockCaller<'a> {
    k: &'a Kernel,
    t: &'a Thread,
}

impl block::Caller for BlockCaller<'_> {
    fn read(&mut self, addr: u64, len: usize) -> Result<Vec<u8>, i64> {
        self.t.proc.mm().read_vec(addr, len)
    }
    fn write(&mut self, addr: u64, data: &[u8]) -> Result<(), i64> {
        self.t.proc.mm().write(addr, data)
    }
    fn backing(&mut self, fd: i32) -> Result<(crate::image::Dev, String), i64> {
        let f = self.t.files().get(fd as i64)?;
        match &f.kind {
            Kind::Node(nf) => {
                let node = nf.lock().unwrap().node.clone();
                let vfs = self.k.vfs()?;
                if let Some(file) = vfs.cached(&node)? {
                    return Ok((file, node.path));
                }
                Ok((Arc::new(crate::image::MemDev(vfs.read_all(&node)?)), node.path))
            }
            Kind::Mem(m) => Ok((Arc::new(block::MemFileDev(m.file.clone())), m.name.clone())),
            Kind::Block(b) => Ok((self.k.blocks.device(b.devt).ok_or(ENXIO)?, file_name(&f))),
            _ => Err(EINVAL),
        }
    }
    fn dev_of_path(&mut self, path: &str) -> Option<u64> {
        let node = self.k.resolve(self.t, AT_FDCWD, path, true).ok()?;
        let st = self.k.vfs().ok()?.stat(&node).ok()?;
        (st.mode & S_IFMT == S_IFBLK).then_some(st.rdev)
    }
}

fn statx_bytes(st: &Stat) -> [u8; 256] {
    let mut b = [0u8; 256];
    let mut put = |off: usize, v: &[u8]| b[off..off + v.len()].copy_from_slice(v);
    put(0, &0x7ffu32.to_le_bytes()); // STATX_BASIC_STATS
    put(4, &4096u32.to_le_bytes());
    put(16, &st.nlink.to_le_bytes());
    put(20, &st.uid.to_le_bytes());
    put(24, &st.gid.to_le_bytes());
    put(28, &(st.mode as u16).to_le_bytes());
    put(32, &st.ino.to_le_bytes());
    put(40, &st.size.to_le_bytes());
    put(48, &st.size.div_ceil(512).to_le_bytes());
    for t in [64, 80, 96, 112] {
        put(t, &st.mtime.to_le_bytes()); // atime, btime, ctime, mtime
    }
    put(128, &block::major(st.rdev).to_le_bytes());
    put(132, &block::minor(st.rdev).to_le_bytes());
    put(136, &block::major(st.dev).to_le_bytes()); // stx_dev_major
    put(140, &block::minor(st.dev).to_le_bytes());
    b
}

struct AshmemIo<'a> {
    t: &'a Thread,
}

impl super::ashmem::Io for AshmemIo<'_> {
    fn read(&mut self, addr: u64, buf: &mut [u8]) -> Result<(), i64> {
        self.t.proc.mm().read(addr, buf)
    }
    fn write(&mut self, addr: u64, data: &[u8]) -> Result<(), i64> {
        self.t.proc.mm().write(addr, data)
    }
}
