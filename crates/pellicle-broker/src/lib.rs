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
use pellicle_capture::{portal, quirks, stream, tokens::TokenStore};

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
    fn frame(&mut self, f: &stream::Frame<'_>) -> Result<()> {
        let take = match self.demand {
            Demand::Every => true,
            Demand::MaxRate(hz) => self
                .last
                .is_none_or(|t| (f.arrived - t).as_secs_f64() >= 0.9 / hz.max(1) as f64),
            Demand::LatestOnRequest => std::mem::take(&mut self.pulled),
        };
        if !take {
            return Ok(());
        }
        self.last = Some(f.arrived);
        self.sink.frame(f)
    }
    fn invalidate(&mut self, why: stream::Invalidate) {
        self.sink.invalidate(why)
    }
}

/// Capture through the broker if one runs and accepts, else through the
/// app's own portal session. Calls `on_route` once with the route chosen.
/// `keep_going` runs at least every 100 ms; return false to stop.
pub fn open<S: stream::Sink + 'static>(
    request: &Request,
    own: &Own,
    sink: S,
    on_route: impl FnOnce(&Route),
    mut keep_going: impl FnMut(&mut S, &mut Control) -> bool,
) -> Result<S> {
    let why = match client::connect(request, Duration::from_secs(90)) {
        Ok(connection) => {
            on_route(&Route::Shared);
            return client::run(connection, sink, keep_going);
        }
        Err(e) => e.to_string(),
    };
    on_route(&Route::Own(why));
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
        token: Some(token),
        cursor: match request.cursor {
            Cursor::Hidden => quirks::CursorMode::Hidden,
            Cursor::Embedded => quirks::CursorMode::Embedded,
            Cursor::Metadata => quirks::CursorMode::Metadata,
        },
        handle_prefix: own.handle_prefix.clone(),
    })?;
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
    let (d, _) = stream::run(remote, session.target(), config, demanded, |d, _| {
        let go = !session.closed() && keep_going(&mut d.sink, &mut control);
        if control.take_pull() {
            d.pulled = true;
        }
        go
    })?;
    Ok(d.sink)
}
