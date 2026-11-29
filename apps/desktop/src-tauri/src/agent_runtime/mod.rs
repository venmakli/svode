//! Maps native webviews to clients of the shared agent host.

pub mod commands;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use svode_agents::host::sessions::{AgentClientId, AgentSessionHost};
use tauri::{AppHandle, Manager};

#[derive(Default)]
pub(crate) struct WebviewClients(Mutex<HashMap<String, AgentClientId>>);

impl WebviewClients {
    pub(crate) fn client(&self, host: &AgentSessionHost, label: &str) -> AgentClientId {
        let mut clients = self.0.lock().unwrap();
        *clients
            .entry(label.to_string())
            .or_insert_with(|| host.open_client())
    }
}

pub(crate) fn release_webview(app: &AppHandle, label: &str) {
    let clients = app.state::<WebviewClients>();
    let client = clients.0.lock().unwrap().remove(label);
    if let Some(client) = client {
        app.state::<Arc<AgentSessionHost>>().release_client(client);
    }
}
