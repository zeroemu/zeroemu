//! /proc, generated on demand from kernel state. `/proc/self` and
//! `/proc/thread-self` are rewritten to the caller's pid/tid during path
//! resolution, so this filesystem never needs to know who is asking.
//!
//! Inode numbers encode what a node is: kind (low 16 bits), pid (bits
//! 16..48), and an extra field (bits 48..64: an fd, a tid, or a table index).

use super::files::file_name;
use super::mount;
use super::sysctl::{self, Sysctl};
use super::{Kernel, Process};
use crate::errno::*;
use crate::paging::{PROT_EXEC, PROT_READ, PROT_WRITE};
use crate::phys::PAGE;
use crate::vfs::{Dirent, FileSystem, S_IFDIR, S_IFLNK, S_IFREG, Stat};
use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

const ROOT: u64 = 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum K {
    Root,
    /// /proc/net, and in it the interfaces' counters, which `ifconfig` starts from.
    Net,
    NetDev,
    Vmstat,
    Zoneinfo,
    Self_,
    ThreadSelf,
    Meminfo,
    Cpuinfo,
    Stat,
    Uptime,
    Loadavg,
    Version,
    Filesystems,
    Cmdline,
    Mounts,
    /// /proc/sys and everything in it (extra: the sysctl.rs index).
    Sysctl,
    // per process (pid in the inode)
    Pid,
    PCmdline,
    PComm,
    PExe,
    PCwd,
    PFd,
    PFdLink,
    PMaps,
    PStatus,
    PStat,
    PStatm,
    PTask,
    PAttr,
    PMounts,
    POom,
    PEnviron,
    // per thread (pid = tgid, extra = tid)
    Task,
    PMountinfo,
    POomAdj,
    POomScore,
    PTimerslack,
    /// /proc/<pid>/ns, its magic links, and the nsfs inodes they lead to (extra: index into NAMESPACES).
    PNs,
    PNsLink,
    NsFile,
    Cgroups,
    ConfigGz,
    PCgroup,
    /// /proc/pressure and its cpu, memory, io files (extra: which).
    Pressure,
    PressureFile,
    // SELinux attributes, in selinux::ATTRS order (extra = tid, or 0 for the main thread)
    AttrCurrent,
    AttrPrev,
    AttrExec,
    AttrFscreate,
    AttrKeycreate,
    AttrSockcreate,
}

const ALL: [K; 52] = [
    K::Root, K::Self_, K::ThreadSelf, K::Meminfo, K::Cpuinfo, K::Stat, K::Uptime, K::Loadavg, K::Version, K::Filesystems,
    K::Cmdline, K::Mounts, K::Sysctl, K::Pid, K::PCmdline, K::PComm, K::PExe, K::PCwd, K::PFd, K::PFdLink,
    K::PMaps, K::PStatus, K::PStat, K::PStatm, K::PTask, K::PAttr, K::PMounts, K::POom, K::PEnviron,
    K::Task, K::PMountinfo, K::POomAdj, K::POomScore, K::PTimerslack, K::PNs, K::PNsLink, K::NsFile,
    K::Cgroups, K::PCgroup, K::Pressure, K::PressureFile,
    K::AttrCurrent, K::AttrPrev, K::AttrExec, K::AttrFscreate, K::AttrKeycreate, K::AttrSockcreate,
    K::ConfigGz, K::Net, K::NetDev, K::Vmstat, K::Zoneinfo,
];

/// /proc's own entries, besides sys, pressure and the processes.
const ROOT_DIR: [(&str, K); 16] = [
    ("self", K::Self_),
    ("thread-self", K::ThreadSelf),
    ("meminfo", K::Meminfo),
    ("cpuinfo", K::Cpuinfo),
    ("stat", K::Stat),
    ("uptime", K::Uptime),
    ("loadavg", K::Loadavg),
    ("version", K::Version),
    ("filesystems", K::Filesystems),
    ("cmdline", K::Cmdline),
    ("mounts", K::Mounts),
    ("cgroups", K::Cgroups),
    ("config.gz", K::ConfigGz),
    ("net", K::Net),
    ("vmstat", K::Vmstat),
    ("zoneinfo", K::Zoneinfo),
];

/// A process's directory.
const PID_DIR: [(&str, K); 20] = [
    ("cmdline", K::PCmdline),
    ("comm", K::PComm),
    ("exe", K::PExe),
    ("cwd", K::PCwd),
    ("fd", K::PFd),
    ("maps", K::PMaps),
    ("status", K::PStatus),
    ("stat", K::PStat),
    ("statm", K::PStatm),
    ("task", K::PTask),
    ("attr", K::PAttr),
    ("mounts", K::PMounts),
    ("mountinfo", K::PMountinfo),
    ("oom_score_adj", K::POom),
    ("oom_adj", K::POomAdj),
    ("oom_score", K::POomScore),
    ("timerslack_ns", K::PTimerslack),
    ("ns", K::PNs),
    ("cgroup", K::PCgroup),
    ("environ", K::PEnviron),
];

/// A thread's directory: the process's view, with the thread's comm and attributes.
const TASK_DIR: [(&str, K); 6] = [("comm", K::PComm), ("stat", K::PStat), ("status", K::PStatus), ("attr", K::PAttr), ("cgroup", K::PCgroup), ("ns", K::PNs)];

const ATTR_K: [K; 6] = [K::AttrCurrent, K::AttrPrev, K::AttrExec, K::AttrFscreate, K::AttrKeycreate, K::AttrSockcreate];

/// (pid, tid, index into selinux::ATTRS) of an attr file.
pub(super) fn attr_node(ino: u64) -> Option<(i32, i32, usize)> {
    let (k, pid, extra) = decode(ino)?;
    let which = ATTR_K.iter().position(|&x| x == k)?;
    Some((pid, if extra == 0 { pid } else { extra as i32 }, which))
}

/// One namespace of each kind, shared by every process: (name, kind, the inode
/// number Linux gives the initial one). The *_for_children links name the
/// same namespaces.
const NAMESPACES: [(&str, &str, u64); 10] = [
    ("cgroup", "cgroup", 4026531835),
    ("ipc", "ipc", 4026531839),
    ("mnt", "mnt", 4026531841),
    ("net", "net", 4026531840),
    ("pid", "pid", 4026531836),
    ("pid_for_children", "pid", 4026531836),
    ("time", "time", 4026531834),
    ("time_for_children", "time", 4026531834),
    ("user", "user", 4026531837),
    ("uts", "uts", 4026531838),
];

/// NAMESPACES' index of "mnt": the one kind with more than one namespace.
const MNT: u64 = 2;

/// An nsfs inode's `extra`: the NAMESPACES index, and for "mnt" which mount
/// namespace (captured when the link is followed, so an open fd keeps it).
fn ns_extra(i: u64, mnt_ns: u32) -> u64 {
    i | if i == MNT { (mnt_ns as u64) << 4 } else { 0 }
}

/// The namespace's inode number, as readlink and stat show it.
fn ns_inum(extra: u64) -> u64 {
    let (i, ns) = (extra & 0xf, extra >> 4);
    let base = NAMESPACES[i as usize % NAMESPACES.len()].2;
    if i == MNT && ns != 0 { 4026532000 + ns } else { base }
}

/// The kind ("mnt", "net", ...) of a namespace file opened through /proc/<pid>/ns.
pub(super) fn ns_kind(ino: u64) -> Option<&'static str> {
    match decode(ino)? {
        (K::NsFile, _, i) => NAMESPACES.get((i & 0xf) as usize).map(|n| n.1),
        _ => None,
    }
}

/// The mount namespace behind an open /proc/<pid>/ns/mnt.
pub(super) fn ns_mnt(ino: u64) -> Option<u32> {
    match decode(ino)? {
        (K::NsFile, _, i) if i & 0xf == MNT => Some((i >> 4) as u32),
        _ => None,
    }
}

/// Per-process values behind /proc/<pid>/{oom_score_adj,oom_adj}. comm and
/// timerslack_ns are per thread (control::ThreadAttrs).
#[derive(Clone, Default)]
pub struct Knobs {
    pub oom_score_adj: i32,
}

const PSI: [&str; 3] = ["cpu", "memory", "io"];

/// A PSI trigger, "some|full <stall us> <window us>", checked as Linux's
/// psi_trigger_create does (window 500 ms to 10 s, stall within it).
fn psi_trigger(data: &[u8]) -> Result<usize, i64> {
    let text = String::from_utf8_lossy(data);
    let mut w = text.trim_end_matches('\0').split_whitespace();
    let (kind, stall, window) = (w.next(), w.next().and_then(|v| v.parse::<u64>().ok()), w.next().and_then(|v| v.parse::<u64>().ok()));
    match (kind, stall, window) {
        (Some("some" | "full"), Some(s), Some(win)) if (500_000..=10_000_000).contains(&win) && s > 0 && s <= win => Ok(data.len()),
        _ => Err(EINVAL),
    }
}

/// Memory as /proc reports it, in pages.
struct MemCounts {
    ram: u64,
    free: u64,
    cached: u64,
    /// Of `cached`, what nothing has mapped.
    idle: u64,
    anon: u64,
}

impl MemCounts {
    /// In the program's pages, as /proc/vmstat and /proc/zoneinfo count them: lmkd
    /// turns MemFree into pages by getpagesize() and compares that with zoneinfo's
    /// watermarks. Frames are 4 KiB whatever the page size programs see.
    fn of(kernel: &Kernel) -> MemCounts {
        let per = crate::mm::program_page_size() / PAGE;
        let used = kernel.phys.frames_in_use() / per;
        let (cached, idle) = (kernel.phys.cached_frames() / per, kernel.phys.cached_idle_frames() / per);
        let ram = crate::phys::ram() / PAGE / per;
        MemCounts { ram, free: ram.saturating_sub(used), cached, idle: idle.min(cached), anon: used.saturating_sub(cached) }
    }
}

/// What /proc/config.gz describes. system_server reads CONFIG_VMAP_STACK from
/// it and aborts if the file is missing (Debug.isVmapStack).
fn kernel_config() -> String {
    let arch = match crate::arch::Arch::HOST {
        crate::arch::Arch::Aarch64 => "CONFIG_ARM64=y\n",
        crate::arch::Arch::X86_64 => "CONFIG_X86_64=y\n",
    };
    format!(
        "{arch}CONFIG_64BIT=y\n\
         CONFIG_ANDROID_BINDER_IPC=y\n\
         CONFIG_ANDROID_BINDERFS=y\n\
         CONFIG_ASHMEM=y\n\
         CONFIG_BPF_SYSCALL=y\n\
         CONFIG_CGROUPS=y\n\
         CONFIG_CGROUP_BPF=y\n\
         CONFIG_CPUSETS=y\n\
         CONFIG_FUTEX=y\n\
         CONFIG_HIGH_RES_TIMERS=y\n\
         CONFIG_INET=y\n\
         CONFIG_IPV6=y\n\
         CONFIG_MEMCG=y\n\
         CONFIG_NET=y\n\
         CONFIG_POSIX_TIMERS=y\n\
         CONFIG_PSI=y\n\
         CONFIG_SECURITY_SELINUX=y\n\
         CONFIG_TMPFS=y\n\
         CONFIG_TUN=y\n\
         CONFIG_VMAP_STACK=y\n\
         CONFIG_VSOCKETS=y\n\
         # CONFIG_USERFAULTFD is not set\n"
    )
}

/// `data` as a gzip file of one stored (uncompressed) deflate block per 64 KiB.
fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    let mut chunks = data.chunks(0xffff).peekable();
    if chunks.peek().is_none() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(chunk) = chunks.next() {
        out.push(chunks.peek().is_none() as u8);
        out.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        out.extend_from_slice(&(!(chunk.len() as u16)).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { crc >> 1 ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    out.extend_from_slice(&(!crc).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

fn mk(k: K, pid: i32, extra: u64) -> u64 {
    (ALL.iter().position(|&x| x == k).unwrap() as u64 + 1) | (pid as u64) << 16 | extra << 48
}

fn decode(ino: u64) -> Option<(K, i32, u64)> {
    let k = *ALL.get(((ino & 0xffff) as usize).checked_sub(1)?)?;
    Some((k, ((ino >> 16) & 0xffff_ffff) as i32, ino >> 48))
}

/// Whether a node of this kind is a directory, as `content` would make it. stat and
/// readdir go by this rather than making the node, as Linux's procfs takes an inode's
/// type from its tables of entries (fs/proc/base.c's pid_entry) and makes a file's text
/// only when it is read (seq_file).
fn is_dir(k: K, extra: u64) -> bool {
    match k {
        K::Root | K::Net | K::Pid | K::PFd | K::PTask | K::Task | K::PAttr | K::PNs | K::Pressure => true,
        // /proc/sys: sysctl.rs numbers its files first and its directories after them.
        K::Sysctl => extra as u16 >= Sysctl::root(),
        _ => false,
    }
}

/// Whether a node of this kind is a symbolic link, as `content` would make it.
fn is_link(k: K) -> bool {
    matches!(k, K::Self_ | K::ThreadSelf | K::PExe | K::PCwd | K::PFdLink | K::PNsLink)
}

enum Content {
    Dir(Vec<(String, u64)>),
    File(Vec<u8>),
    Link(String),
}

pub struct ProcFs {
    kernel: Weak<Kernel>,
    psi_events: Arc<std::sync::atomic::AtomicU64>,
}

fn err(e: i64) -> io::Error {
    io_err(e)
}

/// The androidboot.* parameters the Android Emulator passes, in its
/// virtio-gpu mode: the image's own ranchu vendor init then sets up gfxstream
/// over virtio-gpu (minigbm gralloc, emulation EGL, ranchu Vulkan), which
/// zeroemu's DRM device and the emulator's host renderer serve.
const BOOT_ARGS: &str = "androidboot.hardware=ranchu androidboot.selinux=permissive androidboot.qemu=1 \
androidboot.hardware.gralloc=minigbm androidboot.hardware.gltransport=virtio-gpu-asg \
androidboot.qemu.gltransport.name=virtio-gpu-asg androidboot.qemu.gltransport.drawFlushInterval=800 \
androidboot.hardware.vulkan=ranchu androidboot.opengles.version=196609 androidboot.qemu.vsync=60 \
androidboot.debug.hwui.renderer=skiagl \
androidboot.qemu.avd_name=zeroemu";

impl ProcFs {
    pub fn new(kernel: Weak<Kernel>) -> Arc<ProcFs> {
        Arc::new(ProcFs { kernel, psi_events: Arc::default() })
    }

    fn kernel(&self) -> io::Result<Arc<Kernel>> {
        self.kernel.upgrade().ok_or_else(|| err(ENOENT))
    }

    fn proc(&self, pid: i32) -> io::Result<Arc<Process>> {
        self.kernel()?.process(pid).filter(|p| p.status.lock().unwrap().is_none()).ok_or_else(|| err(ENOENT))
    }

    /// Zombies included: a parent may read one's stat before reaping it.
    fn proc_or_zombie(&self, pid: i32) -> io::Result<Arc<Process>> {
        self.kernel()?.process(pid).ok_or_else(|| err(ENOENT))
    }

    /// Whether a node that isn't a link is there, by the checks `content` makes for it,
    /// without making it. An open makes a file's text once, when it is first read: a
    /// process's stat or status made at each step of the path walk and again at open
    /// was most of what reading them cost.
    fn check(&self, k: K, pid: i32, extra: u64) -> io::Result<()> {
        let kernel = self.kernel()?;
        match k {
            K::Pid | K::PStatus | K::PStat | K::PStatm => {
                self.proc_or_zombie(pid)?;
            }
            K::Mounts | K::PMounts | K::PMountinfo => {
                if pid != 0 {
                    self.proc(pid)?;
                }
                kernel.vfs.as_deref().ok_or_else(|| err(ENOENT))?;
            }
            K::Sysctl => {
                if !Sysctl::exists(extra as u16) {
                    return Err(err(ENOENT));
                }
            }
            K::PMaps => {
                if self.proc(pid)?.mm.lock().unwrap().is_none() {
                    return Err(err(ENOENT));
                }
            }
            K::PTimerslack => {
                thread_of(&*self.proc(pid)?, extra as i32).ok_or_else(|| err(ESRCH))?;
            }
            K::PCmdline | K::PComm | K::PFd | K::PTask | K::POom | K::POomAdj | K::POomScore | K::PNs | K::PCgroup => {
                self.proc(pid)?;
            }
            K::AttrCurrent | K::AttrPrev | K::AttrExec | K::AttrFscreate | K::AttrKeycreate | K::AttrSockcreate => {
                self.proc(pid)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn content(&self, ino: u64) -> io::Result<Content> {
        let (k, pid, extra) = decode(ino).ok_or_else(|| err(ENOENT))?;
        let kernel = self.kernel()?;
        let text = |s: String| Ok(Content::File(s.into_bytes()));
        let d = |items: &[(&str, K)]| Ok(Content::Dir(items.iter().map(|(n, k)| (n.to_string(), mk(*k, pid, extra))).collect()));
        match k {
            K::Root => {
                let mut v: Vec<(String, u64)> = ROOT_DIR.iter().map(|(n, k)| (n.to_string(), mk(*k, 0, 0))).collect();
                v.push(("sys".into(), mk(K::Sysctl, 0, Sysctl::root() as u64)));
                v.push(("pressure".into(), mk(K::Pressure, 0, 0)));
                let mut pids: Vec<i32> = kernel.procs.lock().unwrap().values().map(|p| p.pid).collect();
                pids.sort();
                v.extend(pids.into_iter().map(|p| (p.to_string(), mk(K::Pid, p, 0))));
                Ok(Content::Dir(v))
            }
            // Rewritten to the caller during resolution; only seen by readdir/stat.
            K::Self_ | K::ThreadSelf => Ok(Content::Link(kernel.root_pid.load(Ordering::Relaxed).to_string())),
            K::Meminfo => {
                let m = MemCounts::of(&kernel);
                let kb = |pages: u64| pages * crate::mm::program_page_size() / 1024;
                let (active, anon) = (kb(m.cached - m.idle), kb(m.anon));
                text(format!(
                    "MemTotal:       {:8} kB\nMemFree:        {:8} kB\nMemAvailable:   {:8} kB\nBuffers:               0 kB\nCached:         {:8} kB\nSwapCached:            0 kB\nActive:         {:8} kB\nInactive:       {:8} kB\nActive(anon):   {anon:8} kB\nInactive(anon):        0 kB\nActive(file):   {active:8} kB\nInactive(file): {:8} kB\nUnevictable:           0 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\nAnonPages:      {anon:8} kB\nMapped:         {active:8} kB\nShmem:                 0 kB\nSlab:                  0 kB\nSReclaimable:          0 kB\nSUnreclaim:            0 kB\nKernelStack:           0 kB\nPageTables:            0 kB\n",
                    kb(m.ram),
                    kb(m.free),
                    kb(m.free + m.idle).min(kb(m.ram)),
                    kb(m.cached),
                    active + anon,
                    kb(m.idle),
                    kb(m.idle),
                ))
            }
            // lmkd looks only when these move: what they count is reclaim work, which
            // is all it needs to know, and it decides by comparing MemFree with zoneinfo.
            K::Vmstat => {
                let m = MemCounts::of(&kernel);
                let scanned = kernel.pressure.scanned.load(Ordering::Relaxed);
                let short = kernel.pressure.short.load(Ordering::Relaxed);
                text(format!(
                    "nr_free_pages {}\nnr_inactive_anon 0\nnr_active_anon {}\nnr_inactive_file {}\nnr_active_file {}\nworkingset_refault_file {short}\npgscan_kswapd {scanned}\npgscan_direct 0\npgscan_direct_throttle 0\npgrefill 0\n",
                    m.free,
                    m.anon,
                    m.idle,
                    m.cached - m.idle,
                ))
            }
            K::Zoneinfo => {
                let m = MemCounts::of(&kernel);
                let (min, low, high) = super::pressure::watermarks(m.ram);
                text(format!(
                    "Node 0, zone   Normal\n  per-node stats\n      nr_inactive_anon 0\n      nr_active_anon {}\n      nr_inactive_file {}\n      nr_active_file {}\n  pages free     {}\n        boost    0\n        min      {min}\n        low      {low}\n        high     {high}\n        spanned  {}\n        present  {}\n        managed  {}\n        cma      0\n        protection: (0, 0, 0)\n      nr_free_pages {}\n      nr_free_cma  0\n  pagesets\n    cpu: 0\n              count: 0\n  node_unreclaimable:  0\n  start_pfn:           1\n",
                    m.anon,
                    m.idle,
                    m.cached - m.idle,
                    m.free,
                    m.ram,
                    m.ram,
                    m.ram,
                    m.free,
                ))
            }
            K::Cpuinfo => text(cpuinfo()),
            K::Stat => {
                // Busy: what zeroemu has used, all its threads together. Idle: the rest
                // of the cores' time since boot. Spread evenly over the cores.
                let n = cpus() as u64;
                let up = kernel.boot.elapsed().as_nanos() as u64 / 10_000_000;
                let busy = (crate::hv::process_cpu_time().as_nanos() as u64 / 10_000_000).min(up * n);
                let idle = up * n - busy;
                let mut s = format!("cpu  {busy} 0 0 {idle} 0 0 0 0 0 0\n");
                for i in 0..n {
                    s += &format!("cpu{i} {} 0 0 {} 0 0 0 0 0 0\n", busy / n, idle / n);
                }
                let btime = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) - kernel.boot.elapsed().as_secs();
                s += &format!("intr 0\nctxt 0\nbtime {btime}\nprocesses {}\nprocs_running 1\nprocs_blocked 0\n", kernel.next_id.load(Ordering::Relaxed));
                text(s)
            }
            K::Uptime => {
                let up = kernel.boot.elapsed().as_secs_f64();
                let busy = crate::hv::process_cpu_time().as_secs_f64();
                text(format!("{up:.2} {:.2}\n", (up * cpus() as f64 - busy).max(0.0)))
            }
            K::Loadavg => text(format!("0.00 0.00 0.00 1/{} {}\n", kernel.procs.lock().unwrap().len(), kernel.next_id.load(Ordering::Relaxed) - 1)),
            K::Version => text("Linux version 6.6.0-zeroemu (zeroemu) #1 SMP PREEMPT\n".into()),
            // Pressure stall information: nothing ever stalls here. Triggers
            // written to these files are accepted and never fire (lmkd and
            // system_server's LowMemDetector need them to exist).
            K::Pressure => Ok(Content::Dir(PSI.iter().enumerate().map(|(i, n)| (n.to_string(), mk(K::PressureFile, 0, i as u64))).collect())),
            K::PressureFile => text("some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n".into()),
            K::Filesystems => text(mount::filesystems()),
            // The page size as the emulator passes it (ro.boot.hardware.cpu.pagesize).
            K::Cmdline => text(format!("{BOOT_ARGS} androidboot.hardware.cpu.pagesize={}\n", crate::mm::program_page_size())),
            K::Mounts | K::PMounts | K::PMountinfo => {
                if pid != 0 {
                    self.proc(pid)?;
                }
                let vfs = kernel.vfs.as_deref().ok_or_else(|| err(ENOENT))?;
                text(if k == K::PMountinfo { mount::mountinfo(vfs) } else { mount::proc_mounts(vfs) })
            }
            K::Sysctl => match kernel.sysctl.entry(extra as u16).ok_or_else(|| err(ENOENT))? {
                sysctl::Entry::Dir(v) => Ok(Content::Dir(v.into_iter().map(|(n, i)| (n, mk(K::Sysctl, 0, i as u64))).collect())),
                sysctl::Entry::File(v) => text(format!("{v}\n")),
            },

            K::Pid => {
                self.proc_or_zombie(pid)?;
                d(&PID_DIR)
            }
            K::PCmdline => {
                let p = self.proc(pid)?;
                // Read from the process, as on Linux: app_process renames itself
                // by overwriting argv, and its children are all found that way.
                let live = p.mm.lock().unwrap().as_mut().filter(|m| m.arg_end > m.arg_start).and_then(|m| m.read_vec(m.arg_start, (m.arg_end - m.arg_start) as usize).ok());
                Ok(Content::File(live.unwrap_or_else(|| p.cmdline.lock().unwrap().clone())))
            }
            K::PComm => text(format!("{}\n", comm(&*self.proc(pid)?, extra as i32))),
            K::PExe => Ok(Content::Link(self.proc(pid)?.exe.lock().unwrap().clone())),
            K::PCwd => Ok(Content::Link(self.proc(pid)?.cwd.lock().unwrap().clone())),
            K::PFd => {
                let p = self.proc(pid)?;
                let list = p.files.lock().unwrap().list();
                Ok(Content::Dir(list.into_iter().map(|(fd, _)| (fd.to_string(), mk(K::PFdLink, pid, fd as u64))).collect()))
            }
            K::PFdLink => {
                let p = self.proc(pid)?;
                let f = p.files.lock().unwrap().get(extra as i64).map_err(err)?;
                Ok(Content::Link(file_name(&f)))
            }
            K::PMaps => {
                let p = self.proc(pid)?;
                let mm = p.mm.lock().unwrap();
                let mm = mm.as_ref().ok_or_else(|| err(ENOENT))?;
                let mut s = String::new();
                for (start, end, prot, shared, off, name) in mm.maps() {
                    let perms = format!(
                        "{}{}{}{}",
                        if prot & PROT_READ != 0 { 'r' } else { '-' },
                        if prot & PROT_WRITE != 0 { 'w' } else { '-' },
                        if prot & PROT_EXEC != 0 { 'x' } else { '-' },
                        if shared { 's' } else { 'p' }
                    );
                    let line = format!("{start:08x}-{end:08x} {perms} {off:08x} 00:00 0");
                    s += &match name {
                        Some(n) => format!("{line:<73}{n}\n"),
                        None => format!("{line}\n"),
                    };
                }
                text(s)
            }
            K::PStatus | K::PStat | K::PStatm => {
                let p = self.proc_or_zombie(pid)?;
                // Sleeping while in a syscall: a thread blocked in one, for practical
                // purposes. A process's is its main thread's, as on Linux.
                let state = if p.status.lock().unwrap().is_some() {
                    ('Z', "zombie")
                } else if thread_of(&p, extra as i32).is_some_and(|t| t.in_syscall()) {
                    ('S', "sleeping")
                } else {
                    ('R', "running")
                };
                let shown = if extra != 0 { extra as i32 } else { pid };
                let threads = p.threads.lock().unwrap().len().max(1);
                let (virt, rss, stack, has_mm) = p.mm.lock().unwrap().as_ref().map_or((0, 0, 0, false), |m| {
                    let (v, r) = m.usage();
                    (v, r, m.start_stack, true)
                });
                // A process without memory (a zombie) has none of these. lmkd goes by
                // that: it won't kill what lacks either VmRSS or VmSwap.
                let vm = if has_mm {
                    format!("VmPeak:\t{} kB\nVmSize:\t{} kB\nVmHWM:\t{} kB\nVmRSS:\t{} kB\nVmSwap:\t0 kB\n", virt / 1024, virt / 1024, rss / 1024, rss / 1024)
                } else {
                    String::new()
                };
                let ppid = p.ppid.load(Ordering::Relaxed);
                let name = comm(&p, extra as i32);
                let c = p.creds.lock().unwrap().clone();
                let (pgid, sid) = {
                    let a = p.attrs.lock().unwrap();
                    (a.pgid, a.sid)
                };
                let ta = thread_of(&p, extra as i32).map(|t| t.attrs.lock().unwrap().clone()).unwrap_or_default();
                match k {
                    K::PStatus => {
                        let groups: Vec<String> = c.groups.iter().map(|g| g.to_string()).collect();
                        text(format!(
                            "Name:\t{name}\nUmask:\t{:04o}\nState:\t{} ({})\nTgid:\t{pid}\nNgid:\t0\nPid:\t{shown}\nPPid:\t{ppid}\nTracerPid:\t0\nUid:\t{}\t{}\t{}\t{}\nGid:\t{}\t{}\t{}\t{}\nFDSize:\t64\nGroups:\t{}\n{vm}Threads:\t{threads}\nSigQ:\t0/0\nSigPnd:\t0000000000000000\nShdPnd:\t0000000000000000\nCapInh:\t{:016x}\nCapPrm:\t{:016x}\nCapEff:\t{:016x}\nCapBnd:\t{:016x}\nCapAmb:\t{:016x}\nNoNewPrivs:\t{}\nSeccomp:\t{}\nSeccomp_filters:\t{}\nCpus_allowed_list:\t{}\n",
                            p.umask.load(Ordering::Relaxed),
                            state.0,
                            state.1,
                            c.uid, c.euid, c.suid, c.fsuid, c.gid, c.egid, c.sgid, c.fsgid,
                            groups.join(" "),
                            c.inh, c.prm, c.eff, c.bnd, c.amb,
                            ta.no_new_privs as u32, ta.seccomp, ta.filters,
                            super::cpu_list()
                        ))
                    }
                    K::PStat => {
                        // utime, cutime and starttime in clock ticks (USER_HZ, 100). All of a
                        // thread's time counts as user time: zeroemu can't tell its own work
                        // for a thread from the thread's.
                        let cpu = if extra != 0 { thread_of(&p, extra as i32).map_or(0, |t| t.cpu_ns()) } else { p.cpu_ns() };
                        let ticks = |ns: u64| ns / 10_000_000;
                        text(format!(
                            "{shown} ({name}) {} {ppid} {pgid} {sid} 0 -1 4194560 0 0 0 0 {} 0 {} 0 {} {} {threads} 0 {} {virt} {} 18446744073709551615 0 0 {stack} 0 0 0 0 0 0 0 0 0 17 0 {} {} 0 0 0 0 0 0 0 0 0 0 0\n",
                            state.0,
                            ticks(cpu),
                            ticks(p.cpu_children.load(Ordering::Relaxed)),
                            ta.sched.proc_priority(),
                            ta.sched.nice,
                            ticks(p.started_ns),
                            rss / crate::mm::program_page_size(),
                            ta.sched.prio,
                            ta.sched.policy
                        ))
                    }
                    _ => {
                        let page = crate::mm::program_page_size();
                        text(format!("{} {} 0 0 0 0 0\n", virt / page, rss / page))
                    }
                }
            }
            K::PTask => {
                let p = self.proc(pid)?;
                let tids: Vec<i32> = p.threads.lock().unwrap().iter().map(|t| t.tid).collect();
                Ok(Content::Dir(tids.into_iter().map(|t| (t.to_string(), mk(K::Task, pid, t as u64))).collect()))
            }
            K::Task => d(&TASK_DIR),
            K::PAttr => Ok(Content::Dir(super::selinux::ATTRS.iter().zip(ATTR_K).map(|(n, k)| (n.to_string(), mk(k, pid, extra))).collect())),
            K::AttrCurrent | K::AttrPrev | K::AttrExec | K::AttrFscreate | K::AttrKeycreate | K::AttrSockcreate => {
                let (_, tid, which) = attr_node(ino).ok_or_else(|| err(ENOENT))?;
                Ok(Content::File(super::selinux::attr(&*self.proc(pid)?, tid, which)))
            }
            K::POom => text(format!("{}\n", self.proc(pid)?.knobs.lock().unwrap().oom_score_adj)),
            K::POomAdj => {
                // Linux's legacy scale: -17 (OOM_DISABLE) ..= 15.
                let adj = self.proc(pid)?.knobs.lock().unwrap().oom_score_adj;
                text(format!("{}\n", if adj == 1000 { 15 } else { adj * 17 / 1000 }))
            }
            K::POomScore => {
                let p = self.proc(pid)?;
                let rss = p.mm.lock().unwrap().as_ref().map_or(0, |m| m.usage().1);
                let adj = p.knobs.lock().unwrap().oom_score_adj as i64;
                text(format!("{}\n", ((rss as u128 * 1000 / crate::phys::ram() as u128) as i64 + adj).clamp(0, 2000)))
            }
            K::PTimerslack => text(format!("{}\n", thread_of(&*self.proc(pid)?, extra as i32).ok_or_else(|| err(ESRCH))?.attrs.lock().unwrap().timer_slack())),
            K::PNs => {
                self.proc(pid)?;
                Ok(Content::Dir(NAMESPACES.iter().enumerate().map(|(i, n)| (n.0.to_string(), mk(K::PNsLink, pid, i as u64))).collect()))
            }
            K::PNsLink => {
                let p = self.proc(pid)?;
                let kind = NAMESPACES[extra as usize % NAMESPACES.len()].1;
                Ok(Content::Link(format!("{kind}:[{}]", ns_inum(ns_extra(extra, p.mnt_ns.load(Ordering::Relaxed))))))
            }
            K::NsFile => Ok(Content::File(Vec::new())),
            K::Cgroups => text(super::cgroup::proc_cgroups(&kernel)),
            K::Net => Ok(Content::Dir(vec![("dev".to_string(), mk(K::NetDev, 0, 0))])),
            K::NetDev => text(super::net::proc_net_dev()),
            K::ConfigGz => Ok(Content::File(gzip_stored(kernel_config().as_bytes()))),
            K::PCgroup => {
                self.proc(pid)?;
                text(super::cgroup::proc_pid_cgroup(&kernel, pid, if extra != 0 { extra as i32 } else { pid }))
            }
            K::PEnviron => Ok(Content::File(Vec::new())),
        }
    }
}

/// Thread `tid` of `p`, or its main thread for 0 (any thread if that one is gone).
fn thread_of(p: &Process, tid: i32) -> Option<Arc<super::Thread>> {
    let threads = p.threads.lock().unwrap();
    let want = if tid == 0 { p.pid } else { tid };
    threads.iter().find(|t| t.tid == want).or(threads.first()).cloned()
}

fn comm(p: &Process, tid: i32) -> String {
    match thread_of(p, tid).map(|t| t.attrs.lock().unwrap().comm.clone()) {
        Some(c) if !c.is_empty() => c,
        _ => super::control::comm_of(&p.exe.lock().unwrap()),
    }
}

/// An integer written to a /proc file (kstrtoint after strstrip; base 0).
fn parse_int(data: &[u8]) -> Result<i64, i64> {
    let s = std::str::from_utf8(data).map_err(|_| EINVAL)?.trim();
    let (neg, s) = s.strip_prefix('-').map_or((false, s), |r| (true, r));
    let v = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(h) => i64::from_str_radix(h, 16),
        None if s.len() > 1 && s.starts_with('0') => i64::from_str_radix(&s[1..], 8),
        None => s.parse(),
    }
    .map_err(|_| EINVAL)?;
    Ok(if neg { -v } else { v })
}

fn cpus() -> usize {
    super::cpus()
}

fn cpuinfo() -> String {
    let mut s = String::new();
    for i in 0..cpus() {
        if cfg!(target_arch = "aarch64") {
            s += &format!(
                "processor\t: {i}\nBogoMIPS\t: 48.00\nFeatures\t: fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics fphp asimdhp cpuid asimdrdm lrcpc dcpop asimddp\nCPU implementer\t: 0x61\nCPU architecture: 8\nCPU variant\t: 0x0\nCPU part\t: 0x000\nCPU revision\t: 0\n\n"
            );
        } else {
            s += &format!("processor\t: {i}\nvendor_id\t: zeroemu\nmodel name\t: zeroemu virtual CPU\nflags\t\t: fpu sse sse2 ssse3 sse4_1 sse4_2 popcnt avx avx2\n\n");
        }
    }
    s
}

impl FileSystem for ProcFs {
    fn fs_type(&self) -> &'static str {
        "proc"
    }

    fn root(&self) -> io::Result<u64> {
        Ok(mk(K::Root, 0, 0))
    }

    fn stat(&self, ino: u64) -> io::Result<Stat> {
        let (k, pid, extra) = decode(ino).ok_or_else(|| err(ENOENT))?;
        let (mode, size) = if is_link(k) {
            // A link's target is quick to make, and its length is its size.
            match self.content(ino)? {
                Content::Link(t) => (S_IFLNK | 0o777, t.len() as u64),
                _ => return Err(err(EIO)),
            }
        } else {
            self.check(k, pid, extra)?;
            match k {
                K::PNs => (S_IFDIR | 0o511, 0),
                _ if is_dir(k, extra) => (S_IFDIR | 0o555, 0),
                K::PTimerslack => (S_IFREG | 0o666, 0),
                _ if self.write_ok(ino) => (S_IFREG | 0o644, 0),
                _ => (S_IFREG | 0o444, 0), // like Linux, procfs files report size 0
            }
        };
        let mtime = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        // An nsfs inode's number is the namespace's id.
        let st_ino = match decode(ino) {
            Some((K::NsFile, _, i)) => ns_inum(i),
            _ => ino,
        };
        // A process's own directories belong to it, as ps and top find out whose it is
        // from them. Its files stay root's: write permission on them is how Linux's
        // rules for who may change them come out (oom_score_adj, timerslack_ns).
        let (uid, gid) = match decode(ino) {
            Some((K::Pid | K::Task, pid, _)) if pid > 0 => self.proc(pid).ok().map_or((0, 0), |p| {
                let c = p.creds.lock().unwrap();
                (c.euid, c.egid)
            }),
            _ => (0, 0),
        };
        Ok(Stat { dev: 0, ino: st_ino, mode, nlink: 1, uid, gid, rdev: 0, size, mtime })
    }

    fn write_ok(&self, ino: u64) -> bool {
        match decode(ino) {
            Some((K::Sysctl, _, i)) => Sysctl::writable(i as u16),
            Some((K::POom | K::POomAdj | K::PComm | K::PTimerslack | K::PressureFile, _, _)) => true,
            _ => false,
        }
    }

    fn write(&self, ino: u64, data: &[u8]) -> Result<usize, i64> {
        let (k, pid, extra) = decode(ino).ok_or(ENOENT)?;
        let kernel = self.kernel().map_err(|_| ENOENT)?;
        if k == K::Sysctl {
            return kernel.sysctl.write(extra as u16, data);
        }
        if k == K::PressureFile {
            return psi_trigger(data);
        }
        let p = self.proc(pid).map_err(|_| ESRCH)?;
        match k {
            // Like Linux: the first 15 bytes, newline and all.
            K::PComm => {
                let t = thread_of(&p, extra as i32).ok_or(ESRCH)?;
                t.attrs.lock().unwrap().comm = String::from_utf8_lossy(&data[..data.len().min(15)]).into_owned();
                return Ok(data.len());
            }
            K::PTimerslack => {
                let v = parse_int(data).ok().and_then(|v| u64::try_from(v).ok()).ok_or(EINVAL)?;
                thread_of(&p, extra as i32).ok_or(ESRCH)?.attrs.lock().unwrap().set_timer_slack(v);
                return Ok(data.len());
            }
            _ => {}
        }
        let mut knobs = p.knobs.lock().unwrap();
        match k {
            K::POom => {
                let v = parse_int(&data[..data.len().min(23)])?;
                knobs.oom_score_adj = i32::try_from(v).ok().filter(|v| (-1000..=1000).contains(v)).ok_or(EINVAL)?;
            }
            K::POomAdj => {
                let v = parse_int(&data[..data.len().min(23)])?;
                if !(-17..=15).contains(&v) {
                    return Err(EINVAL);
                }
                knobs.oom_score_adj = if v == 15 { 1000 } else { (v * 1000 / 17) as i32 };
            }
            _ => return Err(EINVAL),
        }
        Ok(data.len())
    }

    fn changes(&self, ino: u64) -> Option<Arc<std::sync::atomic::AtomicU64>> {
        match decode(ino)? {
            (K::Mounts | K::PMounts | K::PMountinfo, _, _) => Some(self.kernel.upgrade()?.vfs.as_ref()?.events()),
            // Polled without a trigger written, it has nothing to say.
            (K::PressureFile, _, _) => Some(self.psi_events.clone()),
            _ => None,
        }
    }

    /// A trigger on memory pressure fires when zeroemu runs short of memory (`pressure`);
    /// those on other resources never do, since it keeps no stall accounting.
    fn trigger(&self, ino: u64, data: &[u8]) -> Option<Arc<std::sync::atomic::AtomicU64>> {
        let (K::PressureFile, _, extra) = decode(ino)? else { return None };
        if PSI.get(extra as usize) != Some(&"memory") {
            return None;
        }
        let pressure = &self.kernel.upgrade()?.pressure;
        Some(if data.starts_with(b"full") { pressure.full.clone() } else { pressure.some.clone() })
    }

    fn magic_link(&self, ino: u64) -> Option<u64> {
        match decode(ino)? {
            (K::PNsLink, pid, i) => Some(mk(K::NsFile, pid, ns_extra(i, self.proc(pid).ok()?.mnt_ns.load(Ordering::Relaxed)))),
            _ => None,
        }
    }

    fn lookup(&self, dir: u64, name: &str) -> io::Result<Option<u64>> {
        if name == "." {
            return Ok(Some(dir));
        }
        if name == ".." {
            return Ok(Some(match decode(dir) {
                Some((K::PAttr, pid, tid)) if tid != 0 => mk(K::Task, pid, tid),
                Some((K::PAttr | K::PFd | K::PTask, pid, _)) => mk(K::Pid, pid, 0),
                Some((K::Task, pid, _)) => mk(K::PTask, pid, 0),
                Some((K::PNs, pid, _)) => mk(K::Pid, pid, 0),
                Some((K::Sysctl, _, i)) if i as u16 != Sysctl::root() => mk(K::Sysctl, 0, Sysctl::parent(i as u16) as u64),
                _ => ROOT,
            }));
        }
        // Any thread has a /proc/<tid>, though readdir lists only group leaders. A
        // process's own number, live or a zombie, is one map lookup; only another thread's
        // number needs every process's threads searched.
        if dir == ROOT && let Ok(tid) = name.parse::<i32>() {
            let kernel = self.kernel()?;
            if let Some(p) = kernel.process(tid).filter(|p| p.pid.to_string() == name) {
                return Ok(Some(mk(K::Pid, p.pid, 0)));
            }
            if let Some(th) = kernel.task(tid) {
                let pid = th.proc.pid;
                return Ok(Some(mk(K::Pid, pid, if tid == pid { 0 } else { tid as u64 })));
            }
        }
        // /proc and the fixed directories are looked in without being listed: every open
        // of a process's file looks names up in both, and a list of /proc names every process.
        // Linux looks them up the same way (fs/proc/base.c: proc_pident_lookup, proc_pid_lookup).
        let fixed = |table: &[(&str, K)], pid: i32, extra: u64| table.iter().find(|(n, _)| *n == name).map(|(_, k)| mk(*k, pid, extra));
        match decode(dir) {
            Some((K::Pid, pid, extra)) => {
                self.proc_or_zombie(pid)?;
                return Ok(fixed(&PID_DIR, pid, extra));
            }
            Some((K::Task, pid, extra)) => return Ok(fixed(&TASK_DIR, pid, extra)),
            // A thread or an fd, by its number as readdir spells it (fs/proc/base.c's
            // name_to_int, which proc_task_lookup and fs/proc/fd.c's proc_lookupfd_common
            // use): listing them made a name for each of a process's threads, or files, to find one.
            Some((K::PTask, pid, _)) => {
                let p = self.proc(pid)?;
                let tid = name.parse::<i32>().ok().filter(|t| t.to_string() == name);
                return Ok(tid.filter(|&t| p.threads.lock().unwrap().iter().any(|th| th.tid == t)).map(|t| mk(K::Task, pid, t as u64)));
            }
            Some((K::PFd, pid, _)) => {
                let p = self.proc(pid)?;
                let fd = name.parse::<i64>().ok().filter(|f| f.to_string() == name);
                return Ok(fd.filter(|&f| p.files.lock().unwrap().get(f).is_ok()).map(|f| mk(K::PFdLink, pid, f as u64)));
            }
            Some((K::Root, _, _)) => {
                return Ok(match name {
                    "sys" => Some(mk(K::Sysctl, 0, Sysctl::root() as u64)),
                    "pressure" => Some(mk(K::Pressure, 0, 0)),
                    // A process none of whose threads is left, a zombie, keeps its directory
                    // until it is reaped. Its number, as readdir spells it.
                    _ => match name.parse::<i32>() {
                        Ok(pid) => self.kernel()?.process(pid).filter(|p| p.pid.to_string() == name).map(|p| mk(K::Pid, p.pid, 0)),
                        Err(_) => fixed(&ROOT_DIR, 0, 0),
                    },
                });
            }
            _ => {}
        }
        match self.content(dir)? {
            Content::Dir(entries) => Ok(entries.into_iter().find(|(n, _)| n == name).map(|(_, i)| i)),
            _ => Err(err(ENOTDIR)),
        }
    }

    fn readdir(&self, dir: u64) -> io::Result<Vec<Dirent>> {
        let Content::Dir(entries) = self.content(dir)? else { return Err(err(ENOTDIR)) };
        let mut out = vec![Dirent { name: ".".into(), ino: dir, dtype: 4 }, Dirent { name: "..".into(), ino: ROOT, dtype: 4 }];
        // Each entry's type by its kind: listing /proc made every process's directory, and
        // listing one made its stat, status and maps.
        for (name, i) in entries {
            let dtype = match decode(i) {
                Some((k, _, extra)) if is_dir(k, extra) => 4,
                Some((k, _, _)) if is_link(k) => 10,
                _ => 8,
            };
            out.push(Dirent { name, ino: i, dtype });
        }
        Ok(out)
    }

    fn read_all(&self, ino: u64) -> io::Result<Arc<[u8]>> {
        match self.content(ino)? {
            Content::Link(t) => Ok(t.into_bytes().into()),
            Content::Dir(_) => Err(err(EISDIR)),
            Content::File(_) if matches!(decode(ino), Some((K::NsFile, _, _))) => Err(err(EINVAL)),
            Content::File(b) => Ok(b.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_is_where_the_constant_says() {
        // /proc/<tid> depends on this, and a process that can't read its cgroup there dies.
        assert_eq!(mk(K::Root, 0, 0), ROOT);
    }
}
