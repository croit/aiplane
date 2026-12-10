// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Owner-scoped environment API: rights, the runner handshake, and the row's
//! states, driven through the real router over an in-memory database with a
//! Wiremock runner.

use std::ops::Deref;
use std::sync::Arc;

use rama::http::{Method, StatusCode};
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, method, path},
};

use super::agents::{Fx, fixture};
use aiplane_core::server::db::gateway_groups;

/// A personal agent owned by alice, whose group may use environments.
async fn permitted_agent(fx: &Fx) -> String {
    gateway_groups::set_can_use_agent_environment(&fx.state.db, "managers", true)
        .await
        .unwrap();
    fx.state.reload_rbac().await;
    let (_, created) = fx
        .post(
            &fx.alice,
            "/api/v0/agents",
            json!({"kind": "personal", "name":"Hosted"}),
        )
        .await;
    assert!(created["agent"]["id"].is_string(), "{created}");
    created["agent"]["id"].as_str().unwrap().to_owned()
}

/// The environment of a caller who holds `can_manage_personal_agents` but not
/// the environment flag.
async fn unpermitted_agent(fx: &Fx) -> String {
    let (_, created) = fx
        .post(
            &fx.bob,
            "/api/v0/agents",
            json!({"kind": "personal", "name":"Unhosted"}),
        )
        .await;
    assert!(created["agent"]["id"].is_string(), "{created}");
    created["agent"]["id"].as_str().unwrap().to_owned()
}

/// A runner that hosts environments (`environment: true` on `/healthz`).
async fn environment_runner(environment: bool) -> MockServer {
    let runner = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/healthz"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status":"ok","workspace":true,"egress":false,"environment":environment
        })))
        .mount(&runner)
        .await;
    runner
}

fn install_runner(fx: &Fx, runner: &MockServer) {
    let client = aiplane_runtime::server::tools::sandbox::SandboxClient::new(
        Arc::new(aiplane_core::server::config::SandboxConfig {
            enabled: true,
            runner_url: runner.uri(),
            timeout_secs: 5,
            max_artifact_bytes: 1024,
        }),
        aiplane_runtime::server::state::RuntimeSettings::new_handle("https://gateway.example"),
    );
    let app = Deref::deref(&fx.state).clone();
    let _installed = app.with_sandbox_client(client);
}

async fn runner_calls(runner: &MockServer, want: &str) -> Vec<serde_json::Value> {
    runner
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == want)
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

#[tokio::test]
async fn environment_is_hidden_from_an_agent_the_caller_does_not_own() {
    let fx = fixture().await;
    let id = permitted_agent(&fx).await;
    let url = format!("/api/v0/agents/{id}/environment");
    // bob does not own alice's agent — 404, never 403, exactly like the
    // workspace API, so another user's agent cannot be probed for a flag.
    assert_eq!(fx.get(&fx.bob, &url).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        fx.send(Some(&fx.bob), Method::PUT, &url, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fx.send(Some(&fx.bob), Method::DELETE, &url, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fx.send(None, Method::GET, &url, None).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn permission_denied_is_forbidden_before_any_write() {
    let fx = fixture().await;
    let id = unpermitted_agent(&fx).await;
    let runner = environment_runner(true).await;
    install_runner(&fx, &runner);
    let url = format!("/api/v0/agents/{id}/environment");
    // bob owns the agent but his group lacks can_use_agent_environment.
    let (status, body) = fx.get(&fx.bob, &url).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["permitted"], false);
    assert_eq!(body["available"], true);
    // Turning an environment on still requires the permission.
    for (method, suffix) in [(Method::PUT, String::new())] {
        let (status, body) = fx
            .send(Some(&fx.bob), method, &format!("{url}{suffix}"), None)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"]["code"], "environment_forbidden");
    }
    // Suspending and deleting an environment that does not exist is not a
    // permission question: the row is absent, so the answers are the
    // conflict and not-found of a missing environment.
    for (method, suffix, status, code) in [
        (
            Method::POST,
            "/suspend".to_string(),
            StatusCode::CONFLICT,
            "environment_conflict",
        ),
        (
            Method::DELETE,
            String::new(),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
    ] {
        let (actual, body) = fx
            .send(Some(&fx.bob), method, &format!("{url}{suffix}"), None)
            .await;
        assert_eq!(actual, status, "{body}");
        assert_eq!(body["error"]["code"], code);
    }
    // Nothing reached the runner, and no row exists to have been changed.
    assert!(runner_calls(&runner, "/environment").await.is_empty());
    let (_, view) = fx.get(&fx.bob, &url).await;
    assert_eq!(view["enabled"], false);
}

#[tokio::test]
async fn put_is_refused_while_a_deletion_is_in_progress() {
    let fx = fixture().await;
    let id = permitted_agent(&fx).await;
    // The owner started a deletion: the row is marked deleting, and a
    // concurrent enable must not overwrite it.
    sqlx::query(
        "INSERT INTO agent_environments (agent_id, state, error, created_at, updated_at) \
         VALUES (?,'deleting',NULL,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
    )
    .bind(&id)
    .execute(&fx.state.db)
    .await
    .unwrap();
    let runner = environment_runner(true).await;
    install_runner(&fx, &runner);
    let url = format!("/api/v0/agents/{id}/environment");
    let (status, body) = fx.send(Some(&fx.alice), Method::PUT, &url, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "environment_conflict");
}

#[tokio::test]
async fn an_unhosted_runner_reports_unavailable_and_the_option_is_hidden() {
    let fx = fixture().await;
    let id = permitted_agent(&fx).await;
    let runner = environment_runner(false).await;
    install_runner(&fx, &runner);
    let url = format!("/api/v0/agents/{id}/environment");
    let (status, view) = fx.get(&fx.alice, &url).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["available"], false);
    assert_eq!(view["permitted"], true);
    assert_eq!(view["enabled"], false);
    assert!(view["runtime"].is_null());
    assert!(view["reason"].is_string());
    // Enabling against a runner that hosts no environments is a 503, and the
    // row is never created (the option is not offered, so nothing to persist).
    let (status, body) = fx.send(Some(&fx.alice), Method::PUT, &url, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "environment_unavailable");
    assert_eq!(fx.get(&fx.alice, &url).await.1["enabled"], false);
    assert!(runner_calls(&runner, "/environment").await.is_empty());
}

#[tokio::test]
async fn enable_provisions_once_and_lands_on_ready() {
    let fx = fixture().await;
    let id = permitted_agent(&fx).await;
    let runner = environment_runner(true).await;
    Mock::given(method("POST"))
        .and(path("/environment"))
        .and(body_json(json!({
            "workspace":{"owner_user_id":"alice","agent_id":id},
            "operation":"ensure"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"state":"provisioning"})))
        .mount(&runner)
        .await;
    install_runner(&fx, &runner);
    let url = format!("/api/v0/agents/{id}/environment");
    let (status, view) = fx.send(Some(&fx.alice), Method::PUT, &url, None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["enabled"], true);
    assert_eq!(view["state"], "ready");
    assert_eq!(view["permitted"], true);
    assert_eq!(view["available"], true);
    // The runner was asked to ensure exactly once, with the trusted workspace.
    let calls = runner_calls(&runner, "/environment").await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["operation"], "ensure");
    assert_eq!(calls[0]["workspace"]["owner_user_id"], "alice");
    assert_eq!(calls[0]["workspace"]["agent_id"], id);
    // The row is ready: a later GET reads enabled + ready, and the activity
    // log carries the enable for its actor.
    let (_, view) = fx.get(&fx.alice, &url).await;
    assert_eq!(view["enabled"], true);
    assert_eq!(view["state"], "ready");
    let kinds: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM agent_audit WHERE principal_id = ? ORDER BY seq")
            .bind(&id)
            .fetch_all(&fx.state.db)
            .await
            .unwrap();
    assert!(kinds.iter().any(|kind| kind == "agent_environment_enabled"));
}

#[tokio::test]
async fn enable_is_idempotent_on_a_ready_environment() {
    let fx = fixture().await;
    let id = permitted_agent(&fx).await;
    let runner = environment_runner(true).await;
    Mock::given(method("POST"))
        .and(path("/environment"))
        .and(body_json(json!({
            "workspace":{"owner_user_id":"alice","agent_id":id},
            "operation":"ensure"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"state":"provisioning"})))
        .mount(&runner)
        .await;
    install_runner(&fx, &runner);
    let url = format!("/api/v0/agents/{id}/environment");
    assert_eq!(
        fx.send(Some(&fx.alice), Method::PUT, &url, None).await.0,
        StatusCode::OK
    );
    // The second enable changes nothing and does not re-provision.
    let (status, view) = fx.send(Some(&fx.alice), Method::PUT, &url, None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["state"], "ready");
    assert_eq!(runner_calls(&runner, "/environment").await.len(), 1);
}

#[tokio::test]
async fn a_failed_provision_persists_failed_and_answers_a_non_2xx() {
    let fx = fixture().await;
    let id = permitted_agent(&fx).await;
    let runner = environment_runner(true).await;
    Mock::given(method("POST"))
        .and(path("/environment"))
        .and(body_json(json!({
            "workspace":{"owner_user_id":"alice","agent_id":id},
            "operation":"ensure"
        })))
        .respond_with(
            ResponseTemplate::new(500).set_body_string(r#"{"error":"ate rejected the template"}"#),
        )
        .mount(&runner)
        .await;
    install_runner(&fx, &runner);
    let url = format!("/api/v0/agents/{id}/environment");
    let (status, body) = fx.send(Some(&fx.alice), Method::PUT, &url, None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["error"]["code"], "environment_failed");
    assert!(body["error"]["message"].is_string());
    // The row is persisted at failed with the runner's reason, and the
    // caller's answer keeps the caller-safe message.
    assert!(!body.to_string().contains("ate rejected"));
    let (status, view) = fx.get(&fx.alice, &url).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["enabled"], true);
    assert_eq!(view["state"], "failed");
    assert_eq!(view["error"], "ate rejected the template");
}

#[tokio::test]
async fn suspend_forwards_to_the_runner_and_reports_the_status() {
    let fx = fixture().await;
    let id = permitted_agent(&fx).await;
    let runner = environment_runner(true).await;
    Mock::given(method("POST"))
        .and(path("/environment"))
        .respond_with(|request: &wiremock::Request| {
            let body = String::from_utf8_lossy(&request.body).to_string();
            if body.contains("\"ensure\"") {
                ResponseTemplate::new(200).set_body_json(json!({"state":"provisioning"}))
            } else if body.contains("\"suspend\"") {
                ResponseTemplate::new(200).set_body_json(json!({"state":"suspended"}))
            } else {
                ResponseTemplate::new(400)
            }
        })
        .mount(&runner)
        .await;
    install_runner(&fx, &runner);
    let url = format!("/api/v0/agents/{id}/environment");
    assert_eq!(
        fx.send(Some(&fx.alice), Method::PUT, &url, None).await.0,
        StatusCode::OK
    );
    let (status, view) = fx
        .send(
            Some(&fx.alice),
            Method::POST,
            &format!("{url}/suspend"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["runtime"]["state"], "suspended");
    assert_eq!(view["state"], "ready");
    let suspends = runner_calls(&runner, "/environment")
        .await
        .into_iter()
        .filter(|call| call["operation"] == "suspend")
        .collect::<Vec<_>>();
    assert_eq!(suspends.len(), 1);
    assert_eq!(suspends[0]["workspace"]["agent_id"], id);
}

#[tokio::test]
async fn delete_removes_the_row_after_the_runner_confirms() {
    let fx = fixture().await;
    let id = permitted_agent(&fx).await;
    let runner = environment_runner(true).await;
    Mock::given(method("POST"))
        .and(path("/environment"))
        .and(body_json(json!({
            "workspace":{"owner_user_id":"alice","agent_id":id},
            "operation":"ensure"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"state":"provisioning"})))
        .up_to_n_times(1)
        .mount(&runner)
        .await;
    Mock::given(method("POST"))
        .and(path("/environment"))
        .and(body_json(json!({
            "workspace":{"owner_user_id":"alice","agent_id":id},
            "operation":"delete"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"state":"absent"})))
        .mount(&runner)
        .await;
    install_runner(&fx, &runner);
    let url = format!("/api/v0/agents/{id}/environment");
    assert_eq!(
        fx.send(Some(&fx.alice), Method::PUT, &url, None).await.0,
        StatusCode::OK
    );
    let (status, body) = fx.send(Some(&fx.alice), Method::DELETE, &url, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let deletes = runner_calls(&runner, "/environment")
        .await
        .into_iter()
        .filter(|call| call["operation"] == "delete")
        .collect::<Vec<_>>();
    assert_eq!(deletes.len(), 1);
    // The row is gone and the deletion is recorded.
    let (_, view) = fx.get(&fx.alice, &url).await;
    assert_eq!(view["enabled"], false);
    assert!(view["state"].is_null());
    let kinds: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM agent_audit WHERE principal_id = ? ORDER BY seq")
            .bind(&id)
            .fetch_all(&fx.state.db)
            .await
            .unwrap();
    assert!(kinds.iter().any(|kind| kind == "agent_environment_deleted"));
}

#[tokio::test]
async fn a_failed_deletion_keeps_the_row_and_reports_the_envelope() {
    let fx = fixture().await;
    let id = permitted_agent(&fx).await;
    let runner = environment_runner(true).await;
    Mock::given(method("POST"))
        .and(path("/environment"))
        .and(body_json(json!({
            "workspace":{"owner_user_id":"alice","agent_id":id},
            "operation":"ensure"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"state":"provisioning"})))
        .up_to_n_times(1)
        .mount(&runner)
        .await;
    Mock::given(method("POST"))
        .and(path("/environment"))
        .and(body_json(json!({
            "workspace":{"owner_user_id":"alice","agent_id":id},
            "operation":"delete"
        })))
        .respond_with(ResponseTemplate::new(503).set_body_string("ate unreachable"))
        .mount(&runner)
        .await;
    install_runner(&fx, &runner);
    let url = format!("/api/v0/agents/{id}/environment");
    assert_eq!(
        fx.send(Some(&fx.alice), Method::PUT, &url, None).await.0,
        StatusCode::OK
    );
    let (status, body) = fx.send(Some(&fx.alice), Method::DELETE, &url, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "environment_unavailable");
    // The environment is still there (the actor was not confirmed deleted), so
    // the row survives at failed for the owner to retry.
    let (_, view) = fx.get(&fx.alice, &url).await;
    assert_eq!(view["enabled"], true);
    assert_eq!(view["state"], "failed");
}

#[tokio::test]
async fn get_reports_a_live_status_only_for_a_permitted_enabled_environment() {
    let fx = fixture().await;
    let id = permitted_agent(&fx).await;
    let runner = environment_runner(true).await;
    Mock::given(method("POST"))
        .and(path("/environment"))
        .respond_with(|request: &wiremock::Request| {
            let body = String::from_utf8_lossy(&request.body).to_string();
            if body.contains("\"ensure\"") {
                ResponseTemplate::new(200).set_body_json(json!({"state":"provisioning"}))
            } else if body.contains("\"status\"") {
                ResponseTemplate::new(200).set_body_json(json!({"state":"running"}))
            } else {
                ResponseTemplate::new(400)
            }
        })
        .mount(&runner)
        .await;
    install_runner(&fx, &runner);
    let url = format!("/api/v0/agents/{id}/environment");
    // Before enable: enabled false, no runtime, and a status call is NOT made.
    let (_, view) = fx.get(&fx.alice, &url).await;
    assert_eq!(view["enabled"], false);
    assert!(view["runtime"].is_null());
    assert_eq!(
        runner_calls(&runner, "/environment")
            .await
            .iter()
            .filter(|call| call["operation"] == "status")
            .count(),
        0
    );
    assert_eq!(
        fx.send(Some(&fx.alice), Method::PUT, &url, None).await.0,
        StatusCode::OK
    );
    // Enabled: a permitted caller's GET now carries the runner's live status.
    let (_, view) = fx.get(&fx.alice, &url).await;
    assert_eq!(view["enabled"], true);
    assert_eq!(view["runtime"]["state"], "running");
    assert!(view["reason"].is_null());

    // Revoking the permission hides the live status even though the row stays.
    gateway_groups::set_can_use_agent_environment(&fx.state.db, "managers", false)
        .await
        .unwrap();
    fx.state.reload_rbac().await;
    let (_, view) = fx.get(&fx.alice, &url).await;
    assert_eq!(view["permitted"], false);
    assert_eq!(view["enabled"], true);
    assert_eq!(view["state"], "ready");
    assert!(view["runtime"].is_null());
    assert!(view["reason"].is_string());
}
