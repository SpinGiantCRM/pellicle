//! Game frames from the Vulkan capture layer and GL shim.
//!
//! A server thread owns the socket: it accepts one game at a time, answers
//! its Hello with the encoder's requirements (or a Reject when the game runs
//! on a GPU the encoder can't read), and hands everything else to the capture
//! thread as [`Event`]s, where the encoder lives. The capture thread sends
//! Release back once an image has been encoded.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pellicle_gamecap::{self as proto, Config, Hello, MemoryKind, Msg, Swapchain};

/// What the encoder needs, filled in once the capture backend is settled.
#[derive(Clone, Debug, Default)]
pub struct ServerConfig {
    pub ready: bool,
    pub fps: u32,
    /// One per encoder still in the running, in the pipeline's order.
    pub candidates: Vec<Candidate>,
    pub policy: pellicle_gamecap::policy::Local,
}

/// What one encoder needs from a game.
#[derive(Clone, Debug, Default)]
pub struct Candidate {
    pub opaque: bool,
    pub modifiers: Vec<u64>,
    /// The encoder GPU's render node (major, minor).
    pub render: Option<(u32, u32)>,
}

pub struct Client {
    pub id: u64,
    pub hello: Hello,
    sock: OwnedFd,
}

impl Client {
    pub fn release(&self, swapchain: u64, index: u32) {
        let _ = proto::send(
            self.sock.as_raw_fd(),
            &Msg::Release { swapchain, index },
            &[],
        );
    }
}

pub enum Event {
    /// A game was accepted; the index is the encoder chosen for its GPU.
    Connected(Arc<Client>, usize),
    Swapchain {
        client: u64,
        sc: Swapchain,
        fds: Vec<OwnedFd>,
    },
    Frame {
        client: u64,
        swapchain: u64,
        index: u32,
        present_ns: u64,
        sync: Option<OwnedFd>,
    },
    Retire {
        client: u64,
        swapchain: u64,
    },
    Gone {
        client: u64,
    },
}

/// Render node numbers of a device path such as `/dev/dri/renderD128`.
pub fn render_numbers(node: &str) -> Option<(u32, u32)> {
    let c = std::ffi::CString::new(node).ok()?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::stat(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some((libc::major(st.st_rdev), libc::minor(st.st_rdev)))
}

pub struct Server {
    paths: Vec<PathBuf>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    /// Listen at `path` and run until dropped. `sink` receives events on the
    /// server thread; it should forward them to the capture thread.
    #[cfg(test)]
    pub fn spawn(
        path: &std::path::Path,
        cfg: Arc<Mutex<ServerConfig>>,
        sink: impl Fn(Event) + Send + 'static,
    ) -> std::io::Result<Self> {
        Self::spawn_many(&[path.to_path_buf()], cfg, sink)
    }

    /// Listen on several sockets: the main one first (it must work), then one
    /// in each enabled Flatpak game's data folder (best effort).
    pub fn spawn_many(
        paths: &[PathBuf],
        cfg: Arc<Mutex<ServerConfig>>,
        sink: impl Fn(Event) + Send + 'static,
    ) -> std::io::Result<Self> {
        let mut listeners = Vec::new();
        let mut bound = Vec::new();
        for (i, p) in paths.iter().enumerate() {
            match proto::listen(p) {
                Ok(l) => {
                    tracing::info!("native recorder: game capture socket {}", p.display());
                    listeners.push(l);
                    bound.push(p.clone());
                }
                Err(e) if i == 0 => return Err(e),
                Err(e) => tracing::warn!("native recorder: no socket at {}: {e}", p.display()),
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let thread = std::thread::Builder::new()
            .name("pellicle-game".into())
            .spawn(move || serve(listeners, cfg, sink, st))?;
        Ok(Self {
            paths: bound,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        for p in &self.paths {
            let _ = std::fs::remove_file(p);
        }
    }
}

static NEXT_CLIENT: AtomicU64 = AtomicU64::new(1);

fn poll_in(fds: &[i32], ms: i32) -> Vec<bool> {
    let mut p: Vec<libc::pollfd> = fds
        .iter()
        .map(|fd| libc::pollfd {
            fd: *fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let r = unsafe { libc::poll(p.as_mut_ptr(), p.len() as _, ms) };
    if r <= 0 {
        return vec![false; fds.len()];
    }
    p.iter().map(|x| x.revents != 0).collect()
}

fn serve(
    listeners: Vec<OwnedFd>,
    cfg: Arc<Mutex<ServerConfig>>,
    sink: impl Fn(Event),
    stop: Arc<AtomicBool>,
) {
    // The accepted game, and connections still waiting to say Hello. A
    // newcomer only replaces the game once it's accepted, so a refused app
    // (a browser using Vulkan, say) never interrupts a recording.
    let mut active: Option<(OwnedFd, u64)> = None;
    let mut pending: Vec<OwnedFd> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let nl = listeners.len();
        let mut fds: Vec<i32> = listeners.iter().map(|l| l.as_raw_fd()).collect();
        if let Some((s, _)) = &active {
            fds.push(s.as_raw_fd());
        }
        fds.extend(pending.iter().map(|p| p.as_raw_fd()));
        let ready = poll_in(&fds, 200);
        let mut accepted = false;
        for (l, r) in listeners.iter().zip(&ready) {
            if *r {
                accepted = true;
                if let Ok(s) = proto::accept(l.as_raw_fd())
                    && pending.len() < 8
                {
                    pending.push(s);
                }
            }
        }
        if accepted {
            continue;
        }
        let off = nl + active.is_some() as usize;
        // Pending connections: only a Hello is expected.
        let mut i = 0;
        let mut k = off;
        while i < pending.len() {
            if !ready.get(k).copied().unwrap_or(false) {
                i += 1;
                k += 1;
                continue;
            }
            let sock = pending.remove(i);
            k += 1;
            let Ok(Some((Msg::Hello(hello), _))) = proto::recv(sock.as_raw_fd()) else {
                continue;
            };
            match answer(&hello, &cfg, &stop) {
                Ok((config, candidate)) => {
                    if proto::send(sock.as_raw_fd(), &Msg::Config(config), &[]).is_err() {
                        continue;
                    }
                    let Ok(dup) = sock.try_clone() else { continue };
                    // The newest accepted game replaces the old one.
                    if let Some((_, old)) = active.take() {
                        sink(Event::Gone { client: old });
                    }
                    let cid = NEXT_CLIENT.fetch_add(1, Ordering::Relaxed);
                    tracing::info!(
                        "native recorder: game connected: {} (pid {})",
                        hello.exe,
                        hello.pid
                    );
                    active = Some((sock, cid));
                    sink(Event::Connected(
                        Arc::new(Client {
                            id: cid,
                            hello,
                            sock: dup,
                        }),
                        candidate,
                    ));
                }
                Err(reason) => {
                    tracing::info!(
                        "native recorder: refused {} (pid {}): {reason}",
                        hello.exe,
                        hello.pid
                    );
                    let _ = proto::send(sock.as_raw_fd(), &Msg::Reject { reason }, &[]);
                }
            }
        }
        if active.is_none() || !ready[nl] {
            continue;
        }
        let (sock, client) = active
            .as_ref()
            .map(|(s, c)| (s.as_raw_fd(), *c))
            .expect("active");
        match proto::recv(sock) {
            Ok(Some((msg, mut fds))) => match msg {
                Msg::Swapchain(sc) => sink(Event::Swapchain { client, sc, fds }),
                Msg::Frame {
                    swapchain,
                    index,
                    present_ns,
                    sync,
                } => sink(Event::Frame {
                    client,
                    swapchain,
                    index,
                    present_ns,
                    sync: if sync && !fds.is_empty() {
                        Some(fds.remove(0))
                    } else {
                        None
                    },
                }),
                Msg::Retire { swapchain } => sink(Event::Retire { client, swapchain }),
                _ => {}
            },
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Ok(None) | Err(_) => {
                tracing::info!("native recorder: game disconnected");
                active = None;
                sink(Event::Gone { client });
            }
        }
    }
    if let Some((_, id)) = active {
        sink(Event::Gone { client: id });
    }
}

/// The Config for a game and the encoder chosen for it: the one on the
/// game's GPU. Waits (briefly) for the encoders to be ready.
fn answer(
    hello: &Hello,
    cfg: &Mutex<ServerConfig>,
    stop: &AtomicBool,
) -> Result<(Config, usize), String> {
    if hello.version != proto::VERSION {
        return Err(format!(
            "protocol {} (want {})",
            hello.version,
            proto::VERSION
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let c = loop {
        let c = cfg.lock().expect("game config").clone();
        if c.ready {
            break c;
        }
        if Instant::now() > deadline || stop.load(Ordering::Relaxed) {
            return Err("recorder not ready".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    admit(hello, &c.policy)?;
    let i = pick_candidate(&c.candidates, (hello.render_major, hello.render_minor))?;
    let k = &c.candidates[i];
    Ok((
        Config {
            version: proto::VERSION,
            fps: c.fps,
            kind: if k.opaque {
                MemoryKind::Opaque
            } else {
                MemoryKind::DmaBuf
            },
            modifiers: k.modifiers.clone(),
        },
        i,
    ))
}

/// The same decision the layer makes (it may be an older layer, or the
/// player's choices may have changed since the game started).
pub fn admit(hello: &Hello, local: &pellicle_gamecap::policy::Local) -> Result<(), String> {
    use pellicle_gamecap::policy::{Decision, Who, decide};
    let who = Who {
        steam_app_id: hello.steam_app_id,
        exe: hello.exe.clone(),
        flatpak_id: hello.flatpak_id.clone(),
    };
    match decide(&who, local, hello.forced) {
        Decision::Record => Ok(()),
        Decision::Skip(r) => Err(r),
    }
}

/// The encoder on the game's GPU; (0, 0) means the game couldn't tell, so
/// the preferred (first) one gets a try.
pub fn pick_candidate(candidates: &[Candidate], render: (u32, u32)) -> Result<usize, String> {
    if candidates.is_empty() {
        return Err("no encoder".into());
    }
    if render == (0, 0) {
        return Ok(0);
    }
    candidates
        .iter()
        .position(|c| c.render.is_none_or(|r| r == render))
        .ok_or_else(|| {
            format!(
                "game renders on {}:{}, no encoder there",
                render.0, render.1
            )
        })
}

/// The capture thread's view of the connected game.
#[derive(Default)]
pub struct GameState {
    pub client: Option<Arc<Client>>,
    pub swapchains: HashMap<u64, (Swapchain, Vec<OwnedFd>)>,
}

/// Wait for a sync file to signal. False on timeout.
pub fn wait_sync(fd: &OwnedFd, ms: i32) -> bool {
    poll_in(&[fd.as_raw_fd()], ms)[0]
}

/// Cache key of an opaque image (unique per swapchain and index).
pub fn opaque_key(swapchain: u64, index: u32) -> u64 {
    (swapchain << 8) | index as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn games_get_the_encoder_on_their_gpu() {
        let nv = Candidate {
            opaque: true,
            modifiers: vec![],
            render: Some((226, 128)),
        };
        let amd = Candidate {
            opaque: false,
            modifiers: vec![0],
            render: Some((226, 129)),
        };
        let c = [nv, amd];
        assert_eq!(pick_candidate(&c, (226, 128)), Ok(0));
        assert_eq!(pick_candidate(&c, (226, 129)), Ok(1));
        assert_eq!(pick_candidate(&c, (0, 0)), Ok(0));
        assert!(pick_candidate(&c, (226, 130)).is_err());
        assert!(pick_candidate(&[], (226, 128)).is_err());
    }

    #[test]
    fn recorder_applies_the_shared_policy() {
        let hello = |app: u64, exe: &str, forced: bool| Hello {
            version: proto::VERSION,
            pid: 1,
            render_major: 0,
            render_minor: 0,
            steam_app_id: app,
            exe: exe.into(),
            flatpak_id: String::new(),
            forced,
        };
        let l = pellicle_gamecap::policy::Local {
            allow: vec!["sober".into()],
            ..Default::default()
        };
        assert!(admit(&hello(105_600, "Terraria", false), &l).is_ok());
        assert!(admit(&hello(236_390, "aces", false), &l).is_err());
        assert!(admit(&hello(236_390, "aces", true), &l).is_ok());
        assert!(admit(&hello(0, "sober", false), &l).is_ok());
        assert!(admit(&hello(0, "firefox", false), &l).is_err());
    }
}
