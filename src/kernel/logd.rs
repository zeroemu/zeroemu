//! logd, answered inside the kernel: the three sockets liblog talks to, so
//! every Android process's log output appears on stderr and Android's own
//! `logcat` can read it back.
//!
//! - `/dev/socket/logdw` (datagram): each write is an `android_log_header_t`
//!   (log id u8, tid u16, realtime sec u32 + nsec u32) and a payload; text
//!   buffers carry priority u8, tag\0, message\0.
//! - `/dev/socket/logdr` (seqpacket): a reader sends one command
//!   (`dumpAndClose` or `stream`, then `lids=0,3 tail=N start=S.N pid=P`) and
//!   receives one `logger_entry` packet per record.
//! - `/dev/socket/logd` (stream): control commands such as `clear 0` and
//!   `getLogSize 0`, each answered with a NUL-terminated string.
//!
//! `ZEROEMU_LOG=<V|D|I|W|E|F|S>` sets the lowest priority printed: by default W for
//! a boot and I for a program. zeroemu's own developer notes print at I or below.
//! Once init starts the real logd on sockets of its own, the kernel still
//! prints what that logd receives (`tap`), so logs stay on the terminal.

use super::unix::{self, Service, Socket};
use crate::vfs::Vfs;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

const LOG_ID_MAX: u8 = 8;
/// Buffers with binary payloads (events, stats, security): kept, not printed.
const BINARY: u32 = 1 << 2 | 1 << 5 | 1 << 6;
/// sizeof(android_log_header_t).
const HEADER: usize = 11;
/// sizeof(logger_entry), the v4 header readers receive.
const ENTRY_HEADER: usize = 28;
/// LOGGER_ENTRY_MAX_PAYLOAD.
const PAYLOAD_MAX: usize = 4068;
/// What each buffer reports as its size; all buffers share one ring of this
/// times the buffer count.
const BUFFER_SIZE: usize = 256 << 10;

struct Entry {
    lid: u8,
    pid: i32,
    tid: u32,
    sec: u32,
    nsec: u32,
    payload: Vec<u8>,
}

impl Entry {
    /// A datagram written to logdw by process `pid`.
    fn parse(data: &[u8], pid: i32) -> Option<Entry> {
        if data.len() <= HEADER || data[0] >= LOG_ID_MAX {
            return None;
        }
        Some(Entry {
            lid: data[0],
            pid,
            tid: u16::from_le_bytes([data[1], data[2]]) as u32,
            sec: le32(&data[3..]),
            nsec: le32(&data[7..]),
            payload: data[HEADER..data.len().min(HEADER + PAYLOAD_MAX)].to_vec(),
        })
    }

    /// Prints a text record the way `logcat -v threadtime` does, with time
    /// since boot in place of the date.
    fn print(&self) {
        let (level, _, boot) = printer();
        if let Some(out) = self.text(level, boot.elapsed()) {
            let _ = std::io::Write::write_all(&mut std::io::stderr(), out.as_bytes());
        }
    }

    /// What `print` shows at time `t`: nothing for binary buffers or below `level`.
    fn text(&self, level: u8, t: Duration) -> Option<String> {
        if BINARY & 1 << self.lid != 0 {
            return None;
        }
        let (&prio, rest) = self.payload.split_first()?;
        if prio < level {
            return None;
        }
        let (tag, rest) = cstr(rest);
        let (msg, _) = cstr(rest);
        let p = b"??VDIWEFS".get(prio as usize).copied().unwrap_or(b'?') as char;
        let tag = String::from_utf8_lossy(tag);
        let msg = String::from_utf8_lossy(msg);
        let mut out = String::new();
        for line in msg.trim_end_matches('\n').split('\n') {
            out += &format!("{:5}.{:03} {:5} {:5} {p} {tag}: {line}\n", t.as_secs(), t.subsec_millis(), self.pid, self.tid);
        }
        Some(out)
    }

    fn packet(&self) -> Vec<u8> {
        let mut p = Vec::with_capacity(ENTRY_HEADER + self.payload.len());
        p.extend_from_slice(&(self.payload.len() as u16).to_le_bytes());
        p.extend_from_slice(&(ENTRY_HEADER as u16).to_le_bytes());
        p.extend_from_slice(&self.pid.to_le_bytes());
        p.extend_from_slice(&self.tid.to_le_bytes());
        p.extend_from_slice(&self.sec.to_le_bytes());
        p.extend_from_slice(&self.nsec.to_le_bytes());
        p.extend_from_slice(&(self.lid as u32).to_le_bytes());
        p.extend_from_slice(&0u32.to_le_bytes()); // uid: everything runs as root
        p.extend_from_slice(&self.payload);
        p
    }
}

/// What a reader asked for.
#[derive(Clone, Copy)]
struct Filter {
    lids: u32,
    pid: i32,
    start: (u32, u32),
}

impl Filter {
    fn wants(&self, e: &Entry) -> bool {
        self.lids & 1 << e.lid != 0 && (self.pid == 0 || self.pid == e.pid) && (e.sec, e.nsec) >= self.start
    }
}

#[derive(Default)]
struct Logs {
    entries: VecDeque<Entry>,
    bytes: usize,
    /// `stream` readers, sent each new entry as it arrives.
    readers: Vec<(Weak<Socket>, Filter)>,
}

struct Logd {
    logs: Mutex<Logs>,
}

/// Android's priorities: 2 V, 3 D, 4 I, 5 W, 6 E, 7 F.
pub const INFO: u8 = 4;
pub const WARN: u8 = 5;
/// Nothing at all (ZEROEMU_LOG=S).
pub const SILENT: u8 = u8::MAX;

/// The lowest priority printed when ZEROEMU_LOG doesn't say: of liblog's records, and
/// of /dev/kmsg's (init's and ueventd's), which can differ (kernel::quiet_logs).
static DEFAULT_LEVEL: AtomicU8 = AtomicU8::new(INFO);
static DEFAULT_KMSG_LEVEL: AtomicU8 = AtomicU8::new(INFO);

/// Sets what ZEROEMU_LOG defaults to, for liblog and for /dev/kmsg; before anything
/// is printed.
pub fn set_default_level(level: u8, kmsg: u8) {
    DEFAULT_LEVEL.store(level, Ordering::Relaxed);
    DEFAULT_KMSG_LEVEL.store(kmsg, Ordering::Relaxed);
}

/// (lowest priority printed to stderr, the same for /dev/kmsg, time zero), fixed at
/// first use. ZEROEMU_LOG sets both.
fn printer() -> (u8, u8, Instant) {
    static PRINTER: OnceLock<(u8, u8, Instant)> = OnceLock::new();
    *PRINTER.get_or_init(|| {
        let level = match std::env::var("ZEROEMU_LOG").ok().and_then(|v| v.bytes().next()) {
            Some(b'V' | b'v') => 2,
            Some(b'D' | b'd') => 3,
            Some(b'I' | b'i') => INFO,
            Some(b'W' | b'w') => WARN,
            Some(b'E' | b'e') => 6,
            Some(b'F' | b'f') => 7,
            Some(b'S' | b's') => SILENT,
            _ => return (DEFAULT_LEVEL.load(Ordering::Relaxed), DEFAULT_KMSG_LEVEL.load(Ordering::Relaxed), Instant::now()),
        };
        (level, level, Instant::now())
    })
}

/// Whether records of priority `prio` print.
pub fn shows(prio: u8) -> bool {
    prio >= printer().0
}

/// Whether a /dev/kmsg record of this syslog level prints.
pub fn shows_kmsg(level: Option<u32>) -> bool {
    kmsg_prio(level) >= printer().1
}

/// The priority of a /dev/kmsg record, from its syslog level (the N of a `<N>`
/// prefix, facility included; Linux takes a record without one as a warning).
fn kmsg_prio(level: Option<u32>) -> u8 {
    match level.map(|l| l & 7) {
        Some(0..=3) => 6,
        Some(4) | None => WARN,
        Some(5 | 6) => INFO,
        Some(_) => 3,
    }
}

/// AID_LOGD and AID_STATSD, which own these sockets on a device.
const LOGD: (u32, u32) = (1036, 1036);
const STATSD: (u32, u32) = (1066, 1066);

/// Creates logd's sockets in /dev/socket (and a sink for statsd's), with
/// logd.rc's modes; the returned sockets must be kept alive.
pub fn start(vfs: &Vfs) -> Vec<Arc<Socket>> {
    printer();
    let logd: Arc<dyn Service> = Arc::new(Logd { logs: Mutex::default() });
    vec![
        unix::bind_service(vfs, "/dev/socket/logdw", 0o222, LOGD, logd.clone()),
        unix::listen_service(vfs, "/dev/socket/logdr", unix::SOCK_SEQPACKET, 0o666, LOGD, logd.clone()),
        unix::listen_service(vfs, "/dev/socket/logd", unix::SOCK_STREAM, 0o666, LOGD, logd),
        unix::bind_service(vfs, "/dev/socket/statsdw", 0o222, STATSD, Arc::new(Discard)),
    ]
}

/// A datagram delivered to a process's /dev/socket/logdw (the real logd):
/// printed exactly as the kernel's logd prints its own records.
pub fn tap(data: &[u8], pid: i32) {
    if let Some(e) = Entry::parse(data, pid) {
        e.print();
    }
}

/// Accepts datagrams and drops them.
struct Discard;
impl Service for Discard {}

fn cstr(b: &[u8]) -> (&[u8], &[u8]) {
    match b.iter().position(|&c| c == 0) {
        Some(n) => (&b[..n], &b[n + 1..]),
        None => (b, &[]),
    }
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().unwrap())
}

impl Logd {
    fn clear(&self, lids: u32) {
        let mut logs = self.logs.lock().unwrap();
        logs.entries.retain(|e| lids & 1 << e.lid == 0);
        logs.bytes = logs.entries.iter().map(|e| e.payload.len()).sum();
    }

    fn used(&self, lids: u32) -> usize {
        let logs = self.logs.lock().unwrap();
        logs.entries.iter().filter(|e| lids & 1 << e.lid != 0).map(|e| ENTRY_HEADER + e.payload.len()).sum()
    }

    /// Answers one control command.
    fn control(&self, cmd: &str) -> String {
        let mut words = cmd.split_whitespace();
        let verb = words.next().unwrap_or("");
        // Buffer ids are sent as signed numbers; -1 means all of them.
        let lids = match words.next().and_then(|w| w.parse::<i64>().ok()) {
            Some(id) if (0..LOG_ID_MAX as i64).contains(&id) => 1 << id,
            _ => u32::MAX,
        };
        match verb {
            "clear" => {
                self.clear(lids);
                "success".into()
            }
            "getLogSize" => BUFFER_SIZE.to_string(),
            "getLogSizeUsed" | "getLogSizeReadable" => self.used(lids).to_string(),
            "setLogSize" | "setPruneList" | "reinit" => "success".into(),
            "getPruneList" => String::new(),
            "getStatistics" => format!("zeroemu logd: {} bytes in {} entries\n", self.used(u32::MAX), self.logs.lock().unwrap().entries.len()),
            _ => "Invalid".into(),
        }
    }
}

impl Service for Logd {
    /// logdw: one record from process `pid`.
    fn datagram(&self, data: &[u8], pid: i32) {
        let Some(e) = Entry::parse(data, pid) else { return };
        e.print();
        let mut logs = self.logs.lock().unwrap();
        if !logs.readers.is_empty() {
            let packet = e.packet();
            logs.readers.retain(|(conn, f)| !f.wants(&e) || conn.upgrade().is_some_and(|c| c.push(packet.clone())));
        }
        logs.bytes += e.payload.len();
        logs.entries.push_back(e);
        while logs.bytes > BUFFER_SIZE * LOG_ID_MAX as usize {
            let old = logs.entries.pop_front().unwrap();
            logs.bytes -= old.payload.len();
        }
    }

    /// logdr: a reader's command.
    fn packet(&self, conn: &Arc<Socket>, data: &[u8]) {
        let cmd = String::from_utf8_lossy(cstr(data).0).into_owned();
        let mut f = Filter { lids: u32::MAX, pid: 0, start: (0, 0) };
        let mut tail = 0;
        for word in cmd.split_whitespace() {
            if let Some(v) = word.strip_prefix("lids=") {
                f.lids = v.split(',').filter_map(|id| id.parse::<u8>().ok()).filter(|&id| id < LOG_ID_MAX).fold(0, |m, id| m | 1 << id);
            } else if let Some(v) = word.strip_prefix("tail=") {
                tail = v.parse().unwrap_or(0);
            } else if let Some(v) = word.strip_prefix("pid=") {
                f.pid = v.parse().unwrap_or(0);
            } else if let Some(v) = word.strip_prefix("start=") {
                let (s, ns) = v.split_once('.').unwrap_or((v, "0"));
                f.start = (s.parse().unwrap_or(0), ns.parse().unwrap_or(0));
            }
        }
        let mut logs = self.logs.lock().unwrap();
        let matching: Vec<&Entry> = logs.entries.iter().filter(|e| f.wants(e)).collect();
        let skip = if tail > 0 { matching.len().saturating_sub(tail) } else { 0 };
        for e in &matching[skip..] {
            conn.push(e.packet());
        }
        if cmd.starts_with("dumpAndClose") {
            conn.finish();
        } else {
            logs.readers.push((Arc::downgrade(conn), f));
        }
    }

    /// logd: NUL-terminated control commands.
    fn handle(&self, buf: &mut Vec<u8>) -> Option<Vec<u8>> {
        let n = buf.iter().position(|&c| c == 0)?;
        let cmd = String::from_utf8_lossy(&buf[..n]).into_owned();
        buf.drain(..=n);
        let mut reply = self.control(&cmd).into_bytes();
        reply.push(0);
        Some(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A liblog datagram: android_log_header_t, then priority, tag, message.
    fn datagram(lid: u8, tid: u16, prio: u8, tag: &str, msg: &str) -> Vec<u8> {
        let mut d = vec![lid];
        d.extend_from_slice(&tid.to_le_bytes());
        d.extend_from_slice(&[0; 8]);
        d.push(prio);
        d.extend_from_slice(tag.as_bytes());
        d.push(0);
        d.extend_from_slice(msg.as_bytes());
        d.push(0);
        d
    }

    #[test]
    fn records_print_like_logcat_threadtime() {
        let e = Entry::parse(&datagram(0, 9, 4, "tag", "one\ntwo\n"), 7).unwrap();
        assert_eq!(e.text(4, Duration::from_millis(1234)).unwrap(), "    1.234     7     9 I tag: one\n    1.234     7     9 I tag: two\n");
    }

    #[test]
    fn filtered_records_are_not_printed() {
        let debug = Entry::parse(&datagram(0, 1, 3, "t", "m"), 1).unwrap();
        assert!(debug.text(4, Duration::ZERO).is_none());
        assert!(debug.text(2, Duration::ZERO).is_some());
        let events = Entry::parse(&datagram(2, 1, 4, "t", "m"), 1).unwrap();
        assert!(events.text(0, Duration::ZERO).is_none());
    }

    #[test]
    fn malformed_datagrams_are_ignored() {
        assert!(Entry::parse(&[0; HEADER], 1).is_none());
        assert!(Entry::parse(&datagram(LOG_ID_MAX, 1, 4, "t", "m"), 1).is_none());
    }
}
