//! Select an active context using opaque recipient and route identities.
//! The adapter supplies focus events and verifies native paths and liveness.
use crate::management::Owner;
use std::collections::HashMap;
use svode_protocol::{ActiveProjectContext, ProjectAddress, ServerHello};

pub struct ActiveContexts<T> {
    contexts_by_window: HashMap<String, WindowContext<T>>,
    last_focused_window: Option<String>,
    fallback_context: Option<ActiveProjectContext>,
    revision: u64,
}

impl<T> Default for ActiveContexts<T> {
    fn default() -> Self {
        Self {
            contexts_by_window: HashMap::new(),
            last_focused_window: None,
            fallback_context: None,
            revision: 1,
        }
    }
}

struct WindowContext<T> {
    context: ActiveProjectContext,
    prepared: Option<PreparedContext<T>>,
}

struct PreparedContext<T> {
    project: ProjectAddress,
    route: T,
}

#[derive(Clone)]
pub struct Selection<T> {
    pub label: String,
    pub project: ProjectAddress,
    pub route: T,
    pub context: ActiveProjectContext,
}

impl<T> ActiveContexts<T> {
    fn advance(&mut self) {
        self.revision = self
            .revision
            .checked_add(1)
            .expect("active context revision exhausted");
    }

    fn selected(&self) -> Option<(&String, &WindowContext<T>)> {
        match self.last_focused_window.as_ref() {
            Some(label) => self.contexts_by_window.get_key_value(label),
            None => self.contexts_by_window.iter().next(),
        }
    }

    fn set_window(&mut self, label: String, entry: WindowContext<T>) {
        self.fallback_context = Some(entry.context.clone());
        self.contexts_by_window.insert(label.clone(), entry);
        self.last_focused_window = Some(label);
        self.advance();
    }

    fn remove_entry(&mut self, label: &str) {
        self.contexts_by_window.remove(label);
        self.fallback_context = self
            .contexts_by_window
            .values()
            .next()
            .map(|entry| entry.context.clone());
        self.advance();
    }

    pub fn set(&mut self, context: ActiveProjectContext) {
        self.fallback_context = Some(context);
        self.advance();
    }

    pub fn bind(
        &mut self,
        label: String,
        context: ActiveProjectContext,
        prepared: Option<(ProjectAddress, T)>,
    ) {
        self.set_window(
            label,
            WindowContext {
                context,
                prepared: prepared.map(|(project, route)| PreparedContext { project, route }),
            },
        );
    }

    pub fn clear(&mut self) {
        self.fallback_context = None;
        if let Some(label) = &self.last_focused_window {
            self.contexts_by_window.remove(label);
        }
        self.advance();
    }

    pub fn remove(&mut self, label: &str) {
        if self.last_focused_window.as_deref() == Some(label) {
            self.last_focused_window = None;
        }
        self.remove_entry(label);
    }

    pub fn focus(&mut self, label: String) {
        self.last_focused_window = Some(label);
        self.advance();
    }

    pub fn current(&self) -> Option<ActiveProjectContext> {
        self.selected()
            .map(|(_, entry)| entry.context.clone())
            .or_else(|| {
                self.last_focused_window
                    .is_none()
                    .then(|| self.fallback_context.clone())
                    .flatten()
            })
    }

    /// Keep a focused but unmapped window selected. Falling back to a
    /// different project would give an agent the wrong context.
    pub fn invalidate(&mut self, label: &str, native_focused: bool) {
        if native_focused && self.last_focused_window.is_none() {
            self.last_focused_window = Some(label.to_owned());
        }
        self.remove_entry(label);
    }

    pub fn refresh(&mut self, label: &str, matches: impl FnOnce(&T) -> bool) -> bool {
        if self.selected().is_some_and(|(selected, entry)| {
            selected == label
                && entry
                    .prepared
                    .as_ref()
                    .is_some_and(|prepared| matches(&prepared.route))
        }) {
            self.advance();
            true
        } else {
            false
        }
    }

    pub fn selection(&self) -> (u64, Option<Selection<T>>)
    where
        T: Clone,
    {
        let current = self.selected().and_then(|(label, entry)| {
            let prepared = entry.prepared.as_ref()?;
            Some(Selection {
                label: label.clone(),
                project: prepared.project.clone(),
                route: prepared.route.clone(),
                context: entry.context.clone(),
            })
        });
        (self.revision, current)
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }
}

impl<T> Selection<T> {
    /// Publication is allowed only on the same local owner and instance.
    pub fn admitted(
        &self,
        host: &ServerHello,
        route: &ProjectAddress,
        source: &ServerHello,
    ) -> bool {
        let owner = Owner::from_host(host);
        self.project == *route
            && owner.project(route).is_ok()
            && owner == Owner::from_host(source)
            && host.instance_id == source.instance_id
    }
}
