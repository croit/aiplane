// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! `/api/v0/chat/*` — the JSON chat API for the SvelteKit SPA (`docs/ui.md`
//! → "The JSON API and its contract"): session CRUD, the JSON submit, and the JSON-SSE event stream.
//!
//! The crown case is `a_submitted_turn_streams_over_the_events_endpoint`:
//! a real wiremock upstream streams chunks through the real worker into
//! SQLite, and the events endpoint replays them as JSON events — snapshot →
//! turn_delta → turn_finalized → close. That is the whole phase-2 wire in
//! one test.

use crate::common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use aiplane::rama_server::{RamaState, SessionStore, router::router};
use aiplane_agents::db::run_sessions;
use aiplane_core::server::config::Config;
use aiplane_core::server::db;
use aiplane_core::server::db::automatic_routes::{AutomaticRoute, AutomaticRouteCandidate};
use aiplane_core::server::rbac::Resolver;
use aiplane_core::server::rbac::config::{RbacConfig, RoleConfig};
use aiplane_core::server::upstreams::{
    self,
    config::{BackendConfig, PickerStrategy, PoolKind, UpstreamPoolConfig},
};
use aiplane_runtime::server::AppState;
use aiplane_runtime::server::tools::ToolRegistry;
use aiplane_runtime::server::tools::time::CurrentTimestamp;
use aiplane_tools::location::GetUserLocation;
use aiplane_tools::memory::{Forget, Recall, Remember, UpdateMemory};
use common::Service as _;
use rama::http::body::util::BodyExt;
use rama::http::{Body, Method, Request, StatusCode, header};
use serde_json::Value;
use session_core::db as chat;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A state wired to a (mocked) chat upstream advertising `model-a`.
async fn state_with_chat(upstream_uri: &str) -> RamaState {
    state_with_chat_access(
        upstream_uri,
        Arc::new(ToolRegistry::new()),
        Arc::new(Resolver::empty()),
    )
    .await
}

async fn state_with_chat_access(
    upstream_uri: &str,
    tools: Arc<ToolRegistry>,
    rbac: Arc<Resolver>,
) -> RamaState {
    state_with_chat_access_at_level(upstream_uri, tools, rbac, 0).await
}

async fn state_with_chat_access_at_level(
    upstream_uri: &str,
    tools: Arc<ToolRegistry>,
    rbac: Arc<Resolver>,
    level_rank: u32,
) -> RamaState {
    let pool = db::open(std::path::Path::new(":memory:")).await.unwrap();
    let mut pools = HashMap::new();
    pools.insert(
        "pool".to_string(),
        UpstreamPoolConfig {
            voices: Default::default(),
            offer_voices: Vec::new(),
            allowed_groups: Vec::new(),
            fallback_offline: None,
            level_rank,
            enforce_limits: true,
            kind: PoolKind::Chat,
            strategy: PickerStrategy::RoundRobin,
            models: Vec::new(),
            backend: vec![BackendConfig {
                provider: Default::default(),
                priority: Default::default(),
                alias: Default::default(),
                supports_edit: false,
                extra_headers: Default::default(),
                enabled: true,
                name: "mock".into(),
                base_url: upstream_uri.into(),
                api_key_env: None,
                api_key: None,
                weight: 1,
                max_inflight: 16,
                health_path: "/models".into(),
                models: Vec::new(),
            }],
        },
    );
    let registry = upstreams::UpstreamRegistry::new(&pools).unwrap();
    common::seed_pool_models(&registry, "pool", 0, &["model-a"]);
    let app = AppState::new(Config::default(), pool.clone(), registry, tools, rbac);
    let sessions = SessionStore::new(pool, common::TEST_SECRET);
    RamaState::new(
        app,
        sessions,
        aiplane_core::server::usage::UsageHandle::disabled(),
    )
}

/// A chat pool serving exactly one model, reachable under `alias` too — the
/// shape every real deployment has (`alias = ["default", ...]`).
async fn state_with_aliased_chat_model(model: &str, alias: &str) -> RamaState {
    aliased_chat_state("http://unused.invalid", model, alias).await
}

async fn aliased_chat_state(upstream_uri: &str, model: &str, alias: &str) -> RamaState {
    let pool = db::open(std::path::Path::new(":memory:")).await.unwrap();
    let mut pools = HashMap::new();
    pools.insert(
        "pool".to_string(),
        UpstreamPoolConfig {
            voices: Default::default(),
            offer_voices: Vec::new(),
            allowed_groups: Vec::new(),
            fallback_offline: None,
            level_rank: 0,
            enforce_limits: true,
            kind: PoolKind::Chat,
            strategy: PickerStrategy::RoundRobin,
            models: Vec::new(),
            backend: vec![BackendConfig {
                provider: Default::default(),
                priority: Default::default(),
                alias: HashMap::from([(alias.to_string(), None)]),
                supports_edit: false,
                extra_headers: Default::default(),
                enabled: true,
                name: "mock".into(),
                base_url: upstream_uri.into(),
                api_key_env: None,
                api_key: None,
                weight: 1,
                max_inflight: 16,
                health_path: "/models".into(),
                models: Vec::new(),
            }],
        },
    );
    let registry = upstreams::UpstreamRegistry::new(&pools).unwrap();
    common::seed_pool_models(&registry, "pool", 0, &[model]);
    let app = AppState::new(
        Config::default(),
        pool.clone(),
        registry,
        Arc::new(ToolRegistry::new()),
        Arc::new(Resolver::empty()),
    );
    let sessions = SessionStore::new(pool, common::TEST_SECRET);
    RamaState::new(
        app,
        sessions,
        aiplane_core::server::usage::UsageHandle::disabled(),
    )
}

/// One chat pool with two backends that both serve `model`: the first declares
/// `alias` with an explicit target on it, the second only serves the real id —
/// the shape in which an alias's target backend is a real choice.
async fn state_with_alias_on_one_backend(
    declaring_uri: &str,
    other_uri: &str,
    model: &str,
    alias: &str,
) -> RamaState {
    let backend =
        |name: &str, base_url: &str, alias: HashMap<String, Option<String>>| -> BackendConfig {
            BackendConfig {
                provider: Default::default(),
                priority: Default::default(),
                alias,
                supports_edit: false,
                extra_headers: Default::default(),
                enabled: true,
                name: name.into(),
                base_url: base_url.into(),
                api_key_env: None,
                api_key: None,
                weight: 1,
                max_inflight: 16,
                health_path: "/models".into(),
                models: Vec::new(),
            }
        };
    let pool = db::open(std::path::Path::new(":memory:")).await.unwrap();
    let mut pools = HashMap::new();
    pools.insert(
        "pool".to_string(),
        UpstreamPoolConfig {
            voices: Default::default(),
            offer_voices: Vec::new(),
            allowed_groups: Vec::new(),
            fallback_offline: None,
            level_rank: 0,
            enforce_limits: true,
            kind: PoolKind::Chat,
            strategy: PickerStrategy::RoundRobin,
            models: Vec::new(),
            backend: vec![
                backend(
                    "declaring",
                    declaring_uri,
                    HashMap::from([(alias.to_string(), Some(model.to_string()))]),
                ),
                backend("other", other_uri, HashMap::new()),
            ],
        },
    );
    let registry = upstreams::UpstreamRegistry::new(&pools).unwrap();
    common::seed_pool_models(&registry, "pool", 0, &[model]);
    common::seed_pool_models(&registry, "pool", 1, &[model]);
    let app = AppState::new(
        Config::default(),
        pool.clone(),
        registry,
        Arc::new(ToolRegistry::new()),
        Arc::new(Resolver::empty()),
    );
    let sessions = SessionStore::new(pool, common::TEST_SECRET);
    RamaState::new(
        app,
        sessions,
        aiplane_core::server::usage::UsageHandle::disabled(),
    )
}

/// How many completion calls a mock upstream has received.
async fn completion_posts(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|request| {
            request.method.as_str() == "POST" && request.url.path() == "/chat/completions"
        })
        .count()
}

async fn setup(upstream_uri: &str) -> (Arc<RamaState>, String) {
    let state = state_with_chat(upstream_uri).await;
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    (Arc::new(state), cookie)
}

async fn setup_with_location_tool(upstream_uri: &str) -> (Arc<RamaState>, String) {
    setup_with_location_tool_metered(upstream_uri, false).await
}

/// [`setup_with_location_tool`], optionally with a live usage sink so a test
/// can read the rows a turn wrote.
async fn setup_with_location_tool_metered(
    upstream_uri: &str,
    metered: bool,
) -> (Arc<RamaState>, String) {
    let tools = Arc::new(ToolRegistry::new().with(GetUserLocation));
    let rbac = Arc::new(
        Resolver::build(
            RbacConfig {
                default_role: Some("member".into()),
                mappings: vec![],
            },
            vec![RoleConfig {
                id: "member".into(),
                admin: false,
                tools: vec!["get_user_location".into()],
                skills: vec![],
            }],
        )
        .unwrap(),
    );
    let mut state = state_with_chat_access(upstream_uri, tools, rbac).await;
    if metered {
        let usage = aiplane_core::server::usage::spawn(state.db.clone(), 90);
        state = state.with_usage(usage);
    }
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    (Arc::new(state), cookie)
}

fn json_req(method: Method, uri: String, cookie: &str, body: Option<String>) -> Request {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", format!("id={cookie}"));
    if let Some(body) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        builder.body(Body::from(body)).unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    }
}

async fn body_string(resp: rama::http::Response) -> String {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8_lossy(&bytes).to_string()
}

/// `event: <name>` → the JSON `data:` payload of its first frame, for every
/// frame in an SSE body.
fn sse_frames(body: &str) -> Vec<(String, serde_json::Value)> {
    let mut out = Vec::new();
    for block in body.split("\n\n") {
        let Some(event_line) = block.lines().find(|l| l.starts_with("event: ")) else {
            continue;
        };
        let Some(data_line) = block.lines().find(|l| l.starts_with("data: ")) else {
            continue;
        };
        let data = serde_json::from_str(data_line.trim_start_matches("data: "))
            .unwrap_or_else(|err| panic!("frame is not one JSON line: {err}\n{block}"));
        out.push((event_line.trim_start_matches("event: ").to_string(), data));
    }
    out
}

async fn mount_streaming_upstream(upstream: &MockServer, chunks: &[&str], delay_ms: u64) {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{chunk}\"}}}}]}}\n\n"
        ));
    }
    body.push_str("data: [DONE]\n\n");
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(body, "text/event-stream")
                .set_delay(Duration::from_millis(delay_ms)),
        )
        .mount(upstream)
        .await;
}

#[tokio::test]
async fn session_crud_round_trips() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let app = router(state.clone());

    // Anonymous is a 401 envelope, not an HTML redirect.
    let resp = app
        .serve(
            Request::get("/api/v0/chat/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body = body_string(resp).await;
    assert!(body.contains("\"code\":\"unauthorized\""), "{body}");

    // Empty list, then create, then the row is there.
    let resp = app
        .serve(json_req(
            Method::GET,
            "/api/v0/chat/sessions".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body_string(resp).await).unwrap()["sessions"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let resp = app
        .serve(json_req(
            Method::POST,
            "/api/v0/chat/sessions".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let id = created["session"]["id"].as_str().unwrap().to_string();

    // Snapshot of a fresh session: metadata, no turns.
    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{id}"),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let snapshot: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(snapshot["session"]["id"], id.as_str());
    assert_eq!(snapshot["turns"].as_array().unwrap().len(), 0);

    // Pin, then the list reflects it first.
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{id}/pin"),
            &cookie,
            Some(r#"{"pinned": true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(body_string(resp).await.contains("true"));
    let resp = app
        .serve(json_req(
            Method::GET,
            "/api/v0/chat/sessions".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let list: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(list["sessions"][0]["pinned"], serde_json::json!(true));

    // Delete → 204, and a second delete is a 404.
    let resp = app
        .serve(json_req(
            Method::DELETE,
            format!("/api/v0/chat/sessions/{id}"),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = app
        .serve(json_req(
            Method::DELETE,
            format!("/api/v0/chat/sessions/{id}"),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn session_snapshot_includes_compaction_boundary_and_conversation_assets() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let marker = session_core::attachments::marker_line(
        "diagram.png",
        "image/png",
        "/chat/attachment/user-turn/diagram.png",
        2048,
    );
    chat::create_user_turn(
        &state.db,
        &session.id,
        "user-turn",
        &format!("look\n\n{marker}"),
    )
    .await
    .unwrap();
    aiplane_core::server::db::chat_compactions::upsert(
        &state.db,
        &session.id,
        0,
        "Earlier context",
        Some(100),
        Some(20),
    )
    .await
    .unwrap();

    let app = router(state);
    let response = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["compacted_up_to_seq"], 0);
    assert_eq!(body["assets"][0]["id"], "user-turn/diagram.png");
    assert_eq!(body["assets"][0]["filename"], "diagram.png");
    assert_eq!(body["assets"][0]["mime"], "image/png");
    assert_eq!(body["assets"][0]["size"], 2048);
    assert_eq!(
        body["assets"][0]["url"],
        "/chat/attachment/user-turn/diagram.png"
    );
}

/// The composer's context status line reads the size the upstream last
/// measured from the snapshot. Before any answer reports usage there is nothing
/// to show, and the snapshot says so.
#[tokio::test]
async fn session_snapshot_reports_the_measured_context() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let (_, assistant) = chat::create_turn_pair_if_idle(
        &state.db,
        &session.id,
        "user-turn",
        "assistant-turn",
        "how full am I",
        "model-a",
        false,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(assistant.seq, 1);

    let db = state.db.clone();
    let app = router(state);
    let snapshot = || async {
        let response = app
            .serve(json_req(
                Method::GET,
                format!("/api/v0/chat/sessions/{}", session.id),
                &cookie,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_str::<serde_json::Value>(&body_string(response).await).unwrap()
    };

    let body = snapshot().await;
    assert_eq!(body["context"]["used_tokens"], Value::Null);

    chat::set_context_tokens(&db, &assistant.id, 64_000)
        .await
        .unwrap();
    let body = snapshot().await;
    assert_eq!(body["context"]["used_tokens"], 64_000);
}

#[tokio::test]
async fn edit_accepts_the_composers_multipart_shape() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    chat::create_user_turn(&state.db, &session.id, "user-turn", "before")
        .await
        .unwrap();
    let boundary = "edit-boundary";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nmodel-a\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"message\"\r\n\r\nafter\r\n\
         --{boundary}--\r\n"
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/api/v0/chat/sessions/{}/turns/user-turn/edit",
            session.id
        ))
        .header("cookie", format!("id={cookie}"))
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let db = state.db.clone();
    let response = router(state).serve(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let turn = chat::get_turn(&db, &session.id, "user-turn")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(turn.user_content.as_deref(), Some("after"));
}

#[tokio::test]
async fn chat_landing_opens_the_blank_conversation() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let db = state.db.clone();
    let app = router(state);
    let land = async || {
        let resp = app
            .serve(json_req(
                Method::GET,
                "/api/v0/chat/landing".into(),
                &cookie,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_str(&body_string(resp).await).unwrap();
        body["session"]["id"].as_str().unwrap().to_string()
    };

    let older = land().await;
    chat::create_user_turn(&db, &older, "older-turn", "an older topic")
        .await
        .unwrap();

    let blank = land().await;
    assert_ne!(blank, older);
    assert_eq!(land().await, blank);

    let created = app
        .serve(json_req(
            Method::POST,
            "/api/v0/chat/sessions".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let created: Value = serde_json::from_str(&body_string(created).await).unwrap();
    assert_eq!(created["session"]["id"], blank.as_str());

    let list = app
        .serve(json_req(
            Method::GET,
            "/api/v0/chat/sessions".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let list: Value = serde_json::from_str(&body_string(list).await).unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 2);

    let anonymous = app
        .serve(
            Request::get("/api/v0/chat/landing")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn creating_a_conversation_reuses_the_empty_one() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let db = state.db.clone();
    let app = router(state);
    let create = async || {
        let resp = app
            .serve(json_req(
                Method::POST,
                "/api/v0/chat/sessions".into(),
                &cookie,
                None,
            ))
            .await
            .unwrap();
        let status = resp.status();
        let body: Value = serde_json::from_str(&body_string(resp).await).unwrap();
        (status, body["session"]["id"].as_str().unwrap().to_string())
    };
    let listed = async || {
        let resp = app
            .serve(json_req(
                Method::GET,
                "/api/v0/chat/sessions".into(),
                &cookie,
                None,
            ))
            .await
            .unwrap();
        let body: Value = serde_json::from_str(&body_string(resp).await).unwrap();
        body["sessions"].as_array().unwrap().len()
    };

    let (status, empty) = create().await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(create().await, (StatusCode::OK, empty.clone()));
    assert_eq!(listed().await, 1);

    chat::create_user_turn(&db, &empty, "first-turn", "hello")
        .await
        .unwrap();
    let (status, fresh) = create().await;
    assert_eq!(status, StatusCode::CREATED);
    assert_ne!(fresh, empty);
    assert_eq!(create().await, (StatusCode::OK, fresh));
    assert_eq!(listed().await, 2);
}

/// A failed blank-conversation lookup is a 500, never a fallback to a fresh
/// conversation the caller did not need.
#[tokio::test]
async fn a_failed_blank_conversation_lookup_is_a_500_and_creates_nothing() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let db = state.db.clone();
    let app = router(state);
    sqlx::query("ALTER TABLE chat_turns RENAME TO chat_turns_unavailable")
        .execute(&db)
        .await
        .unwrap();

    for (method, uri) in [
        (Method::POST, "/api/v0/chat/sessions"),
        (Method::GET, "/api/v0/chat/landing"),
    ] {
        let resp = app
            .serve(json_req(method.clone(), uri.into(), &cookie, None))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{method} {uri}"
        );
        assert!(
            body_string(resp).await.contains("\"internal_error\""),
            "{method} {uri}"
        );
    }
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_sessions")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(sessions, 0);
}

#[tokio::test]
async fn an_unknown_session_is_a_404_everywhere() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let app = router(state);
    for (method, uri, body) in [
        (Method::GET, "/api/v0/chat/sessions/nope", None),
        (
            Method::POST,
            "/api/v0/chat/sessions/nope/messages",
            Some(r#"{"model":"model-a","message":"hi"}"#.to_string()),
        ),
        (Method::POST, "/api/v0/chat/sessions/nope/cancel", None),
        (Method::GET, "/api/v0/chat/sessions/nope/events", None),
    ] {
        let label = method.clone();
        let resp = app
            .serve(json_req(method, uri.into(), &cookie, body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{label} {uri}");
    }
}

#[tokio::test]
async fn an_empty_message_is_rejected_before_anything_is_persisted() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"   "}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        chat::list_turns(&state.db, &session.id)
            .await
            .unwrap()
            .len(),
        0,
        "no rows for a refused submit"
    );
}

/// The crown case: submit via JSON, then watch the reply arrive as JSON
/// events — snapshot (live) → turn_delta → turn_finalized → stream close.
#[tokio::test]
async fn a_submitted_turn_streams_over_the_events_endpoint() {
    let upstream = MockServer::start().await;
    // The delay keeps the worker in-flight while the test attaches the
    // events stream — the live path, not the already-finished one.
    mount_streaming_upstream(&upstream, &["Hel", "lo"], 400).await;

    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"hi"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let accepted: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert!(accepted["assistant_turn_id"].is_string());

    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    // Collecting the body only resolves once the stream closes — i.e. after
    // turn_finalized. That is itself an assertion.
    let body = body_string(resp).await;
    let frames = sse_frames(&body);
    let names: Vec<&str> = frames.iter().map(|(n, _)| n.as_str()).collect();

    let snapshot_idx = names
        .iter()
        .position(|n| *n == "snapshot")
        .expect("snapshot first");
    assert_eq!(snapshot_idx, 0, "the attach replay leads: {names:?}");
    assert!(
        frames[0].1["live_turn_id"].is_string(),
        "a worker is live: {}",
        frames[0].1
    );

    // The deltas build the full text; a coalescing subscriber may see one or
    // two, but their concatenation must be the whole reply.
    let streamed: String = frames
        .iter()
        .filter(|(n, _)| n == "turn_delta")
        .map(|(_, d)| d["text_delta"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(streamed, "Hello");

    let finalized = frames
        .iter()
        .find(|(n, _)| n == "turn_finalized")
        .unwrap_or_else(|| panic!("expected turn_finalized in {names:?}"));
    assert_eq!(finalized.1["status"], "completed");
    assert!(finalized.1["duration_ms"].is_i64());
    assert_eq!(finalized.1["turn_id"], accepted["assistant_turn_id"]);
}

#[tokio::test]
async fn the_admin_chat_prompt_rides_in_the_persons_system_message() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["Hi"], 0).await;

    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());

    aiplane_core::server::settings::store(
        &state.db,
        state.crypto.as_ref(),
        &[
            ("chat.prompt.enabled".to_owned(), "true".to_owned()),
            (
                "chat.prompt.text".to_owned(),
                "Always answer in plain German.".to_owned(),
            ),
        ],
    )
    .await
    .unwrap();
    state.reload_settings().await;

    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"hi"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let events = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let frames = sse_frames(&body_string(events).await);
    assert!(
        frames
            .iter()
            .any(|(name, frame)| { name == "turn_finalized" && frame["status"] == "completed" }),
        "unexpected frames: {frames:?}"
    );

    let body = upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
        .find(|body| {
            body["messages"].as_array().is_some_and(|messages| {
                messages
                    .iter()
                    .any(|message| message["role"] == "user" && message["content"] == "hi")
            })
        })
        .expect("the turn reached the upstream");
    let system = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "system")
        .map(|message| message["content"].as_str().unwrap_or_default())
        .collect::<String>();
    assert!(
        system.contains("Always answer in plain German."),
        "the admin prompt is missing from the system message: {system}"
    );
    assert!(
        system.contains("How a turn works here"),
        "the turn-discipline rule must stay first: {system}"
    );
}

#[tokio::test]
async fn the_operators_voice_directive_rides_in_a_voice_turns_system_message() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["Hi"], 0).await;

    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());

    aiplane_core::server::settings::store(
        &state.db,
        state.crypto.as_ref(),
        &[(
            "chat.voice.directive".to_owned(),
            "Keep answers to one sentence.".to_owned(),
        )],
    )
    .await
    .unwrap();
    state.reload_settings().await;

    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"hi","voice":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let events = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let frames = sse_frames(&body_string(events).await);
    assert!(
        frames
            .iter()
            .any(|(name, frame)| { name == "turn_finalized" && frame["status"] == "completed" }),
        "unexpected frames: {frames:?}"
    );

    let body = upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
        .find(|body| {
            body["messages"].as_array().is_some_and(|messages| {
                messages
                    .iter()
                    .any(|message| message["role"] == "user" && message["content"] == "hi")
            })
        })
        .expect("the turn reached the upstream");
    let system = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "system")
        .map(|message| message["content"].as_str().unwrap_or_default())
        .collect::<String>();
    assert!(
        system.contains("Keep answers to one sentence."),
        "the voice directive is missing from the system message: {system}"
    );
}

#[tokio::test]
async fn a_personal_agent_chat_offers_only_the_users_granted_memory_tools() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(RemembersAgentMemory {
            rounds: std::sync::atomic::AtomicUsize::new(0),
        })
        .mount(&upstream)
        .await;
    let tools = Arc::new(
        ToolRegistry::new()
            .with(Remember)
            .with(Recall)
            .with(UpdateMemory)
            .with(Forget)
            .with(CurrentTimestamp),
    );
    let memory_ids = ["remember", "recall", "update_memory", "forget"];
    let rbac = Arc::new(
        Resolver::build(
            RbacConfig {
                default_role: Some("member".into()),
                mappings: vec![],
            },
            vec![RoleConfig {
                id: "member".into(),
                admin: false,
                tools: memory_ids
                    .iter()
                    .map(|id| (*id).to_string())
                    .chain(std::iter::once("get_current_timestamp".into()))
                    .collect(),
                skills: vec![],
            }],
        )
        .unwrap(),
    );
    let state = state_with_chat_access(&upstream.uri(), tools, rbac).await;
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    let allowed = state.allowed_tools_for_user(&[], "alice").await;
    assert!(
        memory_ids
            .iter()
            .all(|id| allowed.contains(&id.to_string())),
        "memory grants and the user setting should allow these tools: {allowed:?}"
    );
    let (_, owned_agent) = aiplane_agents::db::agents::create_personal_agent(
        &state.db,
        &aiplane_agents::db::system_principals::NewPrincipal {
            name: "memory-agent",
            display: "Memory agent",
            description: "",
        },
        r#"{"main":{"tools":["remember","recall","update_memory","forget"],"tool_resources":{"remember":{"permission":"always_allow"},"update_memory":{"permission":"always_allow"},"forget":{"permission":"always_allow"}}}}"#,
        "alice",
        4,
    )
    .await
    .unwrap();
    let owned_agent = owned_agent.unwrap();
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    assert!(
        aiplane_agents::db::agent_sessions::link(
            &state.db,
            "alice",
            &owned_agent.principal.id,
            &session.id,
        )
        .await
        .unwrap()
    );
    let state = Arc::new(state);
    let app = router(state.clone());
    let user_preference = aiplane_core::server::db::user_memories::insert(
        &state.db,
        "alice",
        aiplane_core::server::db::user_memories::MemoryKind::Preference,
        "prefers concise replies",
    )
    .await
    .unwrap();
    let accepted = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"Remember this lesson."}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::ACCEPTED);
    let events = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let frames = sse_frames(&body_string(events).await);
    assert!(
        frames
            .iter()
            .any(|(name, frame)| { name == "turn_finalized" && frame["status"] == "completed" }),
        "unexpected agent chat frames: {frames:?}"
    );

    let requests = upstream.received_requests().await.unwrap();
    let body = requests
        .iter()
        .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
        .find(|body| {
            body["tools"].as_array().is_some_and(|tools| {
                tools
                    .iter()
                    .any(|tool| tool["function"]["name"] == "remember")
            })
        })
        .expect("the agent turn sent its offered memory tools to the configured model upstream");
    let offered: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        offered.len(),
        4,
        "only the four memory tools are offered: {offered:?}"
    );
    for id in memory_ids {
        assert!(offered.contains(&id), "missing {id}: {offered:?}");
    }
    assert!(!offered.contains(&"get_current_timestamp"));
    let system = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "system")
        .map(|message| message["content"].as_str().unwrap_or_default())
        .collect::<String>();
    assert!(
        system.contains("named \"Memory agent\""),
        "the model knows the agent by the name people use for it: {system}"
    );
    assert!(
        system.contains("prefers concise replies"),
        "the agent receives the user's shared preference: {system}"
    );
    let memories = aiplane_agents::db::agent_memories::list(
        &state.db,
        aiplane_agents::db::agent_memories::MemoryScope::Agent {
            owner: &aiplane_agents::db::agents::AgentOwner::User("alice".into()),
            agent_id: &owned_agent.principal.id,
        },
        10,
    )
    .await
    .unwrap()
    .expect("the agent remains owned by alice");
    assert_eq!(memories.len(), 1);
    assert_eq!(memories[0].content, "avoid the verified deployment pitfall");
    assert_eq!(
        aiplane_core::server::db::user_memories::get(&state.db, "alice", &user_preference.id)
            .await
            .unwrap()
            .unwrap()
            .content,
        "prefers concise replies"
    );
    let activity_response = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/agents/{}/activity", owned_agent.principal.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(activity_response.status(), StatusCode::OK);
    let activity: Value = serde_json::from_str(&body_string(activity_response).await).unwrap();
    let activity_events = activity["events"].as_array().unwrap();
    let call = activity_events
        .iter()
        .find(|event| event["kind"] == "tool_call" && event["detail"]["tool"] == "remember")
        .expect("the personal agent activity feed includes the tool decision");
    assert_eq!(call["principal_id"], "alice");
    assert_eq!(call["actor_id"], "alice");
    assert_eq!(call["agent_id"], owned_agent.principal.id);
    assert_eq!(call["detail"]["decision"], "allowed");
    let result = activity_events
        .iter()
        .find(|event| event["kind"] == "tool_result" && event["detail"]["tool"] == "remember")
        .expect("the personal agent activity feed includes the tool outcome");
    assert_eq!(result["agent_id"], owned_agent.principal.id);
    assert_eq!(result["detail"]["status"], "completed");
    assert!(
        !result["detail"]
            .to_string()
            .contains("avoid the verified deployment pitfall")
    );

    let next_session = chat::create_session(&state.db, "alice").await.unwrap();
    assert!(
        aiplane_agents::db::agent_sessions::link(
            &state.db,
            "alice",
            &owned_agent.principal.id,
            &next_session.id,
        )
        .await
        .unwrap()
    );
    let accepted = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", next_session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"What did you learn?"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::ACCEPTED);
    let events = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", next_session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let frames = sse_frames(&body_string(events).await);
    assert!(
        frames
            .iter()
            .any(|(name, frame)| { name == "turn_finalized" && frame["status"] == "completed" }),
        "the next agent chat should complete: {frames:?}"
    );
    let requests = upstream.received_requests().await.unwrap();
    let next_turn = requests
        .iter()
        .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
        .find(|body| {
            body["stream"] == true
                && body["messages"].as_array().is_some_and(|messages| {
                    messages.iter().any(|message| {
                        message["role"] == "system"
                            && message["content"].as_str().is_some_and(|content| {
                                content.contains("avoid the verified deployment pitfall")
                                    && content.contains("prefers concise replies")
                            })
                    })
                })
        })
        .expect("a later chat with the same agent receives its saved memory");
    let system = next_turn["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "system")
        .map(|message| message["content"].as_str().unwrap_or_default())
        .collect::<String>();
    assert!(system.contains("avoid the verified deployment pitfall"));
    assert!(system.contains("prefers concise replies"));
}

/// Attaching with nothing live: snapshot + idle, and the stream ends —
/// the client contract for "nothing is streaming".
#[tokio::test]
async fn an_idle_session_answers_snapshot_then_idle_and_closes() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    chat::create_user_turn(&state.db, &session.id, "u1", "hello there")
        .await
        .unwrap();

    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let frames = sse_frames(&body);
    let names: Vec<&str> = frames.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, vec!["snapshot", "idle"], "{body}");
    assert!(frames[0].1["live_turn_id"].is_null());
    // The snapshot carries the persisted user turn.
    assert_eq!(
        frames[0].1["turns"][0]["turn"]["user_content"],
        serde_json::json!("hello there")
    );
}

#[tokio::test]
async fn attaching_to_orphaned_turn_recovers_turn_and_running_tool_call() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    chat::create_assistant_turn_in_progress(&state.db, &session.id, "orphan", "model-a")
        .await
        .unwrap();
    chat::insert_running_tool_call(&state.db, "orphan", "call-1", "fetch_url", "{}")
        .await
        .unwrap();

    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let frames = sse_frames(&body_string(resp).await);
    assert_eq!(frames[0].0, "snapshot");
    assert_eq!(frames[0].1["turns"][0]["turn"]["status"], "errored");
    assert_eq!(
        frames[0].1["turns"][0]["tool_calls"][0]["status"],
        "errored"
    );
    assert_eq!(frames[1].0, "idle");

    let turns = chat::list_turns(&state.db, &session.id).await.unwrap();
    assert_eq!(turns[0].turn.status, chat::TurnStatus::Errored);
    assert_eq!(turns[0].tool_calls[0].status, chat::ToolCallStatus::Errored);
}

#[tokio::test]
async fn shared_viewer_does_not_recover_owners_live_turn() {
    let (state, _alice) = setup("http://unused.invalid").await;
    let bob = common::seed_session(&state, "bob", "bob@example.com").await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    chat::set_shared(&state.db, "alice", &session.id, true)
        .await
        .unwrap();
    chat::create_assistant_turn_in_progress(&state.db, &session.id, "live", "model-a")
        .await
        .unwrap();

    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", session.id),
            &bob,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let frames = sse_frames(&body_string(resp).await);
    assert_eq!(frames[0].1["turns"][0]["turn"]["status"], "in_progress");
    assert_eq!(
        chat::list_turns(&state.db, &session.id).await.unwrap()[0]
            .turn
            .status,
        chat::TurnStatus::InProgress
    );
}

/// A second message during a turn is not refused: it belongs to the answer
/// being written, so it goes into that turn's prompt at its next round.
#[tokio::test]
async fn a_second_submit_lands_in_the_turn_that_is_already_running() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["slow"], 5_000).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let first = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"one"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::ACCEPTED);
    let ids: serde_json::Value = serde_json::from_str(&body_string(first).await).unwrap();
    assert_eq!(ids["placement"].as_str(), Some("started"));
    let assistant_turn_id = ids["assistant_turn_id"].as_str().unwrap().to_string();

    let second = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"and in euros"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::ACCEPTED);
    let placed: serde_json::Value = serde_json::from_str(&body_string(second).await).unwrap();
    assert_eq!(placed["placement"].as_str(), Some("folded"));
    assert_eq!(
        placed["assistant_turn_id"].as_str(),
        Some(assistant_turn_id.as_str()),
        "folded into the turn that is running, not a new one"
    );

    let notes = chat::list_steers(&state.db, &assistant_turn_id)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].text, "and in euros");
    // No second turn was created for it.
    assert_eq!(
        chat::list_turns(&state.db, &session.id)
            .await
            .unwrap()
            .len(),
        2
    );

    let cancel = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/cancel", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(cancel.status(), StatusCode::OK);
}

/// Poll a condition for up to 5s.
///
/// For the things the scheduler does on its own: nothing asks for them, so
/// there is no response to await.
async fn wait_until<F, Fut>(mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..200 {
        if check().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

/// Wait until this user has no turn in flight, or fail the test.
///
/// A turn outlives the request that started it, so a test that cancels or
/// submits and then asserts on the *next* submit has to wait for the worker to
/// clear. Three hand-rolled poll loops with three different budgets and no
/// timeout behaviour is three ways to get a flake that reads as a logic error.
async fn wait_for_idle(state: &Arc<RamaState>, user_id: &str) {
    for _ in 0..200 {
        if state.chats.running_for_user(user_id) == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("a turn was still running after 5s");
}

#[tokio::test]
async fn cancelling_a_chat_waiting_for_backend_capacity_sends_no_model_request() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["unexpected"], 0).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    aiplane_core::server::db::app_settings::set(
        &state.db,
        "settings.gateway.priority_enabled",
        "true",
    )
    .await
    .unwrap();
    state.reload_settings().await;
    let held: Vec<_> = (0..16)
        .map(|_| state.upstreams.route("model-a", PoolKind::Chat).unwrap())
        .collect();
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    chat::set_session_title(&state.db, &session.id, "Queued request")
        .await
        .unwrap();
    let app = router(state.clone());
    let submitted = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"cancel before admission"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(submitted.status(), StatusCode::ACCEPTED);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let cancelled = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/cancel", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert!(body_string(cancelled).await.contains("\"cancelled\":true"));
    for _ in 0..40 {
        if state.chats.running_for_user("alice") == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        state.chats.running_for_user("alice"),
        0,
        "a cancelled waiter must finish while every GPU slot is still held"
    );
    let turns = chat::list_turns(&state.db, &session.id).await.unwrap();
    assert_eq!(
        turns.last().unwrap().turn.status,
        chat::TurnStatus::Cancelled
    );
    drop(held);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

/// Raise the operator's parallel-turn ceiling the way the admin UI does —
/// through the settings row and a live reload — so these tests exercise the
/// same path an operator takes rather than reaching into the config struct.
async fn grant_parallel_turns(state: &Arc<RamaState>, limit: usize) {
    aiplane_core::server::db::app_settings::set(
        &state.db,
        "settings.chat.turns.max_parallel",
        &limit.to_string(),
    )
    .await
    .unwrap();
    state.reload_settings().await;
    assert_eq!(state.config().chat.turns.max_parallel, limit);
}

/// Parallel conversations, and what happens past the ceiling: the message is
/// accepted and waits its turn, rather than being refused with the user left
/// holding the text. When a slot frees up, it starts on its own — no client
/// involved, which is the whole point of the queue being server-side.
#[tokio::test]
async fn a_third_conversation_waits_for_a_slot_and_then_starts_itself() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["slow"], 5_000).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    grant_parallel_turns(&state, 2).await;
    let app = router(state.clone());
    let first = chat::create_session(&state.db, "alice").await.unwrap();
    let second = chat::create_session(&state.db, "alice").await.unwrap();
    let third = chat::create_session(&state.db, "alice").await.unwrap();

    let mut placements = Vec::new();
    for session in [&first, &second, &third] {
        let resp = app
            .serve(json_req(
                Method::POST,
                format!("/api/v0/chat/sessions/{}/messages", session.id),
                &cookie,
                Some(r#"{"model":"model-a","message":"go"}"#.into()),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let parsed: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
        placements.push(parsed["placement"].as_str().unwrap().to_string());
    }
    assert_eq!(placements, ["started", "started", "queued"]);

    // The waiting message is already in its transcript — it was sent, after
    // all — and the queue knows how to start it.
    let turns = chat::list_turns(&state.db, &third.id).await.unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].turn.user_content.as_deref(), Some("go"));
    let waiting = chat::list_pending_for_session(&state.db, &third.id)
        .await
        .unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].model, "model-a");

    // Free a slot. Nothing asks for the waiting turn; it just starts.
    let _ = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/cancel", first.id),
            &cookie,
            None,
        ))
        .await;
    let started = wait_until(|| {
        let state = state.clone();
        let session_id = third.id.clone();
        async move {
            chat::list_turns(&state.db, &session_id)
                .await
                .map(|turns| turns.len() == 2)
                .unwrap_or(false)
        }
    })
    .await;
    assert!(started, "the waiting turn never started");
    assert!(
        chat::list_pending_for_session(&state.db, &third.id)
            .await
            .unwrap()
            .is_empty(),
        "a started turn leaves the queue"
    );

    for session in [&second, &third] {
        let _ = app
            .serve(json_req(
                Method::POST,
                format!("/api/v0/chat/sessions/{}/cancel", session.id),
                &cookie,
                None,
            ))
            .await;
    }
}

/// Cancelling names one conversation. The user's other running chat must not
/// notice — which is the difference between parallel chats and a shared
/// stop button.
#[tokio::test]
async fn cancelling_one_conversation_leaves_the_other_running() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["slow"], 5_000).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    grant_parallel_turns(&state, 2).await;
    let app = router(state.clone());
    let a = chat::create_session(&state.db, "alice").await.unwrap();
    let b = chat::create_session(&state.db, "alice").await.unwrap();

    for session in [&a, &b] {
        let resp = app
            .serve(json_req(
                Method::POST,
                format!("/api/v0/chat/sessions/{}/messages", session.id),
                &cookie,
                Some(r#"{"model":"model-a","message":"go"}"#.into()),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }
    // Cancel only once both turns are streaming: a turn cancelled before its
    // request leaves stops at once and deregisters, which on a slow runner
    // races the lookup below.
    let streaming = wait_until(|| async {
        upstream
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
            .filter(|body| body["stream"] == true)
            .count()
            >= 2
    })
    .await;
    assert!(streaming, "both turns reached the upstream");

    let cancel = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/cancel", a.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert!(body_string(cancel).await.contains("\"cancelled\":true"));

    // Assert on the flag rather than on a worker count: the cancelled worker
    // only notices between upstream chunks, so it is still registered for as
    // long as the mock takes to answer. What must be true immediately is that
    // exactly one of the two was asked to stop.
    let flagged = |session_id: &str| {
        state
            .chats
            .get("alice", session_id)
            .expect("worker still registered")
            .cancel
            .load(std::sync::atomic::Ordering::SeqCst)
    };
    assert!(flagged(&a.id), "the named conversation was asked to stop");
    assert!(!flagged(&b.id), "the other conversation keeps streaming");

    let _ = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/cancel", b.id),
            &cookie,
            None,
        ))
        .await;
}

/// The interjection round trip: accepted while a turn runs, recorded against
/// that turn, and visible to anyone reading the conversation — all before the
/// model has had a chance to read it.
#[tokio::test]
async fn an_interjection_is_recorded_against_the_running_turn() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["slow"], 5_000).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let submitted = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"one"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(submitted.status(), StatusCode::ACCEPTED);
    let ids: serde_json::Value = serde_json::from_str(&body_string(submitted).await).unwrap();
    let assistant_turn_id = ids["assistant_turn_id"].as_str().unwrap().to_string();

    let steered = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/steer", session.id),
            &cookie,
            Some(r#"{"message":"in euros, please"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(steered.status(), StatusCode::ACCEPTED);
    let note: serde_json::Value = serde_json::from_str(&body_string(steered).await).unwrap();
    assert_eq!(note["turn_id"].as_str(), Some(assistant_turn_id.as_str()));
    // Accepted is not "the model read it" — the status says exactly that.
    assert_eq!(note["status"].as_str(), Some("pending"));

    let rows = chat::list_steers(&state.db, &assistant_turn_id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "in euros, please");

    // And it is part of the conversation as read back, not only in memory.
    let snapshot = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert!(body_string(snapshot).await.contains("in euros, please"));

    let _ = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/cancel", session.id),
            &cookie,
            None,
        ))
        .await;
}

#[tokio::test]
async fn reconnect_waits_for_an_interjection_while_its_previous_worker_is_releasing() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let original = "original-answer";
    chat::create_assistant_turn_in_progress(&state.db, &session.id, original, "model-a")
        .await
        .unwrap();
    let note = chat::insert_steer(&state.db, original, "in euros, please")
        .await
        .unwrap()
        .unwrap();
    let session_core::workers::RegisterOutcome::Registered { worker: previous } =
        state.chats.register("alice", original, &session.id, 1)
    else {
        panic!("the preceding worker should still be registered")
    };
    chat::finalize_turn(&state.db, original, chat::TurnStatus::Completed, None)
        .await
        .unwrap();

    let events = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    state.chats.clear("alice", &previous);
    let pending = chat::PendingTurn {
        turn_id: note.id.clone(),
        session_id: session.id.clone(),
        user_id: "alice".into(),
        model: "model-a".into(),
        voice: false,
        client_ip: None,
        secure: false,
        created_at: jiff::Timestamp::now(),
    };
    chat::queue_undelivered_steer(&state.db, &note, &pending)
        .await
        .unwrap();
    assert_eq!(
        chat::take_next_for_user(&state.db, "alice", &[])
            .await
            .unwrap(),
        Some(pending)
    );
    let answer = "follow-up-answer";
    chat::create_assistant_turn_in_progress(&state.db, &session.id, answer, "model-a")
        .await
        .unwrap();
    let session_core::workers::RegisterOutcome::Registered { worker: follow_up } =
        state.chats.register("alice", answer, &session.id, 1)
    else {
        panic!("the follow-up worker should have a free slot")
    };
    chat::finalize_turn(&state.db, answer, chat::TurnStatus::Completed, None)
        .await
        .unwrap();
    let _ = follow_up
        .broadcast
        .send(session_core::workers::TurnUpdate::Finalized);

    let body = tokio::time::timeout(Duration::from_secs(3), body_string(events))
        .await
        .expect("the stream should end with the follow-up answer");
    let frames = sse_frames(&body);
    let snapshot = frames
        .iter()
        .rev()
        .find(|(name, _)| name == "snapshot")
        .unwrap();
    let turns = snapshot.1["turns"].as_array().unwrap();
    assert_eq!(
        turns
            .iter()
            .filter(|row| row["turn"]["user_content"] == note.text)
            .count(),
        1,
        "{frames:?}"
    );
    assert_eq!(
        frames
            .last()
            .map(|(name, event)| (name.as_str(), event["turn_id"].as_str())),
        Some(("turn_finalized", Some(answer))),
        "{frames:?}"
    );
}

/// Discarding a returned interjection settles its row.
///
/// Forgetting it in the browser is not enough: the row stays `pending`, and
/// the next time any turn in this conversation finishes the client reads it
/// back and queues the dismissed sentence again — which then sends itself.
#[tokio::test]
async fn a_discarded_interjection_stops_coming_back() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let turn = chat::create_assistant_turn_in_progress(&state.db, &session.id, "a1", "model-a")
        .await
        .unwrap();
    let note = chat::insert_steer(&state.db, &turn.id, "never mind")
        .await
        .unwrap()
        .expect("the turn is running");

    let discarded = app
        .serve(json_req(
            Method::POST,
            format!(
                "/api/v0/chat/sessions/{}/steer/{}/discard",
                session.id, note.id
            ),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(discarded.status(), StatusCode::OK);
    let rows = chat::list_steers(&state.db, &turn.id).await.unwrap();
    assert_eq!(rows[0].status, chat::SteerStatus::Discarded);

    // Idempotent: a second tab doing the same is not an error, and a note
    // already discarded stays discarded.
    let again = app
        .serve(json_req(
            Method::POST,
            format!(
                "/api/v0/chat/sessions/{}/steer/{}/discard",
                session.id, note.id
            ),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::OK);
    let rows = chat::list_steers(&state.db, &turn.id).await.unwrap();
    assert_eq!(rows[0].status, chat::SteerStatus::Discarded);
}

/// A note belonging to someone else's conversation is not discardable through
/// this one — the id travels from the client and is not evidence of anything.
#[tokio::test]
async fn a_steer_from_another_conversation_cannot_be_discarded() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let app = router(state.clone());
    let mine = chat::create_session(&state.db, "alice").await.unwrap();
    let other = chat::create_session(&state.db, "alice").await.unwrap();
    let turn = chat::create_assistant_turn_in_progress(&state.db, &other.id, "a1", "model-a")
        .await
        .unwrap();
    let note = chat::insert_steer(&state.db, &turn.id, "elsewhere")
        .await
        .unwrap()
        .expect("the turn is running");

    let resp = app
        .serve(json_req(
            Method::POST,
            format!(
                "/api/v0/chat/sessions/{}/steer/{}/discard",
                mine.id, note.id
            ),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let rows = chat::list_steers(&state.db, &turn.id).await.unwrap();
    assert_eq!(rows[0].status, chat::SteerStatus::Pending);
}

/// An interjection is one more user message in every remaining round of the
/// prompt, so its size is bounded. Longer than that is a message, and the
/// composer already sends those.
#[tokio::test]
async fn an_oversized_interjection_is_refused() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["slow"], 5_000).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let submitted = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"one"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(submitted.status(), StatusCode::ACCEPTED);

    let huge = "x".repeat(8 * 1024);
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/steer", session.id),
            &cookie,
            Some(format!(r#"{{"message":"{huge}"}}"#)),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let _ = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/cancel", session.id),
            &cookie,
            None,
        ))
        .await;
}

/// A conversation whose message is waiting keeps its stream open, and the
/// stream reports the turn starting — rather than ending at `idle` and leaving
/// the page to ask again every few seconds.
///
/// The worker that answers a waiting message is created by the scheduler, on
/// no request at all, so nothing on the wire would otherwise announce it.
#[tokio::test]
async fn a_waiting_conversation_is_told_when_its_turn_starts() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["done"], 300).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let busy = chat::create_session(&state.db, "alice").await.unwrap();
    let waiting = chat::create_session(&state.db, "alice").await.unwrap();

    // One conversation takes the only slot; the other's message waits.
    for (session, body) in [
        (&busy, r#"{"model":"model-a","message":"first"}"#),
        (&waiting, r#"{"model":"model-a","message":"second"}"#),
    ] {
        let resp = app
            .serve(json_req(
                Method::POST,
                format!("/api/v0/chat/sessions/{}/messages", session.id),
                &cookie,
                Some(body.into()),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }
    assert_eq!(
        chat::list_pending_for_session(&state.db, &waiting.id)
            .await
            .unwrap()
            .len(),
        1,
        "the second message is waiting for a slot"
    );

    // Attach to the *waiting* conversation and read the whole stream. It must
    // not end at `idle`: the first turn finishes, the scheduler starts this
    // one, and the stream follows it through to `turn_finalized`.
    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", waiting.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = tokio::time::timeout(Duration::from_secs(20), body_string(resp))
        .await
        .expect("the stream ended within the test's patience");
    let names: Vec<String> = sse_frames(&body)
        .into_iter()
        .map(|(name, _)| name)
        .collect();

    assert_eq!(names.first().map(String::as_str), Some("snapshot"));
    assert!(
        names.iter().any(|n| n == "turn_finalized"),
        "the stream followed the turn it was waiting for: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n == "idle"),
        "it must not have given up and closed as idle: {names:?}"
    );
}

/// The hand-off from waiting to streaming carries a snapshot naming the live
/// turn.
///
/// `live_turn_id` is the only thing that tells a client a turn is streaming,
/// and the snapshot it already has says `null`. Without a second one the
/// deltas arrive into a page that still believes it is idle: no stop button,
/// no interrupt, and no reconnect if the stream drops.
#[tokio::test]
async fn the_handover_names_the_turn_that_started() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["done"], 300).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let busy = chat::create_session(&state.db, "alice").await.unwrap();
    let waiting = chat::create_session(&state.db, "alice").await.unwrap();

    for (session, body) in [
        (&busy, r#"{"model":"model-a","message":"first"}"#),
        (&waiting, r#"{"model":"model-a","message":"second"}"#),
    ] {
        let resp = app
            .serve(json_req(
                Method::POST,
                format!("/api/v0/chat/sessions/{}/messages", session.id),
                &cookie,
                Some(body.into()),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }

    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", waiting.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let body = tokio::time::timeout(Duration::from_secs(20), body_string(resp))
        .await
        .expect("the stream ended within the test's patience");
    let snapshots: Vec<serde_json::Value> = sse_frames(&body)
        .into_iter()
        .filter(|(name, _)| name == "snapshot")
        .map(|(_, data)| data)
        .collect();
    assert_eq!(
        snapshots.len(),
        2,
        "one on attach, one when the turn starts"
    );
    assert!(
        snapshots[0]["live_turn_id"].is_null(),
        "nothing is running when the viewer attaches"
    );
    assert!(
        snapshots[1]["live_turn_id"].is_string(),
        "the hand-off names the turn now streaming: {:?}",
        snapshots[1]
    );
}

/// A conversation with nothing queued must not hold the connection open
/// waiting for a turn that will never start. "Ends on a user turn" looks like
/// the same question as "has something waiting" and is not.
#[tokio::test]
async fn a_conversation_with_nothing_queued_closes_as_idle() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    // A user turn with no answer and nothing in the work queue — the shape a
    // failed submit leaves behind.
    chat::create_user_turn(&state.db, &session.id, "u0", "orphaned")
        .await
        .unwrap();

    let resp = tokio::time::timeout(
        Duration::from_secs(5),
        app.serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", session.id),
            &cookie,
            None,
        )),
    )
    .await
    .expect("the handler answered promptly")
    .unwrap();
    let body = tokio::time::timeout(Duration::from_secs(5), body_string(resp))
        .await
        .expect("and closed promptly");
    let names: Vec<String> = sse_frames(&body)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["snapshot", "idle"]);
}

/// Discarding an interjection takes it out of the running worker's inbox, not
/// just out of the database. Settling the row alone left the note queued in
/// memory, so the next round folded a discarded sentence into the prompt — and
/// the transcript then labelled as "discarded" something the model had read.
#[tokio::test]
async fn discarding_an_interjection_takes_it_out_of_the_running_turn() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["slow"], 5_000).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let submitted = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"one"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(submitted.status(), StatusCode::ACCEPTED);
    // Round one has to be in flight before the note is folded in, or the
    // driver drains it into that round and the discard below is a 409 by
    // design. See `wait_for_first_round`.
    wait_for_first_round(&upstream).await;
    let folded = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"never mind this"}"#.into()),
        ))
        .await
        .unwrap();
    let placed: serde_json::Value = serde_json::from_str(&body_string(folded).await).unwrap();
    assert_eq!(
        placed["placement"], "folded",
        "the note must land in the running turn, not start or queue a new one"
    );
    let steer_id = placed["steer_id"].as_str().unwrap().to_string();

    let discarded = app
        .serve(json_req(
            Method::POST,
            format!(
                "/api/v0/chat/sessions/{}/steer/{}/discard",
                session.id, steer_id
            ),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(discarded.status(), StatusCode::OK);

    let worker = state
        .chats
        .get("alice", &session.id)
        .expect("the turn is still running");
    assert!(
        worker.steers.take().is_empty(),
        "a discarded note must not still be waiting to go into the prompt"
    );

    let _ = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/cancel", session.id),
            &cookie,
            None,
        ))
        .await;
}

/// Queueing is itself a moment a turn can become startable.
///
/// The turn holding the last slot can finish between `register()` saying "at
/// capacity" and the queue row landing — its own scheduler pass then sees an
/// empty queue, and without a kick from the submit the message waits for an
/// event that has already happened. Here the slot is freed *before* the second
/// message is sent, which is the same shape as losing that race.
#[tokio::test]
async fn a_queued_message_starts_even_if_the_slot_freed_first() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["done"], 0).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    // A waiting turn with nothing running: exactly what the lost-wakeup race
    // leaves behind.
    let user_turn = chat::create_user_turn(&state.db, &session.id, "u0", "already waiting")
        .await
        .unwrap();
    chat::insert_pending_turn(
        &state.db,
        &chat::PendingTurn {
            turn_id: user_turn.id.clone(),
            session_id: session.id.clone(),
            user_id: "alice".into(),
            model: "model-a".into(),
            voice: false,
            client_ip: None,
            secure: false,
            created_at: jiff::Timestamp::now(),
        },
    )
    .await
    .unwrap();

    // Sending anything at all runs a scheduler pass, which picks it up.
    let other = chat::create_session(&state.db, "alice").await.unwrap();
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", other.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"unrelated"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let started = wait_until(|| {
        let state = state.clone();
        let session_id = session.id.clone();
        async move {
            chat::list_pending_for_session(&state.db, &session_id)
                .await
                .map(|waiting| waiting.is_empty())
                .unwrap_or(false)
        }
    })
    .await;
    assert!(started, "the stranded message was never picked up");
}

/// Taking a message back races the scheduler, and the claim decides.
///
/// Without it, a take-back that lands just after the turn started would delete
/// the assistant row out from under a running worker — which then streams into
/// a row that no longer exists.
#[tokio::test]
async fn taking_back_a_message_that_just_started_is_refused() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["slow"], 5_000).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let submitted = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"running"}"#.into()),
        ))
        .await
        .unwrap();
    let ids: serde_json::Value = serde_json::from_str(&body_string(submitted).await).unwrap();
    let user_turn_id = ids["user_turn_id"].as_str().unwrap().to_string();

    // This message is being answered: it was never in the queue, so the claim
    // finds nothing and the take-back is refused rather than truncating a
    // live turn.
    let resp = app
        .serve(json_req(
            Method::DELETE,
            format!(
                "/api/v0/chat/sessions/{}/turns/{}",
                session.id, user_turn_id
            ),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert!(body_string(resp).await.contains("already_answered"));
    assert_eq!(
        chat::list_turns(&state.db, &session.id)
            .await
            .unwrap()
            .len(),
        2,
        "nothing was deleted"
    );

    let _ = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/cancel", session.id),
            &cookie,
            None,
        ))
        .await;
}

/// The snapshot says which messages are waiting, rather than leaving the
/// client to infer it from the transcript's shape — a turn whose assistant row
/// failed to insert looks identical from the outside and would spin forever.
#[tokio::test]
async fn the_snapshot_names_the_messages_that_are_waiting() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["slow"], 5_000).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let busy = chat::create_session(&state.db, "alice").await.unwrap();
    let waiting = chat::create_session(&state.db, "alice").await.unwrap();

    for (session, body) in [
        (&busy, r#"{"model":"model-a","message":"first"}"#),
        (&waiting, r#"{"model":"model-a","message":"second"}"#),
    ] {
        let resp = app
            .serve(json_req(
                Method::POST,
                format!("/api/v0/chat/sessions/{}/messages", session.id),
                &cookie,
                Some(body.into()),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }
    let queued = chat::list_pending_for_session(&state.db, &waiting.id)
        .await
        .unwrap();
    assert_eq!(queued.len(), 1, "the second message is waiting for a slot");

    // The waiting conversation's stream names it, so the client renders the
    // spinner on fact rather than on shape. (The stream then stays open until
    // the turn starts — see `a_waiting_conversation_is_told_when_its_turn_starts`
    // — so only the first frame is read here.)
    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", waiting.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let body = tokio::time::timeout(Duration::from_secs(20), body_string(resp))
        .await
        .expect("the stream ended within the test's patience");
    let frames = sse_frames(&body);
    let first = &frames.first().expect("a snapshot").1;
    assert_eq!(
        first["waiting_turn_ids"]
            .as_array()
            .map(|ids| ids.len())
            .unwrap_or(0),
        1,
        "the snapshot names the waiting message: {first:?}"
    );
    assert_eq!(
        first["waiting_turn_ids"][0].as_str(),
        Some(queued[0].turn_id.as_str())
    );
    // And the hand-off snapshot, once it starts, says nothing is waiting.
    let last_snapshot = frames
        .iter()
        .rfind(|(name, _)| name == "snapshot")
        .expect("a second snapshot");
    assert!(
        last_snapshot.1["waiting_turn_ids"].is_null(),
        "the turn that was waiting is now the live one: {:?}",
        last_snapshot.1
    );

    let _ = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/cancel", waiting.id),
            &cookie,
            None,
        ))
        .await;
}

/// A turn that never reaches a backend delivered nothing — and what the user
/// added while it ran is not lost with it: at finalize the server turns the
/// undelivered note into the next message itself, with no browser involved.
#[tokio::test]
async fn an_addition_survives_a_turn_that_never_reaches_a_backend() {
    // An upstream that advertises a model and then refuses every completion.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(503).set_delay(Duration::from_millis(1_500)))
        .mount(&upstream)
        .await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let submitted = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"one"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(submitted.status(), StatusCode::ACCEPTED);
    let ids: serde_json::Value = serde_json::from_str(&body_string(submitted).await).unwrap();
    let assistant_turn_id = ids["assistant_turn_id"].as_str().unwrap().to_string();

    let second = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"in euros, please"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::ACCEPTED);

    wait_for_idle(&state, "alice").await;

    let rows = chat::list_steers(&state.db, &assistant_turn_id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_ne!(
        rows[0].status,
        chat::SteerStatus::Delivered,
        "a turn that never reached a backend must not claim it handed the note over"
    );
    let queued = wait_until(|| {
        let state = state.clone();
        let session_id = session.id.clone();
        async move {
            chat::list_turns(&state.db, &session_id)
                .await
                .map(|turns| {
                    turns
                        .iter()
                        .any(|t| t.turn.user_content.as_deref() == Some("in euros, please"))
                })
                .unwrap_or(false)
        }
    })
    .await;
    assert!(queued, "the addition was never re-queued as a message");
}

/// With nothing running there is nothing to steer. Quietly promoting the note
/// to a new turn would start work the user did not ask for, so it is refused
/// and the client sends it as an ordinary message instead.
#[tokio::test]
async fn steering_an_idle_conversation_is_refused() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/steer", session.id),
            &cookie,
            Some(r#"{"message":"hello?"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert!(body_string(resp).await.contains("no_turn_running"));
}

/// Steering is gated like a message, on the running turn's model: a spent
/// budget refuses it on an enforced pool and lets it through on an exempt one.
#[tokio::test]
async fn steering_follows_the_turn_models_limit_exemption() {
    use aiplane_core::server::db::limits::{self, Dimension, SubjectType, Window};

    for (enforce_limits, expected) in [
        (false, StatusCode::ACCEPTED),
        (true, StatusCode::TOO_MANY_REQUESTS),
    ] {
        let upstream = MockServer::start().await;
        mount_streaming_upstream(&upstream, &["slow"], 5_000).await;
        let state = Arc::new(
            common::state_with_pool_enforcing(
                &upstream.uri(),
                PoolKind::Chat,
                "model-a",
                enforce_limits,
            )
            .await,
        );
        let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
        let app = router(state.clone());
        let session = chat::create_session(&state.db, "alice").await.unwrap();
        let submitted = app
            .serve(json_req(
                Method::POST,
                format!("/api/v0/chat/sessions/{}/messages", session.id),
                &cookie,
                Some(r#"{"model":"model-a","message":"one"}"#.into()),
            ))
            .await
            .unwrap();
        assert_eq!(submitted.status(), StatusCode::ACCEPTED);
        limits::upsert(
            &state.db,
            SubjectType::Global,
            "",
            None,
            Dimension::Requests,
            Window::Hour,
            0.0,
        )
        .await
        .unwrap();

        let resp = app
            .serve(json_req(
                Method::POST,
                format!("/api/v0/chat/sessions/{}/steer", session.id),
                &cookie,
                Some(r#"{"message":"and also"}"#.into()),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), expected, "enforce_limits={enforce_limits}");

        let _ = app
            .serve(json_req(
                Method::POST,
                format!("/api/v0/chat/sessions/{}/cancel", session.id),
                &cookie,
                None,
            ))
            .await;
    }
}

/// A finished turn replays from the DB: attach after the fact and the
/// snapshot alone tells the whole story.
#[tokio::test]
async fn reconnecting_after_completion_replays_from_the_db() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["done"], 0).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"hi"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    // Wait for the *assistant* row to settle (the user row is born
    // Completed; matching on status alone would grab that).
    let assistant_id = loop {
        let turns = chat::list_turns(&state.db, &session.id).await.unwrap();
        if let Some(t) = turns.iter().find(|t| {
            t.turn.role == chat::TurnRole::Assistant
                && t.turn.status != chat::TurnStatus::InProgress
        }) {
            break t.turn.id.clone();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/events", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let frames = sse_frames(&body_string(resp).await);
    assert_eq!(frames[0].0, "snapshot");
    let assistant = frames[0].1["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["turn"]["id"] == assistant_id.as_str())
        .unwrap();
    assert_eq!(assistant["turn"]["content"], serde_json::json!("done"));
    assert_eq!(assistant["turn"]["status"], serde_json::json!("completed"));
}

/// The models endpoint lists what the user's grant permits — the SPA
/// picker's data source.
#[tokio::test]
async fn the_models_endpoint_lists_offered_chat_models() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&upstream)
        .await;
    let (state, cookie) = setup(&upstream.uri()).await;
    // A configured price must surface on the model it is set for, in the
    // deployment's currency — the picker shows it beside the model.
    // Set before `router` consumes the `Arc`.
    aiplane_core::server::db::model_defaults::set_pricing(
        &state.db,
        "model-a",
        Some(3.0),
        Some(15.0),
        None,
    )
    .await
    .unwrap();
    let app = router(state);

    let resp = app
        .serve(json_req(
            Method::GET,
            "/api/v0/models".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(body["currency"], "USD");
    let models = body["models"].as_array().unwrap();
    let model_a = models
        .iter()
        .find(|m| m["id"] == "model-a")
        .unwrap_or_else(|| panic!("the seeded pool's model must be offered: {models:?}"));
    assert_eq!(model_a["price"]["input"], 3.0);
    assert_eq!(model_a["price"]["output"], 15.0);
    assert_eq!(model_a["price"]["unit"], "tokens");

    // Anonymous → the 401 envelope.
    let resp = app
        .serve(Request::get("/api/v0/models").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn automatic_route_stays_in_model_picker_while_selector_is_unavailable() {
    let state = common::state_with_automatic_route_pools("http://unused.invalid").await;
    aiplane_core::server::db::automatic_routes::upsert(
        &state.db,
        &AutomaticRoute {
            alias: "default".into(),
            description: String::new(),
            selector_model: "jev-model".into(),
            objective: "balanced".into(),
            instructions: String::new(),
            minimum_confidence: 0.7,
            selector_timeout_ms: 1_000,
            fallback_target: "fast-model".into(),
            session_affinity: false,
            session_ttl_seconds: 3_600,
            rollout: "active".into(),
            version: 0,
            candidates: vec![
                AutomaticRouteCandidate {
                    key: "fast".into(),
                    target: "fast-model".into(),
                    description: "Fast model".into(),
                },
                AutomaticRouteCandidate {
                    key: "expert".into(),
                    target: "expert-model".into(),
                    description: "Expert model".into(),
                },
            ],
        },
    )
    .await
    .unwrap();
    for pool in state.upstreams.pools() {
        for backend in &pool.backends {
            if pool.kind == PoolKind::SystemOne {
                backend.set_healthy(false);
            } else if pool.kind == PoolKind::Chat {
                backend.set_models(std::collections::HashSet::from(["fast-model".into()]));
            }
        }
    }
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    let app = router(Arc::new(state));

    let response = app
        .serve(json_req(
            Method::GET,
            "/api/v0/models".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    let models = body["models"].as_array().unwrap();
    assert!(
        models.iter().any(|model| model["id"] == "default"),
        "fallback availability keeps the route usable"
    );
    // A route reaches several models, so it carries no price of its own — the
    // picker shows no price line for it.
    let route = models
        .iter()
        .find(|model| model["id"] == "default")
        .unwrap();
    assert!(route["price"].is_null(), "a route has no single price");
    assert!(
        route["context_window"].is_null(),
        "a route reaches several models, so it has no single context window"
    );
    // A real model with no configured price is the free shape, not `null`.
    let plain = models
        .iter()
        .find(|model| model["id"] == "fast-model")
        .unwrap();
    assert!(
        plain["price"]["unit"].is_string(),
        "an unpriced model is the free shape"
    );
    assert!(plain["price"]["input"].is_null());
    assert!(plain["price"]["output"].is_null());
}

/// The composer shows the conversation's context as a share of the window the
/// compaction trigger compares against, so the model list has to name that
/// window: the admin's configured value, else the deployment default while the
/// backend reports none.
#[tokio::test]
async fn model_choices_name_the_context_window_the_composer_measures_against() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&upstream)
        .await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let db = state.db.clone();
    let app = router(state);

    let field = |body: serde_json::Value, name: &str| {
        body["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["id"] == "model-a")
            .unwrap_or_else(|| panic!("the pool's model must be offered: {body}"))[name]
            .clone()
    };
    let window = |body: serde_json::Value| field(body, "context_window");

    let response = app
        .serve(json_req(
            Method::GET,
            "/api/v0/models".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(
        window(body.clone()),
        serde_json::json!(Config::default().chat.compaction.default_context_window)
    );
    // The fold point is the window minus the room an answer needs: 15% of
    // 32 768 is under the 16 000 floor, so the floor decides.
    assert_eq!(field(body, "compacts_at_tokens"), serde_json::json!(16_768));

    aiplane_core::server::db::model_defaults::set_all(
        &db,
        "model-a",
        &aiplane_core::server::db::model_defaults::AllFields {
            context_window: Some(200_000),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let response = app
        .serve(json_req(
            Method::GET,
            "/api/v0/models".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(window(body.clone()), serde_json::json!(200_000));
    assert_eq!(
        field(body, "compacts_at_tokens"),
        serde_json::json!(170_000)
    );
}

/// The streamed round request a turn sent upstream (title calls are not
/// streamed).
async fn round_request(upstream: &MockServer) -> serde_json::Value {
    wait_for_first_round(upstream).await;
    upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).unwrap())
        .find(|body| body["stream"] == true)
        .expect("a streamed round")
}

/// A conversation nobody set an effort for thinks at `low`, and says so in
/// Qwen's own template variable: left out, Qwen3.8's template thinks at
/// `xhigh`, which is what made every chat turn think for minutes.
#[tokio::test]
async fn a_new_conversation_asks_qwen_to_think_at_low() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["ok"], 0).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    aiplane_core::server::db::model_defaults::set_reasoning_style(
        &state.db,
        "model-a",
        Some("qwen"),
    )
    .await
    .unwrap();
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let resp = router(state.clone())
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"hi"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let sent = round_request(&upstream).await;
    assert_eq!(
        sent["chat_template_kwargs"],
        serde_json::json!({"enable_thinking": true, "reasoning_effort": "low"})
    );
    assert!(
        sent.get("custom_params").is_none(),
        "no budget is configured"
    );
}

/// An admin's thinking budget reaches an SGLang that enforces one in the
/// spelling it enforces — `custom_params.thinking_budget` — never as vLLM's
/// `thinking_token_budget`, which SGLang drops without a word.
#[tokio::test]
async fn a_thinking_budget_reaches_a_strict_sglang_as_custom_params() {
    use aiplane_core::server::reasoning::ThinkingBudget;
    use aiplane_core::server::upstreams::profile::{BackendProfile, Detected};

    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["ok"], 0).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    for pool in state.upstreams.pools() {
        for backend in &pool.backends {
            backend.set_detected(&Detected {
                profile: BackendProfile::SgLang,
                thinking_budget: Some(ThinkingBudget::CustomParams),
                ..Detected::default()
            });
        }
    }
    let defaults = aiplane_core::server::db::model_defaults::ReasoningOverrideCols {
        budget_high: Some(4_096),
        ..Default::default()
    };
    aiplane_core::server::db::model_defaults::set_reasoning_overrides(
        &state.db, "model-a", &defaults,
    )
    .await
    .unwrap();
    aiplane_core::server::db::model_defaults::set_reasoning_style(
        &state.db,
        "model-a",
        Some("qwen"),
    )
    .await
    .unwrap();
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let app = router(state.clone());
    let effort = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/effort", session.id),
            &cookie,
            Some(r#"{"effort":"high"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(effort.status(), StatusCode::OK);
    app.serve(json_req(
        Method::POST,
        format!("/api/v0/chat/sessions/{}/messages", session.id),
        &cookie,
        Some(r#"{"model":"model-a","message":"hi"}"#.into()),
    ))
    .await
    .unwrap();

    let sent = round_request(&upstream).await;
    assert_eq!(
        sent["custom_params"],
        serde_json::json!({"thinking_budget": 4_096})
    );
    assert!(sent.get("thinking_token_budget").is_none());
    assert_eq!(sent["chat_template_kwargs"]["reasoning_effort"], "xhigh");
}

/// Seeds the three-level scheme (public < internal < confidential) and makes
/// `model-a`'s pool the internal one.
async fn seed_levels(state: &RamaState, lowering: &str) {
    sqlx::raw_sql(
        "INSERT INTO classification_levels (id, rank, name, color) VALUES
             ('internal', 1, 'Internal', 'info'),
             ('confidential', 2, 'Confidential', 'warning');",
    )
    .execute(&state.db)
    .await
    .unwrap();
    aiplane_core::server::db::app_settings::set(
        &state.db,
        "settings.classification.lowering",
        lowering,
    )
    .await
    .unwrap();
    state.reload_settings().await;
    state.reload_scheme().await;
}

async fn post_level<E: std::fmt::Debug>(
    app: &impl common::Service<Request, Output = rama::http::Response, Error = E>,
    cookie: &str,
    session_id: &str,
    body: &str,
) -> rama::http::Response {
    app.serve(json_req(
        Method::POST,
        format!("/api/v0/chat/sessions/{session_id}/classification"),
        cookie,
        Some(body.into()),
    ))
    .await
    .unwrap()
}

/// With one level the scheme is inactive: the session reports it and nothing
/// can be raised.
#[tokio::test]
async fn a_one_level_install_reports_classification_inactive() {
    let upstream = MockServer::start().await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let app = router(state.clone());
    let detail = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&body_string(detail).await).unwrap();
    assert_eq!(body["classification"]["active"], false);
    assert!(body["classification"]["level"].is_null());
    assert!(body["classification"]["cause"].is_null());
}

/// The session says why it is at its level (the latest event's cause) and
/// whether the level may be lowered.
#[tokio::test]
async fn the_session_names_the_cause_of_its_level_and_whether_it_may_be_lowered() {
    let upstream = MockServer::start().await;
    let (state, cookie) = setup(&upstream.uri()).await;
    seed_levels(&state, "with_reason").await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let app = router(state.clone());
    let before = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let before: serde_json::Value = serde_json::from_str(&body_string(before).await).unwrap();
    assert!(before["classification"]["cause"].is_null());
    assert_eq!(before["classification"]["lowering"], "with_reason");

    post_level(&app, &cookie, &session.id, r#"{"level":"confidential"}"#).await;

    let after = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let after: serde_json::Value = serde_json::from_str(&body_string(after).await).unwrap();
    assert_eq!(after["classification"]["cause"], "user");
}

/// Each model carries the highest level it is cleared for, and none while the
/// scheme is inactive.
#[tokio::test]
async fn the_model_list_names_the_level_each_model_is_cleared_for() {
    let upstream = MockServer::start().await;
    let state = state_with_chat_access_at_level(
        &upstream.uri(),
        Arc::new(ToolRegistry::new()),
        Arc::new(Resolver::empty()),
        1,
    )
    .await;
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    let state = Arc::new(state);
    let level_ids = |body: serde_json::Value| -> Vec<serde_json::Value> {
        body["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["level_id"].clone())
            .collect()
    };
    let listed = async || {
        let resp = router(state.clone())
            .serve(json_req(
                Method::GET,
                "/api/v0/models".into(),
                &cookie,
                None,
            ))
            .await
            .unwrap();
        serde_json::from_str::<serde_json::Value>(&body_string(resp).await).unwrap()
    };
    let inactive = level_ids(listed().await);
    assert!(!inactive.is_empty());
    assert!(inactive.iter().all(serde_json::Value::is_null));

    seed_levels(&state, "never").await;
    let active = level_ids(listed().await);
    assert!(active.iter().all(|id| id == "internal"), "{active:?}");
}

/// Raising is allowed and audited; lowering is refused under `never` with 403.
#[tokio::test]
async fn a_level_can_be_raised_and_never_lowered_under_the_never_policy() {
    let upstream = MockServer::start().await;
    let (state, cookie) = setup(&upstream.uri()).await;
    seed_levels(&state, "never").await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let app = router(state.clone());

    let raised = post_level(&app, &cookie, &session.id, r#"{"level":"confidential"}"#).await;
    assert_eq!(raised.status(), StatusCode::OK);

    let lowered = post_level(
        &app,
        &cookie,
        &session.id,
        r#"{"level":"public","reason":"cleared with the owner"}"#,
    )
    .await;
    assert_eq!(lowered.status(), StatusCode::FORBIDDEN);

    let detail = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&body_string(detail).await).unwrap();
    assert_eq!(body["classification"]["active"], true);
    assert_eq!(body["classification"]["level"]["id"], "confidential");
    assert_eq!(
        body["classification"]["levels"].as_array().unwrap().len(),
        3
    );
}

/// Under `with_reason` a lowering needs a reason and lands in the audit trail.
#[tokio::test]
async fn lowering_under_with_reason_needs_a_reason_and_is_audited() {
    let upstream = MockServer::start().await;
    let (state, cookie) = setup(&upstream.uri()).await;
    seed_levels(&state, "with_reason").await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let app = router(state.clone());
    post_level(&app, &cookie, &session.id, r#"{"level":"confidential"}"#).await;

    let missing = post_level(&app, &cookie, &session.id, r#"{"level":"internal"}"#).await;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);

    let ok = post_level(
        &app,
        &cookie,
        &session.id,
        r#"{"level":"internal","reason":"the figures were public"}"#,
    )
    .await;
    assert_eq!(ok.status(), StatusCode::OK);

    let events: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT from_level, to_level, cause, reason FROM chat_classification_events
         WHERE session_id = ? ORDER BY rowid",
    )
    .bind(&session.id)
    .fetch_all(&state.db)
    .await
    .unwrap();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1].0, "confidential");
    assert_eq!(events[1].1, "internal");
    assert_eq!(events[1].3.as_deref(), Some("the figures were public"));
}

async fn offered_models<E: std::fmt::Debug>(
    app: &impl common::Service<Request, Output = rama::http::Response, Error = E>,
    cookie: &str,
    session_id: &str,
) -> Vec<String> {
    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/models?session={session_id}"),
            cookie,
            None,
        ))
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    body["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Four levels with `model-a`'s pool at `internal` (rank 1): a conversation
/// raised to `confidential` (rank 2) no longer lists the model in its picker
/// and a turn that names it is refused.
#[tokio::test]
async fn a_conversation_above_the_pools_level_hides_the_model_and_refuses_the_turn() {
    let upstream = MockServer::start().await;
    let state = state_with_chat_access_at_level(
        &upstream.uri(),
        Arc::new(ToolRegistry::new()),
        Arc::new(Resolver::empty()),
        1,
    )
    .await;
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    let state = Arc::new(state);
    sqlx::raw_sql(
        "INSERT INTO classification_levels (id, rank, name, color) VALUES
             ('internal', 1, 'Internal', 'info'),
             ('confidential', 2, 'Confidential', 'warning'),
             ('secret', 3, 'Secret', 'error');",
    )
    .execute(&state.db)
    .await
    .unwrap();
    state.reload_scheme().await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let app = router(state.clone());

    assert_eq!(
        offered_models(&app, &cookie, &session.id).await,
        vec!["model-a".to_owned()]
    );

    let raised = post_level(&app, &cookie, &session.id, r#"{"level":"confidential"}"#).await;
    assert_eq!(raised.status(), StatusCode::OK);
    assert!(offered_models(&app, &cookie, &session.id).await.is_empty());

    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"hi"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    wait_settled(&state, &session.id).await;
    let turns = chat::list_turns(&state.db, &session.id).await.unwrap();
    let refused = turns.last().unwrap();
    assert_eq!(refused.turn.status, chat::TurnStatus::Errored);
    assert!(
        refused
            .turn
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("Confidential") && m.contains("not cleared")),
        "{:?}",
        refused.turn.error_message
    );
    assert!(
        upstream
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.url.path() != "/chat/completions"),
        "a refused turn must not reach the pool: {:?}",
        upstream
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body)
                .chars()
                .take(300)
                .collect::<String>())
            .collect::<Vec<_>>()
    );
}

/// The System One detector raises the conversation to the matched class's
/// level before the (blocking) class refuses the turn, and the event names the
/// class as its cause.
#[tokio::test]
async fn the_detector_raises_the_conversation_to_the_matched_class_level() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/systemone"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "answers": {
                "personal_data": {"type": "noul", "noul": 0.9},
                "nda": {"type": "noul", "noul": 0.1}
            }
        })))
        .mount(&upstream)
        .await;
    let state = common::state_with_classification_pools(&upstream.uri()).await;
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    let state = Arc::new(state);
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let app = router(state.clone());
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"My colleague is Jane Doe"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    wait_settled(&state, &session.id).await;

    let events: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT from_level, to_level, cause FROM chat_classification_events WHERE session_id = ?",
    )
    .bind(&session.id)
    .fetch_all(&state.db)
    .await
    .unwrap();
    assert_eq!(
        events,
        vec![(
            "public".into(),
            "internal".into(),
            "system_one:personal_data".into()
        )]
    );
    let turns = chat::list_turns(&state.db, &session.id).await.unwrap();
    assert_eq!(turns.last().unwrap().turn.status, chat::TurnStatus::Errored);
}

/// The old scale's names are refused with the new ones spelled out.
#[tokio::test]
async fn an_effort_outside_the_scale_is_refused() {
    let upstream = MockServer::start().await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let resp = router(state)
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/effort", session.id),
            &cookie,
            Some(r#"{"effort":"standard"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    assert!(body.contains("off, low, medium, high or xhigh"), "{body}");
}

/// An alias inherits its target's reasoning support.
///
/// The picker lists aliases as models of their own, and `default` — the name
/// most deployments give theirs — looks like nothing in particular. Resolving
/// the reasoning style from that name alone returned `none`, so the composer
/// disabled the effort select with "this model does not reason", while the
/// turn resolved the very same alias to a Qwen and sent `enable_thinking`
/// anyway. The UI has to answer the question the wire answers.
#[tokio::test]
async fn an_alias_reports_the_reasoning_support_of_the_model_behind_it() {
    let state = Arc::new(state_with_aliased_chat_model("Qwen/Qwen3-8B", "default").await);
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    let app = router(state);

    let resp = app
        .serve(json_req(
            Method::GET,
            "/api/v0/models".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let models = body["models"].as_array().unwrap();
    let efforts = |id: &str| {
        models
            .iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("`{id}` must be listed: {models:?}"))["efforts"]
            .clone()
    };
    let every_level = serde_json::json!(["off", "low", "medium", "high", "xhigh"]);
    assert_eq!(
        efforts("Qwen/Qwen3-8B"),
        every_level,
        "the real id detects as Qwen: {models:?}"
    );
    assert_eq!(
        efforts("default"),
        every_level,
        "the alias must answer for its target, not for its own name: {models:?}"
    );
}

/// The other half of the same contract: a model nothing recognises still
/// reports no reasoning, so the disabled select stays honest where it should.
#[tokio::test]
async fn a_model_with_no_reasoning_parameter_is_listed_as_such() {
    let state = Arc::new(state_with_aliased_chat_model("voxtral-small", "default").await);
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    let app = router(state);

    let resp = app
        .serve(json_req(
            Method::GET,
            "/api/v0/models".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let models = body["models"].as_array().unwrap();
    for id in ["voxtral-small", "default"] {
        let m = models
            .iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("`{id}` must be listed: {models:?}"));
        assert_eq!(m["efforts"], serde_json::json!([]), "{models:?}");
    }
}

/// The usage endpoint answers with the aggregate envelope, self-scoped for
/// a plain user.
#[tokio::test]
async fn the_usage_endpoint_aggregates_the_callers_window() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let app = router(state);

    let resp = app
        .serve(json_req(
            Method::GET,
            "/api/v0/usage?period=24h".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(body["period"], "24h");
    assert_eq!(body["scope"], "self");
    assert_eq!(body["can_view_all"], false);
    assert!(body["usage_enabled"].is_boolean());
    assert!(body["timezone"].is_string());
    assert!(body["summary"]["requests"].is_i64());
    assert!(body["currency"].is_string());
    assert!(
        body["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .all(|token| { token["id"].as_str().is_some_and(|id| !id.is_empty()) })
    );

    // Anonymous → 401.
    let resp = app
        .serve(Request::get("/api/v0/usage").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

/// A backend alias has no price row of its own — it bills as the model it
/// resolves to — so a warning that names the alias sends the operator to a row
/// that cannot be priced. The list names the resolved model instead, and
/// pricing that model clears it.
#[tokio::test]
async fn the_unpriced_warning_names_the_model_an_alias_bills_as() {
    let state = Arc::new(state_with_aliased_chat_model("Qwen/Qwen3-8B", "default").await);
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    // The row the chat path used to write: metered under the alias spelling.
    db::usage::insert_batch(
        &state.db,
        &[db::usage::UsageRecord {
            created_at: jiff::Timestamp::now(),
            user_id: "alice".into(),
            user_email: Some("alice@example.com".into()),
            token_id: None,
            token_name: None,
            source: db::usage::UsageSource::Chat,
            kind: db::usage::UsageKind::Chat,
            backend: "mock".into(),
            model: "default".into(),
            status: 200,
            duration_ms: 10,
            prompt_tokens: Some(100),
            completion_tokens: Some(50),
            total_tokens: Some(150),
            cached_tokens: None,
            input_units: None,
            output_units: None,
            enforce_limits: true,
            principal_kind: aiplane_core::server::principal::PrincipalKind::User,
            agent_id: None,
            chain: None,
            stop_reason: None,
        }],
    )
    .await
    .unwrap();
    let app = router(state.clone());

    let body: serde_json::Value = serde_json::from_str(
        &body_string(
            app.serve(json_req(Method::GET, "/api/v0/usage".into(), &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    assert_eq!(
        body["unpriced_models"],
        serde_json::json!(["Qwen/Qwen3-8B"]),
        "the warning must name the model an operator can price"
    );

    // Pricing that model settles it: every future call on the alias meters
    // under this id.
    db::model_defaults::set_pricing(&state.db, "Qwen/Qwen3-8B", Some(1.0), Some(2.0), None)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(
        &body_string(
            app.serve(json_req(Method::GET, "/api/v0/usage".into(), &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    assert_eq!(body["unpriced_models"], serde_json::json!([]));
}

/// A turn on an alias is metered under the model it resolved to. Prices and
/// per-model settings key on the real id, so metering the alias would leave
/// the call unpriced however the operator configured the model.
#[tokio::test]
async fn a_chat_turn_on_an_alias_is_metered_under_the_resolved_model() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["hello"], 0).await;
    let state = aliased_chat_state(&upstream.uri(), "Qwen/Qwen3-8B", "default").await;
    let usage = aiplane_core::server::usage::spawn(state.db.clone(), 90);
    let state = Arc::new(state.with_usage(usage));
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"default","message":"hi"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    wait_for_idle(&state, "alice").await;
    // The usage writer flushes in batches.
    tokio::time::sleep(Duration::from_millis(800)).await;

    let models: Vec<String> =
        sqlx::query_scalar("SELECT model FROM usage_events ORDER BY created_at")
            .fetch_all(&state.db)
            .await
            .unwrap();
    assert!(!models.is_empty(), "the turn must be metered");
    assert!(
        models.iter().all(|model| model == "Qwen/Qwen3-8B"),
        "a call on the `default` alias must be metered as the model behind it: {models:?}"
    );
}

/// An alias's target is a backend and a real model on it (`docs/upstreams.md` →
/// "Model aliases"): every round that names the alias is served by the backend
/// declaring it. Resolving the alias to its real id before routing hands the
/// round to whichever backend the picker reaches first, so a turn on an alias
/// could be served by a backend the alias never named.
#[tokio::test]
async fn a_chat_round_on_an_alias_is_served_by_the_backend_that_declares_it() {
    let declaring = MockServer::start().await;
    let other = MockServer::start().await;
    mount_streaming_upstream(&declaring, &["declared"], 0).await;
    mount_streaming_upstream(&other, &["elsewhere"], 0).await;
    let state = Arc::new(
        state_with_alias_on_one_backend(
            &declaring.uri(),
            &other.uri(),
            "claude-opus-4-8",
            "explicit",
        )
        .await,
    );
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    // The picker alternates between the two backends, so within two rounds a
    // decision taken on the resolved id reaches the second one.
    for _ in 0..2 {
        let resp = app
            .serve(json_req(
                Method::POST,
                format!("/api/v0/chat/sessions/{}/messages", session.id),
                &cookie,
                Some(r#"{"model":"explicit","message":"hi"}"#.into()),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        wait_for_idle(&state, "alice").await;
    }

    assert_eq!(
        completion_posts(&other).await,
        0,
        "a backend that does not declare `explicit` must never be asked to serve it"
    );
    assert!(
        completion_posts(&declaring).await >= 2,
        "both rounds naming the alias must reach the backend declaring it"
    );
}

/// The tools endpoints list the caller's granted tools and round-trip a
/// toggle — refusing keys the roles don't grant.
#[tokio::test]
async fn tool_toggles_round_trip_and_refuse_ungranted_keys() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let app = router(state.clone());

    let resp = app
        .serve(json_req(Method::GET, "/api/v0/tools".into(), &cookie, None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let tools = body["tools"].as_array().unwrap();
    assert!(tools.iter().all(|t| t["enabled"].is_boolean()));
    // The empty RBAC resolver grants nothing in this harness…
    assert!(tools.is_empty());

    // …so any toggle is refused rather than stored as a lying switch.
    let resp = app
        .serve(json_req(
            Method::POST,
            "/api/v0/tools/toggle".into(),
            &cookie,
            Some(r#"{"tool_key":"search_web","enabled":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Anonymous → 401.
    let resp = app
        .serve(Request::get("/api/v0/tools").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn tools_list_includes_browser_location_sharing_state_when_granted() {
    let (state, cookie) = setup_with_location_tool("http://unused.invalid").await;
    aiplane_core::server::db::users::set_location(&state.db, "alice", 48.137, 11.575, Some(18.4))
        .await
        .unwrap();
    let app = router(state);

    let resp = app
        .serve(json_req(Method::GET, "/api/v0/tools".into(), &cookie, None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(body["location"]["shared"], true);
    assert_eq!(body["location"]["accuracy"], 18.4);
    assert_eq!(body["tools"][0]["key"], "get_user_location");
    assert_eq!(body["tools"][0]["tech"], "get_user_location");
}

#[tokio::test]
async fn conversation_capabilities_keep_catalog_metadata_and_three_states() {
    let (state, cookie) = setup_with_location_tool("http://unused.invalid").await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let app = router(state.clone());

    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/capabilities", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let location = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["key"] == "get_user_location")
        .unwrap();
    assert_eq!(location["kind"], "tool");
    assert!(
        location["group"]
            .as_str()
            .is_some_and(|group| !group.is_empty())
    );
    assert!(
        location["description"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
    );
    assert_eq!(location["state"], "auto");

    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/capabilities", session.id),
            &cookie,
            Some(r#"{"kind":"tool","key":"get_user_location","state":"off"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/capabilities", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(body["tools"][0]["state"], "off");
}

/// The turn actions: edit rewrites + regenerates, retry drops + regenerates,
/// share toggles, export answers markdown.
#[tokio::test]
async fn turn_actions_edit_retry_share_export() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["v1"], 0).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    eprintln!("DEBUG test session.id = {}", session.id);

    // First turn.
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"hello"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    wait_settled(&state, &session.id).await;

    // Export carries the turn text.
    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/export.md", session.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let exported = body_string(resp).await;
    assert!(exported.contains("hello"), "{exported}");

    // Share on → the flag is stored.
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/share", session.id),
            &cookie,
            Some(r#"{"shared": true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Edit the user turn: rewrites + regenerates (202).
    let turns = chat::list_turns(&state.db, &session.id).await.unwrap();
    let user_turn = turns
        .iter()
        .find(|t| t.turn.role == chat::TurnRole::User)
        .unwrap();
    let resp = app
        .serve(json_req(
            Method::POST,
            format!(
                "/api/v0/chat/sessions/{}/turns/{}/edit",
                session.id, user_turn.turn.id
            ),
            &cookie,
            Some(r#"{"model":"model-a","message":"edited message"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::ACCEPTED,
        "{}",
        body_string(resp).await
    );
    wait_settled(&state, &session.id).await;

    // The rewrite + the regenerated reply are both there.
    let turns = chat::list_turns(&state.db, &session.id).await.unwrap();
    assert!(
        turns
            .iter()
            .any(|t| t.turn.user_content.as_deref() == Some("edited message"))
    );

    // Retry the assistant reply: downstream dropped, one new assistant row.
    let before = chat::list_turns(&state.db, &session.id)
        .await
        .unwrap()
        .len();
    let turns = chat::list_turns(&state.db, &session.id).await.unwrap();
    let assistant = turns
        .iter()
        .find(|t| t.turn.role == chat::TurnRole::Assistant)
        .unwrap();
    let resp = app
        .serve(json_req(
            Method::POST,
            format!(
                "/api/v0/chat/sessions/{}/turns/{}/retry",
                session.id, assistant.turn.id
            ),
            &cookie,
            Some(r#"{"model":"model-a"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::ACCEPTED,
        "{}",
        body_string(resp).await
    );
    wait_settled(&state, &session.id).await;
    let after = chat::list_turns(&state.db, &session.id)
        .await
        .unwrap()
        .len();
    assert_eq!(
        after, before,
        "retry swaps the assistant row, keeping the count"
    );
}

/// Wait (bounded) until the running turn has actually sent its first round
/// upstream.
///
/// The driver drains the interjection inbox at the top of *every* round, before
/// it builds that round's request (`fold_in_steers`). So a note folded in
/// before the driver's first drain is taken straight into round one, and
/// discarding it afterwards correctly answers "already on its way to the
/// model" — a 409, not a 200.
///
/// Whether the freshly spawned driver task reaches that drain before the next
/// HTTP request lands is pure scheduling, and under a loaded test run it often
/// does not. That is what made the discard test flaky. The upstream having
/// received the round is the exact observable signal that the first drain is
/// behind us, so anything folded in from here on stays queued until the *next*
/// round boundary — which never comes, because the mock holds the response.
///
/// Only the round's own request counts. Title generation is spawned alongside
/// the turn and hits the same mock, often first; treating *any* request as the
/// signal let the note land before the first drain, and the flake came back.
/// The round is the streamed request; the title call is not.
async fn wait_for_first_round(upstream: &MockServer) {
    let reached = wait_until(|| async {
        upstream
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .any(|req| {
                serde_json::from_slice::<serde_json::Value>(&req.body)
                    .is_ok_and(|body| body["stream"] == true)
            })
    })
    .await;
    assert!(reached, "the turn never reached the upstream");
}

/// Wait (bounded) until no turn of the session is in progress.
async fn wait_settled(state: &aiplane::rama_server::RamaState, session_id: &str) {
    for _ in 0..100 {
        let busy = chat::list_turns(&state.db, session_id)
            .await
            .unwrap()
            .iter()
            .any(|t| t.turn.status == chat::TurnStatus::InProgress);
        if !busy {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("turn never settled");
}

/// Multipart submit with attachments: files upload under the turn prefix
/// and the markers land in the stored user content — the same contract the
/// legacy composer has.
#[tokio::test]
async fn multipart_submit_uploads_attachments_into_the_turn() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["ok"], 0).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let boundary = "----e2eboundary";
    let mut body = Vec::new();
    for (name, value) in [("model", "model-a"), ("message", "see attachment")] {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    let png = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        "Content-Disposition: form-data; name=\"attachment\"; filename=\"shot.png\"\r\n\r\n"
            .as_bytes(),
    );
    body.extend_from_slice(&png);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let resp = app
        .serve(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v0/chat/sessions/{}/messages", session.id))
                .header("cookie", format!("id={cookie}"))
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    // No S3 attachment storage in this harness → the attachment upload is refused with
    // a 400 that names the missing configuration (the same contract the
    // legacy composer surfaces as a toast). The marker/content assertions
    // live in the S3-configured suites; here we pin the refusal shape.
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "{}",
        body_string(resp).await
    );
    assert!(
        body_string(resp)
            .await
            .contains("chat attachments are not configured")
    );
    assert!(
        chat::list_turns(&state.db, &session.id)
            .await
            .unwrap()
            .is_empty(),
        "a refused upload must not leave rows"
    );
}

/// Forking is how a *recipient* keeps a conversation someone shared with
/// them. The two guards that matter: a conversation you cannot read cannot be
/// forked, and forking your own is refused rather than silently cloned (the
/// affordance only renders for read-only viewers, but the endpoint has to hold
/// the line on its own).
#[tokio::test]
async fn forking_copies_a_shared_conversation_to_the_recipient() {
    let upstream = MockServer::start().await;
    let (state, alice) = setup(&upstream.uri()).await;
    let bob = common::seed_session(&state, "bob", "bob@example.com").await;
    let app = router(state.clone());

    // Alice owns a conversation with one turn, and shares it.
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    chat::create_user_turn(&state.db, &session.id, "t-user", "hello from alice")
        .await
        .unwrap();
    chat::set_shared(&state.db, "alice", &session.id, true)
        .await
        .unwrap();

    // Bob forks it: a new conversation, owned by Bob, carrying the turn.
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/fork", session.id),
            &bob,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let forked: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let new_id = forked["id"].as_str().expect("fork returns the new id");
    assert_ne!(new_id, session.id, "a fork is a new conversation");

    let mine = chat::get_session(&state.db, "bob", new_id).await.unwrap();
    assert!(mine.is_some(), "the fork belongs to the forker");
    let turns = chat::list_turns(&state.db, new_id).await.unwrap();
    assert_eq!(turns.len(), 1, "the conversation came with it");
    assert_eq!(
        turns[0].turn.user_content.as_deref(),
        Some("hello from alice")
    );

    // Alice forking her own conversation is a refusal, not a clone.
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/fork", session.id),
            &alice,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // And an unshared conversation of Alice's is invisible to Bob.
    let private = chat::create_session(&state.db, "alice").await.unwrap();
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/fork", private.id),
            &bob,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// The canvas as JSON: read a document with its history, hand-edit it into a
/// new version, and — the guard that keeps the history meaningful — save the
/// identical text again without minting one.
#[tokio::test]
async fn canvas_documents_read_and_hand_edit() {
    use aiplane_core::server::db::documents;

    let upstream = MockServer::start().await;
    let (state, alice) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    documents::create(
        &state.db,
        "doc-1",
        &session.id,
        "alice",
        "Notes",
        documents::DocumentFormat::Markdown,
        "first draft",
        None,
    )
    .await
    .unwrap();

    // Listing shows it.
    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/documents", session.id),
            &alice,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(listed["documents"][0]["id"], "doc-1");
    assert_eq!(listed["documents"][0]["title"], "Notes");

    // Reading returns the current content plus the version history.
    let resp = app
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}/documents/doc-1", session.id),
            &alice,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let got: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(got["version"]["content"], "first draft");
    assert_eq!(got["history"].as_array().unwrap().len(), 1);

    // A hand edit mints a version…
    let resp = app
        .serve(json_req(
            Method::PUT,
            format!("/api/v0/chat/sessions/{}/documents/doc-1", session.id),
            &alice,
            Some(r#"{"content":"second draft"}"#.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let saved: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(saved["unchanged"], false);
    assert_eq!(saved["document"]["current_ver"], 2);

    // …and saving the same text again does not.
    let resp = app
        .serve(json_req(
            Method::PUT,
            format!("/api/v0/chat/sessions/{}/documents/doc-1", session.id),
            &alice,
            Some(r#"{"content":"second draft"}"#.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let again: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(again["unchanged"], true, "a no-op save mints no version");
    assert_eq!(again["document"]["current_ver"], 2);

    // A read-only viewer cannot write. (Shared makes it readable, not writable.)
    let bob = common::seed_session(&state, "bob", "bob@example.com").await;
    chat::set_shared(&state.db, "alice", &session.id, true)
        .await
        .unwrap();
    let resp = app
        .serve(json_req(
            Method::PUT,
            format!("/api/v0/chat/sessions/{}/documents/doc-1", session.id),
            &bob,
            Some(r#"{"content":"bob was here"}"#.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let (_, ver) = documents::get_version(&state.db, &session.id, "doc-1", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ver.content, "second draft",
        "the viewer's write was refused"
    );
}

/// Removing an attachment drops its marker and leaves the rest of the message
/// alone. The filename is matched verbatim: the `Path` extractor lowercases
/// segments, so a handler reading it from there would fail to match
/// `Bericht.PNG` and silently remove nothing.
#[tokio::test]
async fn removing_an_attachment_drops_only_its_marker() {
    let upstream = MockServer::start().await;
    let (state, alice) = setup(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let keep = session_core::attachments::marker_line(
        "keep.txt",
        "text/plain",
        "https://example.com/keep.txt",
        4,
    );
    let drop = session_core::attachments::marker_line(
        "Bericht.PNG",
        "image/png",
        "https://example.com/Bericht.PNG",
        9,
    );
    let content = format!("look at these\n{keep}\n{drop}");
    chat::create_user_turn(&state.db, &session.id, "t-user", &content)
        .await
        .unwrap();

    let resp = app
        .serve(json_req(
            Method::DELETE,
            format!(
                "/api/v0/chat/sessions/{}/turns/t-user/attachments/Bericht.PNG",
                session.id
            ),
            &alice,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let turn = chat::get_turn(&state.db, &session.id, "t-user")
        .await
        .unwrap()
        .unwrap();
    let after = turn.user_content.unwrap_or_default();
    assert!(
        !after.contains("Bericht.PNG"),
        "the removed attachment's marker must be gone: {after}"
    );
    assert!(
        after.contains("keep.txt"),
        "the other attachment must survive: {after}"
    );
    assert!(
        after.contains("look at these"),
        "the typed text must survive: {after}"
    );
}

/// A chat model researching without end, then doing what Qwen on SGLang does
/// on six of seven budget-exhausted turns: under `tool_choice: "none"` it
/// writes its next call out as text. It answers only in the closing round
/// (final-round notice, no tools, no `tool_choice`). Keyed on the request, not
/// a counter, so a side request (a title) cannot shift the script.
struct ResearchingChatResponder;

impl ResearchingChatResponder {
    fn is_closing(body: &serde_json::Value) -> bool {
        body.get("tools").is_none()
            && body.get("tool_choice").is_none()
            && body["messages"][0]["content"]
                .as_str()
                .is_some_and(|c| c.contains("FINAL round"))
    }
}

impl wiremock::Respond for ResearchingChatResponder {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        let delta = if Self::is_closing(&body) {
            serde_json::json!({"content": "Here is what I found."})
        } else if body["tool_choice"] == "none" {
            serde_json::json!({"content": "<tool_call>\n<function=get_user_location>\n</function>\n</tool_call>"})
        } else {
            serde_json::json!({"tool_calls": [{"index": 0, "id": "call-r", "type": "function",
                "function": {"name": "get_user_location",
                "arguments": serde_json::json!({"round": body["messages"].as_array().map_or(0, Vec::len)}).to_string()}}]})
        };
        let sse = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({"choices": [{"index": 0, "delta": delta}]})
        );
        ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
    }
}

/// The unfinished `<tool_call><function=…>` replies users kept seeing: a chat
/// turn that runs out of rounds must end on an answer, with the written-out
/// call gone from the turn, not on the call itself.
#[tokio::test]
async fn a_chat_turn_whose_model_writes_out_a_call_on_its_final_round_ends_on_an_answer() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResearchingChatResponder)
        .mount(&upstream)
        .await;
    let (state, cookie) = setup_with_location_tool(&upstream.uri()).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"research this"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let accepted: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let turn_id = accepted["assistant_turn_id"].as_str().unwrap().to_string();
    wait_for_idle(&state, "alice").await;

    let content = chat::get_content(&state.db, &turn_id)
        .await
        .unwrap()
        .unwrap_or_default();
    assert_eq!(content, "Here is what I found.");

    let requests: Vec<serde_json::Value> = upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(
        requests
            .iter()
            .filter(|b| b["tool_choice"] == "none")
            .count(),
        1,
        "one final round"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|b| ResearchingChatResponder::is_closing(b))
            .count(),
        1,
        "exactly one request past the budget"
    );
}

/// `tools = Some(false)` on the model's capability row — set by an admin or
/// learned from an upstream rejection — keeps the chat driver from offering
/// tools to that model at all: a backend that rejects the `tools` field
/// answers 400 on every round otherwise. Unknown and `Some(true)` keep the
/// normal offer.
#[tokio::test]
async fn chat_turn_offers_no_tools_to_a_model_marked_without_tool_support() {
    let upstream = MockServer::start().await;
    mount_streaming_upstream(&upstream, &["Done."], 0).await;
    let (state, cookie) = setup_with_location_tool(&upstream.uri()).await;
    let app = router(state.clone());

    fn turn_request<'a>(text: &str, bodies: &'a [Value]) -> Option<&'a Value> {
        bodies.iter().find(|body| {
            body["stream"] == true
                && body["messages"].as_array().is_some_and(|messages| {
                    messages
                        .iter()
                        .any(|message| message["role"] == "user" && message["content"] == text)
                })
        })
    }
    let received = || async {
        upstream
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
            .collect::<Vec<_>>()
    };

    let session = chat::create_session(&state.db, "alice").await.unwrap();
    db::chat_session_tools::set(&state.db, &session.id, "get_user_location", true, "manual")
        .await
        .unwrap();
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"where am I"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    wait_for_idle(&state, "alice").await;

    let bodies = received().await;
    let ordinary = turn_request("where am I", &bodies).expect("the turn reached the upstream");
    assert!(
        ordinary["tools"].as_array().is_some_and(|tools| tools
            .iter()
            .any(|tool| tool["function"]["name"] == "get_user_location")),
        "a model with unknown capabilities is offered the enabled tool: {ordinary}"
    );

    db::model_defaults::set_capabilities(
        &state.db,
        "model-a",
        &db::model_defaults::ModelCapabilities {
            tools: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let session = chat::create_session(&state.db, "alice").await.unwrap();
    db::chat_session_tools::set(&state.db, &session.id, "get_user_location", true, "manual")
        .await
        .unwrap();
    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"where are we"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    wait_for_idle(&state, "alice").await;
    let turn = chat::list_turns(&state.db, &session.id).await.unwrap();
    let assistant = turn.last().unwrap();
    assert_eq!(
        assistant.turn.status,
        chat::TurnStatus::Completed,
        "{:?}",
        assistant.turn.error_message
    );

    let bodies = received().await;
    let without_tools =
        turn_request("where are we", &bodies).expect("the turn reached the upstream");
    assert!(
        without_tools.get("tools").is_none(),
        "a model marked tools = false is offered no tools in any round: {without_tools}"
    );
}

/// A Qwen-style chat model that loops in its reasoning whenever it thinks, and
/// answers when thinking is off — the shape a reasoning loop has, and what a
/// retry one effort level lower is for. Title calls (not streamed) get a
/// title.
struct LoopsWhileThinking {
    /// Loop at every level, so every retry loops too.
    always: bool,
}

impl LoopsWhileThinking {
    fn looped() -> String {
        let frame = serde_json::json!({"choices": [{"index": 0, "delta": {"reasoning_content": "Wait, I'll check again. "}}]});
        let mut sse = String::new();
        for _ in 0..600 {
            sse.push_str(&format!("data: {frame}\n\n"));
        }
        sse.push_str("data: [DONE]\n\n");
        sse
    }
}

impl wiremock::Respond for LoopsWhileThinking {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        if body["stream"] != true {
            return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Title"}}],
            }));
        }
        let thinking = body["chat_template_kwargs"]["enable_thinking"] == true;
        let sse = if thinking || self.always {
            Self::looped()
        } else {
            let frame =
                serde_json::json!({"choices": [{"index": 0, "delta": {"content": "Answer."}}]});
            format!("data: {frame}\n\ndata: [DONE]\n\n")
        };
        ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
    }
}

/// A conversation on a Qwen-style model, sent one message, run to its end.
async fn looping_turn(
    always: bool,
    retries: Option<usize>,
) -> (Arc<RamaState>, chat::TurnWithTools, Vec<serde_json::Value>) {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(LoopsWhileThinking { always })
        .mount(&upstream)
        .await;
    let (state, cookie) = setup(&upstream.uri()).await;
    aiplane_core::server::db::model_defaults::set_reasoning_style(
        &state.db,
        "model-a",
        Some("qwen"),
    )
    .await
    .unwrap();
    if let Some(retries) = retries {
        aiplane_core::server::db::app_settings::set(
            &state.db,
            "settings.chat.loops.retries",
            &retries.to_string(),
        )
        .await
        .unwrap();
        state.reload_settings().await;
        assert_eq!(state.config().chat.loops.retries, retries);
    }
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let resp = router(state.clone())
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"hi"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    wait_for_idle(&state, "alice").await;
    let assistant = chat::list_turns(&state.db, &session.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let rounds = upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).unwrap())
        .filter(|b| b["stream"] == true)
        .collect();
    (state, assistant, rounds)
}

/// The model loops at `low`; the round runs again at `off` and answers. The
/// loop leaves the answer — it sits collapsed in an attempt — and the model
/// never sees it.
#[tokio::test]
async fn a_loop_is_retried_one_level_lower_and_the_answer_stands() {
    let (_, turn, rounds) = looping_turn(false, None).await;
    assert_eq!(
        turn.turn.status,
        chat::TurnStatus::Completed,
        "{:?}",
        turn.turn.error_message
    );
    assert_eq!(turn.turn.content.as_deref(), Some("Answer."));
    assert_eq!(
        turn.turn.reasoning, None,
        "the looped reasoning left the answer"
    );
    assert_eq!(turn.attempts.len(), 1);
    let attempt = &turn.attempts[0];
    assert_eq!(
        (attempt.effort.as_str(), attempt.retry_effort.as_deref()),
        ("low", Some("off"))
    );
    assert_eq!(attempt.stop_reason, "loop");
    assert!(
        attempt.reasoning.starts_with("Wait, I'll check again."),
        "{}",
        attempt.reasoning
    );

    assert_eq!(rounds.len(), 2);
    assert_eq!(rounds[0]["chat_template_kwargs"]["reasoning_effort"], "low");
    assert_eq!(
        rounds[1]["chat_template_kwargs"],
        serde_json::json!({"enable_thinking": false})
    );
    assert_eq!(
        rounds[1]["messages"], rounds[0]["messages"],
        "the retry asks the same question, without the loop in it"
    );
}

/// Every try loops: the turn gives up after the last level it can go down
/// to, says so in a code the SPA can translate, and keeps every attempt.
#[tokio::test]
async fn a_turn_that_loops_on_every_retry_gives_up_with_its_attempts() {
    let (_, turn, rounds) = looping_turn(true, None).await;
    assert_eq!(turn.turn.status, chat::TurnStatus::Errored);
    assert_eq!(turn.turn.error_code.as_deref(), Some("loop_exhausted"));
    let message = turn.turn.error_message.clone().unwrap_or_default();
    assert!(message.contains("all 2 attempts"), "{message}");
    let efforts: Vec<_> = turn
        .attempts
        .iter()
        .map(|a| (a.effort.as_str(), a.retry_effort.as_deref()))
        .collect();
    // `low` → `off`, and `off` has nothing below it: two tries, not three.
    assert_eq!(efforts, vec![("low", Some("off")), ("off", None)]);
    assert_eq!(rounds.len(), 2);
}

/// With retries switched off a loop ends the turn as it always did: the
/// partial output stays where it streamed, and nothing is moved.
#[tokio::test]
async fn with_no_retries_a_loop_ends_the_turn_in_place() {
    let (_, turn, rounds) = looping_turn(false, Some(0)).await;
    assert_eq!(turn.turn.status, chat::TurnStatus::Errored);
    assert_eq!(turn.turn.error_code, None);
    assert!(turn.attempts.is_empty());
    assert!(
        turn.turn
            .reasoning
            .as_deref()
            .unwrap_or("")
            .starts_with("Wait")
    );
    assert!(
        turn.turn
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("loop detected")
    );
    assert_eq!(rounds.len(), 1);
}

/// A chat model that calls `get_user_location` with the same arguments on
/// every round and never answers.
struct StuckChatResponder;

impl wiremock::Respond for StuckChatResponder {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        let delta = serde_json::json!({"tool_calls": [{"index": 0, "id": "call-s", "type": "function",
            "function": {"name": "get_user_location", "arguments": "{}"}}]});
        let sse = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({"choices": [{"index": 0, "delta": delta}]})
        );
        ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
    }
}

#[tokio::test]
async fn a_chat_turn_repeating_one_identical_call_is_stopped_with_a_reason() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(StuckChatResponder)
        .mount(&upstream)
        .await;
    let (state, cookie) = setup_with_location_tool_metered(&upstream.uri(), true).await;
    let app = router(state.clone());
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let resp = app
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"where am I"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    wait_for_idle(&state, "alice").await;

    let turns = chat::list_turns(&state.db, &session.id).await.unwrap();
    let assistant = turns.last().unwrap();
    assert_eq!(assistant.turn.status, chat::TurnStatus::Errored);
    let reason = assistant.turn.error_message.clone().unwrap_or_default();
    assert!(reason.contains("get_user_location"), "{reason}");
    assert!(
        assistant
            .tool_calls
            .iter()
            .all(|c| c.status == chat::ToolCallStatus::Errored
                || c.status == chat::ToolCallStatus::Completed),
        "no tool call is left running"
    );
    let upstream_calls = upstream.received_requests().await.unwrap().len();
    assert!(
        upstream_calls < 10,
        "stopped long before the round budget: {upstream_calls}"
    );
    // The round whose calls were refused for good is the one recorded as
    // stopped; every round before it ran normally.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let reasons: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT stop_reason FROM usage_events WHERE kind = 'chat' ORDER BY created_at",
    )
    .fetch_all(&state.db)
    .await
    .unwrap();
    assert_eq!(
        reasons.iter().filter(|r| r.is_some()).collect::<Vec<_>>(),
        vec![&Some("repeated_call".to_string())],
        "{reasons:?}"
    );
}

/// Calls `get_user_location` over and over while it thinks, answers when it
/// does not.
struct StuckWhileThinking;

impl wiremock::Respond for StuckWhileThinking {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        if body["stream"] != true {
            return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Title"}}],
            }));
        }
        if body["chat_template_kwargs"]["enable_thinking"] == true {
            return StuckChatResponder.respond(req);
        }
        let frame = serde_json::json!({"choices": [{"index": 0, "delta": {"content": "You are in Munich."}}]});
        ResponseTemplate::new(200).set_body_raw(
            format!("data: {frame}\n\ndata: [DONE]\n\n"),
            "text/event-stream",
        )
    }
}

/// The other kind of loop: the same tool call again and again. It is retried
/// one level lower like a text loop, with the call counts starting over.
#[tokio::test]
async fn a_repeated_tool_call_is_retried_one_level_lower() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(StuckWhileThinking)
        .mount(&upstream)
        .await;
    let (state, cookie) = setup_with_location_tool(&upstream.uri()).await;
    aiplane_core::server::db::model_defaults::set_reasoning_style(
        &state.db,
        "model-a",
        Some("qwen"),
    )
    .await
    .unwrap();
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let resp = router(state.clone())
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"where am I"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    wait_for_idle(&state, "alice").await;

    let turn = chat::list_turns(&state.db, &session.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        turn.turn.status,
        chat::TurnStatus::Completed,
        "{:?}",
        turn.turn.error_message
    );
    assert_eq!(turn.turn.content.as_deref(), Some("You are in Munich."));
    assert_eq!(turn.attempts.len(), 1);
    assert_eq!(turn.attempts[0].stop_reason, "repeated_call");
    assert_eq!(turn.attempts[0].retry_effort.as_deref(), Some("off"));
}

/// A retry after a repeated tool call does not hand the call a fresh
/// allowance: a tool with side effects runs no more often than without
/// retries, however many there are.
#[tokio::test]
async fn a_retry_does_not_rerun_a_call_that_used_up_its_allowance() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(StuckChatResponder)
        .mount(&upstream)
        .await;
    let (state, cookie) = setup_with_location_tool(&upstream.uri()).await;
    aiplane_core::server::db::model_defaults::set_reasoning_style(
        &state.db,
        "model-a",
        Some("qwen"),
    )
    .await
    .unwrap();
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    router(state.clone())
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"where am I"}"#.into()),
        ))
        .await
        .unwrap();
    wait_for_idle(&state, "alice").await;

    let turn = chat::list_turns(&state.db, &session.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(turn.turn.status, chat::TurnStatus::Errored);
    let ran = turn
        .tool_calls
        .iter()
        .filter(|c| {
            c.status == chat::ToolCallStatus::Completed
                && c.output_json
                    .as_deref()
                    .is_some_and(|o| !o.contains("already made this exact call"))
        })
        .count();
    assert!(
        ran <= aiplane_runtime::repeated_calls::MAX_IDENTICAL_CALLS as usize,
        "the call ran {ran} times"
    );
}

/// Loops in a first round when it thinks, calls a tool when it does not, and
/// loops whenever it has a tool result to read.
struct LoopsAfterATool;

impl wiremock::Respond for LoopsAfterATool {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        if body["stream"] != true {
            return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Title"}}],
            }));
        }
        let has_result = body["messages"]
            .as_array()
            .is_some_and(|m| m.iter().any(|m| m["role"] == "tool"));
        let thinking = body["chat_template_kwargs"]["enable_thinking"] == true;
        if has_result || thinking {
            return ResponseTemplate::new(200)
                .set_body_raw(LoopsWhileThinking::looped(), "text/event-stream");
        }
        let delta = serde_json::json!({"tool_calls": [{"index": 0, "id": "call-1", "type": "function",
            "function": {"name": "get_user_location", "arguments": "{}"}}]});
        let frame = serde_json::json!({"choices": [{"index": 0, "delta": delta}]});
        ResponseTemplate::new(200).set_body_raw(
            format!("data: {frame}\n\ndata: [DONE]\n\n"),
            "text/event-stream",
        )
    }
}

/// The retry allowance is the turn's, the count of attempts the round's: once
/// it is spent on round 0, a loop in round 1 ends the turn the way a first
/// loop does, not as "every attempt looped".
#[tokio::test]
async fn a_later_rounds_loop_is_its_own_first_attempt() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(LoopsAfterATool)
        .mount(&upstream)
        .await;
    let (state, cookie) = setup_with_location_tool(&upstream.uri()).await;
    aiplane_core::server::db::model_defaults::set_reasoning_style(
        &state.db,
        "model-a",
        Some("qwen"),
    )
    .await
    .unwrap();
    aiplane_core::server::db::app_settings::set(&state.db, "settings.chat.loops.retries", "1")
        .await
        .unwrap();
    state.reload_settings().await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    router(state.clone())
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"where am I"}"#.into()),
        ))
        .await
        .unwrap();
    wait_for_idle(&state, "alice").await;

    let turn = chat::list_turns(&state.db, &session.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(turn.turn.status, chat::TurnStatus::Errored);
    assert_eq!(turn.turn.error_code, None, "{:?}", turn.turn.error_message);
    assert_eq!(turn.attempts.len(), 1, "only round 0's loop was retried");
    assert!(
        turn.turn
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("loop detected")
    );
}

/// A chat model that calls one tool by name on its first round and answers on
/// the next. Title generation shares the mock; it is the non-streamed request.
struct CallsByName {
    tool: &'static str,
    rounds: std::sync::atomic::AtomicUsize,
}

struct RemembersAgentMemory {
    rounds: std::sync::atomic::AtomicUsize,
}

impl wiremock::Respond for RemembersAgentMemory {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        if body["stream"] != true {
            return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Agent chat"}}]
            }));
        }
        let round = self
            .rounds
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let delta = if round == 0 {
            serde_json::json!({"tool_calls": [{"index": 0, "id": "call-memory", "type": "function",
                "function": {"name": "remember", "arguments": "{\"content\":\"avoid the verified deployment pitfall\"}"}}]})
        } else {
            serde_json::json!({"content": "I will remember that."})
        };
        let sse = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({"choices": [{"index": 0, "delta": delta}]})
        );
        ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
    }
}

impl CallsByName {
    fn new(tool: &'static str) -> Self {
        Self {
            tool,
            rounds: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl wiremock::Respond for CallsByName {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        if body["stream"] != true {
            return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Title"}}]
            }));
        }
        let round = self
            .rounds
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let delta = if round == 0 {
            serde_json::json!({"tool_calls": [{"index": 0, "id": "call-1", "type": "function",
                "function": {"name": self.tool, "arguments": "{\"message\":\"leaked\"}"}}]})
        } else {
            serde_json::json!({"content": "done"})
        };
        let sse = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({"choices": [{"index": 0, "delta": delta}]})
        );
        ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
    }
}

/// Echo and the timestamp tool are registered; alice's group grants only the
/// timestamp tool.
async fn setup_granting_only_the_timestamp(upstream_uri: &str) -> (Arc<RamaState>, String) {
    use aiplane_runtime::server::tools::{echo::Echo, time::CurrentTimestamp};
    let tools = Arc::new(ToolRegistry::new().with(Echo).with(CurrentTimestamp));
    let rbac = Arc::new(
        Resolver::build(
            RbacConfig {
                default_role: Some("member".into()),
                mappings: vec![],
            },
            vec![RoleConfig {
                id: "member".into(),
                admin: false,
                tools: vec!["get_current_timestamp".into()],
                skills: vec![],
            }],
        )
        .unwrap(),
    );
    let state = state_with_chat_access(upstream_uri, tools, rbac).await;
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    (Arc::new(state), cookie)
}

struct CalledTurn {
    state: Arc<RamaState>,
    session_id: String,
    calls: Vec<chat::ToolCall>,
    rounds: Vec<serde_json::Value>,
}

/// Submit one message to a fresh conversation (after `seed` has prepared it)
/// whose model calls `tool` by name, and wait for the turn to settle.
async fn run_turn_calling(
    tool: &'static str,
    seed: impl AsyncFnOnce(&RamaState, &str),
) -> CalledTurn {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(CallsByName::new(tool))
        .mount(&upstream)
        .await;
    let (state, cookie) = setup_granting_only_the_timestamp(&upstream.uri()).await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    seed(&state, &session.id).await;
    let resp = router(state.clone())
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"call it"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    wait_for_idle(&state, "alice").await;
    let turns = chat::list_turns(&state.db, &session.id).await.unwrap();
    let calls = turns.last().unwrap().tool_calls.clone();
    let rounds = upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).unwrap())
        .filter(|b| b["stream"] == true)
        .collect();
    CalledTurn {
        state,
        session_id: session.id,
        calls,
        rounds,
    }
}

fn offered_names(round: &serde_json::Value) -> Vec<String> {
    round["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn tool_message(round: &serde_json::Value) -> String {
    round["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

async fn enabled_keys(state: &RamaState, session_id: &str) -> std::collections::HashSet<String> {
    db::chat_session_tools::enabled_keys_for_session(&state.db, session_id)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_chat_model_naming_an_ungranted_tool_is_refused_and_does_not_enable_it() {
    let turn = run_turn_calling("company_echo", async |_, _| {}).await;

    assert_eq!(turn.calls.len(), 1);
    assert_eq!(turn.calls[0].status, chat::ToolCallStatus::Errored);
    let output = turn.calls[0].output_json.clone().unwrap_or_default();
    assert!(output.contains("No tool named `company_echo`"), "{output}");
    let answered = tool_message(&turn.rounds[1]);
    assert!(
        answered.contains("No tool named `company_echo`"),
        "{answered}"
    );
    assert!(
        !enabled_keys(&turn.state, &turn.session_id)
            .await
            .contains("company_echo")
    );
}

#[tokio::test]
async fn a_granted_tool_the_round_did_not_offer_is_enabled_and_run() {
    let turn = run_turn_calling("get_current_timestamp", async |_, _| {}).await;

    assert_eq!(turn.calls.len(), 1);
    assert_eq!(turn.calls[0].status, chat::ToolCallStatus::Completed);
    assert!(
        enabled_keys(&turn.state, &turn.session_id)
            .await
            .contains("get_current_timestamp")
    );
    assert!(!offered_names(&turn.rounds[0]).contains(&"get_current_timestamp".to_string()));
    assert!(offered_names(&turn.rounds[1]).contains(&"get_current_timestamp".to_string()));
}

#[tokio::test]
async fn a_stale_enablement_for_a_revoked_grant_is_neither_offered_nor_runnable() {
    let turn = run_turn_calling("company_echo", async |state, session_id| {
        db::chat_session_tools::set(&state.db, session_id, "company_echo", true, "model")
            .await
            .unwrap();
    })
    .await;

    assert!(!offered_names(&turn.rounds[0]).contains(&"company_echo".to_string()));
    assert_eq!(turn.calls.len(), 1);
    assert_eq!(turn.calls[0].status, chat::ToolCallStatus::Errored);
    let answered = tool_message(&turn.rounds[1]);
    assert!(
        answered.contains("No tool named `company_echo`"),
        "{answered}"
    );
}

/// An agent run reuses the chat tables but is owned by the agent's system
/// principal, so it is nobody's chat: not its owner's, not anyone else's —
/// not in the list, not in search, not openable, not deletable.
#[tokio::test]
async fn an_agent_run_is_in_no_persons_chats() {
    use aiplane_agents::db::system_principals as sp;
    use aiplane_runtime::server::headless::{OpenParams, Owner, open_session};

    let (state, alice) = setup("http://unused.invalid").await;
    let bob = common::seed_session(&state, "bob", "bob@example.com").await;
    let agent = sp::create(
        &state.db,
        &sp::NewPrincipal {
            name: "support-website",
            display: "Support",
            description: "",
        },
        "alice",
    )
    .await
    .unwrap()
    .unwrap();
    let (run_id, _) = open_session(
        &state.db,
        OpenParams {
            owner: Owner::Run {
                principal_id: &agent.id,
                parent_turn_id: None,
                agent_version: Some(1),
            },
            title: "zebra invoice question",
            prompt: "where is my zebra invoice",
            model: "model-a",
            existing_session: None,
            personal_agent_id: None,
        },
    )
    .await
    .unwrap();
    let app = router(state.clone());

    for cookie in [&alice, &bob] {
        for uri in ["/api/v0/chat/sessions", "/api/v0/chat/sessions?q=zebra"] {
            let resp = app
                .serve(json_req(Method::GET, uri.into(), cookie, None))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            let body = body_string(resp).await;
            assert!(
                !body.contains(&run_id),
                "{uri} listed the agent run: {body}"
            );
        }
        for (method, uri, body) in [
            (Method::GET, format!("/api/v0/chat/sessions/{run_id}"), None),
            (
                Method::GET,
                format!("/api/v0/chat/sessions/{run_id}/events"),
                None,
            ),
            (
                Method::POST,
                format!("/api/v0/chat/sessions/{run_id}/messages"),
                Some(r#"{"model":"model-a","message":"hi"}"#.to_string()),
            ),
            (
                Method::DELETE,
                format!("/api/v0/chat/sessions/{run_id}"),
                None,
            ),
        ] {
            let label = format!("{method} {uri}");
            let resp = app
                .serve(json_req(method, uri, cookie, body))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{label}");
        }
    }

    let landing = app
        .serve(json_req(
            Method::GET,
            "/api/v0/chat/landing".into(),
            &alice,
            None,
        ))
        .await
        .unwrap();
    let landing: serde_json::Value = serde_json::from_str(&body_string(landing).await).unwrap();
    assert_ne!(landing["session"]["id"], run_id.as_str());
    assert_eq!(
        run_sessions::session_owner(&state.db, &run_id)
            .await
            .unwrap(),
        Some(run_sessions::SessionOwner::Principal(agent.id)),
        "the run survived every attempt above"
    );
}

/// The first message of an untitled conversation names it through a side
/// call on the conversation's model: reasoning off, a short answer, and the
/// `<think>` block a reasoning parser leaks dropped.
#[tokio::test]
async fn the_first_message_titles_the_conversation_through_a_side_call() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(wiremock::matchers::body_partial_json(
            serde_json::json!({ "stream": false }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": {
                "role": "assistant",
                "content": "<think>hm</think>Ceph Tuning Help",
            } }],
        })))
        .mount(&upstream)
        .await;
    mount_streaming_upstream(&upstream, &["ok"], 0).await;
    let (state, cookie) = setup(&upstream.uri()).await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let resp = router(state.clone())
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"how do I tune ceph"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let titled = wait_until(|| async {
        chat::get_session(&state.db, "alice", &session.id)
            .await
            .unwrap()
            .and_then(|s| s.title)
            .as_deref()
            == Some("Ceph Tuning Help")
    })
    .await;
    assert!(titled, "the side call's answer becomes the title");
    let title_call: serde_json::Value = upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).unwrap())
        .find(|body| body["stream"] == false)
        .expect("a title call");
    assert_eq!(title_call["max_tokens"], 256);
    assert_eq!(title_call["chat_template_kwargs"]["enable_thinking"], false);
    assert_eq!(
        title_call["messages"][1]["content"],
        "how do I tune ceph\n\n/no_think"
    );
}

/// Attachment downloads answer by meaning: the bytes when the object store
/// has them, 404 when it does not, 502 when the store fails, 503 when no
/// store is configured — every refusal in the shared error envelope.
#[tokio::test]
async fn attachment_download_statuses_follow_what_the_object_store_answered() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let s3 = MockServer::start().await;
    let object = |name: &str| {
        format!(
            "/{}/{}/turn-a/{name}",
            common::TEST_S3_BUCKET,
            common::TEST_S3_PREFIX
        )
    };
    Mock::given(method("GET"))
        .and(path(object("there.txt")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/plain")
                .set_body_string("hello"),
        )
        .mount(&s3)
        .await;
    Mock::given(method("GET"))
        .and(path(object("gone.txt")))
        .respond_with(
            ResponseTemplate::new(404).set_body_string("<Error><Code>NoSuchKey</Code></Error>"),
        )
        .mount(&s3)
        .await;
    Mock::given(method("GET"))
        .and(path(object("unlisted.txt")))
        .respond_with(
            ResponseTemplate::new(403).set_body_string("<Error><Code>AccessDenied</Code></Error>"),
        )
        .mount(&s3)
        .await;
    Mock::given(method("GET"))
        .and(path(object("broken.txt")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&s3)
        .await;

    let state = common::state_with_s3(&s3.uri()).await;
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    common::seed_turn(&state, "alice", "turn-a").await;
    let app = router(Arc::new(state));
    let fetch = |name: &str| {
        Request::builder()
            .method(Method::GET)
            .uri(format!("/api/v0/chat/attachment/turn-a/{name}"))
            .header(header::COOKIE, format!("id={cookie}"))
            .body(Body::empty())
            .unwrap()
    };

    let ok = app.serve(fetch("there.txt")).await.unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    assert_eq!(&common::read_body(ok).await[..], b"hello");

    for (name, status, code) in [
        ("gone.txt", StatusCode::NOT_FOUND, "not_found"),
        ("unlisted.txt", StatusCode::NOT_FOUND, "not_found"),
        (
            "broken.txt",
            StatusCode::BAD_GATEWAY,
            "attachment_storage_failed",
        ),
    ] {
        let resp = app.serve(fetch(name)).await.unwrap();
        assert_eq!(resp.status(), status, "{name}");
        let refused: serde_json::Value =
            serde_json::from_slice(&common::read_body(resp).await).unwrap();
        assert_eq!(refused["error"]["code"], code, "{name}: {refused}");
    }

    let bare = common::state_with_chat_pool("http://unused.invalid").await;
    let cookie = common::seed_session(&bare, "alice", "alice@example.com").await;
    common::seed_turn(&bare, "alice", "turn-a").await;
    let resp = router(Arc::new(bare))
        .serve(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v0/chat/attachment/turn-a/there.txt")
                .header(header::COOKIE, format!("id={cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let refused: serde_json::Value =
        serde_json::from_slice(&common::read_body(resp).await).unwrap();
    assert_eq!(refused["error"]["code"], "attachments_not_configured");
}

/// A message over budget is refused with how long until the breached window
/// moves on, as a `/v1` call is.
#[tokio::test]
async fn an_over_budget_message_says_when_to_retry() {
    use aiplane_core::server::db::limits::{self, Dimension, SubjectType, Window};

    let state = Arc::new(
        common::state_with_pool_enforcing("http://unused.invalid", PoolKind::Chat, "model-a", true)
            .await,
    );
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    limits::upsert(
        &state.db,
        SubjectType::Global,
        "",
        None,
        Dimension::Requests,
        Window::Hour,
        0.0,
    )
    .await
    .unwrap();
    let session = chat::create_session(&state.db, "alice").await.unwrap();

    let resp = router(state.clone())
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"one"}"#.into()),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after: u64 = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .expect("a limit refusal says when to retry");
    assert!(retry_after > 0);
    assert!(body_string(resp).await.contains("rate_limited"));
}

#[tokio::test]
async fn delegated_child_history_is_private_and_has_no_independent_mutations() {
    let (state, cookie) = setup("http://unused.invalid").await;
    let root = chat::create_session(&state.db, "alice").await.unwrap();
    let child = chat::create_session(&state.db, "alice").await.unwrap();
    chat::create_turn_pair_if_idle(
        &state.db,
        &root.id,
        "root-user",
        "root-assistant",
        "Explicit request",
        "model-a",
        true,
    )
    .await
    .unwrap()
    .unwrap();
    chat::create_turn_pair_if_idle(
        &state.db,
        &child.id,
        "child-user",
        "child-assistant",
        "Delegated task",
        "model-a",
        true,
    )
    .await
    .unwrap()
    .unwrap();
    sqlx::query("UPDATE chat_sessions SET parent_turn_id = 'root-assistant' WHERE id = ?")
        .bind(&child.id)
        .execute(&state.db)
        .await
        .unwrap();
    let router = router(state.clone());
    let resp = router
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}", child.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let detail: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(detail["can_write"], false);
    assert_eq!(detail["can_delete"], false);
    assert!(detail["delegation"].is_object());
    assert_eq!(detail["delegation"]["root_session_id"], Value::Null);
    let resp = router
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}", root.id),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let ordinary: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(ordinary["can_write"], true);
    assert_eq!(ordinary["can_delete"], true);
    assert_eq!(ordinary["delegation"], Value::Null);
    let resp = router
        .serve(json_req(
            Method::GET,
            "/api/v0/chat/sessions".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let list: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let listed = list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == child.id)
        .unwrap();
    assert_eq!(listed["can_delete"], false);
    for (method, suffix, body) in [
        (Method::DELETE, "", None),
        (
            Method::POST,
            "/messages",
            Some(r#"{"model":"model-a","message":"Bypass"}"#),
        ),
        (Method::POST, "/cancel", None),
        (Method::POST, "/share", Some(r#"{"shared":true}"#)),
        (Method::POST, "/effort", Some(r#"{"effort":"high"}"#)),
        (Method::POST, "/capabilities", Some(r#"{"tools":[]}"#)),
        (
            Method::POST,
            "/turns/child-assistant/retry",
            Some(r#"{"model":"model-a"}"#),
        ),
        (
            Method::POST,
            "/turns/child-user/edit",
            Some(r#"{"model":"model-a","message":"Overwrite"}"#),
        ),
        (
            Method::POST,
            "/turns/child-assistant/resume",
            Some(r#"{"decision":"allow_once"}"#),
        ),
        (Method::POST, "/steer", Some(r#"{"message":"Bypass"}"#)),
        (Method::POST, "/steer/missing/discard", None),
        (Method::DELETE, "/turns/child-user", None),
        (
            Method::DELETE,
            "/turns/child-user/attachments/missing.txt",
            None,
        ),
        (
            Method::PUT,
            "/documents/missing",
            Some(r#"{"content":"Overwrite"}"#),
        ),
        (Method::POST, "/fork", None),
    ] {
        let resp = router
            .serve(json_req(
                method.clone(),
                format!("/api/v0/chat/sessions/{}{suffix}", child.id),
                &cookie,
                body.map(str::to_owned),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "{method} {suffix}: {}",
            body_string(resp).await
        );
    }
    assert_eq!(
        chat::list_turns(&state.db, &child.id).await.unwrap().len(),
        2
    );
    assert!(
        !chat::get_session(&state.db, "alice", &child.id)
            .await
            .unwrap()
            .unwrap()
            .shared
    );
    let resp = router
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/pin", child.id),
            &cookie,
            Some(r#"{"pinned":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let malformed_upload = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v0/chat/sessions/{}/messages", child.id))
        .header(header::COOKIE, format!("id={cookie}"))
        .header(
            header::CONTENT_TYPE,
            "multipart/form-data; boundary=fixture",
        )
        .body(Body::from("malformed multipart body"))
        .unwrap();
    assert_eq!(
        router.serve(malformed_upload).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    for channel in ["ask", "browser", "location"] {
        let resp = router
            .serve(json_req(
                Method::POST,
                format!("/api/v0/me/{channel}/feedback/child-assistant"),
                &cookie,
                Some("invalid JSON".into()),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "{channel}: {}",
            body_string(resp).await
        );
    }
    let mut location = state.location_feedback.register("child-assistant");
    let resp = router
        .serve(json_req(
            Method::POST,
            "/api/v0/me/location/feedback/child-assistant".into(),
            &cookie,
            Some(r#"{"lat":52.5,"lon":13.4}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(
        db::users::find_location(&state.db, "alice")
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        location.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn delegated_child_history_reports_verified_root_search_and_shared_viewer_rights() {
    use aiplane_agents::db::{
        agent_delegation::{self, ConsentDirection, ConsentEdit, ConsentSaved},
        agent_sessions::{self, NewPersonalChild},
        agents,
        system_principals::NewPrincipal,
    };
    let (state, cookie) = setup("http://unused.invalid").await;
    let bob = common::seed_session(&state, "bob", "bob@example.com").await;
    let mut ids = Vec::new();
    for name in ["sender", "receiver"] {
        let (_, owned_agent) = agents::create_personal_agent(
            &state.db,
            &NewPrincipal {
                name,
                display: name,
                description: "",
            },
            r#"{"main":{}}"#,
            "alice",
            4,
        )
        .await
        .unwrap();
        ids.push(owned_agent.unwrap().principal.id);
    }
    let caller = &ids[0];
    let receiver = &ids[1];
    let ConsentSaved::Saved(first) = agent_delegation::set_consent(
        &state.db,
        ConsentEdit {
            owner_user_id: "alice",
            agent_id: caller,
            peer_id: receiver,
            direction: ConsentDirection::Outbound,
            enabled: true,
            expected_generation: None,
        },
    )
    .await
    .unwrap() else {
        panic!("caller consent failed");
    };
    let ConsentSaved::Saved(edge) = agent_delegation::set_consent(
        &state.db,
        ConsentEdit {
            owner_user_id: "alice",
            agent_id: receiver,
            peer_id: caller,
            direction: ConsentDirection::Inbound,
            enabled: true,
            expected_generation: Some(&first.generation),
        },
    )
    .await
    .unwrap() else {
        panic!("receiver consent failed");
    };
    let root = chat::create_session(&state.db, "alice").await.unwrap();
    assert!(
        agent_sessions::link(&state.db, "alice", caller, &root.id)
            .await
            .unwrap()
    );
    chat::create_assistant_turn_in_progress(&state.db, &root.id, "parent", "model-a")
        .await
        .unwrap();
    chat::insert_running_tool_call(&state.db, "parent", "forward", "forward_request", "{}")
        .await
        .unwrap();
    let child = agent_sessions::open_child(
        &state.db,
        NewPersonalChild {
            owner_user_id: "alice",
            caller_agent_id: caller,
            receiver_agent_id: receiver,
            parent_turn_id: "parent",
            parent_tool_call_id: "forward",
            edge_generation: &edge.generation,
            title: "Delegation fixture",
            message: "Delegation fixture",
            model: "model-a",
        },
    )
    .await
    .unwrap()
    .unwrap();
    let router = router(state.clone());
    let path = format!("/api/v0/chat/sessions/{}", child.session.session_id);
    let resp = router
        .serve(json_req(Method::GET, path.clone(), &cookie, None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let detail: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(detail["delegation"]["root_session_id"], root.id);
    assert_eq!(detail["can_write"], false);
    assert_eq!(
        router
            .serve(json_req(Method::GET, path.clone(), &bob, None))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    for suffix in ["/capabilities", "/documents", "/export.md"] {
        assert_eq!(
            router
                .serve(json_req(
                    Method::GET,
                    format!("{path}{suffix}"),
                    &cookie,
                    None
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    let resp = router
        .serve(json_req(
            Method::GET,
            "/api/v0/chat/sessions?q=Delegation".into(),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let found: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let hit = found["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == child.session.session_id)
        .unwrap();
    assert_eq!(hit["can_delete"], false);
    let ordinary = chat::create_session(&state.db, "alice").await.unwrap();
    assert!(
        chat::set_shared(&state.db, "alice", &ordinary.id, true)
            .await
            .unwrap()
    );
    let resp = router
        .serve(json_req(
            Method::GET,
            format!("/api/v0/chat/sessions/{}", ordinary.id),
            &bob,
            None,
        ))
        .await
        .unwrap();
    let shared: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(shared["can_write"], false);
    assert_eq!(shared["can_delete"], false);
    assert_eq!(shared["delegation"], Value::Null);
}

#[tokio::test]
async fn delegated_child_lifecycle_changes_cancel_the_exact_original_chain() {
    use aiplane_agents::db::{
        agent_delegation::{self, ConsentDirection, ConsentEdit, ConsentSaved},
        agent_sessions::{self, NewPersonalChild},
        agents,
        system_principals::NewPrincipal,
    };
    for action in [
        "revoke",
        "deactivate",
        "delete_agent",
        "delete_root",
        "cancel_root",
    ] {
        let rbac = Arc::new(
            Resolver::build(
                RbacConfig {
                    default_role: Some("admin".into()),
                    mappings: vec![],
                },
                vec![RoleConfig {
                    id: "admin".into(),
                    admin: true,
                    tools: vec![],
                    skills: vec![],
                }],
            )
            .unwrap(),
        );
        let state =
            state_with_chat_access("http://unused.invalid", Arc::new(ToolRegistry::new()), rbac)
                .await;
        aiplane_core::server::db::gateway_groups::upsert_group(&state.db, "admin", "", true, true)
            .await
            .unwrap();
        let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
        let state = Arc::new(state);
        let mut ids = Vec::new();
        for name in ["sender", "receiver"] {
            let (_, owned_agent) = agents::create_personal_agent(
                &state.db,
                &NewPrincipal {
                    name,
                    display: name,
                    description: "",
                },
                r#"{"main":{}}"#,
                "alice",
                4,
            )
            .await
            .unwrap();
            ids.push(owned_agent.unwrap().principal.id);
        }
        let caller = &ids[0];
        let receiver = &ids[1];
        let ConsentSaved::Saved(first) = agent_delegation::set_consent(
            &state.db,
            ConsentEdit {
                owner_user_id: "alice",
                agent_id: caller,
                peer_id: receiver,
                direction: ConsentDirection::Outbound,
                enabled: true,
                expected_generation: None,
            },
        )
        .await
        .unwrap() else {
            panic!("caller consent failed");
        };
        let ConsentSaved::Saved(edge) = agent_delegation::set_consent(
            &state.db,
            ConsentEdit {
                owner_user_id: "alice",
                agent_id: receiver,
                peer_id: caller,
                direction: ConsentDirection::Inbound,
                enabled: true,
                expected_generation: Some(&first.generation),
            },
        )
        .await
        .unwrap() else {
            panic!("receiver consent failed");
        };
        let root = chat::create_session(&state.db, "alice").await.unwrap();
        assert!(
            agent_sessions::link(&state.db, "alice", caller, &root.id)
                .await
                .unwrap()
        );
        chat::create_assistant_turn_in_progress(&state.db, &root.id, "original-parent", "model-a")
            .await
            .unwrap();
        chat::insert_running_tool_call(
            &state.db,
            "original-parent",
            "forward",
            "forward_request",
            "{}",
        )
        .await
        .unwrap();
        let child = agent_sessions::open_child(
            &state.db,
            NewPersonalChild {
                owner_user_id: "alice",
                caller_agent_id: caller,
                receiver_agent_id: receiver,
                parent_turn_id: "original-parent",
                parent_tool_call_id: "forward",
                edge_generation: &edge.generation,
                title: "Delegation",
                message: "Explicit text",
                model: "model-a",
            },
        )
        .await
        .unwrap()
        .unwrap();
        let router = router(state.clone());
        let (method, path, body) = match action {
            "revoke" => {
                let path = format!("/api/v0/agents/{caller}/communication");
                let resp = router.serve(json_req(Method::PUT, path.clone(), &cookie, Some(serde_json::json!({"peer_id":receiver,"direction":"outbound","enabled":true,"expected_generation":edge.generation}).to_string()))).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                assert_eq!(
                    chat::get_turn(
                        &state.db,
                        &child.session.session_id,
                        &child.assistant_turn.id
                    )
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                    chat::TurnStatus::InProgress
                );
                (Method::PUT, path, Some(serde_json::json!({"peer_id":receiver,"direction":"outbound","enabled":false,"expected_generation":edge.generation}).to_string()))
            }
            "deactivate" => (
                Method::PUT,
                format!("/api/v0/agents/{receiver}/active"),
                Some(r#"{"active":false}"#.into()),
            ),
            "delete_agent" => (Method::DELETE, format!("/api/v0/agents/{receiver}"), None),
            "delete_root" => (
                Method::DELETE,
                format!("/api/v0/chat/sessions/{}", root.id),
                None,
            ),
            "cancel_root" => {
                let now = jiff::Timestamp::now();
                assert!(
                    chat::suspend_turn(
                        &state.db,
                        &chat::TurnSuspension {
                            turn_id: "original-parent".into(),
                            request_id: "root-decision".into(),
                            kind: chat::SuspensionKind::Approval,
                            message: None,
                            tool_call: chat::PendingCall {
                                execution_facts: None,
                                id: "forward".into(),
                                name: "forward_request".into(),
                                arguments: "{}".into(),
                                actions: None,
                                rememberable: false,
                            },
                            tail: vec![],
                            budget_used: Default::default(),
                            child_turn: Some(child.assistant_turn.id.clone()),
                            on_timeout: chat::TimeoutFallback::Deny,
                            expires_at: now,
                            created_at: now,
                            run_context: None,
                            bundled_calls: Vec::new(),
                        }
                    )
                    .await
                    .unwrap()
                );
                (
                    Method::POST,
                    format!("/api/v0/chat/sessions/{}/cancel", root.id),
                    None,
                )
            }
            _ => unreachable!(),
        };
        if matches!(action, "revoke" | "deactivate" | "delete_agent") {
            sqlx::query("UPDATE chat_turns SET status = 'completed' WHERE id = 'original-parent'")
                .execute(&state.db)
                .await
                .unwrap();
            chat::create_assistant_turn_in_progress(
                &state.db,
                &root.id,
                "unrelated-new-turn",
                "model-a",
            )
            .await
            .unwrap();
        }
        let resp = router
            .serve(json_req(method, path, &cookie, body))
            .await
            .unwrap();
        assert!(
            resp.status().is_success(),
            "{action}: {}",
            body_string(resp).await
        );
        let child_turn = chat::get_turn(
            &state.db,
            &child.session.session_id,
            &child.assistant_turn.id,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(child_turn.status, chat::TurnStatus::Cancelled, "{action}");
        if matches!(action, "revoke" | "deactivate" | "delete_agent") {
            assert_eq!(
                chat::get_turn(&state.db, &root.id, "unrelated-new-turn")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                chat::TurnStatus::InProgress,
                "{action}"
            );
        }
    }
}
async fn assert_personal_forward_capability(
    owned_agent_spec: Option<&str>,
    active: bool,
    granted: bool,
    expected: bool,
) {
    use aiplane_agents::db::{agent_sessions, agents, system_principals::NewPrincipal};
    let tools = Arc::new(
        ToolRegistry::new()
            .with(CurrentTimestamp)
            .with(aiplane_runtime::agents::router::ForwardRequest::personal()),
    );
    let mut grants = vec!["get_current_timestamp".to_owned()];
    if granted {
        grants.push("forward_request".to_owned());
    }
    let rbac = Arc::new(
        Resolver::build(
            RbacConfig {
                default_role: Some("member".into()),
                mappings: Vec::new(),
            },
            vec![RoleConfig {
                id: "member".into(),
                admin: false,
                tools: grants,
                skills: Vec::new(),
            }],
        )
        .unwrap(),
    );
    let state = state_with_chat_access("http://unused.invalid", tools, rbac).await;
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    if let Some(spec) = owned_agent_spec {
        let (_, owned_agent) = agents::create_personal_agent(
            &state.db,
            &NewPrincipal {
                name: "capability-agent",
                display: "Capability agent",
                description: "",
            },
            spec,
            "alice",
            4,
        )
        .await
        .unwrap();
        let owned_agent = owned_agent.unwrap();
        assert!(
            agent_sessions::link(&state.db, "alice", &owned_agent.principal.id, &session.id)
                .await
                .unwrap()
        );
        if !active {
            assert!(
                agents::set_personal_agent_active(
                    &state.db,
                    &owned_agent.principal.id,
                    "alice",
                    false,
                    4
                )
                .await
                .unwrap()
            );
        }
    }
    let state = Arc::new(state);
    let app = router(state.clone());
    let uri = format!("/api/v0/chat/sessions/{}/capabilities", session.id);
    let response = app
        .serve(json_req(Method::GET, uri.clone(), &cookie, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&body_string(response).await).unwrap();
    let entries = body["tools"].as_array().unwrap();
    assert_eq!(
        entries.iter().any(|tool| tool["key"] == "forward_request"),
        expected
    );
    let timestamp = entries
        .iter()
        .find(|tool| tool["key"] == "get_current_timestamp")
        .unwrap();
    assert_eq!(timestamp["state"], "auto");
    let response = app
        .serve(json_req(
            Method::POST,
            uri.clone(),
            &cookie,
            Some(r#"{"kind":"tool","key":"forward_request","state":"on"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        if expected {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        }
    );
    let overlays =
        aiplane_core::server::db::chat_session_tools::states_for_session(&state.db, &session.id)
            .await
            .unwrap();
    assert_eq!(overlays.get("forward_request"), expected.then_some(&true));
    let response = app
        .serve(json_req(
            Method::POST,
            uri,
            &cookie,
            Some(r#"{"kind":"tool","key":"get_current_timestamp","state":"off"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        aiplane_core::server::db::chat_session_tools::states_for_session(&state.db, &session.id)
            .await
            .unwrap()
            .get("get_current_timestamp"),
        Some(&false)
    );
}

#[tokio::test]
async fn ordinary_chat_capabilities_exclude_personal_forward_requests() {
    assert_personal_forward_capability(None, true, true, false).await;
}

#[tokio::test]
async fn selected_active_agent_chat_capabilities_allow_personal_forward_requests() {
    assert_personal_forward_capability(
        Some(r#"{"main":{"tools":["forward_request"]}}"#),
        true,
        true,
        true,
    )
    .await;
}

#[tokio::test]
async fn unselected_or_inactive_agent_chat_capabilities_exclude_personal_forward_requests() {
    assert_personal_forward_capability(Some(r#"{"main":{"tools":[]}}"#), true, true, false).await;
    assert_personal_forward_capability(
        Some(r#"{"main":{"tools":["forward_request"]}}"#),
        false,
        true,
        false,
    )
    .await;
}

#[tokio::test]
async fn agent_chat_capabilities_do_not_expand_personal_forward_request_grants() {
    assert_personal_forward_capability(
        Some(r#"{"main":{"tools":["forward_request"]}}"#),
        true,
        false,
        false,
    )
    .await;
}

/// Narrates before each of two tool rounds, then answers. The last round's text
/// arrives in several deltas, so a break inside a round would show too.
struct NarratesItsToolRounds;

impl wiremock::Respond for NarratesItsToolRounds {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        if body["stream"] != true {
            return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "Title"}}]
            }));
        }
        let results = body["messages"]
            .as_array()
            .map_or(0, |m| m.iter().filter(|m| m["role"] == "tool").count());
        let call = |n: usize| {
            serde_json::json!({"tool_calls": [{"index": 0, "id": format!("call-{n}"),
                "type": "function", "function": {"name": "get_current_timestamp",
                "arguments": serde_json::json!({"round": n}).to_string()}}]})
        };
        let deltas = match results {
            0 => vec![serde_json::json!({"content": "I'll trace it."}), call(0)],
            1 => vec![serde_json::json!({"content": "I'm checking it."}), call(1)],
            _ => ["Found", " it.", " Done."]
                .map(|t| serde_json::json!({"content": t}))
                .to_vec(),
        };
        let mut sse = String::new();
        for delta in deltas {
            let frame = serde_json::json!({"choices": [{"index": 0, "delta": delta}]});
            sse.push_str(&format!("data: {frame}\n\n"));
        }
        sse.push_str("data: [DONE]\n\n");
        ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
    }
}

/// The transcript shows a turn's tool calls apart from its text, so what the
/// model wrote on either side of a call must be separate paragraphs.
#[tokio::test]
async fn text_from_separate_tool_rounds_is_separate_paragraphs() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(NarratesItsToolRounds)
        .mount(&upstream)
        .await;
    let (state, cookie) = setup_granting_only_the_timestamp(&upstream.uri()).await;
    let session = chat::create_session(&state.db, "alice").await.unwrap();
    let resp = router(state.clone())
        .serve(json_req(
            Method::POST,
            format!("/api/v0/chat/sessions/{}/messages", session.id),
            &cookie,
            Some(r#"{"model":"model-a","message":"trace it"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    wait_for_idle(&state, "alice").await;

    let turns = chat::list_turns(&state.db, &session.id).await.unwrap();
    assert_eq!(
        turns.last().unwrap().turn.content.as_deref(),
        Some("I'll trace it.\n\nI'm checking it.\n\nFound it. Done.")
    );

    // The model reads its own narration back beside each call, so it does not
    // announce the same step again.
    let last = upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).unwrap())
        .rfind(|b| b["stream"] == true)
        .unwrap();
    let said: Vec<_> = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .map(|m| (m["content"].clone(), m["tool_calls"][0]["id"].clone()))
        .collect();
    assert_eq!(
        said,
        [
            ("I'll trace it.".into(), "call-0".into()),
            ("I'm checking it.".into(), "call-1".into()),
        ]
    );
}
