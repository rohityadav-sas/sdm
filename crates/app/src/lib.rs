slint::include_modules!();
pub mod app;
pub mod format;
pub mod host;
pub mod install;
pub mod ipc;
pub mod preview;
pub mod store;
pub mod sys;
pub mod tools;
pub mod update;
#[cfg(target_os = "linux")]
pub mod x11_sync;
pub mod ytdlp;

pub use app::{App, Config};
