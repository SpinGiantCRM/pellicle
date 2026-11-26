//! pellicle-broker: share one screen capture between apps.
//!
//!   pellicle-broker                     run the broker (e.g. as a user service)
//!   pellicle-broker status              which apps are watching
//!   pellicle-broker list                approved apps
//!   pellicle-broker allow PATH          approve a program without asking
//!   pellicle-broker allow --flatpak ID  approve a Flatpak app
//!   pellicle-broker revoke PATH | --flatpak ID
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use pellicle_broker::{broker, consent, proto};
use pellicle_capture::tokens::TokenStore;

fn identity(args: &[String]) -> Result<consent::Identity> {
    match args {
        [flag, id] if flag == "--flatpak" => Ok(consent::Identity::Flatpak(id.clone())),
        [path] => {
            let p = PathBuf::from(path);
            Ok(consent::Identity::Exe(p.canonicalize().unwrap_or(p)))
        }
        _ => bail!("expected PATH or --flatpak ID"),
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let allow = consent::AllowList::user().context("no config directory")?;
    let socket = proto::socket_path().context("XDG_RUNTIME_DIR is not set")?;
    match args.first().map(String::as_str) {
        None | Some("run") => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_env("PELLICLE_LOG")
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .with_writer(std::io::stderr)
                .init();
            if broker::status(&socket).is_ok() {
                bail!("a broker is already running at {}", socket.display());
            }
            let tokens = TokenStore::in_config_dir("pellicle/broker")?;
            tracing::info!("listening on {}", socket.display());
            broker::Broker::new(&socket, allow, tokens)?.serve()
        }
        Some("status") => {
            print!("{}", broker::status(&socket)?);
            Ok(())
        }
        Some("list") => {
            for e in allow.entries() {
                println!("{e}");
            }
            Ok(())
        }
        Some("allow") => {
            let who = identity(&args[1..])?;
            allow.allow(&who)?;
            println!("allowed {who}");
            Ok(())
        }
        Some("revoke") => {
            let who = identity(&args[1..])?;
            if allow.revoke(&who)? {
                println!("revoked {who}");
            } else {
                println!("{who} was not approved");
            }
            Ok(())
        }
        Some(other) => bail!("unknown command {other} (run, status, list, allow, revoke)"),
    }
}
