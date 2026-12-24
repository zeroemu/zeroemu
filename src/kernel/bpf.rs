//! bpf(2) without an eBPF machine. Maps are real tables that userspace reads
//! and writes (array, hash, LRU, per-CPU, LPM-trie and map-of-maps kinds);
//! programs are accepted and kept but never run, so socket filters, cgroup
//! hooks and tracepoints do not fire; both can be pinned in bpffs and looked
//! up by id. That is what Android's netbpfload and netd need to boot. What Android
//! needs a program to do is done in its place: `may_use_internet`, and netd's socket
//! options (inet.rs).

use super::creds::{CAP_NET_ADMIN, CAP_SYS_ADMIN};
use super::files::{File, Kind};
use super::perm::{MAY_READ, MAY_WRITE};
use super::{Kernel, Thread};
use crate::errno::*;
use crate::mm::{Backing, SharedObject};
use crate::phys::PhysMem;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};

const MAP_CREATE: u64 = 0;
const MAP_LOOKUP_ELEM: u64 = 1;
const MAP_UPDATE_ELEM: u64 = 2;
const MAP_DELETE_ELEM: u64 = 3;
const MAP_GET_NEXT_KEY: u64 = 4;
const PROG_LOAD: u64 = 5;
const OBJ_PIN: u64 = 6;
const OBJ_GET: u64 = 7;
const PROG_ATTACH: u64 = 8;
const PROG_DETACH: u64 = 9;
const PROG_GET_NEXT_ID: u64 = 11;
const MAP_GET_NEXT_ID: u64 = 12;
const PROG_GET_FD_BY_ID: u64 = 13;
const MAP_GET_FD_BY_ID: u64 = 14;
const OBJ_GET_INFO_BY_FD: u64 = 15;
const PROG_QUERY: u64 = 16;
const MAP_LOOKUP_AND_DELETE_ELEM: u64 = 21;
const MAP_FREEZE: u64 = 22;
const MAP_LOOKUP_BATCH: u64 = 24;
const MAP_LOOKUP_AND_DELETE_BATCH: u64 = 25;
const BTF_LOAD: u64 = 18;
const BTF_GET_FD_BY_ID: u64 = 19;
const BTF_GET_NEXT_ID: u64 = 23;

const HASH: u32 = 1;
const ARRAY: u32 = 2;
const PROG_ARRAY: u32 = 3;
const PERCPU_HASH: u32 = 5;
const PERCPU_ARRAY: u32 = 6;
const CGROUP_ARRAY: u32 = 8;
const LRU_HASH: u32 = 9;
const LRU_PERCPU_HASH: u32 = 10;
const LPM_TRIE: u32 = 11;
const ARRAY_OF_MAPS: u32 = 12;
const DEVMAP: u32 = 14;
const DEVMAP_HASH: u32 = 25;
const CPUMAP: u32 = 16;
const XSKMAP: u32 = 17;
const PERCPU_CGROUP_STORAGE: u32 = 21;
const RINGBUF: u32 = 27;

const BPF_NOEXIST: u64 = 1;
const BPF_EXIST: u64 = 2;
const BPF_F_RDONLY: u32 = 8;
const BPF_F_WRONLY: u32 = 16;
const BPF_F_RDONLY_PROG: u32 = 128;
/// The kernel's own "not supported" (524), which bpf(2) gives for what a map kind lacks.
const ENOTSUPP: i64 = 524;
/// bpf_attr is 144 bytes in Linux 6.6; larger structs must be zero past that.
const ATTR: usize = 144;
const MAX_INSNS: u64 = 1 << 20;

pub struct BpfObj {
    pub id: u32,
    kind: Obj,
}

enum Obj {
    Map(Map),
    Prog(Prog),
    /// Type information (libbpf loads it before the maps that refer to it).
    Btf(Vec<u8>),
}

struct Map {
    ty: u32,
    key_size: u32,
    /// What userspace passes per element (per-CPU maps: one 8-aligned slot per CPU).
    value_size: u32,
    raw_value_size: u32,
    max: u32,
    flags: u32,
    name: [u8; 16],
    data: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
    /// A ring buffer's pages, from its first mmap.
    ring: OnceLock<Arc<SharedObject>>,
}

struct Prog {
    ty: u32,
    name: [u8; 16],
    insns: Vec<u8>,
    uid: u32,
}

#[derive(Default)]
struct Registry {
    maps: BTreeMap<u32, Weak<BpfObj>>,
    progs: BTreeMap<u32, Weak<BpfObj>>,
    btfs: BTreeMap<u32, Weak<BpfObj>>,
    /// Pinned objects, by bpffs node (filesystem, inode): pinning keeps them alive.
    pins: HashMap<(usize, u64), Arc<BpfObj>>,
    /// Programs attached to a cgroup (by path) for an attach type, with
    /// their attach flags. Attaching keeps a program alive.
    attached: HashMap<(String, u32), Vec<Attached>>,
    /// netd's permission maps, for `may_use_internet`: found when its program was
    /// attached, in netd's own mount namespace. One set, as netd attaches one such
    /// program, to the root cgroup (BpfHandler.cpp); the last attached has its way.
    permissions: Permissions,
}

/// The maps netd's programs read apps' permissions from (netd.h). Which there are
/// depends on the version of Android's networking module.
#[derive(Default, Clone)]
struct Permissions {
    /// uid_permission_map, up to Android 17: BPF_PERMISSION_* bits by app id, for apps
    /// with anything but just the INTERNET permission.
    by_app: Option<Arc<BpfObj>>,
    /// uid_permission_chunk_map, from Android 17: PERMISSION_BIT_* for 1152 uids at a time.
    by_uid: Option<Arc<BpfObj>>,
    /// uid_migration_enabled_map: whether by_uid is the one to use, where both exist.
    migrated: Option<Arc<BpfObj>>,
}

/// An attached program and its attach flags.
type Attached = (Arc<BpfObj>, u32);

/// BPF_F_ALLOW_MULTI: more than one program per cgroup and attach type.
const ALLOW_MULTI: u32 = 2;

static REG: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);
static NEXT_ID: AtomicU32 = AtomicU32::new(1);

/// The same count as /sys/devices/system/cpu/possible, which libbpf sizes per-CPU
/// values by.
fn ncpus() -> u32 {
    super::cpus() as u32
}

fn is_array(ty: u32) -> bool {
    matches!(ty, ARRAY | PROG_ARRAY | PERCPU_ARRAY | CGROUP_ARRAY | ARRAY_OF_MAPS | DEVMAP | CPUMAP | XSKMAP)
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

impl Map {
    fn index(&self, key: &[u8]) -> Option<u32> {
        is_array(self.ty).then(|| u32_at(key, 0))
    }

    fn lookup(&self, key: &[u8]) -> Result<Vec<u8>, i64> {
        let data = self.data.lock().unwrap();
        if let Some(i) = self.index(key) {
            if i >= self.max {
                return Err(ENOENT);
            }
            return Ok(data.get(key).cloned().unwrap_or_else(|| vec![0; self.value_size as usize]));
        }
        if self.ty == LPM_TRIE {
            return lpm_match(&data, key).ok_or(ENOENT);
        }
        data.get(key).cloned().ok_or(ENOENT)
    }

    fn update(&self, key: &[u8], value: &[u8], flags: u64) -> Result<(), i64> {
        if flags & 3 == 3 {
            return Err(EINVAL);
        }
        let mut data = self.data.lock().unwrap();
        if let Some(i) = self.index(key) {
            if i >= self.max {
                return Err(E2BIG);
            }
            if flags & 3 == BPF_NOEXIST {
                return Err(EEXIST); // array elements always exist
            }
        } else {
            let exists = data.contains_key(key);
            match flags & 3 {
                BPF_NOEXIST if exists => return Err(EEXIST),
                BPF_EXIST if !exists => return Err(ENOENT),
                _ => {}
            }
            if !exists && data.len() >= self.max as usize {
                if !matches!(self.ty, LRU_HASH | LRU_PERCPU_HASH) {
                    return Err(E2BIG);
                }
                let victim = data.keys().next().cloned().unwrap();
                data.remove(&victim);
            }
        }
        data.insert(key.to_vec(), value.to_vec());
        Ok(())
    }

    fn delete(&self, key: &[u8]) -> Result<(), i64> {
        if self.index(key).is_some() {
            return Err(EINVAL);
        }
        self.data.lock().unwrap().remove(key).map(|_| ()).ok_or(ENOENT)
    }

    fn next_key(&self, key: Option<&[u8]>) -> Result<Vec<u8>, i64> {
        if is_array(self.ty) {
            let next = match key.map(|k| u32_at(k, 0)) {
                Some(i) if i < self.max => i + 1,
                _ => 0,
            };
            return if next < self.max { Ok(next.to_le_bytes().to_vec()) } else { Err(ENOENT) };
        }
        let data = self.data.lock().unwrap();
        let next = match key.filter(|k| data.contains_key(*k)) {
            Some(k) => data.range::<[u8], _>((std::ops::Bound::Excluded(k), std::ops::Bound::Unbounded)).next(),
            None => data.iter().next(),
        };
        next.map(|(k, _)| k.clone()).ok_or(ENOENT)
    }
}

/// What one BPF_MAP_LOOKUP_BATCH or _AND_DELETE_BATCH read.
struct Batch {
    count: u32,
    /// Where the next batch starts (out_batch).
    next: Vec<u8>,
    /// Nothing comes after it: ENOENT, with what it read.
    end: bool,
}

impl Map {
    /// Up to `max` elements from `from` (in_batch), deleted if `delete`. Hash maps
    /// number their batches with a u32 (htab_map_lookup_batch's bucket; here a place in
    /// key order, which one that deletes leaves where it was); arrays by the last key
    /// read (generic_map_lookup_batch), and can't delete. `put` stores each element at
    /// its place in the caller's arrays; none is deleted unless all are stored.
    fn batch(&self, from: Option<&[u8]>, max: u32, delete: bool, mut put: impl FnMut(u32, &[u8], &[u8]) -> Result<(), i64>) -> Result<Batch, i64> {
        let mut b = Batch { count: 0, next: Vec::new(), end: false };
        if matches!(self.ty, HASH | PERCPU_HASH | LRU_HASH | LRU_PERCPU_HASH) {
            let at = from.map_or(0, |f| u32_at(f, 0)) as usize;
            let mut data = self.data.lock().unwrap();
            let taken: Vec<Vec<u8>> = data.keys().skip(at).take(max as usize).cloned().collect();
            for k in &taken {
                put(b.count, k, &data[k])?;
                b.count += 1;
            }
            b.end = at + taken.len() >= data.len();
            if delete {
                for k in &taken {
                    data.remove(k);
                }
            }
            let next = if delete { at } else { at + taken.len() };
            b.next = (next as u32).to_le_bytes().to_vec();
            return Ok(b);
        }
        let mut prev = from.map(<[u8]>::to_vec);
        while b.count < max {
            let k = match self.next_key(prev.as_deref()) {
                Ok(k) => k,
                Err(_) => {
                    b.end = true;
                    break;
                }
            };
            put(b.count, &k, &self.lookup(&k)?)?;
            b.count += 1;
            prev = Some(k);
        }
        b.next = prev.unwrap_or_default();
        Ok(b)
    }
}

/// An LPM-trie lookup: the stored key with the longest prefix covering the
/// query (keys are a u32 prefix length followed by the data).
fn lpm_match(data: &BTreeMap<Vec<u8>, Vec<u8>>, key: &[u8]) -> Option<Vec<u8>> {
    let want = u32_at(key, 0) as usize;
    let bit = |b: &[u8], i: usize| b[4 + i / 8] >> (7 - i % 8) & 1;
    data.iter()
        .filter(|(k, _)| {
            let len = u32_at(k, 0) as usize;
            len <= want && len <= (k.len() - 4) * 8 && (0..len).all(|i| bit(k, i) == bit(key, i))
        })
        .max_by_key(|(k, _)| u32_at(k, 0))
        .map(|(_, v)| v.clone())
}

fn register(kind: Obj) -> Arc<BpfObj> {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let obj = Arc::new(BpfObj { id, kind });
    let mut reg = REG.lock().unwrap();
    let table = match obj.kind {
        Obj::Map(_) => &mut reg.maps,
        Obj::Prog(_) => &mut reg.progs,
        Obj::Btf(_) => &mut reg.btfs,
    };
    table.retain(|_, w| w.strong_count() > 0);
    table.insert(id, Arc::downgrade(&obj));
    obj
}

impl BpfObj {
    fn map(&self) -> Result<&Map, i64> {
        match &self.kind {
            Obj::Map(m) => Ok(m),
            _ => Err(EINVAL),
        }
    }
}

impl Kernel {
    fn bpf_fd(&self, t: &Thread, obj: Arc<BpfObj>) -> Result<i64, i64> {
        t.files().alloc(File::new(Kind::Bpf(obj), 0), true, 0)
    }

    /// What a program attaches to: a cgroup directory, by its path.
    fn attach_target(&self, t: &Thread, fd: u32) -> Result<String, i64> {
        let file = t.files().get(fd as i64)?;
        file.node_path().ok_or(EINVAL)
    }

    fn bpf_obj(&self, t: &Thread, fd: u32) -> Result<Arc<BpfObj>, i64> {
        match &t.files().get(fd as i64)?.kind {
            Kind::Bpf(o) => Ok(o.clone()),
            _ => Err(EINVAL),
        }
    }

    /// The path in a pin or get request (bpf_attr.pathname).
    fn bpf_path(&self, t: &Thread, attr: &[u8]) -> Result<String, i64> {
        let path = t.proc.mm().read_cstr(u64_at(attr, 0))?;
        if path.is_empty() {
            return Err(ENOENT);
        }
        Ok(path)
    }

    pub(super) fn sys_bpf(&self, t: &Arc<Thread>, cmd: u64, uattr: u64, size: u64) -> Result<i64, i64> {
        let size = (size as usize).min(4096);
        let mut attr = t.proc.mm().read_vec(uattr, size)?;
        if attr[ATTR.min(size)..].iter().any(|&b| b != 0) {
            return Err(E2BIG);
        }
        attr.resize(ATTR, 0);
        // Handing out any object by its id, and changing what is attached, isn't for
        // everyone: an app that could would give itself the permissions netd keeps in a
        // map. Linux since 5.8 asks less of an attach or a detach, having asked for the
        // capability at the program's load; SELinux keeps apps from bpf(2) altogether.
        // What each checks of its request comes before that (kernel/bpf/syscall.c).
        match cmd {
            PROG_GET_NEXT_ID | MAP_GET_NEXT_ID | BTF_GET_NEXT_ID if u32_at(&attr, 0) >= i32::MAX as u32 => return Err(EINVAL),
            MAP_GET_FD_BY_ID if u32_at(&attr, 8) & !(BPF_F_RDONLY | BPF_F_WRONLY) != 0 => return Err(EINVAL),
            _ => {}
        }
        let c = self.creds(t);
        let may = match cmd {
            PROG_GET_NEXT_ID | MAP_GET_NEXT_ID | BTF_GET_NEXT_ID | PROG_GET_FD_BY_ID | MAP_GET_FD_BY_ID | BTF_GET_FD_BY_ID => c.capable(CAP_SYS_ADMIN),
            PROG_ATTACH | PROG_DETACH => c.capable(CAP_NET_ADMIN) || c.capable(CAP_SYS_ADMIN),
            PROG_QUERY => c.capable(CAP_NET_ADMIN),
            _ => true,
        };
        if !may {
            return Err(EPERM);
        }
        if cmd == MAP_GET_FD_BY_ID && u32_at(&attr, 8) == BPF_F_RDONLY | BPF_F_WRONLY {
            return Err(EINVAL); // bpf_get_file_flag
        }
        let mm = || t.proc.mm();
        match cmd {
            MAP_CREATE => {
                let (ty, key_size, value_size, max, flags) = (u32_at(&attr, 0), u32_at(&attr, 4), u32_at(&attr, 8), u32_at(&attr, 12), u32_at(&attr, 16));
                // Local storage (cgroup, socket, inode, task) has no max_entries; a ring buffer only a size.
                let storage = matches!(ty, 19 | 21 | 24 | 28 | 29 | 32);
                if ty == 0 || (ty != RINGBUF && (key_size == 0 || value_size == 0 || (max == 0) != storage)) || (is_array(ty) && key_size != 4) || key_size > 512 || value_size > 1 << 20 {
                    return Err(EINVAL);
                }
                // ringbuf_map_alloc: a power of two, in whole pages, and nothing else.
                if ty == RINGBUF && (key_size != 0 || value_size != 0 || !max.is_power_of_two() || !(max as u64).is_multiple_of(crate::mm::program_page_size())) {
                    return Err(EINVAL);
                }
                // dev_map_alloc_check: programs may only read device maps.
                let flags = if matches!(ty, DEVMAP | DEVMAP_HASH) { flags | BPF_F_RDONLY_PROG } else { flags };
                let percpu = matches!(ty, PERCPU_HASH | PERCPU_ARRAY | LRU_PERCPU_HASH | PERCPU_CGROUP_STORAGE);
                let user_value = if percpu { value_size.div_ceil(8) * 8 * ncpus() } else { value_size };
                let mut name = [0u8; 16];
                name.copy_from_slice(&attr[28..44]);
                let obj = register(Obj::Map(Map { ty, key_size, value_size: user_value, raw_value_size: value_size, max, flags, name, data: Mutex::default(), ring: OnceLock::new() }));
                self.bpf_fd(t, obj)
            }
            MAP_LOOKUP_ELEM | MAP_UPDATE_ELEM | MAP_DELETE_ELEM | MAP_GET_NEXT_KEY | MAP_LOOKUP_AND_DELETE_ELEM => {
                let obj = self.bpf_obj(t, u32_at(&attr, 0))?;
                let m = obj.map()?;
                let (kp, vp, flags) = (u64_at(&attr, 8), u64_at(&attr, 16), u64_at(&attr, 24));
                let key = if kp == 0 { None } else { Some(mm().read_vec(kp, m.key_size as usize)?) };
                match cmd {
                    MAP_LOOKUP_ELEM => {
                        let v = m.lookup(key.as_deref().ok_or(EFAULT)?)?;
                        mm().write(vp, &v)?;
                    }
                    MAP_LOOKUP_AND_DELETE_ELEM => {
                        let k = key.ok_or(EFAULT)?;
                        let v = m.lookup(&k)?;
                        m.delete(&k)?;
                        mm().write(vp, &v)?;
                    }
                    MAP_UPDATE_ELEM => {
                        let v = mm().read_vec(vp, m.value_size as usize)?;
                        m.update(key.as_deref().ok_or(EFAULT)?, &v, flags)?;
                    }
                    MAP_DELETE_ELEM => m.delete(key.as_deref().ok_or(EFAULT)?)?,
                    _ => {
                        let next = m.next_key(key.as_deref())?;
                        mm().write(vp, &next)?;
                    }
                }
                Ok(0)
            }
            MAP_LOOKUP_BATCH | MAP_LOOKUP_AND_DELETE_BATCH => {
                // bpf_attr.batch: in_batch, out_batch, keys, values, count, map_fd,
                // elem_flags, flags.
                let (inb, outb, kp, vp) = (u64_at(&attr, 0), u64_at(&attr, 8), u64_at(&attr, 16), u64_at(&attr, 24));
                let (max, elem_flags, flags) = (u32_at(&attr, 32), u64_at(&attr, 40), u64_at(&attr, 48));
                let obj = self.bpf_obj(t, u32_at(&attr, 36))?;
                let m = obj.map()?;
                let (hashed, delete) = (matches!(m.ty, HASH | PERCPU_HASH | LRU_HASH | LRU_PERCPU_HASH), cmd == MAP_LOOKUP_AND_DELETE_BATCH);
                if !hashed && (delete || !matches!(m.ty, ARRAY | PERCPU_ARRAY)) {
                    return Err(ENOTSUPP);
                }
                // BPF_F_LOCK is for values with a spin lock, which only BTF tells of.
                if elem_flags != 0 || flags != 0 {
                    return Err(EINVAL);
                }
                if max == 0 {
                    return Ok(0);
                }
                let mut mm = mm();
                mm.write_u32(uattr + 32, 0)?;
                let from = if inb == 0 { None } else { Some(mm.read_vec(inb, if hashed { 4 } else { m.key_size as usize })?) };
                let b = m.batch(from.as_deref(), max, delete, |i, k, v| {
                    mm.write(kp.wrapping_add(i as u64 * k.len() as u64), k)?;
                    mm.write(vp.wrapping_add(i as u64 * v.len() as u64), v)
                })?;
                if hashed || b.count > 0 {
                    mm.write(outb, &b.next)?;
                }
                mm.write_u32(uattr + 32, b.count)?;
                if b.end { Err(ENOENT) } else { Ok(0) }
            }
            PROG_LOAD => {
                let (ty, cnt, insns) = (u32_at(&attr, 0), u32_at(&attr, 4) as u64, u64_at(&attr, 8));
                if cnt == 0 || cnt > MAX_INSNS {
                    return Err(if cnt == 0 { EINVAL } else { E2BIG });
                }
                let insns = mm().read_vec(insns, (cnt * 8) as usize)?;
                let (log_size, log_buf) = (u32_at(&attr, 28), u64_at(&attr, 32));
                if u32_at(&attr, 24) != 0 && log_size > 0 && log_buf != 0 {
                    mm().write(log_buf, &[0])?;
                }
                let mut name = [0u8; 16];
                name.copy_from_slice(&attr[48..64]);
                let uid = self.creds(t).euid;
                let obj = register(Obj::Prog(Prog { ty, name, insns, uid }));
                self.bpf_fd(t, obj)
            }
            OBJ_PIN => {
                // file_flags and path_fd: BPF_F_PATH_FD, a directory to start from (Linux
                // 6.5), isn't supported here or in OBJ_GET.
                if u32_at(&attr, 12) != 0 || u32_at(&attr, 16) != 0 {
                    return Err(EINVAL);
                }
                let obj = self.bpf_obj(t, u32_at(&attr, 8))?;
                let path = self.bpf_path(t, &attr)?;
                let vfs = self.vfs.as_deref().ok_or(ENOENT)?;
                let cwd = t.proc.cwd.lock().unwrap().clone();
                let (dir, name) = self.walk_parent(t, &cwd, &path)?;
                if vfs.fs_type(&dir) != "bpf" {
                    return Err(EPERM);
                }
                vfs.creatable(&dir, &name)?; // EEXIST goes before EACCES (filename_create)
                self.may_create(t, &c, &dir)?;
                let node = vfs.create(&dir, &name, 0o100600 & !t.proc.umask.load(Ordering::Relaxed), 0)?;
                self.init_owner(t, &dir, &node);
                REG.lock().unwrap().pins.insert((Arc::as_ptr(&vfs.fs_arc(&node)) as *const () as usize, node.ino), obj);
                Ok(0)
            }
            OBJ_GET => {
                // file_flags: open for reading or for writing, or for both with neither.
                let mask = match u32_at(&attr, 12) {
                    0 => MAY_READ | MAY_WRITE,
                    BPF_F_RDONLY => MAY_READ,
                    BPF_F_WRONLY => MAY_WRITE,
                    _ => return Err(EINVAL),
                };
                if u32_at(&attr, 8) != 0 || u32_at(&attr, 16) != 0 {
                    return Err(EINVAL); // bpf_fd, which is for OBJ_PIN, and path_fd
                }
                let path = self.bpf_path(t, &attr)?;
                let vfs = self.vfs.as_deref().ok_or(ENOENT)?;
                let cwd = t.proc.cwd.lock().unwrap().clone();
                let node = self.walk(t, &cwd, &path, true)?;
                self.node_permission(t, &c, &node, mask)?;
                let key = (Arc::as_ptr(&vfs.fs_arc(&node)) as *const () as usize, node.ino);
                let obj = REG.lock().unwrap().pins.get(&key).cloned().ok_or(if vfs.fs_type(&node) == "bpf" { EINVAL } else { EPERM })?;
                self.bpf_fd(t, obj)
            }
            PROG_ATTACH => {
                let target = self.attach_target(t, u32_at(&attr, 0))?;
                let prog = self.bpf_obj(t, u32_at(&attr, 4))?;
                if !matches!(prog.kind, Obj::Prog(_)) {
                    return Err(EINVAL);
                }
                let (ty, flags) = (u32_at(&attr, 8), u32_at(&attr, 12));
                let permissions = (ty == CGROUP_SOCK_CREATE).then(|| self.netd_permissions());
                let mut reg = REG.lock().unwrap();
                let list = reg.attached.entry((target, ty)).or_default();
                if flags & ALLOW_MULTI == 0 {
                    list.clear(); // one program per type: attaching replaces it
                } else if list.iter().any(|(p, _)| p.id == prog.id) {
                    return Err(EEXIST);
                }
                list.push((prog, flags));
                if let Some(p) = permissions {
                    if p.by_app.is_none() && p.by_uid.is_none() {
                        eprintln!("[zeroemu] none of netd's permission maps is where it should be: apps without the INTERNET permission can use the network");
                    }
                    reg.permissions = p;
                }
                Ok(0)
            }
            PROG_DETACH => {
                let target = self.attach_target(t, u32_at(&attr, 0))?;
                let ty = u32_at(&attr, 8);
                // A program fd picks one of several; none detaches them all.
                let prog = self.bpf_obj(t, u32_at(&attr, 4)).ok().map(|p| p.id);
                let mut reg = REG.lock().unwrap();
                let list = reg.attached.get_mut(&(target, ty)).ok_or(ENOENT)?;
                let before = list.len();
                list.retain(|(p, _)| prog.is_some_and(|id| id != p.id));
                if list.len() == before {
                    return Err(ENOENT);
                }
                Ok(0)
            }
            PROG_QUERY => {
                let target = self.attach_target(t, u32_at(&attr, 0))?;
                let ty = u32_at(&attr, 4);
                let (ids, flags): (Vec<u32>, u32) = match REG.lock().unwrap().attached.get(&(target, ty)) {
                    Some(list) => (list.iter().map(|(p, _)| p.id).collect(), list.first().map_or(0, |(_, f)| *f)),
                    None => (Vec::new(), 0),
                };
                let (ptr, room) = (u64_at(&attr, 16), u32_at(&attr, 24) as usize);
                mm().write(uattr + 12, &flags.to_le_bytes())?; // attach_flags
                mm().write(uattr + 24, &(ids.len() as u32).to_le_bytes())?; // prog_cnt
                if ptr != 0 && room > 0 {
                    let bytes: Vec<u8> = ids.iter().take(room).flat_map(|id| id.to_le_bytes()).collect();
                    mm().write(ptr, &bytes)?;
                    if room < ids.len() {
                        return Err(ENOSPC);
                    }
                }
                Ok(0)
            }
            BTF_LOAD => {
                let (data, size) = (u64_at(&attr, 0), u32_at(&attr, 16) as usize);
                if !(24..=16 << 20).contains(&size) {
                    return Err(EINVAL);
                }
                let blob = mm().read_vec(data, size)?;
                if blob[..2] != [0x9f, 0xeb] {
                    return Err(EINVAL); // BTF_MAGIC
                }
                self.bpf_fd(t, register(Obj::Btf(blob)))
            }
            PROG_GET_NEXT_ID | MAP_GET_NEXT_ID | BTF_GET_NEXT_ID => {
                let start = u32_at(&attr, 0);
                let reg = REG.lock().unwrap();
                let table = match cmd {
                    MAP_GET_NEXT_ID => &reg.maps,
                    PROG_GET_NEXT_ID => &reg.progs,
                    _ => &reg.btfs,
                };
                let next = table.range(start + 1..).find(|(_, w)| w.strong_count() > 0).map(|(&id, _)| id).ok_or(ENOENT)?;
                drop(reg);
                mm().write(uattr + 4, &next.to_le_bytes())?;
                Ok(0)
            }
            PROG_GET_FD_BY_ID | MAP_GET_FD_BY_ID | BTF_GET_FD_BY_ID => {
                let id = u32_at(&attr, 0);
                let reg = REG.lock().unwrap();
                let table = match cmd {
                    MAP_GET_FD_BY_ID => &reg.maps,
                    PROG_GET_FD_BY_ID => &reg.progs,
                    _ => &reg.btfs,
                };
                let obj = table.get(&id).and_then(Weak::upgrade).ok_or(ENOENT)?;
                drop(reg);
                self.bpf_fd(t, obj)
            }
            OBJ_GET_INFO_BY_FD => {
                let obj = self.bpf_obj(t, u32_at(&attr, 0))?;
                let (len, info) = (u32_at(&attr, 4) as usize, u64_at(&attr, 8));
                let mut out = vec![0u8; 232];
                let put = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
                let n = match &obj.kind {
                    Obj::Map(m) => {
                        for (o, v) in [(0, m.ty), (4, obj.id), (8, m.key_size), (12, m.raw_value_size), (16, m.max), (20, m.flags)] {
                            put(&mut out, o, v);
                        }
                        out[24..40].copy_from_slice(&m.name);
                        88
                    }
                    Obj::Prog(p) => {
                        put(&mut out, 0, p.ty);
                        put(&mut out, 4, obj.id);
                        out[8..16].copy_from_slice(&p.insns.iter().fold(0u64, |h, &b| h.rotate_left(5) ^ b as u64).to_le_bytes());
                        // Android requires a JIT; report the code as if compiled one-to-one.
                        put(&mut out, 16, p.insns.len() as u32);
                        put(&mut out, 20, p.insns.len() as u32);
                        put(&mut out, 48, p.uid);
                        out[64..80].copy_from_slice(&p.name);
                        put(&mut out, 84, 1); // gpl_compatible
                        232
                    }
                    // bpf_btf_info: btf (copied out if room), btf_size, id.
                    Obj::Btf(b) => {
                        let mut req = mm().read_vec(info, len.min(32))?;
                        req.resize(32, 0);
                        let (ptr, room) = (u64_at(&req, 0), u32_at(&req, 8) as usize);
                        if ptr != 0 && room >= b.len() {
                            mm().write(ptr, b)?;
                        }
                        out[0..8].copy_from_slice(&ptr.to_le_bytes());
                        put(&mut out, 8, b.len() as u32);
                        put(&mut out, 12, obj.id);
                        32
                    }
                };
                let n = n.min(len);
                mm().write(info, &out[..n])?;
                mm().write(uattr + 4, &(n as u32).to_le_bytes())?;
                Ok(0)
            }
            MAP_FREEZE => {
                self.bpf_obj(t, u32_at(&attr, 0))?.map()?;
                Ok(0)
            }
            // BPF_TOKEN_CREATE (Linux 6.9): libbpf probes for it.
            36 => Err(EINVAL),
            _ => {
                if super::verbose() {
                    eprintln!("[zeroemu] unimplemented bpf command {cmd}");
                }
                Err(EINVAL)
            }
        }
    }
}

/// BPF_CGROUP_GETSOCKOPT and BPF_CGROUP_SETSOCKOPT, the attach types of programs that
/// see getsockopt's answers and setsockopt's requests.
pub const CGROUP_GETSOCKOPT: u32 = 21;
pub const CGROUP_SETSOCKOPT: u32 = 22;
/// BPF_CGROUP_INET_SOCK_CREATE, whose programs may refuse an AF_INET or AF_INET6 socket.
const CGROUP_SOCK_CREATE: u32 = 2;

// netd.h: a permission in uid_permission_map, and the lack of one in the chunk map, where
// each uid has 7 bits, 9 uids a u64 and 128 of those a chunk.
const BPF_PERMISSION_INTERNET: u8 = 1 << 2;
const PERMISSION_BIT_NO_INTERNET: u64 = 1 << 2;
const PERMISSION_COUNT: u32 = 7;
const UIDS_PER_INT64: u32 = 64 / PERMISSION_COUNT;
const CHUNK_INT64_COUNT: u32 = 128;
/// Uids Android runs isolated services under (AID_APP_ZYGOTE_ISOLATED_START to
/// AID_ISOLATED_END), in each user's range of ids.
const ISOLATED: std::ops::RangeInclusive<u32> = 90000..=99999;
/// AID_USER_OFFSET: how many ids each Android user has.
const PER_USER: u32 = 100000;

/// Whether a program of `attach_type` is attached to some cgroup: programs never run
/// here, so what one would have done is done in its place where Android needs it.
pub fn cgroup_hooked(attach_type: u32) -> bool {
    REG.lock().unwrap().hooked(attach_type)
}

impl Registry {
    fn hooked(&self, attach_type: u32) -> bool {
        self.attached.iter().any(|((_, ty), list)| *ty == attach_type && !list.is_empty())
    }
}

/// Whether `uid` is an isolated process's. They aren't in netd's maps: on a device SELinux
/// keeps them from any socket but a unix one (isolated_app_all.te), and nothing here
/// enforces its policy, so an app could otherwise reach the network through an isolated
/// service.
pub fn isolated(uid: u32) -> bool {
    ISOLATED.contains(&(uid % PER_USER))
}

/// Whether a process with real uid `uid` may make an AF_INET or AF_INET6 socket: what
/// netd's inet_create program (Connectivity's bpf/progs/netd.c) decides from its
/// permission maps while it is attached, EPERM if the app lacks the INTERNET permission.
/// An app that isn't in them has it.
pub fn may_use_internet(uid: u32) -> Result<(), i64> {
    let maps = {
        let reg = REG.lock().unwrap();
        if !reg.hooked(CGROUP_SOCK_CREATE) {
            return Ok(());
        }
        reg.permissions.clone()
    };
    if maps.internet(uid) { Ok(()) } else { Err(EPERM) }
}

impl Permissions {
    fn internet(&self, uid: u32) -> bool {
        let get = |m: &Option<Arc<BpfObj>>, key: u32| m.as_ref()?.map().ok()?.lookup(&key.to_le_bytes()).ok();
        let migrated = self.migrated.is_none() || get(&self.migrated, 0).is_some_and(|v| v[0] != 0);
        if self.by_uid.is_some() && migrated {
            // get_chunk_permissions
            let (word, place) = (uid / UIDS_PER_INT64, uid % UIDS_PER_INT64);
            let Some(chunk) = get(&self.by_uid, word / CHUNK_INT64_COUNT) else { return true };
            let bits = u64_at(&chunk, (word % CHUNK_INT64_COUNT) as usize * 8) >> (place * PERMISSION_COUNT);
            return bits & PERMISSION_BIT_NO_INTERNET == 0;
        }
        // get_app_permissions: an app has the same app id for every user.
        get(&self.by_app, uid % PER_USER).is_none_or(|v| v[0] & BPF_PERMISSION_INTERNET != 0)
    }
}

impl Kernel {
    fn netd_permissions(&self) -> Permissions {
        // `internet` counts on these kinds and sizes (netd.c).
        let map = |name: &str, ty: u32, value: u32| {
            let found = self.pinned(&format!("/sys/fs/bpf/netd_shared/map_netd_{name}"))?;
            let known = found.map().is_ok_and(|m| (m.ty, m.key_size, m.value_size) == (ty, 4, value));
            if !known {
                eprintln!("[zeroemu] netd's {name} isn't as zeroemu knows it, and isn't used");
            }
            known.then_some(found)
        };
        Permissions {
            by_app: map("uid_permission_map", HASH, 1),
            by_uid: map("uid_permission_chunk_map", HASH, CHUNK_INT64_COUNT * 8),
            migrated: map("uid_migration_enabled_map", ARRAY, 1),
        }
    }

    /// The object pinned at `path`, in the caller's mount namespace.
    fn pinned(&self, path: &str) -> Option<Arc<BpfObj>> {
        let vfs = self.vfs.as_deref()?;
        let node = vfs.resolve("/", path, true).ok()?;
        let key = (Arc::as_ptr(&vfs.fs_arc(&node)) as *const () as usize, node.ino);
        REG.lock().unwrap().pins.get(&key).cloned()
    }

    /// Element 0 of the map pinned at `path`, as a u32: what a program reads from a
    /// one-entry array. None if nothing is pinned there.
    pub(super) fn pinned_u32(&self, path: &str) -> Option<u32> {
        let obj = self.pinned(path)?;
        let m = obj.map().ok().filter(|m| m.key_size == 4)?;
        let v = m.lookup(&0u32.to_le_bytes()).ok()?;
        (v.len() >= 4).then(|| u32_at(&v, 0))
    }
}

/// mmap of a map: only a ring buffer here. Its first page has the consumer's position
/// and is the only one that may be writable; the producer's position follows, then
/// the data, which Linux maps twice running so that records can wrap. Programs never
/// run, so nothing is produced: it stays empty, all zeros.
pub fn mmap(o: &BpfObj, phys: &Arc<PhysMem>, offset: u64, len: u64, prot: u32, shared: bool, max_prot: &mut u32) -> Result<Backing, i64> {
    const PROT_WRITE: u32 = 2;
    const PROT_EXEC: u32 = 4;
    let Obj::Map(m) = &o.kind else { return Err(ENODEV) };
    if m.ty != RINGBUF {
        return Err(ENODEV);
    }
    if !shared {
        return Err(EINVAL);
    }
    let page = crate::mm::program_page_size();
    let len = len.div_ceil(page).saturating_mul(page);
    *max_prot &= !PROT_EXEC;
    if prot & PROT_WRITE != 0 {
        if offset != 0 || len != page {
            return Err(EPERM);
        }
    } else {
        *max_prot &= !PROT_WRITE;
    }
    if offset.saturating_add(len) > 2 * page + 2 * m.max as u64 {
        return Err(EINVAL);
    }
    let obj = m.ring.get_or_init(|| SharedObject::new(phys.clone())).clone();
    Ok(Backing::Shared { obj, offset })
}

/// /proc/<pid>/fd's name for an open bpf object.
pub fn file_name(o: &BpfObj) -> &'static str {
    match o.kind {
        Obj::Map(_) => "anon_inode:bpf-map",
        Obj::Prog(_) => "anon_inode:bpf-prog",
        Obj::Btf(_) => "anon_inode:btf",
    }
}
