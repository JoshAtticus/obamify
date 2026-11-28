#![warn(clippy::all, rust_2018_idioms)]

mod app;
pub use app::ObamifyApp;
#[cfg(not(target_arch = "wasm32"))]
pub use app::video::cli_main as video_cli_main;
#[cfg(target_arch = "wasm32")]
pub use app::worker_entry;
