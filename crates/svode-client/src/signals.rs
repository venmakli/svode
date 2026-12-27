//! Signal routing is keyed by the admitted address, never by a path in
//! evidence. The adapter projects only fields needed by its renderer.

use svode_protocol::{ProjectAddress, RequestAddress, SignalNotification};

#[derive(Debug, Eq, PartialEq)]
pub enum Route {
    Retire,
    Refresh,
    Web,
    Host,
    Repository,
    Actors,
    AgentActors,
    Context,
    Process,
    Project,
    Lfs,
    Assets,
    Git,
    Space,
    Attachments,
    Membership,
}

pub fn route(
    project: &ProjectAddress,
    own_home: bool,
    external: bool,
    notification: &SignalNotification,
) -> Option<Route> {
    let SignalNotification::Changed { address, name, .. } = notification else {
        return Some(Route::Refresh);
    };
    let project_scope = match address {
        RequestAddress::Host => {
            return match name.as_str() {
                "agents:enabled-changed"
                | "agents:custom-changed"
                | "mcp:status-changed"
                | "app-settings:variables-changed"
                    if !own_home =>
                {
                    Some(Route::Host)
                }
                "git-identity:global-changed" if !own_home && !external => Some(Route::Host),
                "git:repository-access-changed" => Some(Route::Repository),
                _ => None,
            };
        }
        RequestAddress::Project { project: selected } if selected == project => true,
        RequestAddress::Space {
            project: selected, ..
        } if selected == project => false,
        _ => return None,
    };
    Some(match name.as_str() {
        "project:retired" if project_scope => Route::Retire,
        "content:web-changed" if project_scope => Route::Web,
        "actors:invalidated" => Route::Actors,
        "agent-actors:invalidated" => Route::AgentActors,
        "agent-context:changed" | "routines:invalidated" => Route::Context,
        "app-process:changed" if project_scope => Route::Process,
        "navigation:changed" | "personal-view:changed" if project_scope => Route::Project,
        "space:lfs_state_changed" if project_scope => Route::Lfs,
        "space:assets_changed" => Route::Assets,
        "git:committed" | "git:auto-version" | "git:sync-state" | "git:publication"
        | "space:dirty" | "space:synced" => Route::Git,
        "spaces:list_changed" | "space:added" | "space:removed" | "space:status_changed"
            if project_scope =>
        {
            Route::Membership
        }
        "attachments:invalidated" if !project_scope => Route::Attachments,
        _ if !project_scope => Route::Space,
        _ => return None,
    })
}

pub const HOME: [&str; 6] = [
    "projects:changed",
    "app-settings:variables-changed",
    "git-identity:global-changed",
    "agents:custom-changed",
    "agents:enabled-changed",
    "mcp:status-changed",
];

pub fn home(notification: &SignalNotification) -> &[&str] {
    match notification {
        SignalNotification::Refresh => &HOME,
        SignalNotification::Changed {
            address: RequestAddress::Host,
            name,
            evidence,
        } if evidence.is_null() => HOME
            .iter()
            .position(|key| key == name)
            .map_or(&[], |index| &HOME[index..=index]),
        _ => &[],
    }
}
