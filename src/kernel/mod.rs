//! The Linux personality: processes, threads, files, memory, futexes and
//! signals, implemented on top of the host OS. Nothing here may depend on
//! POSIX; host specifics go through Rust's std, `phys`, `vfs`, and `hv`, so the
//! same code serves macOS and Windows.
//!
//! Every guest thread runs on its own host thread, which owns that thread's
//! vCPU (Hypervisor.framework binds a vCPU to its creating thread). Blocking
//! syscalls simply block that host thread.

mod ashmem;
mod binder;
mod block;
mod bpf;
mod cgroup;
pub mod checkpoint;
pub(crate) mod clock;
mod control;
mod creds;
mod drm;
pub mod adb;
pub mod evdev;
mod hostio;
mod uffd;
mod epoll;
mod files;
mod futex;
mod heap;
mod fuse;
mod dns;
mod inet;
mod inotify;
mod locks;
mod logd;
mod net;
mod perm;
mod power;
mod pressure;
mod memory;
mod misc;
mod mount;
mod netlink;
mod park;
mod process;
mod procfs;
mod properties;
mod pty;
mod sched;
mod selinux;
mod signal;
mod specialfd;
mod sysctl;
mod timers;
pub(crate) mod trace;
mod unix;
mod vcpus;
pub(crate) mod vdso;
pub(crate) mod vsock;
mod wait;
mod xattr;

use crate::arch::{Arch, Sysno};
use crate::errno::*;
use crate::hv::{CpuState, Exit, Hypervisor, Kick, SyscallRegs, Urgency, Vcpu};
use crate::mm::{AddressSpace, Backing, KernelWindow, Placement};
use crate::paging::{PROT_EXEC, PROT_READ};
use crate::phys::PAGE;
use crate::phys::PhysMem;
use crate::vfs::Vfs;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

pub use files::FdTable;
pub use hostio::flush as flush_connections;
use signal::{Actions, SigInfo};

/// Returned by a blocking syscall interrupted by a signal: restarted
/// transparently unless a handler without SA_RESTART runs (Linux's ERESTARTSYS).
pub(super) const ERESTARTSYS: i64 = 512;

/// How often blocked threads re-check for signals and process exit.
/// Hardware the image declares and zeroemu has no driver behind. SystemConfig
/// applies these last, whichever file declared the feature.
/// Properties for a booted device. The emulator's answer to a busy host: Watchdog and
/// ANR timeouts scale by the multiplier. SurfaceFlinger composes layers with a blur
/// itself rather than through the composer HAL, and those frames come out black on this
/// GPU path; blurs also cost a lot. Compiling SurfaceFlinger's shader cache took 14 s
/// of every boot, holding up SystemUI and so the boot animation, for layers that
/// nearly always go through the composer HAL instead.
const BOOT_PROPS: &str = "ro.hw_timeout_multiplier=5\nro.surface_flinger.supports_background_blur=0\nservice.sf.prime_shader_cache=0\nservice.adb.listen_addrs=vsock:5555\n";
const NO_BLUETOOTH: &str = "  <unavailable-feature name=\"android.hardware.bluetooth\" />\n  <unavailable-feature name=\"android.hardware.bluetooth_le\" />\n";
/// No UWB either: the image declares it, but its HAL starts only on a port the emulator
/// gives it. With the feature declared, system_server's UwbService asks servicemanager
/// for the HAL every second for as long as it runs.
const NO_UWB: &str = "  <unavailable-feature name=\"android.hardware.uwb\" />\n";
/// Without this feature EthernetService never starts.
const ETHERNET: &str = "  <feature name=\"android.hardware.ethernet\" />\n";

/// A device's network settings, in the format of Android's IpConfigStore: a Java
/// DataOutputStream's ints and strings. A static address means no DHCP, which would
/// need raw packets and a server to answer them.
fn static_ip_config() -> Vec<u8> {
    let mut out = 3i32.to_be_bytes().to_vec();
    let text = |out: &mut Vec<u8>, s: &str| {
        out.extend_from_slice(&(s.len() as u16).to_be_bytes());
        out.extend_from_slice(s.as_bytes());
    };
    let [a, b, c, d] = net::ETH_ADDRESS;
    for s in ["ipAssignment", "STATIC", "linkAddress", &format!("{a}.{b}.{c}.{d}")] {
        text(&mut out, s);
    }
    out.extend_from_slice(&24i32.to_be_bytes());
    text(&mut out, "gateway");
    out.extend_from_slice(&0i32.to_be_bytes());
    out.extend_from_slice(&1i32.to_be_bytes());
    for s in ["10.0.2.2", "dns", "10.0.2.3", "proxySettings", "NONE", "id", net::ETH, "eos"] {
        text(&mut out, s);
    }
    out
}

/// Writes the static configuration where EthernetConfigStore looks. It prefers its
/// module's copy, which it makes on first read from the older place, so that copy
/// has to agree once a saved /data holds one.
fn seed_network_config(data: &crate::tmpfs::Tmpfs) {
    use crate::vfs::FileSystem;
    const AID_SYSTEM: u32 = 1000;
    let config = static_ip_config();
    let apex = "misc/apexdata/com.android.tethering/misc/ethernet";
    let keep_apex = apex.split('/').try_fold(1, |d, part| data.lookup(d, part).ok().flatten()).is_some();
    for dir in ["misc/ethernet"].into_iter().chain(keep_apex.then_some(apex)) {
        if let Some(ino) = block::put_bytes(data, &format!("{dir}/ipconfig.txt"), &config) {
            let _ = data.set_attr(ino, Some(0o600), Some((AID_SYSTEM, AID_SYSTEM)), None);
        }
    }
}

pub(super) const POLL: Duration = Duration::from_millis(200);
/// For sleeps every wakeup reaches directly (park.rs), and any other wait that looks
/// again by itself this often in case one doesn't.
pub(super) const IDLE: Duration = Duration::from_secs(2);
/// For sleeps that every wakeup, kicks included, reaches under the lock they look and
/// sleep under (futex waits, and the EVENTS waits of poll, select and epoll): nothing
/// can be lost, and this only bounds what a bug would cost. IDLE, two seconds, woke a
/// thousand sleeping threads a second for nothing.
pub(super) const BACKSTOP: Duration = Duration::from_secs(30);
/// Guest threads at once (each is a host thread; vCPUs are shared).
const MAX_THREADS: usize = 16384;

/// A C `int` syscall argument (fds, dirfds, pids): only the low 32 bits are
/// defined, so AT_FDCWD arrives as 0xffffff9c.
fn int(v: u64) -> i64 {
    v as u32 as i32 as i64
}

pub enum Ret {
    Value(i64),
    /// The syscall replaced the register state itself (execve, rt_sigreturn).
    NoReturn,
    /// The calling thread is gone (exit, exit_group).
    ExitThread,
}

pub struct Kernel {
    pub arch: Arch,
    pub vfs: Option<Arc<Vfs>>,
    pub hv: Arc<dyn Hypervisor>,
    pub phys: Arc<PhysMem>,
    pub kwin: KernelWindow,
    pub strace: bool,
    pub boot: Instant,
    timers: Arc<timers::TimerQueue>,
    procs: Mutex<HashMap<i32, Arc<Process>>>,
    next_id: AtomicI32,
    /// Serializes allocation; set once ids have wrapped around.
    id_wrapped: Mutex<bool>,
    /// Host threads running guest threads.
    live_threads: AtomicUsize,
    persist: Option<Persist>,
    pub(crate) pressure: pressure::Pressure,
    /// Where signal handlers return to without a vDSO: one page, the same in every
    /// process.
    sigpage: Arc<crate::mm::SharedObject>,
    /// The vDSO and its [vvar] page, the same in every process (arm64 only).
    vdso: Option<vdso::Vdso>,
    /// The vCPUs guest threads share.
    vcpus: Arc<vcpus::Pool>,
    futex: futex::Futexes,
    root_pid: AtomicI32,
    pub props: Arc<properties::Properties>,
    /// Loop and device-mapper devices.
    blocks: Arc<block::Blocks>,
    /// /proc/sys values.
    sysctl: sysctl::Sysctl,
    /// SELinux state and selinuxfs.
    selinux: Arc<selinux::Selinux>,
    /// Kernel-side socket services (kept alive here; looked up by name).
    _services: Vec<Arc<unix::Socket>>,
    /// virtio-gpu, when a renderer (or the fake backend) was handed in.
    /// None on a headless boot: no /dev/dri nodes.
    drm: Option<Arc<drm::Device>>,
    #[allow(dead_code)]
    gpu: Option<Arc<dyn crate::gpu::GpuBackend>>,
    /// The root process's wait status once it exits; zeroemu then exits.
    exit: (Mutex<Option<i32>>, Condvar),
}

fn cmdline_bytes(argv: &[String]) -> Vec<u8> {
    argv.iter().flat_map(|a| a.bytes().chain([0])).collect()
}

/// init's property service, answered inside the kernel.
struct PropertyService {
    kernel: std::sync::Weak<Kernel>,
}

impl unix::Service for PropertyService {
    fn handle(&self, buf: &mut Vec<u8>) -> Option<Vec<u8>> {
        let k = self.kernel.upgrade()?;
        properties::handle_request(&k.props, &k.futex, buf)
    }
}

/// The writable filesystems a device has after first-stage init, empty
/// apart from the basics (init itself is not run yet). Returns /dev.
/// Additions to a booted image, for development: files pushed into the
/// device (like adb push) and a shell command init runs once SurfaceFlinger
/// is up, its output on the terminal.
#[derive(Default)]
pub struct BootExtras {
    /// (guest path in a writable filesystem such as /data, contents)
    pub push: Vec<(String, Vec<u8>)>,
    pub run: Option<String>,
    /// Where /data is kept between boots, if it is.
    pub data: Option<DataImage>,
    /// The device has a network.
    pub network: bool,
    /// The IANA time zone Android is set to at every boot, over the one it saved (an
    /// AVD's, the Android Emulator's host zone): None leaves Android's own.
    pub time_zone: Option<String>,
}

pub struct DataImage {
    pub path: std::path::PathBuf,
    /// Start empty, whatever the file holds.
    pub wipe: bool,
    /// Stop when another zeroemu has the file, rather than boot a /data that won't be
    /// kept: zeroemu.app, whose user would never see the warning that it isn't.
    pub stop_if_in_use: bool,
    /// The device (src/devices.rs) whose /data this is: it must still be there as /data
    /// is locked, which is done holding its claim (devices::Device::claim), the lock
    /// zeroemu.app's list holds as it deletes one. Without that, a device deleted as
    /// this boot started would have its /data saved again when it stopped.
    pub device: Option<crate::devices::Device>,
}

/// What a device keeps between boots: its /data and /metadata, in one host file.
/// These live in memory. The file is read at boot and written at exit, and written
/// whole, then renamed over the old one, so a failure leaves the last good one. In
/// between, checkpoints of them go to a log beside it (see checkpoint.rs).
struct Persist {
    path: std::path::PathBuf,
    trees: Vec<(&'static str, Arc<crate::tmpfs::Tmpfs>)>,
    /// Held for as long as this process may write the file.
    lock: Option<std::fs::File>,
    cache: Arc<crate::pagecache::PageCache>,
    /// Where checkpoints go, once there is a log (`load`, `start_checkpoints`).
    checkpoints: Option<checkpoint::Checkpoints>,
    /// No more checkpoints: the exit's save has begun.
    stopping: AtomicBool,
    /// The log beside the file is to be left as it is: it couldn't be read, or isn't
    /// zeroemu's, so no checkpoints go there this time.
    keep_log: bool,
}

impl Persist {
    /// The trees' structure, padded to a page, then the pages of their files.
    const MAGIC: &'static [u8] = b"zeroemu data 2\n";
    /// The same, written under the project's old name.
    const MAGIC_LEGACY: &'static [u8] = b"droidrt data 2\n";
    /// Pages in among the structure, as the first versions wrote (under the old name).
    const MAGIC_V1: &'static [u8] = b"droidrt data 1\n";

    /// `<file><suffix>`: added to the name, so never the name itself, whatever it is.
    fn beside(&self, suffix: &str) -> std::path::PathBuf {
        let mut s = self.path.clone().into_os_string();
        s.push(suffix);
        s.into()
    }

    /// Takes the file for this process, or says that another has it. Whatever a previous
    /// one left half written goes now: only a holder of the lock can be writing one.
    fn lock(&mut self) -> std::io::Result<bool> {
        // A bare file name's parent is "", which is the current directory, and which
        // create_dir_all takes and read_dir doesn't.
        let dir = self.path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
        std::fs::create_dir_all(dir)?;
        let Some(mut lock) = crate::devices::lock_file(&self.beside(".lock"))? else { return Ok(false) };
        // Who has it, for the list to bring that zeroemu's window forward.
        {
            use std::io::{Seek, Write};
            let _ = lock.set_len(0).and_then(|()| lock.rewind()).and_then(|()| writeln!(lock, "{}", std::process::id()));
        }
        self.lock = Some(lock);
        // Not being able to look is no reason not to keep /data.
        if let (Ok(entries), Some(name)) = (std::fs::read_dir(dir), self.path.file_name().and_then(|n| n.to_str())) {
            let prefix = format!("{name}.");
            for entry in entries.flatten() {
                // Only what `save` names <file>.<pid>.new, and a new log <file>.log.<pid>.new
                // (checkpoint::Checkpoints::start): others may be anybody's.
                let file = entry.file_name();
                let rest = file.to_str().and_then(|f| f.strip_prefix(&prefix));
                let (log, rest) = match rest.and_then(|f| f.strip_prefix("log.")) {
                    Some(r) => (true, Some(r)),
                    None => (false, rest),
                };
                let pid = rest.and_then(|f| f.strip_suffix(".new"));
                // A staged log only if it says it is one: the name alone could be another
                // image's, given with --data.
                if pid.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) && (!log || checkpoint::owner(&entry.path()).is_ok_and(|o| o == checkpoint::Owner::Zeroemu)) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        Ok(true)
    }

    /// Nothing changes unless all of it works. From the newest checkpoint in the log, if
    /// there is one of this file: zeroemu didn't get to save /data at its exit.
    fn load(&mut self) -> std::io::Result<u64> {
        use std::io::{Read, Seek};
        let file = match std::fs::File::open(&self.path) {
            Ok(f) => Some(f),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let size = file.as_ref().map(|f| f.metadata().map(|m| m.len())).transpose()?.unwrap_or(0);
        let log = checkpoint::log_path(&self.path);
        // Trouble with the log is never trouble with the file, which is what /data is then,
        // and the log is never written over: it may only need a look, or the disk may.
        let found = match checkpoint::open_log(&log, true) {
            Ok((checkpoint::Owner::Nobody, _)) => None,
            Ok((checkpoint::Owner::Zeroemu, Some(opened))) => match checkpoint::identity(file.as_ref()).and_then(|base| Ok(checkpoint::read(opened, base, size, &self.trees)?.map(|f| (base, f)))) {
                Ok(found) => found,
                Err(e) => {
                    let what = match checkpoint::set_aside(&log) {
                        Ok(aside) => format!("it is kept as {}", aside.display()),
                        Err(_) => {
                            self.keep_log = true;
                            "it is left as it is, and there are no checkpoints this time".to_string()
                        }
                    };
                    eprintln!("zeroemu: {}: {e}; /data is as it was saved instead, and {what}", log.display());
                    None
                }
            },
            Ok(_) => {
                eprintln!("zeroemu: {}: isn't a log of zeroemu's, so it is left alone, and there are no checkpoints of /data this time", log.display());
                self.keep_log = true;
                None
            }
            Err(e) => {
                eprintln!("zeroemu: {}: {e}; it is left as it is, /data is as it was saved, and there are no checkpoints this time", log.display());
                self.keep_log = true;
                None
            }
        };
        if let Some((base, found)) = found {
            let taken = found.taken();
            let store = self.cache.store();
            match checkpoint::Checkpoints::resume(log.clone(), base, found, store) {
                Ok((checkpoints, trees)) => {
                    if let Some(file) = file {
                        store.set_image(file);
                    }
                    for ((_, tree), mut saved) in self.trees.iter().zip(trees) {
                        tree.prepare_kept(&mut saved, store)?;
                        tree.install(saved);
                    }
                    self.checkpoints = Some(checkpoints);
                    let ago = wall_secs().saturating_sub(taken);
                    let ago = if ago < 120 { format!("{ago} s") } else if ago < 7200 { format!("{} min", ago / 60) } else { format!("{} h", ago / 3600) };
                    eprintln!("zeroemu: {}: zeroemu didn't stop cleanly last time; /data is as its last checkpoint had it, {ago} ago", self.path.display());
                    return Ok(size);
                }
                Err(e) => {
                    eprintln!("zeroemu: {}: {e}; it is left as it is, /data is as it was saved, and there are no checkpoints this time", log.display());
                    self.keep_log = true;
                }
            }
        }
        let Some(file) = file else { return Err(std::io::ErrorKind::NotFound.into()) };
        let mut r = std::io::BufReader::with_capacity(1 << 20, &file);
        let mut magic = vec![0; Self::MAGIC.len()];
        r.read_exact(&mut magic)?;
        if magic == Self::MAGIC_V1 {
            let mut read = Vec::new();
            for (_, tree) in &self.trees {
                read.push(tree.read_saved_v1(&mut r)?);
            }
            for ((_, tree), saved) in self.trees.iter().zip(read) {
                tree.install(saved);
            }
            return Ok(size);
        }
        if magic != Self::MAGIC && magic != Self::MAGIC_LEGACY {
            return Err(std::io::Error::other("not a zeroemu data file"));
        }
        let (mut read, mut ordinal) = (Vec::new(), 0);
        for (_, tree) in &self.trees {
            read.push(tree.read_saved(&mut r, &mut ordinal)?);
        }
        let data_start = r.stream_position()?.next_multiple_of(PAGE);
        if data_start.saturating_add(ordinal.saturating_mul(PAGE)) > size {
            return Err(std::io::Error::other("the file is cut short"));
        }
        drop(r);
        let mut whole = |at: u64, page: &mut [u8]| {
            let mut f = &file;
            f.seek(std::io::SeekFrom::Start(at))?;
            f.read_exact(page)
        };
        for ((_, tree), saved) in self.trees.iter().zip(read.iter_mut()) {
            tree.prepare(saved, data_start, &mut whole)?;
        }
        self.cache.store().set_image(file);
        for ((_, tree), saved) in self.trees.iter().zip(read) {
            tree.install(saved);
        }
        Ok(size)
    }

    /// A new log for checkpoints, unless `load` goes on with the last one, taken against
    /// the file as it is now.
    fn start_checkpoints(&mut self) {
        if self.checkpoints.is_some() || self.keep_log || checkpoint::interval().is_none() {
            return;
        }
        let base = std::fs::File::open(&self.path).ok();
        let log = checkpoint::log_path(&self.path);
        match checkpoint::identity(base.as_ref()).and_then(|base| checkpoint::Checkpoints::start(log.clone(), base, self.cache.store())) {
            Ok(c) => self.checkpoints = Some(c),
            Err(e) => eprintln!("zeroemu: {}: {e}; /data is only saved at exit", log.display()),
        }
    }

    /// The contents' size, and whether the new name is known to have reached the disk:
    /// until it has, a power cut may bring back the old file, and the log of it is still
    /// wanted.
    fn save(&self) -> std::io::Result<(u64, bool)> {
        use std::io::{Seek, Write};
        let new = self.beside(&format!(".{}.new", std::process::id()));
        let saved = (|| {
            let file = std::fs::File::create(&new)?;
            let mut w = std::io::BufWriter::with_capacity(1 << 20, file);
            w.write_all(Self::MAGIC)?;
            let mut pages = Vec::new();
            for (_, tree) in &self.trees {
                tree.save(&mut w, &mut pages)?;
            }
            let at = w.stream_position()?;
            w.write_all(&vec![0; (at.next_multiple_of(PAGE) - at) as usize])?;
            let contents = crate::tmpfs::Tmpfs::write_saved_pages(&mut w, &pages)?;
            w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
            std::fs::rename(&new, &self.path)?;
            Ok((contents, checkpoint::sync_dir(&self.path).is_ok()))
        })();
        if saved.is_err() {
            let _ = std::fs::remove_file(&new);
        }
        saved
    }
}

fn apply_extras(v: &Vfs, dev: &crate::tmpfs::Tmpfs, extras: &BootExtras) -> Result<(), String> {
    let put = |path: &str, data: &[u8]| -> Result<(), String> {
        let fail = |e: i64| format!("--push {path}: errno {e}");
        let (parent, name) = path.rsplit_once('/').filter(|(_, n)| !n.is_empty()).ok_or(format!("--push {path}: not a file path"))?;
        let mut dir = v.resolve("/", "/", true).map_err(fail)?;
        for part in parent.split('/').filter(|p| !p.is_empty()) {
            if v.resolve(&dir.path, part, true).is_err() {
                v.mkdir(&dir, part, 0o755).map_err(fail)?;
            }
            dir = v.resolve(&dir.path, part, true).map_err(fail)?;
        }
        let node = match v.resolve(&dir.path, name, true) {
            Ok(n) => n,
            Err(_) => v.create(&dir, name, crate::vfs::S_IFREG | 0o755, 0).map_err(fail)?,
        };
        let file = v.mem_file(&node).ok_or(format!("--push {path}: not on a writable filesystem"))?;
        file.truncate(0).map_err(fail)?;
        file.write_at(0, data).map(|_| ()).map_err(fail)
    };
    for (path, data) in &extras.push {
        put(path, data)?;
    }
    let Some(cmd) = &extras.run else { return Ok(()) };
    // Its output goes to /dev/kmsg, which zeroemu prints.
    put("/data/local/tmp/.zeroemu-run.sh", format!("exec >/dev/kmsg 2>&1\n{cmd}\n").as_bytes())?;
    let rc = v.resolve("/", "/system/etc/init/hw/init.rc", true).map_err(|e| format!("init.rc: errno {e}"))?;
    let mut text = String::from_utf8_lossy(&v.read_all(&rc).map_err(|e| format!("init.rc: errno {e}"))?).into_owned();
    text += "\n# Added by zeroemu --run.\nservice zeroemu_run /system/bin/sh /data/local/tmp/.zeroemu-run.sh\n    user root\n    group root\n    seclabel u:r:shell:s0\n    stdio_to_kmsg\n    oneshot\n    disabled\n\non property:init.svc.surfaceflinger=running\n    start zeroemu_run\n";
    dev.write_file(".zeroemu/init.rc", 0o644, &text);
    let src = v.resolve("/", "/dev/.zeroemu/init.rc", true).map_err(|e| format!("init.rc copy: errno {e}"))?;
    v.bind(&src, &rc, false).map_err(|e| format!("init.rc bind: errno {e}"))
}

/// What first-stage init leaves for the second stage beyond the partitions
/// zeroemu already mounted: a writable /metadata, and an fstab describing the
/// mounts that exist (bound over the vendor's, which names virtio disks
/// zeroemu has no reason to emulate), so `mount_all` has nothing to wait for.
fn first_stage_mounts(v: &Vfs, metadata: &Arc<crate::tmpfs::Tmpfs>, dev: &crate::tmpfs::Tmpfs, partitions: &[String]) {
    if let Ok(node) = v.resolve("/", "/metadata", true) {
        let sb = v.new_super(metadata.clone(), "tmpfs", None, 0, "mode=0755");
        let _ = v.mount_at(&node, sb, 0);
    }
    // The host's adb key, as /adb_keys: outside /data, so it doesn't expire or depend on
    // what a saved /data holds. This overlays the image's link to its own (empty) file.
    dev.write_file(".zeroemu/adb_keys", 0o644, "");
    if let (Ok(src), Ok(target)) = (v.resolve("/", "/dev/.zeroemu/adb_keys", true), v.resolve("/", "/adb_keys", false)) {
        let _ = v.bind(&src, &target, false);
        if let Some(file) = v.mem_file(&src) {
            adb::set_key_file(file);
        }
    }
    let Ok(hw_fstab) = v.resolve("/", "/vendor/etc/fstab.ranchu", true) else { return };
    let mut fstab = String::from("# Written by zeroemu, which plays first-stage init.\n");
    for (name, mountpoint) in crate::android::PARTITIONS {
        if partitions.iter().any(|p| p == name) {
            fstab += &format!("{name} {mountpoint} erofs ro wait,logical,first_stage_mount\n");
        }
    }
    fstab += "tmpfs /metadata tmpfs nosuid,nodev,noatime,mode=0755 first_stage_mount\n";
    dev.write_file(".zeroemu/fstab.ranchu", 0o644, &fstab);
    if let Ok(src) = v.resolve("/", "/dev/.zeroemu/fstab.ranchu", true) {
        let _ = v.bind(&src, &hw_fstab, false);
    }
}

/// Runs cutout.sh for the hole and corners of the phone the device looks like, which
/// zeroemu sets in a property (vsock::set_cutout): each time zygote starts, as Android
/// forgets them with it, and each time they change. As root, which is who may make an
/// overlay. Android 14 before its QPR2 takes no restart_period under 5, and keeps init's 5
/// seconds: a change made while the script runs waits that long there.
const CUTOUT_RC: &str = "# zeroemu: the camera's hole and the screen's corners.
service zeroemu_cutout /system/bin/sh /vendor/odm/etc/zeroemu_cutout.sh
    user root
    group root
    seclabel u:r:shell:s0
    stdio_to_kmsg
    restart_period 0
    oneshot
    disabled

on property:init.svc.zygote=running && property:vendor.zeroemu.cutout=*
    restart zeroemu_cutout
";

/// Adds BOOT_PROPS and `props` (lines of name=value) to the ODM partition's build.prop,
/// which init reads after the vendor's so they override it, and `init_rc` and CUTOUT_RC,
/// with the script that runs, as an init script of the ODM's, which init reads after
/// init.rc and the system's, system_ext's and vendor's (LoadBootScripts,
/// system/core/init/init.cpp), so its actions for a trigger run after theirs; the
/// product's come later still. The image is read-only, so a copy of that (small)
/// directory goes over it. /odm/etc is a link to here.
fn add_boot_props(v: &mut Vfs, phys: &Arc<PhysMem>, props: &str, init_rc: &str) {
    const DIR: &str = "/vendor/odm/etc";
    fn copy(v: &Vfs, to: &crate::tmpfs::Tmpfs, from: &str, rel: &str, props: &str) -> Result<(), i64> {
        let dir = v.resolve("/", from, true)?;
        for e in v.readdir(&dir)? {
            if e.name == "." || e.name == ".." {
                continue;
            }
            let (path, rel) = (format!("{from}/{}", e.name), format!("{rel}{}", e.name));
            let node = v.resolve("/", &path, false)?;
            let st = v.stat(&node)?;
            if st.mode & crate::vfs::S_IFMT == crate::vfs::S_IFDIR {
                to.mkdir_p(&rel, st.mode & 0o7777);
                copy(v, to, &path, &format!("{rel}/"), props)?;
            } else {
                let content = v.read_all(&node)?;
                let mut text = String::from_utf8_lossy(&content).into_owned();
                if rel == "build.prop" {
                    text.push_str(BOOT_PROPS);
                    text.push_str(props);
                    // For debugging: ZEROEMU_PROPS="ro.lmk.debug=true other=1".
                    for prop in std::env::var("ZEROEMU_PROPS").unwrap_or_default().split_whitespace() {
                        text.push_str(prop);
                        text.push('\n');
                    }
                }
                to.write_file(&rel, st.mode & 0o7777, &text);
            }
        }
        Ok(())
    }
    let etc = crate::tmpfs::Tmpfs::new(phys.clone(), 0o755);
    match copy(v, &etc, DIR, "", props) {
        Ok(()) => {
            etc.mkdir_p("init", 0o755);
            etc.write_file("init/zeroemu.rc", 0o644, &format!("{init_rc}{CUTOUT_RC}"));
            etc.write_file("zeroemu_cutout.sh", 0o644, include_str!("cutout.sh"));
            v.mount(DIR, etc)
        }
        Err(e) => eprintln!("zeroemu: {DIR}: errno {e}: boot properties not set"),
    }
}

fn mount_tmpfs(vfs: &mut Vfs, phys: &Arc<PhysMem>) -> (Arc<crate::tmpfs::Tmpfs>, Arc<crate::tmpfs::Tmpfs>) {
    use crate::tmpfs::Tmpfs;
    use crate::vfs::FileSystem;
    let dev = Tmpfs::new(phys.clone(), 0o755);
    let dev_handle = dev.clone();
    // Modes and owners as ueventd.rc has them (perm::device_node). /dev/kmsg has no
    // line there, so it's ueventd's default: services that log to it get it from init.
    for (name, rdev, mode) in [("null", 0x103, 0o666), ("zero", 0x105, 0o666), ("random", 0x108, 0o666), ("urandom", 0x109, 0o666), ("kmsg", 0x10b, 0o600), ("ptmx", 0x502, 0o666)] {
        dev.create(1, name, 0o020000 | mode, rdev).expect("tmpfs /dev");
    }
    for (name, rdev) in binder::DEVICES {
        dev.create(1, name, 0o020666, rdev).expect("tmpfs /dev");
    }
    // Not in ueventd.rc either: vold opens it as root.
    dev.create(1, "fuse", 0o020600, fuse::rdev()).expect("tmpfs /dev");
    dev.mkdir_p("socket", 0o755);
    dev.mkdir_p("pts", 0o755);
    let input = dev.mkdir_p("input", 0o755);
    for (name, rdev) in evdev::nodes() {
        perm::device_node(&*dev, input, name, 0o020660, rdev, (0, perm::AID_INPUT)).expect("tmpfs /dev");
    }
    vfs.mount("/dev", dev);
    let pts = Tmpfs::with_type(phys.clone(), 0o755, "devpts");
    pts.create(1, "ptmx", 0o020000, 0x502).expect("devpts");
    vfs.mount("/dev/pts", pts);
    let data = Tmpfs::new(phys.clone(), 0o771);
    if let Some(cache) = vfs.page_cache() {
        data.set_pager(cache.clone());
    }
    data.mkdir_p("local/tmp", 0o771);
    data.mkdir_p("system", 0o775);
    vfs.mount("/data", data.clone());
    vfs.mount("/tmp", Tmpfs::new(phys.clone(), 0o1777));
    vfs.mount("/mnt", Tmpfs::new(phys.clone(), 0o755));
    vfs.mount("/cache", Tmpfs::new(phys.clone(), 0o770));
    // sysfs: what bionic's sysconf and friends read. (selinuxfs is mounted
    // over /sys/fs/selinux once the kernel exists: it reads the policy lazily.)
    let sys = Tmpfs::with_type(phys.clone(), 0o755, "sysfs");
    for f in ["online", "possible", "present"] {
        sys.write_file(&format!("devices/system/cpu/{f}"), 0o444, &format!("{}\n", cpu_list()));
    }
    sys.write_file("devices/system/cpu/kernel_max", 0o444, "63\n");
    for d in ["fs/cgroup", "fs/bpf", "fs/pstore", "fs/fuse/connections", "kernel/tracing", "kernel/debug", "kernel/config", "class", "bus", "block", "dev/char", "dev/block", "module"] {
        sys.mkdir_p(d, 0o755);
    }
    vfs.mount("/sys", sys);
    (dev_handle, data)
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(v) = &self.vfs {
            v.ns_leave(*self.mnt_ns.get_mut());
        }
    }
}

pub struct Process {
    pub pid: i32,
    pub ppid: AtomicI32,
    mm: Mutex<Option<AddressSpace>>,
    pub files: Mutex<FdTable>,
    pub cwd: Mutex<String>,
    pub exe: Mutex<String>,
    /// argv, NUL-separated, for /proc/<pid>/cmdline.
    pub cmdline: Mutex<Vec<u8>>,
    sig: Mutex<Actions>,
    threads: Mutex<Vec<Arc<Thread>>>,
    children: Mutex<Vec<i32>>,
    child_cv: park::WaitQueue,
    /// Wait status once the process is a zombie.
    status: Mutex<Option<i32>>,
    /// Set by exit_group / a fatal signal: the status the process will report.
    exiting: Mutex<Option<i32>>,
    /// Process-directed pending signals.
    pending: signal::Pending,
    timers: Mutex<timers::ProcTimers>,
    mm_taker: AtomicI32,
    files_taker: AtomicI32,
    knobs: Mutex<procfs::Knobs>,
    pub creds: Mutex<creds::Creds>,
    /// Process group, session, limits, and other process-wide control state.
    pub attrs: Mutex<control::ProcAttrs>,
    /// SELinux context (and the one before the last execve).
    pub sec: selinux::ProcSec,
    /// Its mount namespace (vfs.rs).
    pub mnt_ns: AtomicU32,
    /// Where that namespace is, to leave it when this process is gone.
    vfs: Option<Arc<Vfs>>,
    /// umask(2): permission bits new files, directories and sockets lack.
    pub umask: AtomicU32,
    /// CPU time of its threads that are gone, and of the children it has reaped, in ns.
    pub cpu_gone: AtomicU64,
    pub cpu_children: AtomicU64,
    /// When it was made: guest CLOCK_MONOTONIC, ns.
    pub started_ns: u64,
    /// The thread past execve's point of no return, or 0: two threads that both
    /// get there would otherwise each wait for the other to go.
    pub exec_tid: AtomicI32,
    /// Twice the number of execves it has done, counted under the `mm` lock: odd
    /// from when an execve starts publishing its credentials until its new image
    /// is in place. process_vm checks a target's permissions at an even count,
    /// then stops if the count moves (a seqlock).
    pub execs: AtomicU64,
}

pub struct Thread {
    pub tid: i32,
    pub proc: Arc<Process>,
    last_fault: Mutex<Option<FaultRegs>>,
    /// Where it sleeps, for a kick to wake it (park.rs).
    parker: Arc<park::Parker>,
    /// The signals an rt_sigtimedwait is waiting for: they are blocked, so
    /// sending one kicks nobody else's way.
    sigwait_set: AtomicU64,
    clear_child_tid: AtomicU64,
    mask: AtomicU64,
    /// Mask to restore after a sigsuspend once its handler returns.
    saved_mask: signal::SavedMask,
    pending: signal::Pending,
    altstack: Mutex<(u64, u64, i32)>,
    kick: Mutex<Option<Arc<dyn Kick>>>,
    dying: AtomicBool,
    /// comm, prctl state, scheduling attributes.
    pub attrs: Mutex<control::ThreadAttrs>,
    /// Where it sleeps in wait::EVENTS, once it runs.
    event_slot: AtomicUsize,
    /// sched::CpuGroup, kept here for its readers on every guest entry.
    cpu_group: AtomicU8,
    /// hv::Urgency as computed from the attributes and the group.
    urgency: AtomicU8,
    /// SELinux exec/fscreate/keycreate/sockcreate contexts.
    pub sec: selinux::ThreadSec,
    /// The syscall in progress, for thread dumps.
    in_syscall: InSyscall,
    /// The host thread it runs on, once it does, for its CPU time.
    host: std::sync::OnceLock<crate::hv::HostThread>,
    /// Asked to give its vCPU back the next time it blocks (vcpus::Pool::reclaim).
    give_back: AtomicBool,
    /// In guest code on its vCPU, kept only while cores are gated (vcpus::Cores): the
    /// first in line for a core stops only holders that are, as a kick hurries no other
    /// to the door.
    in_guest: AtomicBool,
    /// In guest code, or on its way in, whether cores are gated or not: a pause for a
    /// checkpoint waits until no thread is (vcpus::Pool::pause).
    entering: AtomicBool,
    /// Its place on the futex queues, where a kick finds it asleep in a futex wait.
    futex: Arc<futex::Waiter>,
    /// A descriptor table of its own: cloned without CLONE_FILES. Bionic's
    /// crash handler makes such a thread and closes everything in it.
    own_files: Option<Arc<Mutex<FdTable>>>,
}

/// ZEROEMU_SYSCOUNT=1: what threads have called since the last thread dump, and what
/// came of it: (tid, number, an error, or 0, or 1 for more) -> times. Finds a thread in
/// a loop.
static SYSCALL_COUNTS: std::sync::LazyLock<Option<Mutex<HashMap<(i32, u64, i64), u64>>>> =
    std::sync::LazyLock::new(|| (std::env::var("ZEROEMU_SYSCOUNT").as_deref() == Ok("1")).then(Mutex::default));

/// With ZEROEMU_SYSCOUNT too: every exit from the guest since the last thread dump, by
/// kind (syscall, page fault, kick, anything else), and the time page faults took.
static EXITS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static FAULT_NS: AtomicU64 = AtomicU64::new(0);
static EXITS_SINCE: Mutex<Option<Instant>> = Mutex::new(None);

/// Where a thread entered the kernel: what a thread dump prints for it. The
/// registers for its backtrace are read only under ZEROEMU_DUMP (they cost a
/// trip to the hypervisor on every syscall).
#[derive(Clone, Copy)]
struct SyscallSnap {
    nr: u64,
    args: [u64; 6],
    pc: u64,
    lr: u64,
    fp: u64,
    /// When it entered: the guest's CLOCK_MONOTONIC, ns.
    since: u64,
}

/// The syscall a thread is in, written by the thread on every syscall and read by
/// others only for thread dumps and /proc. A sequence count
/// rather than a lock, as Linux's seqcount_t (include/linux/seqlock.h), so the
/// thread itself never waits or takes a lock for it: `seq` is a multiple of 4 while
/// the thread is out of syscalls, one more while it writes the fields, and two more
/// while it is in a syscall and they hold.
#[derive(Default)]
struct InSyscall {
    seq: AtomicU64,
    nr: AtomicU64,
    args: [AtomicU64; 6],
    pc: AtomicU64,
    lr: AtomicU64,
    fp: AtomicU64,
    since: AtomicU64,
}

impl InSyscall {
    /// Only ever called by its own thread, the one writer.
    fn enter(&self, snap: &SyscallSnap) {
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq + 1, Ordering::Relaxed);
        // Readers that see these fields see the odd count too.
        std::sync::atomic::fence(Ordering::Release);
        self.nr.store(snap.nr, Ordering::Relaxed);
        for (a, &v) in self.args.iter().zip(&snap.args) {
            a.store(v, Ordering::Relaxed);
        }
        self.pc.store(snap.pc, Ordering::Relaxed);
        self.lr.store(snap.lr, Ordering::Relaxed);
        self.fp.store(snap.fp, Ordering::Relaxed);
        self.since.store(snap.since, Ordering::Relaxed);
        self.seq.store(seq + 2, Ordering::Release);
    }

    fn leave(&self) {
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq + 2, Ordering::Release);
    }

    /// Ok(None) out of syscalls, Err while it is entering one or has just left
    /// the one it read.
    fn read(&self) -> Result<Option<SyscallSnap>, ()> {
        let seq = self.seq.load(Ordering::Acquire);
        match seq % 4 {
            0 => return Ok(None),
            2 => {}
            _ => return Err(()),
        }
        let load = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let snap = SyscallSnap { nr: load(&self.nr), args: self.args.each_ref().map(load), pc: load(&self.pc), lr: load(&self.lr), fp: load(&self.fp), since: load(&self.since) };
        std::sync::atomic::fence(Ordering::Acquire);
        if self.seq.load(Ordering::Relaxed) != seq {
            return Err(());
        }
        Ok(Some(snap))
    }
}

/// ZEROEMU_DUMP=<secs>: every that many seconds, print every guest thread,
/// the syscall it is in, and its backtrace (for diagnosing hangs). SIGUSR1
/// prints one dump any time, without backtraces unless this is set.
#[cfg(unix)]
fn dump_signal() -> libc::sigset_t {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGUSR1);
        set
    }
}

/// Wakeups since last asked, for ZEROEMU_GPU_STATS.
/// The guest's CLOCK_MONOTONIC now, in nanoseconds.
pub(crate) fn monotonic_ns() -> u64 {
    evdev::since_boot().as_nanos() as u64
}

/// What the guest holds of the GPU, for ZEROEMU_GPU_STATS.
pub fn gpu_stats() -> Option<String> {
    drm::stats()
}

pub fn wakeup_stats(over: Duration) -> String {
    static LAST: Mutex<(u64, u64, u64)> = Mutex::new((0, 0, 0));
    let (plain, keyed, wakes) =
        (wait::BUMPS_PLAIN.load(Ordering::Relaxed), wait::BUMPS_KEYED.load(Ordering::Relaxed), wait::WAKES.load(Ordering::Relaxed));
    let mut last = LAST.lock().unwrap();
    let secs = over.as_secs_f64().max(0.001);
    let s = format!(
        "bumps {:.0}/s plain, {:.0}/s keyed, waking {:.0} threads/s",
        (plain - last.0) as f64 / secs,
        (keyed - last.1) as f64 / secs,
        (wakes - last.2) as f64 / secs
    );
    *last = (plain, keyed, wakes);
    static MADE_LAST: AtomicU64 = AtomicU64::new(0);
    static WAITED_LAST: AtomicU64 = AtomicU64::new(0);
    let (made, waited) = (vcpus::MADE.load(Ordering::Relaxed), vcpus::WAITED.load(Ordering::Relaxed));
    let pool = vcpus::MAIN.get().and_then(|p| p.upgrade());
    let (used, asleep, max) = pool.as_ref().map_or((0, 0, 0), |p| p.usage());
    let s = format!(
        "{s}, {:.0} vCPUs made/s, {used} of {max} in use ({asleep} asleep), {:.0} waits for one/s",
        (made - MADE_LAST.swap(made, Ordering::Relaxed)) as f64 / secs,
        (waited - WAITED_LAST.swap(waited, Ordering::Relaxed)) as f64 / secs
    );
    // Only when Android has fewer cores than the host, as only then are they gated.
    static CORE_WAITS_LAST: AtomicU64 = AtomicU64::new(0);
    let s = match pool.and_then(|p| p.cores_usage()) {
        Some((used, line, n, waits)) => format!(
            "{s}, cores {used} of {n} in use ({line} in line), {:.0} waits for one/s",
            // Saturating: the count is the pool's, and a new boot's pool starts again.
            waits.saturating_sub(CORE_WAITS_LAST.swap(waits, Ordering::Relaxed)) as f64 / secs
        ),
        None => s,
    };
    let top = wait::top_wakers(4);
    if top.is_empty() {
        return s;
    }
    let named: Vec<String> = top.iter().map(|(k, e, w)| format!("{k:#x} {:.0}/s woke {:.1}", *e as f64 / secs, *w as f64 / (*e).max(1) as f64)).collect();
    format!("{s} (most: {})", named.join(", "))
}

/// SIGINT, SIGTERM and SIGHUP (the terminal going), when a device has something to
/// save before it goes.
#[cfg(unix)]
fn exit_signals() -> libc::sigset_t {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGHUP);
        set
    }
}

/// Whether those are held, which leaves it to a thread here to act on them.
static EXIT_SIGNALS_HELD: AtomicBool = AtomicBool::new(false);

/// The user is logging off, or the PC shutting down.
#[cfg(windows)]
static SESSION_ENDING: AtomicBool = AtomicBool::new(false);

/// Whether they are: nothing may wait for them then, nor open.
pub fn session_ending() -> bool {
    #[cfg(windows)]
    return SESSION_ENDING.load(Ordering::Acquire);
    #[cfg(not(windows))]
    false
}

/// What Windows has instead: it calls `asked` on a thread of its own.
#[cfg(windows)]
mod console {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, RegisterClassW, WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW,
    };
    use windows_sys::core::BOOL;

    static EXIT: OnceLock<Box<dyn Fn(i32) + Send + Sync>> = OnceLock::new();

    unsafe extern "system" fn asked(event: u32) -> BOOL {
        static SAVING: AtomicBool = AtomicBool::new(false);
        // As the signals they stand for: SIGINT, or SIGHUP for the console closing.
        let pressed = matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT);
        let sig = if pressed { 2 } else { 1 };
        let again = SAVING.swap(true, Ordering::AcqRel);
        if again && pressed {
            super::trace::flush();
            std::process::exit(128 + sig);
        }
        if !again && let Some(exit) = EXIT.get() {
            exit(sig);
        }
        // Windows ends the process once this returns, except for Ctrl-C, and in about
        // five seconds if it doesn't: time for the save, which ends the process itself.
        while !pressed {
            std::thread::park();
        }
        1
    }

    pub fn on_exit(exit: impl Fn(i32) + Send + Sync + 'static) {
        if EXIT.set(Box::new(exit)).is_ok() {
            unsafe { SetConsoleCtrlHandler(Some(asked), 1) };
            std::thread::spawn(watch_session);
        }
    }

    /// The user logging off or the PC shutting down, which a program that uses windows
    /// at all is told of through one, not as a console event. A hidden window of its own,
    /// so that a headless boot hears it too, and so that the device's window is free to
    /// close while this one has Windows wait.
    fn watch_session() {
        let class: Vec<u16> = "zeroemu-session".encode_utf16().chain([0]).collect();
        unsafe {
            let module = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSW { lpfnWndProc: Some(on_session), hInstance: module, lpszClassName: class.as_ptr(), ..std::mem::zeroed() };
            RegisterClassW(&wc);
            let none = std::ptr::null_mut();
            if CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 0, 0, none, none, module, std::ptr::null()).is_null() {
                eprintln!("zeroemu: /data won't be saved if you log off: {}", std::io::Error::last_os_error());
                return;
            }
            let mut m: MSG = std::mem::zeroed();
            while GetMessageW(&mut m, none, 0, 0) > 0 {
                DispatchMessageW(&m);
            }
        }
    }

    unsafe extern "system" fn on_session(win: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match message {
            WM_QUERYENDSESSION => {
                let why: Vec<u16> = "Saving the device's data".encode_utf16().chain([0]).collect();
                unsafe { ShutdownBlockReasonCreate(win, why.as_ptr()) };
                1
            }
            // Something else stopped it.
            WM_ENDSESSION if wp == 0 => {
                unsafe { ShutdownBlockReasonDestroy(win) };
                0
            }
            // Windows ends the process once this returns: the save does before that.
            WM_ENDSESSION => {
                super::SESSION_ENDING.store(true, Ordering::Release);
                if let Some(exit) = EXIT.get() {
                    exit(1);
                }
                loop {
                    std::thread::park();
                }
            }
            _ => unsafe { DefWindowProcW(win, message, wp, lp) },
        }
    }
}

/// Holds those signals for `start`'s thread. As `reserve_dump_signal`.
pub fn reserve_exit_signals() {
    EXIT_SIGNALS_HELD.store(true, Ordering::Relaxed);
    #[cfg(unix)]
    unsafe {
        libc::pthread_sigmask(libc::SIG_BLOCK, &exit_signals(), std::ptr::null_mut());
    }
}

/// Prints Android's log from W rather than I unless ZEROEMU_LOG says otherwise, and
/// zeroemu's notes for its developers not at all: for a boot, whose log is long. For
/// zeroemu.app, only init's own (/dev/kmsg, a few hundred lines a boot, which say why
/// init gives up on a crashing service): its output goes to a file that nobody
/// watches, which the rest would grow by thousands of lines a minute, even at E, and
/// `adb logcat` has the rest. Before anything is printed.
pub fn quiet_logs(app: bool) {
    logd::set_default_level(if app { logd::SILENT } else { logd::WARN }, logd::WARN);
}

/// What the guest asked reboot(2) to restart into, which ends the boot (zeroemu doesn't
/// boot again): "" for a plain restart, else RESTART2's argument, such as
/// "userrequested" for Restart in Android's power menu, or "bootloader" from init's
/// InitFatalReboot (system/core/init/reboot_utils.cpp) when a critical service keeps
/// crashing.
static REBOOT_TARGET: Mutex<Option<String>> = Mutex::new(None);

pub fn reboot_target() -> Option<String> {
    REBOOT_TARGET.lock().unwrap().clone()
}

/// Why the last save of /data failed, if it did and no checkpoint has what it would have.
static SAVE_FAILED: Mutex<Option<String>> = Mutex::new(None);

pub fn save_failure() -> Option<String> {
    SAVE_FAILED.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// How many CPU cores Android is given (`set_cpus`), 0 for the host's.
static CPUS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The host's cores, as many as a 64-bit affinity mask holds (sched_getaffinity's).
pub fn host_cpus() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()).min(64))
}

/// The fewest cores a device can have. With one, Google Play services' and
/// system_server's work after boot fills it, and an app opened in the first minute or
/// two can take a minute to show (docs/KNOWN-GAPS.md).
pub const MIN_CPUS: usize = 2;

/// Gives Android `n` cores, as an AVD's hw.cpu.ncore does; before the boot, as sysfs,
/// cgroups and per-CPU BPF maps are sized from it once.
pub fn set_cpus(n: usize) {
    CPUS.store(n.clamp(MIN_CPUS, 64), Ordering::Relaxed);
}

/// How many cores Android sees: /sys/devices/system/cpu, sched_getaffinity, /proc.
pub fn cpus() -> usize {
    match CPUS.load(Ordering::Relaxed) {
        0 => host_cpus(),
        n => n,
    }
}

/// The cores as Linux lists them: "0" for one, else "0-<n-1>".
pub fn cpu_list() -> String {
    match cpus() {
        1 => "0".into(),
        n => format!("0-{}", n - 1),
    }
}

/// Seconds since 1970.
fn wall_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// This zeroemu keeps its /data: it holds the file's lock, and saves it at exit.
static DATA_KEPT: AtomicBool = AtomicBool::new(false);

/// Whether this zeroemu keeps its /data, as it does once it has its lock, so that the
/// device whose /data it is is this zeroemu's to change: a second zeroemu booted on the
/// same file keeps nothing (devices::follow_location).
pub fn keeps_data() -> bool {
    DATA_KEPT.load(Ordering::Acquire)
}

/// Whether zeroemu's notes for its developers print: at ZEROEMU_LOG=I or more
/// verbose, the default for a program.
pub fn verbose() -> bool {
    logd::shows(logd::INFO)
}

/// Holds SIGUSR1 for the dump thread's sigwait. Call before any thread
/// starts: threads inherit the mask, and one that took the signal itself
/// would die of it.
pub fn reserve_dump_signal() {
    #[cfg(unix)]
    unsafe {
        libc::pthread_sigmask(libc::SIG_BLOCK, &dump_signal(), std::ptr::null_mut());
    }
}

/// ZEROEMU_FAULTLOG=1 reports every fault that raises a signal, handled or not.
fn fault_log(addr: u64) -> bool {
    static WANT: std::sync::OnceLock<Option<Option<u64>>> = std::sync::OnceLock::new();
    let want = WANT.get_or_init(|| {
        let v = std::env::var("ZEROEMU_FAULTLOG").ok()?;
        Some(v.strip_prefix("0x").and_then(|h| u64::from_str_radix(h, 16).ok()))
    });
    want.is_some_and(|only| only.is_none_or(|a| a == addr))
}

/// ZEROEMU_STRACE=<name> traces only processes whose executable path
/// contains it; 1 (or --strace) traces everything.
fn strace_wanted(t: &Thread) -> bool {
    static ONLY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    match ONLY.get_or_init(|| std::env::var("ZEROEMU_STRACE").ok().filter(|v| v != "1" && !v.is_empty())) {
        None => true,
        Some(name) => t.proc.exe.try_lock().is_ok_and(|e| e.contains(name.as_str())),
    }
}

fn dump_after() -> Option<u64> {
    static AFTER: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *AFTER.get_or_init(|| std::env::var("ZEROEMU_DUMP").ok().and_then(|v| v.parse().ok()))
}

thread_local! {
    // The guest thread this host thread runs; 0 for zeroemu's own threads.
    static GUEST_TID: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// For the thread dump: who last took a lock. If the lock stays taken, that is
/// who holds it.
fn guest_tid() -> i32 {
    GUEST_TID.with(|t| t.get())
}

#[derive(Clone, Copy)]
struct FaultRegs {
    pc: u64,
    lr: u64,
    fp: u64,
    addr: u64,
    write: bool,
}

/// Locked access to a live process's address space.
pub struct Mm<'a>(MutexGuard<'a, Option<AddressSpace>>);

impl Deref for Mm<'_> {
    type Target = AddressSpace;
    fn deref(&self) -> &AddressSpace {
        self.0.as_ref().expect("address space of an exited process")
    }
}
impl DerefMut for Mm<'_> {
    fn deref_mut(&mut self) -> &mut AddressSpace {
        self.0.as_mut().expect("address space of an exited process")
    }
}

impl Process {
    /// CPU time of its threads, the live ones and those gone, in ns.
    pub fn cpu_ns(&self) -> u64 {
        let threads = self.threads.lock().unwrap();
        self.cpu_gone.load(Ordering::Relaxed) + threads.iter().map(|t| t.cpu_ns()).sum::<u64>()
    }

    pub fn mm(&self) -> Mm<'_> {
        let guard = self.mm.lock().unwrap();
        self.mm_taker.store(guest_tid(), Ordering::Relaxed);
        Mm(guard)
    }

    /// The address space if nobody holds it now: for a caller that should not wait for
    /// it under another lock (futex_wait).
    pub fn try_mm(&self) -> Option<Mm<'_>> {
        let guard = match self.mm.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::WouldBlock) => return None,
            Err(std::sync::TryLockError::Poisoned(e)) => panic!("address space lock poisoned: {e}"),
        };
        self.mm_taker.store(guest_tid(), Ordering::Relaxed);
        Some(Mm(guard))
    }
}

/// ZEROEMU_SCHED_TRACE=1: every change in what the host is told about a thread.
fn sched_tracing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("ZEROEMU_SCHED_TRACE").is_some())
}

impl Thread {
    fn new(tid: i32, proc: Arc<Process>, mask: u64, own_files: Option<Arc<Mutex<FdTable>>>) -> Arc<Thread> {
        Arc::new(Thread {
            last_fault: Mutex::new(None),
            parker: Default::default(),
            sigwait_set: AtomicU64::new(0),
            own_files,
            tid,
            proc,
            clear_child_tid: AtomicU64::new(0),
            mask: AtomicU64::new(mask),
            saved_mask: Default::default(),
            pending: Default::default(),
            altstack: Mutex::new((0, 0, signal::SS_DISABLE)),
            kick: Mutex::new(None),
            dying: AtomicBool::new(false),
            attrs: Mutex::new(control::ThreadAttrs::default()),
            event_slot: AtomicUsize::new(usize::MAX),
            cpu_group: AtomicU8::new(sched::CpuGroup::Other as u8),
            urgency: AtomicU8::new(Urgency::Normal as u8),
            sec: Default::default(),
            in_syscall: Default::default(),
            host: std::sync::OnceLock::new(),
            give_back: AtomicBool::new(false),
            in_guest: AtomicBool::new(false),
            entering: AtomicBool::new(false),
            futex: futex::Waiter::new(),
        })
    }

    /// Whether it is in a syscall now (a thread dump's view of it).
    pub fn in_syscall(&self) -> bool {
        self.in_syscall.read().is_ok_and(|s| s.is_some())
    }

    /// CPU time it has used, in ns.
    pub fn cpu_ns(&self) -> u64 {
        self.host.get().map_or(0, |h| h.cpu_time().as_nanos() as u64)
    }

    /// What the host should make of this thread (see sched::urgency).
    pub(super) fn urgency(&self) -> Urgency {
        match self.urgency.load(Ordering::Relaxed) {
            0 => Urgency::Display,
            1 => Urgency::Foreground,
            3 => Urgency::Background,
            _ => Urgency::Normal,
        }
    }

    /// `attrs` is this thread's, held by the caller.
    pub(super) fn update_urgency(&self, attrs: &control::ThreadAttrs) {
        let group = sched::CpuGroup::from_u8(self.cpu_group.load(Ordering::Relaxed));
        let u = sched::urgency(attrs.sched.policy, attrs.sched.nice, group);
        let was = self.urgency.swap(u as u8, Ordering::Relaxed);
        if was == u as u8 {
            return;
        }
        // Waiting for a core in the old urgency's line, it moves to the new one's.
        vcpus::urgency_changed(self);
        if sched_tracing() {
            eprintln!("[sched] {} tid {}: {u:?} (nice {}, policy {}, {group:?})", attrs.comm, self.tid, attrs.sched.nice, attrs.sched.policy);
        }
        // It may be queuing for a background place it no longer needs.
        if was == Urgency::Background as u8 {
            self.wake_sleeper();
        }
    }

    /// What binder does to a thread for the length of a call.
    pub(super) fn set_nice(&self, nice: i32) {
        let mut attrs = self.attrs.lock().unwrap();
        if attrs.sched.nice != nice {
            attrs.sched.nice = nice;
            self.update_urgency(&attrs);
        }
    }

    pub(super) fn nice(&self) -> i32 {
        self.attrs.lock().unwrap().sched.nice
    }

    pub(super) fn set_cpu_group(&self, group: sched::CpuGroup) {
        self.cpu_group.store(group as u8, Ordering::Relaxed);
        self.update_urgency(&self.attrs.lock().unwrap());
    }

    /// A new thread is where its creator is, and as urgent.
    fn inherit_sched(&self, from: &Thread) {
        self.cpu_group.store(from.cpu_group.load(Ordering::Relaxed), Ordering::Relaxed);
        self.update_urgency(&self.attrs.lock().unwrap());
    }

    /// Whether a blocking wait should give up now (signal or exit).
    /// The descriptor table this thread's syscalls use.
    pub(super) fn files(&self) -> std::sync::MutexGuard<'_, FdTable> {
        let guard = match &self.own_files {
            Some(f) => f.lock().unwrap(),
            None => self.proc.files.lock().unwrap(),
        };
        self.proc.files_taker.store(self.tid, Ordering::Relaxed);
        guard
    }

    pub(super) fn interrupted(&self) -> bool {
        self.dying.load(Ordering::Acquire) || self.has_deliverable_signal()
    }

    /// Stops the thread's vCPU if it is in the guest.
    fn kick_vcpu(&self) {
        if let Some(k) = self.kick.lock().unwrap().as_ref() {
            k.kick();
        }
    }

    /// Makes the thread look at its signals and whether it is dying, wherever
    /// it is: in the guest, or asleep in a syscall.
    fn kick(&self) {
        self.kick_vcpu();
        self.wake_sleeper();
        // Poll, epoll and the like sleep there.
        let slot = self.event_slot.load(Ordering::Relaxed);
        if slot != usize::MAX {
            wait::EVENTS.wake_slot(slot);
        }
    }

    /// Wakes it if it sleeps in the kernel, or keeps it from the sleep it is on its way
    /// to: after what it is to find when it looks again.
    fn wake_sleeper(&self) {
        self.parker.tell();
        self.futex.kick();
    }

    /// Before looking for a reason not to sleep, for a sleep that must not miss one that
    /// comes after the look: what to pass to `wait_for_turn` or `nap_since`.
    fn told(&self) -> u64 {
        self.parker.told()
    }

    /// Sleeps on `q` until it is notified, the thread is kicked, or `timeout` passes,
    /// with `g`, which holds `m`, let go meanwhile. Not at all if a signal or exit
    /// waits for it already. Anything else that can end the sleep must notify `q`.
    fn sleep<'a, T>(&self, q: &park::WaitQueue, m: &'a Mutex<T>, g: MutexGuard<'a, T>, timeout: Duration) -> MutexGuard<'a, T> {
        let seen = self.told();
        if self.interrupted() { g } else { q.wait(&self.parker, seen, m, g, timeout) }
    }

    /// As `sleep` for a thread that can't do anything about a signal until it gets where
    /// it is going, so it doesn't look for one: a signal still wakes it, but then the
    /// caller, which looks again at what it waits for, goes back to sleep. `seen` is from
    /// `told`, before the caller looked whether the thread is dying and at anything else
    /// a kick or nudge tells it of.
    fn wait_for_turn<'a, T>(&self, seen: u64, q: &park::WaitQueue, m: &'a Mutex<T>, g: MutexGuard<'a, T>, timeout: Duration) -> MutexGuard<'a, T> {
        q.wait(&self.parker, seen, m, g, timeout)
    }

    /// Sleeps for `d` unless kicked, or a signal or exit waits for it already.
    fn nap(&self, d: Duration) {
        let seen = self.told();
        if !self.interrupted() {
            self.nap_since(seen, d);
        }
    }

    /// Sleeps for `d` unless kicked since `seen` was read (`told`).
    fn nap_since(&self, seen: u64, d: Duration) {
        self.parker.park(seen, d);
    }
}

impl Kernel {
    /// `boot`: Android's init runs as pid 1 and provides properties and
    /// daemons itself; otherwise the kernel stands in for what init would
    /// have set up (the property area and service, logd).
    /// `partitions`: the image's logical partitions, mapped as device-mapper
    /// devices as first-stage init would.
    pub fn new(hv: Arc<dyn Hypervisor>, vfs: Option<Vfs>, partitions: Vec<(String, crate::image::Dev)>, strace: bool, extras: Option<BootExtras>, gpu: Option<Arc<dyn crate::gpu::GpuBackend>>) -> Result<Arc<Kernel>, String> {
        let boot = extras.is_some();
        let phys = PhysMem::new(hv.clone());
        let max_vcpus = hv.max_vcpus();
        let pages = hv.kernel_pages(&mut || {
            let gpa = phys.alloc().expect("no memory for the kernel window");
            (gpa, phys.host(gpa))
        });
        let kwin = KernelWindow::new(&phys, &pages).map_err(|e| format!("kernel window: errno {e}"))?;
        // Without an image the root itself is a tmpfs (for freestanding guests).
        let mut v = vfs.unwrap_or_else(|| {
            let v = Vfs::default();
            v.mount("/", crate::tmpfs::Tmpfs::new(phys.clone(), 0o755));
            v
        });
        v.set_page_cache(crate::pagecache::PageCache::new(phys.clone()));
        let sigpage = crate::mm::SharedObject::new(phys.clone());
        sigpage.write(0, &signal::trampoline_page()).map_err(|e| format!("signal page: errno {e}"))?;
        let vdso = vdso::Vdso::new(&phys).map_err(|e| format!("vDSO: errno {e}"))?;
        let (dev, data) = mount_tmpfs(&mut v, &phys);
        let mut persist = None;
        if boot {
            evdev::start_input_fifo();
            // There is no virtual HCI controller yet. With the feature declared,
            // Android's Bluetooth stack aborts and restarts for as long as it runs.
            let oem = crate::tmpfs::Tmpfs::new(phys.clone(), 0o755);
            let network = extras.as_ref().is_some_and(|e| e.network);
            oem.write_file("etc/sysconfig/zeroemu.xml", 0o644, &format!("<config>\n{NO_BLUETOOTH}{NO_UWB}{}</config>\n", if network { ETHERNET } else { "" }));
            v.mount("/oem", oem);
            // The screen's density: unset, SurfaceFlinger falls back to 213 (tvdpi).
            let mut props = gpu.as_ref().map(|g| format!("ro.sf.lcd_density={}\n", g.display().dpi)).unwrap_or_default();
            // The emulator's own way in for the zone (init.ranchu.rc sets the saved
            // zone from vendor.qemu.timezone when that is set, later than the script
            // below): the same zone, so the two can't disagree.
            if let Some(tz) = extras.as_ref().and_then(|e| e.time_zone.as_deref()) {
                props += &format!("vendor.qemu.timezone={tz}\n");
            }
            // The device's time zone, over the one Android saved: in post-fs-data, whose
            // action in init.rc loads the saved properties (load_persist_props, which
            // init waits for), and which runs this script's after it, as it reads this
            // script later; and before zygote-start, which late-init queued after it,
            // so that no Java process starts with the saved zone. Not in
            // load_persist_props_action: post-fs-data queues it after zygote-start.
            let init_rc = extras.as_ref().and_then(|e| e.time_zone.as_deref()).map(|tz| {
                format!("# zeroemu: the device's time zone, at every boot.\non post-fs-data\n    setprop persist.sys.timezone {tz}\n\n")
            });
            add_boot_props(&mut v, &phys, &props, &init_rc.unwrap_or_default());
        }
        let sys = v.resolve("/", "/sys", true).map(|n| v.fs_arc(&n)).map_err(|e| format!("/sys: errno {e}"))?;
        let blocks = block::Blocks::new(dev.clone(), sys.clone());
        let drm = gpu.as_ref().map(|g| drm::Device::new(g.clone(), phys.clone()));
        if let Some(d) = &drm {
            d.publish(dev.as_ref(), sys.as_ref());
        }
        heap::publish(dev.as_ref(), sys.as_ref());
        net::publish(sys.clone(), extras.as_ref().is_some_and(|e| e.network) || std::env::var("ZEROEMU_NET").as_deref() == Ok("1"));
        power::publish(sys.as_ref());
        let sysctl = sysctl::Sysctl::new();
        // libcutils opens /dev/ashmem<boot id> (init names the node so).
        {
            use crate::vfs::FileSystem;
            if let Ok(root) = dev.root() {
                for name in ["ashmem".to_string(), format!("ashmem{}", sysctl.get("kernel/random/boot_id"))] {
                    let _ = dev.create(root, &name, 0o020666, ashmem::rdev());
                }
                // The TUN device, at Android's path and Linux's.
                let vpn = (perm::AID_SYSTEM, perm::AID_VPN);
                let _ = perm::device_node(&*dev, root, "tun", 0o020660, net::tun_rdev(), vpn);
                if let Ok(d) = dev.mkdir(root, "net", 0o755) {
                    let _ = perm::device_node(&*dev, d, "tun", 0o020660, net::tun_rdev(), vpn);
                }
            }
        }
        let names: Vec<String> = partitions.iter().map(|(n, _)| n.clone()).collect();
        for (name, dev) in partitions {
            blocks.add_static(&name, dev);
        }
        if let Some(extras) = &extras {
            let metadata = crate::tmpfs::Tmpfs::new(phys.clone(), 0o755);
            let cache = v.page_cache().expect("set above").clone();
            if extras.data.is_some() {
                // So that its pages are kept as /data's are, in the image or the log.
                metadata.set_pager(cache.clone());
            }
            first_stage_mounts(&v, &metadata, &dev, &names);
            if let Some(image) = &extras.data {
                let mut p = Persist { path: image.path.clone(), trees: vec![("data", data.clone()), ("metadata", metadata)], lock: None, cache, checkpoints: None, stopping: AtomicBool::new(false), keep_log: false };
                // Nothing is made for a device that is gone: no folder, no lock file.
                let claim = image.device.as_ref().map(crate::devices::Device::claim).transpose()?;
                let locked = p.lock();
                drop(claim);
                let mut keep = match locked {
                    Ok(true) => true,
                    // Two can't share a device: the second gets one that lasts as long as it does.
                    Ok(false) if image.stop_if_in_use => {
                        return Err(format!("another zeroemu is using this device's /data ({}); quit it, then open zeroemu again", p.path.display()));
                    }
                    Ok(false) => {
                        eprintln!("zeroemu: {}: in use by another zeroemu; this one's /data won't be kept", p.path.display());
                        false
                    }
                    // Opened as an app, there's no terminal to say that in.
                    Err(e) if image.stop_if_in_use => return Err(format!("{}: {e}, so this device's /data couldn't be kept", p.path.display())),
                    Err(e) => {
                        eprintln!("zeroemu: {}: {e}; /data won't be kept", p.path.display());
                        false
                    }
                };
                if keep && !image.wipe {
                    let started = Instant::now();
                    match p.load() {
                        Ok(size) => {
                            if verbose() {
                                eprintln!("zeroemu: {}: read {} MB in {:.1} s", p.path.display(), size >> 20, started.elapsed().as_secs_f64());
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        // Never saved over: it may only need a newer zeroemu, or a look.
                        Err(e) => {
                            // A name not in use, so as not to lose an earlier one that way.
                            let aside = (0..1000).map(|i| p.beside(&if i == 0 { ".bad".to_string() } else { format!(".bad.{i}") })).find(|n| !n.exists()).unwrap_or_else(|| p.beside(".bad.last"));
                            let moved = std::fs::rename(&p.path, &aside);
                            eprintln!("zeroemu: {}: {e}; starting with an empty /data{}", p.path.display(), if moved.is_ok() { format!(", and keeping the file as {}", aside.display()) } else { String::new() });
                            if moved.is_err() {
                                keep = false;
                            }
                            // Its log goes with it, as the log of the file's new name: it may
                            // hold what came after the file, and the two go back together.
                            let log = checkpoint::log_path(&p.path);
                            // Only a log of zeroemu's: the name alone could be another file's.
                            if moved.is_ok() && p.checkpoints.is_none() && checkpoint::owner(&log).is_ok_and(|o| o == checkpoint::Owner::Zeroemu) {
                                let log_aside = checkpoint::log_path(&aside);
                                match checkpoint::move_no_replace(&log, &log_aside) {
                                    Ok(()) => {
                                        eprintln!("zeroemu: {}: kept as {}", log.display(), log_aside.display());
                                        // The name is free for a new one.
                                        p.keep_log = false;
                                    }
                                    Err(e) => {
                                        eprintln!("zeroemu: {}: {e}; it is left as it is, and there are no checkpoints this time", log.display());
                                        p.keep_log = true;
                                    }
                                }
                            }
                        }
                    }
                }
                if keep {
                    p.start_checkpoints();
                    persist = Some(p);
                    DATA_KEPT.store(true, Ordering::Release);
                }
            }
            if extras.network {
                seed_network_config(&data);
            }
            apply_extras(&v, &dev, extras)?;
        }
        // Properties, as init would set them up: defaults from build.prop,
        // shared read-only with every process at /dev/__properties__.
        let props = properties::Properties::new(phys.clone());
        if !boot {
            props.load_defaults(&v);
            props.set(None, "logd.ready", "true"); // logd is answered in the kernel (logd.rs)
            // The emulator's answer to a busy host: Watchdog and ANR timeouts scale by this.
            props.set(None, "ro.hw_timeout_multiplier", "5");
            dev.add_file("__properties__", 0o444, props.file.clone());
        }
        xattr::label_mounts(&v);
        // /proc reads kernel state, so the kernel is built around it.
        Ok(Arc::new_cyclic(|me| {
            v.mount("/proc", procfs::ProcFs::new(me.clone()));
            let selinux = selinux::Selinux::new(me.clone(), phys.clone(), boot);
            v.mount("/sys/fs/selinux", selinux.clone());
            let svc: Arc<dyn unix::Service> = Arc::new(PropertyService { kernel: me.clone() });
            // Socket nodes in /dev/socket, with init's modes and owners.
            let mut services = Vec::new();
            if !boot {
                services.push(unix::listen_service(&v, "/dev/socket/property_service", unix::SOCK_STREAM, 0o666, (0, 0), svc.clone()));
                services.push(unix::listen_service(&v, "/dev/socket/property_service_for_system", unix::SOCK_STREAM, 0o660, (0, 1000), svc));
            }
            // Also in boot mode, until init starts the real logd, which
            // replaces these (init unlinks a socket's path before binding it).
            services.extend(logd::start(&v));
            Kernel {
            arch: Arch::HOST,
            vfs: Some(Arc::new(v)),
            hv,
            phys,
            kwin,
            strace,
            boot: evdev::boot_instant(),
            timers: timers::TimerQueue::new(me.clone()),
            procs: Mutex::new(HashMap::new()),
            next_id: AtomicI32::new(1),
            id_wrapped: Mutex::new(false),
            live_threads: AtomicUsize::new(0),
            vcpus: vcpus::Pool::new(max_vcpus, cpus()),
            persist,
            pressure: pressure::Pressure::default(),
            sigpage,
            vdso,
            futex: futex::Futexes::default(),
            root_pid: AtomicI32::new(0),
            props,
            blocks,
            sysctl,
            selinux,
            _services: services,
            exit: (Mutex::new(None), Condvar::new()),
            drm,
            gpu,
            }
        }))
    }

    /// A program held in host memory, as something to load (the freestanding guests).
    pub fn bytes_source(&self, data: Arc<[u8]>) -> Arc<dyn crate::pagecache::PageSource> {
        Arc::new(crate::pagecache::Bytes::new(self.phys.clone(), data))
    }

    pub fn new_address_space(&self) -> Result<AddressSpace, i64> {
        let asid = self.phys.alloc_asid()?;
        let mut mm = AddressSpace::new(self.phys.clone(), &self.kwin, asid).inspect_err(|_| self.phys.free_asid(asid))?;
        mm.set_page_size(crate::mm::program_page_size());
        // Where signal handlers return to: the vDSO, as on Linux, or a page of its own.
        if let Some(v) = &self.vdso {
            v.map(&mut mm)?;
        } else {
            mm.map(Placement::Fixed(signal::SIGRETURN_TRAMPOLINE), PAGE, PROT_READ | PROT_EXEC, Backing::File { src: self.sigpage.clone(), offset: 0 })?;
            mm.set_name(signal::SIGRETURN_TRAMPOLINE, PAGE, "[sigpage]");
        }
        Ok(mm)
    }

    /// A free pid or tid. Ids wrap at pid_max as on Linux, and never reuse a
    /// live thread, process, group or session id. /proc keeps them in 16 bits.
    fn alloc_id(&self) -> i32 {
        const PID_MAX: i32 = 32768;
        const AFTER_WRAP: i32 = 300;
        let mut wrapped = self.id_wrapped.lock().unwrap();
        loop {
            let mut id = self.next_id.load(Ordering::Relaxed);
            if id >= PID_MAX {
                id = AFTER_WRAP;
                *wrapped = true;
            }
            self.next_id.store(id + 1, Ordering::Relaxed);
            let taken = *wrapped
                && self.procs.lock().unwrap().values().any(|p| {
                    let a = p.attrs.lock().unwrap();
                    p.pid == id || a.pgid == id || a.sid == id || p.threads.lock().unwrap().iter().any(|t| t.tid == id)
                });
            if !taken {
                return id;
            }
        }
    }

    fn process(&self, pid: i32) -> Option<Arc<Process>> {
        self.procs.lock().unwrap().get(&pid).cloned()
    }

    /// Starts the first process: `mm` already holds the program and its stack.
    /// Prints every guest thread: comm, the syscall it is in, backtrace.
    /// Only try_lock: a dump is for when something holds a lock forever.
    /// ZEROEMU_MEMSTAT=1: where memory has gone, as part of a thread dump.
    fn memory_report(&self) {
        use std::collections::{HashMap, HashSet};
        const MB: u64 = 1 << 20;
        let mb = |frames: usize| frames as u64 * crate::phys::PAGE / MB;
        let Ok(procs) = self.procs.try_lock().map(|p| p.values().cloned().collect::<Vec<Arc<Process>>>()) else { return };
        let (mut anon, mut cached, mut private, mut shared) = (HashSet::new(), HashSet::new(), HashSet::new(), HashSet::new());
        let (mut anon_mapped, mut file_mapped, mut shared_mapped, mut tables) = (0usize, 0usize, 0usize, 0usize);
        // Pages of each file: still the page cache's, and copied because they were written.
        let mut files: HashMap<String, (HashSet<u64>, HashSet<u64>)> = HashMap::new();
        let mut anon_by_name: HashMap<String, HashSet<u64>> = HashMap::new();
        for p in &procs {
            let Ok(g) = p.mm.try_lock() else { continue };
            let Some(mm) = g.as_ref() else { continue };
            tables += mm.each_resident(&mut |_, vma, _, frame| match &vma.backing {
                crate::mm::Backing::Anon => {
                    anon.insert(frame);
                    anon_mapped += 1;
                    anon_by_name.entry(vma.name.as_deref().unwrap_or("[anon]").split('@').next().unwrap_or("").to_string()).or_default().insert(frame);
                }
                crate::mm::Backing::File { .. } => {
                    file_mapped += 1;
                    let e = files.entry(vma.name.as_deref().unwrap_or("?").to_string()).or_default();
                    if self.phys.is_cached(frame) {
                        cached.insert(frame);
                        e.0.insert(frame);
                    } else {
                        private.insert(frame);
                        e.1.insert(frame);
                    }
                }
                crate::mm::Backing::Shared { .. } => {
                    shared.insert(frame);
                    shared_mapped += 1;
                }
                _ => {}
            });
        }
        let in_use = self.phys.frames_in_use() as usize;
        let held = self.phys.frames_held() as usize;
        let (in_cache, idle) = (self.phys.cached_frames() as usize, self.phys.cached_idle_frames() as usize);
        eprintln!("[mem] guest frames: {} MB in use, {} MB freed and still held", mb(in_use), mb(held.saturating_sub(in_use)));
        if let Some(gpu) = drm::stats() {
            eprintln!("[mem] {gpu}");
        }
        eprintln!("[mem] page tables: {} MB in {} processes", mb(tables), procs.len());
        eprintln!("[mem] private anonymous: {} MB ({} MB as mapped)", mb(anon.len()), mb(anon_mapped));
        eprintln!("[mem] page cache: {} MB, of which {} MB nothing has mapped. {} MB as mapped", mb(in_cache), mb(idle), mb(file_mapped.saturating_sub(private.len())));
        eprintln!("[mem] file pages copied because they were written: {} MB", mb(private.len()));
        eprintln!("[mem] shared memory mapped (tmpfs, memfd, ashmem): {} MB ({} MB as mapped)", mb(shared.len()), mb(shared_mapped));
        eprintln!("[mem] the rest, tmpfs files not mapped and buffers: {} MB", mb(in_use.saturating_sub(tables + anon.len() + in_cache + private.len() + shared.len())));
        let mut by: Vec<_> = files.iter().collect();
        by.sort_by_key(|(_, f)| std::cmp::Reverse(f.0.len() + f.1.len()));
        for (name, f) in by.iter().take(14) {
            eprintln!("[mem]   file {:5} MB shared, {:4} MB copied: {name}", mb(f.0.len()), mb(f.1.len()));
        }
        let mut by: Vec<_> = anon_by_name.iter().collect();
        by.sort_by_key(|(_, f)| std::cmp::Reverse(f.len()));
        for (name, f) in by.iter().take(10) {
            eprintln!("[mem]   anonymous {:5} MB: {name}", mb(f.len()));
        }
        if let Some(cache) = self.vfs.as_deref().and_then(|v| v.page_cache()) {
            for (name, pages) in cache.largest(14) {
                eprintln!("[mem]   cached {:5} MB: {name}", mb(pages));
            }
        }
    }

    fn dump_threads(&self) {
        trace::flush();
        if crate::vfs::memstat_on() {
            self.memory_report();
        }
        let procs = (0..50).find_map(|_| match self.procs.try_lock() {
            Ok(p) => Some(p.values().cloned().collect::<Vec<Arc<Process>>>()),
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(20));
                None
            }
        });
        let Some(mut procs) = procs else {
            eprintln!("[zeroemu] ---- thread dump: the process table stays locked ----");
            return;
        };
        procs.sort_by_key(|p| p.pid);
        eprintln!("[zeroemu] ---- thread dump: {} processes ----", procs.len());
        if let Some(counts) = &*SYSCALL_COUNTS {
            let mut busiest: Vec<_> = counts.lock().unwrap().drain().collect();
            let now = Instant::now();
            let since = EXITS_SINCE.lock().unwrap().replace(now);
            let secs = since.map_or(0.0, |s| (now - s).as_secs_f64()).max(0.001);
            let [sys, faults, kicks, other] = [0, 1, 2, 3].map(|i| EXITS[i].swap(0, Ordering::Relaxed));
            // The first dump has no start to divide by: it only starts the count.
            if since.is_none() {
                FAULT_NS.store(0, Ordering::Relaxed);
                crate::hv::TLB_FLUSHES.iter().chain(&crate::mm::TLB_CHANGES).for_each(|n| n.store(0, Ordering::Relaxed));
                eprintln!("[exits] counting from now; the next dump gives the rates");
            } else {
                eprintln!(
                    "[exits] {secs:.1} s: {:.0}/s syscalls, {:.0}/s page faults taking {:.1}% of a core, {:.0}/s kicks, {other} other",
                    sys as f64 / secs,
                    faults as f64 / secs,
                    FAULT_NS.swap(0, Ordering::Relaxed) as f64 / secs / 1e7,
                    kicks as f64 / secs
                );
                let mut by_nr: HashMap<u64, u64> = HashMap::new();
                for &((_, nr, _), n) in &busiest {
                    *by_nr.entry(nr).or_default() += n;
                }
                let mut by_nr: Vec<_> = by_nr.into_iter().collect();
                by_nr.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
                let flushes: Vec<String> =
                    crate::hv::TlbFlush::NAMES.iter().zip(&crate::hv::TLB_FLUSHES).map(|(name, n)| format!("{:.0}/s {name}", n.swap(0, Ordering::Relaxed) as f64 / secs)).collect();
                eprintln!("[exits] TLB flushes: {}", flushes.join(", "));
                let changes: Vec<String> =
                    crate::mm::TlbChange::NAMES.iter().zip(&crate::mm::TLB_CHANGES).map(|(name, n)| format!("{:.0}/s {name}", n.swap(0, Ordering::Relaxed) as f64 / secs)).collect();
                eprintln!("[exits] stale translations from: {}", changes.join(", "));
                for (nr, n) in by_nr.into_iter().take(30) {
                    eprintln!("[exits] {:.0}/s {:?}", n as f64 / secs, self.arch.sysno(nr));
                }
            }
            busiest.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
            for ((tid, nr, result), n) in busiest.into_iter().take(40) {
                eprintln!("[syscount] {n} tid {tid} {:?} ({nr}) -> {result}", self.arch.sysno(nr));
            }
        }
        if let Some(tid) = binder::lock_taker() {
            eprintln!("[zeroemu] binder lock held by tid {tid}");
        }
        for p in procs {
            if p.mm.try_lock().is_err() {
                eprintln!("[zeroemu] {}: address space locked by tid {}", p.pid, p.mm_taker.load(Ordering::Relaxed));
            }
            if p.files.try_lock().is_err() {
                eprintln!("[zeroemu] {}: fd table locked by tid {}", p.pid, p.files_taker.load(Ordering::Relaxed));
            }
            if p.creds.try_lock().is_err() {
                eprintln!("[zeroemu] {}: creds locked", p.pid);
            }
            let Ok(threads) = p.threads.try_lock().map(|t| t.clone()) else {
                eprintln!("[zeroemu] {}: thread list locked", p.pid);
                continue;
            };
            let exe = p.exe.try_lock().map(|e| e.clone()).unwrap_or_else(|_| "?".into());
            for t in threads {
                let comm = t.attrs.try_lock().map(|a| a.comm.clone()).unwrap_or_else(|_| "?".into());
                let now = monotonic_ns();
                let Ok(snap) = t.in_syscall.read().map(|s| s.map(|s| (s.nr, s.args, s.pc, s.lr, s.fp, Duration::from_nanos(now.saturating_sub(s.since))))) else {
                    eprintln!("[zeroemu] {} {} {comm} ({exe}): entering or leaving a syscall", p.pid, t.tid);
                    continue;
                };
                let Some((nr, a, pc, lr, mut fp, held)) = snap else {
                    eprintln!("[zeroemu] {} {} {comm} ({exe}): running", p.pid, t.tid);
                    continue;
                };
                let name = self.arch.sysno(nr).map_or_else(|| format!("syscall_{nr}"), |s| format!("{s:?}"));
                // What the first argument names, when it is a file descriptor.
                let fd = match p.files.try_lock() {
                    Ok(files) => files.get(a[0] as i32 as i64).map(|f| files::file_name(&f)).unwrap_or_default(),
                    Err(_) => String::new(),
                };
                eprintln!("[zeroemu] {} {} {comm} ({exe}): {name}({:#x}, {:#x}, {:#x}, {:#x}) for {:.1}s {fd}", p.pid, t.tid, a[0], a[1], a[2], a[3], held.as_secs_f64());
                if pc == 0 {
                    continue; // no registers without ZEROEMU_DUMP
                }
                // The address space may be busy; skip rather than wait.
                let Ok(mut guard) = p.mm.try_lock() else { continue };
                let Some(mm) = guard.as_mut() else { continue };
                eprintln!("[zeroemu]     at {}", mm.symbolize(pc));
                eprintln!("[zeroemu]     lr {}", mm.symbolize(lr));
                for _ in 0..12 {
                    let (Ok(next), Ok(ret)) = (mm.read_u64(fp), mm.read_u64(fp + 8)) else { break };
                    if ret == 0 {
                        break;
                    }
                    eprintln!("[zeroemu]     {}", mm.symbolize(ret));
                    if next <= fp {
                        break;
                    }
                    fp = next;
                }
            }
        }
    }

    pub fn start(self: &Arc<Self>, mm: AddressSpace, exe: String, argv: &[String], state: CpuState) -> Result<(), String> {
        if let Some(secs) = dump_after() {
            let k = self.clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(secs.max(1)));
                k.dump_threads();
            });
        }
        pressure::start(self);
        if let Some(every) = checkpoint::interval()
            && self.persist.as_ref().is_some_and(|p| p.checkpoints.is_some())
        {
            let k = Arc::downgrade(self);
            let _ = std::thread::Builder::new().name("checkpoints".into()).spawn(move || loop {
                std::thread::sleep(every);
                if !k.upgrade().is_some_and(|k| k.checkpoint()) {
                    return;
                }
            });
        }
        // Whether there turns out to be anything to save or not.
        let k = self.clone();
        crate::gpu::on_window_closed(Box::new(move || k.request_exit(0)));
        #[cfg(unix)]
        if EXIT_SIGNALS_HELD.load(Ordering::Relaxed) {
            let k = self.clone();
            let _ = std::thread::Builder::new().name("exit-signals".into()).spawn(move || {
                let mut sig = 0;
                if unsafe { libc::sigwait(&exit_signals(), &mut sig) } == 0 {
                    k.request_exit(sig);
                }
                // Again while saving: this time they mean it.
                if unsafe { libc::sigwait(&exit_signals(), &mut sig) } == 0 {
                    trace::flush();
                    std::process::exit(128 + sig);
                }
            });
        }
        #[cfg(windows)]
        if EXIT_SIGNALS_HELD.load(Ordering::Relaxed) {
            let k = self.clone();
            console::on_exit(move |sig| k.request_exit(sig));
        }
        #[cfg(unix)]
        {
            let k = self.clone();
            let _ = std::thread::Builder::new().name("dump".into()).spawn(move || loop {
                let mut sig = 0;
                if unsafe { libc::sigwait(&dump_signal(), &mut sig) } == 0 {
                    k.dump_threads();
                }
            });
        }
        let pid = self.alloc_id();
        let proc = Arc::new(Process {
            pid,
            ppid: AtomicI32::new(0),
            mm: Mutex::new(Some(mm)),
            files: Mutex::new(FdTable::stdio()),
            cwd: Mutex::new("/".into()),
            timers: Mutex::default(),
            mm_taker: AtomicI32::new(0),
            files_taker: AtomicI32::new(0),
            exe: Mutex::new(exe),
            cmdline: Mutex::new(cmdline_bytes(argv)),
            sig: Mutex::new(Actions::default()),
            threads: Mutex::new(Vec::new()),
            children: Mutex::new(Vec::new()),
            child_cv: Default::default(),
            status: Mutex::new(None),
            exiting: Mutex::new(None),
            pending: Default::default(),
            knobs: Mutex::default(),
            creds: Mutex::new(creds::Creds::root()),
            attrs: Mutex::new(control::ProcAttrs::first()),
            sec: self.selinux.initial_sec(),
            mnt_ns: AtomicU32::new(crate::vfs::INIT_NS),
            vfs: self.vfs.clone(),
            umask: AtomicU32::new(0o022),
            cpu_gone: AtomicU64::new(0),
            cpu_children: AtomicU64::new(0),
            started_ns: monotonic_ns(),
            exec_tid: AtomicI32::new(0),
            execs: AtomicU64::new(0),
        });
        self.root_pid.store(pid, Ordering::Relaxed);
        self.procs.lock().unwrap().insert(pid, proc.clone());
        let thread = Thread::new(pid, proc.clone(), 0, None);
        thread.attrs.lock().unwrap().comm = control::comm_of(argv.first().map_or("", String::as_str));
        proc.threads.lock().unwrap().push(thread.clone());
        self.spawn(thread, state).map_err(|e| format!("cannot start the first thread: errno {e}"))
    }

    /// Blocks until the root process exits; returns its wait status.
    /// Ends the run as if the root process had exited with `status`.
    pub fn request_exit(&self, status: i32) {
        let (lock, cv) = &self.exit;
        lock.lock().unwrap().get_or_insert(status);
        cv.notify_all();
    }

    /// Keeps what a device keeps, if it does: stops guest code running first, so the
    /// file holds one moment rather than a smear of them.
    pub fn save_data(&self) {
        let Some(p) = &self.persist else { return };
        p.stopping.store(true, Ordering::SeqCst);
        // After any checkpoint under way.
        let mut checkpoint = p.checkpoints.as_ref().map(|c| (c, c.lock()));
        // Shut the door for good and wait for those inside, as a checkpoint does, so that
        // no thread on its way in runs guest code after all.
        let stopped = self.vcpus.shut(|| self.kick_all_vcpus(), || self.any_entering(), Duration::from_secs(5));
        // Long enough for syscalls under way to finish what they are writing. Those
        // that sleep instead aren't writing.
        std::thread::sleep(Duration::from_millis(100));
        if !stopped && let Some((c, _)) = &checkpoint {
            // What is saved now could be changing as it is: the last checkpoint is better.
            eprintln!("zeroemu: {}: not saved: guest code didn't stop; the next boot starts from {}", p.path.display(), c.path().display());
            return;
        }
        // A last checkpoint first, which is quick: what the next boot starts from if
        // this save doesn't get to finish.
        let mut checkpointed = false;
        if let Some((c, st)) = &mut checkpoint {
            match self.take_checkpoint(p, c, st, false) {
                Ok(_) => checkpointed = true,
                Err(e) => c.complain(st, &e),
            }
        }
        let started = Instant::now();
        match p.save() {
            Ok((contents, durable)) => {
                eprintln!("zeroemu: {}: saved {} MB in {:.1} s", p.path.display(), contents >> 20, started.elapsed().as_secs_f64());
                // Kept if the new file's name may not have reached the disk: a boot that
                // finds the old file finds the log of it too. One that finds the new one
                // passes the log over.
                if let Some((c, _)) = &checkpoint
                    && durable
                    && let Err(e) = c.remove()
                {
                    eprintln!("zeroemu: {}: {e}", c.path().display());
                }
            }
            Err(e) if checkpointed => eprintln!("zeroemu: {}: not saved: {e}; /data is kept in {}, which the next boot starts from", p.path.display(), checkpoint.as_ref().map_or(String::new(), |(c, _)| c.path().display().to_string())),
            Err(e) => {
                eprintln!("zeroemu: {}: not saved: {e}", p.path.display());
                *SAVE_FAILED.lock().unwrap_or_else(|p| p.into_inner()) = Some(format!("{}: {e}", p.path.display()));
            }
        }
    }

    /// Takes a checkpoint of what the device keeps (see checkpoint.rs), stopping guest
    /// code for a moment if `pause` (it isn't stopped for good already).
    fn take_checkpoint(&self, p: &Persist, c: &checkpoint::Checkpoints, st: &mut checkpoint::State, pause: bool) -> Result<checkpoint::Took, String> {
        let errno = |e: i64| format!("errno {e}");
        let store = p.cache.store();
        let log = store.log().ok_or("there is no log")?;
        let started = Instant::now();
        let written = log.written();
        if pause {
            for (_, tree) in &p.trees {
                tree.write_back().map_err(errno)?;
            }
        }
        let (epoch, captured, stopped) = {
            // From the door shutting, which is when the first thread can wait at it.
            let stopped = Instant::now();
            let paused = match pause {
                true => Some(self.vcpus.pause(|| self.kick_all_vcpus(), || self.any_entering(), Duration::from_secs(2)).ok_or("guest code didn't stop for it")?),
                false => None,
            };
            let before = log.written();
            let epoch = log.begin();
            let mut later = crate::mm::Later::default();
            let captured: Result<Vec<_>, i64> = p.trees.iter().map(|(name, tree)| tree.capture(&mut later).map(|c| (*name, c))).collect();
            drop(paused);
            let stopped = (stopped.elapsed(), log.written() - before, later.places.len());
            // The pages it copied rather than wrote, now that guest code runs again.
            let offsets: Vec<u64> = later.places.iter().map(|&k| match crate::pagecache::Store::place(k) {
                Some(crate::pagecache::Place::Log(off)) => off,
                _ => unreachable!("places it gave are in the log"),
            }).collect();
            let copied = |i: usize, to: &mut [u8]| to.copy_from_slice(&later.bytes[i * PAGE as usize..][..PAGE as usize]);
            log.write_at(&offsets, &copied).map_err(|e| e.to_string())?;
            (epoch, captured.map_err(errno)?, stopped)
        };
        let took = c.commit(st, log, epoch, &captured).map_err(|e| e.to_string())?;
        if verbose() {
            let what = match took {
                checkpoint::Took::Written { bytes } => format!("{} KB of structure", bytes >> 10),
                checkpoint::Took::Unchanged => "unchanged".to_string(),
            };
            eprintln!("zeroemu: checkpoint: {what}, {} pages written, guest code stopped {:.1} ms ({} pages written then, {} copied), {:.0} ms in all", log.written() - written, stopped.0.as_secs_f64() * 1e3, stopped.1, stopped.2, started.elapsed().as_secs_f64() * 1e3);
        }
        Ok(took)
    }

    /// A checkpoint, now: false once there will be no more.
    fn checkpoint(&self) -> bool {
        let Some(p) = &self.persist else { return false };
        let Some(c) = &p.checkpoints else { return false };
        let mut st = c.lock();
        if p.stopping.load(Ordering::SeqCst) || self.vcpus.frozen() {
            return false;
        }
        if let Err(e) = self.take_checkpoint(p, c, &mut st, true) {
            c.complain(&mut st, &e);
        }
        true
    }

    /// Whether any thread is in guest code, or on its way in (`Thread::entering`).
    fn any_entering(&self) -> bool {
        let procs: Vec<Arc<Process>> = self.procs.lock().unwrap().values().cloned().collect();
        procs.iter().any(|p| p.threads.lock().unwrap().iter().any(|t| t.entering.load(Ordering::SeqCst)))
    }

    /// Gets every thread out of guest code, for now.
    fn kick_all_vcpus(&self) {
        let procs: Vec<Arc<Process>> = self.procs.lock().unwrap().values().cloned().collect();
        for proc in procs {
            for th in proc.threads.lock().unwrap().iter() {
                th.kick_vcpu();
            }
        }
    }

    pub fn wait_root(&self) -> i32 {
        let (lock, cv) = &self.exit;
        let mut status = lock.lock().unwrap();
        while status.is_none() {
            status = cv.wait(status).unwrap();
        }
        status.unwrap()
    }

    /// Runs `thread` on a new host thread (it gets a vCPU when it runs guest code).
    fn spawn(self: &Arc<Self>, thread: Arc<Thread>, state: CpuState) -> Result<(), i64> {
        if self.live_threads.fetch_add(1, Ordering::AcqRel) >= MAX_THREADS {
            self.live_threads.fetch_sub(1, Ordering::AcqRel);
            eprintln!("[zeroemu] thread limit ({MAX_THREADS}) reached");
            return Err(EAGAIN);
        }
        let k = self.clone();
        let t = thread.clone();
        std::thread::Builder::new()
            .name(format!("guest-{}", thread.tid))
            .stack_size(1 << 20)
            .spawn(move || {
                k.thread_main(&t, state);
                k.live_threads.fetch_sub(1, Ordering::AcqRel);
            })
            .map(|_| ())
            .map_err(|_| {
                self.live_threads.fetch_sub(1, Ordering::AcqRel);
                EAGAIN
            })
    }

    fn thread_main(self: &Arc<Self>, t: &Arc<Thread>, state: CpuState) {
        GUEST_TID.with(|tid| tid.set(t.tid));
        let _ = t.host.set(crate::hv::HostThread::current());
        t.event_slot.store(wait::EVENTS.slot_of_this_thread(), Ordering::Relaxed);
        wait::set_slot_tid(t.tid);
        crate::vfs::set_current_ns(t.proc.mnt_ns.load(Ordering::Relaxed));
        let (root, tlb) = {
            let mm = t.proc.mm();
            (mm.root, mm.tlb.clone())
        };
        let mut vcpu: Box<dyn Vcpu> = Box::new(vcpus::LazyVcpu::new(self.hv.clone(), self.vcpus.clone(), t.clone(), root, state));
        let mut stale = crate::mm::Stale::default();
        let mut restart: Option<SyscallRegs> = None;
        // The generation a requested TLB flush will cover, until it has run.
        let mut flushing: Option<u64> = None;
        let mut exit_code = 0;

        loop {
            if t.dying.load(Ordering::Acquire) {
                break;
            }
            // Neither check takes a lock: they run on every way in. A signal sent or a
            // flush asked for after they look kicks this vCPU, or is the work of a
            // thread that flushes before it next runs guest code.
            if restart.is_some() || t.signals_to_look_at() {
                self.deliver_signals(t, vcpu.as_mut(), restart.take());
                if t.dying.load(Ordering::Acquire) {
                    break;
                }
            }
            // Last thing before going in: writing a signal frame just now may have copied
            // a page that the guest would otherwise go on reading the old way.
            if tlb.behind() {
                let mut mm = t.proc.mm();
                stale.absorb(mm.take_stale());
                let (generation, page) = mm.tlb_flush_scope();
                match page {
                    Some(va) => vcpu.flush_tlb_page(va),
                    None => vcpu.flush_tlb(),
                }
                flushing = Some(generation);
            }
            let exit = vcpu.run();
            // The flush requested last time ran on entry; now frames are safe to
            // reuse. (Interrupted: the vCPU may not have reached the flush yet. And a
            // fault at nowhere: it says that no vCPU could be had, so it never ran.)
            if !matches!(exit, Exit::Interrupted | Exit::Fault { pc: 0, addr: 0, .. })
                && let Some(generation) = flushing.take()
            {
                tlb.flushed_to(generation);
                stale.release(&self.phys);
            }
            if SYSCALL_COUNTS.is_some() {
                let kind = match exit {
                    Exit::Syscall => 0,
                    Exit::PageFault { .. } => 1,
                    Exit::Interrupted => 2,
                    _ => 3,
                };
                EXITS[kind].fetch_add(1, Ordering::Relaxed);
            }
            match exit {
                Exit::Syscall => {
                    let regs = vcpu.syscall_regs();
                    match self.syscall(t, vcpu.as_mut(), &regs) {
                        Ret::Value(v) if v == -ERESTARTSYS => restart = Some(regs),
                        Ret::Value(v) => vcpu.set_syscall_return(v as u64),
                        Ret::NoReturn => {}
                        Ret::ExitThread => {
                            exit_code = (regs.args[0] as i32 & 0xff) << 8;
                            break;
                        }
                    }
                }
                Exit::PageFault { pc, addr, write, exec } => {
                    let started = SYSCALL_COUNTS.is_some().then(Instant::now);
                    let faulted = self.page_fault(t, addr, write, exec);
                    if let Some(s) = started {
                        FAULT_NS.fetch_add(s.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    }
                    if faulted == Err(crate::mm::FAULT_UFFD) {
                        const BUS_ADRERR: i32 = 2;
                        if !self.signal_caught(t, signal::SIGBUS) {
                            self.crash_report(t, vcpu.as_ref(), "SIGBUS", pc, addr, write);
                        }
                        self.force_signal(t, signal::SIGBUS, SigInfo::fault(signal::SIGBUS, BUS_ADRERR, addr), pc);
                    } else if let Err(code) = faulted {
                        if let CpuState::Aarch64(s) = vcpu.state() {
                            *t.last_fault.lock().unwrap() = Some(FaultRegs { pc, lr: s.x[30], fp: s.x[29], addr, write });
                        }
                        // ART takes these all the time (implicit null and suspend
                        // checks) and handles them. Only one that kills is a crash:
                        // a real one comes back here once its handler gives up.
                        if !self.signal_caught(t, signal::SIGSEGV) || fault_log(addr) {
                            self.crash_report(t, vcpu.as_ref(), "SIGSEGV", pc, addr, write);
                        }
                        self.force_signal(t, signal::SIGSEGV, SigInfo::fault(signal::SIGSEGV, code, addr), pc);
                    }
                }
                Exit::Alignment { pc, addr } => {
                    const BUS_ADRALN: i32 = 1;
                    if !self.signal_caught(t, signal::SIGBUS) {
                        self.crash_report(t, vcpu.as_ref(), "SIGBUS (misaligned)", pc, addr, false);
                    }
                    self.force_signal(t, signal::SIGBUS, SigInfo::fault(signal::SIGBUS, BUS_ADRALN, addr), pc);
                }
                Exit::Fault { pc, addr, detail } => {
                    eprintln!("[zeroemu] tid {}: guest fault at pc={pc:#x} addr={addr:#x}: {detail}", t.tid);
                    if !self.signal_caught(t, signal::SIGILL) {
                        self.crash_report(t, vcpu.as_ref(), "SIGILL", pc, addr, false);
                    }
                    self.force_signal(t, signal::SIGILL, SigInfo::fault(signal::SIGILL, 1, pc), pc);
                }
                Exit::Interrupted => {}
            }
        }
        drop(vcpu); // destroyed on the thread that owns it
        // Never flushed for: another thread will, or the address space goes with us.
        t.proc.mm().return_stale(stale);
        self.thread_exit(t, exit_code);
    }

    fn syscall(self: &Arc<Self>, t: &Arc<Thread>, vcpu: &mut dyn Vcpu, regs: &SyscallRegs) -> Ret {
        let sysno = self.arch.sysno(regs.nr);
        let a = regs.args;
        files::CURRENT.with(|c| c.set((t.proc.pid, t.tid, regs.nr)));
        let (pc, lr, fp) = match dump_after().map(|_| vcpu.state()) {
            Some(CpuState::Aarch64(st)) => (st.pc, st.x[30], st.x[29]),
            _ => (0, 0, 0),
        };
        t.in_syscall.enter(&SyscallSnap { nr: regs.nr, args: a, pc, lr, fp, since: monotonic_ns() });
        let ret = match sysno {
            None => Ret::Value(-ENOSYS),
            Some(no) => self.dispatch(no, t, vcpu, a),
        };
        t.in_syscall.leave();
        if let Some(counts) = &*SYSCALL_COUNTS {
            let result = if let Ret::Value(v) = ret { v.min(1) } else { 1 };
            *counts.lock().unwrap().entry((t.tid, regs.nr, result)).or_default() += 1;
        }
        if self.strace && strace_wanted(t) {
            let name = sysno.map_or_else(|| format!("syscall_{}", regs.nr), |s| format!("{s:?}"));
            let path = match sysno {
                Some(Sysno::openat | Sysno::newfstatat | Sysno::readlinkat | Sysno::faccessat | Sysno::faccessat2 | Sysno::statx | Sysno::execve | Sysno::execveat) => {
                    let at = if sysno == Some(Sysno::execve) { a[0] } else { a[1] };
                    t.proc.mm.lock().unwrap().as_mut().and_then(|mm| mm.read_cstr(at).ok()).map(|p| format!(" \"{p}\"")).unwrap_or_default()
                }
                _ => String::new(),
            };
            let shown = match &ret {
                Ret::Value(v) => v.to_string(),
                Ret::NoReturn => "<new state>".into(),
                Ret::ExitThread => "<exit>".into(),
            };
            eprintln!("[strace] {} {name}({:#x}, {:#x}, {:#x}, {:#x}){path} = {shown}", t.tid, a[0], a[1], a[2], a[3]);
        } else if matches!(ret, Ret::Value(v) if v == -ENOSYS) && verbose() {
            eprintln!("[zeroemu] unimplemented syscall {} ({sysno:?}, {:?})", regs.nr, self.arch);
        }
        ret
    }

    fn dispatch(self: &Arc<Self>, no: Sysno, t: &Arc<Thread>, vcpu: &mut dyn Vcpu, a: [u64; 6]) -> Ret {
        use Sysno::*;
        let v = match no {
            // processes and threads
            clone => return self.sys_clone(t, vcpu, a),
            fork => return self.sys_clone(t, vcpu, [signal::SIGCHLD as u64, 0, 0, 0, 0, 0]),
            vfork => return self.sys_clone(t, vcpu, [0x4100 | signal::SIGCHLD as u64, 0, 0, 0, 0, 0]),
            pipe => match self.file_syscall(pipe2, t, [a[0], 0, 0, 0, 0, 0]) {
                Ok(v) => v,
                Err(e) => -e,
            },
            execve => return self.sys_execveat(t, vcpu, -100, a[0], a[1], a[2], 0),
            execveat => return self.sys_execveat(t, vcpu, int(a[0]), a[1], a[2], a[3], a[4]),
            exit => return Ret::ExitThread,
            exit_group => {
                self.exit_group(&t.proc, (a[0] as i32 & 0xff) << 8, Some(t.tid));
                return Ret::ExitThread;
            }
            wait4 => self.sys_wait4(t, int(a[0]) as i32, a[1], a[2], a[3]),
            waitid => self.sys_waitid(t, a[0], int(a[1]) as i32, a[2], a[3], a[4]),
            kill => self.sys_kill(int(a[0]) as i32, a[1] as u32, t),
            tgkill => self.sys_tgkill(int(a[0]) as i32, int(a[1]) as i32, a[2] as u32, t),
            tkill => self.sys_tgkill(-1, int(a[0]) as i32, a[1] as u32, t),
            rt_tgsigqueueinfo => self.sys_sigqueueinfo(t, int(a[0]) as i32, Some(int(a[1]) as i32), a[2] as u32, a[3]).unwrap_or_else(|e| -e),
            rt_sigqueueinfo => self.sys_sigqueueinfo(t, int(a[0]) as i32, None, a[1] as u32, a[2]).unwrap_or_else(|e| -e),
            timer_create | timer_settime | timer_gettime | timer_getoverrun | timer_delete | setitimer | getitimer | alarm => self.timer_syscall(no, t, a).unwrap_or_else(|e| -e),
            getpid => t.proc.pid as i64,
            gettid => t.tid as i64,
            getppid => t.proc.ppid.load(Ordering::Relaxed) as i64,
            set_tid_address => {
                t.clear_child_tid.store(a[0], Ordering::Relaxed);
                t.tid as i64
            }
            // credentials, capabilities, prctl, limits, scheduling, process groups
            n if creds::handles(n) => match self.creds_syscall(n, t, a) {
                Ok(v) => v,
                Err(e) => -e,
            },

            // signals
            rt_sigaction => self.sys_rt_sigaction(t, a[0] as u32, a[1], a[2]),
            rt_sigprocmask => self.sys_rt_sigprocmask(t, a[0], a[1], a[2]),
            rt_sigsuspend => self.sys_rt_sigsuspend(t, a[0]),
            rt_sigtimedwait => self.sys_rt_sigtimedwait(t, a[0], a[1], a[2]),
            rt_sigpending => self.sys_rt_sigpending(t, a[0]),
            rt_sigreturn => return self.sys_rt_sigreturn(t, vcpu),
            sigaltstack => self.sys_sigaltstack(t, a[0], a[1]),

            // memory
            brk => self.sys_brk(t, a[0]),
            mmap => self.sys_mmap(t, a[0], a[1], a[2] as u32, a[3], int(a[4]), a[5]),
            munmap => self.sys_munmap(t, a[0], a[1]),
            mprotect => self.sys_mprotect(t, a[0], a[1], a[2] as u32),
            mremap => self.sys_mremap(t, a[0], a[1], a[2], a[3], a[4]),
            madvise => self.sys_madvise(t, a[0], a[1], a[2]),
            msync => self.sys_msync(t, a[0], a[1], a[2]),
            mlock | munlock | mlock2 => self.sys_mlock(t, a[0], a[1], if no == mlock2 { a[2] } else { 0 }),
            mlockall => self.sys_mlockall(a[0]),
            munlockall => 0,
            mincore => self.sys_mincore(t, a[0], a[1], a[2]),

            bpf => match self.sys_bpf(t, a[0], a[1], a[2]) {
                Ok(v) => v,
                Err(e) => -e,
            },

            // futexes
            futex => self.sys_futex(t, a[0], a[1] as u32, a[2] as u32, a[3], a[4], a[5] as u32),
            set_robust_list => 0,

            // mounts and namespaces
            n if self::mount::handles(n) => match self.mount_syscall(n, t, a) {
                Ok(v) => v,
                Err(e) => -e,
            },

            // sockets
            n if unix::handles(n) => match self.socket_syscall(n, t, a) {
                Ok(v) => v,
                Err(e) => -e,
            },

            // files
            n if files::handles(n) => match self.file_syscall(n, t, a) {
                Ok(v) => v,
                Err(e) => -e,
            },
            n if xattr::handles(n) => match self.xattr_syscall(n, t, a) {
                Ok(v) => v,
                Err(e) => -e,
            },

            // everything else
            n => match self.misc_syscall(n, t, vcpu, a) {
                Ok(v) => v,
                Err(e) => -e,
            },
        };
        Ret::Value(v)
    }

    /// A crash report: where it faulted and a frame-pointer backtrace, with
    /// addresses as library+offset (there is no tombstoned to write one).
    fn crash_report(&self, t: &Thread, vcpu: &dyn Vcpu, what: &str, pc: u64, addr: u64, write: bool) {
        let mut mm = t.proc.mm();
        eprintln!(
            "[zeroemu] pid {} tid {} ({}): {what} {} {addr:#x} at {}",
            t.proc.pid,
            t.tid,
            t.proc.exe.lock().unwrap(),
            if write { "writing" } else { "reading" },
            mm.symbolize(pc)
        );
        eprintln!("[zeroemu]   in {}", mm.describe(addr));
        if let CpuState::Aarch64(s) = vcpu.state() {
            eprintln!("[zeroemu]   lr {}", mm.symbolize(s.x[30]));
            let mut fp = s.x[29];
            for i in 0..16 {
                let (Ok(next), Ok(ret)) = (mm.read_u64(fp), mm.read_u64(fp + 8)) else { break };
                if ret == 0 {
                    break;
                }
                eprintln!("[zeroemu]   #{i:02} {}", mm.symbolize(ret));
                if next <= fp {
                    break;
                }
                fp = next;
            }
        }
    }

    /// For a process about to die of a signal: where its last fault was. crash_dump
    /// needs ptrace, so this is the only report such a crash gets. Faults are recorded
    /// when they happen, as ART takes and handles them all the time.
    fn report_last_fault(&self, t: &Thread) {
        let Some(f) = t.last_fault.lock().unwrap().take() else { return };
        let mut guard = t.proc.mm.lock().unwrap();
        let Some(mm) = guard.as_mut() else { return };
        eprintln!("[zeroemu]   last fault: tid {} {} {:#x} at {}", t.tid, if f.write { "writing" } else { "reading" }, f.addr, mm.symbolize(f.pc));
        eprintln!("[zeroemu]   in {}", mm.describe(f.addr));
        eprintln!("[zeroemu]   lr {}", mm.symbolize(f.lr));
        let mut fp = f.fp;
        for i in 0..24 {
            let (Ok(next), Ok(ret)) = (mm.read_u64(fp), mm.read_u64(fp + 8)) else { break };
            if ret == 0 {
                break;
            }
            eprintln!("[zeroemu]   #{i:02} {}", mm.symbolize(ret));
            if next <= fp {
                break;
            }
            fp = next;
        }
    }

    /// Called on the exiting thread's host thread after its vCPU is gone.
    fn thread_exit(self: &Arc<Self>, t: &Arc<Thread>, code: i32) {
        let proc = &t.proc;
        // A table only this thread had closes with it (pipe readers see EOF).
        if let Some(f) = t.own_files.as_ref().filter(|f| Arc::strong_count(f) == 1) {
            drop(std::mem::replace(&mut *f.lock().unwrap(), FdTable::empty()));
        }
        let ctid = t.clear_child_tid.swap(0, Ordering::Relaxed);
        if ctid != 0 && proc.mm.lock().unwrap().as_mut().is_some_and(|mm| mm.write_u32(ctid, 0).is_ok()) {
            let key = self.futex_key(t, ctid, false);
            self.futex.wake(key, 1, u32::MAX);
        }
        let (last, files_done) = {
            let mut threads = proc.threads.lock().unwrap();
            // On its own host thread: its CPU time moves to the process's as it leaves
            // the list, under the lock readers sum them under.
            proc.cpu_gone.fetch_add(crate::hv::thread_cpu_time().as_nanos() as u64, Ordering::Relaxed);
            threads.retain(|x| x.tid != t.tid);
            // A signal to the process may have been left to this thread (exit_signals,
            // kernel/signal.c). From here on no sender finds it.
            proc.pass_on(&threads, t.tid, !t.mask.load(Ordering::Relaxed));
            // The process's table, unless it is this thread's, or another goes on with it.
            let files_done = t.own_files.is_none() && threads.iter().all(|x| x.own_files.is_some());
            (threads.is_empty(), files_done)
        };
        if files_done && !last {
            // Two statements, as in process_exit.
            let files = std::mem::replace(&mut *proc.files.lock().unwrap(), FdTable::empty());
            drop(files);
        }
        self.parent_thread_gone(t);
        if last {
            let status = proc.exiting.lock().unwrap().unwrap_or(code);
            self.process_exit(proc, status);
        }
    }

    /// Ends every thread of `proc`; `except` is the caller, which exits itself.
    fn exit_group(&self, proc: &Arc<Process>, status: i32, except: Option<i32>) {
        {
            let mut ex = proc.exiting.lock().unwrap();
            if ex.is_none() {
                *ex = Some(status);
            }
        }
        for th in proc.threads.lock().unwrap().iter() {
            if Some(th.tid) != except {
                th.dying.store(true, Ordering::Release);
                th.kick();
            }
        }
    }

    fn process_exit(self: &Arc<Self>, proc: &Arc<Process>, status: i32) {
        // Closing files first lets pipe readers see EOF.
        // Two statements: the lock must be free before the files go. Closing them
        // can wait on locks whose holders are putting descriptors in this table.
        let files = std::mem::replace(&mut *proc.files.lock().unwrap(), FdTable::empty());
        drop(files);
        locks::LOCKS.release(locks::Owner::Process(proc.pid));
        let old = proc.mm.lock().unwrap().take();
        drop(old);
        // Children move before we become a zombie: whoever reaps us finds them in place.
        self.reparent_children(proc);
        *proc.status.lock().unwrap() = Some(status);
        if proc.pid == self.root_pid.load(Ordering::Relaxed) {
            let (lock, cv) = &self.exit;
            lock.lock().unwrap().get_or_insert(status); // a reboot() may have decided already
            cv.notify_all();
            return;
        }
        if let Some(parent) = self.process(proc.ppid.load(Ordering::Relaxed)) {
            self.notify_parent(&parent, proc, status);
        }
    }
}
