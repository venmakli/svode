//! Login shell snapshots for Svode processes. Nothing is written back to
//! the host environment.

mod login;
mod path;
#[cfg(not(windows))]
mod shell;

pub use login::LoginEnvironment;
pub use path::ProcessPath;
#[cfg(not(windows))]
pub use shell::login_shell;
