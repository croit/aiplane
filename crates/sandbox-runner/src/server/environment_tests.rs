// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

use std::sync::atomic::Ordering;
use std::time::Duration;

use super::workspace_tests::bytes;
use super::*;
use crate::backend::fake::{FakeBackend, req};
use crate::config::Config;
use crate::environment::fake::FakeEnvironment;
use crate::environment::router::{Router, http_client};
use crate::environment::{Environments, NOT_CONFIGURED, WITHOUT_WORK_ROOT};
use rama::Service;
use rama::http::{Body, Method};
use rama::net::tls::client::TlsClientConfig;
use shared::sandbox::{
    AgentWorkspaceScope, EnvironmentOperation, EnvironmentRequest, OwnedAgentWorkspace,
    RunnerHealth, WorkspaceOperation, WorkspacePurpose, WorkspaceRequest,
};
use wiremock::matchers::{body_bytes, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const AGENT: &str = "12345678-1234-4234-8234-123456789abc";
const ACTOR: &str = "env-12345678-1234-4234-8234-123456789abc";

struct Fixture {
    state: Arc<RunnerState>,
    runtime: Arc<FakeEnvironment>,
    router: MockServer,
    backend: Arc<FakeBackend>,
}

impl Fixture {
    /// A runner whose environments are the in-memory runtime, forwarding to a
    /// mock ate router.
    async fn available() -> Self {
        let router = MockServer::start().await;
        let forwarder = Router::new(
            http_client(TlsClientConfig::new()),
            router.uri().parse().unwrap(),
            "aiplane",
        );
        let runtime = Arc::new(FakeEnvironment::with_router(forwarder));
        let backend = Arc::new(FakeBackend::new());
        let state = Arc::new(RunnerState {
            pool: Pool::new(backend.clone(), Arc::new(Config::for_test())),
            environments: Environments::Available(runtime.clone()),
        });
        Self {
            state,
            runtime,
            router,
            backend,
        }
    }
}

/// A runner that hosts no environments, for `reason`.
fn unavailable(reason: &'static str) -> Arc<RunnerState> {
    Arc::new(RunnerState {
        pool: Pool::new(Arc::new(FakeBackend::new()), Arc::new(Config::for_test())),
        environments: Environments::Unavailable(reason),
    })
}

async fn send(
    state: &Arc<RunnerState>,
    method: Method,
    uri: &str,
    body: Vec<u8>,
) -> (StatusCode, Option<String>, Vec<u8>) {
    let response = service(state.clone())
        .serve(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    (status, content_type, bytes(response).await)
}

async fn health(state: &Arc<RunnerState>) -> (StatusCode, RunnerHealth) {
    let (status, _, body) = send(state, Method::GET, "/healthz", Vec::new()).await;
    (status, serde_json::from_slice(&body).unwrap())
}

fn environment_request(agent_id: &str, operation: EnvironmentOperation) -> Vec<u8> {
    serde_json::to_vec(&EnvironmentRequest {
        workspace: OwnedAgentWorkspace {
            owner_user_id: "person".into(),
            agent_id: agent_id.into(),
        },
        operation,
    })
    .unwrap()
}

/// A scoped run request. `environment` decides where the runner executes it.
fn scoped_run(environment: bool) -> Vec<u8> {
    serde_json::to_vec(&req_with_scope(environment)).unwrap()
}

fn req_with_scope(environment: bool) -> shared::sandbox::RunRequest {
    let mut run = req();
    run.timeout_secs = Some(120);
    run.workspace = Some(AgentWorkspaceScope {
        workspace: OwnedAgentWorkspace {
            owner_user_id: "person".into(),
            agent_id: AGENT.into(),
        },
        turn_id: "turn".into(),
        purpose: WorkspacePurpose::Workspace,
        environment,
    });
    run
}

fn workspace_request(environment: bool, operation: WorkspaceOperation) -> Vec<u8> {
    serde_json::to_vec(&WorkspaceRequest {
        workspace: OwnedAgentWorkspace {
            owner_user_id: "person".into(),
            agent_id: AGENT.into(),
        },
        operation,
        environment,
    })
    .unwrap()
}

fn error_envelope(body: &[u8]) -> String {
    serde_json::from_slice::<RunError>(body).unwrap().error
}

#[tokio::test]
async fn healthz_reports_whether_the_runner_hosts_environments() {
    let (status, reported) = health(&unavailable(NOT_CONFIGURED)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reported.environment, Some(false));
    assert_eq!(
        (
            reported.status.as_str(),
            reported.egress,
            reported.workspace
        ),
        ("ok", Some(false), Some(false))
    );

    let (status, reported) = health(&Fixture::available().await.state).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reported.environment, Some(true));
    assert_eq!(
        (reported.egress, reported.workspace),
        (Some(false), Some(false))
    );
}

#[tokio::test]
async fn environment_requests_on_a_runner_without_environments_are_refused_with_what_to_set() {
    for reason in [NOT_CONFIGURED, WITHOUT_WORK_ROOT] {
        let state = unavailable(reason);
        let (status, _, body) = send(
            &state,
            Method::POST,
            "/environment",
            environment_request(AGENT, EnvironmentOperation::Ensure),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error_envelope(&body), reason);

        let (status, _, body) = send(&state, Method::POST, "/run", scoped_run(true)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error_envelope(&body), reason);

        let (status, _, body) = send(
            &state,
            Method::POST,
            "/workspace",
            workspace_request(true, list()),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error_envelope(&body), reason);

        // Even for the operation a runner with environments would refuse.
        let (status, _, body) = send(
            &state,
            Method::POST,
            "/workspace",
            workspace_request(true, WorkspaceOperation::Retire),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error_envelope(&body), reason);
    }
}

fn list() -> WorkspaceOperation {
    WorkspaceOperation::List {
        path: String::new(),
        after: None,
    }
}

#[tokio::test]
async fn environment_operations_reach_the_runtime_and_report_the_state_it_returns() {
    let fixture = Fixture::available().await;
    let send_operation = |operation| {
        send(
            &fixture.state,
            Method::POST,
            "/environment",
            environment_request(AGENT, operation),
        )
    };
    use EnvironmentOperation::*;
    let (status, content_type, body) = send_operation(Status).await;
    assert_eq!(
        (status, content_type.as_deref()),
        (StatusCode::OK, Some("application/json"))
    );
    assert_eq!(body, br#"{"state":"absent"}"#);

    let (status, _, body) = send_operation(Ensure).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, br#"{"state":"running"}"#);
    let (.., body) = send_operation(Status).await;
    assert_eq!(body, br#"{"state":"running"}"#);
    let (.., body) = send_operation(Suspend).await;
    assert_eq!(body, br#"{"state":"suspended"}"#);
    let (.., body) = send_operation(Delete).await;
    assert_eq!(body, br#"{"state":"absent"}"#);
    assert_eq!(
        fixture.runtime.calls(),
        [
            ("status", ACTOR),
            ("ensure", ACTOR),
            ("status", ACTOR),
            ("suspend", ACTOR),
            ("delete", ACTOR),
        ]
        .map(|(call, actor)| (call, actor.to_owned()))
    );

    // Malformed, oversized and non-canonical requests never reach the runtime.
    for (body, expected) in [
        (b"{".to_vec(), StatusCode::BAD_REQUEST),
        (
            environment_request("../escape", Ensure),
            StatusCode::BAD_REQUEST,
        ),
        (vec![b' '; 8193], StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let (status, _, _) = send(&fixture.state, Method::POST, "/environment", body.clone()).await;
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
    }
    assert_eq!(fixture.runtime.calls().len(), 5);
}

#[tokio::test]
async fn a_run_for_an_environment_is_forwarded_as_it_came_and_the_answer_is_passed_on() {
    let fixture = Fixture::available().await;
    fixture.runtime.ensure(&identity()).await.unwrap();
    // Spacing the gateway would not produce: the bytes must arrive as they are.
    let body = String::from_utf8(scoped_run(true))
        .unwrap()
        .replace("\"code\":", "\"code\" : ")
        .into_bytes();
    let answer = br#"{"exit_code":0,"stdout":"hi\n","stderr":"","artifacts":[],"duration_ms":3,"timed_out":false}"#;
    Mock::given(method("POST"))
        .and(path("/run"))
        .and(header("ate-target-actor", format!("aiplane/{ACTOR}")))
        .and(body_bytes(body.clone()))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_bytes(answer.to_vec()),
        )
        .expect(1)
        .mount(&fixture.router)
        .await;

    let (status, content_type, answer_body) =
        send(&fixture.state, Method::POST, "/run", body).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert_eq!(answer_body, answer);
    fixture.router.verify().await;
    // The podman pool is not involved.
    assert_eq!(fixture.backend.execs.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture.runtime.forward_timeouts(),
        [Duration::from_secs(135)]
    );
}

/// The shared workspace operation fixture: one bare operation, exactly
/// what the runner forwards to the environment's `/workspace`.
fn workspace_operation_fixture() -> String {
    std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/workspace-operation.json"
    ))
    .unwrap()
}

#[tokio::test]
async fn the_forwarded_workspace_operation_is_the_shared_fixture_and_parses() {
    let fixture = workspace_operation_fixture();
    // The shared wire type is the parser for the bare operation: the
    // fixture must deserialize into a list operation.
    let operation: WorkspaceOperation = serde_json::from_str(&fixture).unwrap();
    assert_eq!(operation, list());
    // The runner serializes the operation it was given, so for this
    // fixture the forwarded body is the fixture's own text.
    assert_eq!(serde_json::to_vec(&operation).unwrap(), fixture.as_bytes());

    let environment = Fixture::available().await;
    environment.runtime.ensure(&identity()).await.unwrap();
    Mock::given(method("POST"))
        .and(path("/workspace"))
        .and(header("ate-target-actor", format!("aiplane/{ACTOR}")))
        .and(body_bytes(fixture.as_bytes().to_vec()))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_bytes(br#"{"entries":[],"next_cursor":null,"busy":false}"#.to_vec()),
        )
        .expect(1)
        .mount(&environment.router)
        .await;

    let (status, content_type, body) = send(
        &environment.state,
        Method::POST,
        "/workspace",
        workspace_request(true, operation),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert_eq!(body, br#"{"entries":[],"next_cursor":null,"busy":false}"#);
    environment.router.verify().await;
}

fn identity() -> OwnedAgentWorkspace {
    OwnedAgentWorkspace {
        owner_user_id: "person".into(),
        agent_id: AGENT.into(),
    }
}

#[tokio::test]
async fn a_workspace_request_for_an_environment_is_forwarded_as_the_bare_operation() {
    let fixture = Fixture::available().await;
    fixture.runtime.ensure(&identity()).await.unwrap();
    let listing = br#"{"entries":[],"next_cursor":null,"busy":false}"#;
    Mock::given(method("POST"))
        .and(path("/workspace"))
        .and(header("ate-target-actor", format!("aiplane/{ACTOR}")))
        .and(body_bytes(
            br#"{"kind":"list","path":"","after":null}"#.to_vec(),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_bytes(listing.to_vec()),
        )
        .expect(1)
        .mount(&fixture.router)
        .await;
    Mock::given(method("POST"))
        .and(path("/workspace"))
        .and(header("ate-target-actor", format!("aiplane/{ACTOR}")))
        .and(body_bytes(
            br#"{"kind":"read","path":"notes.txt"}"#.to_vec(),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/octet-stream")
                .set_body_bytes(b"original".to_vec()),
        )
        .expect(1)
        .mount(&fixture.router)
        .await;
    Mock::given(method("POST"))
        .and(path("/workspace"))
        .and(header("ate-target-actor", format!("aiplane/{ACTOR}")))
        .and(body_bytes(
            br#"{"kind":"create_folder","path":"project"}"#.to_vec(),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&fixture.router)
        .await;

    let (status, content_type, body) = send(
        &fixture.state,
        Method::POST,
        "/workspace",
        workspace_request(true, list()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert_eq!(body, listing);

    let (status, content_type, body) = send(
        &fixture.state,
        Method::POST,
        "/workspace",
        workspace_request(
            true,
            WorkspaceOperation::Read {
                path: "notes.txt".into(),
            },
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/octet-stream"));
    assert_eq!(body, b"original");

    let (status, content_type, body) = send(
        &fixture.state,
        Method::POST,
        "/workspace",
        workspace_request(
            true,
            WorkspaceOperation::CreateFolder {
                path: "project".into(),
            },
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!((content_type, body), (None, Vec::new()));

    fixture.router.verify().await;
    assert_eq!(
        fixture.runtime.forward_timeouts(),
        [
            Duration::from_secs(30),
            Duration::from_secs(30),
            Duration::from_secs(30)
        ]
    );
    assert_eq!(fixture.backend.execs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn retiring_an_agent_storage_is_never_forwarded_to_an_environment() {
    let fixture = Fixture::available().await;
    fixture.runtime.ensure(&identity()).await.unwrap();
    let (status, _, body) = send(
        &fixture.state,
        Method::POST,
        "/workspace",
        workspace_request(true, WorkspaceOperation::Retire),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error_envelope(&body).contains("storage operation"));
    assert_eq!(fixture.runtime.calls().len(), 1);
    assert_eq!(fixture.router.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn a_failed_forward_is_a_502_in_the_error_envelope_without_the_upstream_answer() {
    let fixture = Fixture::available().await;
    fixture.runtime.ensure(&identity()).await.unwrap();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_string("detail of the agent program"))
        .mount(&fixture.router)
        .await;

    let (status, _, body) = send(&fixture.state, Method::POST, "/run", scoped_run(true)).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let message = error_envelope(&body);
    assert_eq!(
        message,
        "the agent environment answered HTTP 500 Internal Server Error for /run"
    );
    assert!(!message.contains("detail of the agent program"));
}

#[tokio::test]
async fn requests_that_do_not_ask_for_an_environment_keep_the_container_path() {
    let fixture = Fixture::available().await;
    // A scope without the environment flag is the runner's persistent-storage path.
    let (status, _, _) = send(&fixture.state, Method::POST, "/run", scoped_run(false)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(fixture.runtime.calls().is_empty());

    // A workspace request without the flag is served from the runner's storage.
    let (status, _, _) = send(
        &fixture.state,
        Method::POST,
        "/workspace",
        workspace_request(false, list()),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // An ordinary run still executes in the pool.
    let (status, _, _) = send(
        &fixture.state,
        Method::POST,
        "/run",
        serde_json::to_vec(&req()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fixture.backend.execs.load(Ordering::SeqCst), 1);
    assert!(fixture.runtime.calls().is_empty());
    fixture.router.reset().await;
    assert_eq!(fixture.router.received_requests().await.unwrap().len(), 0);
}
