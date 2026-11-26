//! Open a screen-cast stream, count frames for a while, print what arrived.
//!
//!   cargo run -p pellicle-capture --example probe -- [options]
//!
//! Options:
//!   --tokens DIR       token directory (default: ~/.config/pellicle-probe)
//!   --seconds N        how long to run (default 10)
//!   --fps N            maximum rate to request (default 60)
//!   --every            hand over every buffer instead of the newest
//!   --modifier 0xHEX   offer DMA-BUF BGRA with this modifier (repeatable);
//!                      without it, shared memory is offered
//!   --allow-picker     allow the portal picker when there is no token
//!
//! Without a saved token the desktop shows its screen picker; the probe
//! refuses to do that unless --allow-picker is given, so it never opens a
//! dialog on an unattended desktop. Uses its own token directory: never
//! another app's (tokens are single use).
use std::time::{Duration, Instant};

use pellicle_capture::{portal, stream, tokens::TokenStore};

#[derive(Default)]
struct Probe {
    first: Option<Instant>,
    last: Option<Instant>,
    frames: u64,
    waits: Duration,
    invalidations: Vec<stream::Invalidate>,
    buffers: std::collections::HashSet<stream::BufferId>,
}

impl stream::Sink for Probe {
    fn format(&mut self, info: Option<&stream::FormatInfo>) {
        match info {
            Some(i) => println!("format: {i:?}"),
            None => println!("format cleared"),
        }
    }
    fn frame(&mut self, f: &stream::Frame<'_>) -> anyhow::Result<()> {
        self.first.get_or_insert(f.arrived);
        self.last = Some(f.arrived);
        self.frames += 1;
        self.waits += f.sync_wait;
        if let Some(b) = f.buffer {
            self.buffers.insert(b);
        }
        Ok(())
    }
    fn invalidate(&mut self, why: stream::Invalidate) {
        self.invalidations.push(why);
    }
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut tokens = None;
    let mut seconds = 10u64;
    let mut fps = 60u32;
    let mut every = false;
    let mut modifiers = Vec::new();
    let mut allow_picker = false;
    while let Some(a) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| anyhow::anyhow!("{a} needs a value"))
        };
        match a.as_str() {
            "--tokens" => tokens = Some(TokenStore::new(value()?)),
            "--seconds" => seconds = value()?.parse()?,
            "--fps" => fps = value()?.parse()?,
            "--every" => every = true,
            "--modifier" => {
                let v = value()?;
                modifiers.push(u64::from_str_radix(v.trim_start_matches("0x"), 16)?);
            }
            "--allow-picker" => allow_picker = true,
            other => anyhow::bail!("unknown option {other}"),
        }
    }
    let tokens = match tokens {
        Some(t) => t,
        None => TokenStore::in_config_dir("pellicle-probe")?,
    };

    let system = pellicle_quirks::System::detect();
    let quirks = pellicle_quirks::Table::load().resolve(&system);
    println!("system: {:?}", system.compositor);
    println!("quirks applied: {:?}", quirks.applied);
    let token = tokens.file(&quirks.token_name);
    if token.load()?.is_none() && !allow_picker {
        anyhow::bail!(
            "no saved permission at {}; run with --allow-picker while you are at the desktop",
            token.path().display()
        );
    }

    let (session, remote) = portal::Session::open(&portal::Options {
        token: Some(token),
        handle_prefix: "pellicle_probe".into(),
        ..Default::default()
    })?;
    println!(
        "stream: node {} serial {:?} size {:?} position {:?} mapping_id {:?}",
        session.node, session.serial, session.size, session.position, session.mapping_id
    );
    let config = stream::Config {
        name: "pellicle-probe".into(),
        max_fps: fps,
        dmabuf: if modifiers.is_empty() {
            Vec::new()
        } else {
            vec![(stream::PixelFormat::Bgra, modifiers)]
        },
        wait_implicit: quirks.acquire_wait_needed,
        delivery: if every {
            stream::Delivery::Every
        } else {
            stream::Delivery::Newest
        },
        ..Default::default()
    };
    let started = Instant::now();
    let (probe, stats) = stream::run(
        remote,
        session.target(),
        config,
        Probe::default(),
        |_, _| !session.closed() && started.elapsed() < Duration::from_secs(seconds),
    )?;
    let span = match (probe.first, probe.last) {
        (Some(a), Some(b)) if b > a => (b - a).as_secs_f64(),
        _ => 0.0,
    };
    println!("stats: {stats:?}");
    println!(
        "delivered {:.1}/s over {span:.1} s; {} distinct buffers; mean sync wait {:.3} ms; invalidations {:?}",
        if span > 0.0 {
            (probe.frames.saturating_sub(1)) as f64 / span
        } else {
            0.0
        },
        probe.buffers.len(),
        if probe.frames > 0 {
            probe.waits.as_secs_f64() * 1000.0 / probe.frames as f64
        } else {
            0.0
        },
        probe.invalidations
    );
    Ok(())
}
