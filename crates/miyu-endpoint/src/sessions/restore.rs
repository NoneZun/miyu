//! 从回收处恢复会话（`internal/blueprint/protocol.md` 的 `session.restore`）。
//!
//! 会话表拿着锁办完一整件，避免与并发造会话、载入或删会话撞上：
//! 1. 在阻塞线程中调用 [`miyu_store::trash::restore`]，把目标会话连同回收处里的子孙会话整组移回 `sessions/` 并删掉 `deleted_at`；
//! 2. 任一成员在 `sessions/` 中已有同编号目录时，整组拒绝并返回 `session_exists`；
//! 3. 移回成功后，为每个恢复的会话推送会话列表变化，并在后台接回回合检索库。

use std::sync::Arc;

use miyu_kernel::id::SessionId;
use miyu_store::trash::{self, RestoreError};

use super::Sessions;
use crate::Core;
use crate::refusal::Refusal;

impl Sessions {
    /// 从回收处恢复会话 `id`（连同回收处里属于它的子孙会话），交回整组恢复的会话编号。
    pub(crate) async fn restore(
        &self,
        core: &Arc<Core>,
        id: &SessionId,
    ) -> Result<Vec<SessionId>, Refusal> {
        let _open = self.open.lock().await;
        let (root, target) = (core.root.clone(), id.clone());
        let restored = tokio::task::spawn_blocking(move || trash::restore(&root, &target)).await;
        let restored = match restored {
            Ok(Ok(restored)) => restored,
            Ok(Err(RestoreError::NotFound)) => return Err(Refusal::NOT_FOUND),
            Ok(Err(RestoreError::Conflict(conflict))) => {
                return Err(Refusal::session_exists(conflict.as_str()));
            }
            Ok(Err(RestoreError::Io(error))) => {
                tracing::warn!(
                    target: "miyu::endpoint",
                    session = id.as_str(),
                    error = %error,
                    "session not restored"
                );
                return Err(Refusal::INTERNAL);
            }
            Err(error) => {
                tracing::error!(
                    target: "miyu::endpoint",
                    panic = error.is_panic(),
                    "restore panicked"
                );
                return Err(Refusal::INTERNAL);
            }
        };
        for session in &restored {
            core.listing.changed(core, session.clone());
        }
        if !restored.is_empty() {
            core.memory.index_imported(restored.clone());
        }
        Ok(restored)
    }
}
