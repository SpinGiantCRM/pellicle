//! The replay buffer's overflow on disk: past the "Buffer memory limit",
//! the oldest whole GOPs move from RAM into append-only segment files in
//! this instance's own folder (`<cache>/spill/<pid>/`), and are read back
//! only when a save reaches them.
//!
//! A segment file deletes itself when the last packet in it is dropped (each
//! packet holds a reference to its segment), so trimming the buffer frees
//! disk the same way it frees RAM, and a save that's still reading keeps the
//! file it reads (Linux keeps an unlinked file while it's open).

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ring::Packet;

/// Segments are closed for writing at this size.
const SEGMENT_BYTES: u64 = 256 << 20;

/// Unique segment names within the process (a restart's new ring writes
/// beside a carried-over one).
static NEXT_SEGMENT: AtomicU64 = AtomicU64::new(0);

/// One segment file; deleted when the last reference goes.
#[derive(Debug)]
struct Segment {
    file: File,
    path: PathBuf,
}

impl Drop for Segment {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Where a spilled packet's data is.
#[derive(Clone, Debug)]
pub struct DiskRef {
    seg: Arc<Segment>,
    off: u64,
    len: u32,
}

impl DiskRef {
    /// Read the packet's data into `buf`.
    pub fn read(&self, buf: &mut Vec<u8>) -> std::io::Result<()> {
        buf.resize(self.len as usize, 0);
        self.seg.file.read_exact_at(buf, self.off)
    }

    /// Bytes of data.
    pub fn size(&self) -> usize {
        self.len as usize
    }
}

/// The spilled part of the buffer: the oldest packets, in the order they
/// were spilled (whole GOPs, each sorted by time).
pub struct Spill {
    dir: PathBuf,
    /// The segment being appended to, and its length.
    current: Option<(Arc<Segment>, u64)>,
    pub packets: VecDeque<Packet>,
    bytes: u64,
}

impl Spill {
    pub fn new(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            current: None,
            packets: VecDeque::new(),
            bytes: 0,
        })
    }

    /// Bytes of packet data on disk (still referenced).
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    /// Append `p`'s data to the current segment and keep `p` with a
    /// reference to it instead of its data.
    pub fn push(&mut self, mut p: Packet) -> std::io::Result<()> {
        if self
            .current
            .as_ref()
            .is_none_or(|(_, len)| *len >= SEGMENT_BYTES)
        {
            let n = NEXT_SEGMENT.fetch_add(1, Ordering::Relaxed);
            let path = self.dir.join(format!("segment-{n}.bin"));
            let file = File::options()
                .create_new(true)
                .read(true)
                .append(true)
                .open(&path)?;
            self.current = Some((Arc::new(Segment { file, path }), 0));
        }
        let (seg, len) = self.current.as_mut().expect("segment");
        (&seg.file).write_all(&p.data)?;
        let r = DiskRef {
            seg: seg.clone(),
            off: *len,
            len: p.data.len() as u32,
        };
        *len += p.data.len() as u64;
        self.bytes += p.data.len() as u64;
        p.data = Arc::from(&[][..]);
        p.disk = Some(r);
        self.packets.push_back(p);
        Ok(())
    }

    /// Drop the oldest packet.
    pub fn pop(&mut self) -> Option<Packet> {
        let p = self.packets.pop_front()?;
        self.bytes -= p.disk.as_ref().map_or(0, |d| d.size() as u64);
        Some(p)
    }

    /// Drop everything (the segments go once nothing reads them).
    pub fn clear(&mut self) {
        self.packets.clear();
        self.current = None;
        self.bytes = 0;
    }
}

/// This instance's spill folder under `parent` (`<parent>/<pid>`), after
/// removing folders left by instances that are no longer running. Only
/// numeric folders are touched, and never the current process's.
pub fn prepare(parent: &Path) -> std::io::Result<PathBuf> {
    let me = std::process::id();
    if let Ok(entries) = std::fs::read_dir(parent) {
        for e in entries.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            if pid != me && !Path::new(&format!("/proc/{pid}")).exists() {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    let dir = parent.join(me.to_string());
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// The default "Buffer memory limit": the smaller of 1.5 GB and a tenth of
/// the machine's memory.
pub fn default_limit() -> u64 {
    let total = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| {
            m.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|kb| kb.parse::<u64>().ok())
        })
        .map(|kb| kb * 1024)
        .unwrap_or(16 << 30);
    (1536u64 << 20).min(total / 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(t: i64, bytes: &[u8]) -> Packet {
        Packet {
            stream: 0,
            pts_us: t,
            key: true,
            data: Arc::from(bytes),
            disk: None,
        }
    }

    #[test]
    fn packets_round_trip_and_segments_delete_themselves() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Spill::new(dir.path()).unwrap();
        s.push(pkt(0, b"hello")).unwrap();
        s.push(pkt(1, b"world!")).unwrap();
        assert_eq!(s.bytes(), 11);
        let mut buf = Vec::new();
        s.packets[1].disk.as_ref().unwrap().read(&mut buf).unwrap();
        assert_eq!(buf, b"world!");
        assert!(s.packets[0].data.is_empty());
        // A save holding a packet keeps its segment readable after the drop.
        let held = s.packets[0].clone();
        s.clear();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        held.disk.as_ref().unwrap().read(&mut buf).unwrap();
        assert_eq!(buf, b"hello");
        drop(held);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn stale_instance_folders_go_live_ones_stay() {
        let dir = tempfile::tempdir().unwrap();
        let dead = dir.path().join("999999999");
        let alive = dir
            .path()
            .join(std::os::unix::process::parent_id().to_string());
        let other = dir.path().join("notes");
        for d in [&dead, &alive, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mine = prepare(dir.path()).unwrap();
        assert!(mine.ends_with(std::process::id().to_string()) && mine.is_dir());
        assert!(!dead.exists() && alive.exists() && other.exists());
    }

    #[test]
    fn the_default_limit_is_at_most_one_and_a_half_gigabytes() {
        let l = default_limit();
        assert!(l > 0 && l <= 1536 << 20);
    }
}
