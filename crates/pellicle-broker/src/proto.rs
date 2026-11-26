//! The broker's wire protocol, over a `SOCK_SEQPACKET` Unix socket.
//!
//! Every message is one packet: a little-endian `u32` tag, then fields in
//! little-endian order (strings and lists carry a `u32` length). DMA-BUF fds
//! travel as `SCM_RIGHTS` with [`Msg::Buffer`], once per buffer of the
//! compositor's pool; frames then refer to a buffer by slot.
//!
//! ```text
//! client                                   broker
//!   Hello ────────────────────────────────►
//!         ◄──────────────────────────────── Welcome | Reject
//!         ◄──────────────────────────────── Format
//!         ◄──────────────────────────────── Buffer (+ one fd per plane), once per slot
//!         ◄──────────────────────────────── Frame
//!   Release (slot done) ──────────────────►
//!   Pull (latest-on-request clients) ─────►
//!         ◄──────────────────────────────── Invalidate | Forget | Ended
//! ```
//!
//! Compatibility: the major `VERSION` must match. New message tags may be
//! added; a receiver ignores tags it doesn't know.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};

pub const VERSION: u32 = 1;
pub const MAX_FDS: usize = 4;
pub const MAX_PACKET: usize = 4096;
pub const MAX_MODIFIERS: usize = 64;

/// Which frames a client wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Demand {
    /// Every frame (dropped for this client while it still holds two).
    Every,
    /// At most this many a second.
    MaxRate(u32),
    /// One frame per [`Msg::Pull`], the newest available.
    LatestOnRequest,
}

/// Cursor in the frames (a sharing key: different modes can't share).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cursor {
    Hidden,
    Embedded,
    Metadata,
}

/// What a client asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub version: u32,
    /// A name for the user (consent prompt, status).
    pub app: String,
    pub demand: Demand,
    pub cursor: Cursor,
    /// Connector name the client must get (e.g. `DP-1`), or empty for any.
    pub output: String,
    /// Highest rate the client could use; the broker asks the compositor
    /// for the highest any client wants.
    pub max_fps: u32,
    /// The broker may show the portal's picker if it has no permission yet.
    pub allow_picker: bool,
    /// Ask the user if this app isn't approved yet (false: just say no).
    pub ask: bool,
    /// Only ask whether this app could share now (Welcome or Reject, then
    /// the broker hangs up; nothing is started).
    pub probe: bool,
    /// DRM fourccs with the modifiers the client can import.
    pub formats: Vec<(u32, Vec<u64>)>,
}

/// The stream's format, as negotiated with the compositor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Format {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub max_framerate: (u32, u32),
    pub premultiplied: bool,
    /// transfer, primaries, range, matrix (SPA values, 0 = unspecified).
    pub colour: [u32; 4],
    /// The quirk table says colours are verified for this compositor.
    pub colour_verified: bool,
    pub sdr_under_hdr: bool,
    /// Connector name of the shared monitor, when known.
    pub output: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaneLayout {
    pub offset: u32,
    pub stride: i32,
    pub size: u32,
}

/// Why a client should forget what it had.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Format = 1,
    Discont = 2,
    Corrupt = 3,
    Paused = 4,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    Hello(Hello),
    Pull,
    Release {
        slot: u32,
        seq: u64,
    },
    Status,
    Welcome {
        version: u32,
        sharing: bool,
    },
    Reject {
        reason: String,
    },
    Format(Format),
    Buffer {
        slot: u32,
        dev: u64,
        ino: u64,
        planes: Vec<PlaneLayout>,
    },
    Frame {
        slot: u32,
        seq: u64,
        pts_ns: i64,
        discont: bool,
    },
    Invalidate(Why),
    /// The compositor took the buffer in this slot back; drop its imports.
    Forget {
        slot: u32,
    },
    Ended {
        reason: String,
    },
    StatusReply {
        text: String,
    },
}

/// A message that doesn't parse (truncated or malformed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadMessage;

impl std::fmt::Display for BadMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("malformed broker message")
    }
}

impl std::error::Error for BadMessage {}

const HELLO: u32 = 1;
const PULL: u32 = 2;
const RELEASE: u32 = 3;
const STATUS: u32 = 4;
const WELCOME: u32 = 10;
const REJECT: u32 = 11;
const FORMAT: u32 = 12;
const BUFFER: u32 = 13;
const FRAME: u32 = 14;
const INVALIDATE: u32 = 15;
const FORGET: u32 = 16;
const ENDED: u32 = 17;
const STATUS_REPLY: u32 = 18;

struct W(Vec<u8>);
impl W {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        let b = &s.as_bytes()[..s.len().min(1024)];
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
    }
}

struct R<'a>(&'a [u8]);
impl R<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }
    fn i32(&mut self) -> Option<i32> {
        self.take(4)
            .map(|b| i32::from_le_bytes(b.try_into().unwrap()))
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    }
    fn i64(&mut self) -> Option<i64> {
        self.take(8)
            .map(|b| i64::from_le_bytes(b.try_into().unwrap()))
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        if n > 1024 {
            return None;
        }
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
}

impl Msg {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = W(Vec::with_capacity(64));
        match self {
            Msg::Hello(h) => {
                w.u32(HELLO);
                w.u32(h.version);
                w.str(&h.app);
                let (kind, hz) = match h.demand {
                    Demand::Every => (0, 0),
                    Demand::MaxRate(hz) => (1, hz),
                    Demand::LatestOnRequest => (2, 0),
                };
                w.u8(kind);
                w.u32(hz);
                w.u8(match h.cursor {
                    Cursor::Hidden => 0,
                    Cursor::Embedded => 1,
                    Cursor::Metadata => 2,
                });
                w.str(&h.output);
                w.u32(h.max_fps);
                w.u8(h.allow_picker as u8);
                w.u8(h.ask as u8);
                w.u8(h.probe as u8);
                w.u32(h.formats.len().min(8) as u32);
                for (fourcc, mods) in h.formats.iter().take(8) {
                    w.u32(*fourcc);
                    w.u32(mods.len().min(MAX_MODIFIERS) as u32);
                    for m in mods.iter().take(MAX_MODIFIERS) {
                        w.u64(*m);
                    }
                }
            }
            Msg::Pull => w.u32(PULL),
            Msg::Release { slot, seq } => {
                w.u32(RELEASE);
                w.u32(*slot);
                w.u64(*seq);
            }
            Msg::Status => w.u32(STATUS),
            Msg::Welcome { version, sharing } => {
                w.u32(WELCOME);
                w.u32(*version);
                w.u8(*sharing as u8);
            }
            Msg::Reject { reason } => {
                w.u32(REJECT);
                w.str(reason);
            }
            Msg::Format(f) => {
                w.u32(FORMAT);
                w.u32(f.width);
                w.u32(f.height);
                w.u32(f.fourcc);
                w.u64(f.modifier);
                w.u32(f.max_framerate.0);
                w.u32(f.max_framerate.1);
                w.u8(f.premultiplied as u8);
                for c in f.colour {
                    w.u32(c);
                }
                w.u8(f.colour_verified as u8);
                w.u8(f.sdr_under_hdr as u8);
                w.str(&f.output);
            }
            Msg::Buffer {
                slot,
                dev,
                ino,
                planes,
            } => {
                w.u32(BUFFER);
                w.u32(*slot);
                w.u64(*dev);
                w.u64(*ino);
                w.u32(planes.len().min(MAX_FDS) as u32);
                for p in planes.iter().take(MAX_FDS) {
                    w.u32(p.offset);
                    w.i32(p.stride);
                    w.u32(p.size);
                }
            }
            Msg::Frame {
                slot,
                seq,
                pts_ns,
                discont,
            } => {
                w.u32(FRAME);
                w.u32(*slot);
                w.u64(*seq);
                w.i64(*pts_ns);
                w.u8(*discont as u8);
            }
            Msg::Invalidate(why) => {
                w.u32(INVALIDATE);
                w.u8(*why as u8);
            }
            Msg::Forget { slot } => {
                w.u32(FORGET);
                w.u32(*slot);
            }
            Msg::Ended { reason } => {
                w.u32(ENDED);
                w.str(reason);
            }
            Msg::StatusReply { text } => {
                w.u32(STATUS_REPLY);
                w.str(text);
            }
        }
        w.0
    }

    /// `Ok(None)`: a tag this version doesn't know (ignore it).
    pub fn decode(data: &[u8]) -> Result<Option<Msg>, BadMessage> {
        let mut r = R(data);
        let tag = r.u32().ok_or(BadMessage)?;
        if !(HELLO..=STATUS).contains(&tag) && !(WELCOME..=STATUS_REPLY).contains(&tag) {
            return Ok(None);
        }
        let msg = (|| {
            Some(match tag {
                HELLO => {
                    let version = r.u32()?;
                    let app = r.str()?;
                    let kind = r.u8()?;
                    let hz = r.u32()?;
                    let demand = match kind {
                        0 => Demand::Every,
                        1 => Demand::MaxRate(hz.max(1)),
                        2 => Demand::LatestOnRequest,
                        _ => return None,
                    };
                    let cursor = match r.u8()? {
                        0 => Cursor::Hidden,
                        1 => Cursor::Embedded,
                        2 => Cursor::Metadata,
                        _ => return None,
                    };
                    let output = r.str()?;
                    let max_fps = r.u32()?;
                    let allow_picker = r.u8()? != 0;
                    let ask = r.u8()? != 0;
                    let probe = r.u8()? != 0;
                    let n = r.u32()? as usize;
                    if n > 8 {
                        return None;
                    }
                    let mut formats = Vec::with_capacity(n);
                    for _ in 0..n {
                        let fourcc = r.u32()?;
                        let m = r.u32()? as usize;
                        if m > MAX_MODIFIERS {
                            return None;
                        }
                        let mods = (0..m).map(|_| r.u64()).collect::<Option<Vec<_>>>()?;
                        formats.push((fourcc, mods));
                    }
                    Msg::Hello(Hello {
                        version,
                        app,
                        demand,
                        cursor,
                        output,
                        max_fps,
                        allow_picker,
                        ask,
                        probe,
                        formats,
                    })
                }
                PULL => Msg::Pull,
                RELEASE => Msg::Release {
                    slot: r.u32()?,
                    seq: r.u64()?,
                },
                STATUS => Msg::Status,
                WELCOME => Msg::Welcome {
                    version: r.u32()?,
                    sharing: r.u8()? != 0,
                },
                REJECT => Msg::Reject { reason: r.str()? },
                FORMAT => {
                    let width = r.u32()?;
                    let height = r.u32()?;
                    let fourcc = r.u32()?;
                    let modifier = r.u64()?;
                    let max_framerate = (r.u32()?, r.u32()?);
                    let premultiplied = r.u8()? != 0;
                    let colour = [r.u32()?, r.u32()?, r.u32()?, r.u32()?];
                    let colour_verified = r.u8()? != 0;
                    let sdr_under_hdr = r.u8()? != 0;
                    let output = r.str()?;
                    Msg::Format(Format {
                        width,
                        height,
                        fourcc,
                        modifier,
                        max_framerate,
                        premultiplied,
                        colour,
                        colour_verified,
                        sdr_under_hdr,
                        output,
                    })
                }
                BUFFER => {
                    let slot = r.u32()?;
                    let dev = r.u64()?;
                    let ino = r.u64()?;
                    let n = r.u32()? as usize;
                    if n == 0 || n > MAX_FDS {
                        return None;
                    }
                    let planes = (0..n)
                        .map(|_| {
                            Some(PlaneLayout {
                                offset: r.u32()?,
                                stride: r.i32()?,
                                size: r.u32()?,
                            })
                        })
                        .collect::<Option<Vec<_>>>()?;
                    Msg::Buffer {
                        slot,
                        dev,
                        ino,
                        planes,
                    }
                }
                FRAME => Msg::Frame {
                    slot: r.u32()?,
                    seq: r.u64()?,
                    pts_ns: r.i64()?,
                    discont: r.u8()? != 0,
                },
                INVALIDATE => Msg::Invalidate(match r.u8()? {
                    1 => Why::Format,
                    2 => Why::Discont,
                    3 => Why::Corrupt,
                    4 => Why::Paused,
                    _ => return None,
                }),
                FORGET => Msg::Forget { slot: r.u32()? },
                ENDED => Msg::Ended { reason: r.str()? },
                STATUS_REPLY => Msg::StatusReply { text: r.str()? },
                _ => return None,
            })
        })();
        msg.map(Some).ok_or(BadMessage)
    }
}

/// `$XDG_RUNTIME_DIR/pellicle/broker.sock`.
pub fn socket_path() -> Option<PathBuf> {
    std::env::var_os("PELLICLE_BROKER_SOCKET")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_RUNTIME_DIR")
                .map(|d| PathBuf::from(d).join("pellicle").join("broker.sock"))
        })
}

fn sockaddr(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let bytes = path.as_os_str().as_encoded_bytes();
    // SAFETY: sockaddr_un is plain old data; all-zero is a valid value.
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= a.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket path too long",
        ));
    }
    a.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, s) in a.sun_path.iter_mut().zip(bytes) {
        *d = *s as libc::c_char;
    }
    let len = std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1;
    Ok((a, len as libc::socklen_t))
}

fn seqpacket(nonblocking: bool) -> io::Result<OwnedFd> {
    let mut ty = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    if nonblocking {
        ty |= libc::SOCK_NONBLOCK;
    }
    // SAFETY: plain socket(2) call.
    let fd = unsafe { libc::socket(libc::AF_UNIX, ty, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh fd we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Bind and listen (the directory is created 0700, the socket is 0600).
pub fn listen(path: &Path) -> io::Result<OwnedFd> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let _ = std::fs::remove_file(path);
    let fd = seqpacket(true)?;
    let (a, len) = sockaddr(path)?;
    // SAFETY: valid socket and address of the given length.
    if unsafe { libc::bind(fd.as_raw_fd(), &a as *const _ as *const libc::sockaddr, len) } != 0 {
        return Err(io::Error::last_os_error());
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    // SAFETY: bound socket.
    if unsafe { libc::listen(fd.as_raw_fd(), 16) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

pub fn accept(listener: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: plain accept4(2); null address arguments are allowed.
    let fd = unsafe {
        libc::accept4(
            listener,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh fd we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Connect (blocking socket).
pub fn connect(path: &Path) -> io::Result<OwnedFd> {
    let fd = seqpacket(false)?;
    let (a, len) = sockaddr(path)?;
    // SAFETY: valid socket and address of the given length.
    if unsafe { libc::connect(fd.as_raw_fd(), &a as *const _ as *const libc::sockaddr, len) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

/// The peer's pid and uid.
pub fn peer(sock: RawFd) -> io::Result<(i32, u32)> {
    // SAFETY: ucred is plain old data.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: valid socket, output buffer of the stated size.
    let r = unsafe {
        libc::getsockopt(
            sock,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((cred.pid, cred.uid))
}

/// Send one message, never blocking and never raising SIGPIPE.
pub fn send(sock: RawFd, msg: &Msg, fds: &[RawFd]) -> io::Result<()> {
    let data = msg.encode();
    let mut iov = libc::iovec {
        iov_base: data.as_ptr() as *mut _,
        iov_len: data.len(),
    };
    let fds = &fds[..fds.len().min(MAX_FDS)];
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(fds) as u32) } as usize;
    let mut cbuf = vec![0u8; space.max(1)];
    // SAFETY: msghdr is plain old data; all-zero is valid.
    let mut mh: libc::msghdr = unsafe { std::mem::zeroed() };
    mh.msg_iov = &mut iov;
    mh.msg_iovlen = 1;
    if !fds.is_empty() {
        mh.msg_control = cbuf.as_mut_ptr() as *mut _;
        mh.msg_controllen = space as _;
        // SAFETY: the control buffer has room for one header with `fds`.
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
    // SAFETY: valid socket and a fully initialised msghdr.
    let r = unsafe { libc::sendmsg(sock, &mh, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// What [`recv`] got.
pub enum Received {
    Msg(Msg, Vec<OwnedFd>),
    /// A message of a newer protocol revision; skip it.
    Unknown,
    /// The peer closed the connection.
    Closed,
}

/// Receive one message (blocking or not, as the socket is set up).
pub fn recv(sock: RawFd) -> io::Result<Received> {
    let mut data = [0u8; MAX_PACKET];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr() as *mut _,
        iov_len: data.len(),
    };
    // SAFETY: pure size computation.
    let space =
        unsafe { libc::CMSG_SPACE((MAX_FDS * std::mem::size_of::<RawFd>()) as u32) } as usize;
    let mut cbuf = vec![0u8; space];
    // SAFETY: msghdr is plain old data; all-zero is valid.
    let mut mh: libc::msghdr = unsafe { std::mem::zeroed() };
    mh.msg_iov = &mut iov;
    mh.msg_iovlen = 1;
    mh.msg_control = cbuf.as_mut_ptr() as *mut _;
    mh.msg_controllen = space as _;
    // SAFETY: valid socket and buffers described by the msghdr.
    let n = unsafe { libc::recvmsg(sock, &mut mh, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut fds = Vec::new();
    // SAFETY: walking the control messages the kernel wrote; SCM_RIGHTS
    // payloads are fds now owned by this process.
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
        return Ok(Received::Closed);
    }
    match Msg::decode(&data[..n as usize]) {
        Ok(Some(m)) => Ok(Received::Msg(m, fds)),
        Ok(None) => Ok(Received::Unknown),
        Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(m: Msg) {
        assert_eq!(Msg::decode(&m.encode()), Ok(Some(m.clone())), "{m:?}");
    }

    #[test]
    fn messages_round_trip() {
        round(Msg::Hello(Hello {
            version: VERSION,
            app: "nanoleaf".into(),
            demand: Demand::LatestOnRequest,
            cursor: Cursor::Hidden,
            output: "DP-1".into(),
            max_fps: 60,
            allow_picker: false,
            ask: true,
            probe: false,
            formats: vec![(0x3432_5241, vec![0, 0x0300_0000_0060_6014])],
        }));
        round(Msg::Hello(Hello {
            version: VERSION,
            app: "clipfall".into(),
            demand: Demand::MaxRate(60),
            cursor: Cursor::Embedded,
            output: String::new(),
            max_fps: 60,
            allow_picker: true,
            ask: false,
            probe: true,
            formats: vec![],
        }));
        round(Msg::Pull);
        round(Msg::Release { slot: 3, seq: 99 });
        round(Msg::Status);
        round(Msg::Welcome {
            version: 1,
            sharing: true,
        });
        round(Msg::Reject {
            reason: "no".into(),
        });
        round(Msg::Format(Format {
            width: 3840,
            height: 2160,
            fourcc: 0x3432_5241,
            modifier: 0x0300_0000_0060_6014,
            max_framerate: (120, 1),
            premultiplied: false,
            colour: [0, 1, 2, 3],
            colour_verified: true,
            sdr_under_hdr: true,
            output: "DP-1".into(),
        }));
        round(Msg::Buffer {
            slot: 1,
            dev: 5,
            ino: 6,
            planes: vec![PlaneLayout {
                offset: 0,
                stride: 15360,
                size: 33_177_600,
            }],
        });
        round(Msg::Frame {
            slot: 1,
            seq: 7,
            pts_ns: 123,
            discont: true,
        });
        round(Msg::Invalidate(Why::Discont));
        round(Msg::Forget { slot: 2 });
        round(Msg::Ended {
            reason: "bye".into(),
        });
        round(Msg::StatusReply { text: "x".into() });
    }

    #[test]
    fn unknown_tags_are_skipped_and_truncation_rejected() {
        assert_eq!(Msg::decode(&999u32.to_le_bytes()), Ok(None));
        let full = Msg::Release { slot: 1, seq: 2 }.encode();
        assert_eq!(Msg::decode(&full[..full.len() - 1]), Err(BadMessage));
        assert_eq!(Msg::decode(&[]), Err(BadMessage));
    }

    #[test]
    fn fds_travel_with_messages() {
        let mut pair = [0; 2];
        // SAFETY: socketpair(2) into a two-element array.
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                    0,
                    pair.as_mut_ptr(),
                )
            },
            0
        );
        // SAFETY: fresh fds we own.
        let (a, b) = unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };
        let file = std::fs::File::open("/dev/null").unwrap();
        let msg = Msg::Buffer {
            slot: 0,
            dev: 1,
            ino: 2,
            planes: vec![PlaneLayout {
                offset: 0,
                stride: 4,
                size: 4,
            }],
        };
        send(a.as_raw_fd(), &msg, &[file.as_raw_fd()]).unwrap();
        match recv(b.as_raw_fd()).unwrap() {
            Received::Msg(m, fds) => {
                assert_eq!(m, msg);
                assert_eq!(fds.len(), 1);
            }
            _ => panic!("no message"),
        }
        drop(a);
        assert!(matches!(recv(b.as_raw_fd()).unwrap(), Received::Closed));
    }
}
