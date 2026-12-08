//! Share one screen capture between apps.
//!
//! Each app that captures the screen normally gets its own compositor
//! stream, and the compositor renders a copy of every frame for each one.
//! The pellicle broker opens one stream and hands its buffers (DMA-BUF fds,
//! zero copy) to every app that asks, each at the rate it wants:
//!
//! - [`Demand::Every`] frame, [`Demand::MaxRate`] (at most n a second), or
//!   [`Demand::LatestOnRequest`] (the newest frame when the app pulls), so
//!   an app is never handed frames it won't use.
//! - The broker never runs app code, and a slow app can't delay the others.
//! - The first time an app connects, the user is asked (once) whether it may
//!   see the screen.
//!
//! Apps don't depend on the broker: [`open`] uses it when it runs and opens
//! the app's own stream otherwise, with the same [`stream::Sink`].

pub mod broker;
pub mod client;
pub mod consent;
pub mod proto;

pub use client::{ConnectError, Connection, Control, Request};
pub use proto::{Cursor, Demand};

use std::time::{Duration, Instant};

use anyhow::Result;
use pellicle_capture::{outputs, portal, quirks, stream, tokens::TokenStore};

/// How an app's own stream is opened when no broker can share one.
#[derive(Clone, Debug)]
pub struct Own {
    /// The app's own restore tokens.
    pub tokens: TokenStore,
    /// Prefix for portal request handles.
    pub handle_prefix: String,
}

/// Which way frames are coming.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// Shared through the broker.
    Shared,
    /// The app's own stream, and why the broker wasn't used.
    Own(String),
}

/// Throttles an own stream to the requested demand.
struct Demanded<S> {
    sink: S,
    demand: Demand,
    last: Option<Instant>,
    pulled: bool,
}

impl<S: stream::Sink> stream::Sink for Demanded<S> {
    fn format(&mut self, info: Option<&stream::FormatInfo>) {
        self.sink.format(info)
    }
    fn wants(&mut self, arrived: Instant) -> bool {
        let take = match self.demand {
            Demand::Every => true,
            Demand::MaxRate(hz) => self
                .last
                .is_none_or(|t| (arrived - t).as_secs_f64() >= 0.9 / hz.max(1) as f64),
            Demand::LatestOnRequest => self.pulled,
        };
        take && self.sink.wants(arrived)
    }
    fn frame(&mut self, f: &stream::Frame<'_>) -> Result<()> {
        self.pulled = false;
        self.last = Some(f.arrived);
        self.sink.frame(f)
    }
    fn invalidate(&mut self, why: stream::Invalidate) {
        self.sink.invalidate(why)
    }
}

/// How long [`open`] waits for the broker before starting the app's own
/// stream (a first-time approval prompt can stay up much longer; the app
/// switches to the shared stream once approved).
pub const CONNECT_WAIT: Duration = Duration::from_secs(2);
/// How often an app on its own stream checks whether it can share instead.
pub const UPGRADE_EVERY: Duration = Duration::from_secs(10);

/// Capture through the broker when it runs and this app is approved, else
/// through the app's own portal session, never blocking on the broker:
///
/// - startup waits at most [`CONNECT_WAIT`] for the broker; a first-time
///   approval prompt stays up meanwhile and its answer is remembered;
/// - on its own stream, the app checks every [`UPGRADE_EVERY`] whether it can
///   share (a broker started later, or the user approved) and switches;
/// - if the shared stream ends (broker stopped, permission revoked), the app
///   carries on with its own stream;
/// - the own stream must show one whole monitor, [`Request::output`] when it
///   names one; otherwise `open` fails and forgets the saved permission, so
///   the next start asks again.
///
/// Each switch is reported to `on_route` and to the sink as
/// [`stream::Invalidate::Paused`]. `keep_going` runs at least every 100 ms;
/// return false to stop.
pub fn open<S: stream::Sink + 'static>(
    request: &Request,
    own: &Own,
    sink: S,
    mut on_route: impl FnMut(&Route),
    mut keep_going: impl FnMut(&mut S, &mut Control) -> bool,
) -> Result<S> {
    let mut sink = sink;
    let mut stopped = false;
    let mut first = true;
    loop {
        let shared = match client::connect(
            request,
            first,
            if first {
                CONNECT_WAIT
            } else {
                Duration::from_millis(500)
            },
        ) {
            Ok(c) => Ok(c),
            Err(e) => Err(e.to_string()),
        };
        first = false;
        let why = match shared {
            Ok(connection) => {
                on_route(&Route::Shared);
                let (back, result) = client::run(connection, sink, |s, c| {
                    let go = keep_going(s, c);
                    stopped = !go;
                    go
                });
                sink = back;
                match result {
                    Ok(()) if stopped => return Ok(sink),
                    Ok(()) => "the shared stream stopped".to_owned(),
                    Err(e) => format!("the shared stream ended: {e:#}"),
                }
            }
            Err(why) => why,
        };
        sink.invalidate(stream::Invalidate::Paused);
        on_route(&Route::Own(why));
        let (back, upgrade) = own_stream(request, own, sink, &mut keep_going)?;
        sink = back;
        if !upgrade {
            return Ok(sink);
        }
        sink.invalidate(stream::Invalidate::Paused);
    }
}

/// The app's own stream, until `keep_going` says stop (false) or the broker
/// will share (true).
fn own_stream<S: stream::Sink + 'static>(
    request: &Request,
    own: &Own,
    sink: S,
    keep_going: &mut impl FnMut(&mut S, &mut Control) -> bool,
) -> Result<(S, bool)> {
    let system = quirks::System::detect();
    let q = quirks::Table::load().resolve(&system);
    let token = own.tokens.file(&q.token_name);
    if !request.allow_picker && token.load()?.is_none() {
        anyhow::bail!(
            "no saved screen-sharing permission at {} and the picker is not allowed",
            token.path().display()
        );
    }
    let (session, remote) = portal::Session::open(&portal::Options {
        token: Some(token.clone()),
        cursor: match request.cursor {
            Cursor::Hidden => quirks::CursorMode::Hidden,
            Cursor::Embedded => quirks::CursorMode::Embedded,
            Cursor::Metadata => quirks::CursorMode::Metadata,
        },
        handle_prefix: own.handle_prefix.clone(),
    })?;
    // The grant must show one whole monitor (the requested one, if named).
    // A grant for anything else can never satisfy this request, so it is
    // forgotten: the next start asks again instead of reusing it.
    if let Err(e) = outputs::outputs()
        .and_then(|outs| outputs::match_stream(q.output_match, &outs, &session, &request.output))
    {
        drop(session);
        token.invalidate()?;
        return Err(e.context("the saved screen-sharing permission is for another source"));
    }
    let config = stream::Config {
        name: request.app.clone(),
        max_fps: request.max_fps,
        dmabuf: request.formats.clone(),
        shm: Vec::new(),
        wait_implicit: q.acquire_wait_needed,
        delivery: stream::Delivery::Newest,
        ..Default::default()
    };
    let demanded = Demanded {
        sink,
        demand: request.demand,
        last: None,
        pulled: false,
    };
    let mut control = Control::default();
    let mut upgrade = false;
    let mut checked = Instant::now();
    let socket = proto::socket_path();
    let (d, _) = stream::run(remote, session.target(), config, demanded, |d, _| {
        if session.closed() || !keep_going(&mut d.sink, &mut control) {
            return false;
        }
        if control.take_pull() {
            d.pulled = true;
        }
        if checked.elapsed() >= UPGRADE_EVERY {
            checked = Instant::now();
            // Only knock when a broker is listening; a probe never prompts
            // and never makes the broker start a stream.
            if socket.as_deref().is_some_and(|p| p.exists())
                && client::could_share(request, Duration::from_millis(200))
            {
                upgrade = true;
                return false;
            }
        }
        true
    })?;
    Ok((d.sink, upgrade))
}
