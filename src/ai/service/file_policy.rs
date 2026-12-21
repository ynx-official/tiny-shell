//! Keep the model's call IDs intact while issuing one real engine operation.
//! Independent responses (and intervening reads) remain separate checkpoints.
use serde_json::{Value, json};
use tiny_shell_mcp::contracts::is_file_mutation;

pub(crate) fn group(calls: &[Value]) -> Option<(usize, Value)> {
    let count = calls
        .iter()
        .take_while(|tool| {
            let name = tool["function"]["name"].as_str().unwrap_or_default();
            is_file_mutation(name) && !matches!(name, "apply_file_changes" | "restore_files")
        })
        .count();
    if count < 2 {
        return None;
    }
    let changes = calls[..count]
        .iter()
        .map(|tool| {
            let f = &tool["function"];
            let mut args = f["arguments"]
                .as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_default();
            // Keep malformed requests in the group as invalid leaves. Silently
            // dropping them would approve a different set, or execute a prefix.
            if !args.is_object() || args.get("op").is_some() {
                return Value::Null;
            }
            args["op"] = f["name"].clone();
            args
        })
        .collect::<Vec<_>>();
    Some((count, json!({"changes":changes})))
}

pub(super) fn individual(output: &Value, index: usize, count: usize) -> Value {
    if count == 1 {
        return output.clone();
    }
    let Some(item) = output["result"]["changes"].get(index) else {
        if output["state"] == "succeeded" {
            return json!({"state":"outcome_unknown","error":"OUTCOME_UNKNOWN",
                "group":{"state":"outcome_unknown","index":index,"count":count}});
        }
        return output.clone();
    };
    let mut result = json!({"state":item["state"],"result":item,
        "group":{"state":output["state"],"index":index,"count":count}});
    if !output["error"].is_null() {
        result["group"]["error"] = output["error"].clone();
    }
    if item["state"] != "succeeded" && !output["error"].is_null() {
        result["error"] = output["error"].clone();
    }
    result
}

/// This routes common direct file operations to the reviewable tools. It is
/// deliberately not a shell sandbox; the existing command policy still applies.
pub(super) fn file_command(command: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    let mut visible = String::with_capacity(command.len());
    for ch in command.chars() {
        if escaped {
            escaped = false;
            visible.push('_');
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if q == ch {
                quote = None;
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
            visible.push('_');
        } else {
            visible.push(ch.to_ascii_lowercase());
        }
    }
    for (i, _) in visible.match_indices('>') {
        let destination = visible[i + 1..].trim_start_matches('>').trim_start();
        let token = destination
            .split([' ', '\t', '\n', ';', '|'])
            .next()
            .unwrap_or_default();
        let descriptor = token.strip_prefix('&').is_some_and(|fd| {
            fd == "-" || !fd.is_empty() && fd.bytes().all(|c| c.is_ascii_digit())
        });
        if !descriptor && token != "/dev/null" {
            return true;
        }
    }
    visible.split([';', '&', '|', '\n']).any(command_segment)
}

fn command_segment(segment: &str) -> bool {
    let mut words = segment.split_whitespace();
    let mut xargs = false;
    let cmd = loop {
        let Some(word) = words.next() else {
            return false;
        };
        let cmd = word
            .trim_start_matches('(')
            .rsplit('/')
            .next()
            .unwrap_or_default();
        match cmd {
            "sudo" | "command" | "env" | "doas" | "builtin" | "exec" => continue,
            "xargs" => xargs = true,
            "-u" | "--user" | "-g" | "--group" => {
                words.next();
            }
            "-n" | "--max-args" if xargs => {
                words.next();
            }
            _ if word.starts_with('-') || word.contains('=') => continue,
            _ => break cmd,
        }
    };
    match cmd {
        "rm" | "rmdir" | "unlink" | "mkdir" | "touch" | "mv" | "cp" | "tee" | "truncate"
        | "remove-item" | "copy-item" | "move-item" | "new-item" | "rename-item"
        | "set-content" | "add-content" | "out-file" | "del" | "ren" | "copy" | "move" => true,
        "sed" | "perl" => words.any(|w| {
            w.starts_with("--in-place")
                || (w.starts_with('-') && !w.starts_with("--") && w.contains('i'))
        }),
        "find" => {
            while let Some(w) = words.next() {
                if w == "-delete" {
                    return true;
                }
                if matches!(w, "-exec" | "-execdir")
                    && let Some(program) = words.next()
                    && matches!(
                        program.rsplit('/').next(),
                        Some("rm" | "rmdir" | "unlink" | "mv" | "cp" | "truncate")
                    )
                {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}
