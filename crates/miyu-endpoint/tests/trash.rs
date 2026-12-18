//! 原生会话回收站 RPC：`trash.list`、`session.restore`、`trash.purge`、`trash.clear`。

use std::sync::Arc;

use serde_json::json;

use miyu_kernel::id::SessionId;
use miyu_session::testkit::{Play, Script};

use crate::support::deleting::*;
use crate::support::*;

#[tokio::test]
async fn delete_list_restore_and_delete_again_round_trip() {
    let home = Home::new();
    let script = Script::new([Play::Says("好。")]);
    let mut client = Client::connect(home.core(&script));
    client.hello().await;
    let work = home.work.to_string_lossy().into_owned();
    let session = client.create("c1", &work).await;
    client.say("m1", &session, "在吗").await;
    home.until_turns(&session, 1).await;

    // 初始回收站为空。
    let empty = client.call("tl0", "trash.list", json!({})).await;
    assert_eq!(empty["result"]["sessions"], json!([]), "{empty}");

    // 删除后出现在 trash.list 中，带摘要字段。
    let (_, del1) = delete(&mut client, "d1", &session).await;
    assert_eq!(del1["result"], json!({}), "{del1}");
    let list1 = client.call("tl1", "trash.list", json!({})).await;
    let rows = list1["result"]["sessions"]
        .as_array()
        .expect("sessions 数组");
    assert_eq!(rows.len(), 1, "{list1}");
    assert_eq!(rows[0]["session"], json!(session));
    assert!(rows[0]["deleted_at"].is_string(), "{list1}");
    assert!(rows[0]["bytes"].as_u64().unwrap_or(0) > 0, "{list1}");
    assert_eq!(rows[0]["preview"], json!("在吗"), "{list1}");
    assert!(rows[0]["last_active"].is_string(), "{list1}");

    // 恢复后回到 sessions/ 和 session.list，回收站为空。
    let restored = client
        .call("r1", "session.restore", json!({"session": session}))
        .await;
    assert_eq!(restored["result"]["session"], json!(session), "{restored}");
    assert_eq!(
        restored["result"]["restored"],
        json!([session]),
        "{restored}"
    );
    assert!(in_place(&home, &session), "恢复后原目录应回来");
    assert!(!trashed(&home, &session).exists(), "回收站条目应已移走");
    assert!(
        !home
            .root
            .session_dir(&SessionId::parse(&session).expect("合写法"))
            .join("deleted_at")
            .exists()
    );
    assert_eq!(listed(&mut client, "l1").await, [session.as_str()]);
    let list2 = client.call("tl2", "trash.list", json!({})).await;
    assert_eq!(list2["result"]["sessions"], json!([]), "{list2}");

    // 再次删除应成功。
    let (_, del2) = delete(&mut client, "d2", &session).await;
    assert_eq!(del2["result"], json!({}), "{del2}");
    assert!(trashed(&home, &session).exists());
}

#[tokio::test]
async fn purge_and_clear_remove_trashed_sessions() {
    let home = Home::new();
    let script = Script::new([]);
    let mut client = Client::connect(home.core(&script));
    client.hello().await;
    let work = home.work.to_string_lossy().into_owned();
    let s1 = client.create("c1", &work).await;
    let s2 = client.create("c2", &work).await;
    let s3 = client.create("c3", &work).await;
    delete(&mut client, "d1", &s1).await;
    delete(&mut client, "d2", &s2).await;
    delete(&mut client, "d3", &s3).await;

    // 单条彻底删除 s1。
    let p1 = client
        .call("p1", "trash.purge", json!({"session": s1}))
        .await;
    assert_eq!(p1["result"]["removed"], json!(1), "{p1}");
    assert_eq!(p1["result"]["sessions"], json!([s1]), "{p1}");
    assert!(!trashed(&home, &s1).exists());
    assert!(trashed(&home, &s2).exists());

    // 再次彻底删除 s1 幂等返回 removed: 0。
    let p2 = client
        .call("p2", "trash.purge", json!({"session": s1}))
        .await;
    assert_eq!(p2["result"]["removed"], json!(0), "{p2}");
    assert_eq!(p2["result"]["sessions"], json!([]), "{p2}");

    // 清空剩余 s2、s3。
    let cleared = client.call("cl1", "trash.clear", json!({})).await;
    assert_eq!(cleared["result"]["removed"], json!(2), "{cleared}");
    assert_eq!(cleared["result"]["failed"], json!([]), "{cleared}");
    assert!(!trashed(&home, &s2).exists());
    assert!(!trashed(&home, &s3).exists());

    // 恢复不存在的会话返回 session_not_found，非法 ID 返回 bad_params。
    let missing = client
        .call("r_missing", "session.restore", json!({"session": s1}))
        .await;
    assert_eq!(
        missing["error"]["data"]["reason"],
        json!("session_not_found"),
        "{missing}"
    );
    let bad = client
        .call("b1", "session.restore", json!({"session": "../etc"}))
        .await;
    assert_eq!(bad["error"]["data"]["reason"], json!("bad_params"), "{bad}");
}

#[tokio::test]
async fn restore_moves_parent_and_child_family_and_refuses_conflicts() {
    let home = Home::new();
    let router = Router(Arc::new(vec![
        (
            "派一个去查",
            Script::new([
                Play::calls(&[("subagent", &agent("查 A"))]),
                Play::Says("派出去了。"),
            ]),
        ),
        ("查 A", Script::new([Play::Holds])),
    ]));
    let mut client = Client::connect(home.core_with_models(Arc::new(router), base_tools()));
    client.hello().await;
    let work = home.work.to_string_lossy().into_owned();
    let parent = client.create("c1", &work).await;
    client.say("m1", &parent, "派一个去查").await;
    home.until_turns(&parent, 1).await;
    let child = started_child(&home.log(&parent)).expect("派出去了子代理");
    let child_id = child.as_str().to_string();

    // 删除父会话时连同子会话一起移入回收处。
    let (_, del) = delete(&mut client, "d1", &parent).await;
    assert_eq!(del["result"], json!({}), "{del}");
    assert!(trashed(&home, &parent).exists());
    assert!(trashed(&home, &child_id).exists());

    // 子会话位置存在同名目录冲突时，整组拒绝并返回 session_exists，父子都留在回收处。
    let conflict_dir = home.root.session_dir(&child);
    std::fs::create_dir_all(&conflict_dir).expect("建得了冲突目录");
    let refused = client
        .call("r_conflict", "session.restore", json!({"session": parent}))
        .await;
    assert_eq!(
        refused["error"]["data"]["reason"],
        json!("session_exists"),
        "子会话冲突应整组拒：{refused}"
    );
    assert!(trashed(&home, &parent).exists());
    assert!(trashed(&home, &child_id).exists());
    std::fs::remove_dir_all(&conflict_dir).expect("清得掉冲突目录");

    // 无冲突时整组恢复，父子均回到 sessions/ 且回收处清空。
    let restored = client
        .call("r_ok", "session.restore", json!({"session": parent}))
        .await;
    assert_eq!(restored["result"]["session"], json!(parent), "{restored}");
    assert_eq!(
        restored["result"]["restored"],
        json!([parent, child_id]),
        "{restored}"
    );
    assert!(in_place(&home, &parent));
    assert!(in_place(&home, &child_id));
    assert!(!trashed(&home, &parent).exists());
    assert!(!trashed(&home, &child_id).exists());
    let empty = client.call("tl", "trash.list", json!({})).await;
    assert_eq!(empty["result"]["sessions"], json!([]), "{empty}");
}
