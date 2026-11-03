use alacritty_terminal::vte::{Parser, Perform};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use uuid::Uuid;

pub(crate) const MAX_COMMAND_BYTES: usize = 4096;

pub(crate) struct Capture {
    nonce: String,
    parser: Parser,
}

impl Capture {
    pub(crate) fn new() -> Self {
        Self {
            nonce: Uuid::new_v4().simple().to_string(),
            parser: Parser::new(),
        }
    }

    pub(crate) fn nonce(&self) -> &str {
        &self.nonce
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut reports = Reports {
            nonce: self.nonce.as_bytes(),
            commands: Vec::new(),
        };
        self.parser.advance(&mut reports, bytes);
        reports.commands
    }
}

struct Reports<'a> {
    nonce: &'a [u8],
    commands: Vec<String>,
}

impl Perform for Reports<'_> {
    fn osc_dispatch(&mut self, params: &[&[u8]], _: bool) {
        let [b"633", b"TinyShellHistory", nonce, encoded] = params else {
            return;
        };
        if *nonce != self.nonce || encoded.len() > MAX_COMMAND_BYTES.div_ceil(3) * 4 {
            return;
        }
        if let Ok(bytes) = STANDARD.decode(encoded)
            && bytes.len() <= MAX_COMMAND_BYTES
            && let Ok(command) = String::from_utf8(bytes)
            && !command.trim().is_empty()
            && !command
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            self.commands.push(command);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(nonce: &str, command: &str) -> Vec<u8> {
        format!(
            "\x1b]633;TinyShellHistory;{nonce};{}\x07",
            STANDARD.encode(command)
        )
        .into_bytes()
    }

    #[test]
    fn accepts_only_explicit_matching_reports_across_chunks() {
        let mut capture = Capture::new();
        assert!(
            capture
                .feed(b"$ echo hello\r\nhello\r\nPassword: ")
                .is_empty()
        );
        assert!(capture.feed(&report("another-session", "ls")).is_empty());
        let bytes = report(&capture.nonce, "printf '%s' '你好; test'");
        assert!(capture.feed(&bytes[..12]).is_empty());
        assert_eq!(capture.feed(&bytes[12..]), ["printf '%s' '你好; test'"]);
    }

    #[test]
    fn ignores_invalid_control_bytes_and_overlong_commands() {
        let mut capture = Capture::new();
        assert!(
            capture
                .feed(&report(&capture.nonce, "\u{1b}[31m"))
                .is_empty()
        );
        assert!(
            capture
                .feed(&report(&capture.nonce, &"x".repeat(MAX_COMMAND_BYTES + 1)))
                .is_empty()
        );
        assert!(
            capture
                .feed(b"\x1b]633;TinyShellHistory;broken\x07")
                .is_empty()
        );
    }
}
