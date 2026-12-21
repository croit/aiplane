// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Sends a request to an environment's agent program through the ate router.

use anyhow::anyhow;
use rama::graceful::WeakScope;
use rama::http::client::EasyHttpWebClient;
use rama::http::client::{HttpClientService, MaybeForwardedConnection, NoProxyConnection};
use rama::http::layer::alt_svc::AltSvc;
use rama::http::{Body, Method, Request, header};
use rama::net::client::EstablishedClientConnection;
use rama::net::uri::Uri;
use rama::service::Service;
use rama::tls::client::TlsClientConfig;
use shared::sandbox::MAX_RUN_REQUEST_BYTES;

use super::{EnvironmentError, ForwardedRequest, ForwardedResponse};
use crate::server::{BodyLimit, read_body_capped};

/// The most the runner reads of one answer from an agent program: as much as
/// a run request, which already holds the gateway's staging budget with its
/// files base64-inflated.
const MAX_FORWARDED_BYTES: usize = MAX_RUN_REQUEST_BYTES;

/// The runner's HTTP client: TCP, then TLS when the URL is `https://`, then
/// HTTP/1.1 or HTTP/2 as negotiated. Each request opens its own connection.
pub(crate) type Http = EasyHttpWebClient<
    Body,
    EstablishedClientConnection<
        AltSvc<MaybeForwardedConnection<HttpClientService<Body>, NoProxyConnection>>,
        Request<Body>,
    >,
    (),
>;

/// Builds the runner's HTTP client. `tls` is how it verifies servers, and it
/// negotiates the HTTP version with them.
pub(crate) fn http_client(tls: TlsClientConfig) -> Http {
    EasyHttpWebClient::connector_builder(WeakScope::detached())
        .with_default_tcp_connector()
        .with_default_dns_connector()
        .without_proxy_support()
        .with_tls_support_using_rustls(tls)
        .with_default_http_connector()
        .without_connection_pool()
        .build_client()
}

/// Sends requests to agent programs through the ate router.
pub(crate) struct Router {
    client: Http,
    base: Uri,
    atespace: String,
    max_answer: usize,
}

impl Router {
    pub(crate) fn new(client: Http, base: Uri, atespace: &str) -> Self {
        Self {
            client,
            base,
            atespace: atespace.to_owned(),
            max_answer: MAX_FORWARDED_BYTES,
        }
    }

    /// Sends `request` to the agent program of the actor named `actor`.
    pub(crate) async fn forward(
        &self,
        actor: &str,
        request: ForwardedRequest,
    ) -> Result<ForwardedResponse, EnvironmentError> {
        let path = request.path;
        let uri = format!("{}{}", self.base.to_string().trim_end_matches('/'), path)
            .parse::<Uri>()
            .map_err(|_| anyhow!("ATE_ROUTER_URL with {path} appended is not a URL"))?;
        let http = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header("ate-target-actor", format!("{}/{}", self.atespace, actor))
            .body(Body::from(request.body))
            .map_err(|error| anyhow!("building the request for the agent environment: {error}"))?;

        // The limit covers the whole exchange, the answer's body included.
        let max_answer = self.max_answer;
        let exchange = async {
            let response = self.client.serve(http).await.map_err(|error| {
                anyhow::Error::from(error).context(format!(
                    "the ate router could not be reached for {path}; check ATE_ROUTER_URL and ATE_CA_FILE"
                ))
            })?;
            let status = response.status();
            let content_type = response.headers().get(header::CONTENT_TYPE).cloned();
            // A client error is the agent program's answer, so it is passed
            // through unchanged. Only a transport failure and a 5xx are
            // runner-level failures (502).
            if status.is_server_error() {
                tracing::warn!(
                    status = status.as_u16(),
                    path,
                    "an agent environment answered with a server error"
                );
                return Err(EnvironmentError::Upstream(status, path));
            }
            let declared = response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            let body = read_body_capped(response.into_body(), declared, max_answer)
                .await
                .map_err(|limit| match limit {
                    BodyLimit::TooLarge => anyhow!(
                        "the agent environment's answer to {path} is larger than {max_answer} bytes"
                    ),
                    BodyLimit::Failed(error) => {
                        anyhow!("reading the agent environment's answer to {path}: {error}")
                    }
                })?;
            Ok(ForwardedResponse {
                status,
                content_type,
                body,
            })
        };
        tokio::time::timeout(request.timeout, exchange)
            .await
            .map_err(|_| {
                anyhow!(
                    "the agent environment did not answer {path} within {:?}",
                    request.timeout
                )
            })?
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use rama::http::{HeaderValue, StatusCode};
    use rama::tls::client::TlsClientConfig;
    use wiremock::matchers::{body_bytes, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ACTOR: &str = "env-12345678-1234-4234-8234-123456789abc";

    async fn router(server: &MockServer, limit: usize) -> Router {
        let mut router = Router::new(
            http_client(TlsClientConfig::new()),
            server.uri().parse().unwrap(),
            "aiplane",
        );
        router.max_answer = limit;
        router
    }

    fn request(body: &[u8]) -> ForwardedRequest {
        ForwardedRequest {
            path: "/run",
            body: body.to_vec(),
            timeout: Duration::from_secs(10),
        }
    }

    #[tokio::test]
    async fn a_request_reaches_the_actor_program_unchanged_and_its_answer_is_passed_on() {
        let server = MockServer::start().await;
        // Deliberately not re-serialised JSON: the gateway's bytes must arrive as they are.
        let body = br#"{ "language":"python" , "code":"print(1)", "files":[] }"#;
        let answer = br#"{"exit_code":0,"stdout":"1\n"}"#;
        Mock::given(method("POST"))
            .and(path("/run"))
            .and(header("ate-target-actor", format!("aiplane/{ACTOR}")))
            .and(header("content-type", "application/json"))
            .and(body_bytes(body.to_vec()))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_bytes(answer.to_vec()),
            )
            .expect(1)
            .mount(&server)
            .await;

        let response = router(&server, 4096)
            .await
            .forward(ACTOR, request(body))
            .await
            .unwrap();

        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(
            response.content_type,
            Some(HeaderValue::from_static("application/json"))
        );
        assert_eq!(response.body, answer);
        server.verify().await;
    }

    #[tokio::test]
    async fn a_workspace_request_targets_the_workspace_path() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/workspace"))
            .and(header("ate-target-actor", format!("aiplane/{ACTOR}")))
            .and(body_bytes(
                br#"{"kind":"list","path":"","after":null}"#.to_vec(),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let response = router(&server, 4096)
            .await
            .forward(
                ACTOR,
                ForwardedRequest {
                    path: "/workspace",
                    body: br#"{"kind":"list","path":"","after":null}"#.to_vec(),
                    timeout: Duration::from_secs(10),
                },
            )
            .await
            .unwrap();

        assert_eq!(response.status, StatusCode::NO_CONTENT);
        assert_eq!(response.content_type, None);
        assert!(response.body.is_empty());
        server.verify().await;
    }

    #[tokio::test]
    async fn an_error_status_is_reported_without_the_answer_that_came_with_it() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(503).set_body_string("internal detail of the router"),
            )
            .mount(&server)
            .await;

        let error = router(&server, 4096)
            .await
            .forward(ACTOR, request(b"{}"))
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            EnvironmentError::Upstream(StatusCode::SERVICE_UNAVAILABLE, "/run")
        ));
        assert_eq!(
            error.to_string(),
            "the agent environment answered HTTP 503 Service Unavailable for /run"
        );
        assert!(!error.to_string().contains("internal detail"));
    }

    #[tokio::test]
    async fn a_client_error_is_passed_through_with_its_status_content_type_and_body() {
        let server = MockServer::start().await;
        let answer = br#"{"error":{"message":"the actor is gone","type":"invalid_request_error","code":"not_found"}}"#;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(404)
                    .insert_header("content-type", "application/json")
                    .set_body_bytes(answer.to_vec()),
            )
            .mount(&server)
            .await;

        let response = router(&server, 1024)
            .await
            .forward(ACTOR, request(b"{}"))
            .await
            .unwrap();

        assert_eq!(response.status, StatusCode::NOT_FOUND);
        assert_eq!(
            response.content_type,
            Some(HeaderValue::from_static("application/json"))
        );
        assert_eq!(response.body, answer);
        server.verify().await;
    }

    #[tokio::test]
    async fn a_conflict_error_is_passed_through_too() {
        let server = MockServer::start().await;
        let answer = br#"{"error":{"message":"the actor belongs to another owner","type":"invalid_request_error","code":"conflict"}}"#;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(409)
                    .insert_header("content-type", "application/json")
                    .set_body_bytes(answer.to_vec()),
            )
            .mount(&server)
            .await;

        let response = router(&server, 1024)
            .await
            .forward(ACTOR, request(b"{}"))
            .await
            .unwrap();

        assert_eq!(response.status, StatusCode::CONFLICT);
        assert_eq!(
            response.content_type,
            Some(HeaderValue::from_static("application/json"))
        );
        assert_eq!(response.body, answer);
        server.verify().await;
    }

    #[tokio::test]
    async fn an_answer_over_the_limit_is_not_read() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; 2048]))
            .mount(&server)
            .await;

        let error = router(&server, 1024)
            .await
            .forward(ACTOR, request(b"{}"))
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("larger than 1024 bytes"),
            "{error}"
        );
        assert!(matches!(error, EnvironmentError::Backend(_)));
    }

    #[tokio::test]
    async fn a_router_that_does_not_answer_in_time_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
            .mount(&server)
            .await;

        let mut slow = request(b"{}");
        slow.timeout = Duration::from_millis(100);
        let error = router(&server, 4096)
            .await
            .forward(ACTOR, slow)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("within 100ms"), "{error}");
    }
}
