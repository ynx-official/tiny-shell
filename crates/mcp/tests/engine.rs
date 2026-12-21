use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tiny_shell_mcp::{
    contracts::{Call, Failure, Result},
    engine::{Engine, EngineHandler, Remote, Target},
    ipc::Handler,
    policy::Mode,
    storage::Store,
    tasks::State,
};
use tokio::sync::watch;

struct Fake {
    target: Target,
    executions: AtomicUsize,
    file_changes: AtomicUsize,
}
#[async_trait]
impl Remote for Fake {
    async fn targets(&self) -> Result<Vec<Target>> {
        Ok(vec![self.target.clone()])
    }
    async fn prepare(&self, _target: &Target, _session: &str, call: &Call) -> Result<Value> {
        match call {
            Call::WriteLocalFile(p) => Ok(json!({"paths":[p.path]})),
            Call::ApplyFileChanges(p) => {
                Ok(json!({"count":p.changes.len(),"paths":["/one","/two"]}))
            }
            Call::MovePath(p) => Ok(json!({"paths":[p.source],"destination":p.destination})),
            Call::DeleteDirectory(p) => Ok(json!({"paths":[p.path]})),
            _ => Ok(json!({})),
        }
    }
    async fn execute(
        &self,
        _target: &Target,
        session: &str,
        call: &Call,
        _cancel: watch::Receiver<bool>,
    ) -> Result<Value> {
        if matches!(call, Call::OpenSession(_)) {
            return Ok(json!({"session_id":session}));
        }
        if call.file_mutation() {
            self.file_changes.fetch_add(1, Ordering::SeqCst);
            return Ok(json!({"completed":1,"total":1}));
        }
        if matches!(call, Call::RunCommand(_)) {
            self.executions.fetch_add(1, Ordering::SeqCst);
            return Ok(json!({"stdout":"你好 world","stderr":"","exit_code":0,"truncated":false}));
        }
        Ok(json!({}))
    }
    async fn close(&self, _session: &str) {}
}
async fn wait(engine: &Arc<Engine>, id: &str, state: State) -> anyhow::Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if engine
                .reviews()
                .is_ok_and(|r| r.iter().any(|r| r.id == id && r.state == state))
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}
fn parse(tool: &str, args: Value) -> anyhow::Result<Call> {
    Call::parse(tool, args).map_err(|e| anyhow::anyhow!(e.code))
}
fn error(e: Failure) -> anyhow::Error {
    anyhow::anyhow!(e.code)
}
#[tokio::test]
async fn controlled_approval_deduplication_and_client_isolation() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path())?;
    let a = store.register("a")?;
    let b = store.register("b")?;
    let target = Target {
        id: uuid::Uuid::new_v4().to_string(),
        name: "test".into(),
        group: None,
        host: "127.0.0.1".into(),
        port: 22,
        user: "test".into(),
        digest: "test-digest".into(),
    };
    let remote = Arc::new(Fake {
        target: target.clone(),
        executions: AtomicUsize::new(0),
        file_changes: AtomicUsize::new(0),
    });
    let engine = fixture_engine(store, remote.clone())?;
    let mut policy = engine.policy().map_err(error)?;
    policy.enabled = true;
    policy.mode = Mode::Controlled;
    policy.grant(target.id.clone(), target.digest.clone());
    engine.set_policy(policy).map_err(error)?;
    let handler = EngineHandler(engine.clone());
    let open = parse(
        "open_session",
        json!({"connection_id":target.id,"request_id":uuid::Uuid::new_v4().to_string()}),
    )?;
    let ticket = handler.call(&a.id, open.clone()).await.map_err(error)?;
    let id = ticket["task_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing ticket"))?;
    wait(&engine, id, State::Succeeded).await?;
    let task = handler
        .call(&a.id, parse("get_task", json!({"task_id":id}))?)
        .await
        .map_err(error)?;
    let session = task["result"]["session_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing session"))?;
    let query = parse(
        "search_content",
        json!({"path":"/test","query":"limit","session_id":session,"request_id":uuid::Uuid::new_v4().to_string()}),
    )?;
    let query_ticket = handler.call(&a.id, query).await.map_err(error)?;
    wait(
        &engine,
        query_ticket["task_id"].as_str().unwrap(),
        State::Succeeded,
    )
    .await?;
    let delete = parse(
        "delete_directory",
        json!({"path":"/test","recursive":true,"session_id":session,"request_id":uuid::Uuid::new_v4().to_string()}),
    )?;
    let delete_ticket = handler.call(&a.id, delete).await.map_err(error)?;
    let delete_id = delete_ticket["task_id"].as_str().unwrap();
    wait(&engine, delete_id, State::AwaitingUser).await?;
    assert!(
        engine
            .pending_task_ids()
            .map_err(error)?
            .contains(delete_id)
    );
    engine.approve(delete_id, false).map_err(error)?;
    assert!(
        !engine
            .pending_task_ids()
            .map_err(error)?
            .contains(delete_id)
    );
    assert!(engine.approve(delete_id, true).is_err());
    assert!(engine.changed_directories(0).map_err(error)?.is_empty());
    let stamp = engine.stamp();
    let move_id = uuid::Uuid::new_v4().to_string();
    let rename = parse(
        "move_path",
        json!({"session_id":session,"request_id":move_id,"source":"/a/file","destination":"/b/file"}),
    )?;
    let (first, second) = tokio::join!(
        handler.call(&a.id, rename.clone()),
        handler.call(&a.id, rename)
    );
    let first = first.map_err(error)?;
    assert_eq!(first, second.map_err(error)?);
    let move_task = first["task_id"].as_str().unwrap();
    wait(&engine, move_task, State::AwaitingUser).await?;
    assert_eq!(remote.file_changes.load(Ordering::SeqCst), 0);
    assert!(engine.changed_directories(stamp).map_err(error)?.is_empty());
    engine.approve(move_task, true).map_err(error)?;
    wait(&engine, move_task, State::Succeeded).await?;
    assert_eq!(remote.file_changes.load(Ordering::SeqCst), 1);
    let changed = engine.changed_directories(stamp).map_err(error)?;
    assert_eq!(changed.len(), 1);
    assert_eq!(
        changed[&target.id],
        std::collections::HashSet::from(["/a".to_string(), "/b".to_string()])
    );
    let batch = parse(
        "apply_file_changes",
        json!({"session_id":session,
            "request_id":uuid::Uuid::new_v4().to_string(),
            "changes":[{"op":"delete_file","path":"/one"},{"op":"delete_file","path":"/two"}]
        }),
    )?;
    let ticket = handler.call(&a.id, batch.clone()).await.map_err(error)?;
    let group = ticket["task_id"].as_str().unwrap();
    wait(&engine, group, State::AwaitingUser).await?;
    assert_eq!(engine.review(group).map_err(error)?.preview["count"], 2);
    assert_eq!(remote.file_changes.load(Ordering::SeqCst), 1);
    assert_eq!(handler.call(&a.id, batch).await.map_err(error)?, ticket);
    engine.approve(group, true).map_err(error)?;
    wait(&engine, group, State::Succeeded).await?;
    assert!(engine.approve(group, true).is_err());
    assert_eq!(remote.file_changes.load(Ordering::SeqCst), 2);
    let before_local = engine.stamp();
    let write = parse(
        "write_local_file",
        json!({"session_id":session,"request_id":uuid::Uuid::new_v4().to_string(),
        "mode":"create","path":"local/notes.txt","content":"new"}),
    )?;
    let local = handler.call(&a.id, write).await.map_err(error)?;
    let task = local["task_id"].as_str().unwrap();
    wait(&engine, task, State::AwaitingUser).await?;
    engine.approve(task, true).map_err(error)?;
    wait(&engine, task, State::Succeeded).await?;
    assert!(
        engine
            .changed_directories(before_local)
            .map_err(error)?
            .is_empty()
    );
    assert!(
        engine
            .changed_directories(engine.stamp())
            .map_err(error)?
            .is_empty()
    );
    let request_id = uuid::Uuid::new_v4().to_string();
    let command = parse(
        "run_command",
        json!({"session_id":session,"command":"touch file","request_id":request_id}),
    )?;
    let ticket = handler.call(&a.id, command.clone()).await.map_err(error)?;
    let id = ticket["task_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing ticket"))?;
    wait(&engine, id, State::AwaitingUser).await?;
    assert_eq!(remote.executions.load(Ordering::SeqCst), 0);
    assert_eq!(
        handler.call(&a.id, command.clone()).await.map_err(error)?,
        ticket
    );
    assert!(
        handler
            .call(&b.id, parse("get_task", json!({"task_id":id}))?)
            .await
            .is_err()
    );
    assert!(
        handler
            .call(&b.id, parse("cancel_task", json!({"task_id":id}))?)
            .await
            .is_err()
    );
    assert!(handler.call(&b.id,parse("run_command",json!({"session_id":session,"command":"ls","request_id":uuid::Uuid::new_v4().to_string()}))?).await.is_err());
    engine.approve(id, true).map_err(error)?;
    assert!(engine.approve(id, true).is_err());
    wait(&engine, id, State::Succeeded).await?;
    assert_eq!(remote.executions.load(Ordering::SeqCst), 1);
    assert_eq!(
        handler.call(&a.id, command.clone()).await.map_err(error)?,
        ticket
    );
    assert!(
        handler
            .call(
                &a.id,
                parse(
                    "run_command",
                    json!({"session_id":session,"command":"rm file","request_id":request_id})
                )?
            )
            .await
            .is_err()
    );
    let command = parse(
        "run_command",
        json!({"session_id":session,"command":"other","request_id":uuid::Uuid::new_v4().to_string()}),
    )?;
    let rejected = handler.call(&a.id, command).await.map_err(error)?;
    let id = rejected["task_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing ticket"))?;
    wait(&engine, id, State::AwaitingUser).await?;
    engine.approve(id, false).map_err(error)?;
    assert!(engine.approve(id, true).is_err());
    assert_eq!(remote.executions.load(Ordering::SeqCst), 1);
    let audit_page = engine
        .audit
        .page(tiny_shell_mcp::audit::Filter {
            approvals_only: true,
            limit: 200,
            ..Default::default()
        })
        .await?;
    assert!(
        audit_page
            .events
            .iter()
            .any(|e| e.kind == "approval_approved")
    );
    assert!(
        audit_page
            .events
            .iter()
            .any(|e| e.kind == "approval_rejected" && e.context.task_id.as_deref() == Some(id))
    );
    assert_eq!(engine.audit.summary(None).await?.requests, 0);
    let mut policy = engine.policy().map_err(error)?;
    policy.mode = Mode::ReadOnly;
    engine.set_policy(policy).map_err(error)?;
    // Policy changes invalidate existing sessions as well as approvals.
    assert!(handler.call(&a.id,parse("run_command",json!({"session_id":session,"command":"ls","request_id":uuid::Uuid::new_v4().to_string()}))?).await.is_err());
    assert_eq!(remote.executions.load(Ordering::SeqCst), 1);
    let opened = handler
        .call(
            &a.id,
            parse(
                "open_session",
                json!({"connection_id":target.id,"request_id":uuid::Uuid::new_v4().to_string()}),
            )?,
        )
        .await
        .map_err(error)?;
    let id = opened["task_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("ticket"))?;
    wait(&engine, id, State::Succeeded).await?;
    let opened = handler
        .call(&a.id, parse("get_task", json!({"task_id":id}))?)
        .await
        .map_err(error)?;
    let session = opened["result"]["session_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("session"))?;
    let denied=handler.call(&a.id,parse("run_command",json!({"session_id":session,"command":"ls","request_id":uuid::Uuid::new_v4().to_string()}))?).await.err().ok_or_else(||anyhow::anyhow!("read-only accepted command"))?;
    assert_eq!(denied.code, "PERMISSION_DENIED");
    assert_eq!(remote.executions.load(Ordering::SeqCst), 1);
    let audit = std::fs::read_to_string(engine.store.root().join("audit.jsonl"))?;
    assert!(!audit.contains("touch file"));
    assert!(!audit.contains("你好"));
    assert!(!audit.contains(&a.secret));
    engine.store.clear_audit()?;
    assert_eq!(std::fs::read(engine.store.root().join("audit.jsonl"))?, b"");
    let opened = handler
        .call(
            &b.id,
            parse(
                "open_session",
                json!({"connection_id":target.id,"request_id":uuid::Uuid::new_v4().to_string()}),
            )?,
        )
        .await
        .map_err(error)?;
    let id = opened["task_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("ticket"))?;
    wait(&engine, id, State::Succeeded).await?;
    let opened = handler
        .call(&b.id, parse("get_task", json!({"task_id":id}))?)
        .await
        .map_err(error)?;
    let session = opened["result"]["session_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("session"))?;
    engine.revoke_client(&a.id).map_err(error)?;
    assert!(
        handler
            .call(&a.id, parse("get_status", json!({}))?)
            .await
            .is_err()
    );
    assert!(
        handler
            .call(
                &b.id,
                parse("read_file", json!({"session_id":session,"path":"/text"}))?
            )
            .await
            .is_ok()
    );
    Ok(())
}

#[tokio::test]
async fn unavailable_audit_blocks_remote_mutation_but_preserves_read_only_queries()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::new(dir.path())?;
    let client = store.register("audit-fixture")?;
    let blocked = dir.path().join("not-a-directory");
    std::fs::write(&blocked, b"fixture")?;
    let audit = tiny_shell_mcp::audit::Store::with_key(blocked, [23; 32]);
    let target = Target {
        id: uuid::Uuid::new_v4().to_string(),
        name: "fixture".into(),
        group: None,
        host: "example.invalid".into(),
        port: 22,
        user: "fixture".into(),
        digest: "fixture-digest".into(),
    };
    let remote = Arc::new(Fake {
        target: target.clone(),
        executions: AtomicUsize::new(0),
        file_changes: AtomicUsize::new(0),
    });
    let engine = Engine::with_audit(store, remote.clone(), audit.clone())?;
    let mut policy = engine.policy().map_err(error)?;
    policy.enabled = true;
    policy.mode = Mode::Full;
    policy.grant(target.id.clone(), target.digest.clone());
    engine.set_policy(policy).map_err(error)?;
    let handler = EngineHandler(engine.clone());
    assert!(
        handler
            .call(&client.id, parse("get_status", json!({}))?)
            .await
            .is_ok()
    );
    let opened = handler
        .call(
            &client.id,
            parse(
                "open_session",
                json!({"connection_id":target.id,"request_id":uuid::Uuid::new_v4().to_string()}),
            )?,
        )
        .await
        .map_err(error)?;
    let open_task = opened["task_id"].as_str().unwrap();
    wait(&engine, open_task, State::Succeeded).await?;
    let task = handler
        .call(&client.id, parse("get_task", json!({"task_id":open_task}))?)
        .await
        .map_err(error)?;
    let session = task["result"]["session_id"].as_str().unwrap();
    let command = handler.call(&client.id,parse("run_command",json!({"session_id":session,"command":"touch /fixture","request_id":uuid::Uuid::new_v4().to_string()}))?).await.map_err(error)?;
    let task_id = command["task_id"].as_str().unwrap();
    wait(&engine, task_id, State::Failed).await?;
    assert_eq!(remote.executions.load(Ordering::SeqCst), 0);
    assert_eq!(
        engine
            .reviews()
            .map_err(error)?
            .iter()
            .find(|r| r.id == task_id)
            .unwrap()
            .error
            .as_ref()
            .unwrap()
            .code,
        "AUDIT_UNAVAILABLE"
    );
    assert!(!audit.status().durable);
    assert!(
        audit
            .page(tiny_shell_mcp::audit::Filter {
                limit: 200,
                ..Default::default()
            })
            .await?
            .events
            .iter()
            .any(|e| e.temporary)
    );
    Ok(())
}

fn fixture_engine(
    store: tiny_shell_mcp::storage::Store,
    remote: std::sync::Arc<dyn tiny_shell_mcp::engine::Remote>,
) -> anyhow::Result<std::sync::Arc<tiny_shell_mcp::engine::Engine>> {
    let directory = store.root().parent().unwrap_or(store.root()).to_path_buf();
    tiny_shell_mcp::engine::Engine::with_audit(
        store,
        remote,
        tiny_shell_mcp::audit::Store::with_key(directory, [23; 32]),
    )
}
