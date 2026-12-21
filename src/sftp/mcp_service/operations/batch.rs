use super::*;
use tiny_shell_mcp::contracts::ApplyFileChanges;

#[derive(Default)]
pub(super) struct Prepared {
    pub(super) dirs: std::collections::HashSet<String>,
    pub(super) text: HashMap<String, (Stamp, String)>,
}

pub(super) async fn new_target(sftp: &SftpSession, path: &str, prepared: &Prepared) -> Result<()> {
    // Its ancestor is an exclusive creation in this same immutable plan.
    // The normal per-step check runs again after the parent actually exists.
    if prepared.dirs.contains(parent(path)) {
        return Ok(());
    }
    empty_target(sftp, path).await
}

pub(super) async fn prepare(
    conn: &Connection,
    target: &Target,
    disk: &Disk,
    batch: &ApplyFileChanges,
) -> Result<Plan> {
    let operations = batch.operations()?;
    let mut plan = Plan::new();
    let mut prepared = Prepared::default();
    let mut changes = Vec::with_capacity(operations.len());
    let mut bytes = 0;
    let mut items = 0;
    for (index, call) in operations.iter().enumerate() {
        let mut part = leaf(conn, call, target, disk, &prepared)
            .await
            .map_err(|mut e| {
                e.result.get_or_insert_with(|| json!({}))["change_index"] = index.into();
                e
            })?;
        if let Some(root) = part.workspace {
            if plan
                .workspace
                .as_ref()
                .is_some_and(|r| r.id != root.id || r.generation != root.generation)
            {
                return Err(Failure::new("WORKSPACE_CHANGED"));
            }
            plan.workspace = Some(root);
        }
        items += part.preview["items"]
            .as_u64()
            .unwrap_or(part.steps.len() as u64);
        if items > MAX_ITEMS as u64 {
            return Err(Failure::new("DIRECTORY_LIMIT"));
        }
        if matches!(call, Call::CreateDirectory(_)) {
            prepared
                .dirs
                .extend(part.steps.iter().map(|s| s.change.path.clone()));
        } else if let [step] = part.steps.as_slice()
            && let Some(after) = &step.change.after
            && let Some(text) = part.preview["new_content"].as_str()
        {
            prepared
                .text
                .insert(step.change.path.clone(), (after.clone(), text.to_owned()));
        }
        part.preview["op"] = call.name().into();
        part.preview["first_step"] = plan.steps.len().into();
        // The grouped surface shows a full diff, not three copies of each file.
        if let Some(meta) = part.preview.as_object_mut() {
            for key in [
                "old_content",
                "new_content",
                "workspace_root",
                "workspace_generation",
            ] {
                meta.remove(key);
            }
        }
        bytes += serde_json::to_vec(&part.preview).map_err(io_error)?.len();
        if bytes > 4 * MAX_OUTPUT {
            return Err(Failure::new("PREVIEW_LIMIT"));
        }
        changes.push(part.preview);
        plan.steps.extend(part.steps);
    }
    plan.preview["items"] = items.into();
    plan.preview["changes"] = changes.into();
    plan.seal()?;
    Ok(plan)
}

/// One logical directory operation may have multiple physical steps. Only
/// report versions for a leaf that was actually published and verified.
pub(super) fn outcomes(parts: &[Value], record: &Manifest, failed: usize, unknown: usize) -> Value {
    Value::Array(
        parts
            .iter()
            .map(|part| {
                let first = part["first_step"].as_u64().unwrap_or_default() as usize;
                let total = part["count"].as_u64().unwrap_or_default() as usize;
                let done = record.completed.saturating_sub(first).min(total);
                let state = if done == total {
                    "succeeded"
                } else if first > record.completed {
                    "not_executed"
                } else if unknown > 0 {
                    "outcome_unknown"
                } else if failed > 0 || done > 0 {
                    "failed"
                } else {
                    "not_executed"
                };
                let mut item =
                    json!({"op":part["op"],"state":state,"completed":done,"total":total});
                if done == 1
                    && total == 1
                    && let Some(after) = record.entries.get(first).and_then(|e| e.after.as_ref())
                    && !after.dir
                {
                    item["version"] = after.version().into();
                    item["size"] = after.size.into();
                }
                item
            })
            .collect(),
    )
}
