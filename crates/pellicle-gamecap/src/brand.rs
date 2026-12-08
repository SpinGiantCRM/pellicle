//! The names an app's game capture goes by, fixed when it is built.
//!
//! The capture layer and GL shim run inside games, where no app can hand
//! them settings, so the app chooses their names at build time with these
//! environment variables (set for every crate it builds, e.g. in its
//! `.cargo/config.toml` `[env]` table, and for the layer build too):
//!
//! | Variable                     | Default      | Used for                                    |
//! |------------------------------|--------------|---------------------------------------------|
//! | `PELLICLE_BRAND`             | `pellicle`   | log prefixes, the GL shim's library name    |
//! | `PELLICLE_BRAND_DIR`         | the brand    | folder under the runtime/config/data dirs   |
//! | `PELLICLE_BRAND_ENV`         | `PELLICLE`   | prefix of the runtime environment variables |
//! | `PELLICLE_BRAND_ENV_ALIASES` | (none)       | older prefixes still read, comma-separated  |
//!
//! The recorder side (which links this crate too) must be built with the same
//! values, or games look for a socket the recorder isn't listening on.
//!
//! Runtime variables, as `<ENV>_<suffix>`: `CAPTURE=1` records regardless of
//! policy, `CAPTURE_DISABLE=1` keeps the layer and shim out, `LAYER_LOG=<file>`
//! is a debug log, and `RUNTIME_DIR`/`DATA_DIR`/`CONFIG_DIR` move an instance's
//! folders (a test instance's, say).

use std::ffi::OsString;

/// The app's short name (`PELLICLE_BRAND`).
pub const NAME: &str = match option_env!("PELLICLE_BRAND") {
    Some(v) => v,
    None => "pellicle",
};

/// The folder name under `$XDG_RUNTIME_DIR`, the config and data dirs
/// (`PELLICLE_BRAND_DIR`).
pub const DIR: &str = match option_env!("PELLICLE_BRAND_DIR") {
    Some(v) => v,
    None => NAME,
};

/// Prefix of the runtime environment variables (`PELLICLE_BRAND_ENV`).
pub const ENV: &str = match option_env!("PELLICLE_BRAND_ENV") {
    Some(v) => v,
    None => "PELLICLE",
};

/// Older prefixes still read after [`ENV`] (`PELLICLE_BRAND_ENV_ALIASES`).
pub const ENV_ALIASES: &str = match option_env!("PELLICLE_BRAND_ENV_ALIASES") {
    Some(v) => v,
    None => "",
};

/// `<ENV>_<suffix>`, the name to document and to set.
pub fn var(suffix: &str) -> String {
    format!("{ENV}_{suffix}")
}

/// Every name `<prefix>_<suffix>` is read under: [`ENV`] first, then the
/// aliases.
pub fn var_names(suffix: &str) -> Vec<String> {
    std::iter::once(ENV)
        .chain(ENV_ALIASES.split(',').map(str::trim))
        .filter(|p| !p.is_empty())
        .map(|p| format!("{p}_{suffix}"))
        .collect()
}

/// The first of [`var_names`] that is set and not empty.
pub fn var_os(suffix: &str) -> Option<OsString> {
    var_names(suffix)
        .iter()
        .find_map(|k| std::env::var_os(k).filter(|v| !v.is_empty()))
}

/// Whether the variable is `1` (spaces ignored).
pub fn flag(suffix: &str) -> bool {
    var_os(suffix).is_some_and(|v| v.to_str().is_some_and(|v| v.trim() == "1"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_prefix() {
        assert_eq!(var("CAPTURE"), format!("{ENV}_CAPTURE"));
        assert_eq!(var_names("X")[0], format!("{ENV}_X"));
        assert_eq!(
            var_names("X").len(),
            1 + ENV_ALIASES
                .split(',')
                .filter(|p| !p.trim().is_empty())
                .count()
        );
    }
}
