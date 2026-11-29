use crate::agent_sessions::catalog::AgentSession;
use svode_agents::identity::{IdentityNamespace, SessionKey};
use svode_agents::registry::AdapterRuntimeRegistry;
use svode_core::agent_adapters::AgentId;

/// Writer-registry key of a session a Sessions source reports: terminal
/// sessions carry the agent's native session id.
pub fn native_writer_key(agent: &AgentId, source_session_id: &str) -> SessionKey {
    SessionKey {
        agent: agent.as_str().to_string(),
        namespace: IdentityNamespace::Native,
        session_id: source_session_id.to_string(),
    }
}

/// Catalogue id of a session: its agent and native id; an ACP id without
/// equality evidence and the id of an IDE chat keep their own namespaces, so
/// they never meet a native record of the same agent.
pub fn catalog_session_id(agent: &AgentId, key: &SessionKey) -> String {
    match key.namespace {
        IdentityNamespace::Native => format!("{}:{}", agent.as_str(), key.session_id),
        IdentityNamespace::Acp => format!("{}:acp:{}", agent.as_str(), key.session_id),
        IdentityNamespace::Ide => format!("{}:ide:{}", agent.as_str(), key.session_id),
    }
}

/// The runtime key of a catalogue record, recovered from its id, under the
/// native id the agent continues it under; none for an IDE chat, which no
/// runtime of the agent opens.
pub(crate) fn catalog_session_key(session: &AgentSession) -> Option<SessionKey> {
    [IdentityNamespace::Native, IdentityNamespace::Acp]
        .into_iter()
        .map(|namespace| SessionKey {
            agent: session.source.as_str().to_string(),
            namespace,
            session_id: session.source_session_id.clone(),
        })
        .find(|key| catalog_session_id(&session.source, key) == session.id)
        .map(|key| SessionKey {
            session_id: session.resume_id().to_string(),
            ..key
        })
}

/// The command that continues a session in its agent's terminal by native
/// id, in the agent profile whose store holds it, when the agent's
/// description has one (Stage 10 `07` N6).
pub fn terminal_resume_argv(
    agent: &AgentId,
    source_session_id: &str,
    profile: Option<&str>,
) -> Option<Vec<String>> {
    let builtin = agent.builtin()?;
    let mut argv = vec![builtin.executable().to_string()];
    if let Some(profile) = profile {
        argv.extend(AdapterRuntimeRegistry.terminal_profile_args(builtin, profile)?);
    }
    argv.extend(AdapterRuntimeRegistry.terminal_resume_args(builtin, source_session_id)?);
    Some(argv)
}
