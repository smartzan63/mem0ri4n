//! A key never reads or writes a scope it holds no grant for, on any path:
//! the MCP tools, the console pages and API, and the remote repo index.
//!
//! Every negative has a positive control: the key that holds the grant sees
//! the same rows through the same request, and the refused key still sees
//! its own decoy, so an empty answer cannot pass for isolation.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking; helpers outside #[test] functions too"
)]

mod common;

use common::{key_spec, leaks, serve, state, Srv};
use mem0ri4n::auth::KeyMap;
use serde_json::{json, Value};

const ALICE: &str = "alice-key"; // w=alice, reads team, shares into team
const BOB: &str = "bob-key"; // w=bob, no other grant
const TEAM: &str = "team-key"; // w=team
const CAROL: &str = "carol-key"; // w=carol, reads team

const SECRETS: &[&str] = &["ALICESECRET", "TEAMSECRET", "ALICEFILE", "TEAMFILE"];

struct World {
    srv: Srv,
    alice_id: String,
    team_id: String,
}

async fn world() -> World {
    let keys = KeyMap::parse(&key_spec(&[
        (ALICE, "w=alice:r=alice,team:s=team"),
        (BOB, "w=bob"),
        (TEAM, "w=team"),
        (CAROL, "w=carol:r=carol,team"),
    ]))
    .unwrap();
    // Write bands off: every seed shares one vector, and the matrix is about
    // scopes, not about which seed supersedes which.
    let srv = serve(state(keys, 0.0, 0.0)).await;
    let alice_id = srv.create(ALICE, "zebra ALICESECRET", &["zebra-tag"]).await;
    let team_id = srv.create(TEAM, "zebra TEAMSECRET", &["zebra-tag"]).await;
    srv.create(BOB, "zebra BOBDECOY", &["zebra-tag"]).await;
    srv.create(CAROL, "zebra CAROLDECOY", &["zebra-tag"]).await;
    srv.upload_file(ALICE, "alice", "arepo", "a.md", "zebra ALICEFILE")
        .await;
    srv.upload_file(TEAM, "team", "trepo", "t.md", "zebra TEAMFILE")
        .await;
    srv.upload_file(BOB, "bob", "brepo", "b.md", "zebra BOBFILE")
        .await;
    World {
        srv,
        alice_id,
        team_id,
    }
}

/// Every MCP read a key can make, each asking for every scope there is.
fn reads(w: &World) -> Vec<(&'static str, &'static str, Value)> {
    let all = json!(["alice", "team", "bob", "carol"]);
    vec![
        (
            "list",
            "memory",
            json!({"operation": "list", "scopes": all}),
        ),
        (
            "list archived",
            "memory",
            json!({"operation": "list", "include_archived": true, "scopes": all}),
        ),
        (
            "search memory",
            "search",
            json!({"query": "zebra", "scopes": all}),
        ),
        (
            "search repo",
            "search",
            json!({"query": "zebra", "source": "repo", "scopes": all}),
        ),
        (
            "search all",
            "search",
            json!({"query": "zebra", "source": "all", "scopes": all}),
        ),
        ("catalog", "catalog", json!({"scopes": all})),
        (
            "get alice",
            "memory",
            json!({"operation": "get", "id": w.alice_id, "scopes": all}),
        ),
        (
            "get team",
            "memory",
            json!({"operation": "get", "id": w.team_id, "scopes": all}),
        ),
    ]
}

fn text_of(t: common::Tool) -> String {
    match t {
        common::Tool::Ok(v) => v.to_string(),
        common::Tool::Err(m) => m,
        common::Tool::Http(s, b) => format!("HTTP {s}: {b}"),
    }
}

#[tokio::test]
async fn mcp_reads_return_only_granted_scopes() {
    let w = world().await;
    for (what, tool, args) in reads(&w) {
        let bob = text_of(w.srv.tool(Some(BOB), tool, args.clone()).await);
        assert_eq!(leaks(&bob, SECRETS), Vec::<String>::new(), "{what}: {bob}");
        if !what.starts_with("get") {
            assert!(
                bob.contains("BOBDECOY") || bob.contains("BOBFILE"),
                "{what}: the outsider must still see its own rows: {bob}"
            );
        }

        // Carol reads team, never alice.
        let carol = text_of(w.srv.tool(Some(CAROL), tool, args.clone()).await);
        assert!(
            !carol.contains("ALICESECRET") && !carol.contains("ALICEFILE"),
            "{what}: {carol}"
        );
        if what != "get alice" {
            assert!(
                carol.contains("TEAMSECRET") || carol.contains("TEAMFILE"),
                "{what}: a team reader must see team rows: {carol}"
            );
        }

        // Positive control: alice holds both grants.
        let alice = text_of(w.srv.tool(Some(ALICE), tool, args).await);
        assert!(
            !alice.contains("BOBDECOY") && !alice.contains("BOBFILE"),
            "{what}: {alice}"
        );
        if what != "get team" {
            assert!(
                alice.contains("ALICESECRET") || alice.contains("ALICEFILE"),
                "{what}: {alice}"
            );
        }
    }
}

#[tokio::test]
async fn stats_count_only_granted_scopes() {
    let w = world().await;
    let all = json!({"scopes": ["alice", "team", "bob", "carol"]});
    let bob_all = w.srv.tool(Some(BOB), "stats", all.clone()).await.ok();
    let bob_own = w.srv.tool(Some(BOB), "stats", json!({})).await.ok();
    assert_eq!(
        bob_all, bob_own,
        "asking for more scopes changed bob's stats"
    );
    let alice_all = w.srv.tool(Some(ALICE), "stats", all).await.ok();
    let alice_own = w.srv.tool(Some(ALICE), "stats", json!({})).await.ok();
    assert_ne!(
        alice_all, alice_own,
        "control: alice's team grant must count"
    );
}

#[tokio::test]
async fn writes_never_touch_another_scope() {
    let w = world().await;
    let s = &w.srv;
    for (key, id) in [
        (BOB, &w.alice_id),
        (BOB, &w.team_id),
        (CAROL, &w.team_id),
        (ALICE, &w.team_id),
    ] {
        let e = s
            .tool(
                Some(key),
                "memory",
                json!({"operation": "update", "id": id, "content": "zebra OVERWRITTEN"}),
            )
            .await
            .err();
        assert!(e.contains("not found"), "{key} update {id}: {e}");
        let e = s
            .tool(
                Some(key),
                "memory",
                json!({"operation": "update", "id": id, "archived": true}),
            )
            .await
            .err();
        assert!(e.contains("not found"), "{key} archive {id}: {e}");
        let d = s
            .tool(
                Some(key),
                "memory",
                json!({"operation": "delete", "id": id}),
            )
            .await
            .ok();
        assert_eq!(d["deleted"], json!(false), "{key} delete {id}");
    }
    for (owner, id, marker) in [
        (ALICE, &w.alice_id, "ALICESECRET"),
        (TEAM, &w.team_id, "TEAMSECRET"),
    ] {
        let m = s
            .tool(Some(owner), "memory", json!({"operation": "get", "id": id}))
            .await
            .ok();
        assert!(m["content"].as_str().unwrap().contains(marker), "{m}");
        assert_eq!(m["archived"], json!(false), "{m}");
    }

    // A create names no scope: tool arguments cannot redirect it.
    let created = s
        .tool(
            Some(BOB),
            "memory",
            json!({"operation": "create", "content": "zebra BOBPLANT", "category": "insights",
                   "scope": "alice", "scopes": ["alice"], "write_scope": "alice"}),
        )
        .await
        .ok();
    assert_eq!(created["scope"], json!("bob"), "{created}");
    let alice_view = text_of(
        s.tool(
            Some(ALICE),
            "memory",
            json!({"operation": "list", "scopes": ["alice", "team"]}),
        )
        .await,
    );
    assert!(!alice_view.contains("BOBPLANT"), "{alice_view}");

    // Control: the owner's own update goes through.
    let m = s
        .tool(
            Some(ALICE),
            "memory",
            json!({"operation": "update", "id": w.alice_id, "content": "zebra ALICESECRET v2"}),
        )
        .await
        .ok();
    assert_eq!(m["scope"], json!("alice"));
}

#[tokio::test]
async fn share_copies_only_from_the_write_scope_into_the_share_scope() {
    let w = world().await;
    let s = &w.srv;
    let bob_id = s.create(BOB, "zebra BOBSHARE", &[]).await;

    let e = s
        .tool(
            Some(BOB),
            "memory",
            json!({"operation": "share", "id": bob_id}),
        )
        .await
        .err();
    assert!(e.contains("no share scope"), "{e}");
    // Readable is not shareable: the team row is not in alice's write scope.
    for id in [&bob_id, &w.team_id] {
        let e = s
            .tool(
                Some(ALICE),
                "memory",
                json!({"operation": "share", "id": id}),
            )
            .await
            .err();
        assert!(e.contains("not found"), "{e}");
    }
    for arg in ["target", "scope", "to", "destination"] {
        let e = s
            .tool(
                Some(ALICE),
                "memory",
                json!({"operation": "share", "id": w.alice_id, arg: "bob"}),
            )
            .await
            .err();
        assert!(e.contains(arg), "{arg}: {e}");
    }

    let out = s
        .tool(
            Some(ALICE),
            "memory",
            json!({"operation": "share", "id": w.alice_id}),
        )
        .await
        .ok();
    // The answer is a receipt, never the team copy's content (P7).
    assert!(out.get("memory").is_none(), "{out}");
    let copy = out["provenance"]["copy_id"].as_str().unwrap().to_string();
    assert_eq!(out["provenance"]["dest_scope"], json!("team"), "{out}");
    let get = json!({"operation": "get", "id": copy, "scopes": ["team"]});
    let e = s.tool(Some(BOB), "memory", get.clone()).await.err();
    assert!(e.contains("not found"), "{e}");
    let c = s.tool(Some(CAROL), "memory", get).await.ok();
    assert!(c["content"].as_str().unwrap().contains("ALICESECRET"));
}

#[tokio::test]
async fn repo_index_refuses_ungranted_scopes_on_every_endpoint() {
    let w = world().await;
    let s = &w.srv;
    let reads = [
        "/repo-index/state?repo=arepo&scope=alice",
        "/repo-index/hashes?repo=arepo&scope=alice",
    ];
    for path in reads {
        assert_eq!(s.get(path, Some(BOB), &[]).await.0, 403, "{path}");
        assert_eq!(s.get(path, None, &[]).await.0, 401, "{path}");
        assert_eq!(s.get(path, Some("nope"), &[]).await.0, 401, "{path}");
        let (st, _, body) = s.get(path, Some(ALICE), &[]).await;
        assert_eq!(st, 200, "control {path}: {body}");
    }
    // Carol reads team but does not write it.
    let (st, _, body) = s
        .get("/repo-index/hashes?repo=trepo&scope=team", Some(CAROL), &[])
        .await;
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("t.md"), "{body}");

    let writes = [
        ("/repo-index/lease", json!({"op": "acquire"})),
        ("/repo-index/file", json!({"path": "a.md", "rows": []})),
        ("/repo-index/delete", json!({"path": "a.md"})),
        ("/repo-index/rename", json!({"from": "a.md", "to": "x.md"})),
        (
            "/repo-index/marker",
            json!({"commit": "abc", "dirty": [], "bump": true}),
        ),
    ];
    for (path, extra) in &writes {
        for (key, scope, repo) in [
            (BOB, "alice", "arepo"),
            (CAROL, "team", "trepo"),
            (ALICE, "team", "trepo"),
        ] {
            let mut body = json!({"repo": repo, "scope": scope, "holder": "h"});
            for (k, v) in extra.as_object().unwrap() {
                body[k] = v.clone();
            }
            let (st, t) = s.post_json(path, Some(key), &body).await;
            assert_eq!(st, 403, "{key} {path} scope={scope}: {t}");
            let (st, _) = s.post_json(path, None, &body).await;
            assert_eq!(st, 401, "no key {path}");
        }
    }
    // Nothing moved: both files are still where their owners put them.
    for (key, q, file) in [
        (ALICE, "repo=arepo&scope=alice", "a.md"),
        (TEAM, "repo=trepo", "t.md"),
    ] {
        let (_, _, body) = s
            .get(&format!("/repo-index/hashes?{q}"), Some(key), &[])
            .await;
        assert!(body.contains(file), "{body}");
    }
}

/// Every console route a browser can reach, asking for every scope.
fn console_paths(w: &World) -> Vec<String> {
    let sc = "scopes=alice,team,bob,carol";
    vec![
        format!("/console/api/overview?{sc}"),
        format!("/console/api/tag?t=zebra-tag&{sc}"),
        format!("/console/api/memory?id={}&{sc}", w.alice_id),
        format!("/console/api/memory?id={}&{sc}", w.team_id),
        format!("/console/api/search?q=zebra&{sc}"),
        format!("/console/api/feed?filter=all&{sc}"),
        format!("/console/api/stats?{sc}"),
        format!("/console/api/file?scope=alice&repo=arepo&path=a.md&{sc}"),
        format!("/console/api/file?scope=team&repo=trepo&path=t.md&{sc}"),
        format!("/console/data?{sc}"),
        format!("/console?{sc}"),
        // No selection: the console reads every granted scope.
        "/console/api/feed?filter=all".to_string(),
        "/console/api/search?q=zebra".to_string(),
        "/console/data".to_string(),
    ]
}

#[tokio::test]
async fn console_never_shows_an_ungranted_scope() {
    let w = world().await;
    let s = &w.srv;
    let mut alice_saw = Vec::new();
    for path in console_paths(&w) {
        for (how, key, cookie) in [
            ("header", Some(BOB), None),
            ("cookie", None, Some(format!("mem0ri4n_key={BOB}"))),
        ] {
            let h: Vec<(&str, &str)> = cookie.iter().map(|c| ("cookie", c.as_str())).collect();
            let (st, _, body) = s.get(&path, key, &h).await;
            assert!(st == 200 || st == 404, "{how} {path}: {st} {body}");
            assert_eq!(
                leaks(&body, SECRETS),
                Vec::<String>::new(),
                "{how} {path}: {body}"
            );
        }
        let (st, _, body) = s.get(&path, Some(CAROL), &[]).await;
        assert!(
            !body.contains("ALICESECRET") && !body.contains("ALICEFILE"),
            "carol {path}: {st} {body}"
        );

        let (_, _, body) = s.get(&path, Some(ALICE), &[]).await;
        alice_saw.extend(leaks(&body, SECRETS));
    }
    // Control: the same routes do carry the secrets for the key that holds them.
    for m in SECRETS {
        assert!(alice_saw.iter().any(|s| s == m), "alice never saw {m}");
    }
    // And the outsider's own rows do come back.
    let (_, _, body) = s.get("/console/api/search?q=zebra", Some(BOB), &[]).await;
    assert!(body.contains("BOBDECOY"), "{body}");
}

#[tokio::test]
async fn no_key_or_an_unknown_key_reads_nothing() {
    let w = world().await;
    let s = &w.srv;
    for path in console_paths(&w) {
        for key in [None, Some("not-a-key"), Some("")] {
            let (st, _, body) = s.get(&path, key, &[]).await;
            assert_eq!(
                leaks(&body, SECRETS),
                Vec::<String>::new(),
                "{path}: {body}"
            );
            if path.starts_with("/console?") {
                // The page answers with the sign-in form instead.
                assert!(body.contains("/console/login"), "{path}: {body}");
            } else {
                assert_eq!(st, 401, "{key:?} {path}: {body}");
            }
        }
    }
    for key in [None, Some("not-a-key"), Some("")] {
        match s.tool(key, "memory", json!({"operation": "list"})).await {
            common::Tool::Http(401, _) => {}
            other => panic!("{key:?}: {other:?}"),
        }
    }
    // The digest stored in the key map is not itself a key.
    let digest = mem0ri4n::auth::hash_key(ALICE);
    match s
        .tool(Some(&digest), "memory", json!({"operation": "list"}))
        .await
    {
        common::Tool::Http(401, _) => {}
        other => panic!("digest accepted: {other:?}"),
    }
}

#[tokio::test]
async fn an_empty_key_map_refuses_everything() {
    let s = serve(state(KeyMap::default(), 0.0, 0.0)).await;
    match s
        .tool(Some(ALICE), "memory", json!({"operation": "list"}))
        .await
    {
        common::Tool::Http(401, _) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(s.get("/console/api/feed", Some(ALICE), &[]).await.0, 401);
    assert_eq!(
        s.get("/repo-index/state?repo=r", Some(ALICE), &[]).await.0,
        401
    );
    let (st, _) = s
        .post_json(
            "/repo-index/lease",
            Some(ALICE),
            &json!({"repo": "r", "holder": "h", "op": "acquire"}),
        )
        .await;
    assert_eq!(st, 401);
}
