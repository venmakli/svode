//! Physical address conversion for the copy already selected by the client.

use super::RemoteProject;
use serde_json::Value;
use std::path::Path;
use svode_client::settings::Addresses;
use svode_protocol::RuntimeError;

// The catalogue presents projectPath without the verbatim prefix,
// but canonical owner and reference paths can still carry it. This
// is the host's syntax, even when the WebView runs on another OS.
fn drive_absolute(path: &str) -> bool {
    matches!(path.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
}
impl Addresses for RemoteProject {
    fn catalogue_path<'a>(&self, path: &'a str) -> &'a str {
        path.strip_prefix(r"\\?\")
            .filter(|rest| drive_absolute(rest))
            .unwrap_or(path)
    }

    fn decode_related(&self, value: &mut Value, kind: &str) -> Result<(), RuntimeError> {
        self.un_scope_related(value, kind)
    }
    fn repository(&self, value: &mut Value) {
        self.scope_repository(value)
    }
    fn local_agent_path(&self, path: &str) -> String {
        self.scope_local_agent_path(path)
    }
    fn host_artifact(&self, root: &str, path: &str) -> Result<String, RuntimeError> {
        self.scope_host_artifact(root, path)
    }
    fn absolute(&self, path: &str) -> bool {
        path.starts_with('/') || drive_absolute(path)
    }
    fn admits_catalogue(&self, path: &str, standalone: Option<&str>) -> bool {
        // A selected alias can differ from the canonical drive path.
        // Check both host spellings against the already admitted route.
        let admitted = |path: &str| {
            standalone.map_or_else(
                || self.is_root(Path::new(path)),
                |space| self.scope_local_agent_path(path) == space,
            )
        };
        admitted(path) || drive_absolute(path) && admitted(&format!(r"\\?\{path}"))
    }
}
