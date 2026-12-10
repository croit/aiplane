// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! HTTP surface of the runner, built on the same rama stack as the
//! gateway. The routes:
//!   - `GET    /healthz`        — liveness/readiness for the Quadlet + gateway.
//!   - `POST   /run`            — execute one [`RunRequest`], return a [`RunResponse`].
//!     The body is read up to [`MAX_RUN_REQUEST_BYTES`] and refused with
//!     `413` past it, so not even the gateway can make the runner buffer
//!     without bound. A request scoped to an agent environment is forwarded
//!     to the environment instead.
//!   - `POST   /workspace`      — the files of an agent's persistent storage;
//!     forwarded to the environment for a request that asks for one.
//!   - `POST   /environment`    — create, inspect, checkpoint or delete an
//!     agent's environment.
//!   - `DELETE /container/{id}` — release a kept-alive (leased) container.
//!
//! There is no auth here by design: the runner must be reachable **only**
//! from the gateway over an internal network (and, when remote, fronted by
//! mTLS). It executes arbitrary code — exposing it publicly is RCE-as-a-
//! service. The deployment (Quadlet network + firewall) is the boundary.

use std::sync::Arc;
use std::time::Duration;

use rama::futures::StreamExt;
use rama::http::layer::error_handling::ErrorHandlerLayer;
use rama::http::server::HttpServer;
use rama::http::service::web::Router;
use rama::http::service::web::extract::{Path, State};
use rama::http::service::web::response::{IntoResponse, Json};
use rama::http::{Body, Request, Response, StatusCode, header};
use rama::layer::{ArcLayer, Layer};
use rama::net::address::SocketAddress;
use shared::sandbox::{
    BrowserControlRequest, EnvironmentRequest, MAX_RUN_REQUEST_BYTES, OwnedAgentWorkspace,
    RunError, RunRequest, RunnerHealth, STAGE_TOTAL_MAX_BYTES, WorkspaceOperation,
    WorkspaceRequest,
};

use crate::environment::{EnvironmentError, EnvironmentRuntime, Environments, ForwardedRequest};
use crate::pool::{Pool, RunnerError};
use crate::workspace::WorkspaceError;

#[cfg(test)]
mod environment_tests;
#[cfg(test)]
mod workspace_tests;

/// The largest `POST /environment` body the runner reads. The request names
/// an agent and an operation; anything larger is not one.
const MAX_ENVIRONMENT_REQUEST_BYTES: usize = 8 * 1024;

/// Time an environment's agent program has to answer a workspace operation.
const WORKSPACE_FORWARD_TIMEOUT: Duration = Duration::from_secs(30);

/// Time added to a run's own wall-clock budget before the runner stops
/// waiting for the environment that executes it.
const RUN_FORWARD_MARGIN: Duration = Duration::from_secs(15);

/// Shared handler state. The pool already carries its own `Arc<Config>`,
/// so the handlers only need the pool, beside the agent environments.
pub struct RunnerState {
    pub pool: Arc<Pool>,
    pub environments: Environments,
}

pub fn router(state: Arc<RunnerState>) -> Router<Arc<RunnerState>> {
    Router::new_with_state(state)
        // `/healthz` doubles as the capability probe: the gateway reads
        // `egress` at boot and stops advertising the network-dependent tools
        // when this runner has no egress wired, instead of offering the model
        // a tool whose every call must fail. See `RunnerHealth`.
        .with_get("/healthz", healthz)
        .with_post("/run", run)
        .with_post("/workspace", workspace)
        .with_post("/environment", environment)
        .with_post("/browser/control", browser_control)
        .with_delete("/container/{id}", release_container)
}

/// GET /healthz — liveness plus the runner's capabilities.
async fn healthz(State(state): State<Arc<RunnerState>>) -> Json<RunnerHealth> {
    Json(RunnerHealth {
        status: "ok".into(),
        egress: Some(state.pool.config().egress_available()),
        workspace: Some(state.pool.workspace_available()),
        environment: Some(state.environments.available()),
    })
}

async fn release_container(
    State(state): State<Arc<RunnerState>>,
    Path(id): Path<String>,
) -> Response {
    match state.pool.release_container(&id).await {
        Ok(()) => (StatusCode::NO_CONTENT, ()).into_response(),
        Err(RunnerError::Busy) => err(
            StatusCode::CONFLICT,
            "The container is busy; retry release after its active operation finishes.",
        ),
        Err(error) => {
            tracing::warn!(container = %id, error = %error, "container release not confirmed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "Container removal could not be confirmed; retry release. The runner retains it for cleanup.",
            )
        }
    }
}

/// POST /run — decode the request, execute it, return the result. A request
/// scoped to an agent environment is forwarded to the environment's agent
/// program with the bytes the gateway sent.
async fn run(State(state): State<Arc<RunnerState>>, req: Request) -> Response {
    let bytes = match read_capped(req, MAX_RUN_REQUEST_BYTES).await {
        Ok(b) => b,
        Err(refusal) => return refusal,
    };
    let request: RunRequest = match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                &format!("body is not a RunRequest: {e}"),
            );
        }
    };
    if let Some(scope) = request.workspace.as_ref().filter(|scope| scope.environment) {
        let runtime = match runtime(&state) {
            Ok(runtime) => runtime,
            Err(refusal) => return refusal,
        };
        let timeout =
            state.pool.config().effective_timeout(request.timeout_secs) + RUN_FORWARD_MARGIN;
        return forward_to(runtime, &scope.workspace, "/run", bytes, timeout).await;
    }
    if !state.pool.config().runs_containers() {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::backend::NO_CONTAINERS,
        );
    }

    match state.pool.run(&request).await {
        Ok(resp) => json_ok(&resp),
        Err(error) => runner_failure(error),
    }
}

async fn workspace(State(state): State<Arc<RunnerState>>, req: Request) -> Response {
    let bytes = match read_capped(req, MAX_RUN_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(refusal) => return refusal,
    };
    let request: WorkspaceRequest = match serde_json::from_slice(&bytes) {
        Ok(request) => request,
        Err(_) => {
            return err(
                StatusCode::BAD_REQUEST,
                "The workspace request is invalid. Supply the trusted agent identity and a supported file operation.",
            );
        }
    };
    if request.environment {
        let runtime = match runtime(&state) {
            Ok(runtime) => runtime,
            Err(refusal) => return refusal,
        };
        if matches!(request.operation, WorkspaceOperation::Retire) {
            return err(
                StatusCode::BAD_REQUEST,
                "Retiring an agent's storage is a storage operation of the runner; send it for the runner's storage, not for an environment.",
            );
        }
        // The agent program serves the operation itself; the identity stays here.
        return match serde_json::to_vec(&request.operation) {
            Ok(operation) => {
                forward_to(
                    runtime,
                    &request.workspace,
                    "/workspace",
                    operation,
                    WORKSPACE_FORWARD_TIMEOUT,
                )
                .await
            }
            Err(e) => err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("serialising the workspace operation: {e}"),
            ),
        };
    }
    if matches!(request.operation, WorkspaceOperation::Retire) {
        return match state.pool.retire_workspace(&request.workspace).await {
            Ok(true) => (StatusCode::NO_CONTENT, ()).into_response(),
            Ok(false) | Err(RunnerError::Busy) => err(
                StatusCode::CONFLICT,
                "Agent storage retirement is pending. Retry after container teardown or the next bounded cleanup pass.",
            ),
            Err(error) => runner_failure(error),
        };
    }
    let result = tokio::task::spawn_blocking(move || {
        let mutating = matches!(
            &request.operation,
            WorkspaceOperation::Write { .. }
                | WorkspaceOperation::CreateFolder { .. }
                | WorkspaceOperation::Remove { .. }
        );
        state
            .pool
            .workspace_operation(&request.workspace, mutating, |files, busy| {
                match request.operation {
                    WorkspaceOperation::List { path, after } => {
                        Ok(json_ok(&shared::sandbox::WorkspaceListResponse {
                            listing: files.list(&path, after.as_deref())?,
                            busy,
                        }))
                    }
                    WorkspaceOperation::Read { path } => Ok((
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/octet-stream")],
                        files.read(&path)?,
                    )
                        .into_response()),
                    WorkspaceOperation::Write { path, content_b64 } => {
                        if content_b64.len() > STAGE_TOTAL_MAX_BYTES.div_ceil(3) * 4 {
                            return Err(crate::workspace::WorkspaceError::FileTooLarge);
                        }
                        let bytes = shared::b64::decode(&content_b64).map_err(|_| {
                            crate::workspace::WorkspaceError::InvalidPath("invalid file base64")
                        })?;
                        files.write(&path, &bytes)?;
                        Ok((StatusCode::NO_CONTENT, ()).into_response())
                    }
                    WorkspaceOperation::CreateFolder { path } => {
                        files.mkdir(&path)?;
                        Ok((StatusCode::NO_CONTENT, ()).into_response())
                    }
                    WorkspaceOperation::Remove { path } => {
                        files.remove(&path)?;
                        Ok((StatusCode::NO_CONTENT, ()).into_response())
                    }
                    // Retire is routed through `retire_workspace` above.
                    WorkspaceOperation::Retire => {
                        Err(crate::workspace::WorkspaceError::InvalidPath(
                            "retirement requires the checked lifecycle operation",
                        ))
                    }
                }
            })
    })
    .await;
    match result {
        Ok(Ok(response)) => response,
        Ok(Err(RunnerError::Busy)) => err(
            StatusCode::CONFLICT,
            "The agent computer is in use. Finish or stop its current turn and wait for confirmed container removal before changing files.",
        ),
        Ok(Err(error)) => runner_failure(error),
        Err(_) => err(
            StatusCode::SERVICE_UNAVAILABLE,
            "The workspace operation could not finish. Retry after checking runner storage.",
        ),
    }
}

/// POST /environment — one lifecycle operation on an agent's environment.
async fn environment(State(state): State<Arc<RunnerState>>, req: Request) -> Response {
    let bytes = match read_capped(req, MAX_ENVIRONMENT_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(refusal) => return refusal,
    };
    let request: EnvironmentRequest = match serde_json::from_slice(&bytes) {
        Ok(request) => request,
        Err(_) => {
            return err(
                StatusCode::BAD_REQUEST,
                "The environment request is invalid. Supply the trusted agent identity and a supported operation.",
            );
        }
    };
    let runtime = match runtime(&state) {
        Ok(runtime) => runtime,
        Err(refusal) => return refusal,
    };
    match runtime.operate(&request.workspace, request.operation).await {
        Ok(status) => json_ok(&status),
        Err(error) => environment_failure(error),
    }
}

/// The runner's environment runtime, or the `503` for a runner that hosts
/// none: the answer to any request that asks for an environment.
fn runtime(state: &Arc<RunnerState>) -> Result<&Arc<dyn EnvironmentRuntime>, Response> {
    match &state.environments {
        Environments::Available(runtime) => Ok(runtime),
        Environments::Unavailable(reason) => Err(err(StatusCode::SERVICE_UNAVAILABLE, reason)),
    }
}

/// Sends one request for an agent environment to its agent program and passes
/// the answer on: status, content type and body.
async fn forward_to(
    runtime: &Arc<dyn EnvironmentRuntime>,
    agent: &OwnedAgentWorkspace,
    path: &'static str,
    body: Vec<u8>,
    timeout: Duration,
) -> Response {
    match runtime
        .forward(
            agent,
            ForwardedRequest {
                path,
                body,
                timeout,
            },
        )
        .await
    {
        Ok(answer) => {
            let mut response = Response::new(Body::from(answer.body));
            *response.status_mut() = answer.status;
            if let Some(content_type) = answer.content_type {
                response
                    .headers_mut()
                    .insert(header::CONTENT_TYPE, content_type);
            }
            response
        }
        Err(error) => environment_failure(error),
    }
}

/// An environment failure in the error envelope, with the status the gateway
/// can act on: the request was wrong, conflicts with the owner, names
/// something absent, or the environment and what surrounds it failed.
fn environment_failure(error: EnvironmentError) -> Response {
    let status = match &error {
        EnvironmentError::InvalidIdentity => StatusCode::BAD_REQUEST,
        EnvironmentError::Owner(WorkspaceError::OwnerMismatch) => StatusCode::CONFLICT,
        EnvironmentError::Owner(WorkspaceError::Retired) => StatusCode::GONE,
        EnvironmentError::Owner(_) => StatusCode::SERVICE_UNAVAILABLE,
        EnvironmentError::NotFound => StatusCode::NOT_FOUND,
        EnvironmentError::NotRunning(_) => StatusCode::SERVICE_UNAVAILABLE,
        EnvironmentError::Crashed(_)
        | EnvironmentError::Upstream(..)
        | EnvironmentError::Backend(_) => StatusCode::BAD_GATEWAY,
    };
    let message = error.describe();
    if status.is_server_error() {
        tracing::warn!(error = %message, "agent environment request failed");
    }
    err(status, &message)
}

async fn browser_control(State(state): State<Arc<RunnerState>>, req: Request) -> Response {
    let bytes = match read_capped(req, 8 * 1024).await {
        Ok(bytes) => bytes,
        Err(refusal) => return refusal,
    };
    let request: BrowserControlRequest = match serde_json::from_slice(&bytes) {
        Ok(request) => request,
        Err(_) => {
            return err(
                StatusCode::BAD_REQUEST,
                "The browser handover request is invalid.",
            );
        }
    };
    match state.pool.browser_control(&request).await {
        Ok(response) => json_ok(&response),
        Err(error) => runner_failure(error),
    }
}

fn runner_failure(error: RunnerError) -> Response {
    match error {
        RunnerError::Busy => err(StatusCode::SERVICE_UNAVAILABLE, "sandbox at capacity"),
        RunnerError::BrowserUnavailable => err(
            StatusCode::GONE,
            "The agent browser handover is no longer available. Start a new browser session.",
        ),
        RunnerError::NetworkUnavailable => err(
            StatusCode::BAD_REQUEST,
            "network egress requested but not configured on this runner. Note: if you \
             wanted the network to install packages, don't — the sandbox image is fixed \
             and single-use; retry with network=false using only preinstalled tools",
        ),
        RunnerError::WorkspaceUnavailable => err(
            StatusCode::SERVICE_UNAVAILABLE,
            "Persistent agent storage is unavailable. Configure and verify the runner's persistent storage.",
        ),
        RunnerError::WorkspaceMismatch => err(
            StatusCode::CONFLICT,
            "The container does not belong to this agent, turn or purpose. Start a new authorized container.",
        ),
        RunnerError::Workspace(error) => {
            let status = match &error {
                crate::workspace::WorkspaceError::FileTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
                crate::workspace::WorkspaceError::InvalidPath(_) => StatusCode::BAD_REQUEST,
                crate::workspace::WorkspaceError::OwnerMismatch
                | crate::workspace::WorkspaceError::UnsafeEntry => StatusCode::CONFLICT,
                crate::workspace::WorkspaceError::Io(error)
                    if error.kind() == std::io::ErrorKind::NotFound =>
                {
                    StatusCode::NOT_FOUND
                }
                crate::workspace::WorkspaceError::Io(error)
                    if error.raw_os_error().is_some_and(|code| {
                        [libc::EEXIST, libc::ENOTEMPTY, libc::ENOTDIR, libc::ELOOP].contains(&code)
                    }) =>
                {
                    StatusCode::CONFLICT
                }
                _ => StatusCode::SERVICE_UNAVAILABLE,
            };
            err(status, &error.to_string())
        }
        RunnerError::Backend(e) => {
            tracing::warn!(error = %e, "sandbox backend failed");
            err(StatusCode::BAD_GATEWAY, &format!("sandbox backend: {e}"))
        }
    }
}

/// The request body, or the refusal to answer with: `413` for a declared
/// length over `max` before anything is read, and the moment the running
/// total passes it otherwise. The runner sits outside the crate stack, so it
/// cannot use `session_core::chrome::read_body_capped`.
async fn read_capped(req: Request, max: usize) -> Result<Vec<u8>, Response> {
    let declared = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    read_body_capped(req.into_body(), declared, max)
        .await
        .map_err(|limit| match limit {
            BodyLimit::TooLarge => err(
                StatusCode::PAYLOAD_TOO_LARGE,
                &format!(
                    "the request body is larger than {max} bytes, the runner's limit; stage fewer \
                     or smaller files"
                ),
            ),
            BodyLimit::Failed(error) => err(
                StatusCode::BAD_REQUEST,
                &format!("reading request body: {error}"),
            ),
        })
}

/// Why a body was not read up to its limit.
#[derive(Debug)]
pub(crate) enum BodyLimit {
    TooLarge,
    /// The stream failed; the text is the stream's own error.
    Failed(String),
}

/// The bytes of `body`, read up to `max`: a declared length over `max` is
/// refused before anything is read, and a stream the moment its running total
/// passes it.
pub(crate) async fn read_body_capped(
    body: Body,
    declared: Option<u64>,
    max: usize,
) -> Result<Vec<u8>, BodyLimit> {
    if declared.is_some_and(|len| len > max as u64) {
        return Err(BodyLimit::TooLarge);
    }
    let mut bytes = Vec::new();
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| BodyLimit::Failed(error.to_string()))?;
        if bytes.len() + chunk.len() > max {
            return Err(BodyLimit::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn json_ok<T: serde::Serialize>(value: &T) -> Response {
    match serde_json::to_string(value) {
        Ok(s) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            s,
        )
            .into_response(),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("serialising response: {e}"),
        ),
    }
}

/// Error responses use the shared [`RunError`] envelope so the gateway
/// gets one predictable shape on every non-2xx.
fn err(status: StatusCode, message: &str) -> Response {
    let body = serde_json::to_string(&RunError {
        error: message.to_string(),
    })
    .unwrap_or_else(|_| "{\"error\":\"serialisation failed\"}".to_string());
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// Build the servable service (router + the layers that make rama's
/// `Router` clone-able and infallible), mirroring the gateway's `service`.
fn service(
    state: Arc<RunnerState>,
) -> impl rama::Service<Request, Output = Response, Error = std::convert::Infallible> + Clone {
    let router = router(state);
    (ArcLayer::new(), ErrorHandlerLayer::default()).into_layer(router)
}

pub async fn serve(state: Arc<RunnerState>, addr: SocketAddress) -> anyhow::Result<()> {
    HttpServer::default()
        .listen(addr, service(state))
        .await
        .map_err(|e| anyhow::anyhow!("rama listen: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::fake::FakeBackend;
    use crate::config::Config;
    use rama::Service;
    use rama::http::{Body, Method};

    fn state() -> Arc<RunnerState> {
        let pool = Pool::new(
            Arc::new(FakeBackend::default()),
            Arc::new(Config::for_test()),
        );
        Arc::new(RunnerState {
            pool,
            environments: Environments::unavailable(),
        })
    }

    #[tokio::test]
    async fn workspace_operations_report_unavailable_without_verified_storage() {
        let app = service(state());
        for operation in [
            serde_json::json!({"kind":"list","path":"","after":null}),
            serde_json::json!({"kind":"read","path":"file"}),
            serde_json::json!({"kind":"write","path":"file","content_b64":"YQ=="}),
            serde_json::json!({"kind":"create_folder","path":"folder"}),
            serde_json::json!({"kind":"remove","path":"file"}),
        ] {
            let response = app.serve(Request::builder()
                .method(Method::POST).uri("/workspace")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "workspace":{"owner_user_id":"person","agent_id":"12345678-1234-4234-8234-123456789abc"},
                    "operation":operation
                })).unwrap())).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    #[tokio::test]
    async fn a_runner_without_containers_refuses_a_run_outside_an_environment() {
        let mut config = Config::for_test();
        config.runtime = crate::backend::NO_CONTAINERS_RUNTIME.into();
        let app = service(Arc::new(RunnerState {
            pool: Pool::new(Arc::new(crate::backend::NoContainers), Arc::new(config)),
            environments: Environments::unavailable(),
        }));
        let body = serde_json::to_vec(&crate::backend::fake::req()).unwrap();
        let response = app
            .serve(
                Request::builder()
                    .method(Method::POST)
                    .uri("/run")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, body.len())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn checked_teardown_release_route_reports_failure_until_retry_confirms_absence() {
        let backend = Arc::new(FakeBackend::new());
        let pool = Pool::new(backend.clone(), Arc::new(Config::for_test()));
        let mut request = crate::backend::fake::req();
        request.keep_alive = true;
        let id = pool.run(&request).await.unwrap().container_id.unwrap();
        let app = service(Arc::new(RunnerState {
            pool,
            environments: Environments::unavailable(),
        }));
        backend
            .fail_destroy
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let response = app
            .serve(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/container/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(backend.live_count(), 1);
        backend
            .fail_destroy
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let response = app
            .serve(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/container/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(backend.live_count(), 0);
    }

    #[tokio::test]
    async fn a_declared_length_over_the_limit_is_refused_with_413() {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/run")
            .header(
                header::CONTENT_LENGTH,
                (shared::sandbox::MAX_RUN_REQUEST_BYTES + 1).to_string(),
            )
            .body(Body::from("{}"))
            .unwrap();
        let resp = service(state()).serve(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// A chunked body with no length: eight 1 KiB chunks against a 4 KiB
    /// cap. Finite, so a lost cap fails the assertion instead of buffering.
    fn chunked(chunks: usize) -> Request {
        let stream = rama::futures::stream::iter(
            (0..chunks).map(|_| Ok::<_, std::io::Error>(vec![b' '; 1024])),
        );
        Request::builder()
            .method(Method::POST)
            .uri("/run")
            .body(Body::from_stream(stream))
            .unwrap()
    }

    #[tokio::test]
    async fn a_body_without_a_length_is_cut_off_at_the_limit() {
        let refusal = read_capped(chunked(8), 4096).await.unwrap_err();
        assert_eq!(refusal.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn a_body_within_the_limit_is_read_whole() {
        assert_eq!(read_capped(chunked(4), 4096).await.unwrap().len(), 4096);
    }
}
