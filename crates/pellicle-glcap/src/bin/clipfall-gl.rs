//! Runs a program with Clipfall's OpenGL capture shim preloaded, when
//! Clipfall's game policy allows recording it:
//!
//! ```text
//! clipfall-gl %command%            # Steam launch options
//! clipfall-gl <program> [args...]  # anything else (or a launcher's wrapper command)
//! ```
//!
//! The decision is the Vulkan layer's (`pellicle_gamecap::policy`): Steam
//! games unless switched off or on the anti-cheat list, enabled Flatpak
//! games, programs on the allow list, or `CLIPFALL_CAPTURE=1`. Nothing is
//! preloaded when it says no, or with `CLIPFALL_CAPTURE_DISABLE=1`.

use std::ffi::{OsStr, OsString};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

use pellicle_gamecap::policy::{self, Decision, Who};

/// The shims beside this program (or in `../lib`, as in the release bundle):
/// 64-bit, then 32-bit. The loader skips the one that doesn't match a
/// process, with a warning on stderr, as with Steam's own overlay.
fn shims() -> Vec<PathBuf> {
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    else {
        return Vec::new();
    };
    [dir.clone(), dir.join("../lib")]
        .iter()
        .map(|d| {
            ["libclipfall_glcap.so", "libclipfall_glcap32.so"]
                .iter()
                .map(|n| d.join(n))
                .filter(|p| p.is_file())
                .collect::<Vec<_>>()
        })
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

/// `/proc/<pid>/comm` of the program once it runs: its file name, cut to 15 bytes.
fn comm_of(program: &OsStr) -> String {
    let name = Path::new(program)
        .file_name()
        .unwrap_or(program)
        .as_encoded_bytes();
    String::from_utf8_lossy(&name[..name.len().min(15)]).into_owned()
}

fn why_not(program: &OsStr) -> Option<String> {
    if std::env::var("CLIPFALL_CAPTURE_DISABLE").is_ok_and(|v| v.trim() == "1") {
        return Some("CLIPFALL_CAPTURE_DISABLE=1".into());
    }
    let who = Who {
        exe: comm_of(program),
        ..Who::current()
    };
    match policy::decide(&who, &policy::Local::load(), policy::forced_by_env()) {
        Decision::Record => None,
        Decision::Skip(r) => Some(r),
    }
}

/// `LD_PRELOAD` with the shims appended (after anything already there).
fn preload(existing: Option<OsString>, shims: &[PathBuf]) -> OsString {
    let mut v = existing.unwrap_or_default();
    for s in shims {
        if !v.is_empty() {
            v.push(":");
        }
        v.push(s);
    }
    v
}

fn main() {
    let mut args = std::env::args_os().skip(1);
    let Some(program) = args.next() else {
        eprintln!("usage: clipfall-gl <program> [args...]   (Steam: clipfall-gl %command%)");
        std::process::exit(2);
    };
    let mut cmd = std::process::Command::new(&program);
    cmd.args(args);
    match why_not(&program) {
        None => {
            let shims = shims();
            if shims.is_empty() {
                eprintln!("clipfall-gl: the capture library isn't next to clipfall-gl");
            } else {
                cmd.env(
                    "LD_PRELOAD",
                    preload(std::env::var_os("LD_PRELOAD"), &shims),
                );
            }
        }
        Some(reason) => eprintln!("clipfall-gl: not capturing: {reason}"),
    }
    let err = cmd.exec();
    eprintln!("clipfall-gl: {}: {err}", program.to_string_lossy());
    std::process::exit(127);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comm_is_the_file_name_cut_to_15_bytes() {
        assert_eq!(comm_of(OsStr::new("/usr/bin/java")), "java");
        assert_eq!(
            comm_of(OsStr::new("./a-very-long-game-name.x86_64")),
            "a-very-long-gam"
        );
    }

    #[test]
    fn preload_keeps_what_was_there() {
        let s = [PathBuf::from("/l/a.so"), PathBuf::from("/l/b.so")];
        assert_eq!(preload(None, &s), "/l/a.so:/l/b.so");
        assert_eq!(preload(Some("x.so".into()), &s[..1]), "x.so:/l/a.so");
    }
}
