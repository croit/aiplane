// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Routes match with or without a trailing slash.
//!
//! rama matches a trailing slash only where a route pattern allows one, so
//! `/api/v0/me/` would fall through to the SPA catch-all. Trimming it before
//! the router keeps every route reachable either way. Documentation pages
//! are the exception: they are directories served at `/docs/.../`, their
//! relative links depend on that slash, and the static handler redirects to
//! it, so trimming there would loop.

use std::convert::Infallible;

use rama::http::{Request, Response};
use rama::{Layer, Service};

#[derive(Clone, Copy, Debug, Default)]
pub struct TrailingSlashLayer;

impl<S> Layer<S> for TrailingSlashLayer {
    type Service = TrailingSlash<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TrailingSlash { inner }
    }

    fn into_layer(self, inner: S) -> Self::Service {
        TrailingSlash { inner }
    }
}

#[derive(Clone, Debug)]
pub struct TrailingSlash<S> {
    inner: S,
}

impl<S> Service<Request> for TrailingSlash<S>
where
    S: Service<Request, Output = Response, Error = Infallible>,
{
    type Output = Response;
    type Error = Infallible;

    async fn serve(&self, mut req: Request) -> Result<Self::Output, Self::Error> {
        if !is_documentation(&req.uri().path_or_root()) {
            req.uri_mut().path_mut().trim_trailing_slash();
        }
        self.inner.serve(req).await
    }
}

fn is_documentation(path: &str) -> bool {
    path == "/docs" || path.starts_with("/docs/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rama::http::Body;
    use rama::service::service_fn;

    async fn seen(uri: &str) -> String {
        let svc = TrailingSlashLayer.into_layer(service_fn(async |req: Request| {
            Ok::<_, Infallible>(Response::new(Body::from(req.uri().to_string())))
        }));
        let resp = svc
            .serve(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = session_core::chrome::read_body_to_bytes(resp.into_body())
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn trims_a_trailing_slash_and_keeps_the_query() {
        assert_eq!(seen("/api/v0/me/").await, "/api/v0/me");
        assert_eq!(
            seen("/api/v0/build/?lang=de").await,
            "/api/v0/build?lang=de"
        );
        assert_eq!(seen("/").await, "/");
    }

    #[tokio::test]
    async fn leaves_documentation_paths_alone() {
        assert_eq!(seen("/docs/").await, "/docs/");
        assert_eq!(seen("/docs/guide/chat/").await, "/docs/guide/chat/");
        assert_eq!(seen("/docs-private/").await, "/docs-private");
    }
}
