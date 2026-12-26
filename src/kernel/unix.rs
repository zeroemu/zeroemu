//! AF_UNIX sockets: socketpair and named stream, datagram, and seqpacket
//! sockets, with SCM_RIGHTS fd passing and SCM_CREDENTIALS. A path binding is
//! an S_IFSOCK node in the filesystem, as on Linux: connect finds the socket
//! through the node it resolves to, whatever name reached it. Abstract names
//! ("\0name") live in a kernel table.

use super::files::{File, Kind};
use super::signal::{SIGPIPE, SigInfo};
use super::wait::{EVENTS, Mask, key_mask};
use super::{ERESTARTSYS, IDLE, Kernel, Thread, int, logd, netlink};
use crate::arch::Sysno;
use crate::errno::*;
use crate::vfs::{FileSystem, Node, S_IFMT, Vfs};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const AF_UNIX: u64 = 1;
pub use crate::vfs::S_IFSOCK;
const AT_FDCWD: i64 = -100;
pub const SOCK_STREAM: u32 = 1;
pub const SOCK_DGRAM: u32 = 2;
pub const SOCK_SEQPACKET: u32 = 5;
const SOCK_NONBLOCK: u64 = 0o4000;
const SOCK_CLOEXEC: u64 = 0o2000000;
/// The first socket type and the first family that don't exist.
const SOCK_MAX: u64 = 11;
const NPROTO: u64 = 46;
const MSG_PEEK: u64 = 0x2;
const MSG_CTRUNC: u32 = 0x8;
const MSG_TRUNC: u64 = 0x20;
const MSG_DONTWAIT: u64 = 0x40;
const MSG_WAITALL: u64 = 0x100;
const MSG_NOSIGNAL: u64 = 0x4000;
const MSG_CMSG_CLOEXEC: u64 = 0x4000_0000;
const SOL_SOCKET: u64 = 1;
const SCM_RIGHTS: i32 = 1;
const SCM_CREDENTIALS: i32 = 2;
const SO_TYPE: u64 = 3;
const SO_ERROR: u64 = 4;
const SO_SNDBUF: u64 = 7;
const SO_RCVBUF: u64 = 8;
const SO_PASSCRED: u64 = 16;
const SO_PEERCRED: u64 = 17;
const SO_ACCEPTCONN: u64 = 30;
const SO_PEERSEC: u64 = 31;
const SO_PROTOCOL: u64 = 38;
const SO_DOMAIN: u64 = 39;
const SHUT_RD: u64 = 0;
const SHUT_WR: u64 = 1;
const SHUT_RDWR: u64 = 2;
/// Bytes a receive queue holds before senders block.
const QUEUE_LIMIT: usize = 256 << 10;
const IO_MAX: u64 = 16 << 20;

pub const POLLIN: u16 = 0x1;
pub const POLLOUT: u16 = 0x4;
pub const POLLHUP: u16 = 0x10;
pub const POLLRDHUP: u16 = 0x2000;

pub fn handles(no: Sysno) -> bool {
    use Sysno::*;
    matches!(
        no,
        socket | socketpair | bind | listen | accept | accept4 | connect | getsockname | getpeername | sendto | recvfrom | setsockopt
            | getsockopt | shutdown | sendmsg | recvmsg | sendmmsg | recvmmsg
    )
}

#[derive(Clone, Copy, Default)]
struct Cred {
    pid: i32,
    uid: u32,
    gid: u32,
    /// SELinux label (selinux::sid); 0 for kernel-side services.
    sid: u32,
}

impl Cred {
    fn of(t: &Thread) -> Cred {
        let c = t.proc.creds.lock().unwrap();
        Cred { pid: t.proc.pid, uid: c.euid, gid: c.egid, sid: super::selinux::socket_sid(t) }
    }
    fn bytes(&self) -> [u8; 12] {
        let mut b = [0u8; 12];
        b[0..4].copy_from_slice(&self.pid.to_le_bytes());
        b[4..8].copy_from_slice(&self.uid.to_le_bytes());
        b[8..12].copy_from_slice(&self.gid.to_le_bytes());
        b
    }
}

struct Msg {
    data: Vec<u8>,
    /// Bytes of `data` already read (stream sockets read messages piecewise).
    off: usize,
    fds: Vec<Arc<File>>,
    from: Vec<u8>,
    cred: Cred,
}

#[derive(Default)]
struct Queue {
    msgs: VecDeque<Msg>,
    bytes: usize,
    /// The sending side shut down or went away: readers get EOF once drained.
    write_closed: bool,
}

/// SOL_SOCKET options that read back as they were set, whatever the family.
#[derive(Clone, Default)]
pub(super) struct SockOpts {
    pub(super) rcvtimeo: Option<Duration>,
    pub(super) sndtimeo: Option<Duration>,
    linger: [u8; 8],
    ints: BTreeMap<u64, u32>,
}

const SO_REUSEADDR: u64 = 2;
const SO_DONTROUTE: u64 = 5;
const SO_BROADCAST: u64 = 6;
const SO_KEEPALIVE: u64 = 9;
const SO_OOBINLINE: u64 = 10;
const SO_NO_CHECK: u64 = 11;
const SO_PRIORITY: u64 = 12;
const SO_LINGER: u64 = 13;
const SO_REUSEPORT: u64 = 15;
const SO_RCVLOWAT: u64 = 18;
const SO_SNDLOWAT: u64 = 19;
const SO_RCVTIMEO: u64 = 20;
const SO_SNDTIMEO: u64 = 21;
const SO_TIMESTAMP: u64 = 29;
const SO_MARK: u64 = 36;
const SO_PEEK_OFF: u64 = 42;
const SO_BUSY_POLL: u64 = 46;
const SO_RCVTIMEO_NEW: u64 = 66;
const SO_SNDTIMEO_NEW: u64 = 67;


impl SockOpts {
    fn int_default(opt: u64) -> Option<u32> {
        match opt {
            SO_RCVLOWAT | SO_SNDLOWAT => Some(1),
            SO_PEEK_OFF => Some(u32::MAX), // -1: off
            SO_REUSEADDR | SO_DONTROUTE | SO_BROADCAST | SO_KEEPALIVE | SO_OOBINLINE | SO_NO_CHECK | SO_PRIORITY | SO_REUSEPORT | SO_TIMESTAMP | SO_MARK | SO_BUSY_POLL => Some(0),
            _ => None,
        }
    }

    /// SO_LINGER on with no time at all: a close drops what's unsent.
    pub(super) fn closes_at_once(&self) -> bool {
        self.linger == [1, 0, 0, 0, 0, 0, 0, 0]
    }

    /// setsockopt: the option's raw value (Ok(false): not one of these).
    pub(super) fn set(&mut self, opt: u64, val: &[u8]) -> Result<bool, i64> {
        match opt {
            SO_RCVTIMEO | SO_SNDTIMEO | SO_RCVTIMEO_NEW | SO_SNDTIMEO_NEW => {
                if val.len() < 16 {
                    return Err(EINVAL);
                }
                let sec = i64::from_le_bytes(val[..8].try_into().unwrap());
                let usec = i64::from_le_bytes(val[8..16].try_into().unwrap());
                if !(0..1_000_000).contains(&usec) {
                    return Err(EDOM);
                }
                // As sock_set_timeout: {0, 0} blocks forever, a negative time not at all.
                let timeout = if sec < 0 {
                    Some(Duration::ZERO)
                } else if sec == 0 && usec == 0 {
                    None
                } else {
                    Some(Duration::new(sec as u64, usec as u32 * 1000))
                };
                if matches!(opt, SO_RCVTIMEO | SO_RCVTIMEO_NEW) {
                    self.rcvtimeo = timeout;
                } else {
                    self.sndtimeo = timeout;
                }
                Ok(true)
            }
            SO_LINGER => {
                self.linger.copy_from_slice(val.get(..8).ok_or(EINVAL)?);
                Ok(true)
            }
            _ if Self::int_default(opt).is_some() => {
                let v = val.get(..4).ok_or(EINVAL)?;
                self.ints.insert(opt, u32::from_le_bytes(v.try_into().unwrap()));
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(super) fn get(&self, opt: u64) -> Option<Vec<u8>> {
        match opt {
            SO_RCVTIMEO | SO_SNDTIMEO | SO_RCVTIMEO_NEW | SO_SNDTIMEO_NEW => {
                let t = if matches!(opt, SO_RCVTIMEO | SO_RCVTIMEO_NEW) { self.rcvtimeo } else { self.sndtimeo };
                let (s, us) = t.map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_micros() as i64));
                Some([s.to_le_bytes(), us.to_le_bytes()].concat())
            }
            SO_LINGER => Some(self.linger.to_vec()),
            _ => {
                let d = Self::int_default(opt)?;
                Some(self.ints.get(&opt).copied().unwrap_or(d).to_le_bytes().to_vec())
            }
        }
    }
}

/// An option's value as setsockopt was given it.
pub(super) fn sockopt_bytes(t: &Thread, val: u64, len: u64) -> Result<Vec<u8>, i64> {
    t.proc.mm().read_vec(val, len.min(64) as usize)
}

/// When a blocking call with this SO_RCVTIMEO / SO_SNDTIMEO gives up.
pub(super) fn deadline(timeout: Option<Duration>) -> Option<Instant> {
    timeout.map(super::wait::instant_after)
}

/// For a loop that tried, found nothing, and will try again: the first time watches
/// `mask`, for the loop to look once more before it sleeps, as a watch must come before
/// the look a sleep follows; the next time sleeps, or gives up (wait_or_give_up).
fn watch_or_wait(t: &Thread, seen: &mut Option<u64>, mask: &Mask, until: Option<Instant>) -> Result<(), i64> {
    match seen.take() {
        None => {
            *seen = Some(EVENTS.watch(mask));
            Ok(())
        }
        Some(s) => wait_or_give_up(t, s, until),
    }
}

/// One sleep of a blocking socket call. A timeout ran out: EAGAIN. Signals
/// restart a call with no timeout, and end one that has (sock_intr_errno).
pub(super) fn wait_or_give_up(t: &Thread, seen: u64, until: Option<Instant>) -> Result<(), i64> {
    if t.interrupted() {
        return Err(if until.is_some() { EINTR } else { ERESTARTSYS });
    }
    let nap = match until {
        Some(at) => {
            let left = at.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(EAGAIN);
            }
            left.min(IDLE)
        }
        None => IDLE,
    };
    EVENTS.wait(seen, nap);
    Ok(())
}

#[derive(Default)]
struct State {
    /// The address as bound: sun_path bytes, a path or "\0name".
    name: Option<Vec<u8>>,
    /// The filesystem node of a path binding (only on the bound socket itself).
    node: Option<NodeKey>,
    /// A process's socket at /dev/socket/logdw (the real logd): what it
    /// receives is printed too, so logs stay on the terminal.
    log_tap: bool,
    connected: bool,
    peer: Option<Weak<Socket>>,
    peer_cred: Cred,
    backlog: Option<VecDeque<Arc<Socket>>>,
    listen_cred: Cred,
    passcred: bool,
    opts: SockOpts,
    shut_rd: bool,
    shut_wr: bool,
    /// For a client of a kernel-side service: keeps the server end alive.
    peer_server: Option<Arc<Socket>>,
}

pub struct Socket {
    ty: u32,
    /// The creator's credentials, taken at socket() (SO_PEERCRED for
    /// datagrams). Its sid is the socket's label (selinux_socket_post_create):
    /// init's CreateSocket clears setsockcreatecon before listen/connect, so
    /// later calls must not sample the task's label again. 0 for a kernel service.
    cred: Cred,
    rx: Mutex<Queue>,
    st: Mutex<State>,
    /// Its last descriptor is gone (release), though threads sending to it may still
    /// hold the socket: what unix_release_sock makes it, SOCK_DEAD. Set under `st`, so a
    /// sender that looks under `st` queues nothing after it; read without `st` by those
    /// that only look, as another socket's lock may be held then.
    closed: AtomicBool,
    /// Answered inside the kernel (e.g. the property service), not by a process.
    service: Option<Arc<dyn Service>>,
    svc_buf: Mutex<Vec<u8>>,
}

/// A kernel-side socket server (what a daemon like init or logd would be).
pub trait Service: Send + Sync {
    /// Stream connections: consumes complete requests from the bytes received
    /// so far, returning one reply for each.
    fn handle(&self, _buf: &mut Vec<u8>) -> Option<Vec<u8>> {
        None
    }
    /// Datagram sockets: one message from process `pid`.
    fn datagram(&self, _data: &[u8], _pid: i32) {}
    /// Seqpacket connections: one packet; answer with `conn.push`/`conn.finish`.
    fn packet(&self, _conn: &Arc<Socket>, _data: &[u8]) {}
}

fn service_socket(vfs: &Vfs, path: &str, ty: u32, perm: u32, owner: (u32, u32), service: Arc<dyn Service>, listening: bool) -> Arc<Socket> {
    let sock = Arc::new(Socket { ty, cred: Cred { pid: 1, uid: 0, gid: 0, sid: 0 }, rx: Mutex::new(Queue::default()), st: Mutex::new(State::default()), closed: AtomicBool::new(false), service: Some(service), svc_buf: Mutex::new(Vec::new()) });
    {
        let mut st = sock.st.lock().unwrap();
        st.name = Some(path.as_bytes().to_vec());
        if listening {
            st.backlog = Some(VecDeque::new());
        }
        st.listen_cred = Cred { pid: 1, uid: 0, gid: 0, sid: 0 };
        match bind_node(vfs, "/", path, perm, &sock) {
            Ok(node) => {
                let _ = vfs.set_attr(&node, None, Some(owner), None);
                st.node = Some(node_key(&vfs.fs_arc(&node), node.ino));
            }
            Err(e) => eprintln!("[zeroemu] {path}: cannot create the socket (errno {e})"),
        }
    }
    sock
}

/// Creates a kernel-side stream or seqpacket service as a socket node at
/// `path`, the way init would; the returned socket must be kept alive.
pub fn listen_service(vfs: &Vfs, path: &str, ty: u32, perm: u32, owner: (u32, u32), service: Arc<dyn Service>) -> Arc<Socket> {
    service_socket(vfs, path, ty, perm, owner, service, true)
}

/// A kernel-side datagram sink at `path`.
pub fn bind_service(vfs: &Vfs, path: &str, perm: u32, owner: (u32, u32), service: Arc<dyn Service>) -> Arc<Socket> {
    service_socket(vfs, path, SOCK_DGRAM, perm, owner, service, false)
}

/// A filesystem node: (the filesystem's address, inode).
type NodeKey = (usize, u64);

fn node_key(fs: &Arc<dyn FileSystem>, ino: u64) -> NodeKey {
    (Arc::as_ptr(fs) as *const () as usize, ino)
}

/// Path bindings by node. The weak filesystem reference keeps its address
/// from being reused by a later mount while the entry exists.
type Bound = BTreeMap<NodeKey, (Weak<dyn FileSystem>, Weak<Socket>)>;
static BOUND: Mutex<Bound> = Mutex::new(BTreeMap::new());

/// Abstract names: (type, "\0name") -> socket. Linux hashes the type in, so
/// each socket type has its own namespace.
type Abstract = BTreeMap<(u32, Vec<u8>), Weak<Socket>>;
static ABSTRACT: Mutex<Abstract> = Mutex::new(BTreeMap::new());

/// Creates the S_IFSOCK node for binding `sock` to `path` and records the
/// binding. EADDRINUSE if anything exists there (even a dangling symlink).
fn bind_node(vfs: &Vfs, cwd: &str, path: &str, perm: u32, sock: &Arc<Socket>) -> Result<Node, i64> {
    let (dir, name) = vfs.resolve_parent(cwd, path).map_err(|e| if e == EBUSY { EADDRINUSE } else { e })?;
    bind_at(vfs, &dir, &name, perm, sock, &|| Ok((0, 0)))
}

/// bind_node in `dir`, once the name is known to be free and `owner` agrees, and says
/// whose the node is.
fn bind_at(vfs: &Vfs, dir: &Node, name: &str, perm: u32, sock: &Arc<Socket>, owner: &dyn Fn() -> Result<(u32, u32), i64>) -> Result<Node, i64> {
    let (dir, name) = (dir.clone(), name.to_string());
    if vfs.resolve(&dir.path, &name, false).is_ok() {
        return Err(EADDRINUSE);
    }
    let owner = owner()?;
    let node = vfs.create_as(&dir, &name, S_IFSOCK | perm, 0, owner).map_err(|e| if e == EEXIST { EADDRINUSE } else { e })?;
    let fs = vfs.fs_arc(&node);
    BOUND.lock().unwrap().insert(node_key(&fs, node.ino), (Arc::downgrade(&fs), Arc::downgrade(sock)));
    Ok(node)
}

/// Called after `node` lost a name (unlink, rename over it): once its last
/// link is gone the socket bound there is unreachable, and a later node that
/// reuses the inode number must not lead back to it.
pub fn unlinked(vfs: &Vfs, node: &Node) {
    let key = node_key(&vfs.fs_arc(node), node.ino);
    if BOUND.lock().unwrap().contains_key(&key) && vfs.stat(node).is_err() {
        BOUND.lock().unwrap().remove(&key);
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let st = self.st.get_mut().unwrap();
        // A datagram socket's peer is only where it sends. Its going means nothing to a
        // server with other clients, whose reads would all be EOF from then on.
        if self.ty != SOCK_DGRAM
            && let Some(peer) = st.peer.as_ref().and_then(Weak::upgrade)
        {
            peer.rx.lock().unwrap().write_closed = true;
        }
        if let Some(key) = st.node {
            let mut bound = BOUND.lock().unwrap();
            if bound.get(&key).is_some_and(|(_, s)| s.strong_count() == 0) {
                bound.remove(&key);
            }
        } else if let Some(name) = st.name.take().filter(|n| n.first() == Some(&0)) {
            let mut names = ABSTRACT.lock().unwrap();
            let key = (self.ty, name);
            if names.get(&key).is_some_and(|w| w.strong_count() == 0) {
                names.remove(&key);
            }
        }
        EVENTS.bump_key(self.key());
    }
}

impl Socket {
    fn new(ty: u32, cred: Cred) -> Arc<Socket> {
        Arc::new(Socket { ty, cred, rx: Mutex::new(Queue::default()), st: Mutex::new(State::default()), closed: AtomicBool::new(false), service: None, svc_buf: Mutex::new(Vec::new()) })
    }

    pub(super) fn is_stream(&self) -> bool {
        self.ty == SOCK_STREAM
    }

    /// Sends a packet to the client of a kernel-service connection.
    pub fn push(&self, data: Vec<u8>) -> bool {
        let Some(client) = self.peer() else { return false };
        let mut q = client.rx.lock().unwrap();
        if q.bytes > 4 << 20 {
            return true; // a reader that stopped reading: drop rather than grow
        }
        q.bytes += data.len();
        q.msgs.push_back(Msg { data, off: 0, fds: Vec::new(), from: Vec::new(), cred: Cred { pid: 1, uid: 0, gid: 0, sid: 0 } });
        drop(q);
        EVENTS.bump_key(client.key());
        true
    }

    /// Ends a kernel-service connection: the client reads EOF after the data.
    pub fn finish(&self) {
        if let Some(client) = self.peer() {
            client.rx.lock().unwrap().write_closed = true;
            EVENTS.bump_key(client.key());
        }
    }

    /// Feeds what arrived on a kernel-service socket to its service,
    /// queueing the replies for the client.
    fn serve(self: &Arc<Self>) {
        let Some(svc) = &self.service else { return };
        if self.ty != SOCK_STREAM {
            let msgs: Vec<Msg> = {
                let mut q = self.rx.lock().unwrap();
                q.bytes = 0;
                q.msgs.drain(..).collect()
            };
            for m in msgs {
                if self.ty == SOCK_DGRAM {
                    svc.datagram(&m.data, m.cred.pid);
                } else {
                    svc.packet(self, &m.data);
                }
            }
            return;
        }
        let mut buf = self.svc_buf.lock().unwrap();
        {
            let mut q = self.rx.lock().unwrap();
            for m in q.msgs.drain(..) {
                buf.extend_from_slice(&m.data[m.off..]);
            }
            q.bytes = 0;
        }
        let Some(client) = self.peer() else { return };
        while let Some(reply) = svc.handle(&mut buf) {
            if !reply.is_empty() {
                let mut q = client.rx.lock().unwrap();
                q.bytes += reply.len();
                q.msgs.push_back(Msg { data: reply, off: 0, fds: Vec::new(), from: Vec::new(), cred: Cred { pid: 1, uid: 0, gid: 0, sid: 0 } });
            }
        }
        EVENTS.bump_key(client.key());
    }

    fn peer(&self) -> Option<Arc<Socket>> {
        self.st.lock().unwrap().peer.as_ref().and_then(Weak::upgrade)
    }

    /// Whether its last descriptor is gone (release).
    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// The open file of the socket is gone: its last descriptor is closed, and none
    /// is left in a queue as SCM_RIGHTS, which keeps the file. As unix_release_sock: the
    /// peer gets no more and reads the end once it has what was queued, connections
    /// not yet accepted go too, and whoever waits to send to it or polls it is woken.
    /// What counts closure must not count the socket's holders: a thread waiting to send
    /// holds the socket it sends to, so with two of them the socket would outlive its
    /// file, and neither would see it go.
    pub(super) fn release(&self) {
        let (peer, backlog) = {
            let mut st = self.st.lock().unwrap();
            self.closed.store(true, Ordering::Release);
            (st.peer.as_ref().and_then(Weak::upgrade), st.backlog.take())
        };
        if self.ty != SOCK_DGRAM
            && let Some(peer) = peer
        {
            peer.rx.lock().unwrap().write_closed = true;
        }
        for conn in backlog.into_iter().flatten() {
            conn.release();
        }
        EVENTS.bump_key(self.key());
    }

    /// FIONREAD: the bytes a stream has waiting, or the size of the next datagram.
    pub fn unread(&self) -> usize {
        let q = self.rx.lock().unwrap();
        if self.ty == SOCK_STREAM { q.msgs.iter().map(|m| m.data.len() - m.off).sum() } else { q.msgs.front().map_or(0, |m| m.data.len()) }
    }

    fn connect_pair(a: &Arc<Socket>, b: &Arc<Socket>, a_cred: Cred, b_cred: Cred) {
        let mut sa = a.st.lock().unwrap();
        sa.connected = true;
        sa.peer = Some(Arc::downgrade(b));
        sa.peer_cred = b_cred;
        drop(sa);
        let mut sb = b.st.lock().unwrap();
        sb.connected = true;
        sb.peer = Some(Arc::downgrade(a));
        sb.peer_cred = a_cred;
    }

    /// What a waiter on this stands for in EVENTS.
    pub fn key(&self) -> usize {
        self as *const Self as usize
    }

    /// What a poller of this watches: its own queue and state, and whether its peer has
    /// gone or made room.
    pub fn mask(&self) -> super::wait::Mask {
        // A connected socket watches its peer's key too: what the peer reads makes room.
        let peer = self.st.lock().unwrap().peer.as_ref().and_then(Weak::upgrade);
        let own = super::wait::key_mask(self.key());
        peer.map_or(own, |p| own | super::wait::key_mask(p.key()))
    }

    pub fn poll(&self) -> u16 {
        let st = self.st.lock().unwrap();
        if let Some(backlog) = &st.backlog {
            return if backlog.is_empty() { 0 } else { POLLIN };
        }
        let peer = st.peer.as_ref().and_then(Weak::upgrade);
        let (connected, shut_rd, shut_wr) = (st.connected, st.shut_rd, st.shut_wr);
        drop(st);
        let peer = peer.filter(|p| !p.closed());
        let rx = self.rx.lock().unwrap();
        let gone = connected && self.ty != SOCK_DGRAM && peer.is_none();
        let mut r = 0;
        if !rx.msgs.is_empty() || rx.write_closed || gone || shut_rd {
            r |= POLLIN;
        }
        if rx.write_closed || gone {
            r |= POLLRDHUP;
        }
        drop(rx);
        if gone {
            r |= POLLHUP;
        }
        let writable = match &peer {
            Some(p) => !shut_wr && p.rx.lock().unwrap().bytes < QUEUE_LIMIT,
            None => self.ty == SOCK_DGRAM, // a dead peer: the send reports ECONNREFUSED
        };
        if writable {
            r |= POLLOUT;
        }
        r
    }

    /// Queues a message for `target` (the peer, or a bound datagram socket), and gives
    /// back a copy of a datagram queued for logd's socket, for the caller to show once
    /// the locks are let go.
    fn deliver(&self, t: &Thread, target: &Arc<Socket>, msg: Msg, nonblock: bool) -> Result<Option<Vec<u8>>, i64> {
        let until = deadline(self.st.lock().unwrap().opts.sndtimeo);
        // Watched only when the queue is full: the sender would otherwise move its place
        // in EVENTS to the target's key and back, and stay among the key's watchers until
        // it does.
        let mut seen = None;
        loop {
            {
                // Closed meanwhile: unix_dgram_sendmsg looks for SOCK_DEAD under the
                // receiver's lock and holds it through the enqueue, and release marks it
                // under that lock, so nothing is queued once it is closed. EPIPE for a
                // seqpacket (and a stream's empty send), ECONNREFUSED for a datagram.
                let ts = target.st.lock().unwrap();
                if target.closed() {
                    drop(ts);
                    if self.ty != SOCK_DGRAM {
                        return Err(EPIPE);
                    }
                    // The send that finds its peer dead ends the association, if it is
                    // still with that peer (unix_dgram_sendmsg: unix_peer(sk) == other):
                    // the next send without an address is ENOTCONN. One to an address
                    // leaves an association with another socket alone.
                    let mut st = self.st.lock().unwrap();
                    if st.peer.as_ref().is_some_and(|p| std::ptr::eq(p.as_ptr(), Arc::as_ptr(target))) {
                        st.connected = false;
                        st.peer = None;
                        st.peer_cred = Cred::default();
                    }
                    return Err(ECONNREFUSED);
                }
                // A datagram socket connected elsewhere only takes from its peer:
                // unix_may_send, under the receiver's lock on every pass, so a sender that
                // waited for room is refused once the receiver has connected elsewhere.
                // Linux looks before SOCK_DEAD, but unix_release_sock clears unix_peer under
                // the lock it marks the socket dead under, so a closed receiver always
                // passes it and gets ECONNREFUSED, as above. A seqpacket's target is its
                // peer by construction.
                if self.ty == SOCK_DGRAM && ts.peer.as_ref().is_some_and(|p| !std::ptr::eq(p.as_ptr(), self)) {
                    return Err(EPERM);
                }
                // A receiver that has shut down reading takes nothing more: unix_dgram_sendmsg
                // looks at its RCV_SHUTDOWN under this lock, after the peer filter and the
                // dead check and before the queue's room, on every pass, so a sender that
                // waited for room finds it too. unix_seqpacket_sendmsg goes through it, so a
                // seqpacket gets the same. EPIPE, with no SIGPIPE (only unix_stream_sendmsg
                // raises one). A stream's empty send doesn't look (unix_stream_sendmsg
                // queues nothing for it).
                if ts.shut_rd && self.ty != SOCK_STREAM {
                    return Err(EPIPE);
                }
                let mut q = target.rx.lock().unwrap();
                if q.bytes + msg.data.len() <= QUEUE_LIMIT || q.bytes == 0 {
                    let tap = (self.ty == SOCK_DGRAM && ts.log_tap).then(|| msg.data.clone());
                    q.bytes += msg.data.len();
                    q.msgs.push_back(msg);
                    drop(q);
                    drop(ts);
                    target.serve();
                    EVENTS.bump_key(target.key());
                    return Ok(tap);
                }
            }
            if nonblock {
                return Err(EAGAIN);
            }
            // A seqpacket's shutdown bumps its peer's key, the target's; a datagram's bumps
            // only its own, so a datagram sender watches that too, to be woken by it below.
            let watch = if self.ty == SOCK_DGRAM { key_mask(target.key()) | key_mask(self.key()) } else { key_mask(target.key()) };
            watch_or_wait(t, &mut seen, &watch, until)?;
            // Nothing is queued once this end has shut down writing, which another thread
            // may do while this waits: a sender on a connected pair waits for room in
            // sock_alloc_send_pskb, which looks at SEND_SHUTDOWN each time round and is
            // EPIPE, and unix_shutdown wakes it there (sk_state_change on the sender).
            // Looked at after the watch and each wait, without the target's lock, as the
            // target may be this socket; send has looked before the first pass, and a
            // shutdown after the look is a send that came first. A datagram sender waiting
            // at a receiver not connected back to it sleeps in unix_wait_for_peer on Linux,
            // which neither wakes for its own shutdown nor looks at it again; zeroemu has
            // one wait for both and ends it alike.
            if self.st.lock().unwrap().shut_wr {
                return Err(EPIPE);
            }
        }
    }

    /// Sends on a connection, or for datagrams to `dest` (already looked up)
    /// or the connected peer.
    fn send(self: &Arc<Self>, t: &Thread, data: Vec<u8>, fds: Vec<Arc<File>>, dest: Option<Arc<Socket>>, nonblock: bool) -> Result<usize, i64> {
        let (name, connected, shut_wr, peer) = {
            let st = self.st.lock().unwrap();
            (st.name.clone().unwrap_or_default(), st.connected, st.shut_wr, st.peer.clone())
        };
        if shut_wr && (connected || (self.ty == SOCK_DGRAM && dest.is_some())) {
            return Err(EPIPE);
        }
        let len = data.len();
        if self.ty == SOCK_DGRAM {
            let target = match dest {
                Some(d) => d,
                None if !connected => return Err(ENOTCONN),
                None => match peer.as_ref().and_then(Weak::upgrade).filter(|p| !p.closed()) {
                    Some(p) => p,
                    None => {
                        // The peer is gone: report it once, then act unconnected, if the
                        // association is still with it. Another thread may have connected
                        // this elsewhere since it was read, and unix_dgram_sendmsg clears
                        // unix_peer(sk) only while it is the dead one.
                        let mut st = self.st.lock().unwrap();
                        if st.peer.as_ref().zip(peer.as_ref()).is_some_and(|(now, then)| now.ptr_eq(then)) {
                            st.connected = false;
                            st.peer = None;
                            st.peer_cred = Cred::default();
                        }
                        return Err(ECONNREFUSED);
                    }
                },
            };
            if let Some(d) = self.deliver(t, &target, Msg { data, off: 0, fds, from: name, cred: Cred::of(t) }, nonblock)? {
                logd::tap(&d, t.proc.pid);
            }
            return Ok(len);
        }
        // A closed peer is EPIPE from the look each delivery makes under its lock.
        let peer = self.peer().ok_or(if connected { EPIPE } else { ENOTCONN })?;
        if self.ty == SOCK_STREAM && len > 0 {
            return self.deliver_stream(t, peer, data, fds, name, nonblock);
        }
        self.deliver(t, &peer, Msg { data, off: 0, fds, from: name, cred: Cred::of(t) }, nonblock)?;
        Ok(len)
    }

    /// Queues a stream's bytes for its peer: as many as there is room for, and the rest
    /// as room appears, or a short count when it can't wait. poll says a stream is
    /// writable whenever there is any room, so a write that only went whole would spin a
    /// nonblocking writer for as long as the reader stayed a little behind.
    fn deliver_stream(&self, t: &Thread, target: Arc<Socket>, data: Vec<u8>, mut fds: Vec<Arc<File>>, from: Vec<u8>, nonblock: bool) -> Result<usize, i64> {
        let until = deadline(self.st.lock().unwrap().opts.sndtimeo);
        let cred = Cred::of(t);
        let mut done = 0;
        let stop = |done: usize, e: i64| if done > 0 { Ok(done) } else { Err(e) };
        let mut seen = None;
        loop {
            let room = {
                // A peer that has shut down reading, or been closed, takes no more: EPIPE,
                // or what was already queued. unix_stream_sendmsg checks before it queues
                // each part, under the peer's lock that unix_shutdown and
                // unix_release_sock take, and a sender already waiting for room is woken
                // by either and finds it then (sock_alloc_send_pskb, which looks at the
                // SEND_SHUTDOWN unix_release_sock gives the survivor). The callers raise
                // SIGPIPE for either, where Linux raises it only for the first.
                let ts = target.st.lock().unwrap();
                if ts.shut_rd || target.closed() {
                    return stop(done, EPIPE);
                }
                let mut q = target.rx.lock().unwrap();
                // Nor once this end has shut down writing, which another thread may do
                // while this waits: sock_alloc_send_pskb looks at SEND_SHUTDOWN before
                // each wait and after it. The shutdown marks the peer's queue under its
                // lock, so no part is queued after it.
                if q.write_closed {
                    return stop(done, EPIPE);
                }
                let room = QUEUE_LIMIT.saturating_sub(q.bytes).min(data.len() - done);
                if room > 0 {
                    q.bytes += room;
                    // Passed files ride on the first of it.
                    q.msgs.push_back(Msg { data: data[done..done + room].to_vec(), off: 0, fds: std::mem::take(&mut fds), from: from.clone(), cred });
                }
                room
            };
            if room > 0 {
                done += room;
                target.serve();
                EVENTS.bump_key(target.key());
                if done == data.len() {
                    return Ok(done);
                }
                continue; // the reader may have made room meanwhile
            }
            if nonblock {
                return stop(done, EAGAIN);
            }
            if let Err(e) = watch_or_wait(t, &mut seen, &key_mask(target.key()), until) {
                return stop(done, e);
            }
        }
    }

    /// Receives up to `max` bytes: data, passed files, sender address, sender
    /// credentials, and the real datagram length (the copied length, for a stream).
    fn recv(&self, t: &Thread, max: usize, flags: u64, nonblock: bool) -> Result<Received, i64> {
        let peek = flags & MSG_PEEK != 0;
        let mut out = Vec::new();
        let mut fds = Vec::new();
        let (mut from, mut cred) = (Vec::new(), Cred::default());
        let until = deadline(self.st.lock().unwrap().opts.rcvtimeo);
        // Watched only once there is nothing (more) to take: most receives follow a
        // poll that said there was.
        let mut seen = None;
        loop {
            let (connected, shut_rd, peer) = {
                let st = self.st.lock().unwrap();
                if st.backlog.is_some() {
                    return Err(EINVAL);
                }
                (st.connected, st.shut_rd, st.peer.as_ref().and_then(Weak::upgrade))
            };
            let gone = connected && self.ty != SOCK_DGRAM && peer.is_none_or(|p| p.closed());
            if self.ty != SOCK_DGRAM && !connected {
                return Err(ENOTCONN);
            }
            {
                let mut q = self.rx.lock().unwrap();
                if self.ty != SOCK_STREAM {
                    if let Some(m) = q.msgs.front() {
                        let real = m.data.len();
                        out.extend_from_slice(&m.data[..real.min(max)]);
                        from = m.from.clone();
                        cred = m.cred;
                        if !peek {
                            let m = q.msgs.pop_front().unwrap();
                            q.bytes -= m.data.len();
                            fds = m.fds;
                            drop(q);
                            EVENTS.bump_key(self.key());
                        }
                        return Ok((out, fds, from, cred, real));
                    }
                } else {
                    let mut consumed = false;
                    let mut i = 0;
                    while out.len() < max && i < q.msgs.len() {
                        let m = &q.msgs[i];
                        // Files ride on the first message read; don't merge past another batch.
                        if !m.fds.is_empty() && (consumed || !fds.is_empty()) {
                            break;
                        }
                        let n = (m.data.len() - m.off).min(max - out.len());
                        out.extend_from_slice(&m.data[m.off..m.off + n]);
                        if !consumed {
                            from = m.from.clone();
                            cred = m.cred;
                        }
                        consumed = true;
                        if peek {
                            i += 1;
                            continue;
                        }
                        let m = &mut q.msgs[i];
                        fds.append(&mut m.fds);
                        m.off += n;
                        if m.off == m.data.len() {
                            let m = q.msgs.remove(i).unwrap();
                            q.bytes -= m.data.len();
                        } else {
                            break;
                        }
                    }
                    let done = consumed && (flags & MSG_WAITALL == 0 || out.len() >= max);
                    if done || (consumed && (q.write_closed || gone)) {
                        drop(q);
                        if !peek {
                            EVENTS.bump_key(self.key());
                        }
                        let n = out.len();
                        return Ok((out, fds, from, cred, n));
                    }
                    if consumed && !peek {
                        // MSG_WAITALL waits for more, but what it took made room, and a
                        // writer may be waiting for that: with no bump, only its fallback
                        // timeout would see it.
                        EVENTS.bump_key(self.key());
                    }
                }
                if q.write_closed || gone || shut_rd {
                    let n = out.len();
                    return Ok((out, fds, from, cred, n)); // EOF
                }
            }
            if nonblock {
                let n = out.len();
                return if n == 0 { Err(EAGAIN) } else { Ok((out, fds, from, cred, n)) };
            }
            if let Err(e) = watch_or_wait(t, &mut seen, &self.mask(), until) {
                let n = out.len();
                return if n == 0 { Err(e) } else { Ok((out, fds, from, cred, n)) };
            }
        }
    }
}

/// (data, passed files, sender address, sender credentials, real datagram length).
type Received = (Vec<u8>, Vec<Arc<File>>, Vec<u8>, Cred, usize);

/// Reads plain bytes and fds out of a socket file's read/write path.
pub fn read(sock: &Socket, t: &Thread, max: usize, nonblock: bool) -> Result<Vec<u8>, i64> {
    sock.recv(t, max, 0, nonblock).map(|r| r.0) // passed files are dropped by read(2), as on Linux
}

pub fn write(sock: &Arc<Socket>, t: &Thread, data: Vec<u8>, nonblock: bool) -> Result<usize, i64> {
    sock.send(t, data, Vec::new(), None, nonblock)
}

impl Kernel {
    /// sendmmsg and recvmmsg: sendmsg and recvmsg over an array of `struct mmsghdr`,
    /// each a msghdr and the length that came of it. An error after the first message
    /// isn't reported: what went through is.
    fn many_messages(&self, no: Sysno, t: &Arc<Thread>, a: [u64; 6]) -> Result<i64, i64> {
        const MMSGHDR: u64 = 64;
        const MSG_WAITFORONE: u64 = 0x10000;
        let receiving = no == Sysno::recvmmsg;
        let flags = a[3];
        // Checked after each message, as Linux does: the first can wait for ever.
        let until = if receiving && a[4] != 0 {
            let spec = t.proc.mm().read_vec(a[4], 16)?;
            let (s, ns) = (i64::from_le_bytes(spec[0..8].try_into().unwrap()), i64::from_le_bytes(spec[8..16].try_into().unwrap()));
            if s < 0 || !(0..1_000_000_000).contains(&ns) {
                return Err(EINVAL);
            }
            Some(super::wait::instant_after(Duration::new(s as u64, ns as u32)))
        } else {
            None
        };
        let mut done = 0;
        for i in 0..a[2].min(1024) {
            let msg = a[1] + i * MMSGHDR;
            let this = if receiving && i > 0 && flags & MSG_WAITFORONE != 0 { flags | MSG_DONTWAIT } else { flags } & !MSG_WAITFORONE;
            match self.socket_syscall(if receiving { Sysno::recvmsg } else { Sysno::sendmsg }, t, [a[0], msg, this, 0, 0, 0]) {
                Ok(n) => t.proc.mm().write_u32(msg + 56, n as u32)?,
                Err(e) if done == 0 => return Err(e),
                Err(e) => {
                    // Taken from the socket, and this call has something else to say. Its
                    // reader needn't wait for ever for what it would have been told.
                    if receiving
                        && !matches!(e, EAGAIN | EINTR | ERESTARTSYS)
                        && let Ok(f) = t.files().get(int(a[0]))
                        && let Kind::Inet(s) = &f.kind
                    {
                        s.put_back_err(e);
                    }
                    break;
                }
            }
            done += 1;
            if until.is_some_and(|at| Instant::now() >= at) {
                break;
            }
        }
        if let Some(at) = until {
            let left = at.saturating_duration_since(Instant::now());
            let spec = [(left.as_secs() as i64).to_le_bytes(), (left.subsec_nanos() as i64).to_le_bytes()].concat();
            t.proc.mm().write(a[4], &spec)?;
        }
        Ok(done)
    }

    pub(super) fn socket_syscall(&self, no: Sysno, t: &Arc<Thread>, a: [u64; 6]) -> Result<i64, i64> {
        use Sysno::*;
        if no == sendmmsg || no == recvmmsg {
            return self.many_messages(no, t, a);
        }
        if no == socket || no == socketpair {
            // What Linux checks for every family (__sys_socket, __sock_create); a type that
            // doesn't exist, socketpair hears of later.
            let ty = a[1] as u32 as u64;
            if ty & !(0xf | SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 || (no == socket && no_such_type(a)) {
                return Err(EINVAL);
            }
        } else {
            let f = t.files().get(int(a[0]))?;
            if let Kind::Netlink(nl) = &f.kind {
                return self.netlink_syscall(no, t, nl, &f, a);
            }
            if let Kind::Inet(s) = &f.kind {
                return self.inet_syscall(no, t, s, &f, a);
            }
            if let Kind::Vsock(v) = &f.kind {
                return self.vsock_syscall(no, t, &f, v, a);
            }
        }
        match no {
            socket if a[0] == netlink::AF_NETLINK => self.netlink_socket(t, a),
            socket if a[0] == super::inet::AF_INET || a[0] == super::inet::AF_INET6 => self.inet_socket(t, a),
            // Closing a PF_KEY socket waits for RCU on Linux; netd's stats map
            // swap opens and closes one for that alone. Nothing here needs it.
            socket if a[0] == super::inet::AF_KEY => {
                if a[1] & 0xf != 3 {
                    return Err(ESOCKTNOSUPPORT);
                }
                if a[2] != 2 {
                    return Err(EPROTONOSUPPORT); // PF_KEY_V2 only
                }
                self.inet_socket(t, a)
            }
            socket if a[0] == super::vsock::AF_VSOCK => {
                if a[1] & 0xf != SOCK_STREAM as u64 {
                    return Err(ESOCKTNOSUPPORT);
                }
                let file = File::new(Kind::Vsock(super::vsock::Vsock::new()), (a[1] & SOCK_NONBLOCK) as u32);
                t.files().alloc(file, a[1] & SOCK_CLOEXEC != 0, 0)
            }
            socket => {
                if a[0] != AF_UNIX {
                    return Err(EAFNOSUPPORT);
                }
                let ty = sock_type(a[1])?;
                let file = File::new(Kind::Socket(Socket::new(ty, Cred::of(t))), (a[1] & SOCK_NONBLOCK) as u32);
                t.files().alloc(file, a[1] & SOCK_CLOEXEC != 0, 0)
            }
            socketpair => {
                // Linux takes both descriptors and writes them out before it looks at the
                // family and type (__sys_socketpair), and gives them back if those are wrong.
                let asked = match a[0] {
                    _ if no_such_type(a) => Err(EINVAL),
                    AF_UNIX => sock_type(a[1]),
                    netlink::AF_NETLINK => Err(EOPNOTSUPP),
                    _ => Err(EAFNOSUPPORT),
                };
                let ty = asked.unwrap_or(SOCK_STREAM);
                let cred = Cred::of(t);
                let (x, y) = (Socket::new(ty, cred), Socket::new(ty, cred));
                Socket::connect_pair(&x, &y, Cred::of(t), Cred::of(t));
                let flags = (a[1] & SOCK_NONBLOCK) as u32;
                let cloexec = a[1] & SOCK_CLOEXEC != 0;
                let (x, y) = (File::new(Kind::Socket(x), flags), File::new(Kind::Socket(y), flags));
                let (fx, fy) = {
                    let mut files = t.files();
                    let fx = files.alloc(x.clone(), cloexec, 0)?;
                    match files.alloc(y.clone(), cloexec, 0) {
                        Ok(fy) => (fx, fy),
                        Err(e) => {
                            files.close(fx);
                            return Err(e);
                        }
                    }
                };
                let mut sv = [0u8; 8];
                sv[..4].copy_from_slice(&(fx as i32).to_le_bytes());
                sv[4..].copy_from_slice(&(fy as i32).to_le_bytes());
                let wrote = t.proc.mm().write(a[3], &sv);
                if let Err(e) = wrote.and(asked.map(|_| ())) {
                    let mut files = t.files();
                    files.give_back(fx, &x);
                    files.give_back(fy, &y);
                    return Err(e);
                }
                Ok(0)
            }
            bind => {
                let (sock, _) = self.sock(t, int(a[0]))?;
                let name = match self.read_addr(t, a[1], a[2])? {
                    Some(n) => n,
                    None => return autobind(&sock).map(|_| 0),
                };
                // The socket the name leads to, held until ABSTRACT and this socket's lock
                // are let go: it may be the last reference to it by then, and Socket::drop
                // takes ABSTRACT.
                let found;
                let mut st = sock.st.lock().unwrap();
                if st.name.is_some() {
                    return Err(EINVAL);
                }
                if name[0] == 0 {
                    let mut names = ABSTRACT.lock().unwrap();
                    let key = (sock.ty, name.clone());
                    found = names.get(&key).and_then(Weak::upgrade);
                    // A closed socket's name is free again (unix_release_sock unhashes it),
                    // though a thread sending to it may still hold it.
                    if found.as_ref().is_some_and(|s| !s.closed()) {
                        return Err(EADDRINUSE);
                    }
                    names.insert(key, Arc::downgrade(&sock));
                } else {
                    let vfs = self.vfs.as_deref().ok_or(ENOENT)?;
                    let path = String::from_utf8_lossy(&name).into_owned();
                    let cwd = t.proc.cwd.lock().unwrap().clone();
                    // As mknod would: searched to, made in a directory the caller may write, and the caller's.
                    let (dir, leaf) = self.walk_parent(t, &cwd, &path).map_err(|e| if e == EBUSY { EADDRINUSE } else { e })?;
                    let owner = || {
                        if super::perm::enforcing() {
                            self.may_create(t, &self.creds(t), &dir)?;
                        }
                        Ok(self.new_owner(t, &dir)?.0)
                    };
                    let node = bind_at(vfs, &dir, &leaf, 0o777 & !t.proc.umask.load(Ordering::Relaxed), &sock, &owner)?;
                    st.node = Some(node_key(&vfs.fs_arc(&node), node.ino));
                    st.log_tap = node.path == "/dev/socket/logdw";
                }
                st.name = Some(name);
                Ok(0)
            }
            listen => {
                let (sock, _) = self.sock(t, int(a[0]))?;
                if sock.ty == SOCK_DGRAM {
                    return Err(EOPNOTSUPP);
                }
                let mut st = sock.st.lock().unwrap();
                if st.connected || st.name.is_none() {
                    return Err(EINVAL);
                }
                st.backlog.get_or_insert_with(VecDeque::new);
                let mut cred = Cred::of(t);
                cred.sid = sock.cred.sid;
                st.listen_cred = cred;
                Ok(0)
            }
            accept | accept4 => {
                let (sock, file) = self.sock(t, int(a[0]))?;
                let flags = if no == accept4 { a[3] } else { 0 };
                // No descriptor to give it: EMFILE before the backlog is looked at, as
                // __sys_accept4_file takes the descriptor before do_accept waits.
                if !t.files().has_room() {
                    return Err(EMFILE);
                }
                let until = deadline(sock.st.lock().unwrap().opts.rcvtimeo);
                let conn = loop {
                    let seen = EVENTS.watch_key(sock.key());
                    {
                        let mut st = sock.st.lock().unwrap();
                        let backlog = st.backlog.as_mut().ok_or(EINVAL)?;
                        if let Some(c) = backlog.pop_front() {
                            break c;
                        }
                        if st.shut_rd {
                            return Err(if file.nonblock() { EAGAIN } else { EINVAL });
                        }
                    }
                    if file.nonblock() {
                        return Err(EAGAIN);
                    }
                    wait_or_give_up(t, seen, until)?;
                };
                EVENTS.bump_key(sock.key());
                // A connection takes SO_PASSCRED from its listener: init sets it
                // on sockets declared "passcred", and lmkd counts on it.
                if sock.st.lock().unwrap().passcred {
                    conn.st.lock().unwrap().passcred = true;
                }
                let peer_name = conn.peer().and_then(|p| p.st.lock().unwrap().name.clone());
                let fd = {
                    let mut files = t.files();
                    // No descriptor for it, the table having filled since the look above: it
                    // stays for when there is one. Looked for before its file is made, as
                    // that file's going would close the connection.
                    if !files.has_room() {
                        drop(files);
                        if let Some(backlog) = sock.st.lock().unwrap().backlog.as_mut() {
                            backlog.push_front(conn);
                        }
                        EVENTS.bump_key(sock.key());
                        return Err(EMFILE);
                    }
                    files.alloc(File::new(Kind::Socket(conn.clone()), (flags & SOCK_NONBLOCK) as u32), flags & SOCK_CLOEXEC != 0, 0)?
                };
                if a[1] != 0 {
                    self.write_addr(t, a[1], a[2], peer_name.as_deref())?;
                }
                Ok(fd)
            }
            connect => {
                let (sock, _) = self.sock(t, int(a[0]))?;
                if sock.ty == SOCK_DGRAM && a[2] >= 2 && t.proc.mm().read_vec(a[1], 2)? == [0, 0] {
                    // AF_UNSPEC dissolves a datagram association.
                    let mut st = sock.st.lock().unwrap();
                    st.connected = false;
                    st.peer = None;
                    st.peer_cred = Cred::default();
                    return Ok(0);
                }
                let name = self.read_addr(t, a[1], a[2])?.ok_or(EINVAL)?;
                let target = self.find(t, &name, sock.ty)?;
                if sock.ty == SOCK_DGRAM {
                    let peer_cred = target.cred;
                    let mut st = sock.st.lock().unwrap();
                    st.peer = Some(Arc::downgrade(&target));
                    st.peer_cred = peer_cred;
                    st.connected = true;
                    return Ok(0);
                }
                if sock.st.lock().unwrap().connected {
                    return Err(EISCONN);
                }
                let listener = target;
                if let Some(svc) = &listener.service {
                    // A kernel-side service answers on its own; nothing to accept.
                    let server = Arc::new(Socket { ty: sock.ty, cred: Cred { pid: 1, uid: 0, gid: 0, sid: 0 }, rx: Mutex::new(Queue::default()), st: Mutex::new(State::default()), closed: AtomicBool::new(false), service: Some(svc.clone()), svc_buf: Mutex::new(Vec::new()) });
                    server.st.lock().unwrap().name = listener.st.lock().unwrap().name.clone();
                    let mut client = Cred::of(t);
                    client.sid = sock.cred.sid;
                    Socket::connect_pair(&sock, &server, client, Cred { pid: 1, uid: 0, gid: 0, sid: 0 });
                    sock.st.lock().unwrap().peer_server = Some(server);
                    return Ok(0);
                }
                let mut lst = listener.st.lock().unwrap();
                if lst.shut_rd {
                    return Err(ECONNREFUSED);
                }
                let (listen_cred, listen_name) = (lst.listen_cred, lst.name.clone());
                let server = Socket::new(sock.ty, listen_cred);
                let backlog = lst.backlog.as_mut().ok_or(ECONNREFUSED)?;
                if backlog.len() >= 4096 {
                    return Err(EAGAIN);
                }
                server.st.lock().unwrap().name = listen_name;
                let mut client = Cred::of(t);
                client.sid = sock.cred.sid;
                Socket::connect_pair(&sock, &server, client, listen_cred);
                backlog.push_back(server);
                drop(lst);
                EVENTS.bump_key(listener.key());
                EVENTS.bump_key(sock.key());
                Ok(0)
            }
            getsockname => {
                let (sock, _) = self.sock(t, int(a[0]))?;
                let name = sock.st.lock().unwrap().name.clone();
                self.write_addr(t, a[1], a[2], name.as_deref())?;
                Ok(0)
            }
            getpeername => {
                let (sock, _) = self.sock(t, int(a[0]))?;
                if !sock.st.lock().unwrap().connected {
                    return Err(ENOTCONN);
                }
                let name = sock.peer().and_then(|p| p.st.lock().unwrap().name.clone());
                self.write_addr(t, a[1], a[2], name.as_deref())?;
                Ok(0)
            }
            sendto => {
                let (sock, file) = self.sock(t, int(a[0]))?;
                let data = t.proc.mm().read_vec(a[1], a[2].min(IO_MAX) as usize)?;
                let dest = self.send_dest(t, &sock, a[4], a[5])?;
                let nonblock = file.nonblock() || a[3] & MSG_DONTWAIT != 0;
                self.finish_send(t, &sock, sock.send(t, data, Vec::new(), dest, nonblock), a[3])
            }
            recvfrom => {
                let (sock, file) = self.sock(t, int(a[0]))?;
                let nonblock = file.nonblock() || a[3] & MSG_DONTWAIT != 0;
                let (data, _fds, from, _cred, real) = sock.recv(t, a[2].min(IO_MAX) as usize, a[3], nonblock)?;
                t.proc.mm().write(a[1], &data)?;
                if a[4] != 0 {
                    self.write_addr(t, a[4], a[5], (!from.is_empty()).then_some(&from[..]))?;
                }
                // MSG_TRUNC: the return value is the real datagram length.
                Ok(if a[3] & MSG_TRUNC != 0 { real } else { data.len() } as i64)
            }
            sendmsg => self.sendmsg(t, int(a[0]), a[1], a[2]),
            recvmsg => self.recvmsg(t, int(a[0]), a[1], a[2]),
            shutdown => {
                let (sock, _) = self.sock(t, int(a[0]))?;
                let how = int(a[1]) as u64;
                if how > SHUT_RDWR {
                    return Err(EINVAL);
                }
                let mut st = sock.st.lock().unwrap();
                if how != SHUT_WR {
                    st.shut_rd = true;
                }
                if how != SHUT_RD {
                    st.shut_wr = true;
                    if sock.ty != SOCK_DGRAM
                        && let Some(p) = st.peer.as_ref().and_then(Weak::upgrade)
                    {
                        p.rx.lock().unwrap().write_closed = true;
                        EVENTS.bump_key(p.key());
                    }
                }
                drop(st);
                EVENTS.bump_key(sock.key());
                Ok(0)
            }
            setsockopt => {
                let (sock, _) = self.sock(t, int(a[0]))?;
                if a[1] == SOL_SOCKET && a[2] == SO_PASSCRED {
                    let on = t.proc.mm().read_u32(a[3])? != 0;
                    sock.st.lock().unwrap().passcred = on;
                } else if a[1] == SOL_SOCKET {
                    let val = sockopt_bytes(t, a[3], a[4])?;
                    sock.st.lock().unwrap().opts.set(a[2], &val)?;
                }
                Ok(0) // buffer sizes and the like: accepted
            }
            getsockopt => {
                let (sock, _) = self.sock(t, int(a[0]))?;
                if a[1] != SOL_SOCKET {
                    return Err(ENOPROTOOPT);
                }
                if a[2] == SO_PEERSEC {
                    // The peer socket's label from its socket(); ERANGE says how much room it needs.
                    let sid = if sock.ty == SOCK_DGRAM { 0 } else { sock.st.lock().unwrap().peer_cred.sid };
                    let ctx = super::selinux::context_bytes(sid).ok_or(ENOPROTOOPT)?;
                    let mut mm = t.proc.mm();
                    let cap = mm.read_u32(a[4])? as usize;
                    mm.write_u32(a[4], ctx.len() as u32)?;
                    if cap < ctx.len() {
                        return Err(ERANGE);
                    }
                    mm.write(a[3], &ctx)?;
                    return Ok(0);
                }
                let st = sock.st.lock().unwrap();
                let val: Vec<u8> = match a[2] {
                    SO_PEERCRED => st.peer_cred.bytes().to_vec(),
                    SO_TYPE => sock.ty.to_le_bytes().to_vec(),
                    SO_ERROR | SO_PROTOCOL => 0u32.to_le_bytes().to_vec(),
                    SO_DOMAIN => (AF_UNIX as u32).to_le_bytes().to_vec(),
                    SO_SNDBUF | SO_RCVBUF => (QUEUE_LIMIT as u32).to_le_bytes().to_vec(),
                    SO_PASSCRED => (st.passcred as u32).to_le_bytes().to_vec(),
                    SO_ACCEPTCONN => (st.backlog.is_some() as u32).to_le_bytes().to_vec(),
                    // The peer's SELinux context (libselinux's getpeercon; init's
                    // property service checks it). Every process runs in one
                    // domain, as /proc/<pid>/attr/current says.
                    SO_PEERSEC if st.connected => b"u:r:su:s0\0".to_vec(),
                    opt => st.opts.get(opt).ok_or_else(|| {
                        if super::verbose() {
                            eprintln!("[zeroemu] getsockopt(AF_UNIX, SOL_SOCKET, {opt}) unsupported");
                        }
                        ENOPROTOOPT
                    })?,
                };
                drop(st);
                let mut mm = t.proc.mm();
                let cap = mm.read_u32(a[4])? as usize;
                if a[2] == SO_PEERSEC && cap < val.len() {
                    mm.write_u32(a[4], val.len() as u32)?;
                    return Err(ERANGE);
                }
                let n = cap.min(val.len());
                mm.write(a[3], &val[..n])?;
                mm.write_u32(a[4], n as u32)?;
                Ok(0)
            }
            _ => Err(ENOSYS),
        }
    }

    fn sock(&self, t: &Thread, fd: i64) -> Result<(Arc<Socket>, Arc<File>), i64> {
        let f = t.files().get(fd)?;
        match &f.kind {
            Kind::Socket(s) => Ok((s.clone(), f.clone())),
            _ => Err(ENOTSOCK),
        }
    }

    /// A send's result, with the SIGPIPE a stream's EPIPE raises: only unix_stream_sendmsg
    /// sends one, and unix_dgram_sendmsg, which seqpacket sends go through, never does.
    fn finish_send(&self, t: &Arc<Thread>, sock: &Socket, r: Result<usize, i64>, flags: u64) -> Result<i64, i64> {
        match r {
            Err(EPIPE) if sock.is_stream() => {
                if flags & MSG_NOSIGNAL == 0 {
                    self.send_thread_signal(t, SIGPIPE, SigInfo::user(SIGPIPE, t.proc.pid));
                }
                Err(EPIPE)
            }
            r => r.map(|n| n as i64),
        }
    }

    /// A `sockaddr_un`'s name: a path (up to its NUL, as given), or "\0name"
    /// for the abstract namespace. `None` for an unnamed address.
    fn read_addr(&self, t: &Thread, addr: u64, len: u64) -> Result<Option<Vec<u8>>, i64> {
        if !(2..=110).contains(&len) {
            return Err(EINVAL);
        }
        let b = t.proc.mm().read_vec(addr, len as usize)?;
        if u16::from_le_bytes([b[0], b[1]]) as u64 != AF_UNIX {
            return Err(EINVAL);
        }
        let path = &b[2..];
        match path.first() {
            None => Ok(None),
            Some(0) => Ok(Some(path.to_vec())),
            Some(_) => Ok(Some(path.split(|&c| c == 0).next().unwrap_or(path).to_vec())),
        }
    }

    /// The socket bound at a name (connect, sendto): the socket node a path
    /// resolves to (symlinks followed), or an abstract name.
    fn find(&self, t: &Thread, name: &[u8], ty: u32) -> Result<Arc<Socket>, i64> {
        // A socket whose last descriptor is gone isn't found, though a sender may hold it.
        let sock = if name[0] == 0 {
            let found = ABSTRACT.lock().unwrap().get(&(ty, name.to_vec())).and_then(Weak::upgrade);
            found.filter(|s| !s.closed()).ok_or(ECONNREFUSED)?
        } else {
            let vfs = self.vfs.as_deref().ok_or(ENOENT)?;
            let node = self.resolve(t, AT_FDCWD, &String::from_utf8_lossy(name), true)?;
            let st = vfs.stat(&node)?;
            // Write permission on the node, before what it is (unix_find_bsd).
            self.permission(t, &self.creds(t), &node, &st, super::perm::MAY_WRITE)?;
            if st.mode & S_IFMT != S_IFSOCK {
                return Err(ECONNREFUSED);
            }
            let key = node_key(&vfs.fs_arc(&node), node.ino);
            let found = BOUND.lock().unwrap().get(&key).and_then(|(_, s)| s.upgrade());
            found.filter(|s| !s.closed()).ok_or(ECONNREFUSED)?
        };
        if sock.ty != ty {
            return Err(EPROTOTYPE);
        }
        Ok(sock)
    }

    /// Where a sendto/sendmsg address sends to: datagram sockets look it up;
    /// stream sockets refuse one and seqpacket ignores it, as on Linux.
    fn send_dest(&self, t: &Thread, sock: &Socket, addr: u64, len: u64) -> Result<Option<Arc<Socket>>, i64> {
        if addr == 0 || len == 0 {
            return Ok(None);
        }
        match sock.ty {
            SOCK_DGRAM => {
                let name = self.read_addr(t, addr, len)?.ok_or(EINVAL)?;
                self.find(t, &name, SOCK_DGRAM).map(Some)
            }
            SOCK_STREAM => Err(if sock.st.lock().unwrap().connected { EISCONN } else { EOPNOTSUPP }),
            _ => Ok(None),
        }
    }

    fn write_addr(&self, t: &Thread, addr: u64, len_p: u64, name: Option<&[u8]>) -> Result<(), i64> {
        let mut sa = (AF_UNIX as u16).to_le_bytes().to_vec();
        if let Some(n) = name {
            sa.extend_from_slice(n);
            if n.first() != Some(&0) {
                sa.push(0); // paths are NUL-terminated
            }
        }
        let mut mm = t.proc.mm();
        let cap = mm.read_u32(len_p)? as usize;
        mm.write(addr, &sa[..cap.min(sa.len())])?;
        mm.write_u32(len_p, sa.len() as u32)
    }

    fn sendmsg(&self, t: &Arc<Thread>, fd: i64, msg: u64, flags: u64) -> Result<i64, i64> {
        let (sock, file) = self.sock(t, fd)?;
        let (name, namelen, iov, iovlen, control, controllen) = {
            let mut mm = t.proc.mm();
            (mm.read_u64(msg)?, mm.read_u32(msg + 8)? as u64, mm.read_u64(msg + 16)?, mm.read_u64(msg + 24)?, mm.read_u64(msg + 32)?, mm.read_u64(msg + 40)?)
        };
        let mut data = Vec::new();
        {
            let mut mm = t.proc.mm();
            for i in 0..iovlen.min(1024) {
                let (base, len) = (mm.read_u64(iov + i * 16)?, mm.read_u64(iov + i * 16 + 8)?);
                // IO_MAX in all, not for each: a thousand of them is a lot of memory.
                data.extend(mm.read_vec(base, len.min(IO_MAX - data.len() as u64) as usize)?);
            }
        }
        let mut fds = Vec::new();
        if control != 0 && controllen >= 16 {
            let ctl = t.proc.mm().read_vec(control, controllen.min(4096) as usize)?;
            let mut off = 0;
            while off + 16 <= ctl.len() {
                let len = u64::from_le_bytes(ctl[off..off + 8].try_into().unwrap()) as usize;
                let level = i32::from_le_bytes(ctl[off + 8..off + 12].try_into().unwrap());
                let ty = i32::from_le_bytes(ctl[off + 12..off + 16].try_into().unwrap());
                // A crafted length can wrap `off + len` and panic on the slice.
                let Some(end) = off.checked_add(len) else {
                    return Err(EINVAL);
                };
                if len < 16 || end > ctl.len() {
                    return Err(EINVAL);
                }
                if level as u64 == SOL_SOCKET && ty == SCM_RIGHTS {
                    let files = t.files();
                    for c in ctl[off + 16..off + len].chunks_exact(4) {
                        fds.push(files.get(i32::from_le_bytes(c.try_into().unwrap()) as i64)?);
                    }
                }
                off += len.next_multiple_of(8);
            }
        }
        let dest = self.send_dest(t, &sock, name, namelen)?;
        let nonblock = file.nonblock() || flags & MSG_DONTWAIT != 0;
        self.finish_send(t, &sock, sock.send(t, data, fds, dest, nonblock), flags)
    }

    fn recvmsg(&self, t: &Thread, fd: i64, msg: u64, flags: u64) -> Result<i64, i64> {
        let (sock, file) = self.sock(t, fd)?;
        let (name, iov, iovlen, control, controllen) = {
            let mut mm = t.proc.mm();
            (mm.read_u64(msg)?, mm.read_u64(msg + 16)?, mm.read_u64(msg + 24)?, mm.read_u64(msg + 32)?, mm.read_u64(msg + 40)?)
        };
        let mut iovs = Vec::new();
        {
            let mut mm = t.proc.mm();
            for i in 0..iovlen.min(1024) {
                iovs.push((mm.read_u64(iov + i * 16)?, mm.read_u64(iov + i * 16 + 8)?));
            }
        }
        let total: u64 = iovs.iter().map(|v| v.1).sum();
        let nonblock = file.nonblock() || flags & MSG_DONTWAIT != 0;
        let (data, fds, from, cred, real) = sock.recv(t, total.min(IO_MAX) as usize, flags, nonblock)?;

        // Scatter into the iovecs.
        {
            let mut mm = t.proc.mm();
            let mut off = 0;
            for (base, len) in iovs {
                if off >= data.len() {
                    break;
                }
                let n = (len as usize).min(data.len() - off);
                mm.write(base, &data[off..off + n])?;
                off += n;
            }
        }
        // Control messages: credentials if asked for, then passed files.
        let mut ctl = Vec::new();
        let mut msg_flags = if real > data.len() { MSG_TRUNC as u32 } else { 0 };
        if sock.st.lock().unwrap().passcred {
            push_cmsg(&mut ctl, SCM_CREDENTIALS, &cred.bytes());
        }
        if !fds.is_empty() {
            let need = 16 + fds.len() * 4;
            if (controllen as usize) < ctl.len() + need {
                msg_flags |= MSG_CTRUNC; // the files are dropped, as on Linux
            } else {
                let mut files = t.files();
                let mut raw = Vec::new();
                for f in fds {
                    let nfd = files.alloc(f, flags & MSG_CMSG_CLOEXEC != 0, 0)?;
                    raw.extend_from_slice(&(nfd as i32).to_le_bytes());
                }
                push_cmsg(&mut ctl, SCM_RIGHTS, &raw);
            }
        }
        if ctl.len() > controllen as usize {
            ctl.truncate(controllen as usize);
            msg_flags |= MSG_CTRUNC;
        }
        {
            let mut mm = t.proc.mm();
            if !ctl.is_empty() {
                mm.write(control, &ctl)?;
            }
            mm.write_u64(msg + 40, ctl.len() as u64)?;
            mm.write_u32(msg + 48, msg_flags)?;
        }
        if name != 0 {
            self.write_addr(t, name, msg + 8, (!from.is_empty()).then_some(&from[..]))?;
        }
        Ok(if flags & MSG_TRUNC != 0 { real as i64 } else { data.len() as i64 })
    }
}

/// Binds to a fresh abstract name, "\0" and five hex digits (Linux's autobind).
fn autobind(sock: &Arc<Socket>) -> Result<(), i64> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let mut st = sock.st.lock().unwrap();
    if st.name.is_some() {
        return Ok(());
    }
    let mut names = ABSTRACT.lock().unwrap();
    for _ in 0..0x100000 {
        let name = format!("\0{:05x}", NEXT.fetch_add(1, Ordering::Relaxed) & 0xfffff).into_bytes();
        let key = (sock.ty, name.clone());
        // Not upgraded to see whether it is closed: the reference upgraded could be the
        // last by the time it went, under ABSTRACT, which Socket::drop takes. Any free name
        // will do, so a closed socket that a sender still holds keeps its name from this.
        if names.get(&key).is_none_or(|w| w.strong_count() == 0) {
            names.insert(key, Arc::downgrade(sock));
            st.name = Some(name);
            return Ok(());
        }
    }
    Err(ENOSPC)
}

/// Whether socket() or socketpair() names a type that doesn't exist, of a family number
/// that could: another family is what __sock_create complains of first.
fn no_such_type(a: [u64; 6]) -> bool {
    a[0] < NPROTO && a[1] & 0xf >= SOCK_MAX
}

fn sock_type(ty: u64) -> Result<u32, i64> {
    match (ty & 0xf) as u32 {
        t @ (SOCK_STREAM | SOCK_DGRAM | SOCK_SEQPACKET) => Ok(t),
        _ => Err(EPROTONOSUPPORT),
    }
}

/// Appends a `cmsghdr` (64-bit layout) with SOL_SOCKET level, padded to 8.
fn push_cmsg(out: &mut Vec<u8>, ty: i32, data: &[u8]) {
    out.extend_from_slice(&((16 + data.len()) as u64).to_le_bytes());
    out.extend_from_slice(&(SOL_SOCKET as i32).to_le_bytes());
    out.extend_from_slice(&ty.to_le_bytes());
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(8) {
        out.push(0);
    }
}
