//! Screen capture through xdg-desktop-portal and PipeWire, without a GPU
//! stack: frames arrive as DMA-BUF planes (or shared memory) with their
//! sync handled, and the consumer imports them however it likes (Vulkan,
//! EGL, CUDA...).
//!
//! ```no_run
//! use pellicle_capture::{portal, stream, tokens::TokenStore};
//!
//! struct Count(u64);
//! impl stream::Sink for Count {
//!     fn frame(&mut self, f: &stream::Frame<'_>) -> anyhow::Result<()> {
//!         self.0 += 1;
//!         println!("{}x{} {:?}", f.info.width, f.info.height, f.buffer);
//!         Ok(())
//!     }
//! }
//!
//! # fn main() -> anyhow::Result<()> {
//! let system = pellicle_quirks::System::detect();
//! let quirks = pellicle_quirks::Table::load().resolve(&system);
//! let tokens = TokenStore::in_config_dir("my-app")?;
//! let (session, remote) = portal::Session::open(&portal::Options {
//!     token: Some(tokens.file(&quirks.token_name)),
//!     ..Default::default()
//! })?;
//! let config = stream::Config { max_fps: 30, ..Default::default() };
//! let (count, stats) = stream::run(remote, session.target(), config, Count(0), |_, s| {
//!     !session.closed() && s.frames < 100
//! })?;
//! # Ok(()) }
//! ```

pub mod cpu;
pub mod outputs;
pub mod portal;
pub mod stream;
pub mod sync;
pub mod tokens;

pub use pellicle_quirks as quirks;
