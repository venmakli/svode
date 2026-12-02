pub mod source;

use serde::Serialize;
use svode_core::attachments::format::AttachmentAvailability;
use svode_core::page::identity::SourceShape;

use crate::Address;
use crate::error::AppError;
use crate::registry::operations;

operations! {
    capability Attachments;
    trait AttachmentOperations {
        List => attachments_list(project_path: String, space_id: Option<String>,
          owner_path: Option<String>, branch_path: Option<String>)
          -> AttachmentsSnapshot, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Page,
    Collection,
    App,
    Directory,
    Document,
    Media,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentItem {
    pub key: String,
    pub path: String,
    pub source_shape: SourceShape,
    pub kind: AttachmentKind,
    pub content_path: Option<String>,
    pub owner_path: Option<String>,
    pub source_path: String,
    pub has_app: bool,
    pub has_children: bool,
    pub icon: Option<String>,
    pub format: String,
    pub availability: AttachmentAvailability,
    pub display_name: String,
    pub modified: String,
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentSourceDiagnostic {
    pub code: &'static str,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentOwnerIdentity {
    pub project_path: String,
    pub space_id: Option<String>,
    pub space_path: String,
    pub owner_path: String,
    pub repository_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentsSnapshot {
    pub owner: AttachmentOwnerIdentity,
    pub generation: String,
    pub items: Vec<AttachmentItem>,
    pub diagnostics: Vec<AttachmentSourceDiagnostic>,
}

impl<T: crate::pages::operations_host::PageHost> AttachmentOperations for T {
    async fn attachments_list(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: Option<String>,
        branch_path: Option<String>,
    ) -> Result<AttachmentsSnapshot, AppError> {
        let owner = source::resolve_attachment_owner(
            std::path::Path::new(&project_path),
            space_id.as_deref(),
            owner_path.as_deref(),
        )?;
        match branch_path {
            Some(path) => source::list_attachment_branch(owner, &path).await,
            None => source::list_registered_owner(owner).await,
        }
    }
}
