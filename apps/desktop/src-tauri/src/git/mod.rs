pub mod access;
pub mod commands;
pub mod dates;
pub mod delivery;
mod state;
pub(crate) mod turns;

pub use state::GitState;

pub(crate) fn require_cli(
    state: &GitState,
) -> Result<svode_core::git::cli::GitCli, crate::AppError> {
    state.require_cli()
}
