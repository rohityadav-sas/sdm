slint::include_modules!();
pub mod app;
pub mod format;
pub mod host;
pub mod indicator;
pub mod install;
pub mod ipc;
pub mod store;
pub mod sys;
pub mod tools;
pub mod update;
pub mod ytdlp;

pub use app::{App, Config};
