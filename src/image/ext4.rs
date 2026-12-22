//! Read-only ext4 (APEX payloads and older system images): extent trees and
//! indirect block maps, linear and htree directories, fast symlinks, and
//! extended attributes (in-inode and block, as fs/ext4/xattr.c lays them out).

use super::{Dev, invalid, le16, le32};
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

const MAGIC: u16 = 0xef53;
const ROOT_INO: u64 = 2;
const INCOMPAT_FILETYPE: u32 = 0x2;
const INCOMPAT_EXTENTS: u32 = 0x40;
const INCOMPAT_64BIT: u32 = 0x80;
const INCOMPAT_FLEX_BG: u32 = 0x200;
const INCOMPAT_SUPPORTED: u32 = INCOMPAT_FILETYPE | INCOMPAT_EXTENTS | INCOMPAT_64BIT | INCOMPAT_FLEX_BG
    | 0x2000 /* csum_seed */;
const EXTENTS_FL: u32 = 0x80000;
const INLINE_DATA_FL: u32 = 0x1000_0000;
const EXTENT_MAGIC: u16 = 0xf30a;
const XATTR_MAGIC: u32 = 0xea02_0000;
/// Name prefixes by EXT4_XATTR_INDEX_* that Linux exposes.
const XATTR_PREFIXES: [&str; 11] = ["", "user.", "system.posix_acl_access", "system.posix_acl_default", "trusted.", "", "security.", "", "", "", "gnu."];

pub struct Ext4 {
    dev: Dev,
    bs: u64,
    inodes_per_group: u64,
    inode_size: u64,
    desc_size: u64,
    desc_table: u64,
    has_64bit: bool,
    /// Directories and symlinks, which every path lookup reads again. File
    /// contents are the page cache's business.
    meta: Mutex<HashMap<u64, Arc<[u8]>>>,
    /// Files' block maps, as those read recently need them.
    maps: Mutex<HashMap<u64, Arc<[Run]>>>,
}

/// (logical block, physical block, block count), in logical order.
type Run = (u64, u64, u64);

/// Holds this many runs' worth of block maps; they are quick to read back.
const RUNS_KEPT: usize = 1 << 20;

#[derive(Clone, Debug)]
pub struct Inode {
    pub ino: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub nlink: u32,
    pub mtime: u64,
    flags: u32,
    block: [u8; 60],
}

pub struct DirEntry {
    pub name: String,
    pub ino: u64,
    /// EXT4_FT_*: same numbering as EROFS_FT_* (1 file, 2 dir, … 7 symlink).
    pub file_type: u8,
}

impl Ext4 {
    pub fn open(dev: Dev) -> io::Result<Arc<Ext4>> {
        let sb = dev.read_vec(1024, 1024)?;
        if le16(&sb, 56) != MAGIC {
            return Err(invalid("not an ext4 filesystem"));
        }
        let incompat = le32(&sb, 96);
        if incompat & !INCOMPAT_SUPPORTED != 0 {
            return Err(invalid(format!(
                "ext4: unsupported incompat features {:#x}",
                incompat & !INCOMPAT_SUPPORTED
            )));
        }
        // Blocks of up to 32 KiB: a directory entry's length has a form of its own in
        // 64 KiB ones.
        if le32(&sb, 24) > 5 {
            return Err(invalid("ext4: bad superblock"));
        }
        let bs = 1024u64 << le32(&sb, 24);
        let has_64bit = incompat & INCOMPAT_64BIT != 0;
        let inode_size = if le32(&sb, 76) >= 1 { le16(&sb, 88) as u64 } else { 128 };
        let desc_size = if has_64bit { le16(&sb, 254) as u64 } else { 32 };
        // As ext4_inode_info_init and __ext4_fill_super check them.
        if !inode_size.is_power_of_two() || !(128..=bs).contains(&inode_size) || !desc_size.is_power_of_two() || has_64bit && !(64..=1024).contains(&desc_size) {
            return Err(invalid("ext4: bad superblock"));
        }
        // A group's inodes fill a block of its table at least, and fit its bitmap's block.
        if !(bs / inode_size..=bs * 8).contains(&(le32(&sb, 40) as u64)) {
            return Err(invalid("ext4: bad superblock"));
        }
        Ok(Arc::new(Ext4 {
            bs,
            inodes_per_group: le32(&sb, 40) as u64,
            inode_size,
            desc_size,
            // The block after the superblock's (descriptor_loc).
            desc_table: (1024 / bs + 1) * bs,
            has_64bit,
            dev,
            meta: Mutex::default(),
            maps: Mutex::default(),
        }))
    }

    pub fn root_ino(&self) -> u64 {
        ROOT_INO
    }

    /// The first `len` bytes of an on-disk inode.
    fn raw_inode(&self, ino: u64, len: u64) -> io::Result<Vec<u8>> {
        if ino == 0 {
            return Err(invalid("ext4: inode 0"));
        }
        let group = (ino - 1) / self.inodes_per_group;
        let index = (ino - 1) % self.inodes_per_group;
        let desc = self.dev.read_vec(
            self.desc_table + group * self.desc_size,
            self.desc_size as usize,
        )?;
        let mut table = le32(&desc, 8) as u64;
        if self.has_64bit && self.desc_size >= 64 {
            table |= (le32(&desc, 0x28) as u64) << 32;
        }
        let table = table.checked_mul(self.bs).ok_or_else(|| invalid("ext4: bad inode table"))?;
        self.dev.read_vec(table.saturating_add(index * self.inode_size), len as usize)
    }

    pub fn inode(&self, ino: u64) -> io::Result<Inode> {
        let raw = self.raw_inode(ino, 128)?;
        let mut block = [0u8; 60];
        block.copy_from_slice(&raw[40..100]);
        Ok(Inode {
            ino,
            mode: le16(&raw, 0) as u32,
            uid: le16(&raw, 2) as u32 | (le16(&raw, 120) as u32) << 16,
            gid: le16(&raw, 24) as u32 | (le16(&raw, 122) as u32) << 16,
            size: le32(&raw, 4) as u64 | (le32(&raw, 108) as u64) << 32,
            nlink: le16(&raw, 26) as u32,
            mtime: le32(&raw, 16) as u64,
            flags: le32(&raw, 32),
            block,
        })
    }

    /// An inode's extended attributes as (full name, value): those in the
    /// inode body after i_extra_isize, then those in its xattr block.
    pub fn xattrs(&self, ino: u64) -> io::Result<Vec<(String, Vec<u8>)>> {
        let mut out = Vec::new();
        let raw = self.raw_inode(ino, self.inode_size.max(128))?;
        if raw.len() > 132 {
            let start = 128 + le16(&raw, 128) as usize;
            if start + 4 <= raw.len() && le32(&raw, start) == XATTR_MAGIC {
                // In-inode value offsets count from the first entry.
                self.parse_xattrs(&raw[start + 4..], 0, ino, &mut out)?;
            }
        }
        let block = le32(&raw, 104) as u64 | (le16(&raw, 118) as u64) << 32; // i_file_acl
        if block != 0 {
            let b = self.dev.read_vec(block * self.bs, self.bs as usize)?;
            if le32(&b, 0) != XATTR_MAGIC || le32(&b, 8) != 1 {
                return Err(invalid(format!("ext4: bad xattr block (inode {ino})")));
            }
            self.parse_xattrs(&b, 32, ino, &mut out)?;
        }
        Ok(out)
    }

    /// struct ext4_xattr_entry records from `first` up to a zero word;
    /// values sit at offsets into `area`. One in an inode of its own is refused: only an
    /// image with the ea_inode feature has those, which `open` refuses.
    fn parse_xattrs(&self, area: &[u8], first: usize, ino: u64, out: &mut Vec<(String, Vec<u8>)>) -> io::Result<()> {
        let bad = || invalid(format!("ext4: corrupt xattrs (inode {ino})"));
        let mut p = first;
        while p + 4 <= area.len() && le32(area, p) != 0 {
            let e = area.get(p..p + 16).ok_or_else(bad)?;
            let (nlen, index, voff, inum, vsize) = (e[0] as usize, e[1], le16(e, 2) as usize, le32(e, 4) as u64, le32(e, 8) as usize);
            let name = area.get(p + 16..p + 16 + nlen).ok_or_else(bad)?;
            let value = if inum != 0 {
                return Err(bad());
            } else {
                area.get(voff..voff + vsize).ok_or_else(bad)?.to_vec()
            };
            // Namespaces Linux hides (system.data, encryption) are skipped.
            if let Some(prefix) = XATTR_PREFIXES.get(index as usize).filter(|p| !p.is_empty()) {
                out.push((format!("{prefix}{}", String::from_utf8_lossy(name)), value));
            }
            p += (16 + nlen).next_multiple_of(4);
        }
        Ok(())
    }

    /// Whole file contents (holes read as zeros). Only directories and symlinks are kept.
    pub fn read(&self, ino: &Inode) -> io::Result<Arc<[u8]>> {
        let keep = matches!(ino.mode & 0o170000, 0o040000 | 0o120000);
        if keep && let Some(d) = self.meta.lock().unwrap().get(&ino.ino) {
            return Ok(d.clone());
        }
        // No directory is larger than its image, nor a symlink than a block: a damaged size.
        let most = if ino.mode & 0o170000 == 0o120000 { self.bs } else { self.dev.len() };
        if keep && ino.size > most {
            return Err(invalid(format!("ext4: bad size (inode {})", ino.ino)));
        }
        let mut v = vec![0; ino.size as usize];
        let n = self.read_range(ino, 0, &mut v)?;
        v.truncate(n);
        let data: Arc<[u8]> = v.into();
        if keep {
            self.meta.lock().unwrap().insert(ino.ino, data.clone());
        }
        Ok(data)
    }

    /// Bytes of a file from `off`: as many as `buf` holds, unless it ends first.
    pub fn read_range(&self, ino: &Inode, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = ino.size.saturating_sub(off).min(buf.len() as u64) as usize;
        let buf = &mut buf[..n];
        if n == 0 {
            return Ok(0);
        }
        let is_symlink = ino.mode & 0o170000 == 0o120000;
        if is_symlink && ino.size < 60 && ino.flags & EXTENTS_FL == 0 {
            // fast symlink: target stored in i_block
            buf.copy_from_slice(&ino.block[off as usize..off as usize + n]);
            return Ok(n);
        }
        if ino.flags & INLINE_DATA_FL != 0 {
            return Err(invalid(format!(
                "ext4: inline data not supported (inode {})",
                ino.ino
            )));
        }
        buf.fill(0); // holes
        let runs = self.runs_of(ino)?;
        let end = off + n as u64;
        for &(logical, phys, count) in &runs[runs.partition_point(|r| (r.0 + r.2) * self.bs <= off)..] {
            let start = logical * self.bs;
            if start >= end {
                break;
            }
            let (from, to) = (start.max(off), (start + count * self.bs).min(end));
            self.dev.read_exact_at(phys * self.bs + (from - start), &mut buf[(from - off) as usize..(to - off) as usize])?;
        }
        Ok(n)
    }

    /// A file's block map.
    fn runs_of(&self, ino: &Inode) -> io::Result<Arc<[Run]>> {
        if let Some(r) = self.maps.lock().unwrap().get(&ino.ino) {
            return Ok(r.clone());
        }
        let mut runs = Vec::new();
        if ino.flags & EXTENTS_FL != 0 {
            self.extent_runs(&ino.block, &mut runs, None)?;
        } else {
            self.indirect_runs(&ino.block, ino.size.div_ceil(self.bs), &mut runs)?;
        }
        runs.sort_unstable();
        // read_range finds where to start by where runs end, which must be in order too.
        if runs.windows(2).any(|r| r[0].0 + r[0].2 > r[1].0) {
            return Err(invalid(format!("ext4: overlapping extents (inode {})", ino.ino)));
        }
        let runs: Arc<[Run]> = runs.into();
        let mut kept = self.maps.lock().unwrap();
        if kept.values().map(|r| r.len()).sum::<usize>() + runs.len() > RUNS_KEPT {
            kept.clear();
        }
        kept.insert(ino.ino, runs.clone());
        Ok(runs)
    }

    /// Collects (logical block, physical block, block count) from an extent tree node.
    fn extent_runs(
        &self,
        node: &[u8],
        runs: &mut Vec<(u64, u64, u64)>,
        // The depth its parent says it has; the root's own may be up to 5.
        want: Option<u16>,
    ) -> io::Result<()> {
        let entries = le16(node, 2) as usize;
        let depth = le16(node, 6);
        // As __ext4_ext_check: entries that fit the node, each level one less deep.
        if le16(node, 0) != EXTENT_MAGIC || 12 + entries * 12 > node.len() || want.map_or(depth > 5, |d| depth != d) {
            return Err(invalid("ext4: bad extent header"));
        }
        for i in 0..entries {
            let e = &node[12 + i * 12..24 + i * 12];
            if depth == 0 {
                let mut len = le16(e, 4) as u64;
                let uninit = len > 32768;
                if uninit {
                    len -= 32768; // preallocated: reads as zeros
                }
                let phys = (le16(e, 6) as u64) << 32 | le32(e, 8) as u64;
                if !uninit {
                    runs.push((le32(e, 0) as u64, phys, len));
                }
            } else {
                let leaf = (le16(e, 8) as u64) << 32 | le32(e, 4) as u64;
                let child = self.dev.read_vec(leaf * self.bs, self.bs as usize)?;
                self.extent_runs(&child, runs, Some(depth - 1))?;
            }
        }
        Ok(())
    }

    /// Classic block map: 12 direct, then single/double/triple indirect blocks.
    fn indirect_runs(
        &self,
        block: &[u8],
        nblocks: u64,
        runs: &mut Vec<(u64, u64, u64)>,
    ) -> io::Result<()> {
        let mut logical = 0u64;
        for i in 0..12 {
            if logical >= nblocks {
                return Ok(());
            }
            let p = le32(block, i * 4) as u64;
            if p != 0 {
                runs.push((logical, p, 1));
            }
            logical += 1;
        }
        for level in 1..=3 {
            let p = le32(block, (11 + level) * 4) as u64;
            self.indirect_level(p, level, &mut logical, nblocks, runs)?;
        }
        Ok(())
    }

    fn indirect_level(
        &self,
        p: u64,
        level: usize,
        logical: &mut u64,
        nblocks: u64,
        runs: &mut Vec<(u64, u64, u64)>,
    ) -> io::Result<()> {
        let per = self.bs / 4;
        if *logical >= nblocks {
            return Ok(());
        }
        if p == 0 {
            *logical += per.pow(level as u32);
            return Ok(());
        }
        let table = self.dev.read_vec(p * self.bs, self.bs as usize)?;
        for i in 0..per as usize {
            let child = le32(&table, i * 4) as u64;
            if level == 1 {
                if *logical >= nblocks {
                    break;
                }
                if child != 0 {
                    runs.push((*logical, child, 1));
                }
                *logical += 1;
            } else {
                self.indirect_level(child, level - 1, logical, nblocks, runs)?;
            }
        }
        Ok(())
    }

    pub fn readdir(&self, dir: &Inode) -> io::Result<Vec<DirEntry>> {
        let data = self.read(dir)?;
        let mut out = Vec::new();
        let mut p = 0usize;
        while p + 8 <= data.len() {
            let ino = le32(&data, p) as u64;
            let rec_len = le16(&data, p + 4) as usize;
            let name_len = data[p + 6] as usize;
            if rec_len < 8 || p + rec_len > data.len() {
                return Err(invalid(format!(
                    "ext4: corrupt directory (inode {})",
                    dir.ino
                )));
            }
            if ino != 0 && p + 8 + name_len <= data.len() {
                out.push(DirEntry {
                    name: String::from_utf8_lossy(&data[p + 8..p + 8 + name_len]).into_owned(),
                    ino,
                    file_type: data[p + 7],
                });
            }
            p += rec_len;
        }
        Ok(out)
    }

    pub fn lookup(&self, dir: &Inode, name: &str) -> io::Result<Option<u64>> {
        Ok(self
            .readdir(dir)?
            .into_iter()
            .find(|e| e.name == name)
            .map(|e| e.ino))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errno::{ENODATA, EROFS};
    use crate::image::MemDev;
    use crate::vfs::FileSystem;

    fn put(img: &mut [u8], at: usize, b: &[u8]) {
        img[at..at + b.len()].copy_from_slice(b);
    }

    /// struct ext4_xattr_entry with its name, padded to 4 bytes.
    fn entry(index: u8, name: &str, value_offs: u16, inum: u32, size: u32) -> Vec<u8> {
        let mut e = vec![name.len() as u8, index];
        e.extend(value_offs.to_le_bytes());
        e.extend(inum.to_le_bytes());
        e.extend(size.to_le_bytes());
        e.extend([0; 4]); // e_hash
        e.extend(name.as_bytes());
        e.resize(e.len().next_multiple_of(4), 0);
        e
    }

    /// 1 KiB blocks, 256-byte inodes in a table at block 4. Inode 12 has an
    /// in-inode label and an xattr block (block 9); 13 has none; 14 has one whose
    /// value is said to be in inode 15, whose data is block 10.
    fn fixture() -> Arc<Ext4> {
        let mut img = vec![0u8; 12 * 1024];
        let sb = 1024;
        put(&mut img, sb + 20, &1u32.to_le_bytes()); // s_first_data_block
        put(&mut img, sb + 40, &16u32.to_le_bytes()); // s_inodes_per_group
        put(&mut img, sb + 56, &MAGIC.to_le_bytes());
        put(&mut img, sb + 76, &1u32.to_le_bytes()); // s_rev_level
        put(&mut img, sb + 88, &256u16.to_le_bytes()); // s_inode_size
        put(&mut img, 2048 + 8, &4u32.to_le_bytes()); // bg_inode_table
        let inode = |img: &mut Vec<u8>, ino: usize| {
            let at = 4096 + (ino - 1) * 256;
            put(img, at, &0o100644u16.to_le_bytes());
            put(img, at + 26, &1u16.to_le_bytes());
            put(img, at + 128, &32u16.to_le_bytes()); // i_extra_isize
            at
        };
        // Inode 12: in-inode security.selinux (value at the end of the inode), then block 9.
        let at = inode(&mut img, 12);
        put(&mut img, at + 104, &9u32.to_le_bytes()); // i_file_acl
        put(&mut img, at + 160, &XATTR_MAGIC.to_le_bytes());
        put(&mut img, at + 164, &entry(6, "selinux", 68, 0, 24));
        put(&mut img, at + 164 + 68, b"u:object_r:adbd_exec:s0\0");
        let blk = 9 * 1024;
        put(&mut img, blk, &XATTR_MAGIC.to_le_bytes());
        put(&mut img, blk + 4, &1u32.to_le_bytes()); // h_refcount
        put(&mut img, blk + 8, &1u32.to_le_bytes()); // h_blocks
        let e1 = entry(1, "mime_type", 1000, 0, 10);
        put(&mut img, blk + 32, &e1);
        put(&mut img, blk + 32 + e1.len(), &entry(7, "data", 1012, 0, 0)); // system.data: hidden
        put(&mut img, blk + 1000, b"text/plain");
        inode(&mut img, 13);
        // Inode 14: trusted.big names inode 15, a file (block map, one block).
        let at = inode(&mut img, 14);
        put(&mut img, at + 160, &XATTR_MAGIC.to_le_bytes());
        put(&mut img, at + 164, &entry(4, "big", 0, 15, 5));
        let at = inode(&mut img, 15);
        put(&mut img, at + 4, &5u32.to_le_bytes()); // i_size
        put(&mut img, at + 40, &10u32.to_le_bytes()); // i_block[0]
        put(&mut img, 10 * 1024, b"hello");
        Ext4::open(Arc::new(MemDev(img.into()))).unwrap()
    }

    #[test]
    fn xattrs_in_inode_and_block() {
        let fs = fixture();
        let attrs = fs.xattrs(12).unwrap();
        let names: Vec<&str> = attrs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["security.selinux", "user.mime_type"]);
        assert_eq!(fs.getxattr(12, "security.selinux").unwrap(), b"u:object_r:adbd_exec:s0\0");
        assert_eq!(fs.getxattr(12, "user.mime_type").unwrap(), b"text/plain");
        assert_eq!(fs.getxattr(12, "system.data"), Err(ENODATA));
        assert_eq!(fs.listxattr(13).unwrap(), Vec::<String>::new());
        assert!(fs.xattrs(14).is_err(), "a file's contents are no attribute");
        assert_eq!(fs.setxattr(12, "user.x", b"", 0), Err(EROFS));
    }

    #[test]
    fn xattr_value_out_of_bounds_is_corrupt() {
        let fs = fixture();
        let mut img = fs.dev.read_vec(0, fs.dev.len() as usize).unwrap();
        put(&mut img, 4096 + 11 * 256 + 164, &entry(6, "selinux", 200, 0, 24)); // runs past the inode
        let fs = Ext4::open(Arc::new(MemDev(img.into()))).unwrap();
        assert!(fs.xattrs(12).is_err());
    }

    /// Superblocks Linux refuses, or whose layout this reader would misread.
    #[test]
    fn open_refuses_what_it_would_misread() {
        let good = fixture();
        let open = |at: usize, v: &[u8]| {
            let mut img = good.dev.read_vec(0, good.dev.len() as usize).unwrap();
            put(&mut img, 1024 + at, v);
            Ext4::open(Arc::new(MemDev(img.into())))
        };
        assert!(open(96, &0x2000u32.to_le_bytes()).is_ok(), "csum_seed");
        for (what, bit) in [("meta_bg", 0x10u32), ("dirdata", 0x1000), ("needs recovery", 0x4)] {
            assert!(open(96, &bit.to_le_bytes()).is_err(), "{what}");
        }
        assert!(open(24, &6u32.to_le_bytes()).is_err(), "64 KiB blocks");
        for size in [0u16, 64, 200, 2048] {
            assert!(open(88, &size.to_le_bytes()).is_err(), "inodes of {size} bytes in 1 KiB blocks");
        }
        for n in [0u32, 1, 3, 8193] {
            assert!(open(40, &n.to_le_bytes()).is_err(), "{n} inodes a group");
        }
        assert!(open(96, &INCOMPAT_64BIT.to_le_bytes()).is_err(), "64bit, with descriptors of 0 bytes");
    }

    /// A damaged inode is an error, not a panic nor a huge allocation.
    #[test]
    fn damaged_extents_and_sizes_are_errors() {
        let good = fixture();
        let read = |entries: u16, depth: u16, size: u32| {
            let mut img = good.dev.read_vec(0, good.dev.len() as usize).unwrap();
            let at = 4096 + 12 * 256; // inode 13
            put(&mut img, at, &0o040755u16.to_le_bytes());
            put(&mut img, at + 4, &1024u32.to_le_bytes());
            put(&mut img, at + 108, &size.to_le_bytes()); // i_size_high
            put(&mut img, at + 32, &EXTENTS_FL.to_le_bytes());
            put(&mut img, at + 40, &EXTENT_MAGIC.to_le_bytes());
            put(&mut img, at + 42, &entries.to_le_bytes());
            put(&mut img, at + 46, &depth.to_le_bytes());
            // An index entry and an extent both: block 11, whose own header is at depth 1.
            put(&mut img, at + 52, &[0, 0, 0, 0, 11, 0, 0, 0, 0, 0, 0, 0]);
            put(&mut img, 11 * 1024, &EXTENT_MAGIC.to_le_bytes());
            put(&mut img, 11 * 1024 + 2, &1u16.to_le_bytes());
            put(&mut img, 11 * 1024 + 6, &1u16.to_le_bytes());
            put(&mut img, 11 * 1024 + 16, &11u32.to_le_bytes()); // itself
            let fs = Ext4::open(Arc::new(MemDev(img.into()))).unwrap();
            fs.read(&fs.inode(13).unwrap()).map(|d| d.len())
        };
        assert_eq!(read(0, 0, 0).unwrap(), 1024, "no extents: a hole");
        assert!(read(5, 0, 0).is_err(), "more entries than i_block holds");
        assert!(read(1, 1, 0).is_err(), "a child no less deep than its parent");
        assert!(read(0, 6, 0).is_err(), "deeper than ext4 goes");
        assert!(read(0, 0, 0xffff).is_err(), "larger than the image");
    }

    /// A file may be larger than its image (it has holes), but a symlink no longer than a
    /// block.
    #[test]
    fn sparse_files_read_and_long_symlinks_dont() {
        let good = fixture();
        let mut img = good.dev.read_vec(0, good.dev.len() as usize).unwrap();
        put(&mut img, 4096 + 12 * 256 + 4, &(1u32 << 20).to_le_bytes()); // inode 13, no blocks
        put(&mut img, 4096 + 13 * 256, &0o120777u16.to_le_bytes()); // inode 14, within the image
        put(&mut img, 4096 + 13 * 256 + 4, &1025u32.to_le_bytes());
        let fs = Ext4::open(Arc::new(MemDev(img.into()))).unwrap();
        let data = fs.read(&fs.inode(13).unwrap()).unwrap();
        assert!(data.len() == 1 << 20 && data.iter().all(|&b| b == 0));
        assert!(fs.read(&fs.inode(14).unwrap()).is_err());
    }

    /// Extents that overlap are an error, not a panic: a read past the end of a short one
    /// inside two longer ones started at the first of them.
    #[test]
    fn overlapping_extents_are_an_error() {
        let good = fixture();
        let read = |extents: &[(u32, u16)]| {
            let mut img = good.dev.read_vec(0, good.dev.len() as usize).unwrap();
            let at = 4096 + 12 * 256; // inode 13
            put(&mut img, at + 4, &(8 * 1024u32).to_le_bytes());
            put(&mut img, at + 32, &EXTENTS_FL.to_le_bytes());
            put(&mut img, at + 40, &EXTENT_MAGIC.to_le_bytes());
            put(&mut img, at + 42, &(extents.len() as u16).to_le_bytes());
            for (i, (logical, len)) in extents.iter().enumerate() {
                put(&mut img, at + 52 + i * 12, &logical.to_le_bytes());
                put(&mut img, at + 56 + i * 12, &len.to_le_bytes());
            }
            let fs = Ext4::open(Arc::new(MemDev(img.into()))).unwrap();
            fs.read_range(&fs.inode(13).unwrap(), 5 * 1024, &mut [0; 1024])
        };
        assert_eq!(read(&[(0, 2), (2, 1), (3, 5)]).unwrap(), 1024);
        assert!(read(&[(0, 8), (1, 7), (2, 1)]).is_err());
    }

    /// APEX payloads in the SDK image are ext4; their labels come from the build.
    #[test]
    fn sdk_image_apex_labels() {
        let Some(vfs) = crate::image::sdk_image() else { return eprintln!("skip: no Android SDK image") };
        for (path, label) in [
            ("/apex/com.android.adbd/bin/adbd", "u:object_r:adbd_exec:s0"),
            ("/apex/com.android.runtime/bin/linker64", "u:object_r:system_linker_exec:s0"),
            ("/apex/com.android.adbd", "u:object_r:system_file:s0"),
        ] {
            let node = vfs.resolve("/", path, false).unwrap();
            assert_eq!(vfs.fs_type(&node), "ext4");
            let v = vfs.getxattr(&node, "security.selinux").unwrap();
            assert_eq!(String::from_utf8_lossy(&v).trim_end_matches('\0'), label, "{path}");
            assert_eq!(vfs.setxattr(&node, "security.selinux", b"u:object_r:x:s0", 0), Err(EROFS));
        }
    }
}
