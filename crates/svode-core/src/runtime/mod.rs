//! Tauri-free runtime of one explicitly selected Project: the session that
//! owns its runtime handles and the device-local settings of the install.

pub mod device;
pub mod identity;
pub mod session;
pub mod session_origin;
