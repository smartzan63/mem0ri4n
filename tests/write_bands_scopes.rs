//! The write bands judge only rows of the writer's own scope, and a shared
//! copy never archives a team row, even when its edit covers it.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking; helpers outside #[test] functions too"
)]

mod common;

use common::{key_spec, serve, state};
use mem0ri4n::auth::KeyMap;
use serde_json::json;

const ALICE: &str = "alice-key";
const TEAM: &str = "team-key";

async fn srv() -> common::Srv {
    let keys = KeyMap::parse(&key_spec(&[
        (ALICE, "w=alice:r=alice,team:s=team"),
        (TEAM, "w=team"),
    ]))
    .unwrap();
    serve(state(keys, 0.85, 0.5)).await
}

async fn archived(s: &common::Srv, key: &str, id: &str) -> bool {
    let m = s
        .tool(Some(key), "memory", json!({"operation": "get", "id": id}))
        .await
        .ok();
    m["archived"].as_bool().unwrap()
}

#[tokio::test]
async fn a_write_never_archives_or_links_a_row_of_a_readable_scope() {
    let s = srv().await;
    let team = s.create(TEAM, "zebra deploy notes axis1", &[]).await;
    let out = s
        .tool(
            Some(ALICE),
            "memory",
            json!({"operation": "create", "category": "insights",
                   "content": "zebra deploy notes axis1 with every detail and more"}),
        )
        .await
        .ok();
    assert!(
        out.get("superseded").is_none() && out.get("linked").is_none(),
        "{out}"
    );
    assert!(!archived(&s, TEAM, &team).await);

    // Control: the same pair inside one scope is archived.
    let old = s.create(ALICE, "zebra rollout notes axis2", &[]).await;
    let out = s
        .tool(
            Some(ALICE),
            "memory",
            json!({"operation": "create", "category": "insights",
                   "content": "zebra rollout notes axis2 with every detail and more"}),
        )
        .await
        .ok();
    assert_eq!(out["superseded"], json!([old]), "{out}");
    assert!(archived(&s, ALICE, &old).await);
}

#[tokio::test]
async fn an_edited_shared_copy_links_a_team_row_but_never_archives_it() {
    let s = srv().await;
    let team_row = s.create(TEAM, "zebra release checklist axis3", &[]).await;
    let source = s.create(ALICE, "zebra release axis3", &[]).await;
    let shared = s
        .tool(
            Some(ALICE),
            "memory",
            json!({"operation": "share", "id": source}),
        )
        .await
        .ok();
    let copy = shared["provenance"]["copy_id"]
        .as_str()
        .unwrap()
        .to_string();

    // The team edits the copy until it covers the team row.
    let out = s
        .tool(
            Some(TEAM),
            "memory",
            json!({"operation": "update", "id": copy,
                   "content": "zebra release checklist axis3 and the rollback steps"}),
        )
        .await
        .ok();
    assert!(out.get("superseded").is_none(), "{out}");
    assert_eq!(out["linked"], json!([team_row]), "{out}");
    assert!(!archived(&s, TEAM, &team_row).await);

    // Control: an ordinary team write with the same text does archive it.
    let out = s
        .tool(
            Some(TEAM),
            "memory",
            json!({"operation": "create", "category": "insights",
                   "content": "zebra release checklist axis3 and the rollback steps v2"}),
        )
        .await
        .ok();
    let superseded = out["superseded"].as_array().unwrap();
    assert!(superseded.contains(&json!(team_row)), "{out}");
}
