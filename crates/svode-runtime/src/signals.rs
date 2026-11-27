use serde::Serialize;
use svode_tools::host::ContentRelocation;

use crate::Capability;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum FileChange {
    #[serde(rename = "file:created")]
    Created,
    #[serde(rename = "file:changed")]
    Changed,
    #[serde(rename = "file:deleted")]
    Deleted,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSignal {
    pub space: String,
    pub path: String,
    pub kind: &'static str,
    pub is_dir: bool,
    pub parent_path: String,
    pub affects_tree: bool,
    pub affects_metadata: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_nonce: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum RelocationSignal {
    Started {
        space: String,
    },
    Finished {
        space: String,
        relocations: Vec<ContentRelocation>,
    },
}

/// Change evidence identifies sources so clients can reload them or follow
/// their relocation. The signal never contains a source's data.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Signal {
    File {
        name: FileChange,
        payload: FileSignal,
    },
    Relocation {
        name: &'static str,
        payload: RelocationSignal,
    },
}

impl Signal {
    pub fn relocation(space: String, relocations: Option<&[ContentRelocation]>) -> Self {
        Self::Relocation {
            name: "content:relocation",
            payload: match relocations {
                None => RelocationSignal::Started { space },
                Some(relocations) => RelocationSignal::Finished {
                    space,
                    relocations: relocations.to_vec(),
                },
            },
        }
    }

    pub fn capability(&self) -> Capability {
        Capability::Pages
    }

    pub fn space(&self) -> &str {
        match self {
            Self::File { payload, .. } => &payload.space,
            Self::Relocation { payload, .. } => match payload {
                RelocationSignal::Started { space } | RelocationSignal::Finished { space, .. } => {
                    space
                }
            },
        }
    }
}
