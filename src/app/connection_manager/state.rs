use std::collections::{BTreeSet, HashSet};

use crate::session::{
    config::{ConfigStore, ConnectionType, DeletedConnectionGroup, DeletedSession, Session},
    connection_catalog::{self, ConnectionSortKey},
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ConnectionNodeId {
    Group(String),
    Session(String),
    DeletedGroup(String),
    DeletedSession(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionSort {
    Name,
    Host,
    User,
    LastUsed,
}

impl From<ConnectionSort> for ConnectionSortKey {
    fn from(value: ConnectionSort) -> Self {
        match value {
            ConnectionSort::Name => Self::Name,
            ConnectionSort::Host => Self::Host,
            ConnectionSort::User => Self::User,
            ConnectionSort::LastUsed => Self::LastUsed,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ConnectionTreeNode {
    Group {
        id: ConnectionNodeId,
        name: String,
        depth: usize,
        expanded: bool,
    },
    Session {
        id: ConnectionNodeId,
        session_id: String,
        depth: usize,
    },
    DeletedGroup {
        id: ConnectionNodeId,
        name: String,
        depth: usize,
    },
    DeletedSession {
        id: ConnectionNodeId,
        session: Box<Session>,
        depth: usize,
    },
}

impl ConnectionTreeNode {
    pub(crate) fn id(&self) -> &ConnectionNodeId {
        match self {
            Self::Group { id, .. }
            | Self::Session { id, .. }
            | Self::DeletedGroup { id, .. }
            | Self::DeletedSession { id, .. } => id,
        }
    }

    pub(crate) fn depth(&self) -> usize {
        match self {
            Self::Group { depth, .. }
            | Self::Session { depth, .. }
            | Self::DeletedGroup { depth, .. }
            | Self::DeletedSession { depth, .. } => *depth,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ConnectionManagerState {
    pub query: String,
    pub show_deleted: bool,
    pub sort: ConnectionSort,
    pub descending: bool,
    pub selected: Option<ConnectionNodeId>,
    pub expanded: HashSet<String>,
    previous_expanded: Option<HashSet<String>>,
}

impl Default for ConnectionManagerState {
    fn default() -> Self {
        Self {
            query: String::new(),
            show_deleted: false,
            sort: ConnectionSort::Name,
            descending: false,
            selected: None,
            expanded: HashSet::new(),
            previous_expanded: None,
        }
    }
}

impl ConnectionManagerState {
    /// Navigate visible rows only; filtering or collapsing may invalidate the old selection.
    pub(crate) fn select_relative(
        &mut self,
        nodes: &[ConnectionTreeNode],
        backwards: bool,
    ) -> Option<usize> {
        if nodes.is_empty() {
            self.selected = None;
            return None;
        }
        let current = nodes
            .iter()
            .position(|node| Some(node.id()) == self.selected.as_ref());
        let index = match current {
            Some(index) if backwards => index.saturating_sub(1),
            Some(index) => (index + 1).min(nodes.len() - 1),
            None => 0,
        };
        self.selected = Some(nodes[index].id().clone());
        Some(index)
    }

    pub fn set_query(&mut self, query: String) -> bool {
        let query = query.trim().to_lowercase();
        if query == self.query {
            return false;
        }
        let was_empty = self.query.is_empty();
        let is_empty = query.is_empty();
        if was_empty != is_empty {
            if is_empty {
                if let Some(previous) = self.previous_expanded.take() {
                    self.expanded = previous;
                }
            } else {
                self.previous_expanded = Some(self.expanded.clone());
            }
        }
        self.query = query;
        true
    }

    pub fn toggle_deleted(&mut self) {
        self.show_deleted = !self.show_deleted;
    }

    pub fn toggle_group(&mut self, group: &str) {
        if !self.expanded.remove(group) {
            self.expanded.insert(group.to_string());
        }
    }

    pub fn select(&mut self, node: ConnectionNodeId) {
        self.selected = Some(node);
    }

    pub(super) fn ssh_nodes(&self, config: &ConfigStore) -> Vec<ConnectionTreeNode> {
        let sessions: Vec<_> = config
            .sessions()
            .iter()
            .filter(|session| session.connection_type == ConnectionType::Ssh)
            .filter(|session| {
                session_matches(session, &self.query)
                    || session.port.to_string().contains(&self.query)
                    || session
                        .group
                        .as_ref()
                        .is_some_and(|group| group.to_lowercase().contains(&self.query))
            })
            .cloned()
            .collect();
        // Keep ancestors of matching SSH sessions, including collapsed ones.
        // A group containing only RDP sessions is not an SSH destination.
        let mut paths = BTreeSet::new();
        for session in &sessions {
            let mut path = session.group.as_deref();
            while let Some(group) = path {
                if !paths.insert(group) {
                    break;
                }
                path = group.rsplit_once('/').map(|(parent, _)| parent);
            }
        }
        let mut groups = config
            .connection_groups()
            .iter()
            .filter(|group| paths.remove(group.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        // Imports can carry a session path without a separate group entry.
        // Preserve configured ordering first, then synthesize any missing paths.
        groups.extend(paths.into_iter().map(str::to_owned));
        self.session_nodes(&groups, sessions)
    }

    pub fn visible_nodes(&self, config: &ConfigStore) -> Vec<ConnectionTreeNode> {
        let groups = visible_groups(config.connection_groups(), config.sessions(), &self.query);
        let sessions = config
            .sessions()
            .iter()
            .filter(|session| session_matches(session, &self.query))
            .cloned()
            .collect();
        let mut nodes = self.session_nodes(&groups, sessions);
        if self.show_deleted {
            append_deleted_nodes(
                &mut nodes,
                config.deleted_connection_groups(),
                config.deleted_sessions(),
            );
        }
        nodes
    }

    fn session_nodes(
        &self,
        groups: &[String],
        mut sessions: Vec<Session>,
    ) -> Vec<ConnectionTreeNode> {
        connection_catalog::sort_sessions(&mut sessions, self.sort.into(), self.descending);
        let mut nodes = Vec::new();
        for group in groups.iter().filter(|group| group_depth(group) == 0) {
            self.append_group(&mut nodes, group, groups, &sessions);
        }
        for session in sessions.iter().filter(|session| session.group.is_none()) {
            nodes.push(ConnectionTreeNode::Session {
                id: ConnectionNodeId::Session(session.id.clone()),
                session_id: session.id.clone(),
                depth: 0,
            });
        }
        nodes
    }

    fn append_group(
        &self,
        nodes: &mut Vec<ConnectionTreeNode>,
        group: &str,
        groups: &[String],
        sessions: &[Session],
    ) {
        let depth = group_depth(group);
        let expanded = if self.query.is_empty() {
            self.expanded.contains(group)
        } else {
            true
        };
        nodes.push(ConnectionTreeNode::Group {
            id: ConnectionNodeId::Group(group.to_string()),
            name: group_name(group),
            depth,
            expanded,
        });
        if !expanded {
            return;
        }
        let prefix = format!("{group}/");
        for child in groups.iter().filter(|candidate| {
            candidate.starts_with(&prefix) && !candidate[prefix.len()..].contains('/')
        }) {
            self.append_group(nodes, child, groups, sessions);
        }
        for session in sessions
            .iter()
            .filter(|session| session.group.as_deref() == Some(group))
        {
            nodes.push(ConnectionTreeNode::Session {
                id: ConnectionNodeId::Session(session.id.clone()),
                session_id: session.id.clone(),
                depth: depth + 1,
            });
        }
    }
}

fn visible_groups(groups: &[String], sessions: &[Session], query: &str) -> Vec<String> {
    if query.is_empty() {
        return groups.to_vec();
    }

    let mut result = groups
        .iter()
        .filter(|group| connection_catalog::group_matches_query(group, sessions, query))
        .cloned()
        .collect::<Vec<_>>();
    result.sort_by_key(|group| (group_depth(group), group.to_lowercase()));
    result
}

fn append_deleted_nodes(
    nodes: &mut Vec<ConnectionTreeNode>,
    groups: &[DeletedConnectionGroup],
    sessions: &[DeletedSession],
) {
    for group in groups {
        nodes.push(ConnectionTreeNode::DeletedGroup {
            id: ConnectionNodeId::DeletedGroup(group.name.clone()),
            name: group.name.clone(),
            depth: 0,
        });
        for session in &group.sessions {
            nodes.push(ConnectionTreeNode::DeletedSession {
                id: ConnectionNodeId::DeletedSession(session.id.clone()),
                session: Box::new(session.clone()),
                depth: 1,
            });
        }
    }
    for session in sessions {
        nodes.push(ConnectionTreeNode::DeletedSession {
            id: ConnectionNodeId::DeletedSession(session.session.id.clone()),
            session: Box::new(session.session.clone()),
            depth: 0,
        });
    }
}

fn session_matches(session: &Session, query: &str) -> bool {
    query.is_empty()
        || session.name.to_lowercase().contains(query)
        || session.host.to_lowercase().contains(query)
        || session.user.to_lowercase().contains(query)
}

fn group_depth(group: &str) -> usize {
    group.split('/').count().saturating_sub(1)
}

fn group_name(group: &str) -> String {
    group.rsplit('/').next().unwrap_or(group).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_connect_navigation_handles_groups_boundaries_and_empty_results() {
        let mut config = ConfigStore::in_memory();
        config.add_connection_group("prod".to_string());
        config.upsert(session("local", None));
        let mut state = ConnectionManagerState::default();
        let nodes = state.visible_nodes(&config);
        assert_eq!(state.select_relative(&nodes, false), Some(0));
        assert_eq!(state.selected, Some(ConnectionNodeId::Group("prod".into())));
        assert_eq!(state.select_relative(&nodes, false), Some(1));
        assert_eq!(
            state.selected,
            Some(ConnectionNodeId::Session("local".into()))
        );
        assert_eq!(state.select_relative(&nodes, false), Some(1));
        assert_eq!(state.select_relative(&nodes, true), Some(0));
        assert_eq!(state.select_relative(&[], false), None);
        assert_eq!(state.selected, None);
    }

    #[test]
    fn quick_connect_navigation_recovers_when_search_hides_selection() {
        let mut config = ConfigStore::in_memory();
        config.upsert(session("alpha", None));
        config.upsert(session("beta", None));
        let mut state = ConnectionManagerState {
            selected: Some(ConnectionNodeId::Session("alpha".into())),
            ..Default::default()
        };
        state.set_query("beta".into());
        assert_eq!(
            state.select_relative(&state.visible_nodes(&config), false),
            Some(0)
        );
        assert_eq!(
            state.selected,
            Some(ConnectionNodeId::Session("beta".into()))
        );
    }

    fn session(name: &str, group: Option<&str>) -> Session {
        let mut value =
            Session::password("host".to_string(), 22, "user".to_string(), String::new());
        value.id = name.to_string();
        value.name = name.to_string();
        value.group = group.map(str::to_string);
        value
    }

    #[test]
    fn proxy_picker_shows_only_ssh_groups_and_searches_hidden_descendants() {
        let mut config = ConfigStore::in_memory();
        for group in ["Fleet", "Fleet/West", "Desktops", "Empty"] {
            config.add_connection_group(group.into());
        }
        let mut ssh = session("Gateway", Some("Fleet/West"));
        ssh.host = "relay.example.test".into();
        ssh.port = 2208;
        ssh.user = "operator".into();
        config.upsert(ssh);
        config.upsert(session("Ungrouped", None));
        let mut rdp = session("RDP", Some("Desktops"));
        rdp.connection_type = crate::session::config::ConnectionType::Rdp;
        config.upsert(rdp);
        let mut tree = ConnectionManagerState::default();
        let collapsed = tree.ssh_nodes(&config);
        assert_eq!(collapsed.len(), 2);
        assert_eq!(*collapsed[0].id(), ConnectionNodeId::Group("Fleet".into()));
        assert_eq!(
            *collapsed[1].id(),
            ConnectionNodeId::Session("Ungrouped".into())
        );
        tree.toggle_group("Fleet");
        for query in ["gateway", "WEST", "relay.example", "OPERator", "2208"] {
            tree.set_query(query.to_owned());
            let visible = tree.ssh_nodes(&config);
            assert_eq!(visible.len(), 3, "{query}");
            assert_eq!(
                *visible[2].id(),
                ConnectionNodeId::Session("Gateway".into())
            );
        }
        tree.set_query("RDP".into());
        assert!(tree.ssh_nodes(&config).is_empty());
        assert!(
            tree.visible_nodes(&config)
                .iter()
                .any(|n| *n.id() == ConnectionNodeId::Session("RDP".into()))
        );
        tree.set_query(String::new());
        assert!(tree.expanded.contains("Fleet"));
        assert!(!tree.expanded.contains("Fleet/West"));
    }

    #[test]
    fn proxy_picker_keeps_saved_ssh_even_if_a_group_was_omitted_on_import() {
        let mut config = ConfigStore::in_memory();
        config.upsert(session("gateway", Some("Imported/Office")));
        let mut tree = ConnectionManagerState::default();
        tree.set_query("gateway".into());
        let ids = tree
            .ssh_nodes(&config)
            .into_iter()
            .map(|n| n.id().clone())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                ConnectionNodeId::Group("Imported".into()),
                ConnectionNodeId::Group("Imported/Office".into()),
                ConnectionNodeId::Session("gateway".into()),
            ]
        );
        assert!(config.connection_groups().is_empty());
    }

    #[test]
    fn search_keeps_matching_ancestor_and_expands_it() {
        let mut config = ConfigStore::in_memory();
        config.add_connection_group("prod".to_string());
        config.add_connection_group("prod/eu".to_string());
        config.upsert(session("database", Some("prod/eu")));
        let mut state = ConnectionManagerState::default();
        state.set_query("database".to_string());
        let nodes = state.visible_nodes(&config);
        assert!(
            matches!(nodes[0], ConnectionTreeNode::Group { ref id, expanded: true, .. } if id == &ConnectionNodeId::Group("prod".to_string()))
        );
        assert!(nodes.iter().any(|node| matches!(node, ConnectionTreeNode::Session { session_id, .. } if session_id == "database")));
    }

    #[test]
    fn clearing_search_restores_expansion_state() {
        let mut state = ConnectionManagerState::default();
        state.expanded.insert("prod".to_string());
        state.set_query("db".to_string());
        state.expanded.clear();
        state.set_query(String::new());
        assert!(state.expanded.contains("prod"));
    }

    #[test]
    fn whitespace_only_search_restores_collapsed_and_expanded_groups() {
        let mut state = ConnectionManagerState::default();
        state.expanded.insert("prod".into());
        state.set_query("gateway".into());
        state.expanded.clear();
        state.set_query("   ".into());
        assert!(state.expanded.contains("prod"));
    }

    #[test]
    fn deleted_group_projection_keeps_its_session_snapshot() {
        let mut config = ConfigStore::in_memory();
        config.add_connection_group("prod".to_string());
        config.upsert(session("database", Some("prod")));
        assert!(config.soft_delete_connection_group("prod"));

        let state = ConnectionManagerState {
            show_deleted: true,
            ..ConnectionManagerState::default()
        };
        let nodes = state.visible_nodes(&config);

        assert!(nodes.iter().any(|node| matches!(
            node,
            ConnectionTreeNode::DeletedSession { session, depth: 1, .. }
                if session.id == "database" && session.name == "database"
        )));
    }
}
