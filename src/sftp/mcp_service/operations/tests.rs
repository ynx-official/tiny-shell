use super::recovery::merge_undo;
use super::*;

#[tokio::test]
async fn cancellation_interrupts_a_pending_prepublication_check() {
    let (tx, rx) = watch::channel(false);
    let pending = interruptible(&rx, std::future::pending::<Result<()>>());
    let (result, ()) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(2), pending),
        async {
            tokio::task::yield_now().await;
            tx.send_replace(true);
        }
    );
    assert_eq!(result.unwrap().unwrap_err().code, "CANCELLED");
    let stopped = interruptible(&rx, async { Ok(()) }).await.unwrap_err();
    assert_eq!(stopped.code, "CANCELLED");
}

#[test]
fn unique_edit_does_not_guess_among_overlapping_or_missing_matches() {
    assert_eq!(replace_once("a x b", "x", "ok").unwrap(), "a ok b");
    for (content, needle) in [("aaa", "aa"), ("abc", "d"), ("abc", ""), ("a\na", "a")] {
        assert!(replace_once(content, needle, "x").is_err());
    }
}
#[test]
fn diff_handles_unicode_and_empty_text() {
    assert!(diff("行一\n行二\n", "行一\n新行\n").contains("-行二\n+新行"));
    assert!(diff("", "新增").contains("+新增"));
    assert!(diff("行\n", "行").contains("+行\n\\ ∅ LF"));
    assert!(diff("same", "same").is_empty());
}
#[test]
fn distant_edits_do_not_repaint_unchanged_lines() {
    let unchanged = "same\n".repeat(2000);
    let text = diff(
        &format!("old\n{unchanged}end\n"),
        &format!("new\nadded\n{unchanged}final\n"),
    );
    assert_eq!(text.matches("@@ -").count(), 2);
    assert!(text.contains("-old\n+new\n+added\n"));
    assert!(text.contains("-end\n+final\n"));
    assert!(!text.contains("-same"));
    assert!(!text.contains("+same"));
    assert!(text.len() < 256);
}
#[test]
fn large_replacements_keep_the_whole_change_even_when_alignment_is_bounded() {
    let text = diff(&"a\n".repeat(4096), &"b\n".repeat(4096));
    assert_eq!(text.matches("-a\n").count(), 4096);
    assert_eq!(text.matches("+b\n").count(), 4096);
}
#[test]
fn recovery_scope_exposes_inverse_actions_and_both_move_paths() {
    let mut plan = Plan::new();
    plan.preview["restored_tasks"] = json!(["source"]);
    plan.steps
        .push(Step::new("/new", None, Some(directory(None)), Input::None));
    plan.steps.push(Step::new(
        "/remove",
        Some(directory(None)),
        None,
        Input::None,
    ));
    let mut rename = Step::new(
        "/from",
        Some(directory(None)),
        Some(directory(None)),
        Input::None,
    );
    rename.change.moved_to = Some("/to".into());
    plan.steps.push(rename);
    plan.seal().unwrap();
    assert_eq!(plan.preview["actions"], json!(["create", "remove", "move"]));
    assert_eq!(plan.preview["moves"], json!(["/to"]));
}
#[test]
fn collapse_undo_chain_checks_every_boundary() {
    let stamp = |value: &str| Stamp {
        hash: value.into(),
        size: 1,
        dir: false,
        modified: None,
        permissions: None,
    };
    let undo = |from: &str, to: &str| Step {
        change: Change {
            path: "/config".into(),
            workspace: None,
            before: Some(stamp(from)),
            after: Some(stamp(to)),
            moved_to: None,
        },
        input: Input::None,
    };
    let mut plan = vec![undo("3", "2")];
    merge_undo(&mut plan, undo("2", "1")).unwrap();
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].change.before, Some(stamp("3")));
    assert_eq!(plan[0].change.after, Some(stamp("1")));
    assert!(merge_undo(&mut plan, undo("other", "0")).is_err());
}

#[test]
fn undo_file_moves_folds_edits_without_exposing_intermediate_versions() {
    let file = |n: u64| Stamp {
        dir: false,
        size: n,
        hash: n.to_string(),
        modified: None,
        permissions: None,
    };
    let move_back = |from: &str, to: &str, n: u64| {
        let mut step = Step::new(from, Some(file(n)), Some(file(n)), Input::None);
        step.change.moved_to = Some(to.to_owned());
        step
    };
    let mut plan = vec![move_back("/c", "/b", 2)];
    merge_undo(&mut plan, move_back("/b", "/a", 2)).unwrap();
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].change.moved_to.as_deref(), Some("/a"));
    let edit = Step::new(
        "/a",
        Some(file(2)),
        Some(file(1)),
        Input::Local(PathBuf::from("original")),
    );
    merge_undo(&mut plan, edit).unwrap();
    assert_eq!(plan[0].change.path, "/a");
    assert_eq!(plan[0].change.after, Some(file(1)));
    assert_eq!(plan[1].change.path, "/c");
    assert!(plan[1].change.after.is_none());
    let mut plan = vec![Step::new(
        "/b",
        Some(file(3)),
        Some(file(2)),
        Input::Local(PathBuf::from("before-edit")),
    )];
    merge_undo(&mut plan, move_back("/b", "/a", 2)).unwrap();
    assert_eq!(plan[0].change.path, "/a");
    assert_eq!(plan[0].change.after, Some(file(2)));
    assert_eq!(plan[1].change.before, Some(file(3)));
    assert!(plan[1].change.after.is_none());
    let mut plan = vec![move_back("/b", "/a", 1)];
    merge_undo(&mut plan, Step::new("/a", Some(file(1)), None, Input::None)).unwrap();
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].change.path, "/b");
    assert!(plan[0].change.after.is_none());
}
