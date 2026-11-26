//! The broker: one compositor stream, shared with every approved client.
//!
//! - The broker is the only consumer of the compositor's PipeWire node. It
//!   opens the portal session when the first client arrives and closes it
//!   when the last one leaves, so with no clients there is no stream at all
//!   (and compositors that stop direct scanout for streams get it back).
//! - Each frame goes to the clients whose demand wants it. The buffer is
//!   held until every recipient releases it, at most [`MAX_HELD`] at a time,
//!   so the compositor always has buffers to render into.
//! - A slow client never delays the others: a client still holding two
//!   frames misses the next ones, and a hold past [`HOLD_TIMEOUT`] is taken
//!   back (three strikes and the client is disconnected).
//! - Frames, corrupt/discontinuity notices and format changes reach every
//!   client; a buffer the compositor reclaims is announced with `Forget`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use pellicle_capture::stream::{self, BufferId, HoldId, Invalidate, PixelFormat};
use pellicle_capture::{portal, quirks, tokens::TokenStore};

use crate::consent::{self, AllowList, Identity};
use crate::proto::{self, Cursor, Demand, Hello, Msg, Received, Why};

/// Buffers held for clients at once (the compositor's pool is small: xdph
/// allocates 4 by default).
pub const MAX_HELD: usize = 2;
/// Longest a client may keep a frame.
pub const HOLD_TIMEOUT: Duration = Duration::from_millis(250);
/// Frames a client may hold at once before it misses frames.
const MAX_OUTSTANDING: usize = 2;
/// Most compositor buffers whose fds the broker keeps (pools are 2-32).
const MAX_SLOTS: usize = 32;
const STRIKES: u32 = 3;
const CONSENT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
enum Phase {
    /// Connected, no Hello yet.
    New,
    /// Waiting for the user's answer.
    Asking,
    /// Approved and receiving frames.
    Active,
}

struct Client {
    fd: OwnedFd,
    pid: i32,
    who: Option<Identity>,
    hello: Option<Hello>,
    phase: Phase,
    /// Slots whose fds this client already has.
    has_slots: HashSet<u32>,
    outstanding: usize,
    last_sent: Option<Instant>,
    want_pull: bool,
    strikes: u32,
    frames: u64,
    missed: u64,
    close: bool,
}

struct Slot {
    id: BufferId,
    fds: Vec<OwnedFd>,
    planes: Vec<proto::PlaneLayout>,
}

struct Pending {
    slot: u32,
    seq: u64,
    since: Instant,
    refs: BTreeSet<u64>,
}

/// What the stream was opened for (clients must match it to share).
#[derive(Clone, Debug)]
struct Key {
    cursor: Cursor,
}

pub struct Broker {
    listener: OwnedFd,
    epoll: OwnedFd,
    wake_read: OwnedFd,
    wake_write: OwnedFd,
    clients: BTreeMap<u64, Client>,
    next_client: u64,
    allow: AllowList,
    consent_tx: mpsc::Sender<(u64, Identity, Result<bool, String>)>,
    consent_rx: mpsc::Receiver<(u64, Identity, Result<bool, String>)>,
    /// Identities with a prompt on screen (one prompt per app at a time).
    asking: HashSet<Identity>,
    tokens: TokenStore,
    // While streaming:
    key: Option<Key>,
    quirks: quirks::Quirks,
    output: String,
    format: Option<proto::Format>,
    slots: BTreeMap<u32, Slot>,
    next_slot: u32,
    pending: BTreeMap<HoldId, Pending>,
    releases: Vec<HoldId>,
    seq: u64,
    dropped_no_hold: u64,
    /// Reused per frame (no allocation on the frame path).
    recipients: Vec<u64>,
}

/// epoll tokens: client ids count up from 1; these two are reserved.
const LISTENER: u64 = u64::MAX;
const WAKE: u64 = u64::MAX - 1;

fn epoll_add(epoll: RawFd, fd: RawFd, token: u64) {
    let mut ev = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: token,
    };
    // SAFETY: valid epoll fd and event struct; failures are harmless (the
    // fd then only gets serviced on the next tick).
    unsafe { libc::epoll_ctl(epoll, libc::EPOLL_CTL_ADD, fd, &mut ev) };
}

fn epoll_del(epoll: RawFd, fd: RawFd) {
    // SAFETY: valid epoll fd; a null event is allowed for EPOLL_CTL_DEL.
    unsafe { libc::epoll_ctl(epoll, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut()) };
}

fn fourcc_of(f: PixelFormat) -> u32 {
    f.fourcc()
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

impl Broker {
    /// Listen on `socket`; approvals in `allow`; the broker's own portal
    /// permission in `tokens`.
    pub fn new(socket: &std::path::Path, allow: AllowList, tokens: TokenStore) -> Result<Self> {
        let listener =
            proto::listen(socket).with_context(|| format!("listening on {}", socket.display()))?;
        // SAFETY: plain epoll_create1.
        let epoll = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        anyhow::ensure!(epoll >= 0, "epoll: {}", std::io::Error::last_os_error());
        // SAFETY: fresh fd we own.
        let epoll = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(epoll) };
        let mut pipe = [0; 2];
        // SAFETY: pipe2 into a two-element array.
        anyhow::ensure!(
            unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } == 0,
            "pipe: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: fresh fds we own.
        let (wake_read, wake_write) = unsafe {
            (
                <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(pipe[0]),
                <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(pipe[1]),
            )
        };
        epoll_add(epoll.as_raw_fd(), listener.as_raw_fd(), LISTENER);
        epoll_add(epoll.as_raw_fd(), wake_read.as_raw_fd(), WAKE);
        let (consent_tx, consent_rx) = mpsc::channel();
        Ok(Self {
            listener,
            epoll,
            wake_read,
            wake_write,
            clients: BTreeMap::new(),
            next_client: 1,
            allow,
            consent_tx,
            consent_rx,
            asking: HashSet::new(),
            tokens,
            key: None,
            quirks: quirks::Quirks::default(),
            output: String::new(),
            format: None,
            slots: BTreeMap::new(),
            next_slot: 0,
            pending: BTreeMap::new(),
            releases: Vec::new(),
            seq: 0,
            dropped_no_hold: 0,
            recipients: Vec::with_capacity(8),
        })
    }

    fn active(&self) -> impl Iterator<Item = (&u64, &Client)> {
        self.clients
            .iter()
            .filter(|(_, c)| c.phase == Phase::Active)
    }

    /// Serve clients forever: idle without a stream, stream while anyone
    /// is approved and connected.
    pub fn serve(self) -> Result<()> {
        let cell = std::rc::Rc::new(std::cell::RefCell::new(self));
        loop {
            {
                let mut b = cell.borrow_mut();
                b.wait(Duration::from_secs(1));
                b.service();
                if b.active().next().is_none() {
                    continue;
                }
            }
            stream_once(&cell);
        }
    }

    fn wait(&self, timeout: Duration) {
        let mut ev = [libc::epoll_event { events: 0, u64: 0 }; 8];
        // SAFETY: valid epoll fd and output array of the stated length.
        unsafe {
            libc::epoll_wait(
                self.epoll.as_raw_fd(),
                ev.as_mut_ptr(),
                ev.len() as i32,
                timeout.as_millis() as i32,
            )
        };
    }

    fn reset_stream(&mut self) {
        self.key = None;
        self.format = None;
        self.slots.clear();
        self.pending.clear();
        self.releases.clear();
        for c in self.clients.values_mut() {
            c.has_slots.clear();
            c.outstanding = 0;
        }
    }

    /// Why client `id` can't share the current stream, if it can't.
    fn mismatch(&self, id: u64) -> Option<String> {
        let c = self.clients.get(&id)?;
        let h = c.hello.as_ref()?;
        let key = self.key.as_ref()?;
        if h.cursor != key.cursor {
            return Some(format!(
                "the shared stream uses a {:?} cursor; this app asked for {:?}",
                key.cursor, h.cursor
            ));
        }
        if !h.output.is_empty() && !self.output.is_empty() && h.output != self.output {
            return Some(format!(
                "the shared stream shows {}; this app asked for {}",
                self.output, h.output
            ));
        }
        if let Some(f) = &self.format
            && !h
                .formats
                .iter()
                .any(|(fourcc, mods)| *fourcc == f.fourcc && mods.contains(&f.modifier))
        {
            return Some(format!(
                "this app can't import the shared stream's buffers (fourcc {:#x}, modifier {:#x})",
                f.fourcc, f.modifier
            ));
        }
        None
    }

    fn send(&mut self, id: u64, msg: &Msg, fds: &[RawFd]) -> bool {
        let Some(c) = self.clients.get_mut(&id) else {
            return false;
        };
        match proto::send(c.fd.as_raw_fd(), msg, fds) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(_) => {
                c.close = true;
                false
            }
        }
    }

    fn reject(&mut self, id: u64, reason: &str) {
        tracing::info!("client {id}: {reason}");
        self.send(
            id,
            &Msg::Reject {
                reason: reason.into(),
            },
            &[],
        );
        self.drop_client(id);
    }

    fn end_all(&mut self, reason: &str) {
        let ids: Vec<u64> = self.active().map(|(id, _)| *id).collect();
        for id in ids {
            self.send(
                id,
                &Msg::Ended {
                    reason: reason.into(),
                },
                &[],
            );
            self.drop_client(id);
        }
    }

    fn drop_client(&mut self, id: u64) {
        if let Some(c) = self.clients.remove(&id) {
            epoll_del(self.epoll.as_raw_fd(), c.fd.as_raw_fd());
        }
        let ids: Vec<HoldId> = self.pending.keys().copied().collect();
        for hold in ids {
            self.unref(hold, id);
        }
    }

    fn unref(&mut self, hold: HoldId, client: u64) {
        if let Some(p) = self.pending.get_mut(&hold)
            && p.refs.remove(&client)
        {
            if let Some(c) = self.clients.get_mut(&client) {
                c.outstanding = c.outstanding.saturating_sub(1);
            }
            if p.refs.is_empty() {
                self.pending.remove(&hold);
                self.releases.push(hold);
            }
        }
    }

    /// Accept, read and time out everything that's ready. Never blocks.
    fn service(&mut self) {
        // epoll says which fds are ready: only those are touched, once each
        // (level-triggered, so anything left over wakes the loop again).
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
        // SAFETY: valid epoll fd, output array of the stated length, no wait.
        let n = unsafe {
            libc::epoll_wait(
                self.epoll.as_raw_fd(),
                events.as_mut_ptr(),
                events.len() as i32,
                0,
            )
        };
        for ev in &events[..n.max(0) as usize] {
            match ev.u64 {
                LISTENER => self.accept_clients(),
                WAKE => self.consent_answers(),
                id => self.read_client(id),
            }
        }
        self.expire_holds();
    }

    fn read_client(&mut self, id: u64) {
        let Some(c) = self.clients.get(&id) else {
            return;
        };
        match proto::recv(c.fd.as_raw_fd()) {
            Ok(Received::Msg(m, _fds)) => self.on_msg(id, m),
            Ok(Received::Unknown) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Ok(Received::Closed) | Err(_) => self.drop_client(id),
        }
    }

    fn accept_clients(&mut self) {
        while let Ok(fd) = proto::accept(self.listener.as_raw_fd()) {
            let Ok((pid, uid)) = proto::peer(fd.as_raw_fd()) else {
                continue;
            };
            // SAFETY: getuid has no failure mode.
            if uid != unsafe { libc::getuid() } {
                continue;
            }
            let id = self.next_client;
            self.next_client += 1;
            epoll_add(self.epoll.as_raw_fd(), fd.as_raw_fd(), id);
            self.clients.insert(
                id,
                Client {
                    fd,
                    pid,
                    who: Identity::of_pid(pid),
                    hello: None,
                    phase: Phase::New,
                    has_slots: HashSet::new(),
                    outstanding: 0,
                    last_sent: None,
                    want_pull: false,
                    strikes: 0,
                    frames: 0,
                    missed: 0,
                    close: false,
                },
            );
            // Its Hello is usually already queued: no need to wait a wake-up.
            self.read_client(id);
        }
    }

    fn consent_answers(&mut self) {
        let mut drain = [0u8; 64];
        // SAFETY: reading into a local buffer from our own non-blocking pipe.
        while unsafe {
            libc::read(
                self.wake_read.as_raw_fd(),
                drain.as_mut_ptr() as *mut libc::c_void,
                drain.len(),
            )
        } > 0
        {}
        while let Ok((id, who, answer)) = self.consent_rx.try_recv() {
            self.asking.remove(&who);
            // Remember the answer even if the app stopped waiting for it.
            if answer == Ok(true)
                && let Err(e) = self.allow.allow(&who)
            {
                tracing::warn!("remembering approval: {e}");
            }
            // Every waiting connection of that app gets the answer.
            let waiting: Vec<u64> = self
                .clients
                .iter()
                .filter(|(cid, c)| {
                    **cid == id || (c.phase == Phase::Asking && c.who.as_ref() == Some(&who))
                })
                .map(|(cid, _)| *cid)
                .collect();
            for id in waiting {
                self.answer(id, &who, &answer);
            }
        }
    }

    fn expire_holds(&mut self) {
        if self.pending.is_empty() && !self.clients.values().any(|c| c.close) {
            return;
        }
        let now = Instant::now();
        let late: Vec<(HoldId, Vec<u64>)> = self
            .pending
            .iter()
            .filter(|(_, p)| now - p.since > HOLD_TIMEOUT)
            .map(|(h, p)| (*h, p.refs.iter().copied().collect()))
            .collect();
        for (hold, refs) in late {
            for client in refs {
                if let Some(c) = self.clients.get_mut(&client) {
                    c.strikes += 1;
                    if c.strikes >= STRIKES {
                        c.close = true;
                    }
                }
                self.unref(hold, client);
            }
        }
        let closing: Vec<u64> = self
            .clients
            .iter()
            .filter(|(_, c)| c.close)
            .map(|(id, _)| *id)
            .collect();
        for id in closing {
            self.reject(id, "too slow to release frames");
        }
    }

    fn on_msg(&mut self, id: u64, msg: Msg) {
        let phase = match self.clients.get(&id) {
            Some(c) => &c.phase,
            None => return,
        };
        match (phase, msg) {
            (Phase::New, Msg::Hello(h)) => {
                if h.version != proto::VERSION {
                    return self.reject(
                        id,
                        &format!("protocol {} (broker speaks {})", h.version, proto::VERSION),
                    );
                }
                let c = self.clients.get_mut(&id).expect("client");
                c.hello = Some(h.clone());
                let Some(who) = c.who.clone() else {
                    return self.reject(id, "unidentified client");
                };
                if h.probe {
                    let answer = if !self.allow.allows(&who) {
                        Msg::Reject {
                            reason: "not approved yet".into(),
                        }
                    } else if let Some(reason) = self.key.as_ref().and(self.mismatch(id)) {
                        Msg::Reject { reason }
                    } else {
                        Msg::Welcome {
                            version: proto::VERSION,
                            sharing: self.active().next().is_some(),
                        }
                    };
                    self.send(id, &answer, &[]);
                    self.drop_client(id);
                } else if self.allow.allows(&who) {
                    self.activate(id);
                } else if !h.ask {
                    self.reject(id, "not approved yet");
                } else if self.asking.contains(&who) {
                    c.phase = Phase::Asking;
                } else {
                    c.phase = Phase::Asking;
                    self.asking.insert(who.clone());
                    let tx = self.consent_tx.clone();
                    // The thread wakes the loop through its own copy of the pipe.
                    let wake = self.wake_write.try_clone().ok();
                    std::thread::spawn(move || {
                        let answer = consent::ask(&h.app, &who, CONSENT_TIMEOUT);
                        let _ = tx.send((id, who, answer));
                        if let Some(w) = wake {
                            // SAFETY: one byte to our own non-blocking pipe.
                            unsafe {
                                libc::write(w.as_raw_fd(), b"!".as_ptr() as *const libc::c_void, 1)
                            };
                        }
                    });
                }
            }
            (Phase::New, Msg::Status) => {
                let text = self.status();
                self.send(id, &Msg::StatusReply { text }, &[]);
            }
            (Phase::Active, Msg::Release { slot, seq }) => {
                let hold = self
                    .pending
                    .iter()
                    .find(|(_, p)| p.slot == slot && p.seq == seq && p.refs.contains(&id))
                    .map(|(h, _)| *h);
                if let Some(h) = hold {
                    self.unref(h, id);
                }
            }
            (Phase::Active, Msg::Pull) => {
                if let Some(c) = self.clients.get_mut(&id) {
                    c.want_pull = true;
                }
                // Serve at once from the newest held frame this client hasn't had.
                let newest = self
                    .pending
                    .iter()
                    .filter(|(_, p)| !p.refs.contains(&id))
                    .max_by_key(|(_, p)| p.seq)
                    .map(|(h, p)| (*h, p.slot, p.seq));
                if let Some((hold, slot, seq)) = newest
                    && self.deliver(id, slot, seq, 0, false)
                {
                    self.pending
                        .get_mut(&hold)
                        .expect("pending")
                        .refs
                        .insert(id);
                }
            }
            _ => {}
        }
    }

    fn answer(&mut self, id: u64, who: &Identity, answer: &Result<bool, String>) {
        match answer {
            Ok(true) => self.activate(id),
            Ok(false) => self.reject(id, "the user didn't allow this app to see the screen"),
            Err(e) => self.reject(
                id,
                &format!(
                    "couldn't ask for permission ({e}); approve with: pellicle-broker allow {}",
                    match who {
                        Identity::Exe(p) => p.display().to_string(),
                        Identity::Flatpak(id) => format!("--flatpak {id}"),
                    }
                ),
            ),
        }
    }

    fn activate(&mut self, id: u64) {
        if self.key.is_some()
            && let Some(reason) = self.mismatch(id)
        {
            return self.reject(id, &reason);
        }
        let sharing = self.active().next().is_some();
        let Some(c) = self.clients.get_mut(&id) else {
            return;
        };
        c.phase = Phase::Active;
        tracing::info!(
            "client {id}: {} ({}) connected",
            c.hello.as_ref().map(|h| h.app.as_str()).unwrap_or("?"),
            c.who.as_ref().map(|w| w.to_string()).unwrap_or_default()
        );
        self.send(
            id,
            &Msg::Welcome {
                version: proto::VERSION,
                sharing,
            },
            &[],
        );
        if let Some(f) = self.format.clone() {
            self.send(id, &Msg::Format(f), &[]);
        }
    }

    fn status(&self) -> String {
        let mut s = format!(
            "stream: {}\n",
            match (&self.key, &self.format) {
                (Some(k), Some(f)) => format!(
                    "{} {}x{} cursor {:?}, {} held, {} frames dropped (pool full)",
                    self.output,
                    f.width,
                    f.height,
                    k.cursor,
                    self.pending.len(),
                    self.dropped_no_hold
                ),
                (Some(_), None) => "starting".into(),
                _ => "none".into(),
            }
        );
        for (id, c) in &self.clients {
            if c.phase == Phase::New {
                continue;
            }
            let h = c.hello.as_ref();
            s.push_str(&format!(
                "client {id}: {} [{}] pid {} {:?} {:?}, {} frames, {} missed, {} strikes\n",
                h.map(|h| h.app.as_str()).unwrap_or("?"),
                c.who.as_ref().map(|w| w.to_string()).unwrap_or_default(),
                c.pid,
                c.phase,
                h.map(|h| h.demand),
                c.frames,
                c.missed,
                c.strikes
            ));
        }
        s
    }

    /// Send slot `slot` (its fds first, if the client lacks them) and the
    /// frame. True when the frame was sent.
    fn deliver(&mut self, id: u64, slot: u32, seq: u64, pts_ns: i64, discont: bool) -> bool {
        let needs_fds = self
            .clients
            .get(&id)
            .is_some_and(|c| !c.has_slots.contains(&slot));
        if needs_fds {
            let Some(s) = self.slots.get(&slot) else {
                return false;
            };
            let msg = Msg::Buffer {
                slot,
                dev: s.id.dev,
                ino: s.id.ino,
                planes: s.planes.clone(),
            };
            let fds: Vec<RawFd> = s.fds.iter().map(|f| f.as_raw_fd()).collect();
            if !self.send(id, &msg, &fds) {
                return false;
            }
            if let Some(c) = self.clients.get_mut(&id) {
                c.has_slots.insert(slot);
            }
        }
        if !self.send(
            id,
            &Msg::Frame {
                slot,
                seq,
                pts_ns,
                discont,
            },
            &[],
        ) {
            return false;
        }
        if let Some(c) = self.clients.get_mut(&id) {
            c.outstanding += 1;
            c.frames += 1;
            c.last_sent = Some(Instant::now());
            c.want_pull = false;
        }
        true
    }

    /// Keep at most [`MAX_SLOTS`] buffers' fds (a compositor that keeps
    /// allocating new buffers must not grow the broker without bound).
    fn evict_slots(&mut self) {
        while self.slots.len() >= MAX_SLOTS {
            let busy: HashSet<u32> = self.pending.values().map(|p| p.slot).collect();
            let Some(&old) = self.slots.keys().find(|k| !busy.contains(k)) else {
                return;
            };
            self.slots.remove(&old);
            for c in self.clients.values_mut() {
                c.has_slots.remove(&old);
            }
            self.broadcast(&Msg::Forget { slot: old });
        }
    }

    fn wants(c: &Client, now: Instant) -> bool {
        if c.phase != Phase::Active || c.outstanding >= MAX_OUTSTANDING {
            return false;
        }
        match c.hello.as_ref().map(|h| h.demand) {
            Some(Demand::Every) => true,
            Some(Demand::MaxRate(hz)) => c.last_sent.is_none_or(|t| {
                // A little slack so a 60/s client keeps up with a 60/s source.
                (now - t).as_secs_f64() >= 0.9 / hz.max(1) as f64
            }),
            Some(Demand::LatestOnRequest) => c.want_pull,
            None => false,
        }
    }

    fn broadcast(&mut self, msg: &Msg) {
        let ids: Vec<u64> = self.active().map(|(id, _)| *id).collect();
        for id in ids {
            self.send(id, msg, &[]);
        }
    }
}

/// The broker as the stream's sink; the broker itself stays reachable
/// through the shared cell when the stream ends, failed or not.
struct Shared(std::rc::Rc<std::cell::RefCell<Broker>>);

impl stream::Sink for Shared {
    fn format(&mut self, info: Option<&stream::FormatInfo>) {
        self.0.borrow_mut().format(info)
    }
    fn wants(&mut self, arrived: Instant) -> bool {
        self.0.borrow_mut().wants(arrived)
    }
    fn frame(&mut self, f: &stream::Frame<'_>) -> Result<()> {
        self.0.borrow_mut().frame(f)
    }
    fn invalidate(&mut self, why: Invalidate) {
        stream::Sink::invalidate(&mut *self.0.borrow_mut(), why)
    }
    fn take_releases(&mut self) -> Vec<HoldId> {
        self.0.borrow_mut().take_releases()
    }
    fn lost(&mut self, id: HoldId) {
        self.0.borrow_mut().lost(id)
    }
}

/// Open the portal and run one stream until it ends or nobody wants it.
fn stream_once(cell: &std::rc::Rc<std::cell::RefCell<Broker>>) {
    let (session, remote, config) = {
        let mut b = cell.borrow_mut();
        match b.open_stream() {
            Some(x) => x,
            None => return,
        }
    };
    let target = session.target();
    let result = stream::run(remote, target, config, Shared(cell.clone()), |s, _| {
        let mut b = s.0.borrow_mut();
        b.service();
        !session.closed() && b.active().next().is_some()
    });
    let mut b = cell.borrow_mut();
    match result {
        Ok((_, stats)) => tracing::info!("stream stopped: {stats:?}"),
        Err(e) => tracing::warn!("stream ended: {e:#}"),
    }
    if session.closed() {
        b.end_all("screen sharing was stopped");
    } else if b.active().next().is_some() {
        b.end_all("the shared stream ended");
    }
    b.reset_stream();
}

impl Broker {
    /// Open the portal session for the approved clients. `None` when it
    /// can't be opened (the clients have been told why).
    fn open_stream(&mut self) -> Option<(portal::Session, OwnedFd, stream::Config)> {
        let first = self
            .active()
            .next()
            .and_then(|(_, c)| c.hello.clone())
            .expect("an active client has a hello");
        let allow_picker = self
            .active()
            .any(|(_, c)| c.hello.as_ref().is_some_and(|h| h.allow_picker));
        let max_fps = self
            .active()
            .filter_map(|(_, c)| c.hello.as_ref().map(|h| h.max_fps))
            .max()
            .unwrap_or(60)
            .clamp(1, 1000);
        let system = quirks::System::detect();
        self.quirks = quirks::Table::load().resolve(&system);
        let token = self.tokens.file(&self.quirks.token_name);
        let have_token = token.load().ok().flatten().is_some();
        if !have_token && !allow_picker {
            self.end_all(
                "the broker has no screen-sharing permission yet; start an app that allows the picker while you are at the desktop",
            );
            return None;
        }
        let cursor = first.cursor;
        let portal_cursor = match cursor {
            Cursor::Hidden => quirks::CursorMode::Hidden,
            Cursor::Embedded => quirks::CursorMode::Embedded,
            Cursor::Metadata => quirks::CursorMode::Metadata,
        };
        if !self.quirks.cursor_modes.contains(&portal_cursor) {
            self.end_all("this compositor doesn't offer the requested cursor mode");
            return None;
        }
        let opened = portal::Session::open(&portal::Options {
            token: Some(token),
            cursor: portal_cursor,
            handle_prefix: "pellicle_broker".into(),
        });
        let (session, remote) = match opened {
            Ok(x) => x,
            Err(e) => {
                self.end_all(&format!("screen sharing was not started: {e:#}"));
                return None;
            }
        };
        self.output = pellicle_capture::outputs::outputs()
            .ok()
            .and_then(|outs| {
                pellicle_capture::outputs::match_stream(
                    self.quirks.output_match,
                    &outs,
                    &session,
                    "",
                )
                .ok()
            })
            .or_else(|| session.mapping_id.clone())
            .unwrap_or_default();
        self.key = Some(Key { cursor });
        // Clients that asked for another monitor or cursor can't share this.
        let ids: Vec<u64> = self.active().map(|(id, _)| *id).collect();
        for id in ids {
            if let Some(reason) = self.mismatch(id) {
                self.reject(id, &reason);
            }
        }
        let dmabuf: Vec<(PixelFormat, Vec<u64>)> = first
            .formats
            .iter()
            .filter_map(|(fourcc, mods)| Some((pixel_format(*fourcc)?, mods.clone())))
            .collect();
        let config = stream::Config {
            name: "pellicle-broker".into(),
            max_fps,
            shm: Vec::new(),
            dmabuf,
            wait_implicit: self.quirks.acquire_wait_needed,
            delivery: stream::Delivery::Newest,
            max_held: MAX_HELD,
            wake: vec![self.epoll.as_raw_fd()],
            ..Default::default()
        };
        tracing::info!(
            "streaming {} at up to {max_fps}/s for {} client(s)",
            self.output,
            self.active().count()
        );
        Some((session, remote, config))
    }
}

impl stream::Sink for Broker {
    fn wants(&mut self, arrived: Instant) -> bool {
        if self.clients.values().any(|c| Self::wants(c, arrived)) {
            return true;
        }
        // Nobody takes it: count it for the clients that missed it.
        for c in self.clients.values_mut() {
            if c.phase == Phase::Active
                && c.outstanding >= MAX_OUTSTANDING
                && !matches!(
                    c.hello.as_ref().map(|h| h.demand),
                    Some(Demand::LatestOnRequest)
                )
            {
                c.missed += 1;
            }
        }
        false
    }

    fn format(&mut self, info: Option<&stream::FormatInfo>) {
        self.slots.clear();
        self.pending.clear();
        for c in self.clients.values_mut() {
            c.has_slots.clear();
            c.outstanding = 0;
        }
        self.format = info.map(|i| proto::Format {
            width: i.width,
            height: i.height,
            fourcc: fourcc_of(i.format),
            modifier: i.modifier.unwrap_or(0),
            max_framerate: i.max_framerate,
            premultiplied: i.premultiplied,
            colour: [
                i.transfer_function,
                i.color_primaries,
                i.color_range,
                i.color_matrix,
            ],
            colour_verified: self.quirks.colour_contract_verified && i.srgb_or_unspecified(),
            sdr_under_hdr: self.quirks.sdr_under_hdr,
            output: self.output.clone(),
        });
        if let Some(f) = self.format.clone() {
            let ids: Vec<u64> = self.active().map(|(id, _)| *id).collect();
            for id in ids {
                if let Some(reason) = self.mismatch(id) {
                    self.reject(id, &reason);
                } else {
                    self.send(id, &Msg::Format(f.clone()), &[]);
                }
            }
        }
    }

    fn frame(&mut self, f: &stream::Frame<'_>) -> Result<()> {
        self.seq += 1;
        let now = Instant::now();
        let mut recipients = std::mem::take(&mut self.recipients);
        recipients.clear();
        recipients.extend(self.clients.iter_mut().filter_map(|(id, c)| {
            if Self::wants(c, now) {
                Some(*id)
            } else {
                if c.phase == Phase::Active
                    && c.outstanding >= MAX_OUTSTANDING
                    && !matches!(
                        c.hello.as_ref().map(|h| h.demand),
                        Some(Demand::LatestOnRequest)
                    )
                {
                    c.missed += 1;
                }
                None
            }
        }));
        if recipients.is_empty() || f.planes.is_empty() {
            self.recipients = recipients;
            return Ok(());
        }
        let Some(hold) = f.hold() else {
            self.dropped_no_hold += 1;
            for id in &recipients {
                if let Some(c) = self.clients.get_mut(id) {
                    c.missed += 1;
                }
            }
            self.recipients = recipients;
            return Ok(());
        };
        let buffer = f.buffer.unwrap_or(BufferId { dev: 0, ino: 0 });
        let slot = match self.slots.iter().find(|(_, s)| s.id == buffer) {
            Some((n, _)) => *n,
            None => {
                self.evict_slots();
                let n = self.next_slot;
                self.next_slot = self.next_slot.wrapping_add(1);
                let fds = f
                    .planes
                    .iter()
                    .filter_map(|p| p.fd.as_fd().try_clone_to_owned().ok())
                    .collect();
                let planes = f
                    .planes
                    .iter()
                    .map(|p| proto::PlaneLayout {
                        offset: p.offset,
                        stride: p.stride,
                        size: p.size,
                    })
                    .collect();
                self.slots.insert(
                    n,
                    Slot {
                        id: buffer,
                        fds,
                        planes,
                    },
                );
                n
            }
        };
        let mut refs = BTreeSet::new();
        let pts = f.pts_ns.unwrap_or(0);
        for &id in &recipients {
            if self.deliver(id, slot, self.seq, pts, false) {
                refs.insert(id);
            }
        }
        self.recipients = recipients;
        if refs.is_empty() {
            self.releases.push(hold);
        } else {
            self.pending.insert(
                hold,
                Pending {
                    slot,
                    seq: self.seq,
                    since: now,
                    refs,
                },
            );
        }
        Ok(())
    }

    fn invalidate(&mut self, why: Invalidate) {
        let why = match why {
            Invalidate::Format => Why::Format,
            Invalidate::Discont => Why::Discont,
            Invalidate::Corrupt => Why::Corrupt,
            Invalidate::Paused => Why::Paused,
        };
        self.broadcast(&Msg::Invalidate(why));
    }

    fn take_releases(&mut self) -> Vec<HoldId> {
        std::mem::take(&mut self.releases)
    }

    fn lost(&mut self, id: HoldId) {
        if let Some(p) = self.pending.remove(&id) {
            for c in p.refs {
                if let Some(cl) = self.clients.get_mut(&c) {
                    cl.outstanding = cl.outstanding.saturating_sub(1);
                }
            }
            if let Some(s) = self.slots.remove(&p.slot) {
                drop(s);
                for c in self.clients.values_mut() {
                    c.has_slots.remove(&p.slot);
                }
                self.broadcast(&Msg::Forget { slot: p.slot });
            }
        }
    }
}

/// Ask a running broker for its status text.
pub fn status(socket: &std::path::Path) -> Result<String> {
    let fd = proto::connect(socket).context("no broker is running")?;
    proto::send(fd.as_raw_fd(), &Msg::Status, &[])?;
    match proto::recv(fd.as_raw_fd())? {
        Received::Msg(Msg::StatusReply { text }, _) => Ok(text),
        _ => anyhow::bail!("unexpected reply"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pellicle_capture::stream::Sink;
    use std::cell::Cell;
    use std::os::fd::FromRawFd;

    struct Setup {
        dir: std::path::PathBuf,
        broker: Broker,
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn setup(name: &str) -> Setup {
        let dir =
            std::env::temp_dir().join(format!("pellicle-broker-{name}-{}", std::process::id()));
        let allow = AllowList::at(dir.join("allowed"));
        allow
            .allow(&Identity::of_pid(std::process::id() as i32).unwrap())
            .unwrap();
        let broker = Broker::new(
            &dir.join("broker.sock"),
            allow,
            TokenStore::new(dir.join("tokens")),
        )
        .unwrap();
        Setup { dir, broker }
    }

    fn client(s: &Setup, demand: Demand) -> OwnedFd {
        let fd = proto::connect(&s.dir.join("broker.sock")).unwrap();
        let hello = Msg::Hello(Hello {
            version: proto::VERSION,
            app: "test".into(),
            demand,
            cursor: Cursor::Hidden,
            output: String::new(),
            max_fps: 60,
            allow_picker: false,
            ask: false,
            probe: false,
            formats: vec![(PixelFormat::Bgra.fourcc(), vec![0])],
        });
        proto::send(fd.as_raw_fd(), &hello, &[]).unwrap();
        fd
    }

    fn next(fd: &OwnedFd) -> (Msg, Vec<OwnedFd>) {
        // SAFETY: setting a receive timeout on our own socket.
        let tv = libc::timeval {
            tv_sec: 2,
            tv_usec: 0,
        };
        unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                &tv as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::timeval>() as u32,
            )
        };
        match proto::recv(fd.as_raw_fd()).expect("a message") {
            Received::Msg(m, fds) => (m, fds),
            _ => panic!("no message"),
        }
    }

    fn info() -> stream::FormatInfo {
        stream::FormatInfo {
            width: 64,
            height: 32,
            format: PixelFormat::Bgra,
            modifier: Some(0),
            max_framerate: (60, 1),
            premultiplied: false,
            transfer_function: 0,
            color_primaries: 0,
            color_range: 0,
            color_matrix: 0,
        }
    }

    fn memfd() -> OwnedFd {
        // SAFETY: memfd_create with a static name.
        let fd = unsafe { libc::memfd_create(c"pellicle-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        // SAFETY: fresh fd we own; size it for one 64x32 BGRA frame.
        unsafe {
            libc::ftruncate(fd, 64 * 32 * 4);
            OwnedFd::from_raw_fd(fd)
        }
    }

    /// Hand the broker one frame of buffer `mem`; returns whether it held it.
    fn feed(b: &mut Broker, info: &stream::FormatInfo, mem: &OwnedFd, hold: u64) -> bool {
        let flag = Cell::new(false);
        let no = Cell::new(false);
        let st = rustix::fs::fstat(mem).unwrap();
        let frame = stream::Frame::external(
            info,
            vec![stream::Plane {
                fd: mem.as_fd(),
                offset: 0,
                stride: 256,
                size: 64 * 32 * 4,
            }],
            Some(1),
            None,
            Some(BufferId {
                dev: st.st_dev,
                ino: st.st_ino,
            }),
            stream::SyncKind::None,
            Duration::ZERO,
            Instant::now(),
            &no,
        )
        .holdable(HoldId(hold), &flag);
        b.frame(&frame).unwrap();
        flag.get()
    }

    #[test]
    fn a_frame_is_shared_and_released() {
        let mut s = setup("share");
        let every = client(&s, Demand::Every);
        let pull = client(&s, Demand::LatestOnRequest);
        s.broker.service();
        assert!(matches!(
            next(&every).0,
            Msg::Welcome { sharing: false, .. }
        ));
        assert!(matches!(next(&pull).0, Msg::Welcome { sharing: true, .. }));
        s.broker.key = Some(Key {
            cursor: Cursor::Hidden,
        });
        let info = info();
        s.broker.format(Some(&info));
        assert!(matches!(next(&every).0, Msg::Format(f) if f.width == 64));
        assert!(matches!(next(&pull).0, Msg::Format(_)));

        // The every-frame client gets it (fds first); the pull client doesn't.
        let mem = memfd();
        assert!(feed(&mut s.broker, &info, &mem, 1));
        let (m, fds) = next(&every);
        assert!(matches!(m, Msg::Buffer { slot: 0, .. }));
        assert_eq!(fds.len(), 1);
        let (m, _) = next(&every);
        let Msg::Frame { slot, seq, .. } = m else {
            panic!("{m:?}")
        };

        // The pull client asks and is served at once from the held frame.
        proto::send(pull.as_raw_fd(), &Msg::Pull, &[]).unwrap();
        s.broker.service();
        assert!(matches!(next(&pull).0, Msg::Buffer { .. }));
        assert!(matches!(next(&pull).0, Msg::Frame { slot: 0, .. }));

        // Released by both: back to the compositor.
        proto::send(every.as_raw_fd(), &Msg::Release { slot, seq }, &[]).unwrap();
        s.broker.service();
        assert!(
            s.broker.take_releases().is_empty(),
            "still held by the pull client"
        );
        proto::send(pull.as_raw_fd(), &Msg::Release { slot, seq }, &[]).unwrap();
        s.broker.service();
        assert_eq!(s.broker.take_releases(), vec![HoldId(1)]);

        // The same buffer again: no fds re-sent.
        assert!(feed(&mut s.broker, &info, &mem, 2));
        assert!(matches!(next(&every).0, Msg::Frame { slot: 0, .. }));
    }

    #[test]
    fn nobody_wanting_a_frame_means_no_hold() {
        let mut s = setup("idle");
        let pull = client(&s, Demand::LatestOnRequest);
        s.broker.service();
        next(&pull);
        s.broker.key = Some(Key {
            cursor: Cursor::Hidden,
        });
        let info = info();
        s.broker.format(Some(&info));
        next(&pull);
        assert!(!feed(&mut s.broker, &info, &memfd(), 1));
    }

    #[test]
    fn a_slow_client_is_cut_off_without_holding_the_pool() {
        let mut s = setup("slow");
        let slow = client(&s, Demand::Every);
        s.broker.service();
        next(&slow);
        s.broker.key = Some(Key {
            cursor: Cursor::Hidden,
        });
        let info = info();
        s.broker.format(Some(&info));
        let mem = memfd();
        for round in 0..STRIKES as u64 {
            assert!(feed(&mut s.broker, &info, &mem, round));
            std::thread::sleep(HOLD_TIMEOUT + Duration::from_millis(20));
            s.broker.service();
            assert_eq!(s.broker.take_releases(), vec![HoldId(round)], "taken back");
        }
        assert!(
            s.broker.clients.is_empty(),
            "disconnected after {STRIKES} strikes"
        );
    }

    #[test]
    fn a_client_that_cant_import_the_stream_is_turned_away() {
        let mut s = setup("modifier");
        s.broker.key = Some(Key {
            cursor: Cursor::Hidden,
        });
        let mut i = info();
        i.modifier = Some(0x0300_0000_0060_6014);
        s.broker.format(Some(&i));
        let c = client(&s, Demand::Every);
        s.broker.service();
        assert!(matches!(next(&c).0, Msg::Reject { reason } if reason.contains("can't import")));
    }

    #[test]
    fn a_probe_is_answered_without_starting_anything() {
        let mut s = setup("probe");
        let fd = proto::connect(&s.dir.join("broker.sock")).unwrap();
        let hello = Msg::Hello(Hello {
            version: proto::VERSION,
            app: "probe".into(),
            demand: Demand::Every,
            cursor: Cursor::Hidden,
            output: String::new(),
            max_fps: 60,
            allow_picker: false,
            ask: false,
            probe: true,
            formats: vec![],
        });
        proto::send(fd.as_raw_fd(), &hello, &[]).unwrap();
        s.broker.service();
        assert!(matches!(next(&fd).0, Msg::Welcome { .. }));
        assert!(
            s.broker.clients.is_empty(),
            "a probe never becomes a client"
        );
    }

    #[test]
    fn the_client_library_feeds_a_sink_and_releases() {
        struct Count {
            frames: u32,
            size: Option<(u32, u32)>,
            planes: usize,
        }
        impl stream::Sink for Count {
            fn format(&mut self, i: Option<&stream::FormatInfo>) {
                self.size = i.map(|i| (i.width, i.height));
            }
            fn frame(&mut self, f: &stream::Frame<'_>) -> Result<()> {
                self.frames += 1;
                self.planes = f.planes.len();
                Ok(())
            }
        }
        let mut s = setup("client");
        // SAFETY: the test owns this process's environment.
        unsafe { std::env::set_var("PELLICLE_BROKER_SOCKET", s.dir.join("broker.sock")) };
        let request = crate::Request {
            app: "lib".into(),
            demand: Demand::Every,
            cursor: Cursor::Hidden,
            output: String::new(),
            max_fps: 60,
            allow_picker: false,
            formats: vec![(PixelFormat::Bgra, vec![0])],
        };
        let app = std::thread::spawn(move || {
            let c = crate::client::connect(&request, false, Duration::from_secs(5)).unwrap();
            let (sink, result) = crate::client::run(
                c,
                Count {
                    frames: 0,
                    size: None,
                    planes: 0,
                },
                |c, _| c.frames < 1,
            );
            result.unwrap();
            sink
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while s.broker.active().next().is_none() {
            assert!(Instant::now() < deadline);
            s.broker.service();
            std::thread::sleep(Duration::from_millis(5));
        }
        s.broker.key = Some(Key {
            cursor: Cursor::Hidden,
        });
        let info = info();
        s.broker.format(Some(&info));
        assert!(feed(&mut s.broker, &info, &memfd(), 9));
        let mut released = Vec::new();
        while released.is_empty() {
            assert!(Instant::now() < deadline, "never released");
            s.broker.service();
            released = s.broker.take_releases();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(released, vec![HoldId(9)]);
        let sink = app.join().unwrap();
        assert_eq!(
            (sink.frames, sink.size, sink.planes),
            (1, Some((64, 32)), 1)
        );
    }

    /// Per-frame cost of the broker's own work: dispatch to two clients
    /// (every-frame and pull), then release and service. Clients run in the
    /// same thread so every frame is delivered and released; only the
    /// broker's calls are timed. No GPU, no compositor.
    ///   cargo test -p pellicle-broker --release bench_dispatch -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_dispatch() {
        let mut s = setup("bench");
        let every = client(&s, Demand::Every);
        let pull = client(&s, Demand::LatestOnRequest);
        s.broker.service();
        next(&every);
        next(&pull);
        s.broker.key = Some(Key {
            cursor: Cursor::Hidden,
        });
        let info = info();
        s.broker.format(Some(&info));
        next(&every);
        next(&pull);
        let mems: Vec<OwnedFd> = (0..4).map(|_| memfd()).collect();
        let n = 20_000u64;
        let mut broker_time = Duration::ZERO;
        for i in 0..n {
            proto::send(pull.as_raw_fd(), &Msg::Pull, &[]).unwrap();
            let t = Instant::now();
            s.broker.service();
            let wanted = stream::Sink::wants(&mut s.broker, Instant::now());
            assert!(wanted);
            assert!(feed(&mut s.broker, &info, &mems[(i % 4) as usize], i));
            broker_time += t.elapsed();
            for fd in [&every, &pull] {
                let (slot, seq) = loop {
                    if let (Msg::Frame { slot, seq, .. }, _) = next(fd) {
                        break (slot, seq);
                    }
                };
                proto::send(fd.as_raw_fd(), &Msg::Release { slot, seq }, &[]).unwrap();
            }
            let t = Instant::now();
            s.broker.service();
            assert_eq!(s.broker.take_releases(), vec![HoldId(i)]);
            broker_time += t.elapsed();
        }
        let per = broker_time.as_secs_f64() * 1e6 / n as f64;
        println!("broker: {per:.2} us of broker work per frame shared with 2 clients");
    }

    #[test]
    fn status_lists_clients() {
        let mut s = setup("status");
        let _c = client(&s, Demand::MaxRate(48));
        s.broker.service();
        let q = proto::connect(&s.dir.join("broker.sock")).unwrap();
        proto::send(q.as_raw_fd(), &Msg::Status, &[]).unwrap();
        s.broker.service();
        let Msg::StatusReply { text } = next(&q).0 else {
            panic!()
        };
        assert!(text.contains("MaxRate(48)"), "{text}");
    }
}
