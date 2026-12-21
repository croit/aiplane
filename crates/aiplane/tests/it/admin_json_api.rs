// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! `/api/v0/admin/*` — the admin JSON API for the SPA (`docs/ui.md` → "The JSON API
//! and its contract").
//! The gating contract (401 anonymous, 403 non-admin, full data for admin)
//! plus one write round-trip per surface family: groups (RBAC reload),
//! limits, settings (hot reload), model defaults (shared validation), and
//! the topology (upsert → live → stream).

use crate::common;

use aiplane::rama_server::router::router;
use common::Service as _;
use rama::http::body::util::BodyExt;
use rama::http::{Body, Method, Request, StatusCode, header};
use wiremock::matchers::{header as header_matches, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn setup() -> (std::sync::Arc<aiplane::rama_server::RamaState>, String) {
    let state = common::state_with_admin_rbac("http://unused.invalid").await;
    setup_state(state).await
}

async fn setup_state(
    state: aiplane::rama_server::RamaState,
) -> (std::sync::Arc<aiplane::rama_server::RamaState>, String) {
    let cookie = common::seed_session(&state, "boss", "boss@example.com").await;
    aiplane_core::server::db::users::upsert(
        &state.db,
        &aiplane_core::server::db::users::User {
            id: "boss".into(),
            email: "boss@example.com".into(),
            name: None,
            roles: vec!["admin".into()],
            created_at: jiff::Timestamp::now(),
            updated_at: jiff::Timestamp::now(),
            timezone: None,
            speech_voice: None,
        },
    )
    .await
    .unwrap();
    // The RBAC resolver is built from static config in this harness, but the
    // groups-save path reloads it from the DB — seed the admin group there
    // too so a save doesn't strip the caller's admin role mid-test.
    aiplane_core::server::db::gateway_groups::upsert_group(&state.db, "admin", "", true, false)
        .await
        .unwrap();
    aiplane_core::server::db::gateway_groups::set_mappings_for_group(
        &state.db,
        "admin",
        &["admin".to_string()],
    )
    .await
    .unwrap();
    (std::sync::Arc::new(state), cookie)
}

fn req(method: Method, uri: &str, cookie: &str, body: Option<String>) -> Request {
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

async fn body(resp: rama::http::Response) -> String {
    String::from_utf8_lossy(&resp.into_body().collect().await.unwrap().to_bytes()).to_string()
}

/// Every admin route answers 401 anonymous / 403 non-admin with the JSON
/// envelope — never an HTML redirect or page.
#[tokio::test]
async fn admin_routes_gate_with_json_envelopes() {
    let (state, admin_cookie) = setup().await;
    let plain = common::seed_session(&state, "pleb", "pleb@example.com").await;
    let app = common::app((*state).clone());

    for (method, uri) in [
        (Method::GET, "/api/v0/admin/groups"),
        (Method::PUT, "/api/v0/admin/groups"),
        (Method::GET, "/api/v0/admin/users"),
        (Method::GET, "/api/v0/admin/models"),
        (Method::PUT, "/api/v0/admin/models"),
        (Method::GET, "/api/v0/admin/automatic-routes"),
        (Method::PUT, "/api/v0/admin/automatic-routes"),
        (Method::PUT, "/api/v0/admin/model-defaults"),
        (Method::PUT, "/api/v0/admin/search-settings"),
        (Method::GET, "/api/v0/admin/skills/example/archive"),
        (Method::GET, "/api/v0/admin/connectors/example/audit"),
        (Method::GET, "/api/v0/comfyui/catalog"),
        (Method::POST, "/api/v0/comfyui/reload"),
        (Method::GET, "/api/v0/comfyui/health"),
        (Method::GET, "/api/v0/admin/limits"),
        (Method::POST, "/api/v0/admin/limits"),
        (Method::GET, "/api/v0/admin/settings"),
        (Method::POST, "/api/v0/admin/settings"),
        (Method::GET, "/api/v0/admin/tokens"),
        (Method::PUT, "/api/v0/admin/tokens/example/priority"),
        (Method::POST, "/api/v0/admin/tokens/example/revoke"),
        (Method::GET, "/api/v0/admin/upstreams"),
        (Method::PUT, "/api/v0/admin/backends"),
        (Method::POST, "/api/v0/admin/backends/test"),
        (Method::PUT, "/api/v0/admin/pools"),
        (Method::POST, "/api/v0/admin/upstreams/openrouter/kind"),
    ] {
        let anon = app
            .serve(req(method.clone(), uri, "bogus", None))
            .await
            .unwrap();
        assert_eq!(anon.status(), StatusCode::UNAUTHORIZED, "{} {uri}", method);
        let pleb = app
            .serve(req(method.clone(), uri, &plain, Some("{}".into())))
            .await
            .unwrap();
        assert_eq!(pleb.status(), StatusCode::FORBIDDEN, "{} {uri}", method);
    }
    let _ = admin_cookie;
}

#[tokio::test]
async fn automatic_routes_round_trip_through_the_admin_api() {
    let (state, cookie) = setup().await;
    assert!(!state.automatic_router.is_route("default").await.unwrap());
    let app = common::app((*state).clone());
    let value = serde_json::json!({
        "alias": "default",
        "selector_model": "jev-model",
        "objective": "balanced",
        "instructions": "Prefer expert for difficult coding tasks.",
        "minimum_confidence": 0.7,
        "selector_timeout_ms": 1000,
        "fallback_target": "fast-model",
        "session_affinity": true,
        "session_ttl_seconds": 3600,
        "rollout": "shadow",
        "candidates": [
            {"key": "fast", "target": "fast-model", "description": "Fast model"},
            {"key": "expert", "target": "expert-model", "description": "Expert model"}
        ]
    });
    let saved = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/automatic-routes",
            &cookie,
            Some(value.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK, "{}", body(saved).await);
    assert!(state.automatic_router.is_route("default").await.unwrap());

    let listed = app
        .serve(req(
            Method::GET,
            "/api/v0/admin/automatic-routes",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    assert_eq!(listed["routes"][0]["alias"], "default");
    assert_eq!(listed["routes"][0]["version"], 1);
    assert!(listed["candidate_models"].is_array());

    let deleted = app
        .serve(req(
            Method::DELETE,
            "/api/v0/admin/automatic-routes/default",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    assert!(!state.automatic_router.is_route("default").await.unwrap());
}

#[tokio::test]
async fn comfyui_catalog_preserves_operator_workflows_and_recent_jobs() {
    let state = common::state_with_admin_rbac_and_comfyui("http://unused.invalid").await;
    let handle = state.comfyui().unwrap();
    let workflow_dir = handle.store.dir().join("browser_fixture");
    std::fs::create_dir_all(&workflow_dir).unwrap();
    std::fs::write(
        workflow_dir.join("manifest.toml"),
        r#"id = "browser_fixture"
title = "Browser fixture"
description = "Produces a browser-test image."
output_kind = "image"
output_node_id = "9"
output_filename_prefix = "browser-fixture"

[[params]]
key = "prompt"
node_id = "6"
input_key = "text"
required = true
description = "What to draw."

[params.schema]
type = "string"
"#,
    )
    .unwrap();
    std::fs::write(
        workflow_dir.join("workflow.json"),
        r#"{"6":{"inputs":{"text":"{{prompt}}"}},"9":{"inputs":{}}}"#,
    )
    .unwrap();
    assert_eq!(handle.store.reload().total, 1);

    let job_id = aiplane_features::server::comfyui::jobs::create(
        &state.db,
        "prompt-1",
        "session-1",
        "turn-1",
        "boss",
        "browser_fixture",
        "image",
        "9",
        "browser-fixture",
    )
    .await
    .unwrap();
    aiplane_features::server::comfyui::jobs::complete(
        &state.db,
        job_id,
        "browser-fixture-1.png",
        "image/png",
    )
    .await
    .unwrap();

    let (state, cookie) = setup_state(state).await;
    let response = router(state)
        .serve(req(Method::GET, "/api/v0/comfyui/catalog", &cookie, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response: serde_json::Value = serde_json::from_str(&body(response).await).unwrap();
    assert_eq!(response["timeout_secs"], 5);
    assert_eq!(response["queue_poll_interval_ms"], 10);
    assert_eq!(response["max_concurrent_jobs"], 1);
    assert_eq!(
        response["workflows"][0]["tool_id"],
        "comfyui_browser_fixture"
    );
    assert_eq!(response["workflows"][0]["output_node_id"], "9");
    assert_eq!(
        response["workflows"][0]["filename_prefix"],
        "browser-fixture"
    );
    assert_eq!(response["workflows"][0]["params"][0]["key"], "prompt");
    assert_eq!(response["jobs"][0]["status"], "completed");
    assert_eq!(
        response["jobs"][0]["output_filename"],
        "browser-fixture-1.png"
    );
}

#[tokio::test]
async fn comfyui_health_reports_an_unreachable_worker_as_a_200_verdict() {
    // The operator page asks this endpoint "is the worker up?". A down
    // worker must answer that question, not fail the request — otherwise the
    // page can only show a generic error and the admin is back to grepping
    // logs, which is the thing the probe exists to replace.
    // The helper points the ComfyUI client at `http://unused.invalid` —
    // a reserved TLD that can never resolve (RFC 6761), so the probe fails
    // to connect without the test depending on the network.
    let state = common::state_with_admin_rbac_and_comfyui("http://unused.invalid").await;
    let (state, cookie) = setup_state(state).await;
    let response = router(state)
        .serve(req(Method::GET, "/api/v0/comfyui/health", &cookie, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response: serde_json::Value = serde_json::from_str(&body(response).await).unwrap();
    assert_eq!(response["reachable"], false);
    assert_eq!(response["base_url"], "http://unused.invalid");
    assert!(response["error"].is_string());
    assert!(response["worker"].is_null());
}

#[tokio::test]
async fn users_roster_includes_resolved_roles_impersonation_state_and_audit() {
    use aiplane_core::server::db::{audit, users};

    let (state, cookie) = setup().await;
    let now = jiff::Timestamp::now();
    users::upsert(
        &state.db,
        &users::User {
            id: "member".into(),
            email: "member@example.com".into(),
            name: Some("Member User".into()),
            roles: vec!["engineering".into()],
            created_at: now,
            updated_at: now,
            timezone: None,
            speech_voice: None,
        },
    )
    .await
    .unwrap();
    audit::record(
        &state.db,
        "boss",
        "boss@example.com",
        "member",
        "member@example.com",
        audit::Action::Start,
    )
    .await
    .unwrap();

    let response = common::app((*state).clone())
        .serve(req(Method::GET, "/api/v0/admin/users", &cookie, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: serde_json::Value = serde_json::from_str(&body(response).await).unwrap();
    assert_eq!(value["allow_impersonation"], true);
    assert_eq!(value["current_user_id"], "boss");
    let boss = value["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|user| user["id"] == "boss")
        .unwrap();
    assert_eq!(boss["oidc_groups"], serde_json::json!(["admin"]));
    assert_eq!(boss["gateway_roles"], serde_json::json!(["admin"]));
    assert_eq!(value["audit"][0]["action"], "start");
    assert_eq!(value["audit"][0]["actor_email"], "boss@example.com");
    assert_eq!(value["audit"][0]["target_email"], "member@example.com");
}

#[tokio::test]
async fn admin_tokens_include_dates_and_preserve_the_independent_operator_allowlist() {
    use aiplane_core::server::db::tokens;

    let (state, cookie) = setup().await;
    let now = jiff::Timestamp::now();
    tokens::insert(
        &state.db,
        &tokens::Token {
            priority: None,
            id: "token-one".into(),
            user_id: "boss".into(),
            name: "Build agent".into(),
            hash: "irrelevant-hash".into(),
            created_at: now,
            last_used_at: None,
            expires_at: now + jiff::Span::new().hours(30 * 24),
            revoked_at: None,
            tools_enabled: false,
        },
    )
    .await
    .unwrap();
    let app = common::app((*state).clone());
    for priority in [Some("high"), Some("low"), None] {
        let response = app
            .serve(req(
                Method::PUT,
                "/api/v0/admin/tokens/token-one/priority",
                &cookie,
                Some(serde_json::json!({"priority": priority}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let saved = tokens::find_by_id(&state.db, "token-one")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.priority.map(|p| p.as_str()), priority);
    }
    let response = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/tokens/token-one/priority",
            &cookie,
            Some(serde_json::json!({"priority": "urgent"}).to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = app
        .serve(req(Method::GET, "/api/v0/admin/tokens", &cookie, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(&body(response).await).unwrap();
    assert_eq!(listed["timezone"], "UTC");
    assert!(listed["tokens"][0]["last_used_at"].is_null());
    assert_eq!(listed["tokens"][0]["admin_models"], serde_json::Value::Null);

    let response = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/tokens/token-one/models",
            &cookie,
            Some(serde_json::json!({ "restrict": true, "models": ["model-a"] }).to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let response = app
        .serve(req(Method::GET, "/api/v0/admin/tokens", &cookie, None))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(response).await).unwrap();
    assert_eq!(
        listed["tokens"][0]["admin_models"],
        serde_json::json!(["model-a"])
    );
}

#[tokio::test]
async fn admin_revoke_stops_a_foreign_token() {
    use aiplane_core::server::db::tokens;

    let (state, cookie) = setup().await;
    let pleb = common::seed_session(&state, "pleb", "pleb@example.com").await;
    let now = jiff::Timestamp::now();
    tokens::insert(
        &state.db,
        &tokens::Token {
            priority: None,
            id: "pleb-token".into(),
            user_id: "pleb".into(),
            name: "Pleb key".into(),
            hash: "pleb-hash".into(),
            created_at: now,
            last_used_at: None,
            expires_at: now + jiff::Span::new().hours(30 * 24),
            revoked_at: None,
            tools_enabled: false,
        },
    )
    .await
    .unwrap();
    let app = common::app((*state).clone());

    // The owner of the token is not the admin: revoke needs the admin gate.
    let forbidden = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/tokens/pleb-token/revoke",
            &pleb,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    assert!(
        tokens::find_by_id(&state.db, "pleb-token")
            .await
            .unwrap()
            .unwrap()
            .revoked_at
            .is_none()
    );

    let revoked = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/tokens/pleb-token/revoke",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(revoked.status(), StatusCode::OK);
    assert!(
        tokens::find_by_id(&state.db, "pleb-token")
            .await
            .unwrap()
            .unwrap()
            .revoked_at
            .is_some()
    );

    // Revoking a token that is already revoked is a conflict, not a silent success.
    let again = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/tokens/pleb-token/revoke",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::CONFLICT);

    let missing = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/tokens/no-such-token/revoke",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn backend_save_creates_new_pools_and_joins_them_all() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());

    // An existing pool to join, plus two new pools created by the same save.
    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/pools",
            &cookie,
            Some(r#"{"name":"chat-a","kind":"chat"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .serve(
            req(
                Method::PUT,
                "/api/v0/admin/backends",
                &cookie,
                Some(
                    r#"{
                        "name":"openrouter","provider":"openrouter","base_url":"https://openrouter.ai/api/v1",
                        "pools":["chat-a"],
                        "new_pools":[{"name":"openrouter-stt","kind":"transcription"},{"name":"openrouter-tts","kind":"speech"}]
                    }"#
                    .into(),
                ),
            ),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let listed: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/admin/upstreams", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    let pools = listed["pools"].as_array().unwrap();
    for name in ["chat-a", "openrouter-stt", "openrouter-tts"] {
        let pool = pools
            .iter()
            .find(|p| p["name"] == name)
            .unwrap_or_else(|| panic!("pool {name} missing"));
        assert!(
            pool["backends"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m == "openrouter"),
            "backend not a member of {name}"
        );
    }
    let stt = pools
        .iter()
        .find(|p| p["name"] == "openrouter-stt")
        .unwrap();
    assert_eq!(stt["kind"], "transcription");
    assert_eq!(stt["strategy"], "least_inflight");

    // A new pool that collides with an existing name is a conflict.
    let resp = app
        .serve(
            req(
                Method::PUT,
                "/api/v0/admin/backends",
                &cookie,
                Some(
                    r#"{"name":"openrouter","base_url":"https://openrouter.ai/api/v1","overwrite":true,"new_pools":[{"name":"chat-a","kind":"chat"}]}"#
                        .into(),
                ),
            ),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // An unknown kind is rejected before anything is written.
    let resp = app
        .serve(
            req(
                Method::PUT,
                "/api/v0/admin/backends",
                &cookie,
                Some(
                    r#"{"name":"openrouter","base_url":"https://openrouter.ai/api/v1","overwrite":true,"new_pools":[{"name":"openrouter-x","kind":"no-such-kind"}]}"#
                        .into(),
                ),
            ),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let listed: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/admin/upstreams", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    assert!(
        listed["pools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["name"] != "openrouter-x")
    );
}

#[tokio::test]
async fn openrouter_kind_toggles_the_pool_round_trip() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());

    // An OpenRouter account without any pools.
    let resp = app
        .serve(
            req(
                Method::PUT,
                "/api/v0/admin/backends",
                &cookie,
                Some(
                    r#"{"name":"openrouter","provider":"openrouter","base_url":"https://openrouter.ai/api/v1"}"#
                        .into(),
                ),
            ),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Enabling a kind creates the default-named pool and joins it.
    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/upstreams/openrouter/kind",
            &cookie,
            Some(r#"{"backend":"openrouter","kind":"chat","enabled":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/admin/upstreams", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    let chat = listed["pools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "openrouter-chat")
        .expect("openrouter-chat pool missing");
    assert_eq!(chat["kind"], "chat");
    assert_eq!(chat["backends"], serde_json::json!(["openrouter"]));

    // Enabling again is a no-op, not a duplicate.
    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/upstreams/openrouter/kind",
            &cookie,
            Some(r#"{"backend":"openrouter","kind":"chat","enabled":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/admin/upstreams", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    assert_eq!(
        listed["pools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["name"] == "openrouter-chat")
            .count(),
        1
    );

    // Disabling the kind removes the auto-created pool again.
    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/upstreams/openrouter/kind",
            &cookie,
            Some(r#"{"backend":"openrouter","kind":"chat","enabled":false}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/admin/upstreams", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    assert!(
        listed["pools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["name"] != "openrouter-chat")
    );

    // An unknown kind is refused.
    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/upstreams/openrouter/kind",
            &cookie,
            Some(r#"{"backend":"openrouter","kind":"no-such-kind","enabled":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // A non-OpenRouter backend is refused.
    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/pools",
            &cookie,
            Some(r#"{"name":"plain-chat","kind":"chat"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/backends",
            &cookie,
            Some(
                r#"{"name":"plain","base_url":"http://plain.invalid","pools":["plain-chat"]}"#
                    .into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/upstreams/openrouter/kind",
            &cookie,
            Some(r#"{"backend":"plain","kind":"chat","enabled":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn backend_connection_test_uses_unsaved_fields_and_discovers_models() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(header_matches("authorization", "Bearer typed-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                {"id": "repo/model-b"},
                {"id": "repo/model-a"},
                {"id": "repo/model-b"}
            ]
        })))
        .mount(&upstream)
        .await;

    let (state, cookie) = setup().await;
    let response = router(state)
        .serve(req(
            Method::POST,
            "/api/v0/admin/backends/test",
            &cookie,
            Some(
                serde_json::json!({
                    "name": "not-saved",
                    "base_url": upstream.uri(),
                    "api_key": "typed-key",
                    "health_path": "/models"
                })
                .to_string(),
            ),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let tested: serde_json::Value = serde_json::from_str(&body(response).await).unwrap();
    assert_eq!(tested["outcome"], "success");
    assert_eq!(tested["code"], "ok");
    assert_eq!(tested["key_source"]["kind"], "typed");
    assert_eq!(
        tested["models"],
        serde_json::json!(["repo/model-a", "repo/model-b"])
    );
}

/// The group form's agent-manager switch: the save body sets it, clears it,
/// and a body that omits it (the grant matrices) leaves it as it was.
#[tokio::test]
async fn groups_save_sets_clears_and_preserves_agent_management() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());
    let save = |extra: &str| {
        Some(format!(
            r#"{{"name":"builders","description":"","is_admin":false,"is_default":false,"oidc_values":[],"tools":[],"skills":[]{extra}}}"#
        ))
    };
    let held = |raw: &str| {
        let listed: serde_json::Value = serde_json::from_str(raw).unwrap();
        listed["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["name"] == "builders")
            .map(|g| g["can_manage_agents"].clone())
            .unwrap()
    };

    for (extra, expected) in [
        (r#","can_manage_agents":true"#, true),
        ("", true),
        (r#","can_manage_agents":false"#, false),
    ] {
        let resp = app
            .serve(req(
                Method::PUT,
                "/api/v0/admin/groups",
                &cookie,
                save(extra),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{}", body(resp).await);
        let raw = body(
            app.serve(req(Method::GET, "/api/v0/admin/groups", &cookie, None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(held(&raw), expected, "after saving with `{extra}`: {raw}");
    }
}

/// Groups round-trip: save → list reflects it → delete → gone.
#[tokio::test]
async fn groups_round_trip() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());

    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/groups",
            &cookie,
            Some(
                r#"{"name":"vpn-users","priority":"high","description":"VPN folk","is_admin":false,"is_default":true,"oidc_values":["vpn","remote"],"tools":["search_web"],"skills":["incident-response"]}"#
                    .into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{}", body(resp).await);

    let resp = app
        .serve(req(Method::GET, "/api/v0/admin/groups", &cookie, None))
        .await
        .unwrap();
    let raw = body(resp).await;
    let listed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => panic!("groups list body is not JSON ({err}): {raw}"),
    };
    let Some(groups) = listed["groups"].as_array() else {
        panic!("groups list did not carry an array: {raw}");
    };
    let group = groups
        .iter()
        .find(|g| g["name"] == "vpn-users")
        .expect("saved group listed");
    assert_eq!(group["priority"], "high");
    assert_eq!(
        state.rbac.request_priority(
            &["vpn".into()],
            aiplane_core::server::priority::Priority::Medium
        ),
        aiplane_core::server::priority::Priority::High
    );
    assert_eq!(group["description"], "VPN folk");
    assert_eq!(group["is_admin"], false);
    assert_eq!(group["is_default"], true);
    assert_eq!(group["oidc_values"], serde_json::json!(["remote", "vpn"]));
    assert_eq!(group["tools"], serde_json::json!(["search_web"]));
    assert_eq!(group["skills"], serde_json::json!(["incident-response"]));

    let resp = app
        .serve(req(
            Method::DELETE,
            "/api/v0/admin/groups/vpn-users",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

/// A pool may only reference groups that exist. Typing a group name that matches
/// nothing used to store fine and then hide the pool from everyone.
#[tokio::test]
async fn pool_save_rejects_a_group_that_does_not_exist() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());

    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/pools",
            &cookie,
            Some(
                r#"{"name":"gated","kind":"chat","strategy":"least_inflight","allowed_groups":["admin","devlopers"],"backends":[],"models":[],"voices":[],"offer_voices":[],"overwrite":true}"#
                    .into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let raw = body(resp).await;
    // The message names the offender: "one of them is wrong" is not actionable
    // when the field holds several.
    assert!(raw.contains("devlopers"), "{raw}");
    assert!(
        !raw.contains("\"admin\""),
        "the existing group is not flagged: {raw}"
    );
}

/// The same save succeeds once the group exists, so the gate is the name and not
/// the presence of a restriction.
#[tokio::test]
async fn pool_save_accepts_a_group_that_exists() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());

    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/pools",
            &cookie,
            Some(
                r#"{"name":"gated","kind":"chat","strategy":"least_inflight","allowed_groups":["admin"],"backends":[],"models":[],"voices":[],"offer_voices":[],"overwrite":true}"#
                    .into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{}", body(resp).await);
}

/// Deleting a group leaves its name behind in every ACL that listed it (dropping
/// it would un-restrict the resource). The editors resend the whole list, so an
/// inherited dangling name must not block an edit to some unrelated field.
#[tokio::test]
async fn pool_save_keeps_a_dangling_group_it_inherited() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());

    aiplane_core::server::db::gateway_groups::upsert_group(
        &state.db,
        "contractors",
        "",
        false,
        false,
    )
    .await
    .unwrap();
    let save = |groups: &str, enforce: &str| {
        format!(
            r#"{{"name":"gated","kind":"chat","strategy":"least_inflight","allowed_groups":{groups},"enforce_limits":{enforce},"backends":[],"models":[],"voices":[],"offer_voices":[],"overwrite":true}}"#
        )
    };
    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/pools",
            &cookie,
            Some(save(r#"["contractors"]"#, "true")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{}", body(resp).await);

    aiplane_core::server::db::gateway_groups::delete_group(&state.db, "contractors")
        .await
        .unwrap();

    // Toggling an unrelated field still works, and the stale name is preserved
    // rather than quietly dropped — dropping it would un-restrict the pool.
    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/pools",
            &cookie,
            Some(save(r#"["contractors"]"#, "false")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{}", body(resp).await);

    // Adding a second bad name on top is still refused.
    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/pools",
            &cookie,
            Some(save(r#"["contractors","typoed"]"#, "false")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let raw = body(resp).await;
    assert!(raw.contains("typoed"), "{raw}");
    assert!(
        !raw.contains("contractors"),
        "the inherited name is not flagged: {raw}"
    );
}

/// The group editor gets the family grants and the cached MCP tools it needs to
/// offer them, not just bare registry ids.
#[tokio::test]
async fn groups_list_carries_families_and_cached_mcp_tools() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());

    aiplane_core::server::db::mcp_catalog::create(
        &state.db,
        aiplane_core::server::db::mcp_catalog::ConnectorInput {
            key: "slack".into(),
            name: "Slack".into(),
            description: None,
            icon: None,
            category: None,
            url: "http://unused.invalid/mcp".into(),
            auth: aiplane_core::server::db::mcp_catalog::AuthKind::None,
            scope: aiplane_core::server::db::mcp_catalog::Scope::Global,
            audit: false,
            use_dcr: false,
            client_id: None,
            client_secret_ct: None,
            client_secret_nonce: None,
            authorize_url: None,
            token_url: None,
            registration_url: None,
            scopes: vec![],
            allowed_groups: Vec::new(),
        },
    )
    .await
    .unwrap();
    aiplane_core::server::db::mcp_catalog::set_enabled(&state.db, "slack", true)
        .await
        .unwrap();
    aiplane_core::server::db::mcp_catalog::replace_tools(
        &state.db,
        "slack",
        &aiplane_core::server::db::mcp_catalog::get(&state.db, "slack")
            .await
            .unwrap()
            .unwrap()
            .dispatch_generation,
        &[aiplane_core::server::db::mcp_catalog::CachedTool {
            tool_id: "mcp__slack__post".into(),
            description: "Post a message".into(),
        }],
    )
    .await
    .unwrap();

    let resp = app
        .serve(req(Method::GET, "/api/v0/admin/groups", &cookie, None))
        .await
        .unwrap();
    let raw = body(resp).await;
    let listed: serde_json::Value = serde_json::from_str(&raw).expect("groups list is JSON");
    let families: Vec<&str> = listed["tool_families"]
        .as_array()
        .expect("families array")
        .iter()
        .map(|f| f["id"].as_str().unwrap_or_default())
        .collect();
    assert!(families.contains(&"mcp__slack"), "{raw}");
    assert_eq!(
        listed["mcp_tools"],
        serde_json::json!([{
            "id": "mcp__slack__post",
            "connector": "slack",
            "description": "Post a message",
            "category": "integrations",
            "order": 9,
        }]),
        "{raw}"
    );
    // The grantable ids ride under `tools`, each with the section the catalog
    // puts it in. This harness registers no tools, so the list is empty here and
    // the category mapping itself is covered by the `mcp_tools` row above and by
    // `category_for`'s own tests — what this pins is the field, which a rename
    // would break for the matrix.
    assert!(listed["tools"].is_array(), "{raw}");
}

/// The pool editor renders its access picker from the payload rather than asking
/// the operator to retype a name that only works spelled exactly.
#[tokio::test]
async fn topology_carries_the_group_vocabulary() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());

    let resp = app
        .serve(req(Method::GET, "/api/v0/admin/upstreams", &cookie, None))
        .await
        .unwrap();
    let raw = body(resp).await;
    let listed: serde_json::Value = serde_json::from_str(&raw).expect("topology is JSON");
    assert_eq!(listed["groups"], serde_json::json!(["admin"]), "{raw}");
}

/// An MCP connector restricted to a group that does not exist would be hidden
/// from everyone rather than reserved for someone, so the save refuses it.
#[tokio::test]
async fn connector_save_rejects_a_group_that_does_not_exist() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());

    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/connectors",
            &cookie,
            Some(r#"{"key":"probe","title":"Probe","base_url":"https://mcp.invalid/mcp","scope":"per_user","auth_type":"static_bearer","client_secret":"tok","scopes":[],"groups":["adminz"],"audit":false}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let raw = body(resp).await;
    assert!(raw.contains("adminz"), "{raw}");

    // Refused means not stored — not stored-then-hidden.
    let listed = app
        .serve(req(Method::GET, "/api/v0/admin/connectors", &cookie, None))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    assert!(
        !listed["connectors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|connector| connector["key"] == "probe"),
        "the rejected connector was stored anyway: {listed}"
    );
}

/// Model overrides: the shared validation rejects a bad price with a 400
/// and accepts a real save.
#[tokio::test]
async fn model_overrides_validate_and_save() {
    let (state, cookie) = setup().await;
    let app = router(state);

    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/models",
            &cookie,
            Some(r#"{"model_name":"m","input_price":"-5"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(
        body(resp).await.contains("price"),
        "message says what was wrong"
    );

    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/models",
            &cookie,
            Some(r#"{"model_name":"m","input_price":"1.5","output_price":"2","cache_read_price":"0.3","pricing_unit":"tokens","context_window":"65536","reasoning_style":"qwen","budget_medium":"1024","cap_vision":"true","fallback_vision":"model-a","defaults_toml":"temperature = 0.4"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let listed = app
        .serve(req(Method::GET, "/api/v0/admin/models", &cookie, None))
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    let offered = listed["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["name"] == "model-a")
        .expect("offered model is represented");
    assert_eq!(offered["kind"], "chat");
    assert_eq!(offered["alias_target"], serde_json::Value::Null);
    assert_eq!(offered["served"], true);
    assert_eq!(
        offered["served_by"],
        serde_json::json!([{"pool": "pool", "backends": ["mock"]}]),
        "the catalog names the pool and backend that carry the model"
    );
    assert_eq!(offered["resolved_reasoning_style"], "none");
    assert_eq!(offered["uses_token_budget"], false);
    assert_eq!(offered["effort_levels"], serde_json::json!([]));
    assert_eq!(listed["all_models"], serde_json::json!(["model-a"]));
    let chat_default = listed["feature_defaults"]
        .as_array()
        .unwrap()
        .iter()
        .find(|default| default["feature"] == "chat")
        .expect("chat default picker is represented");
    assert_eq!(chat_default["available"], serde_json::json!(["model-a"]));
    let configured = listed["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["name"] == "m")
        .expect("configured but unadvertised model remains editable");
    assert_eq!(
        configured["served"], false,
        "nothing advertises `m` any more, so the page files it as inactive"
    );
    assert_eq!(
        configured["served_by"],
        serde_json::json!([]),
        "a model nothing serves has no provenance"
    );
    assert_eq!(configured["resolved_reasoning_style"], "qwen");
    // Nothing serves `m`, so no server would enforce a Qwen budget: the
    // fields are not offered, though the stored value is still reported.
    assert_eq!(configured["uses_token_budget"], false);
    assert_eq!(configured["defaults"]["context_window"], 65536);
    assert_eq!(configured["defaults"]["budget_medium"], 1024);
    assert_eq!(configured["defaults"]["input_price"], 1.5);
    assert_eq!(configured["defaults"]["cache_read_price"], 0.3);
    assert_eq!(configured["defaults"]["capabilities"]["vision"], true);
    assert_eq!(
        configured["defaults"]["capabilities"]["fallback_vision"],
        "model-a"
    );
    assert_eq!(configured["defaults"]["defaults_toml"], "temperature = 0.4");
}

#[tokio::test]
async fn feature_defaults_and_search_settings_round_trip() {
    let (state, cookie) = setup().await;
    let app = router(state);

    let default = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/model-defaults",
            &cookie,
            Some(r#"{"feature":"chat","model":"model-a"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(default.status(), StatusCode::OK);

    let search = app
		.serve(req(
			Method::PUT,
			"/api/v0/admin/search-settings",
			&cookie,
			Some(r#"{"provider":"searxng","searxng_url":"https://search.example.test","brave_api_key":"","clear_brave_key":false}"#.into()),
		))
		.await
		.unwrap();
    assert_eq!(search.status(), StatusCode::OK);

    let listed = app
        .serve(req(Method::GET, "/api/v0/admin/models", &cookie, None))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    let chat = listed["feature_defaults"]
        .as_array()
        .unwrap()
        .iter()
        .find(|default| default["feature"] == "chat")
        .unwrap();
    assert_eq!(chat["model"], "model-a");
    assert_eq!(listed["search"]["provider"], "searxng");
    assert_eq!(
        listed["search"]["searxng_url"],
        "https://search.example.test"
    );

    let tavily = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/search-settings",
            &cookie,
            Some(r#"{"provider":"tavily","searxng_url":"https://search.example.test","tavily_api_key":"tvly-1234567890abcdef-99","tavily_enabled":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(tavily.status(), StatusCode::OK);
    let listed = app
        .serve(req(Method::GET, "/api/v0/admin/models", &cookie, None))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    assert_eq!(listed["search"]["provider"], "tavily");
    assert_eq!(listed["search"]["tavily_key_set"], true);
    assert_eq!(
        listed["search"]["tavily_key_hint"], "tvly…f-99",
        "the hint must let the operator identify the stored key"
    );
    assert_eq!(listed["search"]["tavily_enabled"], true);
    assert_eq!(listed["search"]["tavily_active"], true);
    assert!(!listed.to_string().contains("1234567890abcdef"));

    let cleared = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/search-settings",
            &cookie,
            Some(r#"{"provider":"tavily","searxng_url":"https://search.example.test","clear_tavily_key":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(cleared.status(), StatusCode::OK);
    let listed = app
        .serve(req(Method::GET, "/api/v0/admin/models", &cookie, None))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    assert_eq!(listed["search"]["tavily_key_set"], false);
    assert_eq!(listed["search"]["tavily_active"], false);
}

#[tokio::test]
async fn admin_skills_preserve_detail_download_and_effective_grants() {
    let temp = tempfile::tempdir().unwrap();
    let skill_dir = temp.path().join("release-helper");
    std::fs::create_dir_all(skill_dir.join("references")).unwrap();
    std::fs::write(
		skill_dir.join("SKILL.md"),
		"---\nname: release-helper\ntitle: Release Helper\ndescription: Prepares a release.\n---\n\n# Steps\n\nShip carefully.\n",
	)
	.unwrap();
    std::fs::write(skill_dir.join("references/example.md"), "Example").unwrap();
    let state =
        std::sync::Arc::new(common::state_with_user_skills(temp.path().to_path_buf()).await);
    let cookie = common::seed_session(&state, "boss", "boss@example.com").await;
    aiplane_core::server::db::users::upsert(
        &state.db,
        &aiplane_core::server::db::users::User {
            id: "boss".into(),
            email: "boss@example.com".into(),
            name: None,
            roles: vec!["admin".into()],
            created_at: jiff::Timestamp::now(),
            updated_at: jiff::Timestamp::now(),
            timezone: None,
            speech_voice: None,
        },
    )
    .await
    .unwrap();
    for (name, is_admin) in [("admin", true), ("user", false)] {
        aiplane_core::server::db::gateway_groups::upsert_group(
            &state.db, name, "", is_admin, false,
        )
        .await
        .unwrap();
    }
    aiplane_core::server::db::gateway_groups::set_mappings_for_group(
        &state.db,
        "admin",
        &["admin".to_string()],
    )
    .await
    .unwrap();
    state.rbac.reload(
        aiplane_core::server::db::gateway_groups::load_snapshot(&state.db)
            .await
            .unwrap(),
    );
    aiplane_core::server::db::skill_grants::set_for_skill(&state.db, "*", &["admin".to_string()])
        .await
        .unwrap();
    aiplane_core::server::db::skill_grants::set_for_skill(
        &state.db,
        "release-helper",
        &["user".to_string()],
    )
    .await
    .unwrap();
    state.rbac.set_skill_grant_overlay(
        aiplane_core::server::db::skill_grants::all(&state.db)
            .await
            .unwrap(),
    );
    let app = common::app((*state).clone());

    let listed = app
        .serve(req(Method::GET, "/api/v0/admin/skills", &cookie, None))
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    assert_eq!(listed["configured"], true);
    assert_eq!(listed["directory_accessible"], true);
    assert_eq!(listed["groups"], serde_json::json!(["admin", "user"]));
    let skill = &listed["skills"][0];
    assert_eq!(skill["name"], "release-helper");
    assert_eq!(skill["body"], "# Steps\n\nShip carefully.\n");
    assert_eq!(skill["files"], serde_json::json!(["references/example.md"]));
    assert_eq!(skill["all_skills_groups"], serde_json::json!(["admin"]));
    assert_eq!(skill["granted_groups"], serde_json::json!(["user"]));

    let archive = app
        .serve(req(
            Method::GET,
            "/api/v0/admin/skills/release-helper/archive",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(archive.status(), StatusCode::OK);
    assert_eq!(archive.headers()[header::CONTENT_TYPE], "application/zip");
    assert_eq!(
        archive.headers()[header::CONTENT_DISPOSITION],
        "attachment; filename=\"Release-Helper.skill\""
    );

    let saved = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/skills/grants",
            &cookie,
            Some(
                serde_json::json!({
                    "skill": "release-helper",
                    "roles": ["admin", "user", "missing"]
                })
                .to_string(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    assert_eq!(
        aiplane_core::server::db::skill_grants::roles_for_skill(&state.db, "release-helper")
            .await
            .unwrap(),
        vec!["user".to_string()]
    );
}

/// Limits: upsert then delete, with subject validation.
#[tokio::test]
async fn limits_upsert_and_delete() {
    let (state, cookie) = setup().await;
    let app = router(state);

    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/limits",
            &cookie,
            Some(r#"{"subject_type":"user","subject_id":"boss@example.com","dimension":"requests","window":"day","value":100}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/limits",
            &cookie,
            Some(r#"{"subject_type":"token","subject_id":"nope","dimension":"requests","window":"day","value":1}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let listed = body(
        app.serve(req(Method::GET, "/api/v0/admin/limits", &cookie, None))
            .await
            .unwrap(),
    )
    .await;
    let parsed: serde_json::Value = serde_json::from_str(&listed).unwrap();
    assert!(
        parsed["agents"].is_array(),
        "the limits page offers agents as a subject: {parsed}"
    );
    let rule = parsed["limits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["subject_id"] == "boss")
        .expect("rule listed with the resolved id");
    let id = rule["id"].as_str().unwrap().to_string();
    let updated = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/limits",
            &cookie,
            Some(format!(
                r#"{{"id":"{id}","subject_type":"user","subject_id":"boss","model":"model-a","dimension":"cost","window":"month","value":200}}"#
            )),
        ))
        .await
        .unwrap();
    assert_eq!(updated.status(), StatusCode::OK);
    let listed = body(
        app.serve(req(Method::GET, "/api/v0/admin/limits", &cookie, None))
            .await
            .unwrap(),
    )
    .await;
    let parsed: serde_json::Value = serde_json::from_str(&listed).unwrap();
    let rule = parsed["limits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .expect("updated rule remains at its original id");
    assert_eq!(rule["model"], "model-a");
    assert_eq!(rule["dimension"], "cost");
    assert_eq!(rule["value"], 200.0);
    let resp = app
        .serve(req(
            Method::DELETE,
            &format!("/api/v0/admin/limits/{id}"),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

/// Settings: list exposes the section spec, save stores + hot-reloads,
/// clear drops a value again.
#[tokio::test]
async fn settings_list_save_clear() {
    let (state, cookie) = setup().await;
    let app = router(state);

    let listed: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/admin/settings", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    let section = &listed["sections"][0];
    assert!(section["name"].is_string());
    assert!(section["enabled"].is_boolean() || section["enabled"].is_null());
    assert!(section["fields"][0]["kind"].is_string());
    assert!(section["fields"][0]["span"].is_string());
    assert!(section["fields"][0]["models"].is_array());
    assert!(listed["needs_backend"].is_boolean());

    let name = section["name"].as_str().unwrap().to_string();
    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/settings",
            &cookie,
            Some(format!(r#"{{"section":"{name}","values":{{}}}}"#)),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "empty save is a no-op save");
}

#[tokio::test]
async fn chat_prompt_section_saves_and_reports_its_state() {
    let (state, cookie) = setup().await;
    let app = router(state);

    let listed = || {
        let app = &app;
        let cookie = &cookie;
        async move {
            serde_json::from_str::<serde_json::Value>(
                &body(
                    app.serve(req(Method::GET, "/api/v0/admin/settings", cookie, None))
                        .await
                        .unwrap(),
                )
                .await,
            )
            .unwrap()
        }
    };

    let find_field = |listed: &serde_json::Value, key: &str| {
        listed["sections"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|section| section["fields"].as_array().unwrap())
            .find(|field| field["key"] == key)
            .unwrap()
            .clone()
    };

    let before = listed().await;
    assert_eq!(find_field(&before, "chat.prompt.enabled")["value"], "true");
    assert_eq!(find_field(&before, "chat.prompt.text")["kind"], "textarea");

    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/settings",
            &cookie,
            Some(
                r#"{"section":"chat.prompt","values":{"chat.prompt.enabled":"true","chat.prompt.text":"Answer in plain German."}}"#
                    .into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let after = listed().await;
    let section = after["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|section| section["name"] == "chat.prompt")
        .unwrap();
    assert_eq!(section["enabled"], true);
    assert_eq!(find_field(&after, "chat.prompt.enabled")["value"], "true");
    assert_eq!(
        find_field(&after, "chat.prompt.text")["value"],
        "Answer in plain German."
    );
}

#[tokio::test]
async fn compaction_and_voice_prompt_fields_save_and_clear() {
    let (state, cookie) = setup().await;
    let app = router(state);

    let listed = || {
        let app = &app;
        let cookie = &cookie;
        async move {
            serde_json::from_str::<serde_json::Value>(
                &body(
                    app.serve(req(Method::GET, "/api/v0/admin/settings", cookie, None))
                        .await
                        .unwrap(),
                )
                .await,
            )
            .unwrap()
        }
    };

    let find_field = |listed: &serde_json::Value, key: &str| {
        listed["sections"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|section| section["fields"].as_array().unwrap())
            .find(|field| field["key"] == key)
            .unwrap()
            .clone()
    };

    let before = listed().await;
    assert_eq!(
        find_field(&before, "chat.compaction.summary_prompt")["kind"],
        "textarea"
    );
    assert_eq!(
        find_field(&before, "chat.voice.directive")["kind"],
        "textarea"
    );
    assert!(
        find_field(&before, "chat.compaction.summary_prompt")["value"]
            .as_str()
            .unwrap()
            .is_empty(),
        "empty means the built-in default"
    );
    assert!(
        find_field(&before, "chat.compaction.summary_prompt")["default"]
            .as_str()
            .unwrap()
            .starts_with("You compress the earlier part of a conversation"),
        "the built-in summariser prompt is what the editor shows and resets to"
    );
    assert!(
        find_field(&before, "chat.voice.directive")["default"]
            .as_str()
            .unwrap()
            .starts_with("You are in a live VOICE conversation"),
        "the built-in voice directive is what the editor shows and resets to"
    );
    assert!(
        find_field(&before, "chat.prompt.text")["default"]
            .as_str()
            .unwrap()
            .starts_with("Your name is AIplane"),
        "the built-in chat prompt is what the editor shows and resets to"
    );

    let resp = app
        .serve(
            req(
                Method::POST,
                "/api/v0/admin/settings",
                &cookie,
                Some(
                    r#"{"section":"chat.voice","values":{"chat.voice.directive":"Keep answers to one sentence."}}"#
                        .into(),
                ),
            ),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app
        .serve(
            req(
                Method::POST,
                "/api/v0/admin/settings",
                &cookie,
                Some(
                    r#"{"section":"chat.compaction","values":{"chat.compaction.summary_prompt":"Summarise in one short paragraph."}}"#
                        .into(),
                ),
            ),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let after = listed().await;
    assert_eq!(
        find_field(&after, "chat.voice.directive")["value"],
        "Keep answers to one sentence."
    );
    assert_eq!(
        find_field(&after, "chat.compaction.summary_prompt")["value"],
        "Summarise in one short paragraph."
    );

    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/settings",
            &cookie,
            Some(r#"{"section":"chat.voice","values":{"chat.voice.directive":""}}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cleared = listed().await;
    assert!(
        find_field(&cleared, "chat.voice.directive")["value"]
            .as_str()
            .unwrap()
            .is_empty()
    );
}

/// Topology: save a backend + pool (live now, no apply step), and the live
/// stream answers with status events.
#[tokio::test]
async fn topology_save_is_live_and_streams() {
    let (state, cookie) = setup().await;
    let app = router(state.clone());

    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/backends",
            &cookie,
            Some(
                r#"{"name":"b1","base_url":"http://upstream.invalid","api_key":"sk-test-1234567890-abcd"}"#.into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let saved: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    assert_eq!(saved["name"], serde_json::json!("b1"));

    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/pools",
            &cookie,
            Some(r#"{"name":"p1","kind":"system_one","backends":["b1"],"models":["m"]}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/backends",
            &cookie,
            Some(
                r#"{"name":"b1","base_url":"http://upstream.invalid","pools":[],"overwrite":true}"#
                    .into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "null unassigns a backend");

    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/backends",
            &cookie,
            Some(
                r#"{"name":"b1","base_url":"http://upstream.invalid","pools":["p1"],"overwrite":true}"#
                    .into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "a backend can be reassigned");

    // Duplicate without overwrite → 409 with a resend hint.
    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/backends",
            &cookie,
            Some(r#"{"name":"b1","base_url":"http://other.invalid"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    let listed: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/admin/upstreams", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    assert!(
        listed.get("dirty").is_none(),
        "the topology no longer stages changes"
    );
    assert!(listed.get("pending_changes").is_none());
    assert!(listed["all_models"].is_array());
    assert!(listed["coverage"].is_object());
    assert!(
        listed["backends"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["name"] == "b1"
                && b["has_stored_key"] == serde_json::json!(true)
                && b["api_key_hint"] == serde_json::json!("sk-t…abcd"))
    );
    assert!(
        !listed.to_string().contains("1234567890"),
        "the stored key must never appear in the topology listing"
    );
    assert_eq!(listed["pools"][0]["backends"], serde_json::json!(["b1"]));
    assert_eq!(listed["pools"][0]["kind"], "system_one");
    // Live-now: the pool the operator just saved is running in the registry
    // without any apply step.
    assert!(
        listed["pools"][0]["live_backends"]
            .as_object()
            .is_some_and(|live| live.contains_key("b1")),
        "a saved pool is live in the running registry"
    );
    assert!(
        listed["pool_kinds"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind == "system_one"))
    );

    // Clearing the stored key is explicit: `clear_key` deletes it, and a body
    // carrying both a new key and the flag is refused rather than guessing
    // which one the operator meant.
    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/backends",
            &cookie,
            Some(r#"{"name":"b1","base_url":"http://upstream.invalid","api_key":"sk-new-1234567890-wxyz","clear_key":true,"overwrite":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/backends",
            &cookie,
            Some(r#"{"name":"b1","base_url":"http://upstream.invalid","pools":["p1"],"clear_key":true,"overwrite":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/admin/upstreams", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    let cleared = listed["backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "b1")
        .expect("b1 is still configured");
    assert_eq!(
        cleared["has_stored_key"],
        serde_json::json!(false),
        "clear_key deletes the sealed key"
    );
    assert_eq!(cleared["api_key_hint"], serde_json::Value::Null);

    // There is no apply step any more: the old route is gone. A POST to a
    // path nothing serves errors out (the SPA catch-all only answers GET).
    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/admin/upstreams/reload",
            &cookie,
            None,
        ))
        .await;
    assert!(resp.is_err(), "the apply route must not exist any more");

    // The live stream opens (200 + SSE content type). Its body never ends
    // by design — drop the response, which drops the channel and ends the
    // task; collecting it here would hang the test.
    let resp = app
        .serve(req(
            Method::GET,
            "/api/v0/admin/upstreams/events",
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
    drop(resp);
}

/// Unknown-model fallback: one auto-saving picker per pool kind, live now.
#[tokio::test]
async fn unknown_model_fallback_round_trips_and_clears() {
    let (state, cookie) = setup().await;
    let app = router(state);

    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/upstreams/fallback",
            &cookie,
            Some(r#"{"kind":"chat","model":"model-a"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let listed: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/admin/upstreams", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    assert_eq!(listed["fallbacks"]["chat"], "model-a");
    assert_eq!(
        listed["fallback_kinds"],
        serde_json::json!(["chat", "transcription", "embedding", "image"])
    );

    // An empty model clears the fallback; the kind stays in the picker list.
    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/upstreams/fallback",
            &cookie,
            Some(r#"{"kind":"chat","model":""}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/admin/upstreams", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    assert!(listed["fallbacks"].get("chat").is_none());
}

#[tokio::test]
async fn openrouter_provider_prices_are_read_on_demand() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models/deepseek/deepseek-v4.1/endpoints"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": { "endpoints": [
                {
                    "provider_name": "DeepInfra",
                    "pricing": {
                        "prompt": "0.000000098",
                        "completion": "0.000000294",
                        "input_cache_read": "0.0000000029"
                    },
                    "context_length": 163000,
                    "throughput_last_30m": { "p50": 78.0 },
                    "latency_last_30m": { "p50": 0.75 },
                    "uptime_last_30m": 100.0,
                    "quantization": "fp8"
                }
            ]}
        })))
        .mount(&upstream)
        .await;

    let (state, cookie) = setup().await;
    let app = router(state);

    let resp = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/backends",
            &cookie,
            Some(format!(
                r#"{{"name":"or","provider":"openrouter","base_url":"{}"}}"#,
                upstream.uri()
            )),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .serve(req(
            Method::GET,
            "/api/v0/admin/upstreams/openrouter/endpoints?backend=or&model=deepseek%2Fdeepseek-v4.1",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    let endpoint = &listed["endpoints"][0];
    assert_eq!(endpoint["provider"], "DeepInfra");
    assert!((endpoint["prompt_price"].as_f64().unwrap() - 0.098).abs() < 1e-9);
    assert!((endpoint["completion_price"].as_f64().unwrap() - 0.294).abs() < 1e-9);
    assert!((endpoint["cache_read_price"].as_f64().unwrap() - 0.0029).abs() < 1e-9);
    assert_eq!(endpoint["context_length"], 163000);
    assert_eq!(endpoint["throughput_p50"], 78.0);

    // A malformed id is the caller's mistake, not an upstream failure.
    let resp = app
        .serve(req(
            Method::GET,
            "/api/v0/admin/upstreams/openrouter/endpoints?backend=or&model=..%2F..%2Fetc",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn openrouter_prices_are_visible_without_becoming_manual_overrides() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "test/model", "name": "Test", "pricing": {
                "prompt": "0.000002", "completion": "0.000004"
            }}]
        })))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/models/test/model/endpoints"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": {"endpoints": [
                {"provider_name": "A", "tag": "a", "pricing": {
                    "prompt": "0.000002", "completion": "0.000004", "input_cache_read": "0.000001"
                }},
                {"provider_name": "B", "tag": "b", "pricing": {
                    "prompt": "0.000001", "completion": "0.000005", "input_cache_read": "0.000002"
                }}
            ]}
        })))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "test/model"}]
        })))
        .mount(&upstream)
        .await;
    let (state, cookie) = setup().await;
    let app = router(state);
    for (method, path, payload) in [
        (
            Method::PUT,
            "/api/v0/admin/backends",
            serde_json::json!({
                "name": "or", "provider": "openrouter", "base_url": upstream.uri()
            }),
        ),
        (
            Method::PUT,
            "/api/v0/admin/pools",
            serde_json::json!({"name": "or-chat", "kind": "chat", "backends": ["or"]}),
        ),
        (
            Method::POST,
            "/api/v0/admin/upstreams/openrouter/select",
            serde_json::json!({
                "backend": "or", "pool": "or-chat",
                "models": [{"model": "test/model", "strategy": "cheapest", "price_unit": "token"}]
            }),
        ),
    ] {
        let selection = method == Method::POST;
        let response = app
            .serve(req(method, path, &cookie, Some(payload.to_string())))
            .await
            .unwrap();
        let status = response.status();
        let body = body(response).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if selection {
            let result: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(result["refresh"]["available"], 1, "{body}");
        }
    }

    for (override_value, expected_output) in [(None, 4.0), (Some("0"), 0.0), (Some(""), 4.0)] {
        if let Some(output_price) = override_value {
            let payload =
                serde_json::json!({"model_name": "test/model", "output_price": output_price});
            let response = app
                .serve(req(
                    Method::PUT,
                    "/api/v0/admin/models",
                    &cookie,
                    Some(payload.to_string()),
                ))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{}",
                body(response).await
            );
        }
        let response = app
            .serve(req(Method::GET, "/api/v0/admin/models", &cookie, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let listed: serde_json::Value = serde_json::from_str(&body(response).await).unwrap();
        let model = listed["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["name"] == "test/model")
            .unwrap();
        assert_eq!(
            model["openrouter_price"],
            serde_json::json!({
                "input_price": 2.0, "output_price": 4.0, "cache_read_price": 1.0, "pricing_unit": "tokens"
            })
        );
        assert_eq!(model["effective_price"]["output_price"], expected_output);
        assert!(model["defaults"]["input_price"].is_null());
        if override_value == Some("0") {
            assert_eq!(model["defaults"]["output_price"], 0.0);
        } else {
            assert!(model["defaults"]["output_price"].is_null());
        }
    }
}

/// The workspace API: memories + scheduled + webhooks CRUD
/// under /api/v0, session-gated.
#[tokio::test]
async fn workspace_surfaces_round_trip() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());

    // Memories.
    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/memories",
            &cookie,
            Some(r#"{"kind":"fact","content":"prefers dark mode"}"#.into()),
        ))
        .await
        .unwrap();
    let created_raw = body(resp).await;
    let created: serde_json::Value =
        serde_json::from_str(&created_raw).expect("memory create answers 201 JSON");
    assert!(
        created["id"].is_string(),
        "the memory row carries its id: {created_raw}"
    );
    let resp = app
        .serve(req(
            rama::http::Method::GET,
            "/api/v0/memories",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert!(body(resp).await.contains("prefers dark mode"));

    // Scheduled: cron validation + preview.
    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/scheduled/preview",
            &cookie,
            Some(r#"{"cron":"0 9 * * 1-5"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(body(resp).await.contains("upcoming"));

    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/scheduled",
            &cookie,
            Some(r#"{"name":"daily","prompt":"hi","model":"model-a","cron":"not cron"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "bad cron rejected");

    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/scheduled",
            &cookie,
            Some(
                r#"{"name":"daily","prompt":"hi","model":"model-a","cron":"0 9 * * *","timezone":"Europe/Berlin","tools_enabled":true,"reuse_conversation":true,"reuse_rounds":7}"#
                    .into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let resp = app
        .serve(req(
            rama::http::Method::GET,
            "/api/v0/scheduled",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let scheduled: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    assert_eq!(scheduled["default_timezone"], "UTC");
    assert_eq!(scheduled["actions"][0]["timezone"], "Europe/Berlin");
    assert_eq!(
        scheduled["actions"][0]["schedule_summary"],
        "At 09:00, every day."
    );
    assert_eq!(scheduled["actions"][0]["tools_enabled"], true);
    assert_eq!(scheduled["actions"][0]["reuse_rounds"], 7);
    assert!(scheduled["actions"][0]["last_run_at"].is_null());
    assert!(scheduled["actions"][0]["last_error"].is_null());
    assert!(
        scheduled["models"].as_array().is_some_and(|models| {
            !models.is_empty() && models.iter().all(|model| model["id"].is_string())
        }),
        "scheduled model choices list the offered models: {scheduled}"
    );

    // The run history tells a deleted chat apart from a run that never
    // opened one, so a dead link never reads as "no chat".
    let action_id = scheduled["actions"][0]["id"].as_str().unwrap();
    let kept = session_core::db::create_session(&state.db, "boss")
        .await
        .unwrap();
    let gone = session_core::db::create_session(&state.db, "boss")
        .await
        .unwrap();
    for session in [&kept.id, &gone.id] {
        let run = aiplane_runtime::server::scheduled::record_run_start(&state.db, action_id)
            .await
            .unwrap();
        aiplane_runtime::server::scheduled::finish_run(&state.db, &run, "ok", Some(session), None)
            .await
            .unwrap();
    }
    session_core::db::delete_session(&state.db, "boss", &gone.id)
        .await
        .unwrap();
    let resp = app
        .serve(req(
            rama::http::Method::GET,
            &format!("/api/v0/scheduled/{action_id}/runs"),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let runs: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    let deleted_flag = |session: &str| {
        runs["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|run| run["session_id"] == session)
            .map(|run| run["chat_deleted"].clone())
            .unwrap()
    };
    assert_eq!(deleted_flag(&kept.id), false);
    assert_eq!(deleted_flag(&gone.id), true);

    // The list row learns it too, so it never links into the deleted chat.
    sqlx::query("UPDATE scheduled_actions SET last_session_id = ? WHERE id = ?")
        .bind(&gone.id)
        .bind(action_id)
        .execute(&state.db)
        .await
        .unwrap();
    let resp = app
        .serve(req(
            rama::http::Method::GET,
            "/api/v0/scheduled",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    assert_eq!(listed["actions"][0]["last_chat_deleted"], true);

    // Webhooks: create returns the one-time secret.
    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/webhooks",
            &cookie,
            Some(
                r#"{"name":"ci","prompt":"summarise","model":"model-a","tools_enabled":true,"synchronous":true,"reuse_conversation":true,"reuse_rounds":9}"#.into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let hook: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    assert!(hook["secret"].as_str().unwrap().starts_with("gwh_"));
    assert_eq!(hook["webhook"]["tools_enabled"], true);
    assert_eq!(hook["webhook"]["synchronous"], true);
    assert_eq!(hook["webhook"]["reuse_conversation"], true);
    assert_eq!(hook["webhook"]["reuse_rounds"], 9);
    assert_eq!(hook["webhook"]["has_payload"], false);

    let listed = app
        .serve(req(
            rama::http::Method::GET,
            "/api/v0/webhooks",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    assert_eq!(
        listed["webhooks"][0]["last_session_id"],
        serde_json::Value::Null
    );
    assert_eq!(listed["webhooks"][0]["last_error"], serde_json::Value::Null);
    assert!(
        listed["models"].as_array().is_some_and(|models| {
            !models.is_empty() && models.iter().all(|model| model["id"].is_string())
        }),
        "webhook model choices list the offered models: {listed}"
    );

    // The run history is the owner's alone. `webhooks::list_runs` is keyed
    // only by webhook id, so a handler that queried it straight from the path
    // would hand a stranger another account's prompts and replayed payloads.
    let hook_id = hook["webhook"]["id"]
        .as_str()
        .expect("create returns the webhook");
    let intruder = common::seed_session(&state, "mallory", "mallory@example.com").await;
    let resp = app
        .serve(req(
            rama::http::Method::GET,
            &format!("/api/v0/webhooks/{hook_id}/runs"),
            &intruder,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "another user's webhook must read as missing, not as a run history"
    );

    // The owner still gets theirs.
    let run_chat = session_core::db::create_session(&state.db, "boss")
        .await
        .unwrap();
    let run_turn = session_core::db::create_assistant_turn_in_progress(
        &state.db,
        &run_chat.id,
        "history-turn",
        "mock",
    )
    .await
    .unwrap();
    aiplane_runtime::server::webhooks::record_run_start(
        &state.db,
        aiplane_runtime::server::webhooks::NewWebhookRun {
            webhook_id: hook_id,
            expected_configuration_generation: hook["webhook"]["configuration_generation"]
                .as_str()
                .unwrap(),
            session_id: &run_chat.id,
            prompt: "summarise",
            payload: r#"{"event":"deploy"}"#,
            source: "fire",
            assistant_turn_id: &run_turn.id,
            tools_enabled: false,
            history_limit: None,
        },
    )
    .await
    .unwrap();
    let resp = app
        .serve(req(
            rama::http::Method::GET,
            &format!("/api/v0/webhooks/{hook_id}/runs"),
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let runs: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    assert_eq!(runs["runs"][0]["payload"], r#"{"event":"deploy"}"#);
}

/// A reusing schedule or webhook can be pointed at an existing chat of the
/// owner's, so its runs continue there instead of in a chat of their own.
#[tokio::test]
async fn schedules_and_webhooks_continue_in_a_linked_chat() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());
    let mine = session_core::db::create_session(&state.db, "boss")
        .await
        .unwrap();
    common::seed_session(&state, "mallory", "mallory@example.com").await;
    let theirs = session_core::db::create_session(&state.db, "mallory")
        .await
        .unwrap();
    let schedule = |reuse: bool, link: &str| {
        format!(
            r#"{{"name":"digest","prompt":"hi","model":"model-a","cron":"0 9 * * *","reuse_conversation":{reuse},"reuse_rounds":5,"linked_session_id":"{link}"}}"#
        )
    };
    let send = |method: rama::http::Method, path: String, payload: String| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            let resp = app
                .serve(req(method, &path, &cookie, Some(payload)))
                .await
                .unwrap();
            let status = resp.status();
            let json: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
            (status, json)
        }
    };

    let (status, created) = send(
        rama::http::Method::POST,
        "/api/v0/scheduled".into(),
        schedule(true, &mine.id),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["last_session_id"], mine.id.as_str());
    let action_id = created["id"].as_str().unwrap().to_string();

    let (status, err) = send(
        rama::http::Method::POST,
        "/api/v0/scheduled".into(),
        schedule(false, &mine.id),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a fresh-chat schedule has nothing to continue in"
    );
    assert!(
        err.to_string().contains(&session_core::i18n::t(
            session_core::i18n::Lang::En,
            "agent-background-error-linked"
        )),
        "{err}"
    );

    let (status, err) = send(
        rama::http::Method::POST,
        "/api/v0/scheduled".into(),
        schedule(true, &theirs.id),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "another user's chat is not linkable"
    );
    assert!(
        err.to_string().contains(&session_core::i18n::t(
            session_core::i18n::Lang::En,
            "agent-background-error-linked"
        )),
        "{err}"
    );

    // An edit that leaves the field out keeps the link; an empty one clears it.
    let keep = r#"{"name":"digest","prompt":"hi","model":"model-a","cron":"0 9 * * *","reuse_conversation":true,"reuse_rounds":5}"#;
    let (status, kept) = send(
        rama::http::Method::PUT,
        format!("/api/v0/scheduled/{action_id}"),
        {
            let mut body: serde_json::Value = serde_json::from_str(keep).unwrap();
            body["expected_configuration_generation"] = created["configuration_generation"].clone();
            body.to_string()
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_eq!(kept["last_session_id"], mine.id.as_str());
    let (_, cleared) = send(
        rama::http::Method::PUT,
        format!("/api/v0/scheduled/{action_id}"),
        {
            let mut body: serde_json::Value = serde_json::from_str(&schedule(true, "")).unwrap();
            body["expected_configuration_generation"] = kept["configuration_generation"].clone();
            body.to_string()
        },
    )
    .await;
    assert!(cleared["last_session_id"].is_null(), "{cleared}");

    let hook = format!(
        r#"{{"name":"ci","prompt":"summarise","model":"model-a","reuse_conversation":true,"reuse_rounds":5,"linked_session_id":"{}"}}"#,
        mine.id
    );
    let (status, created) = send(rama::http::Method::POST, "/api/v0/webhooks".into(), hook).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["webhook"]["last_session_id"], mine.id.as_str());
    let hook_id = created["webhook"]["id"].as_str().unwrap().to_string();
    let foreign = format!(
        r#"{{"name":"ci","prompt":"summarise","model":"model-a","reuse_conversation":true,"reuse_rounds":5,"linked_session_id":"{}"}}"#,
        theirs.id
    );
    let (status, _) = send(
        rama::http::Method::PUT,
        format!("/api/v0/webhooks/{hook_id}"),
        {
            let mut payload: serde_json::Value = serde_json::from_str(&foreign).unwrap();
            payload["expected_configuration_generation"] =
                created["webhook"]["configuration_generation"].clone();
            payload.to_string()
        },
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// Skills + integrations: list (feature off → global set), connectors
/// admin CRUD gating, and the static-token connect flow.
#[tokio::test]
async fn skills_and_connectors_surfaces() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());

    // Skills list answers (the harness wires no skills dir — empty set).
    let resp = app
        .serve(req(
            rama::http::Method::GET,
            "/api/v0/skills",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let raw = body(resp).await;
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(parsed["skills"].as_array().is_some());

    // Integrations list: empty catalog → empty list.
    let resp = app
        .serve(req(
            rama::http::Method::GET,
            "/api/v0/integrations",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Admin connectors: create → toggle → delete cascade.
    let resp = app
        .serve(req(
            rama::http::Method::PUT,
            "/api/v0/admin/connectors",
            &cookie,
			Some(r#"{"key":"probe","title":"Probe","description":"Searches a private service.","icon":"🔎","category":"Search","base_url":"https://mcp.invalid/mcp","scope":"per_user","auth_type":"static_bearer","client_secret":"tok-1234567890-abcd-99","scopes":["search.read"],"groups":[],"audit":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{}", body(resp).await);

    let listed = app
        .serve(req(Method::GET, "/api/v0/admin/connectors", &cookie, None))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    assert!(listed["redirect_uri"].as_str().is_some());
    let connector = listed["connectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|connector| connector["key"] == "probe")
        .unwrap();
    assert_eq!(connector["description"], "Searches a private service.");
    assert_eq!(connector["icon"], "🔎");
    assert_eq!(connector["category"], "Search");
    assert_eq!(connector["scope"], "per_user");
    assert_eq!(connector["audit"], true);
    assert_eq!(connector["has_secret"], true);
    assert_eq!(
        connector["client_secret_hint"], "tok-…d-99",
        "the hint must let the operator identify the stored secret"
    );
    assert_eq!(connector["needs_setup"], false);
    assert_eq!(connector["seeded"], false);

    let resp = app
		.serve(req(
			Method::PUT,
			"/api/v0/admin/connectors",
			&cookie,
			Some(r#"{"key":"oauth-probe","title":"OAuth Probe","base_url":"https://oauth.invalid/mcp","scope":"per_user","auth_type":"oauth2","client_json":"{\"web\":{\"client_id\":\"client-id\",\"client_secret\":\"client-secret\",\"auth_uri\":\"https://oauth.invalid/authorize\",\"token_uri\":\"https://oauth.invalid/token\"}}","registration_url":"https://oauth.invalid/register","scopes":["openid"],"use_dcr":false}"#.into()),
		))
		.await
		.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{}", body(resp).await);
    let listed = app
        .serve(req(Method::GET, "/api/v0/admin/connectors", &cookie, None))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    let oauth = listed["connectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|connector| connector["key"] == "oauth-probe")
        .unwrap();
    assert_eq!(oauth["client_id"], "client-id");
    assert_eq!(oauth["has_secret"], true);
    assert_eq!(oauth["authorize_url"], "https://oauth.invalid/authorize");
    assert_eq!(oauth["token_url"], "https://oauth.invalid/token");
    assert_eq!(oauth["registration_url"], "https://oauth.invalid/register");
    assert_eq!(oauth["use_dcr"], false);
    assert_eq!(oauth["needs_setup"], false);

    let resp = app
        .serve(req(
            Method::GET,
            "/integrations/callback?error=access_denied&error_description=Consent%20cancelled",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        resp.headers()[rama::http::header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    let error_page = body(resp).await;
    assert!(error_page.contains("That connection did not complete"));
    assert!(error_page.contains(&session_core::i18n::t(
        session_core::i18n::Lang::En,
        "integrations-error-callback-missing"
    )));
    assert!(error_page.contains("Back to the app"));

    aiplane_core::server::db::mcp_audit::record(
        &state.db,
        &aiplane_core::server::principal::Principal::User {
            id: "boss".into(),
            roles: vec![],
        },
        "probe",
        "probe_search",
        Some(r#"{"query":"status"}"#),
        "ok",
        None,
        Some("session-1"),
        None,
    )
    .await
    .unwrap();
    let audit = app
        .serve(req(
            Method::GET,
            "/api/v0/admin/connectors/probe/audit",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(audit.status(), StatusCode::OK);
    let audit: serde_json::Value = serde_json::from_str(&body(audit).await).unwrap();
    assert_eq!(audit["connector"]["title"], "Probe");
    assert_eq!(audit["events"][0]["tool_id"], "probe_search");
    assert_eq!(audit["events"][0]["user_email"], "boss@example.com");
    assert_eq!(audit["events"][0]["outcome"], "ok");

    // Non-admin is barred.
    let pleb = common::seed_session(&state, "pleb2", "pleb2@example.com").await;
    let resp = app
        .serve(req(
            rama::http::Method::GET,
            "/api/v0/admin/connectors",
            &pleb,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // A connector is created disabled (`mcp_catalog::create` inserts
    // `enabled = 0`), and a disabled connector is not connectable — it is not
    // yet offered to anyone. The credential this endpoint seals is the whole
    // point of the gate.
    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/integrations/probe/token",
            &pleb,
            Some(r#"{"token":"secret-token"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "a disabled connector must not accept a user token"
    );

    // An empty token would seal fine and leave the connector permanently
    // "connected", sending `Authorization: Bearer ` on every call.
    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/admin/connectors/probe/toggle",
            &cookie,
            Some(r#"{"enabled":true}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{}", body(resp).await);

    let resp = app
        .serve(req(
            rama::http::Method::GET,
            "/api/v0/integrations",
            &pleb,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let integrations: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    let probe = &integrations["connectors"][0];
    assert_eq!(probe["key"], "probe");
    assert_eq!(probe["auth_type"], "static_bearer");
    assert_eq!(probe["is_global"], false);
    assert_eq!(probe["needs_setup"], false);
    assert_eq!(probe["connected"], false);
    assert_eq!(probe["errored"], false);
    assert_eq!(probe["needs_reauth"], false);
    assert!(probe["tools"].is_null());
    assert!(probe["tool_error"].is_null());

    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/integrations/probe/token",
            &pleb,
            Some(r#"{"token":"   "}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "a blank token is not a credential"
    );

    // Static-token connect as the plain user, now that it is enabled.
    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/integrations/probe/token",
            &pleb,
            Some(r#"{"token":"secret-token"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{}", body(resp).await);

    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/integrations/probe/tools/mode",
            &pleb,
            Some(r#"{"tool":"probe_search","mode":"ask"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::NO_CONTENT,
        "{}",
        body(resp).await
    );
    let modes = aiplane_core::server::db::user_mcp::tool_modes(&state.db, "pleb2", "probe")
        .await
        .unwrap();
    assert_eq!(
        modes.get("probe_search"),
        Some(&aiplane_core::server::db::user_mcp::ToolMode::Ask)
    );

    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/integrations/probe/tools/all",
            &pleb,
            Some(r#"{"mode":"sometimes"}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/integrations/probe/retry",
            &pleb,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/integrations/probe/disconnect",
            &pleb,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let resp = app
        .serve(req(
            rama::http::Method::DELETE,
            "/api/v0/admin/connectors/probe",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn private_skills_authoring_round_trip() {
    let temp = tempfile::tempdir().unwrap();
    let state =
        std::sync::Arc::new(common::state_with_user_skills(temp.path().to_path_buf()).await);
    let cookie = common::seed_session(&state, "writer", "writer@example.com").await;
    let app = common::app((*state).clone());
    let manifest = "---\nname: release-helper\ntitle: Release Helper\ndescription: Prepares a release.\n---\n\n# Steps\n\nShip carefully.\n";

    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/skills",
            &cookie,
            Some(serde_json::json!({ "name": "", "manifest": manifest }).to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED, "{}", body(resp).await);

    let resp = app
        .serve(req(Method::GET, "/api/v0/skills", &cookie, None))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    assert_eq!(listed["skills"][0]["name"], "release-helper");
    assert_eq!(listed["skills"][0]["title"], "Release Helper");

    let resp = app
        .serve(req(
            Method::GET,
            "/api/v0/skills/release-helper/body",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let detail: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    assert_eq!(detail["body"], "# Steps\n\nShip carefully.\n");
    assert_eq!(detail["manifest"], manifest);

    let collision = app
        .serve(req(
            Method::POST,
            "/api/v0/skills",
            &cookie,
            Some(serde_json::json!({ "name": "release-helper", "manifest": manifest }).to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(collision.status(), StatusCode::CONFLICT);

    let revised = manifest.replace("Ship carefully.", "Review every change.");
    let resp = app
        .serve(req(
            Method::POST,
            "/api/v0/skills",
            &cookie,
            Some(serde_json::json!({ "name": "release-helper", "manifest": revised, "overwrite": true }).to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED, "{}", body(resp).await);

    let resp = app
        .serve(req(
            Method::GET,
            "/api/v0/skills/release-helper/body",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let updated: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    assert_eq!(updated["body"], "# Steps\n\nReview every change.\n");

    let resp = app
        .serve(req(
            Method::DELETE,
            "/api/v0/skills/release-helper",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

/// The setup wizard API: state/draft lifecycle on a fresh
/// gateway. The full OIDC round trip needs a real provider — wiremock OIDC
/// lives in oidc_integration — so this pins the gate + draft mechanics.
#[tokio::test]
async fn setup_api_state_and_gates() {
    // A state whose setup is NOT completed: seed a bare RamaState.
    let state = common::state_with_chat_pool("http://unused.invalid").await;
    let app = router(std::sync::Arc::new(state));

    // Fresh: first_run, no draft, no proof.
    let resp = app
        .serve(
            Request::get("/api/v0/setup/state")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let raw = body(resp).await;
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed["access"], "first_run");
    assert!(parsed["draft"].is_null());
    assert!(parsed["proof"].is_null());

    // Test with garbage provider → 502 with the operator-facing message,
    // but the draft is kept.
    let resp = app
        .serve(req(
            rama::http::Method::POST,
            "/api/v0/setup/test",
            "placeholder",
            Some(
                r#"{"public_url":"http://localhost:8080","issuer":"http://127.0.0.1:9","client_id":"c","client_secret":"s"}"#
                    .into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY, "{raw}");
    let raw2 = body(resp).await;
    assert!(raw2.contains("provider"), "{raw2}");

    // The draft survived for the operator's typing.
    let resp = app
        .serve(
            Request::get("/api/v0/setup/state")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    assert_eq!(parsed["draft"]["issuer"], "http://127.0.0.1:9");
    assert_eq!(
        parsed["draft"]["client_secret_set"],
        serde_json::json!(true)
    );
}

/// The memory page says whether preferences really reach the assistant: the
/// same `recall` gate the standing context uses, and the limits it applies.
#[tokio::test]
async fn memories_list_reports_whether_preferences_reach_the_assistant() {
    use aiplane_core::server::db::{self, user_tool_prefs};
    use aiplane_core::server::rbac::Resolver;
    use aiplane_core::server::rbac::config::{RbacConfig, RoleConfig};
    use aiplane_runtime::server::AppState;
    use aiplane_runtime::server::tools::ToolRegistry;
    use aiplane_tools::memory::{Forget, Recall, Remember, UpdateMemory};

    let pool = db::open(std::path::Path::new(":memory:")).await.unwrap();
    let upstreams =
        aiplane_core::server::upstreams::UpstreamRegistry::new(&std::collections::HashMap::new())
            .unwrap();
    let tools = std::sync::Arc::new(
        ToolRegistry::new()
            .with(Remember)
            .with(Recall)
            .with(UpdateMemory)
            .with(Forget),
    );
    let rbac = std::sync::Arc::new(
        Resolver::build(
            RbacConfig {
                default_role: Some("all".into()),
                mappings: vec![],
            },
            vec![RoleConfig {
                id: "all".into(),
                admin: false,
                tools: vec!["*".into()],
                skills: vec![],
            }],
        )
        .unwrap(),
    );
    let app_state = AppState::new(common::test_config(), pool.clone(), upstreams, tools, rbac);
    let state = aiplane::rama_server::RamaState::new(
        app_state,
        aiplane::rama_server::SessionStore::new(pool, common::TEST_SECRET),
        aiplane_core::server::usage::UsageHandle::disabled(),
    );
    let cookie = common::seed_session(&state, "alice", "alice@example.com").await;
    let db = state.db.clone();
    let app = common::app(state);

    let on: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/memories", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    assert_eq!(on["preferences"]["in_context"], true, "{on}");
    assert_eq!(on["preferences"]["max_count"], 50, "{on}");
    assert_eq!(on["preferences"]["char_budget"], 3000, "{on}");

    user_tool_prefs::set(&db, "alice", "memory", false)
        .await
        .unwrap();
    let off: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/memories", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    assert_eq!(
        off["preferences"]["in_context"], false,
        "memory switched off keeps preferences out of the context: {off}"
    );
}

/// A typed setting the gateway could not use is refused with a line per
/// field, and nothing of the section is stored; a usable one saves as before.
#[tokio::test]
async fn settings_save_refuses_values_the_typed_reads_would_replace() {
    let (state, cookie) = setup().await;
    let app = router(state);
    let shown = |listed: &serde_json::Value, key: &str| {
        listed["sections"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|section| section["fields"].as_array().unwrap())
            .find(|field| field["key"] == key)
            .map(|field| field["value"].clone())
            .unwrap()
    };
    let list = || req(Method::GET, "/api/v0/admin/settings", &cookie, None);
    let save = |section: &str, values: &str| {
        req(
            Method::POST,
            "/api/v0/admin/settings",
            &cookie,
            Some(format!(r#"{{"section":"{section}","values":{values}}}"#)),
        )
    };
    let before: serde_json::Value =
        serde_json::from_str(&body(app.serve(list()).await.unwrap()).await).unwrap();

    let resp = app
        .serve(save(
            "chat.ocr",
            r#"{"chat.ocr.dpi":"abc","chat.ocr.max_pages":"-3","chat.ocr.timeout_secs":"90"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let refused: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    assert_eq!(refused["error"]["code"], "invalid_settings");
    let issues: std::collections::BTreeMap<&str, &str> = refused["error"]["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| {
            (
                issue["path"].as_str().unwrap(),
                issue["message"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        issues.keys().copied().collect::<Vec<_>>(),
        ["chat.ocr.dpi", "chat.ocr.max_pages"],
        "{refused}"
    );
    assert!(issues["chat.ocr.dpi"].contains("whole number"), "{refused}");
    assert!(
        issues["chat.ocr.max_pages"].contains("0 or more"),
        "{refused}"
    );

    let resp = app
        .serve(save("feedback", r#"{"feedback.provider":"bitbucket"}"#))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let resp = app
        .serve(save(
            "chat.compaction",
            r#"{"chat.compaction.buffer_ratio":"high"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let after: serde_json::Value =
        serde_json::from_str(&body(app.serve(list()).await.unwrap()).await).unwrap();
    for key in [
        "chat.ocr.dpi",
        "chat.ocr.timeout_secs",
        "feedback.provider",
        "chat.compaction.buffer_ratio",
    ] {
        assert_eq!(shown(&after, key), shown(&before, key), "{key} kept");
    }

    let resp = app
        .serve(save(
            "chat.compaction",
            r#"{"chat.compaction.buffer_ratio":"0,6"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{}", body(resp).await);
    let saved: serde_json::Value =
        serde_json::from_str(&body(app.serve(list()).await.unwrap()).await).unwrap();
    assert_eq!(shown(&saved, "chat.compaction.buffer_ratio"), "0.6");
}

/// The metrics card: an allowed-IP entry that is not an address or a network
/// is refused inline and nothing is stored; a valid save switches `/metrics`
/// on for the next scrape, with the token write-only.
#[tokio::test]
async fn metrics_settings_validate_their_ip_list_and_apply_on_save() {
    let (state, cookie) = setup().await;
    let app = router(state);
    let save = |values: &str| {
        req(
            Method::POST,
            "/api/v0/admin/settings",
            &cookie,
            Some(format!(r#"{{"section":"metrics","values":{values}}}"#)),
        )
    };
    let scrape = || {
        Request::builder()
            .uri("/metrics")
            .header(header::AUTHORIZATION, "Bearer scrape-token-1")
            .body(Body::empty())
            .unwrap()
    };

    let resp = app
        .serve(save(
            r#"{"metrics.enabled":"true","metrics.token":"scrape-token-1","metrics.allowed_ips":"10.0.0.0/8, 10.0.0.0/33"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let refused: serde_json::Value = serde_json::from_str(&body(resp).await).unwrap();
    assert_eq!(refused["error"]["issues"][0]["path"], "metrics.allowed_ips");
    assert!(
        refused["error"]["issues"][0]["message"]
            .as_str()
            .unwrap()
            .contains("CIDR"),
        "{refused}"
    );
    let unknown = app
        .serve(req(Method::GET, "/metricz", &cookie, None))
        .await
        .unwrap()
        .status();
    assert_eq!(
        app.serve(scrape()).await.unwrap().status(),
        unknown,
        "a refused save switches nothing on: /metrics answers like an unknown path"
    );

    let resp = app
        .serve(save(
            r#"{"metrics.enabled":"true","metrics.token":"scrape-token-1","metrics.allowed_ips":""}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{}", body(resp).await);
    assert_eq!(app.serve(scrape()).await.unwrap().status(), StatusCode::OK);

    let me: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/me", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    let features = me["features"].as_array().unwrap();
    assert!(
        !features.iter().any(|f| f == "metrics"),
        "the scrape endpoint is an operator surface, not a user's feature: {me}"
    );

    let listed: serde_json::Value = serde_json::from_str(
        &body(
            app.serve(req(Method::GET, "/api/v0/admin/settings", &cookie, None))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    let section = listed["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "metrics")
        .unwrap();
    assert_eq!(section["category"], "access");
    assert_eq!(section["enabled"], true);
    let token = &section["fields"][1];
    assert_eq!(token["key"], "metrics.token");
    assert_eq!(token["value"], serde_json::Value::Null, "write-only");
    assert_eq!(token["secret_set"], true);
    assert_eq!(section["fields"][2]["kind"], "list");
}

/// A connection test that fails says so in its status, with the shared
/// envelope carrying the same `code` and details the success body would.
#[tokio::test]
async fn backend_connection_test_failures_are_refusals_with_their_status() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(wiremock::matchers::path("/auth/models"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(wiremock::matchers::path("/broken/models"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&upstream)
        .await;
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        format!("http://127.0.0.1:{port}")
    };

    let (state, cookie) = setup().await;
    let app = router(state);
    for (base_url, status, code) in [
        (String::new(), StatusCode::BAD_REQUEST, "base_url_required"),
        (
            format!("{}/auth", upstream.uri()),
            StatusCode::BAD_GATEWAY,
            "auth_failed",
        ),
        (
            format!("{}/broken", upstream.uri()),
            StatusCode::BAD_GATEWAY,
            "http_error",
        ),
        (closed, StatusCode::BAD_GATEWAY, "unreachable"),
    ] {
        let response = app
            .serve(req(
                Method::POST,
                "/api/v0/admin/backends/test",
                &cookie,
                Some(
                    serde_json::json!({ "name": "probe", "base_url": base_url, "health_path": "/models" })
                        .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{code}");
        let refused: serde_json::Value = serde_json::from_str(&body(response).await).unwrap();
        assert_eq!(refused["error"]["code"], code, "{refused}");
        if code == "auth_failed" || code == "http_error" {
            assert!(refused["error"]["status"].is_u64(), "{refused}");
            assert_eq!(refused["error"]["key_source"]["kind"], "none", "{refused}");
        }
    }
}

/// Every admin route that names a resource answers 404 in the shared
/// envelope when there is no such resource, rather than reporting success.
#[tokio::test]
async fn admin_routes_answer_404_for_what_does_not_exist() {
    let (state, cookie) = setup().await;
    let app = router(state);
    for (method, path, payload) in [
        (Method::DELETE, "/api/v0/admin/groups/no-such-group", None),
        (
            Method::DELETE,
            "/api/v0/admin/backends/no-such-backend",
            None,
        ),
        (
            Method::POST,
            "/api/v0/admin/backends/no-such-backend/enabled",
            Some(r#"{"enabled":false}"#),
        ),
        (Method::DELETE, "/api/v0/admin/pools/no-such-pool", None),
        (Method::DELETE, "/api/v0/admin/limits/no-such-limit", None),
        (
            Method::POST,
            "/api/v0/admin/limits",
            Some(
                r#"{"id":"no-such-limit","subject_type":"user","subject_id":"boss@example.com","dimension":"requests","window":"day","value":100}"#,
            ),
        ),
        (Method::DELETE, "/api/v0/admin/models/no-such-model", None),
        (
            Method::DELETE,
            "/api/v0/admin/automatic-routes/no-such-route",
            None,
        ),
        (
            Method::POST,
            "/api/v0/admin/connectors/no-such-connector/toggle",
            Some(r#"{"enabled":false}"#),
        ),
        (
            Method::GET,
            "/api/v0/admin/connectors/no-such-connector/audit",
            None,
        ),
        (
            Method::DELETE,
            "/api/v0/admin/connectors/no-such-connector",
            None,
        ),
    ] {
        let resp = app
            .serve(req(
                method.clone(),
                path,
                &cookie,
                payload.map(str::to_string),
            ))
            .await
            .unwrap();
        let status = resp.status();
        let raw = body(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {raw}");
        let refused: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            refused["error"]["code"], "not_found",
            "{method} {path}: {raw}"
        );
    }
}

/// A feature that is not set up answers 503, a resource the caller does not
/// have 404, a precondition that does not hold 409 — each in the envelope.
#[tokio::test]
async fn unconfigured_features_and_missing_resources_refuse_by_meaning() {
    let (state, cookie) = setup().await;
    let hook = aiplane_runtime::server::webhooks::create(
        &state.db,
        aiplane_runtime::server::webhooks::NewWebhook {
            personal_agent_id: None,
            linked_session_id: None,
            owner: aiplane_runtime::server::background::AutomationOwner::User("boss".into()),
            created_by: "boss".into(),
            agent_version: None,
            name: "never-called".into(),
            prompt: "summarise".into(),
            model: Some("model-a".into()),
            tools_enabled: false,
            synchronous: false,
            reuse_conversation: false,
            reuse_rounds: 0,
            secret_hash: "unused".into(),
        },
    )
    .await
    .unwrap();
    let app = router(state);
    let rerun = |run: Option<&str>| {
        let mut payload = serde_json::json!({
            "prompt": "again",
            "expected_configuration_generation": hook.configuration_generation,
        });
        if let Some(run) = run {
            payload["run"] = serde_json::json!(run);
        }
        Some(payload.to_string())
    };
    for (method, path, payload, status, code) in [
        (
            Method::POST,
            "/api/v0/comfyui/reload".to_string(),
            None,
            StatusCode::SERVICE_UNAVAILABLE,
            "comfyui_not_configured",
        ),
        (
            Method::DELETE,
            "/api/v0/admin/skills/anything".to_string(),
            None,
            StatusCode::SERVICE_UNAVAILABLE,
            "skills_not_configured",
        ),
        (
            Method::DELETE,
            "/api/v0/skills/anything".to_string(),
            None,
            StatusCode::SERVICE_UNAVAILABLE,
            "personal_skills_disabled",
        ),
        (
            Method::POST,
            "/api/v0/integrations/never-connected/disconnect".to_string(),
            None,
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            Method::POST,
            format!("/api/v0/webhooks/{}/rerun", hook.id),
            rerun(Some("no-such-run")),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            Method::POST,
            format!("/api/v0/webhooks/{}/rerun", hook.id),
            rerun(None),
            StatusCode::CONFLICT,
            "no_payload",
        ),
    ] {
        let resp = app
            .serve(req(method.clone(), &path, &cookie, payload))
            .await
            .unwrap();
        let got = resp.status();
        let raw = body(resp).await;
        assert_eq!(got, status, "{method} {path}: {raw}");
        let refused: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(refused["error"]["code"], code, "{method} {path}: {raw}");
    }
}

#[tokio::test]
async fn backend_priority_mapping_round_trips_and_rejects_request_fields() {
    let (state, cookie) = setup().await;
    let app = router(state.clone());
    for field in ["model", "input", "questions", "request_priority"] {
        let mapping = serde_json::json!({"field":field, "low":-1, "medium":0, "high":1});
        let response = app.serve(req(Method::PUT, "/api/v0/admin/backends", &cookie, Some(serde_json::json!({"name":"priority-backend", "base_url":"http://unused", "priority":{"mode":"custom", "mapping":mapping}}).to_string()))).await.unwrap();
        if field == "request_priority" {
            assert_eq!(response.status(), StatusCode::OK);
            let response = app
                .serve(req(Method::GET, "/api/v0/admin/upstreams", &cookie, None))
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(&body(response).await).unwrap();
            assert_eq!(
                value["backends"][0]["priority"],
                serde_json::json!({"mode":"custom", "mapping":mapping})
            );
        } else {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(
                aiplane_core::server::db::upstreams_config::get_backend(
                    &state.db,
                    "priority-backend"
                )
                .await
                .unwrap()
                .is_none()
            );
        }
    }
}

#[tokio::test]
async fn priority_errors_use_the_selected_ui_language_over_browser_language() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());
    for (uri, payload, expected) in [
        (
            "/api/v0/admin/tokens/missing/priority",
            serde_json::json!({"priority":"urgent"}),
            "Invalid priority request.",
        ),
        (
            "/api/v0/admin/backends",
            serde_json::json!({"name":"b","base_url":"http://unused","priority":{"mode":"custom","mapping":{"field":"priority","low":0,"medium":0,"high":0}}}),
            "Invalid priority mapping.",
        ),
    ] {
        let mut request = req(
            Method::PUT,
            uri,
            &format!("{cookie}; lang=en"),
            Some(payload.to_string()),
        );
        request.headers_mut().insert(
            rama::http::header::ACCEPT_LANGUAGE,
            "de-DE".parse().unwrap(),
        );
        let response = app.serve(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response_body = body(response).await;
        assert!(response_body.contains(expected), "{uri}: {response_body}");
    }
}

#[tokio::test]
async fn groups_save_sets_clears_and_preserves_independent_agent_management() {
    let (state, cookie) = setup().await;
    let app = common::app((*state).clone());
    for (extra, personal, system) in [
        ("", false, false),
        (
            r#","can_manage_personal_agents":true,"can_manage_system_tokens":true"#,
            true,
            true,
        ),
        ("", true, true),
        (r#","can_manage_system_tokens":false"#, true, false),
        (r#","can_manage_personal_agents":false"#, false, false),
    ] {
        let saved = app
            .serve(req(
                Method::PUT,
                "/api/v0/admin/groups",
                &cookie,
                Some(format!(
                    r#"{{"name":"agent-users","can_manage_agents":false{extra}}}"#
                )),
            ))
            .await
            .unwrap();
        assert_eq!(saved.status(), StatusCode::OK, "{}", body(saved).await);
        let listed = app
            .serve(req(Method::GET, "/api/v0/admin/groups", &cookie, None))
            .await
            .unwrap();
        let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
        let group = listed["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["name"] == "agent-users")
            .unwrap();
        assert_eq!(group["can_manage_personal_agents"], personal);
        assert_eq!(group["can_manage_system_tokens"], system);
        assert_eq!(group["can_manage_agents"], false);
    }
    let response = app
        .serve(req(Method::GET, "/api/v0/me", &cookie, None))
        .await
        .unwrap();
    let me: serde_json::Value = serde_json::from_str(&body(response).await).unwrap();
    assert_eq!(me["can_manage_system_tokens"], true);
}

#[tokio::test]
async fn model_aliases_are_edited_in_one_global_view() {
    let (state, cookie) = setup().await;
    let app = router(state);
    for (name, model, quantization) in [
        ("gpu-a", "model-a", Some("NVFP4")),
        ("gpu-b", "model-b", None),
    ] {
        let saved = app
            .serve(req(
                Method::PUT,
                "/api/v0/admin/backends",
                &cookie,
                Some(serde_json::json!({"name":name,"base_url":"http://127.0.0.1:9/v1","models":[model],"quantization":quantization}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(saved.status(), StatusCode::OK, "{}", body(saved).await);
    }
    let pooled = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/pools",
            &cookie,
            Some(r#"{"name":"chat","kind":"chat","backends":["gpu-a","gpu-b"]}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(pooled.status(), StatusCode::OK, "{}", body(pooled).await);

    let listed = app
        .serve(req(
            Method::GET,
            "/api/v0/admin/model-aliases",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    assert_eq!(listed["aliases"], serde_json::json!([]));
    assert_eq!(
        listed["backends"],
        serde_json::json!([
            { "name": "gpu-a", "models": ["model-a"] },
            { "name": "gpu-b", "models": ["model-b"] },
        ])
    );

    let saved = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/model-aliases",
            &cookie,
            Some(
                r#"{"name":"fast","targets":[
                    {"backend":"gpu-a","target":"model-a"},
                    {"backend":"gpu-b","target":null}
                ]}"#
                .into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK, "{}", body(saved).await);

    let listed = app
        .serve(req(
            Method::GET,
            "/api/v0/admin/model-aliases",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    assert_eq!(
        listed["aliases"],
        serde_json::json!([{
            "name": "fast",
            "targets": [
                { "backend": "gpu-a", "target": "model-a", "resolves_to": "model-a", "served": true, "details": {"context_window": null, "quantization": "NVFP4"} },
                { "backend": "gpu-b", "target": null, "resolves_to": "model-b", "served": true, "details": {"context_window": null, "quantization": null} },
            ],
        }])
    );

    // Saving the backend from its editor (which no longer carries an alias
    // field) must not delete the alias rows.
    let resaved = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/backends",
            &cookie,
            Some(
                r#"{"name":"gpu-a","base_url":"http://127.0.0.1:9/v1","models":["model-a"],"overwrite":true}"#
                    .into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resaved.status(), StatusCode::OK, "{}", body(resaved).await);
    let listed = app
        .serve(req(
            Method::GET,
            "/api/v0/admin/model-aliases",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    assert_eq!(listed["aliases"][0]["targets"].as_array().unwrap().len(), 2);
    assert!(listed["aliases"][0]["targets"][0]["details"]["quantization"].is_null());

    // A second save replaces the name's targets wholesale.
    let saved = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/model-aliases",
            &cookie,
            Some(r#"{"name":"fast","targets":[{"backend":"gpu-a","target":"model-a"}]}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK, "{}", body(saved).await);
    let listed = app
        .serve(req(
            Method::GET,
            "/api/v0/admin/model-aliases",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    assert_eq!(listed["aliases"][0]["targets"].as_array().unwrap().len(), 1);

    let deleted = app
        .serve(req(
            Method::DELETE,
            "/api/v0/admin/model-aliases/fast",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    let listed = app
        .serve(req(
            Method::GET,
            "/api/v0/admin/model-aliases",
            &cookie,
            None,
        ))
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_str(&body(listed).await).unwrap();
    assert_eq!(listed["aliases"], serde_json::json!([]));
}

#[tokio::test]
async fn model_alias_save_accepts_a_target_in_one_of_the_shared_backend_pools() {
    let (state, cookie) = setup().await;
    let app = router(state.clone());
    for (path, payload) in [
        (
            "/api/v0/admin/backends",
            r#"{"name":"or","provider":"openrouter","base_url":"http://127.0.0.1:9/v1"}"#,
        ),
        (
            "/api/v0/admin/pools",
            r#"{"name":"openrouter-chat","kind":"chat","backends":["or"],"models":["deepseek/deepseek-v4.1-flash-1017"]}"#,
        ),
        (
            "/api/v0/admin/pools",
            r#"{"name":"openrouter-transcription","kind":"transcription","backends":["or"],"models":["openai/whisper-large-v3-turbo"]}"#,
        ),
        (
            "/api/v0/admin/model-aliases",
            r#"{"name":"deepseek","targets":[{"backend":"or","target":"deepseek/deepseek-v4.1-flash-1017"}]}"#,
        ),
    ] {
        let response = app
            .serve(req(Method::PUT, path, &cookie, Some(payload.into())))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{payload}: {}",
            body(response).await
        );
    }

    let pools = state.upstreams.pools();
    let chat = pools
        .iter()
        .find(|pool| pool.name == "openrouter-chat")
        .unwrap();
    let transcription = pools
        .iter()
        .find(|pool| pool.name == "openrouter-transcription")
        .unwrap();
    let aliases = chat.backends[0].alias_status();
    assert_eq!(aliases.len(), 1);
    assert_eq!(aliases[0].name, "deepseek");
    assert_eq!(
        aliases[0].target.as_deref(),
        Some("deepseek/deepseek-v4.1-flash-1017")
    );
    assert!(transcription.backends[0].alias_status().is_empty());
}

#[tokio::test]
async fn model_alias_validation_names_the_problem() {
    let (state, cookie) = setup().await;
    let app = router(state);
    let saved = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/backends",
            &cookie,
            Some(
                r#"{"name":"gpu-a","base_url":"http://127.0.0.1:9/v1","models":["model-a"]}"#
                    .into(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    let pooled = app
        .serve(req(
            Method::PUT,
            "/api/v0/admin/pools",
            &cookie,
            Some(r#"{"name":"chat","kind":"chat","backends":["gpu-a"]}"#.into()),
        ))
        .await
        .unwrap();
    assert_eq!(pooled.status(), StatusCode::OK, "{}", body(pooled).await);

    for (payload, expected) in [
        (
            r#"{"name":" ","targets":[{"backend":"gpu-a","target":"model-a"}]}"#,
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"name":"a b","targets":[{"backend":"gpu-a","target":"model-a"}]}"#,
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"name":"model-a","targets":[{"backend":"gpu-a","target":"model-a"}]}"#,
            StatusCode::BAD_REQUEST,
        ),
        (r#"{"name":"fast","targets":[]}"#, StatusCode::BAD_REQUEST),
        (
            r#"{"name":"fast","targets":[{"backend":"gpu-a","target":"model-a"},{"backend":"gpu-a","target":"model-a"}]}"#,
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"name":"fast","targets":[{"backend":"missing","target":"model-a"}]}"#,
            StatusCode::NOT_FOUND,
        ),
    ] {
        let response = app
            .serve(req(
                Method::PUT,
                "/api/v0/admin/model-aliases",
                &cookie,
                Some(payload.into()),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            expected,
            "{payload}: {}",
            body(response).await
        );
    }
}
