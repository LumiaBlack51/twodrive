//! Google desktop OAuth and Drive adapter. Secrets and protocol details stay here.
pub mod auth;
mod drive;
#[cfg(target_os = "linux")]
mod linux_proxy;
pub use drive::{GoogleDrive, GoogleError};
