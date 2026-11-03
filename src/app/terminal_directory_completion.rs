use std::{collections::HashSet, time::Duration};

use gpui::Context;
use rust_i18n::t;
use uuid::Uuid;

use crate::{
    session::directory_history::{self, MAX_PATH_BYTES, Scope, is_absolute_path},
    sftp::{SftpHandle, join_remote, normalize_remote_directory_path, shell_quote},
    terminal::directory_report::DirectorySource,
};

use super::{TinyShell, terminal_completion::TerminalCompletionCandidate};

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LookupKey {
    pub(crate) parent: Option<String>,
    pub(crate) sftp: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DirectoryLookup {
    pub(crate) key: LookupKey,
    id: Uuid,
    pub(crate) history: Vec<String>,
    pub(crate) directories: Vec<String>,
}

impl DirectoryLookup {
    pub(crate) fn new(key: LookupKey) -> Self {
        Self {
            key,
            id: Uuid::new_v4(),
            history: Vec::new(),
            directories: Vec::new(),
        }
    }
}

pub(crate) struct CdQuery {
    directory: String,
    name: String,
    home_relative: bool,
}

impl CdQuery {
    pub(crate) fn parse(line: &str) -> Option<Self> {
        let raw = line
            .trim_start_matches(' ')
            .strip_prefix("cd ")?
            .trim_start_matches(' ');
        let home_relative = raw.starts_with("~/");
        let argument = literal_prefix(raw)?;
        if argument.starts_with('-') || (raw.starts_with('~') && !home_relative) {
            return None;
        }
        let directory_len = argument.rfind('/').map_or(0, |index| index + 1);
        Some(Self {
            directory: argument[..directory_len].to_owned(),
            name: argument[directory_len..].to_owned(),
            home_relative,
        })
    }

    fn parent(&self, cwd: Option<&str>, home: Option<&str>) -> Option<String> {
        let directory = if self.directory.starts_with('/') {
            self.directory.clone()
        } else if self.home_relative {
            join_remote(home?, self.directory.strip_prefix("~/")?)
        } else {
            join_remote(cwd?, &self.directory)
        };
        let mut parts = Vec::new();
        for part in directory.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                _ => parts.push(part),
            }
        }
        Some(format!("/{}", parts.join("/")))
    }

    pub(crate) fn candidates(
        &self,
        lookup: &DirectoryLookup,
        limit: usize,
    ) -> Vec<TerminalCompletionCandidate> {
        let parent = lookup.key.parent.as_deref();
        let mut seen = HashSet::new();
        let current = lookup.directories.iter().filter_map(|name| {
            if !valid_name(name)
                || !name.starts_with(&self.name)
                || (name.starts_with('.') && !self.name.starts_with('.'))
            {
                return None;
            }
            let full_path = join_remote(parent?, name);
            let path = if self.home_relative {
                full_path.clone()
            } else {
                format!("{}{name}", self.directory)
            };
            Some((
                full_path,
                path,
                t!("terminal_completion_current_directory").to_string(),
            ))
        });
        let history = lookup.history.iter().filter_map(|path| {
            let matches = if self.directory.is_empty() {
                path.rsplit('/')
                    .next()
                    .is_some_and(|name| name.starts_with(&self.name))
            } else {
                let prefix = join_remote(parent?, &self.name);
                path.starts_with(&prefix)
            };
            (matches && is_absolute_path(path)).then(|| {
                (
                    path.clone(),
                    path.clone(),
                    t!("terminal_completion_directory_history").to_string(),
                )
            })
        });
        current
            .chain(history)
            .filter(|(full_path, _, _)| seen.insert(full_path.clone()))
            .take(limit)
            .map(|(_, path, label)| {
                // A literal directory such as "-" would otherwise be a cd operand with special meaning.
                let path = if path.starts_with('-') {
                    format!("./{path}")
                } else {
                    path
                };
                let argument = if path
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
                {
                    path
                } else {
                    shell_quote(&path)
                };
                TerminalCompletionCandidate {
                    command: format!("cd {argument}"),
                    label,
                    matched_prefix_bytes: "cd ".len(),
                }
            })
            .collect()
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= MAX_PATH_BYTES
        && !name.contains('/')
        && !name.chars().any(char::is_control)
}

/// Decode one (possibly unfinished) literal shell word. Expansions and command
/// operators belong to the remote shell, so they never trigger a line rewrite.
fn literal_prefix(input: &str) -> Option<String> {
    if input.len() > MAX_PATH_BYTES || input.chars().any(char::is_control) {
        return None;
    }
    let mut value = String::new();
    let mut chars = input.chars();
    let mut quote = None;
    while let Some(character) = chars.next() {
        match (quote, character) {
            (Some(delimiter), c) if delimiter == c => quote = None,
            (Some('\''), c) => value.push(c),
            (None, c @ ('\'' | '"')) => quote = Some(c),
            (None, '\\') => value.push(chars.next()?),
            (Some('"'), '\\') => {
                let escaped = chars.next()?;
                if !matches!(escaped, '"' | '\\' | '$' | '\u{60}') {
                    value.push('\\');
                }
                value.push(escaped);
            }
            (None | Some('"'), '$' | '\u{60}' | '!') => return None,
            (
                None,
                ';' | '|' | '&' | '<' | '>' | '(' | ')' | '*' | '?' | '[' | ']' | '{' | '}' | '#',
            ) => return None,
            (None, c) if c.is_whitespace() => return None,
            (_, c) => value.push(c),
        }
    }
    Some(value)
}

impl TinyShell {
    pub(super) fn observe_terminal_directory(&mut self, tab_id: &str, cx: &mut Context<Self>) {
        let home = self.terminal_directory_home(tab_id).map(str::to_owned);
        let Some(tab) = self
            .terminal_tab_mut(tab_id)
            .filter(|tab| !tab.is_alternate_screen())
        else {
            return;
        };
        let (Some(report), Some(session)) = (&mut tab.directory_report, &tab.session) else {
            return;
        };
        let path = match report.source() {
            Some(DirectorySource::Path(path)) => Some(path.clone()),
            Some(DirectorySource::Title(title)) => {
                super::terminal_path::resolve_title_path(title, home.as_deref())
            }
            None => None,
        }
        .filter(|path| is_absolute_path(path))
        .map(normalize_remote_directory_path);
        if report.resolved != path {
            report.resolved.clone_from(&path);
            if let Some(path) = path {
                let scope = Scope::for_session(session);
                let time = chrono::Utc::now();
                self.runtime.spawn_blocking(move || {
                    if directory_history::record(&scope, path, time).is_err() {
                        tracing::warn!("could not save SSH directory history");
                    }
                });
            }
        }
        if self.preferred_terminal_tab_id().as_deref() == Some(tab_id) {
            self.refresh_terminal_directory_completion(tab_id, cx);
            self.sync_sftp_to_terminal_tab(tab_id);
        }
    }

    fn terminal_directory_home(&self, tab_id: &str) -> Option<&str> {
        let group = self.workspace().group_id_for_tab(tab_id)?;
        let sftp = self.tab_group(&group)?.sftp.as_ref()?;
        sftp.home_confirmed.then_some(&sftp.home_dir)
    }

    pub(crate) fn refresh_terminal_directory_completion(
        &mut self,
        tab_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(query) = self
            .terminal_completions
            .get(tab_id)
            .and_then(|state| state.cd_query())
        else {
            return;
        };
        let Some(tab) = self
            .terminal_tab(tab_id)
            .filter(|tab| tab.connected && !tab.is_alternate_screen())
        else {
            return;
        };
        let Some(session) = &tab.session else {
            return;
        };
        let home = self.terminal_directory_home(tab_id);
        let cwd = tab
            .directory_report
            .as_ref()
            .and_then(|report| report.resolved.as_deref());
        let cwd_known = cwd.is_some();
        let parent = query.parent(cwd, home);
        let sftp = self
            .workspace()
            .group_id_for_tab(tab_id)
            .filter(|group| {
                self.tab_group(group)
                    .and_then(|group| group.sftp.as_ref())
                    .is_some_and(|sftp| !sftp.home_dir.is_empty())
            })
            .and_then(|group| self.sftp_handles.get(&group))
            .cloned();
        let key = LookupKey {
            parent,
            sftp: sftp.as_ref().map(|handle| handle.connection_id),
        };
        let scope = Scope::for_session(session);
        let Some(state) = self.terminal_completions.get_mut(tab_id) else {
            return;
        };
        if state
            .directory_lookup
            .as_ref()
            .is_some_and(|lookup| lookup.key == key)
        {
            state.refresh_directories();
            return;
        }
        tracing::debug!(
            cwd_known,
            parent_known = key.parent.is_some(),
            sftp_ready = key.sftp.is_some(),
            "SSH directory completion lookup"
        );
        let lookup = DirectoryLookup::new(key);
        let id = lookup.id;
        let parent = lookup.key.parent.clone();
        state.directory_lookup = Some(lookup);
        state.refresh_directories();

        let read = self
            .runtime
            .spawn_blocking(move || directory_history::load(&scope));
        let owner = tab_id.to_owned();
        cx.spawn(async move |this, cx| {
            let history = read.await.ok().and_then(Result::ok).unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                this.apply_directory_lookup(&owner, id, |lookup| lookup.history = history, cx);
            });
        })
        .detach();
        if let (Some(sftp), Some(parent)) = (sftp, parent) {
            self.request_terminal_directories(tab_id, id, sftp, parent, cx);
        }
    }

    fn request_terminal_directories(
        &self,
        tab_id: &str,
        id: Uuid,
        sftp: SftpHandle,
        parent: String,
        cx: &mut Context<Self>,
    ) {
        let Some(response) = sftp.completion_directories(parent) else {
            tracing::debug!("SSH directory completion could not queue the SFTP request");
            return;
        };
        let read = self.runtime.spawn(async move {
            tokio::time::timeout(LOOKUP_TIMEOUT, response)
                .await
                .ok()
                .and_then(Result::ok)
        });
        let owner = tab_id.to_owned();
        cx.spawn(async move |this, cx| {
            if let Ok(Some(directories)) = read.await {
                tracing::debug!(
                    directories = directories.len(),
                    "SSH directory completion SFTP reply"
                );
                let _ = this.update(cx, |this, cx| {
                    this.apply_directory_lookup(
                        &owner,
                        id,
                        |lookup| lookup.directories = directories,
                        cx,
                    );
                });
            } else {
                tracing::debug!("SSH directory completion SFTP request failed or timed out");
            }
        })
        .detach();
    }

    fn apply_directory_lookup(
        &mut self,
        tab_id: &str,
        id: Uuid,
        apply: impl FnOnce(&mut DirectoryLookup),
        cx: &mut Context<Self>,
    ) {
        let active = self.preferred_terminal_tab_id().as_deref() == Some(tab_id)
            && self
                .terminal_tab(tab_id)
                .is_some_and(|tab| tab.connected && !tab.is_alternate_screen());
        let sftp_connection = self
            .workspace()
            .group_id_for_tab(tab_id)
            .and_then(|group| self.sftp_handles.get(&group))
            .map(|handle| handle.connection_id);
        let Some(state) = self.terminal_completions.get_mut(tab_id) else {
            return;
        };
        let Some(lookup) = state
            .directory_lookup
            .as_mut()
            .filter(|lookup| lookup.id == id)
        else {
            return;
        };
        if !active
            || lookup
                .key
                .sftp
                .is_some_and(|id| Some(id) != sftp_connection)
        {
            state.directory_lookup = None;
            state.dismiss();
            if active {
                cx.notify();
            }
            return;
        }
        apply(lookup);
        state.refresh_directories();
        tracing::debug!(
            candidates = state.candidates().len(),
            "SSH directory completion applied"
        );
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_literal_path_prefixes_and_quotes_the_entire_selected_argument() {
        let query = CdQuery::parse("cd \"My P").unwrap();
        assert_eq!(query.parent(Some("/srv"), None).as_deref(), Some("/srv"));
        let mut lookup = DirectoryLookup::new(LookupKey {
            parent: Some("/srv".into()),
            sftp: None,
        });
        lookup.directories = vec!["My Projects'; echo unsafe".into(), "My Projects\n".into()];
        let candidates = query.candidates(&lookup, 6);
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].command,
            "cd 'My Projects'\"'\"'; echo unsafe'"
        );
        assert!(CdQuery::parse("cd a && echo hi").is_none());
        assert!(CdQuery::parse("cd $HOME").is_none());
        assert!(CdQuery::parse("cd --").is_none());
        assert!(CdQuery::parse("CD pro").is_none());
    }

    #[test]
    fn resolves_nested_parents_for_relative_absolute_and_home_paths() {
        for (line, parent) in [
            ("cd ./packages/pr", "/srv/app/packages"),
            ("cd ../pr", "/srv"),
            ("cd /var/log/", "/var/log"),
            ("cd ~/test/", "/home/dev/test"),
            ("cd '~/test/", "/srv/app/~/test"),
        ] {
            let query = CdQuery::parse(line).unwrap();
            assert_eq!(
                query.parent(Some("/srv/app"), Some("/home/dev")).as_deref(),
                Some(parent)
            );
        }
    }
}
