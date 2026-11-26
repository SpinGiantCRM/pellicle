//! Wire protocol between Clipfall's Vulkan capture layer (inside a game) and
//! the recorder (inside the daemon), over a `SOCK_SEQPACKET` Unix socket.
//!
//! Every message is one packet: a little-endian `u32` tag, then fixed fields
//! in little-endian order (no struct layouts, so 32- and 64-bit sides agree).
//! File descriptors travel alongside as `SCM_RIGHTS`.
//!
//! ```text
//! layer                                   recorder
//!   Hello ───────────────────────────────►
//!         ◄─────────────────────────────── Config | Reject
//!   Swapchain (+ one memory fd per image) ►
//!   Frame (+ sync fd, optional) ─────────►
//!         ◄─────────────────────────────── Release (image free again)
//!   Retire (swapchain gone) ─────────────►
//! ```
//!
//! The layer side never blocks and never raises SIGPIPE: see [`send`].

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;

pub mod anticheat;
pub mod policy;

pub const VERSION: u32 = 3;
/// Most images per swapchain the layer exports.
pub const MAX_IMAGES: usize = 4;
pub const MAX_MODIFIERS: usize = 32;
const MAX_FDS: usize = 8;
const MAX_PACKET: usize = 512;

/// How the layer shares images.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryKind {
    /// DMA-BUF with an explicit DRM format modifier (AMD, Intel: EGL import).
    DmaBuf = 0,
    /// Opaque Vulkan memory, optimal tiling (NVIDIA: CUDA external memory).
    Opaque = 1,
}

impl MemoryKind {
    fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::DmaBuf),
            1 => Some(Self::Opaque),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub version: u32,
    pub pid: u32,
    /// The game's GPU, from `VK_EXT_physical_device_drm` (render node numbers).
    pub render_major: u32,
    pub render_minor: u32,
    /// Steam's id for the game when Steam launched it (`SteamAppId`, else
    /// `SteamGameId` for non-Steam shortcuts), 0 otherwise.
    pub steam_app_id: u64,
    pub exe: String,
    /// `FLATPAK_ID` when the game runs in a Flatpak sandbox, else empty.
    pub flatpak_id: String,
    /// The player forced capture for this launch (`CLIPFALL_CAPTURE=1`).
    pub forced: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub version: u32,
    /// Frames per second the recorder keeps; the layer copies no faster.
    pub fps: u32,
    pub kind: MemoryKind,
    /// DMA-BUF modifiers the recorder imports for XRGB8888 (DmaBuf only).
    pub modifiers: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaneLayout {
    pub offset: u32,
    pub stride: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Swapchain {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    /// DRM fourcc of the exported images (XRGB8888 for now).
    pub fourcc: u32,
    pub kind: MemoryKind,
    pub modifier: u64,
    /// Allocation size of each image's memory (needed for Opaque).
    pub size: u64,
    pub images: u32,
    /// Plane layout, the same for every image (DmaBuf only).
    pub planes: Vec<PlaneLayout>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    Hello(Hello),
    Config(Config),
    Reject {
        reason: String,
    },
    Swapchain(Swapchain),
    /// An image is ready; `present_ns` is CLOCK_MONOTONIC at present. When
    /// `sync` is set, a sync-file fd accompanies it: wait for it before reading.
    Frame {
        swapchain: u64,
        index: u32,
        present_ns: u64,
        sync: bool,
    },
    Release {
        swapchain: u64,
        index: u32,
    },
    Retire {
        swapchain: u64,
    },
}

// ------------------------------------------------------------------ encoding

struct W(Vec<u8>);

impl W {
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn str(&mut self, s: &str) -> &mut Self {
        let b = &s.as_bytes()[..s.len().min(255)];
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
        self
    }
}

struct R<'a>(&'a [u8]);

impl R<'_> {
    fn u32(&mut self) -> Option<u32> {
        let (a, b) = self.0.split_at_checked(4)?;
        self.0 = b;
        Some(u32::from_le_bytes(a.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        let (a, b) = self.0.split_at_checked(8)?;
        self.0 = b;
        Some(u64::from_le_bytes(a.try_into().ok()?))
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(String::from_utf8_lossy(a).into_owned())
    }
}

impl Msg {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = W(Vec::with_capacity(64));
        match self {
            Msg::Hello(h) => {
                w.u32(1)
                    .u32(h.version)
                    .u32(h.pid)
                    .u32(h.render_major)
                    .u32(h.render_minor)
                    .u64(h.steam_app_id)
                    .str(&h.exe)
                    .str(&h.flatpak_id)
                    .u32(h.forced as u32);
            }
            Msg::Config(c) => {
                w.u32(2).u32(c.version).u32(c.fps).u32(c.kind as u32);
                let n = c.modifiers.len().min(MAX_MODIFIERS);
                w.u32(n as u32);
                for m in &c.modifiers[..n] {
                    w.u64(*m);
                }
            }
            Msg::Reject { reason } => {
                w.u32(3).str(reason);
            }
            Msg::Swapchain(s) => {
                w.u32(4)
                    .u64(s.id)
                    .u32(s.width)
                    .u32(s.height)
                    .u32(s.fourcc)
                    .u32(s.kind as u32)
                    .u64(s.modifier)
                    .u64(s.size)
                    .u32(s.images);
                let n = s.planes.len().min(4);
                w.u32(n as u32);
                for p in &s.planes[..n] {
                    w.u32(p.offset).u32(p.stride);
                }
            }
            Msg::Frame {
                swapchain,
                index,
                present_ns,
                sync,
            } => {
                w.u32(5)
                    .u64(*swapchain)
                    .u32(*index)
                    .u64(*present_ns)
                    .u32(*sync as u32);
            }
            Msg::Release { swapchain, index } => {
                w.u32(6).u64(*swapchain).u32(*index);
            }
            Msg::Retire { swapchain } => {
                w.u32(7).u64(*swapchain);
            }
        }
        w.0
    }

    pub fn decode(b: &[u8]) -> Option<Msg> {
        let mut r = R(b);
        Some(match r.u32()? {
            1 => Msg::Hello(Hello {
                version: r.u32()?,
                pid: r.u32()?,
                render_major: r.u32()?,
                render_minor: r.u32()?,
                steam_app_id: r.u64()?,
                exe: r.str()?,
                flatpak_id: r.str()?,
                forced: r.u32()? != 0,
            }),
            2 => {
                let version = r.u32()?;
                let fps = r.u32()?;
                let kind = MemoryKind::from_u32(r.u32()?)?;
                let n = (r.u32()? as usize).min(MAX_MODIFIERS);
                let modifiers = (0..n).map(|_| r.u64()).collect::<Option<_>>()?;
                Msg::Config(Config {
                    version,
                    fps,
                    kind,
                    modifiers,
                })
            }
            3 => Msg::Reject { reason: r.str()? },
            4 => {
                let id = r.u64()?;
                let width = r.u32()?;
                let height = r.u32()?;
                let fourcc = r.u32()?;
                let kind = MemoryKind::from_u32(r.u32()?)?;
                let modifier = r.u64()?;
                let size = r.u64()?;
                let images = r.u32()?.min(MAX_IMAGES as u32);
                let n = r.u32()?.min(4);
                let planes = (0..n)
                    .map(|_| {
                        Some(PlaneLayout {
                            offset: r.u32()?,
                            stride: r.u32()?,
                        })
                    })
                    .collect::<Option<_>>()?;
                Msg::Swapchain(Swapchain {
                    id,
                    width,
                    height,
                    fourcc,
                    kind,
                    modifier,
                    size,
                    images,
                    planes,
                })
            }
            5 => Msg::Frame {
                swapchain: r.u64()?,
                index: r.u32()?,
                present_ns: r.u64()?,
                sync: r.u32()? != 0,
            },
            6 => Msg::Release {
                swapchain: r.u64()?,
                index: r.u32()?,
            },
            7 => Msg::Retire {
                swapchain: r.u64()?,
            },
            _ => return None,
        })
    }
}

// ------------------------------------------------------------------ transport

/// The socket the recorder listens on: `$CLIPFALL_RUNTIME_DIR/game.sock`
/// (default `$XDG_RUNTIME_DIR/clipfall-app/game.sock`, as the daemon's paths).
/// Inside a Flatpak, the one Clipfall puts in the app's data folder
/// (`$XDG_DATA_HOME/clipfall-app/game.sock`), so the sandbox isn't widened.
pub fn socket_path() -> Option<PathBuf> {
    if std::env::var_os("FLATPAK_ID").is_some() {
        return std::env::var_os("XDG_DATA_HOME")
            .map(|d| PathBuf::from(d).join("clipfall-app/game.sock"));
    }
    let dir = std::env::var_os("CLIPFALL_RUNTIME_DIR")
        .or_else(|| std::env::var_os("MOMENT_RUNTIME_DIR"))
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("clipfall-app"))
        })?;
    Some(dir.join("game.sock"))
}

/// A second socket in Clipfall's data folder, for games in Steam's container
/// (pressure-vessel), which shares the home folder but not
/// `$XDG_RUNTIME_DIR/clipfall-app`. Only for the user's own instance: none
/// inside a Flatpak or when `CLIPFALL_*_DIR` names a test instance's
/// folders, so a test recorder never takes the user's games.
pub fn shared_socket_path() -> Option<PathBuf> {
    if [
        "FLATPAK_ID",
        "CLIPFALL_RUNTIME_DIR",
        "CLIPFALL_DATA_DIR",
        "CLIPFALL_CONFIG_DIR",
        "MOMENT_RUNTIME_DIR",
    ]
    .iter()
    .any(|k| std::env::var_os(k).is_some())
    {
        return None;
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(data.join("clipfall-app/game.sock"))
}

/// Where a game tries to connect, in order.
pub fn socket_paths() -> Vec<PathBuf> {
    socket_path()
        .into_iter()
        .chain(shared_socket_path())
        .collect()
}

fn sockaddr(path: &std::path::Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    a.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let b = path.as_os_str().as_encoded_bytes();
    if b.len() >= a.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket path too long",
        ));
    }
    for (d, s) in a.sun_path.iter_mut().zip(b) {
        *d = *s as libc::c_char;
    }
    let len = std::mem::size_of::<libc::sa_family_t>() + b.len() + 1;
    Ok((a, len as libc::socklen_t))
}

fn seqpacket(nonblocking: bool) -> io::Result<OwnedFd> {
    let flags = libc::SOCK_SEQPACKET
        | libc::SOCK_CLOEXEC
        | if nonblocking { libc::SOCK_NONBLOCK } else { 0 };
    let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Listen at `path` (replacing a stale socket). Owner-only permissions.
pub fn listen(path: &std::path::Path) -> io::Result<OwnedFd> {
    let _ = std::fs::remove_file(path);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let fd = seqpacket(false)?;
    let (a, len) = sockaddr(path)?;
    unsafe {
        if libc::bind(fd.as_raw_fd(), &a as *const _ as *const libc::sockaddr, len) != 0 {
            return Err(io::Error::last_os_error());
        }
        libc::chmod(
            std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
                .unwrap_or_default()
                .as_ptr(),
            0o600,
        );
        if libc::listen(fd.as_raw_fd(), 4) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(fd)
}

pub fn accept(listener: RawFd) -> io::Result<OwnedFd> {
    let fd = unsafe {
        libc::accept4(
            listener,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            libc::SOCK_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Connect without blocking (the layer). Fails at once if nobody listens.
pub fn connect(path: &std::path::Path) -> io::Result<OwnedFd> {
    let fd = seqpacket(true)?;
    let (a, len) = sockaddr(path)?;
    let r = unsafe { libc::connect(fd.as_raw_fd(), &a as *const _ as *const libc::sockaddr, len) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

/// Send one message with fds. Never blocks and never raises SIGPIPE: a full
/// or closed socket returns an error (the layer then drops the frame).
pub fn send(sock: RawFd, msg: &Msg, fds: &[RawFd]) -> io::Result<()> {
    let data = msg.encode();
    let mut iov = libc::iovec {
        iov_base: data.as_ptr() as *mut _,
        iov_len: data.len(),
    };
    let fds = &fds[..fds.len().min(MAX_FDS)];
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(fds) as u32) } as usize;
    let mut cbuf = vec![0u8; space.max(1)];
    let mut mh: libc::msghdr = unsafe { std::mem::zeroed() };
    mh.msg_iov = &mut iov;
    mh.msg_iovlen = 1;
    if !fds.is_empty() {
        mh.msg_control = cbuf.as_mut_ptr() as *mut _;
        mh.msg_controllen = space as _;
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&mh);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr(),
                libc::CMSG_DATA(c) as *mut RawFd,
                fds.len(),
            );
        }
    }
    let r = unsafe { libc::sendmsg(sock, &mh, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Receive one message and its fds. `Ok(None)` means the peer closed;
/// `WouldBlock` comes back as an error on a non-blocking socket.
pub fn recv(sock: RawFd) -> io::Result<Option<(Msg, Vec<OwnedFd>)>> {
    let mut data = [0u8; MAX_PACKET];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr() as *mut _,
        iov_len: data.len(),
    };
    let space =
        unsafe { libc::CMSG_SPACE((MAX_FDS * std::mem::size_of::<RawFd>()) as u32) } as usize;
    let mut cbuf = vec![0u8; space];
    let mut mh: libc::msghdr = unsafe { std::mem::zeroed() };
    mh.msg_iov = &mut iov;
    mh.msg_iovlen = 1;
    mh.msg_control = cbuf.as_mut_ptr() as *mut _;
    mh.msg_controllen = space as _;
    let n = unsafe { libc::recvmsg(sock, &mut mh, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut fds = Vec::new();
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&mh);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let bytes = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let p = libc::CMSG_DATA(c) as *const RawFd;
                for i in 0..bytes / std::mem::size_of::<RawFd>() {
                    fds.push(OwnedFd::from_raw_fd(*p.add(i)));
                }
            }
            c = libc::CMSG_NXTHDR(&mh, c);
        }
    }
    if n == 0 {
        return Ok(None);
    }
    match Msg::decode(&data[..n as usize]) {
        Some(m) => Ok(Some((m, fds))),
        None => Err(io::Error::new(io::ErrorKind::InvalidData, "bad message")),
    }
}

/// CLOCK_MONOTONIC now, in nanoseconds (the frame clock on both sides).
pub fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip() {
        let msgs = [
            Msg::Hello(Hello {
                version: VERSION,
                pid: 42,
                render_major: 226,
                render_minor: 128,
                steam_app_id: 230410,
                exe: "Warframe.x64.exe".into(),
                flatpak_id: String::new(),
                forced: false,
            }),
            Msg::Config(Config {
                version: VERSION,
                fps: 60,
                kind: MemoryKind::DmaBuf,
                modifiers: vec![0, 0x0200_0000_0056_bb03],
            }),
            Msg::Reject {
                reason: "other GPU".into(),
            },
            Msg::Swapchain(Swapchain {
                id: 7,
                width: 3840,
                height: 2160,
                fourcc: 0x3432_5258,
                kind: MemoryKind::Opaque,
                modifier: 0x00ff_ffff_ffff_ffff,
                size: 33_554_432,
                images: 3,
                planes: vec![PlaneLayout {
                    offset: 0,
                    stride: 15360,
                }],
            }),
            Msg::Frame {
                swapchain: 7,
                index: 2,
                present_ns: 123_456_789_000,
                sync: true,
            },
            Msg::Release {
                swapchain: 7,
                index: 2,
            },
            Msg::Retire { swapchain: 7 },
        ];
        for m in msgs {
            assert_eq!(Msg::decode(&m.encode()), Some(m.clone()), "{m:?}");
        }
        assert_eq!(Msg::decode(&[9, 0, 0, 0]), None);
        assert_eq!(Msg::decode(&[5, 0]), None);
    }

    #[test]
    fn fds_travel_and_dead_peers_dont_signal() {
        let dir = std::env::temp_dir().join(format!("clipfall-gamecap-{}", std::process::id()));
        let path = dir.join("game.sock");
        let l = listen(&path).unwrap();
        let c = connect(&path).unwrap();
        let s = accept(l.as_raw_fd()).unwrap();
        let (r, w) = {
            let mut p = [0; 2];
            assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
            (p[0], p[1])
        };
        send(c.as_raw_fd(), &Msg::Retire { swapchain: 1 }, &[r, w]).unwrap();
        let (m, fds) = recv(s.as_raw_fd()).unwrap().unwrap();
        assert_eq!(m, Msg::Retire { swapchain: 1 });
        assert_eq!(fds.len(), 2);
        unsafe {
            libc::close(r);
            libc::close(w);
        }
        // The recorder goes away: sending must fail, not kill us with SIGPIPE.
        drop(s);
        drop(l);
        assert!(send(c.as_raw_fd(), &Msg::Retire { swapchain: 1 }, &[]).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
