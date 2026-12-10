// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

use super::SandboxClient;
use aiplane_core::server::capped_read::{self, CappedReadError};
use shared::sandbox::{
    BrowserControlRequest, BrowserControlResponse, EnvironmentOperation, EnvironmentRequest,
    EnvironmentState, EnvironmentStatus, RunError, WorkspaceListResponse, WorkspaceOperation,
    WorkspaceRequest,
};
use std::sync::atomic::Ordering;

#[derive(Debug)]
pub enum WorkspaceReply {
    Listing(WorkspaceListResponse),
    File(Vec<u8>),
    Changed,
}

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceClientError {
    #[error("Persistent agent storage is unavailable. Check runner storage and retry.")]
    Unavailable,
    #[error(
        "The workspace operation conflicts with current storage or execution. Reload and retry when idle."
    )]
    Conflict,
    #[error("The workspace entry was not found. Reload the directory and try again.")]
    NotFound,
    #[error(
        "The workspace request or response exceeds its byte limit. Use a smaller file or directory."
    )]
    TooLarge,
    #[error("The workspace request is invalid. Check its path and operation before retrying.")]
    InvalidRequest,
    #[error("The workspace operation failed. Check runner availability and retry.")]
    Failed,
    /// The runner answered with an error envelope: the message is the
    /// runner's own reason, sanitized and length-capped.
    #[error("{0}")]
    RunnerMessage(String),
}

/// The most the runner's error-envelope message may be stored as: one
/// line of text.
const MAX_RUNNER_MESSAGE_CHARS: usize = 512;

/// The runner's error-envelope message for the row that stores it:
/// control characters become spaces, and the result is capped.
fn runner_message(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_RUNNER_MESSAGE_CHARS)
        .collect()
}

fn read_error(error: CappedReadError) -> WorkspaceClientError {
    match error {
        CappedReadError::TooLarge { .. } => WorkspaceClientError::TooLarge,
        _ => WorkspaceClientError::Failed,
    }
}

impl SandboxClient {
    pub async fn browser_control(
        &self,
        request: BrowserControlRequest,
    ) -> Result<BrowserControlResponse, WorkspaceClientError> {
        self.probe_capabilities().await;
        if !self.workspace.load(Ordering::Acquire) {
            return Err(WorkspaceClientError::Unavailable);
        }
        let response = self
            .http
            .post(format!(
                "{}/browser/control",
                self.cfg.runner_url.trim_end_matches('/')
            ))
            .json(&request)
            .send()
            .await
            .map_err(|_| WorkspaceClientError::Unavailable)?;
        let status = response.status();
        if !status.is_success() {
            capped_read::read_capped(response, 16 * 1024)
                .await
                .map_err(read_error)?;
            return Err(match status.as_u16() {
                400 => WorkspaceClientError::InvalidRequest,
                409 | 410 => WorkspaceClientError::Conflict,
                413 => WorkspaceClientError::TooLarge,
                503 | 502 => WorkspaceClientError::Unavailable,
                _ => WorkspaceClientError::Failed,
            });
        }
        capped_read::read_capped_json(response, 3 * 1024 * 1024)
            .await
            .map_err(read_error)
    }

    pub async fn workspace_operation(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceReply, WorkspaceClientError> {
        self.probe_capabilities().await;
        if !self.workspace.load(Ordering::Acquire) {
            return Err(WorkspaceClientError::Unavailable);
        }
        let response = self
            .http
            .post(format!(
                "{}/workspace",
                self.cfg.runner_url.trim_end_matches('/')
            ))
            .json(&request)
            .send()
            .await
            .map_err(|_| WorkspaceClientError::Unavailable)?;
        let status = response.status();
        if !status.is_success() {
            capped_read::read_capped(response, 16 * 1024)
                .await
                .map_err(read_error)?;
            return Err(match status.as_u16() {
                400 => WorkspaceClientError::InvalidRequest,
                404 => WorkspaceClientError::NotFound,
                409 => WorkspaceClientError::Conflict,
                413 => WorkspaceClientError::TooLarge,
                503 => WorkspaceClientError::Unavailable,
                _ => WorkspaceClientError::Failed,
            });
        }
        match request.operation {
            WorkspaceOperation::List { .. } if status == reqwest::StatusCode::OK => {
                capped_read::read_capped_json(response, 1024 * 1024)
                    .await
                    .map(WorkspaceReply::Listing)
                    .map_err(read_error)
            }
            WorkspaceOperation::Read { .. } if status == reqwest::StatusCode::OK => {
                capped_read::read_capped(response, shared::sandbox::STAGE_TOTAL_MAX_BYTES as u64)
                    .await
                    .map(WorkspaceReply::File)
                    .map_err(read_error)
            }
            WorkspaceOperation::Write { .. }
            | WorkspaceOperation::CreateFolder { .. }
            | WorkspaceOperation::Remove { .. }
            | WorkspaceOperation::Retire
                if status == reqwest::StatusCode::NO_CONTENT =>
            {
                Ok(WorkspaceReply::Changed)
            }
            _ => Err(WorkspaceClientError::Failed),
        }
    }

    /// Whether this runner can host persistent agent environments, as it
    /// reported on its latest health probe. `false` for an unreachable or
    /// environment-less runner, so the option is hidden rather than offered.
    pub async fn environment_available(&self) -> bool {
        self.probe_capabilities().await;
        self.environment.load(Ordering::Acquire)
    }

    /// Drive one environment operation on the runner (`POST /environment`).
    ///
    /// Refuses with [`WorkspaceClientError::Unavailable`] before the call when
    /// the runner is not configured for environments, mirroring
    /// [`Self::workspace_operation`]. A success answers an [`EnvironmentStatus`];
    /// an empty body (a `204` delete or suspend) synthesizes the state the
    /// operation leaves behind, so every success reads as a status.
    pub async fn environment(
        &self,
        operation: EnvironmentOperation,
        workspace: shared::sandbox::OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, WorkspaceClientError> {
        self.probe_capabilities().await;
        if !self.environment.load(Ordering::Acquire) {
            return Err(WorkspaceClientError::Unavailable);
        }
        let request = EnvironmentRequest {
            workspace,
            operation,
        };
        let response = self
            .http
            .post(format!(
                "{}/environment",
                self.cfg.runner_url.trim_end_matches('/')
            ))
            .json(&request)
            .send()
            .await
            .map_err(|_| WorkspaceClientError::Unavailable)?;
        let status = response.status();
        if !status.is_success() {
            let body = capped_read::read_capped(response, 16 * 1024)
                .await
                .map_err(read_error)?;
            // `410` means the agent's storage was retired, so the
            // environment is already gone: the caller treats that as a
            // completed deletion. A failure keeps the runner's own reason
            // from its error envelope; refusals keep their status mapping.
            return Err(match status.as_u16() {
                400 => WorkspaceClientError::InvalidRequest,
                404 | 410 => WorkspaceClientError::NotFound,
                409 => WorkspaceClientError::Conflict,
                413 => WorkspaceClientError::TooLarge,
                503 => WorkspaceClientError::Unavailable,
                _ => match serde_json::from_slice::<RunError>(&body) {
                    Ok(envelope) => {
                        WorkspaceClientError::RunnerMessage(runner_message(&envelope.error))
                    }
                    Err(_) => WorkspaceClientError::Failed,
                },
            });
        }
        let bytes = capped_read::read_capped(response, 64 * 1024)
            .await
            .map_err(read_error)?;
        if !bytes.is_empty() {
            return serde_json::from_slice::<EnvironmentStatus>(&bytes)
                .map_err(|_| WorkspaceClientError::Failed);
        }
        Ok(EnvironmentStatus {
            state: match operation {
                EnvironmentOperation::Ensure => EnvironmentState::Provisioning,
                EnvironmentOperation::Status => EnvironmentState::Absent,
                EnvironmentOperation::Suspend => EnvironmentState::Suspended,
                EnvironmentOperation::Delete => EnvironmentState::Absent,
            },
            error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tools::sandbox::SandboxClient;
    use aiplane_core::server::config::SandboxConfig;
    use shared::sandbox::{OwnedAgentWorkspace, WorkspaceOperation, WorkspaceRequest};
    use std::sync::Arc;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> Arc<SandboxClient> {
        SandboxClient::new(
            Arc::new(SandboxConfig {
                enabled: true,
                runner_url: server.uri(),
                timeout_secs: 2,
                max_artifact_bytes: 1024,
            }),
            crate::server::state::RuntimeSettings::new_handle("https://gateway.example"),
        )
    }

    fn request(operation: WorkspaceOperation) -> WorkspaceRequest {
        WorkspaceRequest {
            workspace: OwnedAgentWorkspace {
                owner_user_id: "owner".into(),
                agent_id: "00000000-0000-4000-8000-000000000001".into(),
            },
            operation,
            environment: false,
        }
    }

    fn list() -> WorkspaceRequest {
        request(WorkspaceOperation::List {
            path: "".into(),
            after: None,
        })
    }

    async fn healthy(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/healthz"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status":"ok", "workspace":true, "egress":false
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn workspace_client_requires_successful_explicit_healthy_storage_proof() {
        for (status, health) in [
            (500, serde_json::json!({"status":"ok","workspace":true})),
            (200, serde_json::json!({"status":"ok","workspace":false})),
            (200, serde_json::json!({"status":"ok"})),
            (
                200,
                serde_json::json!({"status":"starting","workspace":true}),
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/healthz"))
                .respond_with(ResponseTemplate::new(status).set_body_json(health))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/workspace"))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"entries":[],"next_cursor":null,"busy":false}),
                ))
                .mount(&server)
                .await;
            assert!(matches!(
                client(&server).workspace_operation(list()).await,
                Err(WorkspaceClientError::Unavailable)
            ));
        }
    }

    #[tokio::test]
    async fn workspace_client_refreshes_storage_proof_for_each_operation() {
        let server = MockServer::start().await;
        healthy(&server).await;
        Mock::given(method("POST"))
            .and(path("/workspace"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"entries":[],"next_cursor":null,"busy":false}),
                ),
            )
            .mount(&server)
            .await;
        let client = client(&server);
        assert!(matches!(
            client.workspace_operation(list()).await.unwrap(),
            WorkspaceReply::Listing(_)
        ));
        server.reset().await;
        assert!(matches!(
            client.workspace_operation(list()).await,
            Err(WorkspaceClientError::Unavailable)
        ));
    }

    #[tokio::test]
    async fn workspace_client_preserves_actual_listing_and_raw_file_bytes() {
        let server = MockServer::start().await;
        healthy(&server).await;
        let listing = serde_json::json!({"entries":[{"name":"notes.txt","kind":"file","size_bytes":3,"modified_at":null}],"next_cursor":"notes.txt","busy":true});
        Mock::given(method("POST"))
            .and(path("/workspace"))
            .respond_with(ResponseTemplate::new(200).set_body_json(listing.clone()))
            .mount(&server)
            .await;
        let WorkspaceReply::Listing(actual) =
            client(&server).workspace_operation(list()).await.unwrap()
        else {
            panic!("A listing request must return the actual listing");
        };
        assert_eq!(serde_json::to_value(actual).unwrap(), listing);
        server.reset().await;
        healthy(&server).await;
        let content = "A UTF-8 boundary: ß".as_bytes();
        Mock::given(method("POST"))
            .and(path("/workspace"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(content))
            .mount(&server)
            .await;
        let WorkspaceReply::File(actual) = client(&server)
            .workspace_operation(request(WorkspaceOperation::Read {
                path: "notes.txt".into(),
            }))
            .await
            .unwrap()
        else {
            panic!("A read request must return file bytes");
        };
        assert_eq!(actual, content);
    }

    #[tokio::test]
    async fn workspace_client_requires_no_content_for_every_mutation() {
        for operation in [
            WorkspaceOperation::Write {
                path: "notes.txt".into(),
                content_b64: "YQ==".into(),
            },
            WorkspaceOperation::CreateFolder {
                path: "project".into(),
            },
            WorkspaceOperation::Remove {
                path: "notes.txt".into(),
            },
            WorkspaceOperation::Retire,
        ] {
            let server = MockServer::start().await;
            healthy(&server).await;
            Mock::given(method("POST"))
                .and(path("/workspace"))
                .respond_with(ResponseTemplate::new(204))
                .mount(&server)
                .await;
            assert!(matches!(
                client(&server)
                    .workspace_operation(request(operation.clone()))
                    .await
                    .unwrap(),
                WorkspaceReply::Changed
            ));
            server.reset().await;
            healthy(&server).await;
            Mock::given(method("POST"))
                .and(path("/workspace"))
                .respond_with(ResponseTemplate::new(200).set_body_string("unexpected success"))
                .mount(&server)
                .await;
            assert!(matches!(
                client(&server)
                    .workspace_operation(request(operation))
                    .await,
                Err(WorkspaceClientError::Failed)
            ));
        }
    }

    #[tokio::test]
    async fn workspace_client_maps_refusals_without_exposing_runner_body_data() {
        for status in [400, 404, 409, 413, 503, 500] {
            let server = MockServer::start().await;
            healthy(&server).await;
            Mock::given(method("POST"))
                .and(path("/workspace"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_string("private-token /host/private/path"),
                )
                .mount(&server)
                .await;
            let error = client(&server)
                .workspace_operation(list())
                .await
                .unwrap_err();
            match status {
                400 => assert!(matches!(error, WorkspaceClientError::InvalidRequest)),
                404 => assert!(matches!(error, WorkspaceClientError::NotFound)),
                409 => assert!(matches!(error, WorkspaceClientError::Conflict)),
                413 => assert!(matches!(error, WorkspaceClientError::TooLarge)),
                503 => assert!(matches!(error, WorkspaceClientError::Unavailable)),
                _ => assert!(matches!(error, WorkspaceClientError::Failed)),
            }
            assert!(!error.to_string().contains("private-token"));
            assert!(!error.to_string().contains("/host/private/path"));
        }
    }

    #[tokio::test]
    async fn workspace_client_bounds_listing_and_error_responses() {
        for (status, cap) in [(200, 1024 * 1024), (409, 16 * 1024)] {
            let server = MockServer::start().await;
            healthy(&server).await;
            Mock::given(method("POST"))
                .and(path("/workspace"))
                .respond_with(ResponseTemplate::new(status).set_body_bytes(vec![b' '; cap + 1]))
                .mount(&server)
                .await;
            assert!(matches!(
                client(&server).workspace_operation(list()).await,
                Err(WorkspaceClientError::TooLarge)
            ));
        }
    }

    async fn bounded_peer(response: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            for reply in [
                b"HTTP/1.1 200 OK\r\nContent-Length: 32\r\nConnection: close\r\n\r\n{\"status\":\"ok\",\"workspace\":true}".to_vec(),
                response,
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 8192];
                let _ = stream.read(&mut request).await.unwrap();
                let _ = stream.write_all(&reply).await;
                let _ = stream.shutdown().await;
            }
        });
        (url, task)
    }

    fn peer_client(url: String) -> Arc<SandboxClient> {
        SandboxClient::new(
            Arc::new(SandboxConfig {
                enabled: true,
                runner_url: url,
                timeout_secs: 2,
                max_artifact_bytes: 1024,
            }),
            crate::server::state::RuntimeSettings::new_handle("https://gateway.example"),
        )
    }

    #[tokio::test]
    async fn workspace_client_refuses_oversized_declared_file_without_buffering_it() {
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            shared::sandbox::STAGE_TOTAL_MAX_BYTES + 1
        )
        .into_bytes();
        let (url, peer) = bounded_peer(response).await;
        assert!(matches!(
            peer_client(url)
                .workspace_operation(request(WorkspaceOperation::Read {
                    path: "notes.txt".into(),
                }))
                .await,
            Err(WorkspaceClientError::TooLarge)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(3), peer)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn workspace_client_bounds_chunked_listing_without_declared_length() {
        let mut response =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        for _ in 0..17 {
            response.extend_from_slice(b"10000\r\n");
            response.extend(std::iter::repeat_n(b' ', 65536));
            response.extend_from_slice(b"\r\n");
        }
        response.extend_from_slice(b"0\r\n\r\n");
        let (url, peer) = bounded_peer(response).await;
        assert!(matches!(
            peer_client(url).workspace_operation(list()).await,
            Err(WorkspaceClientError::TooLarge)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(3), peer)
            .await
            .unwrap()
            .unwrap();
    }

    async fn environment_healthy(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/healthz"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status":"ok","workspace":true,"egress":false,"environment":true
            })))
            .mount(server)
            .await;
    }

    fn owner() -> shared::sandbox::OwnedAgentWorkspace {
        request(WorkspaceOperation::Retire).workspace
    }

    #[tokio::test]
    async fn environment_call_reports_the_runners_status_and_sends_the_exact_request() {
        let server = MockServer::start().await;
        environment_healthy(&server).await;
        Mock::given(method("POST"))
            .and(path("/environment"))
            .and(body_json(serde_json::json!({
                "workspace":{"owner_user_id":"owner","agent_id":"00000000-0000-4000-8000-000000000001"},
                "operation":"suspend"
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"state":"suspended"})),
            )
            .mount(&server)
            .await;
        let status = client(&server)
            .environment(EnvironmentOperation::Suspend, owner())
            .await
            .unwrap();
        assert_eq!(status.state, EnvironmentState::Suspended);
    }

    #[tokio::test]
    async fn environment_call_synthesizes_a_status_from_an_empty_success() {
        let server = MockServer::start().await;
        environment_healthy(&server).await;
        Mock::given(method("POST"))
            .and(path("/environment"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let status = client(&server)
            .environment(EnvironmentOperation::Delete, owner())
            .await
            .unwrap();
        assert_eq!(status.state, EnvironmentState::Absent);
    }

    #[tokio::test]
    async fn environment_call_refuses_before_the_runner_without_an_environment_capability() {
        for health in [
            serde_json::json!({"status":"ok","workspace":true}),
            serde_json::json!({"status":"ok","workspace":true,"environment":false}),
            serde_json::json!({"status":"starting","workspace":true,"environment":true}),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/healthz"))
                .respond_with(ResponseTemplate::new(200).set_body_json(health))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/environment"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"state":"running"})),
                )
                .mount(&server)
                .await;
            assert!(matches!(
                client(&server)
                    .environment(EnvironmentOperation::Ensure, owner())
                    .await,
                Err(WorkspaceClientError::Unavailable)
            ));
        }
    }

    #[tokio::test]
    async fn environment_call_passes_the_runners_error_envelope_message_through() {
        let server = MockServer::start().await;
        environment_healthy(&server).await;
        // The runner's error envelope, as the runner's /environment
        // failure path writes it.
        Mock::given(method("POST"))
            .and(path("/environment"))
            .respond_with(
                ResponseTemplate::new(500)
                    .set_body_string(r#"{"error":"ate rejected the template"}"#),
            )
            .mount(&server)
            .await;
        let error = client(&server)
            .environment(EnvironmentOperation::Ensure, owner())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            WorkspaceClientError::RunnerMessage(ref message)
                if message == "ate rejected the template"
        ));
    }

    #[tokio::test]
    async fn environment_call_caps_and_sanitizes_the_runners_error_envelope_message() {
        let server = MockServer::start().await;
        environment_healthy(&server).await;
        let long = format!("{}\nsecond line", "y".repeat(600));
        let body = format!(r#"{{"error":{}}}"#, serde_json::json!(long));
        Mock::given(method("POST"))
            .and(path("/environment"))
            .respond_with(ResponseTemplate::new(500).set_body_string(body))
            .mount(&server)
            .await;
        let error = client(&server)
            .environment(EnvironmentOperation::Ensure, owner())
            .await
            .unwrap_err();
        match error {
            WorkspaceClientError::RunnerMessage(message) => {
                assert!(message.chars().count() <= 512);
                assert!(!message.contains('\n'));
            }
            other => panic!("expected the runner's message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn environment_call_maps_refusals_without_exposing_runner_body_data() {
        for (status, kind) in [
            (404, "not-found"),
            (409, "conflict"),
            (503, "unavailable"),
            (500, "failed"),
        ] {
            let server = MockServer::start().await;
            environment_healthy(&server).await;
            Mock::given(method("POST"))
                .and(path("/environment"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_string(format!("private-token {kind} /host/private/path")),
                )
                .mount(&server)
                .await;
            let error = client(&server)
                .environment(EnvironmentOperation::Ensure, owner())
                .await
                .unwrap_err();
            let message = error.to_string();
            assert!(!message.contains("private-token"));
            let actual = match error {
                WorkspaceClientError::NotFound => "not-found",
                WorkspaceClientError::Conflict => "conflict",
                WorkspaceClientError::Unavailable => "unavailable",
                WorkspaceClientError::Failed => "failed",
                WorkspaceClientError::TooLarge => "too-large",
                WorkspaceClientError::InvalidRequest => "invalid",
                WorkspaceClientError::RunnerMessage(_) => "runner-message",
            };
            assert_eq!(actual, kind);
        }
    }
}
