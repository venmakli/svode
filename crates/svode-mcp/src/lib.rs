pub mod agent;
pub mod cli;
pub mod control;
mod headless;
pub mod protocol;
mod stdio;

pub const MCP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub use svode_tools::host::MCP_PROJECT_PATH_ENV;
pub const MCP_ROUTINE_CALLER_TOKEN_ENV: &str = svode_tools::host::ROUTINE_CALLER_TOKEN_ENV;
