// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::OnceLock;
use std::time::Duration;

use aiplane_core::server::capped_read::{self, CappedReadError};
use aiplane_core::server::config::S3Config;
use hmac::{Hmac, KeyInit, Mac};
use jiff::Timestamp;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Method, Response, StatusCode};
use sha2::{Digest, Sha256};
use shared::hex::encode_lower;
use url::{Position, Url};

use super::chat_attachments::{AttachmentError, urlencode_path_segment};

pub(super) enum Operation<'a> {
    Upload { mime: &'a str, bytes: Vec<u8> },
    Copy { source: &'a str },
    Head,
    Get,
    Delete,
}

pub(super) async fn send(
    cfg: &S3Config,
    key: &str,
    operation: Operation<'_>,
) -> Result<Response, AttachmentError> {
    let access = cfg
        .access_key()
        .ok_or_else(|| AttachmentError::MissingCredential("chat.s3.access_key".into()))?;
    let secret = cfg
        .secret_key()
        .ok_or_else(|| AttachmentError::MissingCredential("chat.s3.secret_key".into()))?;
    let bucket = urlencode_path_segment(&cfg.bucket);
    let (method, extra_header, payload) = match operation {
        Operation::Upload { mime, bytes } => (
            Method::PUT,
            Some(("content-type", mime.trim().to_owned())),
            bytes,
        ),
        Operation::Copy { source } => (
            Method::PUT,
            Some((
                "x-amz-copy-source",
                format!("/{bucket}/{}", encode_path(source)),
            )),
            Vec::new(),
        ),
        Operation::Head => (Method::HEAD, None, Vec::new()),
        Operation::Get => (Method::GET, None, Vec::new()),
        Operation::Delete => (Method::DELETE, None, Vec::new()),
    };
    let invalid_target = |reason| AttachmentError::S3Target {
        method: method.clone(),
        key: key.to_owned(),
        reason,
    };
    let mut url = endpoint_url(&cfg.endpoint).map_err(&invalid_target)?;
    let path = format!(
        "{}/{bucket}/{}",
        url.path().trim_end_matches('/'),
        encode_path(key)
    );
    url.set_path(&path);
    // URL parsers remove dot segments. Never sign a request for a different object.
    if url.path() != path {
        return Err(invalid_target(
            "the object path contains a dot segment; rename the file or change the prefix".into(),
        ));
    }

    let mut headers = BTreeMap::from([("host", host_and_port(&url).to_owned())]);
    headers.extend(extra_header);
    let authorization = Signer {
        access: &access,
        secret: &secret,
        region: &cfg.region,
    }
    .sign(
        &method,
        url.path(),
        Timestamp::now(),
        &payload,
        &mut headers,
    );
    let mut authorization =
        HeaderValue::from_str(&authorization).map_err(|error| invalid_target(error.to_string()))?;
    authorization.set_sensitive(true);

    let mut request = client()
        .map_err(|source| transport(&method, key, source))?
        .request(method.clone(), url)
        .header(AUTHORIZATION, authorization);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let response = request
        .body(payload)
        .send()
        .await
        .map_err(|source| transport(&method, key, source))?;
    let status = response.status();
    if method == Method::GET || method == Method::DELETE {
        // A bucket without ListBucket permission can report a missing object as 403.
        if status == StatusCode::FORBIDDEN {
            tracing::warn!(%method, %key, "s3 answered 403; treating the attachment as missing");
        }
        if matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) {
            return Err(AttachmentError::NotFound(key.to_owned()));
        }
    }
    if !status.is_success() {
        return Err(AttachmentError::S3Status {
            method,
            key: key.to_owned(),
            status,
        });
    }
    Ok(response)
}

pub(super) async fn read_body(
    response: Response,
    method: Method,
    key: &str,
) -> Result<Vec<u8>, AttachmentError> {
    // Attachments are written with one PutObject or CopyObject, both limited to 5 GiB by S3.
    const SINGLE_OBJECT_BYTES: u64 = 5 * 1024 * 1024 * 1024;
    let max = if method == Method::GET {
        SINGLE_OBJECT_BYTES
    } else {
        capped_read::API_ANSWER_BYTES
    };
    capped_read::read_capped(response, max)
        .await
        .map_err(|error| match error {
            CappedReadError::Transport(source) => transport(&method, key, source),
            error => AttachmentError::S3Body {
                method,
                key: key.to_owned(),
                source: error,
            },
        })
}

/// How long one bucket request may take before it is given up on, as rust-s3
/// allowed before; uploads keep their own shorter bound.
#[cfg(not(test))]
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(test)]
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);

/// One client for every bucket request, so connections and TLS sessions are reused.
fn client() -> Result<&'static reqwest::Client, reqwest::Error> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    // The operator configures this endpoint. Redirects would invalidate the signature.
    #[allow(clippy::disallowed_methods)]
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(REQUEST_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()?;
    Ok(CLIENT.get_or_init(|| client))
}

fn transport(method: &Method, key: &str, source: reqwest::Error) -> AttachmentError {
    AttachmentError::S3Transport {
        method: method.clone(),
        key: key.to_owned(),
        source: source.without_url(),
    }
}

fn endpoint_url(endpoint: &str) -> Result<Url, String> {
    let url = if endpoint.contains("://") {
        Url::parse(endpoint)
    } else {
        Url::parse(&format!("https://{endpoint}"))
    }
    .map_err(|error| error.to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("expected an HTTP(S) endpoint without user info, a query or a fragment".into());
    }
    Ok(url)
}

fn host_and_port(url: &Url) -> &str {
    &url[Position::BeforeHost..Position::AfterPort]
}

fn encode_path(path: &str) -> String {
    path.split('/')
        .map(urlencode_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

struct Signer<'a> {
    access: &'a str,
    secret: &'a str,
    region: &'a str,
}

impl Signer<'_> {
    fn sign(
        &self,
        method: &Method,
        path: &str,
        timestamp: Timestamp,
        payload: &[u8],
        headers: &mut BTreeMap<&str, String>,
    ) -> String {
        let timestamp = timestamp.strftime("%Y%m%dT%H%M%SZ").to_string();
        let date = timestamp.split_once('T').expect("SigV4 date contains T").0;
        let payload_hash = encode_lower(&Sha256::digest(payload));
        headers.insert("x-amz-date", timestamp.clone());
        headers.insert("x-amz-content-sha256", payload_hash.clone());
        let signed_headers = headers.keys().copied().collect::<Vec<_>>().join(";");
        let mut canonical = format!("{method}\n{path}\n\n");
        for (name, value) in headers {
            let value = value.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
            writeln!(canonical, "{name}:{value}").expect("writing to a string cannot fail");
        }
        write!(canonical, "\n{signed_headers}\n{payload_hash}")
            .expect("writing to a string cannot fail");

        let scope = format!("{date}/{}/s3/aws4_request", self.region);
        let canonical_hash = encode_lower(&Sha256::digest(canonical.as_bytes()));
        let to_sign = format!("AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{canonical_hash}");
        let date_key = hmac(format!("AWS4{}", self.secret).as_bytes(), date.as_bytes());
        let region_key = hmac(&date_key, self.region.as_bytes());
        let service_key = hmac(&region_key, b"s3");
        let signing_key = hmac(&service_key, b"aws4_request");
        let signature = encode_lower(&hmac(&signing_key, to_sign.as_bytes()));
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.access
        )
    }
}

fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut mac =
        <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(message);
    mac.finalize().into_bytes().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_aws_get_object_example() {
        let signer = Signer {
            access: "AKIAIOSFODNN7EXAMPLE",
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            region: "us-east-1",
        };
        let date = "2013-05-24T00:00:00Z".parse().unwrap();
        let mut headers = BTreeMap::from([
            ("host", "examplebucket.s3.amazonaws.com".into()),
            ("range", "bytes=0-9".into()),
        ]);
        assert_eq!(
            signer.sign(&Method::GET, "/test.txt", date, b"", &mut headers),
            concat!(
                "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, ",
                "SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, ",
                "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
            )
        );
    }

    #[test]
    fn encodes_keys_segment_by_segment() {
        assert_eq!(
            encode_path("prefix/a b/café+é=%.txt"),
            "prefix/a%20b/caf%C3%A9%2B%C3%A9%3D%25.txt"
        );
        assert_eq!(encode_path("AZaz09-._~//file"), "AZaz09-._~//file");
    }

    #[test]
    fn signs_the_host_with_only_non_default_ports() {
        for (endpoint, expected) in [
            ("https://example.com:443", "example.com"),
            ("http://example.com:80", "example.com"),
            ("https://example.com:9000", "example.com:9000"),
            ("http://[::1]:9000", "[::1]:9000"),
        ] {
            assert_eq!(host_and_port(&Url::parse(endpoint).unwrap()), expected);
        }
    }

    #[test]
    fn endpoints_without_a_scheme_keep_the_https_default() {
        let url = endpoint_url("storage.example.com:9000/s3/").unwrap();
        assert_eq!(url.as_str(), "https://storage.example.com:9000/s3/");
    }
}
