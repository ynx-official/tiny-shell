//! Only the desktop can construct RestoreFiles. Reopen a dedicated session
//! under the originating authorization and await its actual terminal result.
use super::Service;
use crate::sftp::mcp_service::backups::{Manage, Manifest};
use serde_json::{Value, json};
use std::sync::Arc;
use tiny_shell_mcp::{
    contracts::{Call, Failure, RestoreFiles, Result},
    engine::{EngineHandler, InternalClient, Remote},
    ipc::Handler,
    policy::Mode,
};

enum Origin {
    Ai(InternalClient, crate::ai::FileRecovery),
    External(EngineHandler, String),
}
impl Drop for Origin {
    fn drop(&mut self) {
        if let Self::Ai(client, _) = self {
            let _ = client.stop();
        }
    }
}
impl Origin {
    async fn call(&self, call: Call) -> Result<Value> {
        match self {
            Self::Ai(client, lease) => {
                let mut cancel = lease.cancel.clone();
                if *cancel.borrow() {
                    return Err(Failure::new("CANCELLED"));
                }
                tokio::select! {
                    result=client.call(call)=>result,
                    _=cancel.changed()=>Err(Failure::new("CANCELLED")),
                }
            }
            Self::External(handler, id) => handler.call(id, call).await,
        }
    }
    async fn complete(&self, call: Call) -> Result<Value> {
        let ticket = self.call(call).await?;
        let task = ticket["task_id"]
            .as_str()
            .ok_or_else(|| Failure::new("TASK_NOT_FOUND"))?;
        loop {
            let result = self
                .call(Call::parse(
                    "get_task",
                    json!({"task_id":task,"wait_ms":10000}),
                )?)
                .await?;
            match result["state"].as_str() {
                Some("queued" | "running" | "awaiting_user" | "cancel_requested") => continue,
                Some("succeeded") => return Ok(result["result"].clone()),
                _ => {
                    return Err(Failure::new(
                        result["error"]["code"]
                            .as_str()
                            .unwrap_or("OUTCOME_UNKNOWN"),
                    ));
                }
            }
        }
    }
}

impl Service {
    async fn recovery_origin(self: &Arc<Self>, record: &Manifest) -> Result<Origin> {
        let target = self
            .remote
            .targets()
            .await?
            .into_iter()
            .find(|t| t.id == record.target)
            .ok_or_else(|| Failure::new("TARGET_CHANGED"))?;
        if !self
            .remote
            .backups
            .matches_target(&target, &record.binding)
            .await?
        {
            return Err(Failure::new("TARGET_CHANGED"));
        }
        if let Some(id) = record.client.strip_prefix("ai:") {
            let ai = crate::app::ai::service().map_err(|_| Failure::new("AI_UNAVAILABLE"))?;
            let lease = ai.reserve_recovery(id, &target)?;
            let client = self
                .engine
                .checked_internal_client_with_mode(id, target, lease.mode)
                .await?;
            if client.mode()? == Mode::ReadOnly {
                return Err(Failure::new("PERMISSION_DENIED"));
            }
            Ok(Origin::Ai(client, lease))
        } else {
            if self.engine.policy()?.mode == Mode::ReadOnly {
                return Err(Failure::new("PERMISSION_DENIED"));
            }
            Ok(Origin::External(
                EngineHandler(self.engine.clone()),
                record.client.clone(),
            ))
        }
    }

    pub(crate) async fn restore(
        self: &Arc<Self>,
        tasks: Vec<String>,
        entry: Option<usize>,
    ) -> Result<()> {
        let inventory = self.remote.backups.manage(Manage::Inspect).await?;
        let first = inventory
            .records
            .iter()
            .find(|r| tasks.first() == Some(&r.task))
            .ok_or_else(|| Failure::new("BACKUP_MISSING"))?;
        let origin = self.recovery_origin(first).await?;
        let request = || uuid::Uuid::new_v4().to_string();
        let opened = origin
            .complete(Call::parse(
                "open_session",
                json!({"connection_id":first.target,"request_id":request()}),
            )?)
            .await?;
        let session = opened["session_id"]
            .as_str()
            .ok_or_else(|| Failure::new("SESSION_NOT_FOUND"))?;
        let result = origin
            .complete(Call::RestoreFiles(RestoreFiles {
                session_id: session.into(),
                request_id: request(),
                tasks,
                entry,
            }))
            .await;
        if matches!(origin, Origin::External(..)) {
            let _ = origin
                .complete(Call::parse(
                    "close_session",
                    json!({"session_id":session,"request_id":request()}),
                )?)
                .await;
        }
        result.map(|_| ())
    }
}
