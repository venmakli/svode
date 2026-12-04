//! Local terminal evidence and Routine adapter for the repository turn service.

use std::path::Path;

use svode_core::git::versions::turns::TurnWrap;
use tauri::AppHandle;

use super::delivery::service;

pub(crate) async fn routine_began(
    app: &AppHandle,
    repository: &Path,
) -> Result<
    (
        String,
        Option<svode_core::git::version_context::VersionWork>,
    ),
    crate::error::AppError,
> {
    let key = format!(
        "routine:{}",
        ulid::Ulid::new().to_string().to_ascii_lowercase()
    );
    let git = service(app);
    let work =
        svode_core::git::version_context::VersionWork::current().or_else(|| git.local_turn_work());
    let begin = async {
        git.prepare_turn(repository, None).await?;
        git.begin_turn(repository, &key, TurnWrap::Version).await;
        Ok::<_, crate::error::AppError>(())
    };
    match &work {
        Some(work) => work.scope(begin).await?,
        None => begin.await?,
    }
    Ok((key, work))
}
