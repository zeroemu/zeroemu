//! Credentials and capabilities: real/effective/saved/fs ids, supplementary
//! groups, the five capability sets and securebits, with Linux's rules for
//! how id changes and execve transform them (kernel/sys.c, kernel/groups.c,
//! kernel/capability.c, security/commoncap.c). File permission checks that
//! use them are in perm.rs. Kept per process rather than per thread
//! (bionic, unlike glibc, never relies on per-thread credentials).

use super::perm::{S_ISGID, S_ISUID};
use super::{Kernel, Thread};
use crate::arch::Sysno;
use crate::errno::*;
use crate::vfs::{S_IFDIR, S_IFMT, Stat};
use std::sync::Arc;

pub const CAP_LAST_CAP: u32 = 40;
pub const CAP_ALL: u64 = (1 << (CAP_LAST_CAP + 1)) - 1;
pub const CAP_KILL: u32 = 5;
pub const CAP_SETGID: u32 = 6;
pub const CAP_SETUID: u32 = 7;
pub const CAP_SETPCAP: u32 = 8;
pub const CAP_NET_BIND_SERVICE: u32 = 10;
pub const CAP_NET_ADMIN: u32 = 12;
pub const CAP_NET_RAW: u32 = 13;
pub const CAP_SYS_PTRACE: u32 = 19;
pub const CAP_SYS_ADMIN: u32 = 21;
pub const CAP_SYS_BOOT: u32 = 22;
pub const CAP_SYS_NICE: u32 = 23;
pub const CAP_SYS_RESOURCE: u32 = 24;
/// What follows fsuid changes: CHOWN, DAC_OVERRIDE, DAC_READ_SEARCH, FOWNER,
/// FSETID, LINUX_IMMUTABLE, MKNOD, MAC_OVERRIDE.
const CAP_FS_SET: u64 = 0x1f | 1 << 9 | 1 << 27 | 1 << 32;

const SECURE_NOROOT: u32 = 1 << 0;
const SECURE_NO_SETUID_FIXUP: u32 = 1 << 2;
const SECURE_KEEP_CAPS: u32 = 1 << 4;
const SECURE_KEEP_CAPS_LOCKED: u32 = 1 << 5;
const SECURE_NO_CAP_AMBIENT_RAISE: u32 = 1 << 6;
const SECURE_ALL_BITS: u64 = 0x55;
const SECURE_ALL_LOCKS: u64 = 0xaa;

const CAP_V1: u32 = 0x1998_0330;
const CAP_V2: u32 = 0x2007_1026;
const CAP_V3: u32 = 0x2008_0522;
const NGROUPS_MAX: u64 = 65536;
/// (uid_t)-1: "unchanged" for set*id, never a valid id.
const NO_ID: u32 = u32::MAX;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Creds {
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub fsuid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub fsgid: u32,
    /// Sorted, as Linux keeps them.
    pub groups: Vec<u32>,
    pub inh: u64,
    pub prm: u64,
    pub eff: u64,
    pub bnd: u64,
    pub amb: u64,
    pub securebits: u32,
}

impl Creds {
    /// The first process: root with every capability.
    pub fn root() -> Creds {
        Creds { uid: 0, euid: 0, suid: 0, fsuid: 0, gid: 0, egid: 0, sgid: 0, fsgid: 0, groups: Vec::new(), inh: 0, prm: CAP_ALL, eff: CAP_ALL, bnd: CAP_ALL, amb: 0, securebits: 0 }
    }

    pub fn capable(&self, cap: u32) -> bool {
        self.eff & 1 << cap != 0
    }

    /// access(2) for a file with attributes `st`; `want` is R_OK|W_OK|X_OK. Unlike
    /// open, it asks about the real ids, whose only capabilities are root's,
    /// unless `effective` (AT_EACCESS).
    pub fn may_access(&self, st: &Stat, want: u32, effective: bool) -> bool {
        const NO_SETUID_FIXUP: u32 = 1 << 2;
        const DAC_OVERRIDE: u64 = 1 << 1;
        const DAC_READ_SEARCH: u64 = 1 << 2;
        let (uid, gid, caps) = if effective {
            (self.fsuid, self.fsgid, self.eff)
        } else if self.secure(NO_SETUID_FIXUP) {
            (self.uid, self.gid, self.eff)
        } else {
            (self.uid, self.gid, if self.uid == 0 { self.prm } else { 0 })
        };
        let class = if st.uid == uid {
            st.mode >> 6
        } else if st.gid == gid || self.groups.contains(&st.gid) {
            st.mode >> 3
        } else {
            st.mode
        };
        if want & !class & 7 == 0 {
            return true;
        }
        let dir = st.mode & S_IFMT == S_IFDIR;
        // Even DAC_OVERRIDE only runs what something could run.
        if caps & DAC_OVERRIDE != 0 && (want & 1 == 0 || dir || st.mode & 0o111 != 0) {
            return true;
        }
        caps & DAC_READ_SEARCH != 0 && want & !(4 | if dir { 1 } else { 0 }) == 0
    }

    fn secure(&self, bit: u32) -> bool {
        self.securebits & bit != 0
    }

    /// The credentials execve gives the program it runs from `file`
    /// (bprm_fill_uid, then cap_bprm_creds_from_file), and what else the exec
    /// does ([Exec]). `nnp` is the caller's no_new_privs. Fails as Linux does
    /// when the file's capabilities are set effective but the bounding set
    /// holds back some.
    pub fn exec(&self, file: &ExecFile, nnp: bool) -> Result<(Creds, Exec), i64> {
        let old = self;
        let mut new = self.clone();
        let mut per_clear = false;
        // A set-user-id file runs as its owner, a set-group-id file that its
        // group can run as its group, unless the mount or no_new_privs says not;
        // either clears the personality flags, even with the ids unchanged.
        if !file.nosuid && !nnp {
            if file.mode & S_ISUID != 0 {
                new.euid = file.uid;
                per_clear = true;
            }
            if file.mode & (S_ISGID | 0o010) == S_ISGID | 0o010 {
                new.egid = file.gid;
                per_clear = true;
            }
        }
        // pP' = (X & fP) | (pI & fI), and the file's effective bit.
        let caps = file.caps.filter(|_| !file.nosuid);
        let mut effective = false;
        new.prm = 0;
        if let Some(fc) = caps {
            effective = fc.eff;
            new.prm = old.bnd & fc.prm | old.inh & fc.inh;
            // A program that expects its capabilities in force and wouldn't
            // get them all isn't run.
            if fc.eff && fc.prm & !new.prm != 0 {
                return Err(EPERM);
            }
        }
        // Root's compatibility rule (handle_privileged_root): a real or effective
        // uid of 0 has every capability the bounding and inheritable sets allow,
        // and an effective uid of 0 has them in force. Not for a set-user-id-root
        // file that also has capabilities, run by someone else.
        if !old.secure(SECURE_NOROOT) && !(caps.is_some() && new.uid != 0 && new.euid == 0) {
            if new.euid == 0 || new.uid == 0 {
                new.prm = old.bnd | old.inh;
            }
            if new.euid == 0 {
                effective = true;
            }
        }
        // Capabilities the file would add clear them too, judged before
        // no_new_privs takes them back.
        per_clear |= new.prm & !old.prm != 0;
        let setid = new.euid != old.uid || new.egid != old.gid;
        // With no_new_privs, nothing is gained: the ids stay the real ones and
        // the permitted set stays inside the old one. (Without ptrace, nothing
        // else makes an exec unsafe here.)
        if nnp && (setid || new.prm & !old.prm != 0) {
            new.euid = new.uid;
            new.egid = new.gid;
            new.prm &= old.prm;
        }
        new.suid = new.euid;
        new.fsuid = new.euid;
        new.sgid = new.egid;
        new.fsgid = new.egid;
        if caps.is_some() || setid {
            new.amb = 0;
        }
        new.prm |= new.amb;
        new.eff = if effective { new.prm } else { new.amb };
        new.securebits &= !SECURE_KEEP_CAPS;
        let secure = setid || new.uid != 0 && (effective || new.prm & !new.amb != 0);
        Ok((new, Exec { secure, per_clear }))
    }

    /// What a [res]uid change does to the capability sets (cap_emulate_setxuid).
    fn fix_setuid(&mut self, old: &Creds) {
        if self.secure(SECURE_NO_SETUID_FIXUP) {
            return;
        }
        let had_root = old.uid == 0 || old.euid == 0 || old.suid == 0;
        if had_root && self.uid != 0 && self.euid != 0 && self.suid != 0 {
            if !self.secure(SECURE_KEEP_CAPS) {
                self.prm = 0;
                self.eff = 0;
            }
            self.amb = 0;
        }
        if old.euid == 0 && self.euid != 0 {
            self.eff = 0;
        }
        if old.euid != 0 && self.euid == 0 {
            self.eff = self.prm;
        }
    }

    fn fix_setfsuid(&mut self, old: &Creds) {
        if self.secure(SECURE_NO_SETUID_FIXUP) {
            return;
        }
        if old.fsuid == 0 && self.fsuid != 0 {
            self.eff &= !CAP_FS_SET;
        }
        if old.fsuid != 0 && self.fsuid == 0 {
            self.eff |= self.prm & CAP_FS_SET;
        }
    }

    /// Whether these credentials may signal a process holding `target`.
    pub fn may_kill(&self, target: &Creds) -> bool {
        [self.euid, self.uid].iter().any(|&u| u == target.suid || u == target.uid) || self.capable(CAP_KILL)
    }

    /// __ptrace_may_access with PTRACE_MODE_REALCREDS: our real uid and gid
    /// equal all three of the target's user ids and all three of its group ids.
    pub fn same_real_ids(&self, target: &Creds) -> bool {
        [target.uid, target.euid, target.suid].iter().all(|&u| u == self.uid) && [target.gid, target.egid, target.sgid].iter().all(|&g| g == self.gid)
    }

    /// cap_safe_nice: the target's permitted set must fit inside ours unless
    /// we hold CAP_SYS_NICE. setpriority, ioprio_set and the schedulers share it.
    pub fn safe_nice(&self, target: &Creds) -> bool {
        target.prm & !self.prm == 0 || self.capable(CAP_SYS_NICE)
    }
}

/// What execve does besides giving new credentials.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Exec {
    /// A secure exec (AT_SECURE: the dynamic linker then ignores LD_*
    /// variables, and the stack limit is held to 8 MiB).
    pub secure: bool,
    /// The personality flags that weaken an address space go
    /// (PER_CLEAR_ON_SETID, bprm->per_clear).
    pub per_clear: bool,
}

/// What execve takes from the file it runs: owner, group and mode for the
/// set-id bits, its capabilities, and whether its mount is nosuid.
#[derive(Clone, Copy, Debug, Default)]
pub struct ExecFile {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub caps: Option<FileCaps>,
    pub nosuid: bool,
}

/// A file's capabilities (security.capability).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileCaps {
    pub prm: u64,
    pub inh: u64,
    /// In force from the start, rather than only permitted.
    pub eff: bool,
}

impl FileCaps {
    /// The attribute's value as get_vfs_caps_from_disk reads it: a le32 of
    /// revision and flags, then (permitted, inheritable) le32 pairs, one for
    /// revision 1 and two for 2 and 3, and for 3 the root uid of the user
    /// namespace they belong to. Caps for another namespace's root are none
    /// here, as there is only the first. A wrong size or revision fails execve.
    pub fn parse(v: &[u8]) -> Result<Option<FileCaps>, i64> {
        const REVISION_MASK: u32 = 0xff00_0000;
        const FLAGS_EFFECTIVE: u32 = 1;
        // Linux reads it into a buffer of revision 3's size.
        if v.len() > 24 {
            return Err(ERANGE);
        }
        let word = |i: usize| v.get(i * 4..i * 4 + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
        let magic = word(0).ok_or(EINVAL)?;
        let words = match (magic & REVISION_MASK) >> 24 {
            1 if v.len() == 12 => 1,
            2 if v.len() == 20 => 2,
            3 if v.len() == 24 => 2,
            _ => return Err(EINVAL),
        };
        if magic & REVISION_MASK == 0x0300_0000 && word(5) != Some(0) {
            return Ok(None);
        }
        let (mut prm, mut inh) = (0u64, 0u64);
        for i in 0..words {
            prm |= (word(1 + 2 * i).unwrap() as u64) << (32 * i);
            inh |= (word(2 + 2 * i).unwrap() as u64) << (32 * i);
        }
        Ok(Some(FileCaps { prm: prm & CAP_ALL, inh: inh & CAP_ALL, eff: magic & FLAGS_EFFECTIVE != 0 }))
    }
}

fn cap_valid(cap: u64) -> bool {
    cap <= CAP_LAST_CAP as u64
}

/// Syscalls served by creds.rs, control.rs and sched.rs.
pub fn handles(no: Sysno) -> bool {
    use Sysno::*;
    matches!(
        no,
        getuid | geteuid | getgid | getegid | setuid | setgid | setreuid | setregid | setresuid | setresgid | getresuid | getresgid
            | setfsuid | setfsgid | getgroups | setgroups | capget | capset | prctl | seccomp | getrlimit | setrlimit | prlimit64
            | personality | sethostname | setdomainname | reboot | process_vm_readv | process_vm_writev | setpriority | getpriority
            | sched_setscheduler | sched_getscheduler | sched_setparam | sched_getparam | sched_setattr | sched_getattr
            | sched_get_priority_max | sched_get_priority_min | sched_rr_get_interval | ioprio_set | ioprio_get | setpgid | getpgid
            | getpgrp | getsid | setsid
    )
}

impl Kernel {
    pub(super) fn creds_syscall(self: &Arc<Self>, no: Sysno, t: &Arc<Thread>, a: [u64; 6]) -> Result<i64, i64> {
        use Sysno::*;
        let id = |i: usize| a[i] as u32;
        match no {
            getuid => Ok(self.creds(t).uid as i64),
            geteuid => Ok(self.creds(t).euid as i64),
            getgid => Ok(self.creds(t).gid as i64),
            getegid => Ok(self.creds(t).egid as i64),
            getresuid | getresgid => {
                let c = self.creds(t);
                let ids = if no == getresuid { [c.uid, c.euid, c.suid] } else { [c.gid, c.egid, c.sgid] };
                let mut mm = t.proc.mm();
                for (i, v) in ids.into_iter().enumerate() {
                    mm.write_u32(a[i], v)?;
                }
                Ok(0)
            }
            setuid | setgid => self.set_id(t, no == setuid, id(0)),
            setreuid | setregid => self.set_re_id(t, no == setreuid, id(0), id(1)),
            setresuid | setresgid => self.set_res_id(t, no == setresuid, [id(0), id(1), id(2)]),
            setfsuid | setfsgid => Ok(self.set_fs_id(t, no == setfsuid, id(0)) as i64),
            getgroups => {
                let size = super::int(a[0]);
                let groups = self.creds(t).groups;
                if size < 0 {
                    return Err(EINVAL);
                }
                if size == 0 {
                    return Ok(groups.len() as i64);
                }
                if (size as usize) < groups.len() {
                    return Err(EINVAL);
                }
                let bytes: Vec<u8> = groups.iter().flat_map(|g| g.to_le_bytes()).collect();
                t.proc.mm().write(a[1], &bytes)?;
                Ok(groups.len() as i64)
            }
            setgroups => {
                let size = super::int(a[0]);
                if !self.creds(t).capable(CAP_SETGID) {
                    return Err(EPERM);
                }
                if size < 0 || size as u64 > NGROUPS_MAX {
                    return Err(EINVAL);
                }
                let raw = if size > 0 { t.proc.mm().read_vec(a[1], size as usize * 4)? } else { Vec::new() };
                let mut groups: Vec<u32> = raw.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
                groups.sort_unstable();
                t.proc.creds.lock().unwrap().groups = groups;
                Ok(0)
            }
            capget => self.capget(t, a[0], a[1]),
            capset => self.capset(t, a[0], a[1]),
            setpgid | getpgid | getpgrp | getsid | setsid => self.pgrp_syscall(no, t, a),
            n if super::sched::handles(n) => self.sched_syscall(n, t, a),
            n => self.control_syscall(n, t, a),
        }
    }

    pub(super) fn creds(&self, t: &Thread) -> Creds {
        t.proc.creds.lock().unwrap().clone()
    }

    /// commit_creds: gaining caps or changing identity makes the process
    /// dumpable only as fs.suid_dumpable says (0, not at all, unless changed)
    /// and clears the caller's parent-death signal. The
    /// dumpable bit is stored before the new ids are published, so a
    /// process_vm reader that observes the new ids also observes it
    /// (a reader samples creds, then dumpable).
    fn commit(&self, t: &Thread, new: Creds) {
        let suid_dumpable = self.sysctl.get("fs/suid_dumpable").trim().parse().unwrap_or(0);
        let mut c = t.proc.creds.lock().unwrap();
        let changed = c.euid != new.euid || c.egid != new.egid || c.fsuid != new.fsuid || c.fsgid != new.fsgid || new.prm & !c.prm != 0;
        if changed {
            t.proc.attrs.lock().unwrap().dumpable = suid_dumpable;
            t.attrs.lock().unwrap().pdeathsig = 0;
        }
        *c = new;
    }

    fn set_id(&self, t: &Thread, user: bool, v: u32) -> Result<i64, i64> {
        if v == NO_ID {
            return Err(EINVAL);
        }
        let old = self.creds(t);
        let mut new = old.clone();
        let (r, e, s, f) = if user { (&mut new.uid, &mut new.euid, &mut new.suid, &mut new.fsuid) } else { (&mut new.gid, &mut new.egid, &mut new.sgid, &mut new.fsgid) };
        if old.capable(if user { CAP_SETUID } else { CAP_SETGID }) {
            *r = v;
            *s = v;
        } else if v != *r && v != *s {
            return Err(EPERM);
        }
        *e = v;
        *f = v;
        if user {
            new.fix_setuid(&old);
        }
        self.commit(t, new);
        Ok(0)
    }

    fn set_re_id(&self, t: &Thread, user: bool, rv: u32, ev: u32) -> Result<i64, i64> {
        let old = self.creds(t);
        let cap = old.capable(if user { CAP_SETUID } else { CAP_SETGID });
        let mut new = old.clone();
        let (r, e, s, f) = if user { (&mut new.uid, &mut new.euid, &mut new.suid, &mut new.fsuid) } else { (&mut new.gid, &mut new.egid, &mut new.sgid, &mut new.fsgid) };
        let (or, oe, os) = (*r, *e, *s);
        if rv != NO_ID {
            if rv != or && rv != oe && !cap {
                return Err(EPERM);
            }
            *r = rv;
        }
        if ev != NO_ID {
            if ev != or && ev != oe && ev != os && !cap {
                return Err(EPERM);
            }
            *e = ev;
        }
        if rv != NO_ID || (ev != NO_ID && ev != or) {
            *s = *e;
        }
        *f = *e;
        if user {
            new.fix_setuid(&old);
        }
        self.commit(t, new);
        Ok(0)
    }

    fn set_res_id(&self, t: &Thread, user: bool, v: [u32; 3]) -> Result<i64, i64> {
        let old = self.creds(t);
        let cur = if user { [old.uid, old.euid, old.suid, old.fsuid] } else { [old.gid, old.egid, old.sgid, old.fsgid] };
        let noop = (v[0] == NO_ID || v[0] == cur[0]) && (v[1] == NO_ID || v[1] == cur[1] && v[1] == cur[3]) && (v[2] == NO_ID || v[2] == cur[2]);
        if noop {
            return Ok(0); // succeeds without privilege
        }
        let foreign = v.iter().any(|&n| n != NO_ID && !cur[..3].contains(&n));
        if foreign && !old.capable(if user { CAP_SETUID } else { CAP_SETGID }) {
            return Err(EPERM);
        }
        let mut new = old.clone();
        let ids = if user { [&mut new.uid, &mut new.euid, &mut new.suid] } else { [&mut new.gid, &mut new.egid, &mut new.sgid] };
        for (slot, &n) in ids.into_iter().zip(&v) {
            if n != NO_ID {
                *slot = n;
            }
        }
        if user {
            new.fsuid = new.euid;
            new.fix_setuid(&old);
        } else {
            new.fsgid = new.egid;
        }
        self.commit(t, new);
        Ok(0)
    }

    /// setfsuid/setfsgid return the previous value whether or not they succeed.
    fn set_fs_id(&self, t: &Thread, user: bool, v: u32) -> u32 {
        let old = self.creds(t);
        let ids = if user { [old.uid, old.euid, old.suid, old.fsuid] } else { [old.gid, old.egid, old.sgid, old.fsgid] };
        let prev = ids[3];
        if v == NO_ID || v == prev || !(ids.contains(&v) || old.capable(if user { CAP_SETUID } else { CAP_SETGID })) {
            return prev;
        }
        let mut new = old.clone();
        if user {
            new.fsuid = v;
            new.fix_setfsuid(&old);
        } else {
            new.fsgid = v;
        }
        self.commit(t, new);
        prev
    }

    /// Validates a capability header; a bad version is answered with the
    /// preferred one. Returns the number of 32-bit words per set.
    fn cap_version(&self, t: &Thread, hdr: u64) -> Result<usize, i64> {
        let mut mm = t.proc.mm();
        match mm.read_u32(hdr)? {
            CAP_V1 => Ok(1),
            CAP_V2 | CAP_V3 => Ok(2),
            _ => {
                mm.write_u32(hdr, CAP_V3)?;
                Err(EINVAL)
            }
        }
    }

    fn capget(&self, t: &Thread, hdr: u64, data: u64) -> Result<i64, i64> {
        let words = match self.cap_version(t, hdr) {
            Err(EINVAL) if data == 0 => return Ok(0), // libcap's version probe
            r => r?,
        };
        if data == 0 {
            return Ok(0);
        }
        let pid = t.proc.mm().read_u32(hdr + 4)? as i32;
        if pid < 0 {
            return Err(EINVAL);
        }
        let c = if pid == 0 || pid == t.proc.pid { self.creds(t) } else { self.live_process(pid).ok_or(ESRCH)?.creds.lock().unwrap().clone() };
        let mut out = Vec::new();
        for w in 0..words {
            for set in [c.eff, c.prm, c.inh] {
                out.extend_from_slice(&((set >> (32 * w)) as u32).to_le_bytes());
            }
        }
        t.proc.mm().write(data, &out)?;
        Ok(0)
    }

    fn capset(&self, t: &Thread, hdr: u64, data: u64) -> Result<i64, i64> {
        let words = self.cap_version(t, hdr)?;
        let pid = t.proc.mm().read_u32(hdr + 4)? as i32;
        if pid != 0 && pid != t.proc.pid {
            return Err(EPERM);
        }
        let raw = t.proc.mm().read_vec(data, words * 12)?;
        let word = |w: usize, i: usize| u32::from_le_bytes(raw[w * 12 + i * 4..w * 12 + i * 4 + 4].try_into().unwrap()) as u64;
        let set = |i: usize| (0..words).fold(0u64, |acc, w| acc | word(w, i) << (32 * w)) & CAP_ALL;
        let (eff, prm, inh) = (set(0), set(1), set(2));
        let old = self.creds(t);
        let subset = |a: u64, b: u64| a & !b == 0;
        if (!old.capable(CAP_SETPCAP) && !subset(inh, old.inh | old.prm)) || !subset(inh, old.inh | old.bnd) || !subset(prm, old.prm) || !subset(eff, prm) {
            return Err(EPERM);
        }
        let mut new = old.clone();
        new.eff = eff;
        new.prm = prm;
        new.inh = inh;
        new.amb &= prm & inh;
        self.commit(t, new);
        Ok(0)
    }

    /// The capability prctls: bounding set, ambient set, securebits, keepcaps.
    pub(super) fn cap_prctl(&self, t: &Thread, op: u64, a: [u64; 6]) -> Result<i64, i64> {
        const PR_GET_KEEPCAPS: u64 = 7;
        const PR_SET_KEEPCAPS: u64 = 8;
        const PR_CAPBSET_READ: u64 = 23;
        const PR_CAPBSET_DROP: u64 = 24;
        const PR_GET_SECUREBITS: u64 = 27;
        const PR_SET_SECUREBITS: u64 = 28;
        const PR_CAP_AMBIENT: u64 = 47;
        let old = self.creds(t);
        let mut new = old.clone();
        match op {
            PR_GET_KEEPCAPS => return Ok(old.secure(SECURE_KEEP_CAPS) as i64),
            PR_SET_KEEPCAPS => {
                if a[1] > 1 {
                    return Err(EINVAL);
                }
                if old.secure(SECURE_KEEP_CAPS_LOCKED) {
                    return Err(EPERM);
                }
                new.securebits = if a[1] == 1 { old.securebits | SECURE_KEEP_CAPS } else { old.securebits & !SECURE_KEEP_CAPS };
            }
            PR_CAPBSET_READ => return if cap_valid(a[1]) { Ok((old.bnd >> a[1] & 1) as i64) } else { Err(EINVAL) },
            PR_CAPBSET_DROP => {
                if !old.capable(CAP_SETPCAP) {
                    return Err(EPERM);
                }
                if !cap_valid(a[1]) {
                    return Err(EINVAL);
                }
                new.bnd &= !(1 << a[1]);
            }
            PR_GET_SECUREBITS => return Ok(old.securebits as i64),
            PR_SET_SECUREBITS => {
                let (cur, want) = (old.securebits as u64, a[1]);
                let locked = cur & SECURE_ALL_LOCKS;
                if (locked >> 1) & (cur ^ want) != 0 || locked & !want != 0 || want & !(SECURE_ALL_LOCKS | SECURE_ALL_BITS) != 0 || !old.capable(CAP_SETPCAP) {
                    return Err(EPERM);
                }
                new.securebits = want as u32;
            }
            PR_CAP_AMBIENT => {
                const IS_SET: u64 = 1;
                const RAISE: u64 = 2;
                const LOWER: u64 = 3;
                const CLEAR_ALL: u64 = 4;
                if a[1] == CLEAR_ALL {
                    if a[2] | a[3] | a[4] != 0 {
                        return Err(EINVAL);
                    }
                    new.amb = 0;
                } else {
                    if !cap_valid(a[2]) || a[3] | a[4] != 0 {
                        return Err(EINVAL);
                    }
                    let bit = 1u64 << a[2];
                    match a[1] {
                        IS_SET => return Ok((old.amb & bit != 0) as i64),
                        RAISE if old.prm & bit == 0 || old.inh & bit == 0 || old.secure(SECURE_NO_CAP_AMBIENT_RAISE) => return Err(EPERM),
                        RAISE => new.amb |= bit,
                        LOWER => new.amb &= !bit,
                        _ => return Err(EINVAL),
                    }
                }
            }
            _ => return Err(EINVAL),
        }
        self.commit(t, new);
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(uid: u32) -> Creds {
        Creds { uid, euid: uid, suid: uid, fsuid: uid, prm: 0, eff: 0, ..Creds::root() }
    }

    #[test]
    fn leaving_root_drops_capabilities_unless_kept() {
        let root = Creds::root();
        let mut c = Creds { uid: 1000, euid: 1000, suid: 1000, ..root.clone() };
        c.fix_setuid(&root);
        assert_eq!((c.prm, c.eff, c.amb), (0, 0, 0));
        let kept = Creds { securebits: SECURE_KEEP_CAPS, amb: 1, ..root.clone() };
        let mut c = Creds { uid: 1000, euid: 1000, suid: 1000, ..kept.clone() };
        c.fix_setuid(&kept);
        assert_eq!((c.prm, c.eff, c.amb), (CAP_ALL, 0, 0));
        // only the effective uid leaves root: effective set cleared, then restored
        let mut c = Creds { euid: 1000, ..root.clone() };
        c.fix_setuid(&root);
        assert_eq!((c.prm, c.eff), (CAP_ALL, 0));
        let back = c.clone();
        c.euid = 0;
        c.fix_setuid(&back);
        assert_eq!(c.eff, CAP_ALL);
    }

    fn run(c: &Creds, file: &ExecFile) -> Creds {
        c.exec(file, false).unwrap().0
    }

    #[test]
    fn exec_recomputes_capabilities() {
        let plain = ExecFile::default();
        let root = run(&Creds { bnd: CAP_ALL & !(1 << CAP_SYS_BOOT), ..Creds::root() }, &plain);
        assert_eq!((root.prm, root.eff), (CAP_ALL & !(1 << CAP_SYS_BOOT), CAP_ALL & !(1 << CAP_SYS_BOOT)));
        let u = run(&Creds { inh: 1 << 10, amb: 1 << 10, prm: 1 << 10 | 1 << 12, ..user(1000) }, &plain);
        assert_eq!((u.prm, u.eff, u.amb), (1 << 10, 1 << 10, 1 << 10));
        let noroot = run(&Creds { securebits: SECURE_NOROOT, ..Creds::root() }, &plain);
        assert_eq!((noroot.prm, noroot.eff), (0, 0));
    }

    /// run-as as Android builds it: CAP_SETUID and CAP_SETGID, effective.
    const RUN_AS: [u8; 20] = [1, 0, 0, 2, 0xc0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

    #[test]
    fn file_capabilities_are_read_as_linux_reads_them() {
        let setids = 1 << CAP_SETUID | 1 << CAP_SETGID;
        assert_eq!(FileCaps::parse(&RUN_AS), Ok(Some(FileCaps { prm: setids, inh: 0, eff: true })));
        // revision 1: one word each; revision 3: root of the first namespace only
        assert_eq!(FileCaps::parse(&[0, 0, 0, 1, 0x20, 0, 0, 0, 4, 0, 0, 0]), Ok(Some(FileCaps { prm: 0x20, inh: 4, eff: false })));
        let mut v3 = [0u8; 24];
        v3[..20].copy_from_slice(&RUN_AS);
        v3[3] = 3;
        assert_eq!(FileCaps::parse(&v3).unwrap().unwrap().prm, setids);
        v3[20] = 1;
        assert_eq!(FileCaps::parse(&v3), Ok(None));
        // high bits past the last capability are dropped
        let mut high = RUN_AS;
        high[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(FileCaps::parse(&high).unwrap().unwrap().prm, setids | CAP_ALL & !0xffff_ffff);
        assert_eq!(FileCaps::parse(&RUN_AS[..12]), Err(EINVAL));
        assert_eq!(FileCaps::parse(&[1, 0, 0]), Err(EINVAL));
        assert_eq!(FileCaps::parse(&[0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0]), Err(EINVAL));
        assert_eq!(FileCaps::parse(&[0; 28]), Err(ERANGE));
    }

    #[test]
    fn file_capabilities_give_a_shell_run_as() {
        let caps = FileCaps::parse(&RUN_AS).unwrap();
        let run_as = ExecFile { uid: 0, gid: 2000, mode: 0o750, caps, nosuid: false };
        let shell = Creds { gid: 2000, egid: 2000, sgid: 2000, fsgid: 2000, ..user(2000) };
        let setids = 1 << CAP_SETUID | 1 << CAP_SETGID;
        let (c, Exec { secure, .. }) = shell.exec(&run_as, false).unwrap();
        assert_eq!((c.prm, c.eff, c.euid, secure), (setids, setids, 2000, true));
        // ambient capabilities don't survive a file with its own
        let (c, _) = Creds { inh: 1 << 10, amb: 1 << 10, prm: 1 << 10, ..shell.clone() }.exec(&run_as, false).unwrap();
        assert_eq!((c.prm, c.amb), (setids, 0));
        // not on a nosuid mount, nor with no_new_privs
        let (c, Exec { secure, .. }) = shell.exec(&ExecFile { nosuid: true, ..run_as }, false).unwrap();
        assert_eq!((c.prm, c.eff, secure), (0, 0, false));
        // the file's effective bit still makes it a secure exec
        let (c, Exec { secure, .. }) = shell.exec(&run_as, true).unwrap();
        assert_eq!((c.prm, c.eff, secure), (0, 0, true));
        // effective, but the bounding set holds one back: not run at all
        let held = Creds { bnd: CAP_ALL & !(1 << CAP_SETGID), ..shell.clone() };
        assert_eq!(held.exec(&run_as, false), Err(EPERM));
        // only permitted: run, with what the bounding set allows
        let permitted = ExecFile { caps: caps.map(|c| FileCaps { eff: false, ..c }), ..run_as };
        let (c, Exec { secure, .. }) = held.exec(&permitted, false).unwrap();
        assert_eq!((c.prm, c.eff, secure), (1 << CAP_SETUID, 0, true));
        // root keeps everything; the file's caps add nothing
        let (c, Exec { secure, .. }) = Creds::root().exec(&run_as, false).unwrap();
        assert_eq!((c.prm, c.eff, secure), (CAP_ALL, CAP_ALL, false));
    }

    #[test]
    fn set_id_files_run_as_their_owner() {
        let app = Creds { gid: 10100, egid: 10100, sgid: 10100, fsgid: 10100, ..user(10100) };
        let su = ExecFile { uid: 0, gid: 0, mode: 0o4755, caps: None, nosuid: false };
        let (c, Exec { secure, .. }) = app.exec(&su, false).unwrap();
        assert_eq!((c.uid, c.euid, c.suid, c.fsuid, c.prm, c.eff, secure), (10100, 0, 0, 0, CAP_ALL, CAP_ALL, true));
        // set-group-id needs group execute (otherwise it means mandatory locking)
        let sgid = ExecFile { uid: 1000, gid: 1007, mode: 0o2755, ..su };
        let (c, _) = app.exec(&sgid, false).unwrap();
        assert_eq!((c.euid, c.egid, c.sgid), (10100, 1007, 1007));
        let (c, _) = app.exec(&ExecFile { mode: 0o2745, ..sgid }, false).unwrap();
        assert_eq!(c.egid, 10100);
        for (file, nnp) in [(ExecFile { nosuid: true, ..su }, false), (su, true)] {
            let (c, Exec { secure, .. }) = app.exec(&file, nnp).unwrap();
            assert_eq!((c.euid, c.prm, secure), (10100, 0, false));
        }
        // set-user-id root with capabilities, run by someone else: just the caps
        let both = ExecFile { caps: FileCaps::parse(&RUN_AS).unwrap(), ..su };
        let (c, _) = app.exec(&both, false).unwrap();
        assert_eq!((c.euid, c.prm), (0, 1 << CAP_SETUID | 1 << CAP_SETGID));
        // a process whose ids already differ loses its ambient set
        let mixed = Creds { euid: 1000, inh: 1 << 10, amb: 1 << 10, prm: 1 << 10, ..app.clone() };
        let (c, Exec { secure, .. }) = mixed.exec(&ExecFile::default(), false).unwrap();
        assert_eq!((c.suid, c.amb, secure), (1000, 0, true));
    }

    #[test]
    fn kill_permission_follows_uids() {
        let (a, b) = (user(1000), user(1001));
        assert!(a.may_kill(&a) && !a.may_kill(&b) && Creds::root().may_kill(&b));
        assert!(Creds { euid: 1001, ..a.clone() }.may_kill(&b));
        assert!(!a.may_kill(&Creds { euid: 1000, ..b.clone() }));
    }

    #[test]
    fn ptrace_and_nice_follow_the_whole_set() {
        let attacker = user(1000);
        let mixed = Creds { euid: 1000, suid: 0, ..user(0) };
        assert!(!attacker.same_real_ids(&mixed) && attacker.same_real_ids(&attacker));
        let strong = Creds { prm: CAP_ALL, ..user(1000) };
        assert!(!attacker.safe_nice(&strong) && strong.safe_nice(&attacker) && Creds::root().safe_nice(&strong));
    }
}
