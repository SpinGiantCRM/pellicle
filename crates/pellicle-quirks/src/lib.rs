//! Compositor, portal and driver quirks, kept as data.
//!
//! Screen capture on Linux depends on how each compositor and driver behaves:
//! whether explicit sync works, whether the requested frame rate is
//! honoured, which cursor modes exist, how outputs are named, whether the
//! colours have been verified. pellicle keeps that knowledge in one table
//! instead of `if`s spread through apps:
//!
//! - a built-in table ships with the crate ([`BUILTIN`]);
//! - users and packagers add or replace entries in
//!   `$XDG_CONFIG_HOME/pellicle/quirks.toml` ([`Table::load`]), so widening a
//!   verified version range after a re-test needs no rebuild;
//! - an unknown system gets the safest assumptions ([`Quirks::default`]).
//!
//! ```no_run
//! let system = pellicle_quirks::System::detect();
//! let quirks = pellicle_quirks::Table::load().resolve(&system);
//! if !quirks.colour_contract_verified {
//!     eprintln!("colours unverified on {:?}", system.compositor);
//! }
//! ```

pub mod detect;
mod table;
pub mod version;

pub use detect::{Compositor, Family, System};
pub use table::{
    BUILTIN, CursorMode, LoadError, OutputMatch, Quirks, RateBehaviour, Table, override_path,
};
pub use version::Version;
