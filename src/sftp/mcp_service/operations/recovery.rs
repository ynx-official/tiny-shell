use super::*;
use std::collections::HashSet;
use tiny_shell_mcp::contracts::RestoreFiles;

pub(super) fn merge_undo(steps: &mut Vec<Step>, next: Step) -> Result<()> {
    let change = &next.change;
    let previous = steps.iter().rposition(|s| {
        s.change.workspace == change.workspace
            && s.change.moved_to.as_ref().unwrap_or(&s.change.path) == &change.path
    });
    let Some(index) = previous else {
        steps.push(next);
        return Ok(());
    };
    let last = &mut steps[index];
    if last.change.after != change.before {
        return Err(conflict());
    }
    match (&last.change.moved_to, &change.moved_to) {
        (None, None) => {
            // A series of edits is one inverse write. Never publish a short-lived
            // intermediate revision, or accept a gap caused by an unrelated edit.
            last.change.after = next.change.after;
            last.input = next.input;
        }
        (Some(_), Some(dest)) => {
            last.change.moved_to = Some(dest.clone());
            last.change.after = next.change.after;
        }
        (previous_move, next_move) => {
            // An edit next to a rename may span two distinct paths. Publish the
            // backed-up original first, then remove only the verified final file.
            // Tree hashes cannot be composed with individual child revisions.
            if change.before.as_ref().is_none_or(|stamp| stamp.dir) {
                return Err(conflict());
            }
            let dest = previous_move
                .as_ref()
                .or(next_move.as_ref())
                .ok_or_else(conflict)?
                .clone();
            let input = if previous_move.is_some() {
                next.input
            } else {
                std::mem::replace(&mut last.input, Input::None)
            };
            last.change.moved_to = None;
            last.change.after = None;
            if let Some(original) = next.change.after {
                if !matches!(input, Input::Local(_)) {
                    return Err(conflict());
                }
                steps.insert(index, Step::new(&dest, None, Some(original), input));
            }
        }
    }
    Ok(())
}

fn inverse(disk: &Disk, m: &Manifest, index: usize) -> Result<Step> {
    let entry = m.entries.get(index).ok_or_else(conflict)?;
    let input = if entry.original().is_some() {
        Input::Local(disk.payload(m, index)?)
    } else {
        Input::None
    };
    let mut step = Step::new(
        entry.moved_to.as_deref().unwrap_or(&entry.path),
        entry.after.clone(),
        entry.before.clone(),
        input,
    );
    if entry.moved_to.is_some() {
        step.change.moved_to = Some(entry.path.clone());
    }
    step.change.workspace = entry.workspace.clone();
    Ok(step)
}

pub(super) async fn prepare(
    conn: &Connection,
    disk: &Disk,
    target: &Target,
    request: &RestoreFiles,
    plan: &mut Plan,
) -> Result<()> {
    let tasks = request.tasks.clone();
    if tasks.is_empty() || tasks.len() > MAX_ITEMS || request.entry.is_some() && tasks.len() != 1 {
        return Err(Failure::new("INVALID_ARGUMENT"));
    }
    let binding = disk.binding(target)?;
    let target_id = target.id.clone();
    let selected = request.entry;
    let (steps, client) = local(disk, move |d| {
        let mut rows = tasks
            .iter()
            .map(|id| d.load(id))
            .collect::<Result<Vec<_>>>()?;
        rows.sort_by_key(|r| std::cmp::Reverse(r.time));
        let first = rows.first().ok_or_else(conflict)?;
        let mut steps = Vec::new();
        for m in &rows {
            if m.binding != binding
                || m.target != target_id
                || m.group != first.group
                || m.client != first.client
            {
                return Err(Failure::new("CONNECTION_NOT_ALLOWED"));
            }
            if selected.is_some_and(|i| i >= m.completed) || m.completed == 0 {
                return Err(conflict());
            }
            let selected_path = selected.map(|idx| m.entries[idx].path.as_str());
            for i in (0..m.completed).rev() {
                let entry = &m.entries[i];
                if let Some(path) = selected_path
                    && Some(i) != selected
                {
                    // Restoring a single deleted leaf may also need deleted parents.
                    if entry.after.is_some()
                        || !entry.before.as_ref().is_some_and(|s| s.dir)
                        || !path.starts_with(&format!("{}/", entry.path))
                    {
                        continue;
                    }
                }
                merge_undo(&mut steps, inverse(d, m, i)?)?;
            }
        }
        steps.retain(|s| s.change.moved_to.is_some() || s.change.before != s.change.after);
        Ok((steps, first.client.clone()))
    })
    .await?;
    let mut parents = HashSet::new();
    for step in &steps {
        let change = &step.change;
        if let Some(binding) = &change.workspace {
            let root = workspace_files::root(plan, disk).await?;
            if &root.id != binding {
                return Err(Failure::new("WORKSPACE_CHANGED"));
            }
            if workspace_files::stamp(root, &change.path, u64::MAX).await? != change.before {
                return Err(conflict());
            }
            if let (Input::Local(path), Some(stamp)) = (&step.input, &change.after) {
                transfer::verify(path, stamp).await?;
            }
            continue;
        }
        file_path(&change.path, false)?;
        if let Some(dest) = &change.moved_to {
            empty_target(&conn.sftp, dest).await?;
        }
        if let (Input::Local(path), Some(stamp)) = (&step.input, &change.after) {
            transfer::verify(path, stamp).await?;
        }
        if !parents.contains(parent(&change.path))
            && transfer::actual(conn, change, false).await? != change.before
        {
            return Err(conflict());
        }
        if change.before.is_none() && change.after.as_ref().is_some_and(|s| s.dir) {
            parents.insert(change.path.clone());
        }
        // Even an empty-directory removal must not consume later additions.
        if change.after.is_none() && change.before.as_ref().is_some_and(|s| s.dir) {
            for child in query::entries(conn, &change.path).await? {
                let path = format!("{}/{}", change.path, child.filename);
                if !steps
                    .iter()
                    .any(|s| s.change.path == path && s.change.after.is_none())
                {
                    return Err(conflict());
                }
            }
        }
    }
    plan.steps = steps;
    plan.protected = request.tasks.clone();
    plan.preview["restored_tasks"] = json!(request.tasks);
    plan.preview["original_client"] = client.into();
    Ok(())
}
