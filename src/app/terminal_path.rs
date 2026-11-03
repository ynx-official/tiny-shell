use crate::terminal::{SftpUiState, directory_report::DirectoryReport};

pub(super) fn sftp_sync_path<'a>(
    report: &'a DirectoryReport,
    sftp: &SftpUiState,
) -> Option<&'a str> {
    if sftp.home_dir.is_empty() || (sftp.initial_terminal_cwd_synced && !sftp.follow_terminal_cwd) {
        return None;
    }
    report.resolved.as_deref()
}

pub(super) fn resolve_title_path(title: &str, home_dir: Option<&str>) -> Option<String> {
    const CWD_MARKERS: [&str; 2] = ["TINY_SHELL_CWD:", "ASHELL_CWD:"];
    let title = title.trim();
    let path_part = CWD_MARKERS
        .iter()
        .find_map(|marker| title.rsplit_once(marker).map(|(_, path)| path.trim()))
        .or_else(|| {
            title
                .match_indices(':')
                .rev()
                .map(|(index, _)| title[index + 1..].trim())
                .find(|candidate| looks_like_terminal_path(candidate))
        })
        .or_else(|| looks_like_terminal_path(title).then_some(title))?;

    let path_part = [" — ", " | "]
        .into_iter()
        .filter_map(|separator| path_part.split_once(separator).map(|(path, _)| path.trim()))
        .next()
        .unwrap_or(path_part);

    if path_part.starts_with('/') {
        Some(path_part.to_string())
    } else if path_part == "~" {
        home_dir.map(str::to_owned)
    } else if let Some(rest) = path_part.strip_prefix("~/") {
        let home = home_dir?.trim_end_matches('/');
        Some(format!("{home}/{rest}"))
    } else {
        None
    }
}

fn looks_like_terminal_path(candidate: &str) -> bool {
    candidate.starts_with('/') || candidate == "~" || candidate.starts_with("~/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_path_from_title(title: &str, home_dir: &str) -> Option<String> {
        resolve_title_path(title, Some(home_dir))
    }

    #[test]
    fn sftp_uses_the_reported_directory_and_honors_the_follow_toggle_after_initial_sync() {
        let mut report = DirectoryReport::default();
        report.resolved = Some("/srv/first".into());
        let mut sftp = SftpUiState::default();
        assert_eq!(sftp_sync_path(&report, &sftp), None);

        sftp.home_dir = "/home/user".into();
        assert_eq!(sftp_sync_path(&report, &sftp), Some("/srv/first"));
        sftp.initial_terminal_cwd_synced = true;
        report.resolved = Some("/srv/second".into());
        assert_eq!(sftp_sync_path(&report, &sftp), None);
        sftp.follow_terminal_cwd = true;
        assert_eq!(sftp_sync_path(&report, &sftp), Some("/srv/second"));
        report.forget_path();
        assert_eq!(sftp_sync_path(&report, &sftp), None);
    }

    #[test]
    fn parses_absolute_terminal_path() {
        assert_eq!(
            parse_path_from_title("user@host:/srv/app", "/home/user"),
            Some("/srv/app".to_string())
        );
    }

    #[test]
    fn expands_home_terminal_path() {
        assert_eq!(
            parse_path_from_title("TINY_SHELL_CWD:~/projects", "/home/user"),
            Some("/home/user/projects".to_string())
        );
    }

    #[test]
    fn parses_path_after_decorated_title_prefix() {
        assert_eq!(
            parse_path_from_title("ssh: user@host:/srv/app", "/home/user"),
            Some("/srv/app".to_string())
        );
    }

    #[test]
    fn strips_common_title_suffixes() {
        assert_eq!(
            parse_path_from_title("user@host:/srv/app — zsh", "/home/user"),
            Some("/srv/app".to_string())
        );
        assert_eq!(
            parse_path_from_title("~/projects | main", "/home/user"),
            Some("/home/user/projects".to_string())
        );
    }

    #[test]
    fn accepts_legacy_explicit_cwd_marker() {
        assert_eq!(
            parse_path_from_title("ASHELL_CWD:~/legacy", "/home/user"),
            Some("/home/user/legacy".to_string())
        );
    }

    #[test]
    fn rejects_titles_without_a_remote_path() {
        assert_eq!(parse_path_from_title("user@host", "/home/user"), None);
    }

    #[test]
    fn requires_a_reported_home_before_expanding_a_title_with_tilde() {
        assert_eq!(super::resolve_title_path("user@host:~/src", None), None);
        assert_eq!(
            super::resolve_title_path("user@host:/srv/~name", None).as_deref(),
            Some("/srv/~name")
        );
    }
}
