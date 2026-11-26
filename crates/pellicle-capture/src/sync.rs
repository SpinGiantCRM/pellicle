//! Producer/consumer synchronisation for DMA-BUF frames.
//!
//! Two models, chosen per compositor by the quirk table:
//! - **Implicit**: the producer's fence sits on the DMA-BUF.
//!   [`wait_implicit`] exports it as a sync_file and polls it.
//! - **Explicit** (PipeWire SyncTimeline, PipeWire 1.2+, e.g. KWin): each
//!   buffer carries two DRM syncobj fds and acquire/release points. The
//!   stream waits for the acquire point before handing a frame over and
//!   signals the release point once the consumer is done ([`Syncobjs`]).
//!
//! Only an unprivileged render node is opened: no KMS, no primary node, no
//! capabilities, no image writes.

use anyhow::{Context, Result, ensure};
use std::{
    fs::{File, OpenOptions},
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::fs::{FileTypeExt, OpenOptionsExt},
    },
    path::Path,
    time::{Duration, Instant},
};

/// SPA_META_SyncTimeline (append-only SPA ABI, PipeWire >= 1.2), kept local so
/// builds against older headers still work; negotiation is opt-in.
pub const META_TYPE: u32 = 9;
pub const META_SIZE: usize = 24;
/// SPA_DATA_SyncObj.
pub(crate) const DATA_SYNCOBJ: u32 = 5;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Meta {
    pub flags: u32,
    pub padding: u32,
    pub acquire: u64,
    pub release: u64,
}

impl pipewire::spa::buffer::meta::Metadata for Meta {
    const META_TYPE: u32 = META_TYPE;
}

#[repr(C)]
struct ExportSync {
    flags: u32,
    fd: i32,
}

/// Wait (bounded) for the producer's implicit fence on a DMA-BUF before
/// reading it. Returns how long it waited.
pub fn wait_implicit(fd: BorrowedFd<'_>, timeout: Duration) -> Result<Duration> {
    let mut sync = ExportSync { flags: 1, fd: -1 }; // DMA_BUF_SYNC_READ
    // Linux UAPI _IOWR('b', 2, sizeof(dma_buf_export_sync_file)).
    // SAFETY: live borrowed DMA-BUF fd; writable, correctly sized UAPI struct.
    let result =
        unsafe { libc::ioctl(fd.as_raw_fd(), 0xc008_6202_u64 as libc::c_ulong, &mut sync) };
    ensure!(
        result == 0 && sync.fd >= 0,
        "DMA-BUF producer fence export failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: a successful ioctl returned a fresh, exclusively owned sync_file fd.
    let fence = unsafe { OwnedFd::from_raw_fd(sync.fd) };
    let mut poll = libc::pollfd {
        fd: fence.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let started = Instant::now();
    let budget = timeout.as_millis().min(i32::MAX as u128) as i32;
    loop {
        let left =
            budget.saturating_sub(started.elapsed().as_millis().min(i32::MAX as u128) as i32);
        // SAFETY: one valid pollfd on a valid sync_file fd; bounded timeout.
        let result = unsafe { libc::poll(&mut poll, 1, left.max(0)) };
        if result < 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            && started.elapsed() < timeout
        {
            continue;
        }
        ensure!(
            result > 0
                && poll.revents & libc::POLLIN != 0
                && poll.revents & (libc::POLLERR | libc::POLLNVAL) == 0,
            "DMA-BUF producer fence not ready"
        );
        return Ok(started.elapsed());
    }
}

// Original Linux syncobj UAPI sizes, supported by older and newer kernels.
#[repr(C)]
#[derive(Default)]
struct Handle {
    handle: u32,
    flags: u32,
    fd: i32,
    pad: u32,
}
#[repr(C)]
#[derive(Default)]
struct Destroy {
    handle: u32,
    pad: u32,
}
#[repr(C)]
#[derive(Default)]
struct Wait {
    handles: u64,
    points: u64,
    timeout_ns: i64,
    count: u32,
    flags: u32,
    first: u32,
    pad: u32,
}
#[repr(C)]
#[derive(Default)]
struct Signal {
    handles: u64,
    points: u64,
    count: u32,
    flags: u32,
}

const fn command<T>(number: u32) -> libc::c_ulong {
    ((3_u64 << 30)
        | ((std::mem::size_of::<T>() as u64) << 16)
        | ((b'd' as u64) << 8)
        | number as u64) as libc::c_ulong
}

/// DRM syncobj operations on one render node (the GPU that imports frames).
pub struct Syncobjs {
    file: File,
}

impl Syncobjs {
    /// Open a render node, e.g. `/dev/dri/renderD128`. Anything that is not a
    /// `/dev/dri/renderD*` character device is refused.
    pub fn open(render_node: &Path) -> Result<Self> {
        let path = render_node.canonicalize()?;
        ensure!(
            path.parent() == Some(Path::new("/dev/dri"))
                && path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("renderD")),
            "Refusing a non-render DRM node"
        );
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(&path)?;
        ensure!(
            file.metadata()?.file_type().is_char_device(),
            "Render node is not a character device"
        );
        Ok(Self { file })
    }

    fn import(&self, fd: i32) -> Result<u32> {
        ensure!(fd >= 0, "Invalid syncobj fd");
        let mut arg = Handle {
            fd,
            ..Default::default()
        };
        // SAFETY: the kernel validates the borrowed fd; the initialized,
        // writable UAPI object has the command's exact size; the fd isn't consumed.
        let result =
            unsafe { libc::ioctl(self.file.as_raw_fd(), command::<Handle>(0xc2), &mut arg) };
        ensure!(
            result == 0 && arg.handle != 0,
            "DRM syncobj import failed: {}",
            std::io::Error::last_os_error()
        );
        Ok(arg.handle)
    }

    fn destroy(&self, handle: u32) {
        let mut arg = Destroy { handle, pad: 0 };
        // SAFETY: this handle was imported into this file description only.
        unsafe { libc::ioctl(self.file.as_raw_fd(), command::<Destroy>(0xc0), &mut arg) };
    }

    fn wait(&self, handle: u32, point: u64, timeout: Duration) -> Result<()> {
        let timeout_ns = monotonic_ns()?
            .checked_add(timeout.as_nanos().try_into()?)
            .context("Sync timeout overflow")?;
        let mut arg = Wait {
            handles: (&handle as *const u32) as u64,
            points: (&point as *const u64) as u64,
            timeout_ns,
            count: 1,
            flags: 2, // WAIT_FOR_SUBMIT
            ..Default::default()
        };
        loop {
            // SAFETY: both arrays hold one initialized value and outlive the
            // blocking ioctl; the absolute timeout stays fixed across retries.
            let result =
                unsafe { libc::ioctl(self.file.as_raw_fd(), command::<Wait>(0xca), &mut arg) };
            if result == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error).context("Explicit producer timeline wait failed");
            }
        }
    }

    fn signal(&self, handle: u32, point: u64) -> Result<()> {
        let mut arg = Signal {
            handles: (&handle as *const u32) as u64,
            points: (&point as *const u64) as u64,
            count: 1,
            flags: 0,
        };
        // SAFETY: one live imported handle and point; called only once no GPU
        // work on the buffer remains. Affects only the producer's release timeline.
        let result =
            unsafe { libc::ioctl(self.file.as_raw_fd(), command::<Signal>(0xcd), &mut arg) };
        ensure!(
            result == 0,
            "Explicit release signal failed: {}",
            std::io::Error::last_os_error()
        );
        Ok(())
    }
}

fn monotonic_ns() -> Result<i64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid writable timespec; the monotonic clock is always supported.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
    ensure!(status == 0, "Monotonic clock unavailable");
    time.tv_sec
        .checked_mul(1_000_000_000)
        .and_then(|t| t.checked_add(time.tv_nsec))
        .context("Clock overflow")
}

/// A buffer whose acquire point has been reached; signals the release point
/// when dropped (or explicitly).
pub(crate) struct Lease {
    objs: std::rc::Rc<Syncobjs>,
    acquire: u32,
    release: u32,
    point: u64,
    pub wait: Duration,
    released: bool,
}

impl Lease {
    /// `descriptors`: (data type, fd) of every buffer data block; the image is
    /// block 0, the acquire and release syncobjs blocks 1 and 2.
    pub fn acquire(
        meta: Meta,
        descriptors: &[(u32, i32)],
        objs: &std::rc::Rc<Syncobjs>,
    ) -> Result<Self> {
        validate(meta)?;
        validate_descriptors(descriptors)?;
        let acquire = objs.import(descriptors[1].1)?;
        let release = match objs.import(descriptors[2].1) {
            Ok(handle) => handle,
            Err(error) => {
                objs.destroy(acquire);
                return Err(error);
            }
        };
        let mut lease = Self {
            objs: objs.clone(),
            acquire,
            release,
            point: meta.release,
            wait: Duration::ZERO,
            released: true,
        };
        let started = Instant::now();
        objs.wait(acquire, meta.acquire, Duration::from_secs(2))?;
        lease.wait = started.elapsed();
        lease.released = false;
        Ok(lease)
    }

    pub fn release(mut self) -> Result<()> {
        self.released = true;
        self.objs.signal(self.release, self.point)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Never leave the producer waiting forever: by the time a lease is
        // dropped the consumer has returned, which is its promise that no GPU
        // work on the buffer remains.
        if !self.released {
            let _ = self.objs.signal(self.release, self.point);
        }
        self.objs.destroy(self.acquire);
        if self.release != self.acquire {
            self.objs.destroy(self.release);
        }
    }
}

fn validate(meta: Meta) -> Result<()> {
    ensure!(
        meta.flags == 0 && meta.padding == 0,
        "Unsupported sync timeline flags/layout"
    );
    ensure!(
        meta.acquire > 0 && meta.release > meta.acquire,
        "Unsupported timeline point order"
    );
    Ok(())
}

fn validate_descriptors(data: &[(u32, i32)]) -> Result<()> {
    ensure!(
        data.len() == 3
            && data[0].0 == 3
            && data[1].0 == DATA_SYNCOBJ
            && data[2].0 == DATA_SYNCOBJ
            && data.iter().all(|(_, fd)| *fd >= 0),
        "Expected one DMA-BUF image and two valid syncobj fds"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_spa_and_linux_uapi_layouts() {
        assert_eq!(std::mem::size_of::<Meta>(), META_SIZE);
        assert_eq!(std::mem::size_of::<Handle>(), 16);
        assert_eq!(std::mem::size_of::<Wait>(), 40);
        assert_eq!(std::mem::size_of::<Signal>(), 24);
        assert_eq!(command::<Handle>(0xc2), 0xc010_64c2);
        assert_eq!(command::<Wait>(0xca), 0xc028_64ca);
        assert_eq!(command::<Signal>(0xcd), 0xc018_64cd);
    }

    #[test]
    fn refuses_non_render_nodes() {
        assert!(Syncobjs::open(Path::new("/dev/null")).is_err());
    }

    #[test]
    fn image_and_timeline_descriptors_cannot_be_confused() {
        assert!(validate_descriptors(&[(3, 4), (5, 5), (5, 6)]).is_ok());
        assert!(validate_descriptors(&[(3, 4)]).is_err());
        assert!(validate_descriptors(&[(3, 4), (3, 5), (5, 6)]).is_err());
        assert!(validate_descriptors(&[(3, 4), (5, -1), (5, 6)]).is_err());
        assert!(validate_descriptors(&[(2, 4), (5, 5), (5, 6)]).is_err());
    }

    #[test]
    fn unsupported_flags_and_uninitialized_points_are_rejected() {
        assert!(validate(Meta::default()).is_err());
        let valid = Meta {
            acquire: 1,
            release: 2,
            ..Default::default()
        };
        assert!(validate(valid).is_ok());
        assert!(
            validate(Meta {
                release: 1,
                ..valid
            })
            .is_err()
        );
        assert!(
            validate(Meta {
                acquire: 3,
                ..valid
            })
            .is_err()
        );
        assert!(validate(Meta { flags: 1, ..valid }).is_err());
        assert!(
            validate(Meta {
                padding: 1,
                ..valid
            })
            .is_err()
        );
        assert!(
            validate(Meta {
                release: 0,
                ..valid
            })
            .is_err()
        );
    }
}
