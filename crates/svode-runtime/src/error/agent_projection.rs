use svode_tools::error::ToolError;

use super::AppError;

impl From<AppError> for ToolError {
    fn from(error: AppError) -> Self {
        // An access refusal keeps the typed evidence and next step of the
        // shared mapping.
        if let AppError::RepositoryAccessDenied {
            repository_id,
            status,
            reason,
            ..
        } = error
        {
            return svode_core::git::GitError::RepositoryAccessDenied {
                repository_id,
                status,
                reason,
            }
            .into();
        }
        if matches!(error, AppError::AppProjectNotOpen) {
            return Self::new("APP_PROJECT_NOT_OPEN", error.to_string())
                .with_evidence("hint", "Open the project in Svode, then retry.".into());
        }
        let code = match &error {
            AppError::FileNotFound(_) => "FILE_NOT_FOUND",
            AppError::FileAlreadyExists(_) => "FILE_ALREADY_EXISTS",
            AppError::SpaceNotFound(_) => "SPACE_NOT_FOUND",
            AppError::SpaceCreationUnconfirmed => "OPERATION_OUTCOME_UNKNOWN",
            AppError::PathNotAccessible(_) => "PATH_NOT_ACCESSIBLE",
            AppError::GitNotFound => "GIT_NOT_FOUND",
            AppError::GitCommandFailed(_) | AppError::GitSyncFailed(_) => "GIT_COMMAND_FAILED",
            AppError::GitConflict(_) | AppError::GitConflictMarkers { .. } => "GIT_CONFLICT",
            AppError::GitAuthRequired(_) => "GIT_AUTH_REQUIRED",
            AppError::RepositoryAccessDenied { .. } => "REPOSITORY_ACCESS_DENIED",
            AppError::GitNoRemote => "GIT_NO_REMOTE",
            AppError::PageWriteRecovery { .. } => "PAGE_WRITE_RECOVERY_FAILED",
            AppError::DocumentNameConflict(_) => "PAGE_NAME_CONFLICT",
            AppError::TitleRenameRequired { .. } => "TITLE_RENAME_REQUIRED",
            AppError::UnsupportedRenameTarget { .. } => "UNSUPPORTED_RENAME_TARGET",
            AppError::UnsupportedMoveParent { .. } => "UNSUPPORTED_MOVE_PARENT",
            AppError::PathInOtherSpace { .. } => "PATH_IN_OTHER_SPACE",
            AppError::Index(_) => "INDEX_ERROR",
            AppError::Db(_) => "DATABASE_ERROR",
            _ => "SVODE_ERROR",
        };
        Self::new(code, error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfirmed_space_is_not_a_business_refusal() {
        assert_eq!(
            ToolError::from(AppError::SpaceCreationUnconfirmed).code,
            "OPERATION_OUTCOME_UNKNOWN"
        );
        assert!(matches!(
            svode_protocol::RuntimeError::from(AppError::SpaceCreationUnconfirmed),
            svode_protocol::RuntimeError::OperationOutcomeUnknown
        ));
    }

    #[test]
    fn a_path_of_another_space_has_stable_business_code() {
        let error = ToolError::from(AppError::PathInOtherSpace {
            path: "eng/Spec.md".to_string(),
            space_id: "eng".to_string(),
        });

        assert_eq!(error.code, "PATH_IN_OTHER_SPACE");
        assert!(error.message.contains("Space eng"));
    }

    #[test]
    fn repository_access_denial_has_stable_business_code() {
        let error = ToolError::from(AppError::RepositoryAccessDenied {
            repository_id: "repo".to_string(),
            status: "read_only".to_string(),
            reason: "none".to_string(),
            blockers: Vec::new(),
        });

        assert_eq!(error.code, "REPOSITORY_ACCESS_DENIED");
        assert!(error.message.contains("status=read_only"));
        assert_eq!(error.evidence["status"], "read_only");
        assert!(error.evidence.contains_key("hint"));
    }
}
