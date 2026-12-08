//! Receive a shared stream from the broker.
//!
//! Frames arrive as the same [`stream::Frame`] type an app's own stream
//! produces, so one [`stream::Sink`] works with both; see
//! [`crate::open`] for "shared if a broker runs, else my own stream".

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use pellicle_capture::stream::{self, BufferId, FormatInfo, Invalidate, PixelFormat, Plane};

use crate::proto::{self, Cursor, Demand, Hello, Msg, Received, Why};

/// What to ask the broker for.
#[derive(Clone, Debug)]
pub struct Request {
    /// Shown to the user when the broker asks for approval.
    pub app: String,
    pub demand: Demand,
    pub cursor: Cursor,
    /// Connector name to require (e.g. `DP-1`), or empty for any single
    /// monitor.
    pub output: String,
    /// Highest rate this app can use.
    pub max_fps: u32,
    /// Let the broker show the portal picker if it has no permission yet.
    pub allow_picker: bool,
    /// Formats and modifiers this app can import.
    pub formats: Vec<(PixelFormat, Vec<u64>)>,
}

/// Why no shared stream was set up.
#[derive(Debug)]
pub enum ConnectError {
    /// No broker is running (or its socket can't be reached).
    NoBroker(std::io::Error),
    /// The broker said no, and why (not approved, other monitor, cursor...).
    Rejected(String),
    /// Still waiting for the user to approve this app.
    Pending,
    Protocol(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::NoBroker(e) => write!(f, "no pellicle broker: {e}"),
            ConnectError::Rejected(r) => write!(f, "the pellicle broker declined: {r}"),
            ConnectError::Pending => write!(f, "waiting for the user to approve this app"),
            ConnectError::Protocol(r) => write!(f, "pellicle broker protocol error: {r}"),
        }
    }
}

impl std::error::Error for ConnectError {}

/// An approved connection, before frames flow.
pub struct Connection {
    fd: OwnedFd,
    /// Other apps were already sharing the stream.
    pub sharing: bool,
    pending: Vec<(Msg, Vec<OwnedFd>)>,
    /// How long [`run`] waits for the broker before calling `keep_going`
    /// again: one frame at the app's `max_fps` (at most 100 ms), as an own
    /// stream does, so pulls and the app's own timers keep its pace.
    tick: Duration,
}

/// Connect and wait for approval, up to `wait`. With `ask`, an app the user
/// hasn't approved yet gets a prompt (whose answer is remembered even if this
/// call has given up waiting); without, it is turned away at once.
pub fn connect(request: &Request, ask: bool, wait: Duration) -> Result<Connection, ConnectError> {
    hello(request, ask, false, wait)
}

/// Whether this app could share right now (approved, and compatible with a
/// running stream), without starting anything or prompting.
pub fn could_share(request: &Request, wait: Duration) -> bool {
    hello(request, false, true, wait).is_ok()
}

fn hello(
    request: &Request,
    ask: bool,
    probe: bool,
    wait: Duration,
) -> Result<Connection, ConnectError> {
    let path = proto::socket_path().ok_or_else(|| {
        ConnectError::NoBroker(std::io::Error::other("XDG_RUNTIME_DIR is not set"))
    })?;
    let fd = proto::connect(&path).map_err(ConnectError::NoBroker)?;
    let hello = Msg::Hello(Hello {
        version: proto::VERSION,
        app: request.app.clone(),
        demand: request.demand,
        cursor: request.cursor,
        output: request.output.clone(),
        max_fps: request.max_fps,
        allow_picker: request.allow_picker,
        ask,
        probe,
        formats: request
            .formats
            .iter()
            .map(|(f, m)| (f.fourcc(), m.clone()))
            .collect(),
    });
    proto::send(fd.as_raw_fd(), &hello, &[]).map_err(ConnectError::NoBroker)?;
    let deadline = Instant::now() + wait;
    let mut pending = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ConnectError::Pending);
        }
        if !readable(&fd, left) {
            continue;
        }
        match proto::recv(fd.as_raw_fd()) {
            Ok(Received::Msg(Msg::Welcome { version, sharing }, _)) => {
                if version != proto::VERSION {
                    return Err(ConnectError::Protocol(format!(
                        "broker speaks protocol {version}, this app {}",
                        proto::VERSION
                    )));
                }
                return Ok(Connection {
                    fd,
                    sharing,
                    pending,
                    tick: tick(request.max_fps),
                });
            }
            Ok(Received::Msg(Msg::Reject { reason }, _))
            | Ok(Received::Msg(Msg::Ended { reason }, _)) => {
                return Err(ConnectError::Rejected(reason));
            }
            Ok(Received::Msg(m, fds)) => pending.push((m, fds)),
            Ok(Received::Unknown) => {}
            Ok(Received::Closed) => {
                return Err(ConnectError::Protocol("the broker hung up".into()));
            }
            Err(e) => return Err(ConnectError::Protocol(e.to_string())),
        }
    }
}

/// One frame at `max_fps`, at most 100 ms (the same pace as
/// [`pellicle_capture::stream::run`]).
fn tick(max_fps: u32) -> Duration {
    Duration::from_secs_f64(1.0 / max_fps.max(1) as f64).min(Duration::from_millis(100))
}

fn readable(fd: &OwnedFd, timeout: Duration) -> bool {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd; bounded timeout.
    let r = unsafe { libc::poll(&mut p, 1, timeout.as_millis().min(i32::MAX as u128) as i32) };
    r > 0
}

/// Lets `keep_going` ask for the next frame (latest-on-request demand).
#[derive(Default)]
pub struct Control {
    pull: bool,
}

impl Control {
    /// Ask for the newest frame (for [`Demand::LatestOnRequest`]).
    pub fn pull(&mut self) {
        self.pull = true;
    }

    pub(crate) fn take_pull(&mut self) -> bool {
        std::mem::take(&mut self.pull)
    }
}

struct Slot {
    id: BufferId,
    fds: Vec<OwnedFd>,
    planes: Vec<proto::PlaneLayout>,
}

fn pixel_format(fourcc: u32) -> Option<PixelFormat> {
    [
        PixelFormat::Bgra,
        PixelFormat::Bgrx,
        PixelFormat::Rgba,
        PixelFormat::Rgbx,
    ]
    .into_iter()
    .find(|f| f.fourcc() == fourcc)
}

/// Feed the shared stream to `sink` until `keep_going` returns false or the
/// broker ends the stream. The sink always comes back, with `Err` saying why
/// the stream ended early (so the app can carry on with its own stream).
/// Each frame is released back to the broker as soon as
/// [`stream::Sink::frame`] returns.
pub fn run<S: stream::Sink>(
    connection: Connection,
    mut sink: S,
    keep_going: impl FnMut(&mut S, &mut Control) -> bool,
) -> (S, Result<()>) {
    let result = feed(connection, &mut sink, keep_going);
    (sink, result)
}

fn feed<S: stream::Sink>(
    connection: Connection,
    sink: &mut S,
    mut keep_going: impl FnMut(&mut S, &mut Control) -> bool,
) -> Result<()> {
    let Connection {
        fd, pending, tick, ..
    } = connection;
    let mut info: Option<FormatInfo> = None;
    let mut slots: HashMap<u32, Slot> = HashMap::new();
    let no_hold = std::cell::Cell::new(false);
    let mut control = Control::default();
    let mut queue = pending;
    loop {
        if queue.is_empty() && readable(&fd, tick) {
            loop {
                match proto::recv(fd.as_raw_fd()) {
                    Ok(Received::Msg(m, fds)) => queue.push((m, fds)),
                    Ok(Received::Unknown) => {}
                    Ok(Received::Closed) => bail!("the broker hung up"),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e.into()),
                }
                if !readable(&fd, Duration::ZERO) {
                    break;
                }
            }
        }
        for (msg, fds) in queue.drain(..) {
            match msg {
                Msg::Format(f) => {
                    slots.clear();
                    info = pixel_format(f.fourcc).map(|format| FormatInfo {
                        width: f.width,
                        height: f.height,
                        format,
                        modifier: Some(f.modifier),
                        max_framerate: f.max_framerate,
                        premultiplied: f.premultiplied,
                        transfer_function: f.colour[0],
                        color_primaries: f.colour[1],
                        color_range: f.colour[2],
                        color_matrix: f.colour[3],
                    });
                    sink.format(info.as_ref());
                }
                Msg::Buffer {
                    slot,
                    dev,
                    ino,
                    planes,
                } if fds.len() == planes.len() => {
                    slots.insert(
                        slot,
                        Slot {
                            id: BufferId { dev, ino },
                            fds,
                            planes,
                        },
                    );
                }
                Msg::Forget { slot } => {
                    slots.remove(&slot);
                }
                Msg::Invalidate(why) => sink.invalidate(match why {
                    Why::Format => Invalidate::Format,
                    Why::Discont => Invalidate::Discont,
                    Why::Corrupt => Invalidate::Corrupt,
                    Why::Paused => Invalidate::Paused,
                }),
                Msg::Frame {
                    slot,
                    seq,
                    pts_ns,
                    discont,
                } => {
                    if discont {
                        sink.invalidate(Invalidate::Discont);
                    }
                    let result = match (&info, slots.get(&slot)) {
                        (Some(info), Some(s)) => {
                            let planes = s
                                .fds
                                .iter()
                                .zip(&s.planes)
                                .map(|(fd, p)| Plane {
                                    fd: fd.as_fd(),
                                    offset: p.offset,
                                    stride: p.stride,
                                    size: p.size,
                                })
                                .collect();
                            let frame = stream::Frame::external(
                                info,
                                planes,
                                (pts_ns > 0).then_some(pts_ns),
                                Some(seq),
                                Some(s.id),
                                stream::SyncKind::None,
                                Duration::ZERO,
                                Instant::now(),
                                &no_hold,
                            );
                            sink.frame(&frame)
                        }
                        _ => Ok(()),
                    };
                    let _ = proto::send(fd.as_raw_fd(), &Msg::Release { slot, seq }, &[]);
                    result?;
                }
                Msg::Ended { reason } | Msg::Reject { reason } => bail!("{reason}"),
                _ => {}
            }
        }
        if !keep_going(sink, &mut control) {
            return Ok(());
        }
        if control.take_pull() {
            let _ = proto::send(fd.as_raw_fd(), &Msg::Pull, &[]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_one_frame_at_most_100_ms() {
        assert_eq!(tick(50), Duration::from_millis(20));
        assert_eq!(tick(1), Duration::from_millis(100));
        assert_eq!(tick(0), Duration::from_millis(100));
        assert_eq!(tick(1000), Duration::from_millis(1));
    }
}
