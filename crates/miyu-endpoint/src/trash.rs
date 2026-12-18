//! 原生会话回收站：`trash.list`、`session.restore`、`trash.purge`、`trash.clear`。
//!
//! - `session.restore` 照顺序答、经会话表锁协调，恢复后立即可被后续 `session.list` 看见；
//! - `trash.list`、`trash.purge`、`trash.clear` 走后台答（`methods/later.rs`），不挡同一连接上的其他请求。

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use miyu_kernel::id::SessionId;
use miyu_store::trash;

use crate::Core;
use crate::refusal::Refusal;
use crate::sessions::now;

/// 运行日志的来源。
const TARGET: &str = "miyu::endpoint";

/// `session.restore`、`trash.purge` 的参数。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionParam {
    /// 要操作的会话编号。
    session: String,
}

/// `trash.list`：列出回收处里的会话，按 `deleted_at` 倒序，附带摘要信息。
pub(crate) async fn list(core: &Arc<Core>) -> Result<Value, Refusal> {
    let root = core.root.clone();
    let items = tokio::task::spawn_blocking(move || trash::list(&root))
        .await
        .map_err(|_| Refusal::INTERNAL)?
        .map_err(|error| {
            tracing::warn!(target: TARGET, error = %error, "trash not listed");
            Refusal::INTERNAL
        })?;
    let sessions: Vec<Value> = items
        .into_iter()
        .map(|item| {
            let mut row = json!({
                "session": item.session.as_str(),
                "deleted_at": item.deleted_at.to_string(),
                "bytes": item.bytes,
            });
            if let Some(parent) = &item.parent {
                row["parent"] = json!(parent.as_str());
            }
            if !item.title.is_empty() {
                row["title"] = json!(item.title);
            } else if !item.preview.is_empty() {
                row["preview"] = json!(item.preview);
            }
            if let Some(cwd) = &item.cwd {
                row["cwd"] = json!(cwd);
            }
            if let Some(persona) = &item.persona {
                row["persona"] = json!(persona);
            }
            if let Some(last_active) = &item.last_active {
                row["last_active"] = json!(last_active.to_string());
            }
            row
        })
        .collect();
    Ok(json!({ "sessions": sessions }))
}

/// `session.restore`：把会话（连同回收处里的子孙会话）移回 `sessions/`。
pub(crate) async fn restore(core: &Arc<Core>, params: SessionParam) -> Result<Value, Refusal> {
    let session = SessionId::parse(&params.session).map_err(|_| Refusal::BAD_PARAMS)?;
    let restored = core.sessions.restore(core, &session).await?;
    let ids: Vec<&str> = restored.iter().map(SessionId::as_str).collect();
    Ok(json!({
        "session": session.as_str(),
        "restored": ids,
    }))
}

/// `trash.purge`：彻底删除回收处里的单个会话（连同其子孙会话），删除前照规矩留用量底。
pub(crate) async fn purge(core: &Arc<Core>, params: SessionParam) -> Result<Value, Refusal> {
    let session = SessionId::parse(&params.session).map_err(|_| Refusal::BAD_PARAMS)?;
    let root = core.root.clone();
    let at = now();
    let removed = tokio::task::spawn_blocking(move || trash::purge_one(&root, &session, at))
        .await
        .map_err(|_| Refusal::INTERNAL)?
        .map_err(|error| {
            tracing::warn!(target: TARGET, error = %error, "trash entry not purged");
            Refusal::INTERNAL
        })?;
    let ids: Vec<&str> = removed.iter().map(SessionId::as_str).collect();
    Ok(json!({
        "removed": ids.len(),
        "sessions": ids,
    }))
}

/// `trash.clear`：清空回收处里的所有会话（先留用量底，再删除目录）。
pub(crate) async fn clear(core: &Arc<Core>) -> Result<Value, Refusal> {
    let root = core.root.clone();
    let at = now();
    let purged = tokio::task::spawn_blocking(move || trash::purge(&root, at, Duration::ZERO))
        .await
        .map_err(|_| Refusal::INTERNAL)?
        .map_err(|error| {
            tracing::warn!(target: TARGET, error = %error, "trash not cleared");
            Refusal::INTERNAL
        })?;
    let failed: Vec<Value> = purged
        .failed
        .into_iter()
        .map(|(session, error)| json!({ "session": session.as_str(), "error": error }))
        .collect();
    Ok(json!({
        "removed": purged.removed,
        "failed": failed,
    }))
}
