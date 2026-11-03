use alacritty_terminal::vte::{Parser, Perform};

use crate::session::directory_history::{MAX_PATH_BYTES, is_absolute_path};

#[derive(Default)]
pub(crate) struct DirectoryReport {
    parser: Parser,
    source: Option<DirectorySource>,
    has_osc7: bool,
    pub(crate) resolved: Option<String>,
}

#[derive(PartialEq, Eq)]
pub(crate) enum DirectorySource {
    Path(String),
    Title(String),
}

impl DirectoryReport {
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> bool {
        let mut latest = Latest::default();
        self.parser.advance(&mut latest, bytes);
        let Some(source) = latest.0 else {
            return false;
        };
        if matches!(source, DirectorySource::Path(_)) {
            self.has_osc7 = true;
        } else if self.has_osc7 {
            // A display title can arrive after the prompt's OSC 7 in a
            // different packet. Once available, prefer the explicit report.
            return false;
        }
        if self.source.as_ref() == Some(&source) {
            return false;
        }
        self.source = Some(source);
        true
    }

    pub(crate) fn source(&self) -> Option<&DirectorySource> {
        self.source.as_ref()
    }

    pub(crate) fn forget_path(&mut self) {
        self.source = None;
        self.resolved = None;
    }
}

#[derive(Default)]
struct Latest(Option<DirectorySource>);

impl Perform for Latest {
    fn osc_dispatch(&mut self, params: &[&[u8]], _: bool) {
        match params {
            [b"7", uri] => {
                if let Some(path) = file_uri_path(uri) {
                    self.0 = Some(DirectorySource::Path(path));
                }
            }
            [b"0" | b"2", titles @ ..] => {
                if !matches!(self.0, Some(DirectorySource::Path(_)))
                    && titles.iter().map(|part| part.len() + 1).sum::<usize>() <= MAX_PATH_BYTES
                    && let Ok(title) = String::from_utf8(titles.join(&b';'))
                {
                    self.0 = Some(DirectorySource::Title(title));
                }
            }
            _ => {}
        }
    }
}

fn file_uri_path(uri: &[u8]) -> Option<String> {
    let uri = uri.strip_prefix(b"file://")?;
    let mut encoded = &uri[uri.iter().position(|&byte| byte == b'/')?..];
    if encoded.len() > MAX_PATH_BYTES * 3 {
        return None;
    }
    let mut path = Vec::with_capacity(encoded.len());
    while let Some((&byte, rest)) = encoded.split_first() {
        if byte == b'%' {
            let mut decoded = [0];
            hex::decode_to_slice(rest.get(..2)?, &mut decoded).ok()?;
            path.push(decoded[0]);
            encoded = &rest[2..];
        } else {
            path.push(byte);
            encoded = rest;
        }
    }
    let path = String::from_utf8(path).ok()?;
    is_absolute_path(&path).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_remote_osc7_across_chunks_and_rejects_control_bytes() {
        let mut report = DirectoryReport::default();
        assert!(!report.feed(b"\x1b]7;file://remote/srv/My%"));
        assert!(report.feed(b"20Projects\x1b\\"));
        assert!(
            matches!(report.source(), Some(DirectorySource::Path(path)) if path == "/srv/My Projects")
        );
        assert!(!report.feed(b"\x1b]7;file://remote/srv/%0a\x07"));
        assert!(!report.feed(b"\x1b]7;file://remote/srv/%GG\x07"));
    }

    #[test]
    fn preserves_literal_semicolons_in_directory_titles() {
        let mut report = DirectoryReport::default();
        assert!(report.feed(b"\x1b]0;TINY_SHELL_CWD:/srv/a;b\x07"));
        assert!(
            matches!(report.source(), Some(DirectorySource::Title(title)) if title == "TINY_SHELL_CWD:/srv/a;b")
        );
    }

    #[test]
    fn title_cannot_replace_osc7_even_after_waiting_for_a_cd_result() {
        let mut report = DirectoryReport::default();
        assert!(report.feed(b"\x1b]7;file:///srv/first\x07"));
        assert!(!report.feed(b"\x1b]0;user@host:/wrong\x07"));
        assert!(
            matches!(report.source(), Some(DirectorySource::Path(path)) if path == "/srv/first")
        );

        report.forget_path();
        assert!(!report.feed(b"\x1b]2;user@host:/wrong\x07"));
        assert!(report.source().is_none());
        assert!(report.feed(b"\x1b]7;file:///srv/second\x07"));
        assert!(
            matches!(report.source(), Some(DirectorySource::Path(path)) if path == "/srv/second")
        );
    }

    #[cfg(unix)]
    #[test]
    fn bash_prompt_supplies_cwd_even_without_a_title_or_history_tools() -> anyhow::Result<()> {
        let output = std::process::Command::new("bash")
            .args([
                "--noprofile",
                "--norc",
                "-c",
                r#"
                    PROMPT_COMMAND=:
                    PATH=/nonexistent
                    load_hooks() { eval "${1#*builtin unset __tinyshell_profile}"; }
                    load_hooks "$1"
                    cd / || exit 1
                    for hook in "${PROMPT_COMMAND[@]}"; do eval "$hook"; done
                    PWD='/srv/My dir;100%/中'
                    for hook in "${PROMPT_COMMAND[@]}"; do eval "$hook"; done
                "#,
                "tiny-shell-directory-test",
                include_str!("../backend/ssh/command_history.bash"),
            ])
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut report = DirectoryReport::default();
        let (first, second) = output.stdout.split_at(b"\x1b]7;file:///\x07".len());
        assert!(report.feed(first));
        assert!(matches!(report.source(), Some(DirectorySource::Path(path)) if path == "/"));
        assert!(report.feed(second));
        assert!(
            matches!(report.source(), Some(DirectorySource::Path(path)) if path == "/srv/My dir;100%/中")
        );
        Ok(())
    }
}
