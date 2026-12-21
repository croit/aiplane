// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Chat-attachment storage. Each multipart file part from the
//! composer lands at `<key_prefix>/<turn_id>/<filename>` in the
//! configured S3 (or S3-compatible) bucket. The bucket can be
//! fully private with no presign capability on the credentials —
//! every byte that reaches a browser or upstream LLM is fetched
//! server-side via the gateway:
//!
//! - **Browser thumbnails** go through `GET /chat/attachment/
//!   <turn>/<file>`, a cookie-authenticated proxy that streams the
//!   S3 object through.
//! - **`fetch_attachment` tool** reads bytes the same way and (for
//!   images) returns them inline as a `data:` URI in the OpenAI
//!   image_url content part.
//!
//! Configuration lives at `config.chat.s3` (see
//! `server::config::S3Config`). Missing config → uploads return a
//! clear error and the chat handler tells the user attachments
//! aren't enabled, rather than silently dropping the bytes.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::{Method, Response, StatusCode};
use session_core::db as chat_db;
use thiserror::Error;
use tokio::sync::Mutex;

use aiplane_core::server::config::S3Config;

use super::s3::{self, Operation};

/// The largest image or other binary payload a tool or a generator hands
/// on — inline to the model, or stored as a chat attachment: phone photos
/// and screenshots fit. `fetch_url`, `fetch_attachment`, `load_image_url`,
/// image generation, ComfyUI outputs and MCP spills all refuse (or degrade
/// to metadata) past it, so "too big" means one size everywhere.
pub const MAX_IMAGE_BYTES: usize = 25 * 1024 * 1024;

/// 30s upload timeout per file. Keeps a single misbehaving file
/// from holding the chat composer's spinner open forever.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Error)]
pub enum AttachmentError {
    #[error("chat attachments are not configured (set them under Attachments at /admin/settings)")]
    NotConfigured,
    /// Names the setting that is empty (e.g. `chat.s3.access_key`), not an
    /// env var: the credentials moved into sealed settings rows, and an
    /// operator chasing this message needs the field to fill in at
    /// `/admin/settings`, not a variable that may no longer exist.
    #[error("no value for setting `{0}`")]
    MissingCredential(String),
    #[error("filename `{0}` rejected (must not be empty or contain `/`)")]
    BadFilename(String),
    /// The object store has no such object (404, or 403 from a bucket the
    /// credentials may not list).
    #[error("no attachment `{0}` in the object store")]
    NotFound(String),
    #[error("cannot build S3 {method} for `{key}`: {reason}; check Attachments at /admin/settings")]
    S3Target {
        method: Method,
        key: String,
        reason: String,
    },
    #[error(
        "S3 {method} for `{key}` failed: {source}; check the attachment endpoint at /admin/settings"
    )]
    S3Transport {
        method: Method,
        key: String,
        #[source]
        source: reqwest::Error,
    },
    #[error(
        "S3 {method} for `{key}` returned HTTP {status}; check the attachment endpoint and credentials at /admin/settings"
    )]
    S3Status {
        method: Method,
        key: String,
        status: StatusCode,
    },
    #[error(
        "cannot read the S3 {method} response for `{key}`: {source}; check the attachment endpoint at /admin/settings"
    )]
    S3Body {
        method: Method,
        key: String,
        #[source]
        source: aiplane_core::server::capped_read::CappedReadError,
    },
    #[error(
        "S3 COPY (PUT) for `{key}` returned an error in its HTTP 200 response; check bucket permissions and the attachment credentials at /admin/settings"
    )]
    S3Copy { key: String },
    #[error(
        "S3 PUT for `{key}` timed out after 30s; check the attachment endpoint at /admin/settings and retry"
    )]
    UploadTimeout { key: String },
    #[error("cannot {operation}: {detail}; check the gateway database and retry")]
    Database {
        operation: &'static str,
        detail: String,
    },
}

/// One attachment ready to ship: filename + mime + size. The
/// gateway-relative proxy URL gets baked into the marker line by
/// [`marker_line`] at write time (it needs the `turn_id` segment,
/// which lives at the call site). `fetch_attachment` reads bytes
/// server-side via [`fetch`] when the model asks.
pub struct UploadOutcome {
    pub filename: String,
    pub mime: String,
    pub bytes: u64,
}

/// Upload one file part. `turn_id` is the assistant-turn id the
/// composer associated the attachment with; using it as the key
/// segment scopes the object to the conversation row that owns it
/// (so a future cleanup pass can `s3:DeleteObject` everything
/// matching the prefix once a turn is hard-deleted).
pub async fn upload(
    cfg: &S3Config,
    turn_id: &str,
    filename: &str,
    mime: &str,
    bytes: Vec<u8>,
) -> Result<UploadOutcome, AttachmentError> {
    if filename.is_empty() || filename.contains('/') {
        return Err(AttachmentError::BadFilename(filename.to_string()));
    }
    let key = object_key(&cfg.key_prefix, turn_id, filename);
    let total = bytes.len() as u64;

    tokio::time::timeout(UPLOAD_TIMEOUT, async {
        let response = s3::send(cfg, &key, Operation::Upload { mime, bytes }).await?;
        s3::read_body(response, Method::PUT, &key).await
    })
    .await
    .map_err(|_| AttachmentError::UploadTimeout { key })??;

    Ok(UploadOutcome {
        filename: filename.to_string(),
        mime: mime.to_string(),
        bytes: total,
    })
}

/// Server-side copy one attachment object from `from_turn`'s key to
/// `to_turn`'s key (same filename). Used by the fork path: the bytes
/// never transit the gateway — S3 duplicates the object internally —
/// so forking a conversation with large attachments stays cheap.
pub async fn copy_object(
    cfg: &S3Config,
    from_turn: &str,
    to_turn: &str,
    filename: &str,
) -> Result<(), AttachmentError> {
    copy_object_as(cfg, from_turn, filename, to_turn, filename).await
}

/// Renaming sibling of [`copy_object`]: copy `from_turn/from_filename`
/// to `to_turn/to_filename`. `offer_download` needs this — it re-presents
/// an existing conversation object under the *current* turn (markers are
/// only honoured under the turn that owns them) and lets the model give
/// the user a friendlier download name than the internal one.
pub async fn copy_object_as(
    cfg: &S3Config,
    from_turn: &str,
    from_filename: &str,
    to_turn: &str,
    to_filename: &str,
) -> Result<(), AttachmentError> {
    for name in [from_filename, to_filename] {
        if name.is_empty() || name.contains('/') {
            return Err(AttachmentError::BadFilename(name.to_string()));
        }
    }
    let from = object_key(&cfg.key_prefix, from_turn, from_filename);
    let to = object_key(&cfg.key_prefix, to_turn, to_filename);
    let response = s3::send(cfg, &to, Operation::Copy { source: &from }).await?;
    let status = response.status();
    let body = s3::read_body(response, Method::PUT, &to).await?;
    if status == StatusCode::OK
        && body
            .windows(b"<Error>".len())
            .any(|part| part == b"<Error>")
    {
        return Err(AttachmentError::S3Copy { key: to });
    }
    Ok(())
}

/// Size + content-type of one stored attachment, without moving its
/// bytes through the gateway. `offer_download` needs both to write a
/// marker line for an object it never reads (the marker carries mime +
/// size), and the object can be tens of megabytes — a GET just to count
/// them would be wasteful.
pub async fn head(
    cfg: &S3Config,
    turn_id: &str,
    filename: &str,
) -> Result<UploadOutcome, AttachmentError> {
    if filename.is_empty() || filename.contains('/') {
        return Err(AttachmentError::BadFilename(filename.to_string()));
    }
    let key = object_key(&cfg.key_prefix, turn_id, filename);
    let response = s3::send(cfg, &key, Operation::Head).await?;
    Ok(UploadOutcome {
        filename: filename.to_string(),
        mime: content_type(&response),
        bytes: response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse().ok())
            .unwrap_or_default(),
    })
}

/// DELETE the object at `<key_prefix>/<turn_id>/<filename>`. Used when a
/// user removes an attachment from a chat message — the marker is dropped
/// from the turn content, then this reclaims the bytes. S3 DELETE is
/// idempotent (a missing key still returns 2xx), so a double-remove or a
/// marker whose object was never stored isn't an error.
pub async fn delete(cfg: &S3Config, turn_id: &str, filename: &str) -> Result<(), AttachmentError> {
    if filename.is_empty() || filename.contains('/') {
        return Err(AttachmentError::BadFilename(filename.to_string()));
    }
    let key = object_key(&cfg.key_prefix, turn_id, filename);
    let response = s3::send(cfg, &key, Operation::Delete).await?;
    s3::read_body(response, Method::DELETE, &key).await?;
    Ok(())
}

/// Object key inside the bucket: `<key_prefix>/<turn_id>/<filename>`.
/// Exposed so the chat-attachment-view route (which presigns a
/// fresh URL on every render so the chat bubble's `<img src>` stays
/// alive past the 1 h upload-time presign) can derive the same key.
pub fn object_key(prefix: &str, turn_id: &str, filename: &str) -> String {
    let prefix = prefix.trim_matches('/');
    if prefix.is_empty() {
        format!("{turn_id}/{filename}")
    } else {
        format!("{prefix}/{turn_id}/{filename}")
    }
}

/// Bytes + content-type for an attachment, fetched server-side via
/// the S3 client (the bucket is never reached directly from a
/// browser or from the upstream LLM). Used by both the chat-bubble
/// proxy route and the `fetch_attachment` tool.
pub struct FetchedAttachment {
    pub bytes: Vec<u8>,
    /// `Content-Type` the bucket served the object with. Falls back
    /// to `"application/octet-stream"` when missing.
    pub mime: String,
}

/// GET the object at `<key_prefix>/<turn_id>/<filename>` and return
/// the raw bytes + content-type. Errors with [`AttachmentError::NotFound`]
/// when the store has no such object and [`AttachmentError::S3Status`] for any
/// other non-2xx response, so a caller can tell a missing file from a failing
/// store.
pub async fn fetch(
    cfg: &S3Config,
    turn_id: &str,
    filename: &str,
) -> Result<FetchedAttachment, AttachmentError> {
    if filename.is_empty() || filename.contains('/') {
        return Err(AttachmentError::BadFilename(filename.to_string()));
    }
    let key = object_key(&cfg.key_prefix, turn_id, filename);
    let response = s3::send(cfg, &key, Operation::Get).await?;
    let mime = content_type(&response);
    let bytes = s3::read_body(response, Method::GET, &key).await?;
    Ok(FetchedAttachment { bytes, mime })
}

fn content_type(response: &Response) -> String {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned()
}

/// One attachment discovered in a session's turns, addressed by the
/// same opaque `<turn_id>/<filename>` id the model sees in replay
/// stubs. Produced by [`list_session_attachments`] / [`round_attachments`]
/// so the sandbox tools can stage uploaded files into `/work` and
/// advertise what else is reachable by id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRef {
    /// `<turn_id>/<filename>` — the id the model passes to pull this file.
    pub id: String,
    pub turn_id: String,
    pub filename: String,
    pub mime: String,
    pub size: u64,
}

/// The opaque `<turn_id>/<filename>` id for a marker. Files are keyed
/// in S3 under the turn whose row carries the marker, so the id is the
/// owning turn id plus the marker's (raw, un-encoded) filename — the
/// same shape `fetch_attachment` splits back apart.
fn marker_id(turn_id: &str, att: &ParsedAttachment) -> String {
    format!("{turn_id}/{}", att.filename)
}

/// Parse the markers in one column into [`AttachmentRef`]s under
/// `turn_id`, appending to `out` and skipping ids already present (a
/// preview marker and the file it links to can both appear).
fn collect_markers(out: &mut Vec<AttachmentRef>, turn_id: &str, text: &str) {
    // `parse_markers_for_turn`, not `parse_markers`: a marker whose URL
    // names another turn was forged by the model out of replayed
    // history. Keying it under the turn that carries it would mint an
    // id (`<this turn>/<file>`) that no object ever backed — a phantom
    // asset card, and a `fetch_attachment` id that resolves to nothing.
    for att in parse_markers_for_turn(text, turn_id) {
        let id = marker_id(turn_id, &att);
        if out.iter().any(|r: &AttachmentRef| r.id == id) {
            continue;
        }
        out.push(AttachmentRef {
            id,
            turn_id: turn_id.to_string(),
            filename: att.filename,
            mime: att.mime,
            size: att.size,
        });
    }
}

/// All attachments referenced anywhere in `turns`, addressed by opaque
/// id. Walks both marker-bearing columns: user uploads land in a user
/// turn's `user_content`, tool-produced files (typst, sandbox, …) land
/// in an assistant turn's `content`.
fn collect_all(turns: &[chat_db::TurnWithTools]) -> Vec<AttachmentRef> {
    let mut out = Vec::new();
    for t in turns {
        for text in [t.turn.user_content.as_deref(), t.turn.content.as_deref()]
            .into_iter()
            .flatten()
        {
            collect_markers(&mut out, &t.turn.id, text);
        }
    }
    out
}

/// The current round's uploads: the most recent `user`-role turn's
/// `user_content` markers (empty if it carried none).
fn collect_round(turns: &[chat_db::TurnWithTools]) -> Vec<AttachmentRef> {
    let Some(t) = turns
        .iter()
        .rev()
        .find(|t| t.turn.role == chat_db::TurnRole::User)
    else {
        return Vec::new();
    };
    let Some(text) = t.turn.user_content.as_deref() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_markers(&mut out, &t.turn.id, text);
    out
}

async fn session_turns(
    db: &chat_db::Pool,
    session_id: &str,
) -> Result<Vec<chat_db::TurnWithTools>, AttachmentError> {
    chat_db::list_turns(db, session_id)
        .await
        .map_err(|error| AttachmentError::Database {
            operation: "list attachment turns",
            detail: error.to_string(),
        })
}

/// Every attachment referenced anywhere in a session's turns. The
/// returned ids are session-scoped by construction — only this
/// session's turns are read — so callers can treat presence in this
/// list as proof a given id belongs to the session.
pub async fn list_session_attachments(
    db: &chat_db::Pool,
    session_id: &str,
) -> Result<Vec<AttachmentRef>, AttachmentError> {
    Ok(collect_all(&session_turns(db, session_id).await?))
}

/// The current round's uploaded files: the attachments on the most
/// recent `user`-role turn. This is what a just-sent message carried —
/// the files the user most likely wants the model to work on — and it's
/// the same target whether the turn was a fresh send, a retry, or an
/// edit (all leave the relevant user turn as the latest one).
pub async fn round_attachments(
    db: &chat_db::Pool,
    session_id: &str,
) -> Result<Vec<AttachmentRef>, AttachmentError> {
    Ok(collect_round(&session_turns(db, session_id).await?))
}

/// Attachments owned by the turns at or after `from_seq`. Pure over
/// the turn list so the truncation path can be unit-tested without a
/// pool. Turns before the cutoff survive the delete, so their files
/// must not be reclaimed with it.
fn collect_from_seq(turns: &[chat_db::TurnWithTools], from_seq: i64) -> Vec<AttachmentRef> {
    let mut out = Vec::new();
    for t in turns.iter().filter(|t| t.turn.seq >= from_seq) {
        for text in [t.turn.user_content.as_deref(), t.turn.content.as_deref()]
            .into_iter()
            .flatten()
        {
            collect_markers(&mut out, &t.turn.id, text);
        }
    }
    out
}

/// Every attachment that a `delete_turns_from_seq(session, from_seq)`
/// is about to orphan. Call it *before* the delete — once the rows are
/// gone the markers are gone with them, and the bucket objects can
/// never be found again (the proxy refuses them with `no such turn`,
/// so nothing else will ever read them either).
pub async fn attachments_from_seq(
    db: &chat_db::Pool,
    session_id: &str,
    from_seq: i64,
) -> Result<Vec<AttachmentRef>, AttachmentError> {
    Ok(collect_from_seq(
        &session_turns(db, session_id).await?,
        from_seq,
    ))
}

/// Best-effort reclaim of the bucket objects behind `refs`. Every
/// failure is logged and skipped: the DB rows are already gone by the
/// time this runs, so a failed DELETE costs storage, never correctness
/// (and S3 DELETE is idempotent, so a later sweep can retry).
pub async fn reclaim_all(cfg: &S3Config, refs: &[AttachmentRef]) {
    for att in refs {
        if let Err(err) = delete(cfg, &att.turn_id, &att.filename).await {
            tracing::warn!(
                error = %err, turn_id = %att.turn_id, filename = %att.filename,
                "reclaiming attachment of a deleted turn",
            );
        }
    }
}

/// The turns a chat delete takes: every turn of `session_id` at or after
/// `from_seq` (0: the whole conversation).
#[derive(Debug, Clone, Copy)]
pub struct Doomed<'a> {
    pub session_id: &'a str,
    pub from_seq: i64,
}

impl<'a> Doomed<'a> {
    pub fn session(session_id: &'a str) -> Self {
        Self {
            session_id,
            from_seq: 0,
        }
    }
}

/// The bucket objects a finished chat delete orphaned, still to be removed.
#[must_use = "a delete's attachments stay in the bucket until they are reclaimed"]
pub struct Reclaim {
    s3: Option<S3Config>,
    refs: Vec<AttachmentRef>,
}

impl Reclaim {
    /// Remove them now; the caller waits.
    pub async fn now(self) {
        if let Some(cfg) = &self.s3 {
            reclaim_all(cfg, &self.refs).await;
        }
    }

    /// Remove them off the caller's path: a slow or flaky bucket must not
    /// delay the answer a person waits on, and a failed DELETE only leaves
    /// an orphan (S3 DELETE is idempotent, so a later delete can retry).
    pub fn in_background(self) {
        if self.s3.is_some() && !self.refs.is_empty() {
            tokio::spawn(self.now());
        }
    }
}

/// The one way chat rows are deleted: list the attachments the `doomed`
/// turns reference, run `delete`, and hand back what to reclaim once it
/// removed something (`Ok(true)`). Listing comes first because once the rows
/// are gone the markers are gone with them, and the bucket objects can never
/// be found again. `None` when `delete` removed nothing, so nothing is
/// reclaimed.
///
/// Listing is housekeeping and never blocks the delete: without `s3`, or
/// when the listing fails (logged), there is simply nothing to reclaim.
pub async fn delete_reclaiming<E>(
    db: &chat_db::Pool,
    s3: Option<&S3Config>,
    doomed: &[Doomed<'_>],
    delete: impl std::future::Future<Output = Result<bool, E>>,
) -> Result<Option<Reclaim>, E> {
    let mut refs = Vec::new();
    if s3.is_some() {
        for d in doomed {
            match attachments_from_seq(db, d.session_id, d.from_seq).await {
                Ok(found) => refs.extend(found),
                Err(err) => tracing::warn!(
                    error = %err, session_id = %d.session_id,
                    "listing the attachments of turns about to be deleted",
                ),
            }
        }
    }
    Ok(delete.await?.then(|| Reclaim {
        s3: s3.cloned(),
        refs,
    }))
}

/// Both views in one query: every session attachment plus the current
/// round's subset. The hot `run_in_sandbox` staging path needs both, so
/// this avoids walking the session's turns twice.
pub async fn session_and_round_attachments(
    db: &chat_db::Pool,
    session_id: &str,
) -> Result<(Vec<AttachmentRef>, Vec<AttachmentRef>), AttachmentError> {
    let turns = session_turns(db, session_id).await?;
    Ok((collect_all(&turns), collect_round(&turns)))
}

/// Whether `id` names an attachment present in the enumerated session
/// set. The session enumeration only reads this session's turns, so a
/// hit proves the id belongs to the caller's conversation — the gate
/// the sandbox tools apply before fetching a model-supplied id.
pub fn attachment_in_session(session: &[AttachmentRef], id: &str) -> bool {
    session.iter().any(|a| a.id == id)
}

/// Resolve a model-supplied attachment reference against the session's
/// enumerated set: an exact `<turn>/<file>` id wins; failing that, a bare
/// filename matches the NEWEST attachment with that name (the session
/// list is oldest-first). The looser filename form exists because models
/// lose track of turn ids across rounds and then regenerate assets they
/// already have — matching by name makes reuse the path of least
/// resistance. `None` when nothing matches; session scoping is inherited
/// from the enumerated set, same as [`attachment_in_session`].
pub fn resolve_attachment<'a>(
    session: &'a [AttachmentRef],
    given: &str,
) -> Option<&'a AttachmentRef> {
    session
        .iter()
        .find(|a| a.id == given)
        .or_else(|| session.iter().rev().find(|a| a.filename == given))
}

/// Three-way classification of bytes-with-a-mime, shared between
/// `fetch_attachment` and `fetch_url`. The model sees one of three
/// shapes regardless of which tool produced the bytes:
///
/// * **Text** — UTF-8 decoded `content`, with truncation accounting.
///   Applies to `text/*` mimes + known structured-data file types
///   (csv/json/yaml/code/etc.). The model reads it inline.
/// * **Image** — `data:<mime>;base64,<…>` URI. The caller wraps it
///   in `tool_content_parts(...)` so the upstream LLM gets a real
///   `image_url` content part it can look at.
/// * **Binary** — metadata only. Other binary content (PDF, zip,
///   audio, …) has no good way to ride a tool result, so we tell
///   the model what we found and stop there. Over-cap images
///   degrade to this variant too — the caller can detect that case
///   via the `mime` it passed in.
pub enum BinaryDisposition {
    Text {
        content: String,
        bytes_returned: usize,
        truncated: bool,
        original_len: usize,
    },
    Image {
        data_uri: String,
        original_len: usize,
    },
    Binary {
        original_len: usize,
    },
}

/// Per-classification limits. Text + image have very different
/// scaling (text is read directly by the model, image is base64'd
/// and shipped as a vision input) so they take separate caps.
pub struct PayloadLimits {
    /// Max UTF-8 bytes to return as `content` for text-ish payloads.
    /// Larger payloads are truncated and the result carries
    /// `truncated: true` so the model can decide whether to ask for
    /// the rest with a tighter `max_bytes`.
    pub max_text_bytes: usize,
    /// Max raw bytes we'll base64-encode into an image data URI.
    /// Above this an image degrades to [`BinaryDisposition::Binary`]
    /// (the caller surfaces a "too large to inline" note); the
    /// upstream LLM provider's own image-size limits + the
    /// gateway's per-request memory ceiling sit somewhere here.
    pub max_image_bytes: usize,
}

/// Classify fetched bytes into one of [`BinaryDisposition`]'s
/// variants. `filename` is consulted only for `is_inline_text`'s
/// extension-fallback heuristic — pass `""` when there's no
/// filename (URL fetches usually don't have one, and the mime is
/// the primary signal anyway).
pub fn classify_payload(
    mime: &str,
    filename: &str,
    bytes: Vec<u8>,
    limits: PayloadLimits,
) -> BinaryDisposition {
    let original_len = bytes.len();
    if is_inline_text(mime, filename) {
        let truncated = original_len > limits.max_text_bytes;
        let slice = if truncated {
            &bytes[..limits.max_text_bytes]
        } else {
            &bytes[..]
        };
        let content = String::from_utf8_lossy(slice).into_owned();
        return BinaryDisposition::Text {
            content,
            bytes_returned: slice.len(),
            truncated,
            original_len,
        };
    }
    if mime.starts_with("image/") && original_len <= limits.max_image_bytes {
        return BinaryDisposition::Image {
            data_uri: to_data_uri(mime, &bytes),
            original_len,
        };
    }
    BinaryDisposition::Binary { original_len }
}

/// Encode bytes as a `data:<mime>;base64,<…>` URI. Used by
/// `fetch_attachment`'s image branch so the upstream LLM gets the
/// image inline as a typed `image_url` content part — no presigned
/// URL needed, no network access from the upstream to the gateway.
/// OpenAI Chat Completions accepts `data:` URIs in `image_url`.
pub fn to_data_uri(mime: &str, bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 4 / 3 + 32 + mime.len());
    out.push_str("data:");
    out.push_str(mime);
    out.push_str(";base64,");
    append_base64(&mut out, bytes);
    out
}

/// The inverse of [`to_data_uri`]: `(mime, bytes)`. Only the base64 form —
/// a percent-encoded `data:` URI is text, and nothing that hands us an image
/// produces one.
pub fn from_data_uri(uri: &str) -> Result<(String, Vec<u8>), String> {
    let rest = uri
        .strip_prefix("data:")
        .ok_or_else(|| "not a data: URI".to_string())?;
    let (mime, payload) = rest
        .split_once(";base64,")
        .ok_or_else(|| "data: URI is not base64-encoded".to_string())?;
    Ok((mime.to_string(), shared::b64::decode(payload)?))
}

/// RFC 4648 base64 encoder (standard alphabet, padded). Hand-rolled
/// to keep us off a direct `base64` dep — pairs with the matching
/// decoder over in `tools::upload_attachment` so we're symmetric on
/// the encode/decode pair without pulling in 200 KB of crate.
fn append_base64(out: &mut String, bytes: &[u8]) {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(ALPHABET[(b0 >> 2) as usize] as char);
        out.push(ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() >= 2 {
            out.push(ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() >= 3 {
            out.push(ALPHABET[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
}

#[cfg(test)]
mod base64_tests {
    use super::{from_data_uri, to_data_uri};
    use shared::b64::decode;

    #[test]
    fn a_data_uri_decodes_back_to_its_mime_and_bytes() {
        let uri = to_data_uri("image/jpeg", b"hello world");
        let (mime, bytes) = from_data_uri(&uri).unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!(bytes, b"hello world");
    }

    #[test]
    fn a_data_uri_that_is_not_base64_is_refused() {
        let err = from_data_uri("data:image/png,rawtext").unwrap_err();
        assert!(err.contains("base64"), "{err}");
        assert!(from_data_uri("https://example.com/a.png").is_err());
    }

    #[test]
    fn decode_base64_round_trip_simple() {
        assert_eq!(decode("aGVsbG8gd29ybGQ=").unwrap(), b"hello world");
    }

    #[test]
    fn decode_base64_accepts_unpadded() {
        assert_eq!(decode("aGVsbG8gd29ybGQ").unwrap(), b"hello world");
    }

    #[test]
    fn decode_base64_tolerates_embedded_whitespace() {
        assert_eq!(decode("aGVs\nbG8g\nd29ybGQ=").unwrap(), b"hello world");
    }

    #[test]
    fn decode_base64_rejects_invalid_char() {
        assert!(decode("aGVs!bG8=").is_err());
    }
}

// Marker parsing + format helpers are shared with the chat renderer
// in `session-core::attachments`. Re-exported here so existing
// gateway call sites keep working.
pub use session_core::attachments::{
    ParsedAttachment, dedupe_filename, is_inline_text, is_pdf, parse_markers,
    parse_markers_for_turn, strip_markers_for_replay,
};

/// Reserve a unique filename for an upload that's about to land in
/// the current turn. Holds the per-turn `reservations` mutex while
/// it reads the turn's already-committed markers, folds in the
/// in-flight reservation set, picks a free name, and inserts it —
/// so concurrent tool calls (typst + upload_attachment, or two
/// typst calls in parallel) each get a distinct name instead of
/// trampling each other in S3.
///
/// On the chat path `reservations` is always `Some`. On proxy
/// paths it would be `None`, but the only callers that upload
/// (`typst_*`, `upload_attachment`) refuse to run there because
/// `assistant_turn_id` is also `None`, so this branch never fires
/// in practice.
pub async fn reserve_filename(
    db: &chat_db::Pool,
    turn_id: &str,
    reservations: &Mutex<HashSet<String>>,
    desired: &str,
) -> Result<String, AttachmentError> {
    let mut taken = reservations.lock().await;
    let existing = chat_db::get_content(db, turn_id)
        .await
        .map_err(|error| AttachmentError::Database {
            operation: "reserve the attachment filename",
            detail: error.to_string(),
        })?
        .unwrap_or_default();
    let mut used = session_core::attachments::existing_filenames(&existing);
    used.extend(taken.iter().cloned());
    let chosen = session_core::attachments::dedupe_filename_against(&used, desired);
    taken.insert(chosen.clone());
    Ok(chosen)
}

/// Trio sibling of [`reserve_filename`]: pick a single stem such
/// that `{stem}.{ext}` is free for every `ext` (typst writes
/// `.pdf` + `.png` + `.typ` together and the model expects them to
/// share a stem). Inserts every reserved name into the set so a
/// parallel `upload_attachment` can't claim e.g. `chart.png` while
/// the typst render is still in flight.
pub async fn reserve_basename(
    db: &chat_db::Pool,
    turn_id: &str,
    reservations: &Mutex<HashSet<String>>,
    base: &str,
    exts: &[&str],
) -> Result<String, AttachmentError> {
    let mut taken = reservations.lock().await;
    let existing = chat_db::get_content(db, turn_id)
        .await
        .map_err(|error| AttachmentError::Database {
            operation: "reserve the attachment basename",
            detail: error.to_string(),
        })?
        .unwrap_or_default();
    let mut used = session_core::attachments::existing_filenames(&existing);
    used.extend(taken.iter().cloned());
    let chosen = session_core::attachments::dedupe_basename_against(&used, base, exts);
    for ext in exts {
        taken.insert(format!("{chosen}.{ext}"));
    }
    Ok(chosen)
}

/// Fresh per-turn reservation set for [`aiplane_runtime::server::tools::
/// ToolContext::attachment_reservations`]. One allocation per
/// assistant turn, dropped when the turn finishes — the set is
/// scoped to a single turn's tool-call rounds, not the conversation.
pub fn new_reservation_set() -> Arc<Mutex<HashSet<String>>> {
    Arc::new(Mutex::new(HashSet::new()))
}

/// Build the canonical marker line for a freshly-uploaded file
/// under `turn_id`. The marker's `url` field carries the
/// gateway-relative proxy route (`/chat/attachment/<turn>/<file>`)
/// so chat-bubble renderers — page-render and SSE-tick alike —
/// can drop it straight into `<img src>` / chip hrefs without any
/// rewriting layer. The LLM-side replay path rewrites the marker
/// to an opaque-id stub regardless of what's in `url`.
///
/// Filenames / mimes with embedded `"` get the inner quote stripped
/// — keeps the parser simple at the cost of a (rare) name collision.
pub fn marker_line(turn_id: &str, att: &UploadOutcome) -> String {
    session_core::attachments::marker_line(
        &att.filename,
        &att.mime,
        &proxy_url(turn_id, &att.filename),
        att.bytes,
    )
}

/// Marker for a *preview* attachment whose click-through opens a
/// different file. `link` is the full marker `link="…"` target (a
/// gateway proxy URL) — e.g. a typst render's PNG preview links to its
/// PDF so clicking the inline image opens the document, not a bigger
/// copy of the preview image.
pub fn marker_line_linked(turn_id: &str, att: &UploadOutcome, link: &str) -> String {
    session_core::attachments::marker_line_linked(
        &att.filename,
        &att.mime,
        &proxy_url(turn_id, &att.filename),
        att.bytes,
        Some(link),
    )
}

/// Canonical file extension (including the leading dot) for a produced
/// asset's mime type, or `None` for a type we don't recognise. Single
/// source of truth for the image/video/audio tools (image_gen,
/// generate_image, edit_image, comfyui) — each applies its own fallback
/// (`.png` for the image-only paths, `.bin` for the mixed comfyui path).
pub fn ext_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some(".png"),
        "image/jpeg" => Some(".jpg"),
        "image/webp" => Some(".webp"),
        "image/gif" => Some(".gif"),
        "video/mp4" => Some(".mp4"),
        "video/webm" => Some(".webm"),
        "audio/mpeg" => Some(".mp3"),
        "audio/wav" => Some(".wav"),
        _ => None,
    }
}

/// The gateway-relative URL the chat bubble's `<img>` / chip hrefs
/// point at for one uploaded attachment. The handler at this path
/// gates on the session cookie + verifies the turn belongs to the
/// caller before pulling the bytes from S3.
pub fn proxy_url(turn_id: &str, filename: &str) -> String {
    // This URL is STORED in the turn's content as an attachment marker, and
    // `session_core::attachments` parses it back by stripping this exact
    // prefix. So it is a data format, not just a link: changing it would
    // orphan every marker already in the database and split the parser's
    // input. The router therefore serves this path as well as the canonical
    // `/api/v0/...` one — see the alias in `rama_server::router`.
    format!(
        "/chat/attachment/{turn_id}/{}",
        urlencode_path_segment(filename),
    )
}

/// Percent-encode a path segment so filenames with spaces / `?` /
/// `#` / `%` don't punch out of the URL path. Conservative encoding
/// per RFC 3986 unreserved set; the upload path already rejects `/`
/// so the segment is one path component.
pub(super) fn urlencode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ids are `<turn>/<file>` keyed off the turn that *owns* the file.
    /// A marker naming another turn (a model that copied a marker line
    /// out of history) must not be re-keyed under the turn that carries
    /// it: that mints an id for an object that was never written, so the
    /// assets panel shows a dead card and `fetch_attachment` on that id
    /// finds nothing.
    #[test]
    fn foreign_markers_do_not_become_phantom_ids_under_the_hosting_turn() {
        let own = session_core::attachments::marker_line(
            "own.pdf",
            "application/pdf",
            "/chat/attachment/t-2/own.pdf",
            7,
        );
        let forged = session_core::attachments::marker_line(
            "copied.pdf",
            "application/pdf",
            "/chat/attachment/t-1/copied.pdf",
            9,
        );
        let mut out = Vec::new();
        collect_markers(&mut out, "t-2", &format!("{own}\n{forged}"));
        let ids: Vec<&str> = out.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["t-2/own.pdf"]);
    }

    /// Retry/edit reclaims the bucket objects of the turns it drops —
    /// and only those. A file on a surviving turn stays: it's still
    /// referenced by a marker the user can see and download.
    #[test]
    fn reclaim_scope_stops_at_the_truncation_cutoff() {
        let marker = |turn: &str, file: &str| {
            session_core::attachments::marker_line(
                file,
                "application/pdf",
                &format!("/chat/attachment/{turn}/{file}"),
                7,
            )
        };
        let turns = vec![
            turn_with(0, "t0", chat_db::TurnRole::User, &marker("t0", "input.pdf")),
            turn_with(
                1,
                "t1",
                chat_db::TurnRole::Assistant,
                &marker("t1", "kept.pdf"),
            ),
            turn_with(
                2,
                "t2",
                chat_db::TurnRole::Assistant,
                &marker("t2", "dropped.pdf"),
            ),
        ];
        let ids: Vec<String> = collect_from_seq(&turns, 2)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, ["t2/dropped.pdf"]);
        // Deleting the whole conversation (cutoff 0) takes everything.
        assert_eq!(collect_from_seq(&turns, 0).len(), 3);
    }

    fn turn_with(
        seq: i64,
        id: &str,
        role: chat_db::TurnRole,
        text: &str,
    ) -> chat_db::TurnWithTools {
        let now: jiff::Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
        let (user_content, content) = match role {
            chat_db::TurnRole::User => (Some(text.to_string()), None),
            chat_db::TurnRole::Assistant => (None, Some(text.to_string())),
        };
        chat_db::TurnWithTools {
            turn: chat_db::Turn {
                id: id.to_string(),
                session_id: "s1".into(),
                seq,
                role,
                user_content,
                model: None,
                content,
                reasoning: None,
                reasoning_elapsed_ms: None,
                reasoning_started_at: None,
                status: chat_db::TurnStatus::Completed,
                error_message: None,
                error_code: None,
                created_at: now,
                completed_at: Some(now),
            },
            tool_calls: vec![],
            steers: vec![],
            attempts: Vec::new(),
            suspension: None,
        }
    }

    #[test]
    fn object_key_assembles_prefix_turn_filename() {
        assert_eq!(
            object_key("chat-attachments", "t-1", "data.csv"),
            "chat-attachments/t-1/data.csv"
        );
    }

    #[test]
    fn object_key_tolerates_stray_slashes_on_prefix() {
        assert_eq!(object_key("/chat/", "t-1", "data.csv"), "chat/t-1/data.csv");
    }

    #[test]
    fn object_key_handles_empty_prefix() {
        assert_eq!(object_key("", "t-1", "data.csv"), "t-1/data.csv");
    }

    fn att(id: &str, filename: &str) -> AttachmentRef {
        let (turn, _) = id.split_once('/').unwrap();
        AttachmentRef {
            id: id.to_string(),
            turn_id: turn.to_string(),
            filename: filename.to_string(),
            mime: "image/png".to_string(),
            size: 1,
        }
    }

    #[test]
    fn resolve_attachment_prefers_exact_id() {
        let session = vec![att("t1/qr.png", "qr.png"), att("t2/qr.png", "qr.png")];
        let hit = resolve_attachment(&session, "t1/qr.png").unwrap();
        assert_eq!(hit.id, "t1/qr.png");
    }

    #[test]
    fn resolve_attachment_falls_back_to_newest_filename_match() {
        // Two generations of the same filename: a bare-name reference must
        // resolve to the NEWEST one (the list is oldest-first).
        let session = vec![
            att("t1/qr.png", "qr.png"),
            att("t2/other.png", "other.png"),
            att("t3/qr.png", "qr.png"),
        ];
        let hit = resolve_attachment(&session, "qr.png").unwrap();
        assert_eq!(hit.id, "t3/qr.png");
        assert!(resolve_attachment(&session, "missing.png").is_none());
    }

    // Marker parsing / strip / inline-text tests live in
    // `session_core::attachments` now; the helpers here are thin
    // re-export shims.

    #[test]
    fn is_inline_text_covers_common_data_formats() {
        assert!(is_inline_text("text/csv", "x.csv"));
        assert!(is_inline_text("application/json", "x.json"));
        assert!(is_inline_text("application/octet-stream", "schema.sql"));
        assert!(!is_inline_text("image/png", "x.png"));
        assert!(!is_inline_text("application/pdf", "x.pdf"));
    }

    #[test]
    fn base64_encodes_canonical_examples() {
        // Pulled from RFC 4648 §10 test vectors.
        let cases: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
        ];
        for (input, expected) in cases {
            let mut out = String::new();
            append_base64(&mut out, input);
            assert_eq!(&out, expected, "input={input:?}");
        }
    }

    #[test]
    fn data_uri_prefixes_mime_and_encodes() {
        let uri = to_data_uri("image/png", &[0xFF, 0xD8, 0xFF]);
        // 3 bytes → 4 base64 chars; FF D8 FF = /9j/ in base64.
        assert_eq!(uri, "data:image/png;base64,/9j/");
    }

    #[test]
    fn proxy_url_format_matches_route() {
        assert_eq!(
            proxy_url("t-abc", "chart.png"),
            "/chat/attachment/t-abc/chart.png"
        );
    }

    #[test]
    fn proxy_url_percent_encodes_filename() {
        // Spaces, `?`, `#`, `%`, `&` must not punch holes in the URL.
        assert_eq!(
            proxy_url("t-1", "my file?.png"),
            "/chat/attachment/t-1/my%20file%3F.png"
        );
        assert_eq!(proxy_url("t-1", "a#b"), "/chat/attachment/t-1/a%23b");
        assert_eq!(
            proxy_url("t-1", "100%.csv"),
            "/chat/attachment/t-1/100%25.csv"
        );
    }

    #[test]
    fn marker_line_bakes_proxy_url() {
        let outcome = UploadOutcome {
            filename: "chart.png".into(),
            mime: "image/png".into(),
            bytes: 42,
        };
        let m = marker_line("t-abc", &outcome);
        assert!(
            m.contains(r#"url="/chat/attachment/t-abc/chart.png""#),
            "{m}"
        );
    }

    async fn seed_turn(pool: &chat_db::Pool, turn_id: &str, content: &str) {
        sqlx::query(
            r#"INSERT INTO users (id, email, created_at, updated_at)
               VALUES ('u1', 'u1@example.com', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
               ON CONFLICT(id) DO NOTHING"#,
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO chat_sessions (id, user_id, created_at, updated_at)
               VALUES ('s1', 'u1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
               ON CONFLICT(id) DO NOTHING"#,
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO chat_turns
                 (id, session_id, seq, role, content, status, created_at)
               VALUES (?, 's1', 0, 'assistant', ?, 'in_progress',
                       '2026-01-01T00:00:00Z')"#,
        )
        .bind(turn_id)
        .bind(content)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Seed one turn with explicit role/seq and column contents.
    /// `user_content` carries user-upload markers; `content` carries
    /// tool-produced markers — the same split the live code uses.
    async fn seed_turn_full(
        pool: &chat_db::Pool,
        turn_id: &str,
        seq: i64,
        role: &str,
        user_content: Option<&str>,
        content: Option<&str>,
    ) {
        sqlx::query(
            r#"INSERT INTO users (id, email, created_at, updated_at)
               VALUES ('u1', 'u1@example.com', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
               ON CONFLICT(id) DO NOTHING"#,
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO chat_sessions (id, user_id, created_at, updated_at)
               VALUES ('s1', 'u1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
               ON CONFLICT(id) DO NOTHING"#,
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO chat_turns
                 (id, session_id, seq, role, user_content, content, status, created_at)
               VALUES (?, 's1', ?, ?, ?, ?, 'completed', '2026-01-01T00:00:00Z')"#,
        )
        .bind(turn_id)
        .bind(seq)
        .bind(role)
        .bind(user_content)
        .bind(content)
        .execute(pool)
        .await
        .unwrap();
    }

    fn marker_for(turn_id: &str, filename: &str, mime: &str, size: u64) -> String {
        marker_line(
            turn_id,
            &UploadOutcome {
                filename: filename.into(),
                mime: mime.into(),
                bytes: size,
            },
        )
    }

    fn fake_bucket(endpoint: &str) -> S3Config {
        S3Config {
            endpoint: endpoint.into(),
            region: "us-east-1".into(),
            bucket: "b".into(),
            access_key: Some("ak".into()),
            secret_key: Some("sk".into()),
            key_prefix: "chat".into(),
        }
    }

    async fn deleted_keys(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .map(|r| r.url.path().to_string())
            .collect()
    }

    #[tokio::test]
    async fn a_bucket_that_never_answers_is_given_up_on() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("HEAD"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(super::super::s3::REQUEST_TIMEOUT + Duration::from_secs(5)),
            )
            .mount(&server)
            .await;
        let cfg = fake_bucket(&server.uri());
        let started = std::time::Instant::now();
        let Err(error) = head(&cfg, "t1", "file.txt").await else {
            panic!("a bucket that never answers must fail");
        };
        assert!(
            matches!(error, AttachmentError::S3Transport { .. }),
            "expected a transport error, got {error:?}"
        );
        assert!(started.elapsed() < super::super::s3::REQUEST_TIMEOUT + Duration::from_secs(4));
    }

    #[tokio::test]
    async fn attachment_operations_send_signed_path_style_requests() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const EMPTY_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        const ABC_HASH: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let server = MockServer::start().await;
        let mut cfg = fake_bucket(&format!("{}/", server.uri()));
        cfg.key_prefix = "chat/files".into();
        let source = "/b/chat/files/t1/r%C3%A9sum%C3%A9%20%2B%3D.txt";
        let destination = "/b/chat/files/t2/file.txt";
        let cases = [
            (
                "PUT",
                source,
                ResponseTemplate::new(200),
                ABC_HASH,
                Some("content-type;"),
            ),
            (
                "PUT",
                destination,
                ResponseTemplate::new(200),
                EMPTY_HASH,
                Some("x-amz-copy-source;"),
            ),
            (
                "HEAD",
                destination,
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/plain")
                    .insert_header("Content-Length", "3"),
                EMPTY_HASH,
                None,
            ),
            (
                "GET",
                destination,
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/plain")
                    .set_body_bytes(b"abc"),
                EMPTY_HASH,
                None,
            ),
            (
                "DELETE",
                destination,
                ResponseTemplate::new(204),
                EMPTY_HASH,
                None,
            ),
        ];
        for (verb, object, response, _, _) in &cases {
            Mock::given(method(*verb))
                .and(path(*object))
                .respond_with(response.clone())
                .expect(1)
                .mount(&server)
                .await;
        }

        let filename = "résumé +=.txt";
        let uploaded = upload(&cfg, "t1", filename, "text/plain", b"abc".to_vec())
            .await
            .unwrap();
        assert_eq!(
            (
                uploaded.filename.as_str(),
                uploaded.mime.as_str(),
                uploaded.bytes
            ),
            (filename, "text/plain", 3)
        );
        copy_object_as(&cfg, "t1", filename, "t2", "file.txt")
            .await
            .unwrap();
        let meta = head(&cfg, "t2", "file.txt").await.unwrap();
        assert_eq!(
            (meta.filename.as_str(), meta.mime.as_str(), meta.bytes),
            ("file.txt", "text/plain", 3)
        );
        let fetched = fetch(&cfg, "t2", "file.txt").await.unwrap();
        assert_eq!(fetched.mime, "text/plain");
        assert_eq!(fetched.bytes, b"abc");
        delete(&cfg, "t2", "file.txt").await.unwrap();
        assert_eq!(deleted_keys(&server).await, [destination]);

        let requests = server.received_requests().await.unwrap();
        for (request, (verb, object, _, hash, extra)) in requests.iter().zip(cases) {
            assert_eq!(request.method.as_str(), verb);
            assert_eq!(request.url.path(), object);
            let header = |name| request.headers[name].to_str().unwrap();
            let date = header("x-amz-date");
            let auth = header("authorization");
            assert!(auth.starts_with(&format!(
                "AWS4-HMAC-SHA256 Credential=ak/{}/us-east-1/s3/aws4_request, SignedHeaders=",
                &date[..8],
            )));
            let signed = auth
                .split_once("SignedHeaders=")
                .unwrap()
                .1
                .split_once(", ")
                .unwrap()
                .0;
            let expected = match extra {
                Some("content-type;") => "content-type;host;x-amz-content-sha256;x-amz-date",
                Some(_) => "host;x-amz-content-sha256;x-amz-copy-source;x-amz-date",
                None => "host;x-amz-content-sha256;x-amz-date",
            };
            assert_eq!(signed, expected);
            assert_eq!(header("x-amz-content-sha256"), hash);
        }
        assert_eq!(requests[0].headers["content-type"], "text/plain");
        assert_eq!(requests[0].body, b"abc");
        assert_eq!(requests[1].headers["x-amz-copy-source"], source);
    }

    #[tokio::test]
    async fn attachment_reads_and_deletes_map_forbidden_and_missing_objects() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let cfg = fake_bucket(&server.uri());
        for (filename, status) in [("forbidden.txt", 403), ("missing.txt", 404)] {
            let key = format!("chat/t/{filename}");
            Mock::given(path(format!("/b/{key}")))
                .respond_with(ResponseTemplate::new(status))
                .expect(2)
                .mount(&server)
                .await;
            assert!(
                matches!(fetch(&cfg, "t", filename).await, Err(AttachmentError::NotFound(found)) if found == key)
            );
            assert!(
                matches!(delete(&cfg, "t", filename).await, Err(AttachmentError::NotFound(found)) if found == key)
            );
        }
    }

    #[tokio::test]
    async fn attachment_copy_rejects_an_error_in_a_successful_response() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let cfg = fake_bucket(&server.uri());
        Mock::given(method("PUT"))
            .and(path("/b/chat/t2/file.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "\n<Error><Code>InternalError</Code></Error>",
                "application/xml",
            ))
            .expect(1)
            .mount(&server)
            .await;
        assert!(matches!(
            copy_object(&cfg, "t1", "t2", "file.txt").await,
            Err(AttachmentError::S3Copy { key }) if key == "chat/t2/file.txt"
        ));
    }

    #[tokio::test]
    async fn a_delete_reclaims_what_its_turns_referenced_and_only_once_it_removed_them() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let cfg = fake_bucket(&server.uri());
        let pool = aiplane_core::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        let kept = marker_for("t-0", "kept.png", "image/png", 1);
        let gone = marker_for("t-1", "gone.pdf", "application/pdf", 2);
        seed_turn_full(&pool, "t-0", 0, "user", Some(&kept), None).await;
        seed_turn_full(&pool, "t-1", 1, "assistant", None, Some(&gone)).await;

        let doomed = [Doomed {
            session_id: "s1",
            from_seq: 1,
        }];
        let nothing = delete_reclaiming(&pool, Some(&cfg), &doomed, async {
            Ok::<_, std::convert::Infallible>(false)
        })
        .await
        .unwrap();
        assert!(
            nothing.is_none(),
            "a delete that removed nothing reclaims nothing"
        );

        delete_reclaiming(&pool, Some(&cfg), &doomed, async {
            chat_db::delete_turns_from_seq(&pool, "s1", 1)
                .await
                .map(|_| true)
        })
        .await
        .unwrap()
        .expect("the turn went")
        .now()
        .await;
        assert_eq!(deleted_keys(&server).await, ["/b/chat/t-1/gone.pdf"]);
    }

    #[tokio::test]
    async fn without_a_bucket_a_delete_still_runs() {
        let pool = aiplane_core::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        seed_turn_full(&pool, "t-0", 0, "user", Some("x"), None).await;
        let reclaim = delete_reclaiming(&pool, None, &[Doomed::session("s1")], async {
            chat_db::delete_turns_from_seq(&pool, "s1", 0)
                .await
                .map(|_| true)
        })
        .await
        .unwrap();
        assert!(reclaim.is_some());
        assert!(chat_db::list_turns(&pool, "s1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_session_attachments_reads_both_columns_and_dedupes() {
        let pool = aiplane_core::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        // User turn: an upload in `user_content`.
        let user_marker = marker_for("t-user", "deck.pptx", "application/vnd.ms-powerpoint", 1234);
        seed_turn_full(&pool, "t-user", 0, "user", Some(&user_marker), None).await;
        // Assistant turn: a produced file in `content`, listed twice
        // (a dupe id must collapse to one entry).
        let prod = marker_for("t-asst", "chart.png", "image/png", 99);
        let content = format!("{prod}\n\n{prod}");
        seed_turn_full(&pool, "t-asst", 1, "assistant", None, Some(&content)).await;

        let atts = list_session_attachments(&pool, "s1").await.unwrap();
        let ids: Vec<&str> = atts.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["t-user/deck.pptx", "t-asst/chart.png"],
            "{atts:?}"
        );
        let deck = atts.iter().find(|a| a.filename == "deck.pptx").unwrap();
        assert_eq!(deck.turn_id, "t-user");
        assert_eq!(deck.size, 1234);
        assert!(attachment_in_session(&atts, "t-user/deck.pptx"));
        assert!(!attachment_in_session(&atts, "t-other/secret.pptx"));
    }

    #[tokio::test]
    async fn round_attachments_picks_latest_user_turn() {
        let pool = aiplane_core::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        // An older user turn with a file, then a newer user turn with a
        // different file. The round = the newest user turn's uploads.
        let old = marker_for("t-u1", "old.pptx", "application/vnd.ms-powerpoint", 1);
        seed_turn_full(&pool, "t-u1", 0, "user", Some(&old), None).await;
        seed_turn_full(&pool, "t-a1", 1, "assistant", None, None).await;
        let new = marker_for("t-u2", "new.pptx", "application/vnd.ms-powerpoint", 2);
        seed_turn_full(&pool, "t-u2", 2, "user", Some(&new), None).await;

        let round = round_attachments(&pool, "s1").await.unwrap();
        let ids: Vec<&str> = round.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec!["t-u2/new.pptx"], "{round:?}");
    }

    #[tokio::test]
    async fn round_attachments_empty_when_latest_user_turn_has_no_files() {
        let pool = aiplane_core::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        seed_turn_full(&pool, "t-u1", 0, "user", Some("just text, no files"), None).await;
        let round = round_attachments(&pool, "s1").await.unwrap();
        assert!(round.is_empty(), "{round:?}");
    }

    #[tokio::test]
    async fn reserve_filename_picks_distinct_names_for_concurrent_calls() {
        // The regression this guards against: two `upload_attachment`
        // (or two `typst_*`) calls in one round both ask for the same
        // filename, `execute_tool_calls` runs them in parallel via
        // `join_all`, and without the per-turn reservation set both
        // read the same pre-upload `content`, pick the same name, and
        // the second `put_object` overwrites the first.
        let pool = aiplane_core::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        seed_turn(&pool, "t-1", "").await;
        let reservations = new_reservation_set();
        let futs = (0..4).map(|_| {
            let pool = pool.clone();
            let reservations = reservations.clone();
            async move {
                reserve_filename(&pool, "t-1", &reservations, "chart.png")
                    .await
                    .unwrap()
            }
        });
        let names: Vec<String> = rama::futures::future::join_all(futs).await;
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 4, "reservations must be unique: {names:?}");
        assert!(names.contains(&"chart.png".to_string()), "{names:?}");
        // Suffixed names are 2..=4, in some order.
        for n in 2..=4 {
            assert!(
                names.contains(&format!("chart-{n}.png")),
                "missing chart-{n}.png in {names:?}"
            );
        }
    }

    #[tokio::test]
    async fn reserve_filename_folds_in_committed_markers() {
        // The committed `content` already names `chart.png`; one fresh
        // reservation must skip it even when the in-flight set is empty.
        let pool = aiplane_core::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        let marker = marker_line(
            "t-1",
            &UploadOutcome {
                filename: "chart.png".into(),
                mime: "image/png".into(),
                bytes: 1,
            },
        );
        seed_turn(&pool, "t-1", &marker).await;
        let reservations = new_reservation_set();
        let got = reserve_filename(&pool, "t-1", &reservations, "chart.png")
            .await
            .unwrap();
        assert_eq!(got, "chart-2.png");
    }

    #[tokio::test]
    async fn reserve_basename_keeps_trio_distinct_under_concurrency() {
        // Mirror the typst scenario: two parallel calls each want the
        // {base}.pdf+png+typ trio. Each must walk away with a unique
        // stem.
        let pool = aiplane_core::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        seed_turn(&pool, "t-1", "").await;
        let reservations = new_reservation_set();
        let exts: &[&str] = &["pdf", "png", "typ"];
        let futs = (0..3).map(|_| {
            let pool = pool.clone();
            let reservations = reservations.clone();
            async move {
                reserve_basename(&pool, "t-1", &reservations, "letter", exts)
                    .await
                    .unwrap()
            }
        });
        let stems: Vec<String> = rama::futures::future::join_all(futs).await;
        let mut sorted = stems.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted, vec!["letter", "letter-2", "letter-3"]);
    }
}
