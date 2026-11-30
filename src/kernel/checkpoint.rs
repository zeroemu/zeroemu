//! Checkpoints of a device's /data, so that a crash, a kill or a power cut loses only
//! what changed since the last one rather than everything since the device started.
//!
//! /data lives in memory and is written whole to its data image at a clean exit
//! (`Persist::save`), which for a device in use takes seconds. In between, its changes
//! go to a log beside the image, `<image>.log`, every `interval()`:
//!
//! - While guest code runs, the pages of /data that have changed and that nothing has
//!   mapped are written to the log (`Tmpfs::write_back`).
//! - Guest code stops for a moment (`vcpus::Pool::pause`), so that /data is as it was at
//!   one moment, as a disk is when the power goes. The pages changed since are written
//!   too, and the trees' structure is taken, with where each page is kept: in the data
//!   image, unchanged since it was written, or in the log (`Tmpfs::capture`).
//! - Guest code runs again while that structure is written to the log, the log is synced
//!   to the disk, and then a header naming it is, in the other of the two header pages
//!   than the last checkpoint's, so that a header half written leaves the last one.
//!
//! The pages of /data that leave memory go to the log too, rather than to a scratch file
//! (`pagecache::Store`). Nothing in the log is written over: a page the last checkpoint
//! names stays as it is until a later checkpoint has been written (`pagecache::Log`).
//!
//! At boot, a log whose newest whole checkpoint was taken against the data image there
//! now is what /data starts from; otherwise the image is. A clean exit writes a new image
//! and deletes the log.

use crate::pagecache::{LOG_HEADER_PAGES, Log, Place, Store};
use crate::phys::PAGE;
use crate::tmpfs::{Captured, SavedTree, Tmpfs};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HEADER_MAGIC: &[u8; 16] = b"zeroemu log 1\n\0\0";
const TREES_MAGIC: &[u8; 16] = b"zeroemu trees 1\n";
/// Far more structure than any /data has (a few MB): a header saying more is a bad one,
/// and isn't read into memory.
const TREES_MAX: u64 = 256 << 20;

/// How often a checkpoint is taken: ZEROEMU_CHECKPOINT seconds, 30 by default; 0 for
/// never.
pub fn interval() -> Option<Duration> {
    let secs = std::env::var("ZEROEMU_CHECKPOINT").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(30);
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// The log of the data image at `data`.
pub fn log_path(data: &Path) -> PathBuf {
    let mut s = data.as_os_str().to_owned();
    s.push(".log");
    s.into()
}

/// Says which data image a log was taken against, so that a log a clean exit didn't get
/// to delete is never put over the image it wrote: device and inode numbers, length and
/// mtime. All 0 for none.
pub type Identity = [u64; 4];

pub fn identity(file: Option<&File>) -> io::Result<Identity> {
    let Some(file) = file else { return Ok([0; 4]) };
    let m = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok([m.dev(), m.ino(), m.len(), (m.mtime() as u64).wrapping_mul(1_000_000_000).wrapping_add(m.mtime_nsec() as u64)])
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        Ok([1, m.creation_time(), m.len(), m.last_write_time()])
    }
}

/// FNV-1a over 8 bytes at a time: enough to tell a page half written, or a structure
/// whose place was used again since, from what a checkpoint wrote.
fn checksum(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut words = bytes.chunks_exact(8);
    for w in words.by_ref() {
        h = (h ^ u64::from_le_bytes(w.try_into().unwrap())).wrapping_mul(0x0100_0000_01b3);
    }
    for &b in words.remainder() {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    h ^ bytes.len() as u64
}

/// A header: the checkpoint's number, the image it was taken against, where its trees
/// are and their checksum, and when it was taken (seconds since 1970).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Header {
    seq: u64,
    base: Identity,
    trees_at: u64,
    trees_len: u64,
    trees_sum: u64,
    taken: u64,
}

impl Header {
    fn to_page(self) -> Vec<u8> {
        let mut b = HEADER_MAGIC.to_vec();
        for v in [self.seq, self.base[0], self.base[1], self.base[2], self.base[3], self.trees_at, self.trees_len, self.trees_sum, self.taken] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        let sum = checksum(&b);
        b.extend_from_slice(&sum.to_le_bytes());
        b.resize(PAGE as usize, 0);
        b
    }

    fn from_page(b: &[u8]) -> Option<Header> {
        let end = HEADER_MAGIC.len() + 9 * 8;
        if b.len() < end + 8 || b[..HEADER_MAGIC.len()] != HEADER_MAGIC[..] || checksum(&b[..end]) != u64::from_le_bytes(b[end..end + 8].try_into().unwrap()) {
            return None;
        }
        let v: Vec<u64> = b[HEADER_MAGIC.len()..end].chunks_exact(8).map(|w| u64::from_le_bytes(w.try_into().unwrap())).collect();
        Some(Header { seq: v[0], base: [v[1], v[2], v[3], v[4]], trees_at: v[5], trees_len: v[6], trees_sum: v[7], taken: v[8] })
    }
}

/// The checkpoint a log had, read and checked, ready to go in.
pub struct Found {
    file: File,
    header: Header,
    trees: Vec<SavedTree>,
    /// The log's places it names, the trees' own too: (first page, how many).
    used: Vec<(u64, u64)>,
}

impl Found {
    /// When it was taken, in seconds since 1970.
    pub fn taken(&self) -> u64 {
        self.header.taken
    }
}

/// Whose the file at a log's path is.
#[derive(Debug, PartialEq)]
pub enum Owner {
    Nobody,
    /// A log of zeroemu's: a header page says so.
    Zeroemu,
    /// Anything else, a link or an empty file too: never read, written over or deleted.
    Other,
}

pub fn owner(path: &Path) -> io::Result<Owner> {
    Ok(match open_log(path, false)? {
        (Owner::Zeroemu, _) => Owner::Zeroemu,
        (o, _) => o,
    })
}

/// The file at a log's path, opened once and looked at through that handle, so that
/// what is read or written is what was looked at: the log, if it is zeroemu's (for
/// writing too, if `write`).
pub fn open_log(path: &Path, write: bool) -> io::Result<(Owner, Option<File>)> {
    let file = match open_no_follow(path, write) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Owner::Nobody, None)),
        // A link, where the system says so by refusing it (ELOOP).
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok((Owner::Other, None)),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.file_type().is_file() || !is_log(&file)? {
        return Ok((Owner::Other, None));
    }
    Ok((Owner::Zeroemu, Some(file)))
}

/// Whether an open file is a log of zeroemu's: a header page has its magic.
fn is_log(file: &File) -> io::Result<bool> {
    for slot in 0..LOG_HEADER_PAGES {
        let mut magic = [0; HEADER_MAGIC.len()];
        match read_at(file, &mut magic, slot * PAGE) {
            Ok(()) if magic == *HEADER_MAGIC => return Ok(true),
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// The file at `path` itself, never what a link there points to (whose handle is then
/// not a file's, on Windows); for writing too if `write`. Without waiting, should it be
/// a FIFO.
fn open_no_follow(path: &Path, write: bool) -> io::Result<File> {
    let mut open = std::fs::OpenOptions::new();
    open.read(true).write(write);
    no_follow(&mut open);
    open.open(path)
}

fn no_follow(open: &mut std::fs::OpenOptions) {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(open, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    {
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        std::os::windows::fs::OpenOptionsExt::custom_flags(open, FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

/// Moves a log of zeroemu's out of the way, to a name nothing has (`<log>.bad`, then
/// `<log>.bad.1` on), never over another file: where it went.
pub fn set_aside(log: &Path) -> io::Result<PathBuf> {
    for i in 0..1000 {
        let mut name = log.as_os_str().to_owned();
        name.push(if i == 0 { ".bad".to_string() } else { format!(".bad.{i}") });
        let aside = PathBuf::from(name);
        match move_no_replace(log, &aside) {
            Ok(()) => return Ok(aside),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("no free name to move it to"))
}

/// Gives the file at `from` the name `to`, if nothing has it (AlreadyExists if
/// something does). A link fails if the name is taken, where a rename would replace
/// what has it; where the file system has no links (FAT, exFAT), a rename that fails
/// likewise, where the system has one.
pub fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::hard_link(from, to) {
        Ok(()) => std::fs::remove_file(from),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => rename_no_replace(from, to),
    }
}

#[cfg(target_os = "macos")]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let (from, to) = (std::ffi::CString::new(from.as_os_str().as_bytes())?, std::ffi::CString::new(to.as_os_str().as_bytes())?);
    match unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(target_os = "linux")]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let (from, to) = (std::ffi::CString::new(from.as_os_str().as_bytes())?, std::ffi::CString::new(to.as_os_str().as_bytes())?);
    match unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Elsewhere there is no rename that won't replace: refused.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn rename_no_replace(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Reads the newest checkpoint in `file`, a log of zeroemu's opened for writing
/// (`open_log`), if it was taken against the image `base` (None if there is none), whose
/// length is `base_len`. Ok(None) when the log has no checkpoint yet, or its newest is of another
/// image. Only the newest: the places an older one named may have been used again since.
/// Its header half written is no header, and the one before is the newest. An error is
/// a log that couldn't be read, or whose newest checkpoint isn't whole, which needs a look.
pub fn read(file: File, base: Identity, base_len: u64, trees: &[(&'static str, Arc<Tmpfs>)]) -> io::Result<Option<Found>> {
    let len = file.metadata()?.len();
    let mut newest: Option<Header> = None;
    for slot in 0..LOG_HEADER_PAGES {
        let mut page = vec![0; PAGE as usize];
        match read_at(&file, &mut page, slot * PAGE) {
            Ok(()) => {}
            // A log cut short before its headers has none there.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => continue,
            Err(e) => return Err(e),
        }
        if let Some(h) = Header::from_page(&page)
            && h.seq % LOG_HEADER_PAGES == slot
            && newest.is_none_or(|n| h.seq > n.seq)
        {
            newest = Some(h);
        }
    }
    let Some(header) = newest.filter(|h| h.base == base && h.seq > 0) else { return Ok(None) };
    let (trees, used) = read_trees(&file, len, &header, base_len, trees)?;
    Ok(Some(Found { file, header, trees, used }))
}

fn read_trees(file: &File, len: u64, h: &Header, base_len: u64, trees: &[(&'static str, Arc<Tmpfs>)]) -> io::Result<(Vec<SavedTree>, Vec<(u64, u64)>)> {
    let bad = |what: &str| io::Error::other(format!("its checkpoint {what}"));
    if h.trees_at % PAGE != 0 || h.trees_at < LOG_HEADER_PAGES * PAGE || h.trees_len > TREES_MAX || h.trees_at.checked_add(h.trees_len).is_none_or(|e| e > len) {
        return Err(bad("is outside the log"));
    }
    let mut bytes = vec![0; h.trees_len as usize];
    read_at(file, &mut bytes, h.trees_at)?;
    if checksum(&bytes) != h.trees_sum {
        return Err(bad("doesn't match its checksum"));
    }
    let mut r = &bytes[..];
    let mut magic = [0; 16];
    io::Read::read_exact(&mut r, &mut magic)?;
    if magic != *TREES_MAGIC {
        return Err(bad("isn't one this zeroemu knows"));
    }
    let mut used = vec![(h.trees_at / PAGE, h.trees_len.div_ceil(PAGE).max(1))];
    let mut place = |at: u64, n: u64| match Store::place(at) {
        Some(Place::Image(off)) => off % PAGE == 0 && n.checked_mul(PAGE).and_then(|b| b.checked_add(off)).is_some_and(|e| e <= base_len),
        Some(Place::Log(off)) => {
            let fits = off % PAGE == 0 && off >= LOG_HEADER_PAGES * PAGE && n.checked_mul(PAGE).and_then(|b| b.checked_add(off)).is_some_and(|e| e <= len);
            if fits {
                used.push((off / PAGE, n));
            }
            fits
        }
        None => false,
    };
    let mut read = Vec::new();
    for (name, tree) in trees {
        let saved = get_bytes(&mut r)?;
        if saved != name.as_bytes() {
            return Err(bad("has other trees than this zeroemu keeps"));
        }
        read.push(tree.read_checkpoint(&mut r, &mut place)?);
    }
    // No place for two pages, which one being written out would free under the other.
    used.sort_unstable();
    if used.windows(2).any(|w| w[0].0 + w[0].1 > w[1].0) {
        return Err(bad("names a place twice"));
    }
    Ok((read, used))
}

fn get_bytes(r: &mut &[u8]) -> io::Result<Vec<u8>> {
    let mut n = [0; 8];
    io::Read::read_exact(r, &mut n)?;
    let n = u64::from_le_bytes(n);
    if n > 4096 {
        return Err(io::Error::other("a checkpoint's tree has too long a name"));
    }
    let mut b = vec![0; n as usize];
    io::Read::read_exact(r, &mut b)?;
    Ok(b)
}

/// Checkpoints being taken: the log this run of zeroemu writes them to.
pub struct Checkpoints {
    path: PathBuf,
    base: Identity,
    /// The log's own identity, so that only it is deleted at exit, whatever has its
    /// name by then.
    file: Identity,
    st: Mutex<State>,
}

#[derive(Default)]
pub struct State {
    /// The last checkpoint written, 0 for none.
    seq: u64,
    /// Where its trees are: (offset, pages).
    trees: Option<(u64, u64)>,
    /// Their checksum and length: a checkpoint that would be the same isn't written.
    last: Option<(u64, u64)>,
    /// The trees of checkpoints that failed since, whose header may have reached the
    /// disk all the same, and be the newest: their places stay theirs, and the next
    /// checkpoint is written even if it is the same as the last, so that its header goes
    /// over theirs, before anything they name is let go.
    failed: Vec<(u64, u64)>,
    /// Said once: checkpoints fail.
    complained: bool,
}

/// What a checkpoint did.
pub enum Took {
    Written { bytes: u64 },
    Unchanged,
}

impl Checkpoints {
    /// Goes on with the log `found` came from: its places are in use, and the next
    /// checkpoint goes in the other header. `store` keeps /data's pages there from now on.
    /// The log is synced first: what it holds may have reached only the host's memory
    /// before zeroemu stopped, and places the newest checkpoint doesn't name are about to
    /// be used again, which the older one may name; on the disk, the newest must be there
    /// before they are. An error leaves the log as it is, and nothing taken from it.
    pub fn resume(path: PathBuf, base: Identity, found: Found, store: &Store) -> io::Result<(Checkpoints, Vec<SavedTree>)> {
        let Found { file, header, trees, used } = found;
        file.sync_all()?;
        let me = identity(Some(&file))?;
        store.set_log(Log::new(file, &used));
        let st = State { seq: header.seq, trees: Some((header.trees_at, header.trees_len.div_ceil(PAGE).max(1))), last: Some((header.trees_sum, header.trees_len)), ..State::default() };
        Ok((Checkpoints { path, base, file: me, st: Mutex::new(st) }, trees))
    }

    /// A new log at `path`, over one of zeroemu's there (never another file: see
    /// `owner`), taken against the image `base`. Its first header says it is a log with no
    /// checkpoint yet.
    pub fn start(path: PathBuf, base: Identity, store: &Store) -> io::Result<Checkpoints> {
        // Made whole under a name of its own first, so that the log's name never has a
        // file that doesn't say it is a log (which would be left alone ever after).
        let mut staged = path.as_os_str().to_owned();
        staged.push(format!(".{}.new", std::process::id()));
        let staged = PathBuf::from(staged);
        let mut create = std::fs::OpenOptions::new();
        create.read(true).write(true).create_new(true);
        no_follow(&mut create);
        let file = match create.open(&staged) {
            // One a zeroemu of the same number left, and only that.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && open_log(&staged, false)?.0 == Owner::Zeroemu => {
                std::fs::remove_file(&staged)?;
                create.open(&staged)?
            }
            r => r?,
        };
        let put = (|| {
            let empty = Header { seq: 0, base, trees_at: 0, trees_len: 0, trees_sum: 0, taken: 0 };
            write_at(&file, &empty.to_page(), 0)?;
            file.sync_all()?;
            match open_log(&path, false)?.0 {
                Owner::Nobody => move_no_replace(&staged, &path),
                // A log of another image, or of this one with nothing of use. Its image's
                // new name reaches the disk first: a power cut mustn't keep the old image
                // and lose its log.
                Owner::Zeroemu => sync_known(&path).and_then(|()| std::fs::rename(&staged, &path)),
                Owner::Other => Err(io::Error::other("the file there isn't a log of zeroemu's: it is left as it is")),
            }
        })();
        let _ = std::fs::remove_file(&staged);
        put?;
        sync_known(&path)?;
        let me = identity(Some(&file))?;
        store.set_log(Log::new(file, &[]));
        Ok(Checkpoints { path, base, file: me, st: Mutex::default() })
    }

    /// Deletes the log, if what has its name is still it: once a save has made it
    /// unneeded.
    pub fn remove(&self) -> io::Result<()> {
        let there = match open_no_follow(&self.path, false) {
            Ok(f) => identity(Some(&f))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        // Its length and mtime change as it is written: the same file is the same device
        // and inode (on Windows, creation time).
        if there[..2] != self.file[..2] {
            return Err(io::Error::other("another file has its name now; it is left as it is"));
        }
        std::fs::remove_file(&self.path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// One at a time: whoever takes a checkpoint holds this from before it looks at
    /// /data until it is written.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap()
    }

    /// Says a failure, once until a checkpoint is written again.
    pub fn complain(&self, st: &mut State, e: &dyn std::fmt::Display) {
        if !std::mem::replace(&mut st.complained, true) {
            eprintln!("zeroemu: {}: no checkpoint of /data: {e}", self.path.display());
        }
    }

    /// Writes the checkpoint begun as `epoch` (`Log::begin`), whose trees are
    /// `captured`.
    pub fn commit(&self, st: &mut State, log: &Log, epoch: u64, captured: &[(&'static str, Captured)]) -> io::Result<Took> {
        let mut bytes = TREES_MAGIC.to_vec();
        for (name, tree) in captured {
            bytes.extend_from_slice(&(name.len() as u64).to_le_bytes());
            bytes.extend_from_slice(name.as_bytes());
            tree.write(&mut bytes)?;
        }
        if bytes.len() as u64 > TREES_MAX {
            // A boot would refuse it.
            return Err(io::Error::other(format!("/data's structure is {} MB, more than a checkpoint holds", bytes.len() >> 20)));
        }
        let sum = checksum(&bytes);
        if st.failed.is_empty() && st.last == Some((sum, bytes.len() as u64)) {
            // As the last: what it names is what that does, and nothing given up since is.
            log.checkpointed(epoch);
            return Ok(Took::Unchanged);
        }
        let pages = (bytes.len() as u64).div_ceil(PAGE).max(1);
        let at = log.take_run(pages);
        let seq = st.seq + 1;
        let header = Header { seq, base: self.base, trees_at: at, trees_len: bytes.len() as u64, trees_sum: sum, taken: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) };
        let written = write_at(log.file(), &bytes, at)
            .and_then(|()| log.file().sync_all())
            .and_then(|()| write_at(log.file(), &header.to_page(), (seq % LOG_HEADER_PAGES) * PAGE))
            .and_then(|()| log.file().sync_all());
        if let Err(e) = written {
            // The last checkpoint stands, its header the other one, unless this one's
            // reached the disk anyway: then this one is the newest, and all it names stays.
            st.failed.push((at, pages));
            return Err(e);
        }
        for (old, old_pages) in st.trees.replace((at, pages)).into_iter().chain(st.failed.drain(..)) {
            log.release_now(old, old_pages);
        }
        log.checkpointed(epoch);
        st.seq = seq;
        st.last = Some((sum, bytes.len() as u64));
        st.complained = false;
        Ok(Took::Written { bytes: bytes.len() as u64 })
    }
}

/// Makes a file's name, made or changed, reach the disk, as far as a sync of its
/// directory does that. Unsupported on Windows, where nothing here can say when it has:
/// a caller that needs to know takes it as not yet.
pub fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        File::open(dir)?.sync_all()
    }
    #[cfg(windows)]
    {
        let _ = path;
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// `sync_dir`, where there is a way to: a log's name that doesn't reach the disk costs
/// only the checkpoints in it.
fn sync_known(path: &Path) -> io::Result<()> {
    match sync_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::Unsupported => Ok(()),
        r => r,
    }
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(unix)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        match std::os::windows::fs::FileExt::seek_read(file, &mut buf[done..], offset + done as u64)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => done += n,
        }
    }
    Ok(())
}

#[cfg(windows)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        match std::os::windows::fs::FileExt::seek_write(file, &buf[done..], offset + done as u64)? {
            0 => return Err(io::ErrorKind::WriteZero.into()),
            n => done += n,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pagecache::PageCache;
    use crate::phys::PhysMem;
    use crate::tmpfs::MemFile;
    use crate::vfs::FileSystem;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("zeroemu-checkpoint-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    type Trees = Vec<(&'static str, Arc<Tmpfs>)>;

    /// A device's two trees, paged through `cache`.
    fn device(phys: &Arc<PhysMem>, cache: &Arc<PageCache>) -> Trees {
        let trees: Trees = vec![("data", Tmpfs::new(phys.clone(), 0o771)), ("metadata", Tmpfs::new(phys.clone(), 0o755))];
        for (_, t) in &trees {
            t.set_pager(cache.clone());
        }
        trees
    }

    fn take(c: &Checkpoints, trees: &Trees, store: &Store) -> Took {
        let log = store.log().unwrap();
        for (_, t) in trees {
            t.write_back().unwrap();
        }
        let epoch = log.begin();
        let mut later = crate::mm::Later::default();
        let captured: Vec<_> = trees.iter().map(|(n, t)| (*n, t.capture(&mut later).unwrap())).collect();
        let offsets: Vec<u64> = later.places.iter().map(|&k| match Store::place(k) {
            Some(Place::Log(off)) => off,
            _ => unreachable!(),
        }).collect();
        log.write_at(&offsets, &|i, to| to.copy_from_slice(&later.bytes[i * PAGE as usize..][..PAGE as usize])).unwrap();
        c.commit(&mut c.lock(), log, epoch, &captured).unwrap()
    }

    /// The device as the next boot finds it, after zeroemu stopped without saving.
    fn reboot(phys: &Arc<PhysMem>, path: &Path) -> (Trees, Arc<PageCache>, Checkpoints) {
        let cache = PageCache::new(phys.clone());
        let trees = device(phys, &cache);
        let found = read(open_log(path, true).unwrap().1.unwrap(), [0; 4], 0, &trees).unwrap().expect("a checkpoint");
        let (c, saved) = Checkpoints::resume(path.to_path_buf(), [0; 4], found, cache.store()).unwrap();
        for ((_, t), mut s) in trees.iter().zip(saved) {
            t.prepare_kept(&mut s, cache.store()).unwrap();
            t.install(s);
        }
        (trees, cache, c)
    }

    fn find(t: &Tmpfs, path: &str) -> Option<Arc<MemFile>> {
        let mut ino = t.root().unwrap();
        for part in path.split('/') {
            ino = t.lookup(ino, part).unwrap()?;
        }
        t.mem_file(ino)
    }

    fn get(t: &Tmpfs, path: &str) -> Option<Vec<u8>> {
        let f = find(t, path)?;
        Some(f.read_at(0, f.size() as usize).unwrap())
    }

    fn put(t: &Tmpfs, path: &str, bytes: &[u8]) {
        let f = find(t, path).unwrap_or_else(|| {
            t.write_file(path, 0o600, "");
            find(t, path).unwrap()
        });
        f.truncate(0).unwrap();
        f.write_at(0, bytes).unwrap();
    }

    fn page(fill: u8) -> Vec<u8> {
        vec![fill; 4096]
    }

    #[test]
    fn a_device_comes_back_as_its_last_checkpoint_had_it() {
        let dir = scratch("back");
        let path = dir.0.join("data.img.log");
        let phys = PhysMem::new(Arc::new(crate::hv::NoHv));
        let cache = PageCache::new(phys.clone());
        let trees = device(&phys, &cache);
        let c = Checkpoints::start(path.clone(), [0; 4], cache.store()).unwrap();
        put(&trees[0].1, "app/a", &[page(1), page(2)].concat());
        put(&trees[0].1, "app/s", b"small");
        put(&trees[1].1, "vold/key", b"meta");
        assert!(matches!(take(&c, &trees, cache.store()), Took::Written { .. }));

        // Changed since, and written out (as the clock would), but in no checkpoint.
        let a = find(&trees[0].1, "app/a").unwrap();
        a.write_at(0, &page(9)).unwrap();
        put(&trees[0].1, "app/b", b"late");
        for (_, t) in &trees {
            t.write_back().unwrap();
        }
        assert!(!a.obj.in_memory_now(4096) || a.read_at(0, 1).unwrap() == [9]);

        let (again, _, _) = reboot(&phys, &path);
        assert_eq!(get(&again[0].1, "app/a").unwrap(), [page(1), page(2)].concat(), "not written over");
        assert_eq!(get(&again[0].1, "app/s").unwrap(), b"small");
        assert_eq!(get(&again[0].1, "app/b"), None);
        assert_eq!(get(&again[1].1, "vold/key").unwrap(), b"meta");
    }

    #[test]
    fn checkpoints_go_on_across_boots_and_a_torn_header_leaves_the_one_before() {
        let dir = scratch("torn");
        let path = dir.0.join("data.img.log");
        let phys = PhysMem::new(Arc::new(crate::hv::NoHv));
        let cache = PageCache::new(phys.clone());
        let trees = device(&phys, &cache);
        let c = Checkpoints::start(path.clone(), [0; 4], cache.store()).unwrap();
        put(&trees[0].1, "f", &page(1));
        take(&c, &trees, cache.store());
        drop((trees, c, cache));

        let (trees, cache, c) = reboot(&phys, &path);
        put(&trees[0].1, "f", &page(2));
        put(&trees[0].1, "g", b"second boot");
        take(&c, &trees, cache.store());
        drop((trees, c, cache));

        let (trees, cache, c) = reboot(&phys, &path);
        assert_eq!(get(&trees[0].1, "f").unwrap(), page(2));
        assert_eq!(get(&trees[0].1, "g").unwrap(), b"second boot");
        put(&trees[0].1, "f", &page(3));
        take(&c, &trees, cache.store());
        drop((trees, c, cache));
        let (trees, _, _) = reboot(&phys, &path);
        assert_eq!(get(&trees[0].1, "f").unwrap(), page(3));
        drop(trees);

        // The third checkpoint's header is in the second page; half of it written.
        let log = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        write_at(&log, &[0xee; 64], PAGE + 40).unwrap();
        drop(log);
        let (trees, _, _) = reboot(&phys, &path);
        assert_eq!(get(&trees[0].1, "f").unwrap(), page(2), "the second checkpoint");
    }

    #[test]
    fn a_log_of_another_image_is_not_read() {
        let dir = scratch("other");
        let path = dir.0.join("data.img.log");
        let phys = PhysMem::new(Arc::new(crate::hv::NoHv));
        let cache = PageCache::new(phys.clone());
        let trees = device(&phys, &cache);
        let c = Checkpoints::start(path.clone(), [1, 2, 3, 4], cache.store()).unwrap();
        put(&trees[0].1, "f", b"x");
        take(&c, &trees, cache.store());
        let fresh = device(&phys, &PageCache::new(phys.clone()));
        assert!(read(open_log(&path, true).unwrap().1.unwrap(), [1, 2, 3, 5], 0, &fresh).unwrap().is_none());
        assert!(read(open_log(&path, true).unwrap().1.unwrap(), [1, 2, 3, 4], 0, &fresh).unwrap().is_some());
        assert_eq!(owner(&dir.0.join("none.log")).unwrap(), Owner::Nobody);
    }

    #[test]
    fn a_file_that_isnt_a_log_of_zeroemus_is_never_written_over() {
        let dir = scratch("foreign");
        let phys = PhysMem::new(Arc::new(crate::hv::NoHv));
        let cache = PageCache::new(phys.clone());
        let other = dir.0.join("other.img");
        std::fs::write(&other, vec![5u8; 3 * PAGE as usize]).unwrap();
        let path = dir.0.join("other.img.log");
        std::fs::copy(&other, &path).unwrap();
        assert_eq!(owner(&path).unwrap(), Owner::Other);
        assert!(Checkpoints::start(path.clone(), [0; 4], cache.store()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), std::fs::read(&other).unwrap(), "untouched");
        #[cfg(unix)]
        {
            let link = dir.0.join("link.log");
            std::os::unix::fs::symlink(&other, &link).unwrap();
            assert_eq!(owner(&link).unwrap(), Owner::Other);
        }
        let empty = dir.0.join("empty.log");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(owner(&empty).unwrap(), Owner::Other, "an empty file says nothing of whose it is");
        assert!(Checkpoints::start(empty.clone(), [0; 4], cache.store()).is_err());

        // One of zeroemu's is started over; only it, and only while it has its name, goes.
        let ours = dir.0.join("ours.log");
        Checkpoints::start(ours.clone(), [0; 4], &PageCache::new(phys.clone()).store()).unwrap();
        assert_eq!(owner(&ours).unwrap(), Owner::Zeroemu);
        let c = Checkpoints::start(ours.clone(), [0; 4], &PageCache::new(phys.clone()).store()).unwrap();
        std::fs::rename(&ours, dir.0.join("moved.log")).unwrap();
        std::fs::write(&ours, b"someone else's").unwrap();
        assert!(c.remove().is_err());
        assert_eq!(std::fs::read(&ours).unwrap(), b"someone else's");
        std::fs::remove_file(&ours).unwrap();
        std::fs::rename(dir.0.join("moved.log"), &ours).unwrap();
        c.remove().unwrap();
        assert_eq!(owner(&ours).unwrap(), Owner::Nobody);
    }

    #[test]
    fn a_bad_log_is_set_aside_without_replacing_anything() {
        let dir = scratch("aside");
        let log = dir.0.join("data.img.log");
        std::fs::write(dir.0.join("data.img.log.bad"), b"kept").unwrap();
        std::fs::write(&log, b"bad log").unwrap();
        let aside = set_aside(&log).unwrap();
        assert_eq!(aside, dir.0.join("data.img.log.bad.1"));
        assert_eq!(std::fs::read(&aside).unwrap(), b"bad log");
        assert_eq!(std::fs::read(dir.0.join("data.img.log.bad")).unwrap(), b"kept");
        assert!(!log.exists());
    }

    #[test]
    fn after_a_failed_checkpoint_the_next_is_written_even_if_it_is_the_same() {
        // The failed one's header may have reached the disk: the next must go over it
        // before anything either names is let go.
        let dir = scratch("failed");
        let path = dir.0.join("data.img.log");
        let phys = PhysMem::new(Arc::new(crate::hv::NoHv));
        let cache = PageCache::new(phys.clone());
        let trees = device(&phys, &cache);
        let c = Checkpoints::start(path.clone(), [0; 4], cache.store()).unwrap();
        put(&trees[0].1, "f", &page(1));
        take(&c, &trees, cache.store());
        let log = cache.store().log().unwrap();
        let failed = log.take_run(1);
        c.lock().failed.push((failed, 1));
        assert!(matches!(take(&c, &trees, cache.store()), Took::Written { .. }));
        assert!(c.lock().failed.is_empty());
        assert!(matches!(take(&c, &trees, cache.store()), Took::Unchanged));
    }

    #[test]
    fn a_damaged_newest_checkpoint_is_not_passed_over_for_an_older_one() {
        // The older one's places may have been used again since the newest was written.
        let dir = scratch("newest");
        let path = dir.0.join("data.img.log");
        let phys = PhysMem::new(Arc::new(crate::hv::NoHv));
        let cache = PageCache::new(phys.clone());
        let trees = device(&phys, &cache);
        let c = Checkpoints::start(path.clone(), [0; 4], cache.store()).unwrap();
        put(&trees[0].1, "f", &page(1));
        take(&c, &trees, cache.store());
        put(&trees[0].1, "f", &page(2));
        take(&c, &trees, cache.store());
        let (at, _) = c.lock().trees.unwrap();
        let log = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        write_at(&log, b"zz", at + 20).unwrap();
        let fresh = device(&phys, &PageCache::new(phys.clone()));
        assert!(read(open_log(&path, true).unwrap().1.unwrap(), [0; 4], 0, &fresh).is_err());
    }

    #[test]
    fn only_what_changed_is_written_and_a_page_a_mapping_may_write_always_is() {
        let dir = scratch("changed");
        let path = dir.0.join("data.img.log");
        let phys = PhysMem::new(Arc::new(crate::hv::NoHv));
        let cache = PageCache::new(phys.clone());
        let trees = device(&phys, &cache);
        let c = Checkpoints::start(path.clone(), [0; 4], cache.store()).unwrap();
        let data = &trees[0].1;
        put(data, "ro", &[page(1), page(2)].concat());
        put(data, "rw", &page(3));
        let log = cache.store().log().unwrap();
        take(&c, &trees, cache.store());
        assert!(matches!(take(&c, &trees, cache.store()), Took::Unchanged));

        let _read_only = find(data, "ro").unwrap().obj.map_frame(0, false).unwrap();
        let frame = find(data, "rw").unwrap().obj.map_frame(0, true).unwrap();
        let before = log.written();
        assert!(matches!(take(&c, &trees, cache.store()), Took::Written { .. }));
        assert_eq!(log.written() - before, 1, "the page that may be written, alone");
        let before = log.written();
        take(&c, &trees, cache.store());
        assert_eq!(log.written() - before, 1, "and again: nothing says whether it was");
        unsafe { phys.host(frame).write_bytes(4, 4096) };
        take(&c, &trees, cache.store());
        let (again, _, _) = reboot(&phys, &path);
        assert_eq!(get(&again[0].1, "rw").unwrap(), page(4));
        assert_eq!(get(&again[0].1, "ro").unwrap(), [page(1), page(2)].concat());
    }

    #[test]
    fn a_damaged_checkpoint_is_an_error_and_a_log_without_one_none() {
        let dir = scratch("damaged");
        let path = dir.0.join("data.img.log");
        let phys = PhysMem::new(Arc::new(crate::hv::NoHv));
        let cache = PageCache::new(phys.clone());
        let trees = device(&phys, &cache);
        let c = Checkpoints::start(path.clone(), [0; 4], cache.store()).unwrap();
        let fresh = device(&phys, &PageCache::new(phys.clone()));
        assert!(read(open_log(&path, true).unwrap().1.unwrap(), [0; 4], 0, &fresh).unwrap().is_none(), "nothing in it yet");
        put(&trees[0].1, "f", b"x");
        take(&c, &trees, cache.store());
        let (at, _) = c.lock().trees.unwrap();
        let log = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        write_at(&log, b"zz", at + 20).unwrap();
        assert!(read(open_log(&path, true).unwrap().1.unwrap(), [0; 4], 0, &fresh).is_err());
        log.set_len(100).unwrap();
        assert!(read(open_log(&path, true).unwrap().1.unwrap(), [0; 4], 0, &fresh).unwrap().is_none());
    }
}
