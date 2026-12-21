use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use tiny_shell_mcp::{
    contracts::{Call, MAX_FRAME},
    ipc::{self, Challenge, Handler},
    policy::{Policy, Scope},
    storage::Store,
};
use tokio::io::AsyncWriteExt;

#[test]
fn workspace_tools_require_portable_relative_paths_and_typed_destinations() {
    let id = uuid::Uuid::new_v4().to_string();
    let read = |path: &str| {
        Call::parse(
            "read_local_file",
            json!({"session_id":id,"request_id":id,"path":path}),
        )
    };
    assert!(!read("sub/文件.txt").unwrap().mutation());
    for path in [
        "",
        "/",
        "../other",
        "x/../y",
        "x/./a",
        "C:/file",
        "//share/x",
        "NUL.txt",
        "a:stream",
        "path.",
        "dir /x",
        "dir//x",
        r"dir\x",
        "a\n",
    ] {
        assert!(read(path).is_err(), "{path:?}");
    }
    let transfer = |mode: &str, version: Value| {
        Call::parse(
            "transfer_file",
            json!({
                "session_id":id,"request_id":id,"local_path":"local.txt","remote_path":"/tmp/remote.txt",
                "direction":"upload","mode":mode,"expected_version":version
            }),
        )
    };
    assert!(transfer("create", Value::Null).unwrap().mutation());
    assert!(transfer("update", Value::Null).is_err());
    assert!(transfer("update", json!("a".repeat(64))).is_ok());
    assert!(transfer("create", json!("a".repeat(64))).is_err());
    assert!(
        Call::parse(
            "compare_files",
            json!({"session_id":id,"request_id":id,
        "local_path":"/private","remote_path":"/etc/test"})
        )
        .is_err()
    );
    let local = json!({"op":"write_local_file","path":"new.txt","mode":"create","content":"new"});
    let parsed = Call::parse(
        "apply_file_changes",
        json!({"session_id":id,"request_id":id,
        "changes":[local,{"op":"write_file","path":"/new.txt","mode":"create","content":"other"}]}),
    );
    assert!(parsed.is_ok());
}

#[test]
fn one_change_request_has_one_identity_and_only_accepts_valid_file_operations() {
    let id = uuid::Uuid::new_v4().to_string();
    let parse = |changes: Value| {
        Call::parse(
            "apply_file_changes",
            json!({"request_id":id,"session_id":id,"changes":changes}),
        )
    };
    let dir = json!({"op":"create_directory","path":"/project","parents":true});
    let file =
        json!({"op":"write_file","path":"/project/file","mode":"create","content":"example"});
    let call = parse(json!([dir, file])).unwrap();
    assert!(call.file_mutation());
    assert_eq!(call.name(), "apply_file_changes");
    assert_eq!(call.request_id(), Some(id.as_str()));
    assert_eq!(call.session_id(), Some(id.as_str()));
    for invalid in [
        json!([]),
        json!(vec![file.clone(); 33]),
        json!([file, file]),
        json!([{"op":"run_command","command":"echo unrelated"}]),
        json!([{"op":"apply_file_changes","changes":[file]}]),
        json!([{"op":"restore_files","tasks":[id]}]),
        json!([{"op":"write_file","path":"/x","mode":"update","content":"missing version"}]),
        json!([{"op":"delete_file","path":"/x","approved":true}]),
        json!([{"op":"delete_file","path":"/x","session_id":id}]),
        json!([{"op":"delete_directory","path":"/","recursive":true}]),
        json!([{"op":"delete_directory","path":"/project","recursive":true},file]),
        json!([file,{"op":"copy_path","source":"/project","destination":"/dst"}]),
        json!([file,{"op":"move_path","source":"/x","destination":"/project/file"}]),
    ] {
        assert!(
            parse(invalid.clone()).is_err(),
            "unexpected acceptance: {invalid}"
        );
    }
}

#[test]
fn streaming_text_is_a_bounded_read_with_no_mutation_version() {
    let id = uuid::Uuid::new_v4().to_string();
    let parse = |extra: Value| {
        let mut args = json!({"session_id":id,"request_id":id,"path":"/var/log/test"});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Call::parse("read_file_chunk", args)
    };
    let read = parse(json!({"tail_lines":20})).unwrap();
    assert!(!read.mutation());
    assert_eq!(read.request_id(), Some(id.as_str()));
    for bad in [
        json!({"offset":-1}),
        json!({"max_bytes":0}),
        json!({"max_bytes":65537}),
        json!({"tail_lines":0}),
        json!({"tail_lines":5,"offset":1}),
        json!({"snapshot":"bad"}),
        json!({"path":"/test/../file"}),
    ] {
        assert!(parse(bad).is_err());
    }
}

#[test]
fn changing_a_target_never_inherits_all_scope_authorization() {
    let mut policy = Policy {
        scope: Scope::All,
        ..Policy::default()
    };
    policy.observe([("id".into(), "old".into())]);
    policy.observe([("id".into(), "new".into()), ("new-id".into(), "new".into())]);
    assert!(!policy.authorized("id", "new"));
    assert!(policy.authorized("new-id", "new"));
    policy.grant("id".into(), "new".into());
    assert!(policy.authorized("id", "new"));
}
#[test]
fn schema_parsing_rejects_unknown_fields_and_unsafe_inputs() {
    let id = uuid::Uuid::new_v4().to_string();
    assert!(Call::parse("get_status", json!({"approved":true})).is_err());
    assert!(Call::parse("read_file", json!({"session_id":id,"path":"relative"})).is_err());
    assert!(
        Call::parse(
            "run_command",
            json!({"session_id":id,"command":"ls","request_id":id,"timeout_ms":300001})
        )
        .is_err()
    );
    assert!(
        Call::parse(
            "write_file",
            json!({"session_id":id,"path":"/file","content":"x","mode":"update","request_id":id})
        )
        .is_err()
    );
    assert!(
        Call::parse(
            "run_command",
            json!({"session_id":id,"command":"ls","request_id":id})
        )
        .is_ok()
    );
    assert_eq!(tiny_shell_mcp::contracts::tools().len(), 28);
    for tool in tiny_shell_mcp::contracts::tools() {
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false))
        );
    }
}
#[test]
fn remote_file_tools_validate_scope_and_distinguish_read_jobs_from_writes() {
    let id = uuid::Uuid::new_v4().to_string();
    let base = json!({"path":"/tree","session_id":id,"request_id":id});
    let tools = tiny_shell_mcp::contracts::tools();
    let names = tools
        .iter()
        .map(|tool| tool.name.as_ref())
        .collect::<std::collections::HashSet<&str>>();
    assert_eq!(names.len(), 28);
    for (name, fields, mutates) in [
        ("directory_tree", json!({}), false),
        ("search_files", json!({"pattern":"*.conf"}), false),
        ("search_content", json!({"query":"example"}), false),
        (
            "edit_file",
            json!({"old_text":"a","new_text":"b","expected_version":"b".repeat(64)}),
            true,
        ),
        (
            "append_file",
            json!({"content":"x","expected_version":"a".repeat(64)}),
            true,
        ),
        ("create_directory", json!({}), true),
        ("delete_file", json!({}), true),
        ("delete_directory", json!({"recursive":true}), true),
        (
            "copy_path",
            json!({"source":"/tree","destination":"/dst"}),
            true,
        ),
        (
            "move_path",
            json!({"source":"/tree","destination":"/dst"}),
            true,
        ),
    ] {
        assert!(names.contains(name));
        let mut params = base.clone();
        let map = params.as_object_mut().unwrap();
        if fields.get("source").is_some() {
            map.remove("path");
        }
        map.extend(fields.as_object().unwrap().clone());
        let call = Call::parse(name, params.clone()).unwrap();
        assert_eq!(call.mutation(), mutates);
        assert_eq!(call.session_id(), Some(id.as_str()));
        assert_eq!(call.request_id(), Some(id.as_str()));
        params["approved"] = true.into();
        assert!(Call::parse(name, params).is_err());
    }
    for (name, args) in [
        (
            "read_file",
            json!({"session_id":id,"path":"/file","start_line":3,"end_line":1}),
        ),
        ("file_info", json!({"session_id":id,"path":"/tree/../etc"})),
        ("delete_directory", base.clone()),
        (
            "delete_directory",
            json!({"session_id":id,"path":"/","recursive":true,"request_id":id}),
        ),
        (
            "delete_file",
            json!({"session_id":id,"path":"/C:/","request_id":id}),
        ),
        (
            "copy_path",
            json!({"session_id":id,"source":"/tree","destination":"/tree/sub","request_id":id}),
        ),
        (
            "search_files",
            json!({"session_id":id,"path":"/tree","pattern":"*","limit":0,"request_id":id}),
        ),
        (
            "restore_files",
            json!({"session_id":id,"request_id":id,"tasks":[id],"entry":0}),
        ),
        (
            "delete_directory",
            json!({"session_id":id,"request_id":id,"path":"/C:/.. /","recursive":true}),
        ),
        (
            "delete_file",
            json!({"session_id":id,"request_id":id,"path":"/C:/tmp/a:stream"}),
        ),
        ("restore_files", base),
    ] {
        assert!(Call::parse(name, args).is_err(), "{name}");
    }
}

#[test]
fn authentication_is_bound_to_nonce_generation_and_client() -> anyhow::Result<()> {
    let secret = hex::encode([4u8; 32]);
    let challenge = Challenge::new("generation");
    let proof = challenge.proof("client", &secret)?;
    challenge.verify("client", &secret, &proof)?;
    assert!(challenge.verify("other-client", &secret, &proof).is_err());
    assert!(
        Challenge::new("generation")
            .verify("client", &secret, &proof)
            .is_err()
    );
    assert!(
        challenge
            .verify("client", &hex::encode([3u8; 32]), &proof)
            .is_err()
    );
    Ok(())
}
#[test]
fn persisted_policy_defaults_closed_and_corruption_is_not_repaired() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path())?;
    assert!(!store.load_policy()?.enabled);
    let mut policy = store.load_policy()?;
    policy.enabled = true;
    store.save_policy(&policy)?;
    assert!(store.load_policy()?.enabled);
    policy.enabled = false;
    store.save_policy(&policy)?;
    assert!(!store.load_policy()?.enabled);
    let client = store.register("test")?;
    assert_eq!(client.secret.len(), 64);
    store.revoke(&client.id)?;
    assert!(!store.client(&client.id)?.enabled);
    assert!(store.client("../policy").is_err());
    std::fs::write(store.root().join("policy.json"), b"broken")?;
    assert!(store.load_policy().is_err());
    assert_eq!(std::fs::read(store.root().join("policy.json"))?, b"broken");
    Ok(())
}
#[tokio::test]
async fn oversized_and_partial_frames_are_rejected() -> anyhow::Result<()> {
    let (mut client, mut server) = tokio::io::duplex(64);
    client.write_u32((MAX_FRAME + 1) as u32).await?;
    assert!(ipc::read_frame::<_, Value>(&mut server).await.is_err());
    let (mut client, mut server) = tokio::io::duplex(64);
    client.write_u32(10).await?;
    client.write_all(b"{}").await?;
    client.shutdown().await?;
    assert!(ipc::read_frame::<_, Value>(&mut server).await.is_err());
    Ok(())
}
struct Echo;
#[async_trait]
impl Handler for Echo {
    async fn call(&self, client: &str, _call: Call) -> tiny_shell_mcp::contracts::Result<Value> {
        Ok(json!({"client":client}))
    }
}
#[tokio::test]
async fn real_local_transport_authenticates_and_has_exclusive_owner() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::new(directory.path())?;
    let client = store.register("test")?;
    let listener = ipc::Listener::bind(directory.path())?;
    assert!(ipc::Listener::bind(directory.path()).is_err());
    let task = tokio::spawn(listener.run(store.clone(), Arc::new(Echo)));
    let result = ipc::invoke(directory.path(), &client.id, "get_status", json!({}))
        .await
        .map_err(|e| anyhow::anyhow!(e.code))?;
    assert_eq!(result["data"]["client"], client.id);
    store.revoke(&client.id)?;
    assert!(
        ipc::invoke(directory.path(), &client.id, "get_status", json!({}))
            .await
            .is_err()
    );
    task.abort();
    let _ = task.await;
    Ok(())
}
