//! Start the native recorder, buffer a few seconds, save, report the file.
//!   cargo run -p pellicle-recorder --example smoke -- TOKEN_FILE OUT_DIR
use pellicle_recorder::config::RecorderEvent;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber_init();
    let a: Vec<String> = std::env::args().collect();
    let cfg = pellicle_recorder::config::RecorderConfig {
        app: pellicle_recorder::config::AppIdentity {
            id: "pellicle-smoke".into(),
            name: "pellicle smoke".into(),
            ignore_audio_apps: Vec::new(),
        },
        native_monitors: "one".into(),
        native_window: Vec::new(),
        native_window_title: String::new(),
        games_off: Vec::new(),
        games_force: Vec::new(),
        games_allow: Vec::new(),
        fps: 60,
        buffer_memory_mb: 0,
        spill_dir: String::new(),
        codec: "av1".into(),
        profile: "balanced".into(),
        encoder_advanced: Default::default(),
        buffer_secs: 60,
        audio_sources: {
            use pellicle_recorder::config::AudioSource;
            let voice = std::env::var_os("SMOKE_VOICE").is_some();
            let mut s = vec![AudioSource::of(if voice { "all" } else { "game" })];
            if std::env::var_os("SMOKE_MIC").is_some() {
                s.push(AudioSource::of("mic"));
            }
            s
        },
        native_source: std::env::var("SMOKE_SOURCE").unwrap_or_else(|_| "screen".into()),
        games_flatpak: std::env::var("SMOKE_FLATPAK").ok().into_iter().collect(),
        games_flatpak_force: std::env::var("SMOKE_FLATPAK_FORCE")
            .ok()
            .into_iter()
            .collect(),
        native_encoder: std::env::var("SMOKE_ENCODER").unwrap_or_else(|_| "auto".into()),
        native_device: std::env::var("SMOKE_DEVICE").unwrap_or_default(),
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rec =
        pellicle_recorder::NativeReplay::start(&cfg, a[1].as_ref(), a[2].as_ref(), tx).await?;
    let secs: u64 = std::env::var("SMOKE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(14);
    let save: u32 = std::env::var("SMOKE_SAVE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
    println!("buffered {:.1} s", rec.buffered_secs());
    rec.save(Some(save))?;
    match tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv()).await {
        Ok(Some(RecorderEvent::Saved(p))) => println!("saved {}", p.display()),
        other => println!("no save event: {other:?}"),
    }
    rec.stop().await;
    println!("stopped");
    Ok(())
}

fn tracing_subscriber_init() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("info"))
        .with_writer(std::io::stderr)
        .init();
}
