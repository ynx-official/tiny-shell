use super::*;

fn fixture() -> anyhow::Result<crate::session::config::TempWorkspace> {
    crate::session::config::TempWorkspace::initialize_in(
        std::env::temp_dir().join("tiny-shell-remote-files"),
    )
}

fn sample(now: i64) -> Manifest {
    let task = uuid::Uuid::new_v4().to_string();
    Manifest {
        task: task.clone(),
        group: task,
        client: "ai:fixture".into(),
        target: "fixture".into(),
        binding: "fixture".into(),
        tool: "delete_file".into(),
        time: now,
        completed: 1,
        finished: true,
        uncertain: false,
        entries: vec![Change {
            path: "/test/remote.conf".into(),
            workspace: None,
            before: Some(Stamp {
                hash: hex::encode(Sha256::digest(b"abc")),
                size: 3,
                dir: false,
                permissions: None,
                modified: None,
            }),
            after: None,
            moved_to: None,
        }],
    }
}

#[test]
fn legacy_remote_manifests_omit_workspace_and_local_binding_is_authenticated() -> anyhow::Result<()>
{
    let workspace = fixture()?;
    let disk = Disk::open(workspace.path()).unwrap();
    let mut m = sample(now_ms());
    disk.begin(&m, &[]).unwrap();
    let path = disk.dir(&m.task).unwrap().join("manifest.json");
    let mut stored: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert!(stored["record"]["entries"][0].get("workspace").is_none());
    assert_eq!(disk.load(&m.task).unwrap().entries, m.entries);
    m.entries[0].workspace = Some("directory-a".into());
    m.entries[0].path = "local.txt".into();
    disk.save(&m).unwrap();
    assert_eq!(disk.load(&m.task).unwrap().entries, m.entries);
    stored = serde_json::from_slice(&std::fs::read(&path)?)?;
    stored["record"]["entries"][0]["workspace"] = "directory-b".into();
    std::fs::write(&path, serde_json::to_vec(&stored)?)?;
    assert!(disk.load(&m.task).is_err());
    Ok(())
}

#[test]
fn plaintext_original_and_signed_metadata_are_independent() -> anyhow::Result<()> {
    let workspace = fixture()?;
    let disk = Disk::open(workspace.path()).unwrap();
    assert_eq!(
        disk.settings,
        Settings {
            enabled: true,
            days: 7,
            total_mb: 500,
            file_mb: 20
        }
    );
    let original = sample(now_ms());
    let task = original.task.clone();
    disk.begin(&original, &[]).unwrap();
    let file = disk.payload(&original, 0).unwrap();
    atomic_bytes(&file, b"abc")?;
    assert_eq!(std::fs::read(file)?, b"abc");
    let path = disk.dir(&task).unwrap().join("manifest.json");
    let altered = std::fs::read_to_string(&path)?.replace("remote.conf", "another.conf");
    std::fs::write(&path, altered)?;
    assert!(disk.load(&task).is_err());
    assert!(disk.dir("../escape").is_err());
    assert!(backup_folder(workspace.path(), Some(&task)).is_err());
    assert_eq!(
        backup_folder(workspace.path(), None).unwrap(),
        workspace.path().join("agent-backups")
    );
    Ok(())
}

#[test]
fn repeated_task_never_overwrites_or_removes_the_first_record() -> anyhow::Result<()> {
    let workspace = fixture()?;
    let disk = Disk::open(workspace.path()).unwrap();
    let m = sample(now_ms());
    disk.begin(&m, &[]).unwrap();
    let mut other = m.clone();
    other.entries[0].path = "/unrelated".into();
    assert!(disk.begin(&other, &[]).is_err());
    assert_eq!(disk.load(&m.task).unwrap().entries, m.entries);
    Ok(())
}
#[test]
fn quota_checks_entire_batch_before_evicting_and_protects_restore_sources() -> anyhow::Result<()> {
    let workspace = fixture()?;
    let mut disk = Disk::open(workspace.path()).unwrap();
    disk.settings.total_mb = 1;
    disk.settings.file_mb = 1;
    let first = sample(now_ms() - 100);
    disk.begin(&first, &[]).unwrap();
    let mut too_large = sample(now_ms());
    too_large.entries[0].before.as_mut().unwrap().size = 1_000_001;
    assert!(disk.reserve(&too_large, &[]).is_err());
    assert!(disk.load(&first.task).is_ok());
    let mut incoming = sample(now_ms());
    incoming.entries[0].before.as_mut().unwrap().size = 600_000;
    atomic_bytes(&disk.payload(&first, 0).unwrap(), &vec![0u8; 500_000])?;
    let failure = disk
        .reserve(&incoming, std::slice::from_ref(&first.task))
        .unwrap_err();
    assert_eq!(failure.code, "BACKUP_CAPACITY");
    let space = failure.result.unwrap();
    assert!(space["required_bytes"].as_u64().unwrap() > 600_000);
    assert!(space["available_bytes"].as_u64().unwrap() < 500_000);
    disk.reserve(&incoming, &[]).unwrap();
    assert!(!disk.dir(&first.task).unwrap().exists());
    Ok(())
}

#[test]
fn cleanup_is_expiry_based_and_does_not_remove_unmanaged_files() -> anyhow::Result<()> {
    let workspace = fixture()?;
    let disk = Disk::open(workspace.path()).unwrap();
    let old = sample(now_ms() - 8 * DAY);
    let current = sample(now_ms());
    disk.begin(&old, &[]).unwrap();
    disk.begin(&current, &[]).unwrap();
    disk.prune(&[]).unwrap();
    assert!(disk.load(&old.task).is_err());
    let extra = disk.dir(&current.task).unwrap().join("unmanaged");
    std::fs::write(&extra, b"keep")?;
    assert!(disk.remove(&current).is_err());
    assert_eq!(std::fs::read(extra)?, b"keep");
    Ok(())
}
