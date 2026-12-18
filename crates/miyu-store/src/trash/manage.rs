//! 回收处的列出、恢复与单条彻底删除（`internal/blueprint/store.md` 第 12 条）。
//!
//! 所有公开入口都标注 `#[inline(never)]`：核心启动和常规对话路径不执行这一模块，避免把冷代码页拉进常驻内存
//! （`perf.md`「排函数」）。

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io;
use std::path::Path;

use miyu_kernel::event::Body;
use miyu_kernel::id::SessionId;
use miyu_kernel::time::Timestamp;

use super::{DELETED_AT, deleted_at, keep_usage};
use crate::durable::{create_dir, sync_dir};
use crate::index::Row;
use crate::log::{first_event, read_marked};
use crate::root::DataRoot;

/// 回收处里的一条会话记录，带给头展示用的轻量摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashedSession {
    /// 会话编号。
    pub session: SessionId,
    /// 删进回收处的时刻。
    pub deleted_at: Timestamp,
    /// 目录内所有普通文件的总字节数。
    pub bytes: u64,
    /// 父会话编号（子会话才有）。
    pub parent: Option<SessionId>,
    /// 标题：空的是没有。
    pub title: String,
    /// 第一句话的预览：空的是没有。
    pub preview: String,
    /// 工作目录。
    pub cwd: Option<String>,
    /// 人格。
    pub persona: Option<String>,
    /// 最近一次动静的时刻；日志读不出来的为空。
    pub last_active: Option<Timestamp>,
}

/// 恢复回收处会话失败的原因。
#[derive(Debug)]
pub enum RestoreError {
    /// 回收处里没有这个会话。
    NotFound,
    /// 活动会话目录 `sessions/` 里已经有同编号目录（含该会话或其子孙会话）。
    Conflict(SessionId),
    /// 读写、改名或同步失败。
    Io(io::Error),
}

impl From<io::Error> for RestoreError {
    fn from(error: io::Error) -> RestoreError {
        RestoreError::Io(error)
    }
}

/// 列出回收处里的会话，按 `deleted_at` 倒序（最新删的在前），同一时刻按会话编号排序。
/// 名字不合会话编号写法的、读不出 `deleted_at` 的条目跳过；回收处还不存在时交回空列表。
/// 单个会话日志损坏时不阻塞列表，仅省略其摘要字段。
///
/// # Errors
///
/// 回收处目录读不了。
#[inline(never)]
pub fn list(root: &DataRoot) -> io::Result<Vec<TrashedSession>> {
    let entries = match fs::read_dir(root.trashed_sessions()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut items = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(session) = entry
            .file_name()
            .to_str()
            .and_then(|name| SessionId::parse(name).ok())
        else {
            continue;
        };
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(deleted_at) = deleted_at(&dir) else {
            continue;
        };
        let bytes = dir_bytes(&dir);
        let row = summarize(&dir, session.clone());
        let (parent, title, preview, cwd, persona, last_active) = match row {
            Some(row) => (
                row.parent,
                row.title,
                row.preview,
                row.cwd,
                row.persona,
                Some(row.last_active),
            ),
            None => (None, String::new(), String::new(), None, None, None),
        };
        items.push(TrashedSession {
            session,
            deleted_at,
            bytes,
            parent,
            title,
            preview,
            cwd,
            persona,
            last_active,
        });
    }
    items.sort_by(|a, b| {
        b.deleted_at
            .unix_millis()
            .cmp(&a.deleted_at.unix_millis())
            .then_with(|| a.session.as_str().cmp(b.session.as_str()))
    });
    Ok(items)
}

/// 把会话 `session` 连同回收处里属于它的子孙会话整组挪回 `sessions/`，并移除各目录的 `deleted_at`。
///
/// 落盘前先核对整组在 `sessions/` 里都没有同编号冲突；中途改名失败时把已移回的目录移回回收处。
/// 交回整组恢复的会话编号（主会话在前，子孙在后）。
///
/// # Errors
///
/// - [`RestoreError::NotFound`]：回收处里没有 `session`；
/// - [`RestoreError::Conflict`]：`sessions/` 中已存在 `session` 或其某个子孙的同编号目录；
/// - [`RestoreError::Io`]：建目录、改名、删 `deleted_at` 或同步目录失败。
#[inline(never)]
pub fn restore(root: &DataRoot, session: &SessionId) -> Result<Vec<SessionId>, RestoreError> {
    let trash = root.trashed_sessions();
    if !trash.join(session.as_str()).is_dir() {
        return Err(RestoreError::NotFound);
    }
    let family = trashed_descendants(&trash, session)?;
    let order: Vec<SessionId> = std::iter::once(session.clone()).chain(family).collect();
    for id in &order {
        if root.session_dir(id).symlink_metadata().is_ok() {
            return Err(RestoreError::Conflict(id.clone()));
        }
    }
    let sessions_dir = root.sessions_dir();
    create_dir(&sessions_dir)?;
    let mut moved = Vec::with_capacity(order.len());
    for id in &order {
        let from = trash.join(id.as_str());
        let to = root.session_dir(id);
        if let Err(error) = fs::rename(&from, &to) {
            for back in moved.iter().rev() {
                drop(fs::rename(
                    root.session_dir(back),
                    trash.join(back.as_str()),
                ));
            }
            return Err(RestoreError::Io(error));
        }
        moved.push(id.clone());
    }
    for id in &moved {
        let dir = root.session_dir(id);
        match fs::remove_file(dir.join(DELETED_AT)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(RestoreError::Io(error)),
        }
        sync_dir(&dir)?;
    }
    sync_dir(&sessions_dir)?;
    sync_dir(&trash)?;
    Ok(moved)
}

/// 彻底删掉回收处里的单个会话 `session`（连同回收处里属于它的子孙会话）：
/// 按最深子会话到父会话的顺序，先往 `journal.jsonl` 留用量底（`usage.purged`），再连目录整个删掉。
/// 交回本次实际删掉的会话编号；本来就不在的交回空列表。
///
/// # Errors
///
/// 读回收处失败、留不了用量底、删不掉目录或同步不了回收处目录。
#[inline(never)]
pub fn purge_one(
    root: &DataRoot,
    session: &SessionId,
    now: Timestamp,
) -> io::Result<Vec<SessionId>> {
    let trash = root.trashed_sessions();
    if !trash.join(session.as_str()).is_dir() {
        return Ok(Vec::new());
    }
    let family = trashed_descendants(&trash, session)?;
    let order: Vec<SessionId> = family.into_iter().rev().chain([session.clone()]).collect();
    let mut removed = Vec::with_capacity(order.len());
    for id in order {
        let dir = trash.join(id.as_str());
        if !dir.is_dir() {
            continue;
        }
        if let Err(why) = keep_usage(root, &id, &dir, now) {
            return Err(io::Error::other(why));
        }
        match fs::remove_dir_all(&dir) {
            Ok(()) => removed.push(id),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    if !removed.is_empty() {
        sync_dir(&trash)?;
    }
    Ok(removed)
}

/// 照回收处里各会话的 `session.created` 认出 `id` 派出去的子孙会话，广度优先（浅在前、深在后）。
fn trashed_descendants(trash: &Path, id: &SessionId) -> io::Result<Vec<SessionId>> {
    let entries = match fs::read_dir(trash) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut children: BTreeMap<SessionId, Vec<SessionId>> = BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        let Some(child) = entry
            .file_name()
            .to_str()
            .and_then(|name| SessionId::parse(name).ok())
        else {
            continue;
        };
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        if let Ok(event) = first_event(&dir)
            && let Body::SessionCreated(created) = event.body
            && let Some(parent) = created.parent
        {
            children.entry(parent).or_default().push(child);
        }
    }
    for list in children.values_mut() {
        list.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    }
    let mut found = Vec::new();
    let mut queue = VecDeque::from([id.clone()]);
    while let Some(parent) = queue.pop_front() {
        for child in children.remove(&parent).unwrap_or_default() {
            queue.push_back(child.clone());
            found.push(child);
        }
    }
    Ok(found)
}

/// 从回收处目录读出这个会话的摘要行；日志缺失或首条读不懂时交回 `None`。
fn summarize(dir: &Path, id: SessionId) -> Option<Row> {
    let first = first_event(dir).ok()?;
    let mut row = Row::new(id, &first)?;
    drop(read_marked(dir, None, |events| {
        for event in &events {
            row.see(event);
        }
        true
    }));
    Some(row)
}

/// 统计目录 `dir` 内普通文件的总字节数；单个条目读不了时跳过，不影响列表。
fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(dir_bytes(&path));
            }
        }
    }
    total
}
