//! Spare Room: lend a measured, sandboxed part of a Windows PC to someone you trust.
//!
//! * `spare-room-lend` runs on the PC that is shared. It decides and enforces everything.
//! * `spare-room-use` runs on the borrower's PC. It holds the machine's disk and opens it.
pub mod disk;
pub mod gateway;
pub mod grant;
#[cfg(windows)]
pub mod host;
pub mod link;
pub mod log;
#[cfg(windows)]
pub mod machine;
#[cfg(windows)]
pub mod sandbox;
pub mod scene;
pub mod screen;
#[cfg(windows)]
pub mod tray;
#[cfg(windows)]
pub mod ui;
