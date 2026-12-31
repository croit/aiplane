// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Rama-side handlers for the OpenAI-compatible proxy routes.
//!
//! Reuses the `UpstreamRegistry` from `aiplane_core::server::upstreams` verbatim
//! — that module has no axum coupling. Only the request/response edges are
//! rewritten for rama's body model.
//!
//! The header policy mirrors `aiplane_core::server::api::proxy`: client
//! `Authorization` is stripped, upstream `api_key_env` is injected,
//! hop-by-hop headers are filtered both directions.

use aiplane_core::server::capped_read;
use std::collections::BTreeMap;
use std::sync::Arc;

use rama::bytes::Bytes;
use rama::futures::channel::mpsc;
use rama::http::service::web::extract::State;
use rama::http::service::web::response::IntoResponse;
use rama::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use serde_json::{Value, json};
use session_core::chrome::read_body_to_bytes;

use std::time::Instant;

use jiff::Timestamp;

use crate::rama_server::multipart::{MultipartField, build_multipart, parse_multipart_fields};
use crate::rama_server::translated::Refusals;
use aiplane_core::server::auth::UserCtx;
use aiplane_core::server::automatic_routing::{
    AutomaticRouteAffinity, AutomaticRouteDecision, AutomaticRoutingError, SelectorGate,
};
use aiplane_core::server::db::usage::{
    self, StopReason, UnitUsage, UsageKind, UsageRecord, UsageSource,
};
use aiplane_core::server::upstreams::registry::{Acquired, RouteError};
use aiplane_core::server::upstreams::{PoolAccess, PoolKind, config};
use aiplane_core::server::usage::UsageHandle;
use aiplane_features::server::speech::{self, SpokenMarkers};
use aiplane_features::server::vad;
use aiplane_runtime::classification_detector::{self, Decision};
use aiplane_runtime::rama_server::auth::require_bearer;
use aiplane_runtime::rama_server::state::RamaState;
use aiplane_runtime::server::side_call::Payer;
use aiplane_runtime::server::tools::ToolContext;
use aiplane_runtime::server::tools::ToolSource;
use aiplane_runtime::server::tools::injection::InjectionScan;
use aiplane_runtime::server::tools::runner::ToolCallAcc;
use aiplane_runtime::server::tools::runner::{self, LoopError};
use session_core::i18n::{Lang, t};

/// Identity + classification for a usage measurement, built once per
/// request and finished off (backend, status, latency, tokens) at each
/// upstream call. The `model` is carried here because the byte-dumb
/// `forward`/`forward_streaming` helpers are generic over the path.
#[derive(Clone)]
struct RecordParams {
    priority: Option<aiplane_core::server::priority::Priority>,
    user_id: String,
    principal_kind: aiplane_core::server::principal::PrincipalKind,
    user_email: String,
    token_id: Option<String>,
    token_name: Option<String>,
    source: UsageSource,
    kind: UsageKind,
    model: String,
    /// Whether the serving pool is metered (counts toward limits). Resolved
    /// from the registry once the real model id is known, and stamped onto
    /// every emitted row.
    enforce_limits: bool,
    input_units: Option<f64>,
    output_units: Option<f64>,
}

impl RecordParams {
    /// A `/v1` (bearer) measurement: the access method is `v1_api` and the
    /// token id/name carry through for the per-token breakdown. `enforce_limits` is
    /// the serving pool's flag (resolve via `upstreams.enforce_limits_for_model`).
    fn v1(user: &UserCtx, kind: UsageKind, model: String, enforce_limits: bool) -> Self {
        Self {
            priority: user.priority,
            user_id: user.principal.subject_id().to_string(),
            principal_kind: user.principal.kind(),
            user_email: user.user_email.clone(),
            token_id: Some(user.token_id.clone()),
            token_name: Some(user.token_name.clone()),
            source: UsageSource::V1Api,
            kind,
            model,
            enforce_limits,
            input_units: None,
            output_units: None,
        }
    }

    /// Finish the measurement and hand it to the (fire-and-forget) sink.
    /// `tokens` is the upstream's usage counts — any may be `None` when the
    /// upstream didn't report usage.
    fn emit(
        &self,
        sink: &UsageHandle,
        backend: &str,
        status: u16,
        started: Instant,
        tokens: usage::TokenCounts,
    ) {
        sink.emit(self.record(backend, status, started, tokens));
    }

    /// [`Self::emit`] for a call the loop guard cut off, logged as well so a
    /// `/v1` loop is as visible as a chat one: the client only ever sees an
    /// error chunk.
    fn emit_loop(
        &self,
        sink: &UsageHandle,
        backend: &str,
        status: u16,
        started: Instant,
        tokens: usage::TokenCounts,
    ) {
        tracing::warn!(
            model = %self.model,
            backend,
            token = self.token_name.as_deref().unwrap_or("-"),
            "the model started repeating itself; stopping the stream (loop detected)"
        );
        sink.emit(UsageRecord {
            stop_reason: Some(StopReason::Loop),
            ..self.record(backend, status, started, tokens)
        });
    }

    fn record(
        &self,
        backend: &str,
        status: u16,
        started: Instant,
        tokens: usage::TokenCounts,
    ) -> UsageRecord {
        UsageRecord {
            created_at: Timestamp::now(),
            user_id: self.user_id.clone(),
            user_email: Some(self.user_email.clone()).filter(|s| !s.is_empty()),
            token_id: self.token_id.clone(),
            token_name: self.token_name.clone(),
            source: self.source,
            kind: self.kind,
            backend: backend.to_string(),
            model: self.model.clone(),
            status,
            duration_ms: started.elapsed().as_millis() as i64,
            prompt_tokens: tokens.prompt,
            completion_tokens: tokens.completion,
            total_tokens: tokens.total,
            cached_tokens: tokens.cached,
            input_units: self.input_units,
            output_units: self.output_units,
            enforce_limits: self.enforce_limits,
            principal_kind: self.principal_kind,
            agent_id: None,
            chain: None,
            stop_reason: None,
        }
    }
}

/// Rate-limit / quota gate for a bearer (`/v1`) call to one resolved model.
/// Returns the `429` to send when the caller is over a limit, else `None`.
async fn limit_check_for_model(
    state: &RamaState,
    user: &UserCtx,
    model: &str,
    kind: PoolKind,
) -> Option<Response> {
    limit_exceeded_for_model(state, user, model, kind)
        .await
        .map(|exceeded| limit_exceeded_response(&exceeded))
}

pub(crate) async fn limit_exceeded_for_model(
    state: &RamaState,
    user: &UserCtx,
    model: &str,
    kind: PoolKind,
) -> Option<aiplane_core::server::limits::LimitExceeded> {
    let enforce_limits = state.upstreams.enforce_limits_for_model(model, kind);
    Caller::Bearer(user)
        .limit_exceeded(state, model, enforce_limits)
        .await
}

/// Keep the per-model quota check and usage record tied to the model selected
/// for this round when a heterogeneous alias resolves to more than one id.
async fn chat_record_for_backend(
    state: &RamaState,
    user: &UserCtx,
    record: &RecordParams,
    acquired: &Acquired,
) -> Result<RecordParams, LoopError> {
    let model = acquired.resolved_model();
    if model == record.model {
        return Ok(record.clone());
    }
    let enforce_limits = state
        .upstreams
        .enforce_limits_for_model(model, PoolKind::Chat);
    if let Some(exceeded) = Caller::Bearer(user)
        .limit_exceeded(state, model, enforce_limits)
        .await
    {
        return Err(LoopError::RateLimited(exceeded));
    }
    Ok(RecordParams {
        model: model.to_string(),
        enforce_limits,
        ..record.clone()
    })
}

/// A single-round-trip `/v1` call that passed its limit gate: the slot it is
/// dispatched on, the model that slot serves, and whether that model's pool
/// enforces limits.
struct Admitted {
    acquired: Acquired,
    real_model: String,
    enforce_limits: bool,
}

impl Admitted {
    fn record(&self, user: &UserCtx, usage: UsageKind) -> RecordParams {
        RecordParams::v1(user, usage, self.real_model.clone(), self.enforce_limits)
    }
}

/// Whose limits a call is checked against.
#[derive(Clone, Copy)]
enum Caller<'a> {
    /// A `/v1` bearer: its owner's rules and the token's own.
    Bearer(&'a UserCtx),
    /// A signed-in user of the chat UI, which has no token: their own rules,
    /// refused exactly as a chat message is. `role_ids` are the user's
    /// resolved groups, the ones their pool access was built from.
    Session {
        user_id: &'a str,
        role_ids: &'a [String],
    },
}

impl Caller<'_> {
    async fn limit_exceeded(
        self,
        state: &RamaState,
        model: &str,
        enforce_limits: bool,
    ) -> Option<aiplane_core::server::limits::LimitExceeded> {
        match self {
            Caller::Bearer(user) => {
                state
                    .limit_exceeded(
                        user.principal.subject_id(),
                        &state.limit_role_ids(&user.principal),
                        Some(&user.token_id),
                        model,
                        enforce_limits,
                    )
                    .await
            }
            Caller::Session { user_id, role_ids } => {
                state
                    .limit_exceeded(user_id, role_ids, None, model, enforce_limits)
                    .await
            }
        }
    }

    /// The refusal for an over-budget call, in this caller's envelope.
    async fn refusal(
        self,
        state: &RamaState,
        model: &str,
        enforce_limits: bool,
    ) -> Option<Response> {
        let exceeded = self.limit_exceeded(state, model, enforce_limits).await?;
        Some(match self {
            Caller::Bearer(_) => limit_exceeded_response(&exceeded),
            Caller::Session { .. } => aiplane_api::pages::chat::json_api::over_budget(&exceeded),
        })
    }
}

/// Route `model` to a `kind` pool, gating `caller` on its limits first.
///
/// The model is resolved and gated before a slot is taken, so an over-budget
/// caller gets its 429 even from a saturated pool, and a refused call neither
/// holds capacity nor counts as a dispatch.
async fn admit(
    state: &RamaState,
    caller: Caller<'_>,
    model: &str,
    kind: PoolKind,
    access: &PoolAccess,
) -> Result<Admitted, Response> {
    let gate = async |real_model: &str| -> Result<bool, Response> {
        let enforce_limits = state.upstreams.enforce_limits_for_model(real_model, kind);
        match caller.refusal(state, real_model, enforce_limits).await {
            Some(refusal) => Err(refusal),
            None => Ok(enforce_limits),
        }
    };
    let checked = state
        .upstreams
        .resolve_route_access(model, kind, access)
        .map_err(route_error_response)?;
    let mut enforce_limits = gate(&checked).await?;
    let priority = match caller {
        Caller::Bearer(user) => user.priority,
        Caller::Session { role_ids, .. } => state.config().gateway.priority_enabled.then(|| {
            state
                .rbac
                .priority_for_roles(role_ids, state.config().gateway.default_priority)
        }),
    };
    let acquired = aiplane_core::server::upstreams::route_or_wait(
        &state.upstreams,
        model,
        kind,
        access,
        if priority.is_some() {
            state.upstream_wait()
        } else {
            std::time::Duration::ZERO
        },
        None,
        priority,
    )
    .await
    .map_err(route_error_response)?;
    let real_model = acquired.resolved_model().to_string();
    // A backend's health can change between resolving and acquiring; what
    // is dispatched is what must have passed the gate.
    if real_model != checked {
        enforce_limits = gate(&real_model).await?;
    }
    Ok(Admitted {
        acquired,
        real_model,
        enforce_limits,
    })
}

/// A `429 Too Many Requests` with an OpenAI-shaped error envelope and a
/// `Retry-After` header, naming the breached limit.
pub(crate) fn limit_exceeded_response(e: &aiplane_core::server::limits::LimitExceeded) -> Response {
    let msg = e.to_string();
    let body = json!({
        "error": {
            "message": msg,
            "type": "rate_limit_exceeded",
            "code": "rate_limit_exceeded",
        }
    });
    Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header(rama::http::header::CONTENT_TYPE, "application/json")
        .header(
            rama::http::header::RETRY_AFTER,
            e.retry_after_secs.to_string(),
        )
        .body(body.to_string().into())
        .unwrap_or_else(|_| {
            error_response(StatusCode::TOO_MANY_REQUESTS, "rate_limit_exceeded", &msg)
        })
}

/// Token counts from a buffered JSON body, or the empty count if it doesn't
/// parse / carries no `usage`.
fn tokens_from_bytes(bytes: &Bytes) -> usage::TokenCounts {
    serde_json::from_slice::<Value>(bytes)
        .map(|v| usage::usage_from_value(&v))
        .unwrap_or_default()
}

fn response_metrics(kind: UsageKind, bytes: &Bytes) -> (usage::TokenCounts, UnitUsage) {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return (usage::TokenCounts::default(), UnitUsage::default());
    };
    let mut units = usage::units_from_value(&value);
    if kind == UsageKind::Transcription && units.input.is_none() {
        units.input = value.get("duration").and_then(Value::as_f64);
    }
    if kind == UsageKind::Image {
        units.output = aiplane_features::server::image_gen::image_output_units_from_value(&value)
            .or(units.output);
    }
    let mut counts = usage::usage_from_value(&value);
    // Some backends report only `total_tokens` (vLLM for a rerank). An
    // embedding or a rerank generates nothing, so all of them are input and
    // priced so.
    if matches!(kind, UsageKind::Embedding | UsageKind::Rerank) && counts.completion.is_none() {
        counts.prompt = counts.prompt.or(counts.total);
    }
    (counts, units)
}

fn request_units(kind: UsageKind, body: &Bytes) -> UnitUsage {
    match kind {
        UsageKind::Speech => serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|value| {
                value
                    .get("input")
                    .and_then(Value::as_str)
                    .map(|text| UnitUsage {
                        input: Some(text.chars().count() as f64),
                        output: None,
                    })
            })
            .unwrap_or_default(),
        _ => UnitUsage::default(),
    }
}

fn image_edit_units(fields: &[MultipartField]) -> Option<f64> {
    aiplane_features::server::image_gen::image_units(
        fields
            .iter()
            .filter(|field| field.name == "image" || field.name == "image[]")
            .count(),
    )
}

fn prefer_positive(primary: Option<f64>, fallback: Option<f64>) -> Option<f64> {
    primary.filter(|value| *value > 0.0).or(fallback)
}

/// `POST /v1/chat/completions`. Two paths under one handler:
///
/// * **Byte-dumb proxy** — forwards the upstream response 1:1 to the
///   client (streaming or not). Used only when the user has no gateway
///   tool grants at all: there's nothing to inject, so we just route
///   bytes (and never intercept a client's own tool loop).
/// * **Gateway-tool path** — taken whenever the user has gateway tool
///   grants, *including* when the client also brought its own `tools`
///   array. `runner::inject_tools` unions the gateway definitions into
///   the client's set (de-duped by name), then we either stream (via
///   `stream_with_tools`) or buffer (via
///   `runner::run_with_tools`). Both flavours intercept gateway-owned
///   `tool_calls`, run the tool server-side, and continue the loop —
///   the client never sees those calls. Client-owned `tool_calls` are
///   passed straight through so the client keeps driving its own tools;
///   a turn that mixes both yields back to the client (see
///   `run_with_tools` / `drive_streaming_tool_loop` for the why).
///
/// Responses on the buffered gateway-tool path carry an
/// `x-gateway-tool-rounds` header so operators can tell at a glance
/// whether the loop fired.
/// Build the per-request [`ToolContext`] for the `/v1` proxy tool loops.
///
/// Unlike the chat-UI driver's `build_tool_context`, the proxy paths have no
/// persisted chat turn — so there is no `session_id`/`assistant_turn_id`, no
/// filename reservation set, and no live browser to prompt (`chat_feedback`).
/// Both the buffered (`chat_completions`) and streaming
/// (`stream_with_tools`) loops build the context through here so
/// the ~15-field literal lives in exactly one place and can't drift.
fn proxy_tool_ctx(
    state: &Arc<RamaState>,
    principal: aiplane_core::server::principal::Principal,
    token_id: String,
    // The caller's resolved access, built once per request from the bearer
    // token (`pool_access_for_token`). Passed in rather than rebuilt from
    // the principal, which cannot express the token's model allowlist — a
    // tool that routed on roles alone would be a way around it.
    pool_access: aiplane_core::server::upstreams::PoolAccess,
    client_ip: Option<String>,
    model: Option<String>,
) -> ToolContext {
    ToolContext {
        principal,
        // A `/v1` request is never an agent run, even on a `gws_` token: the
        // caller drives the loop, so there is no chain to carry.
        agent: None,
        personal_agent: None,
        personal_execution: None,
        classification: None,
        pending_actions: None,
        pending_execution_facts: None,
        call_id: None,
        token_id: Some(token_id),
        pool_access,
        db: state.db.clone(),
        s3: state
            .config()
            .chat
            .s3
            .as_ref()
            .map(|cfg| std::sync::Arc::new(cfg.clone())),
        // No persistent chat turn on the proxy paths.
        assistant_turn_id: None,
        session_id: None,
        client_ip,
        geoip: state.geoip(),
        // No live turn / browser to prompt on the proxy paths.
        chat_feedback: None,
        // No turn → nothing to reserve filenames against. The upload tools
        // refuse to run here anyway (they require `assistant_turn_id`).
        attachment_reservations: None,
        indexer: state.indexer.clone(),
        image_gen: Some(aiplane_features::server::image_gen::ImageGenerator::new(
            state.upstreams.clone(),
            state.http.clone(),
            state.usage.clone(),
            state.db.clone(),
        )),
        // Shared with the chat path: a `/v1` client asking for OCR text hits
        // the same derivative cache and the same concurrency gate.
        ocr: Some(state.ocr.clone()),
        // Per-request sandbox lease (the /v1 loop = one turn), so a client's
        // multi-round `run_in_sandbox` reuses one container. `None` when the
        // sandbox isn't configured. Released when the loop ends (see runner).
        sandbox_lease: state
            .sandbox_client()
            .clone()
            .map(aiplane_runtime::server::tools::sandbox::SandboxLease::new),
        // The browser session's own container (see `ToolContext`), only where
        // the runner reports egress. Released with the loop, below.
        browser_lease: state
            .sandbox_client()
            .clone()
            .filter(|c| c.egress_available())
            .map(aiplane_runtime::server::tools::sandbox::SandboxLease::new),
        crypto: Some(state.crypto.clone()),
        // Push works without a chat turn — it lands on the user's phone, not
        // in a conversation — so a /v1 caller's model can notify too. Still
        // one notification per request: the latch rides this context.
        push: state
            .push
            .clone()
            .map(aiplane_runtime::server::tools::PushNotifier::new),
        model,
        // A `/v1` request is answered in one go; there is no turn to resume.
        suspend: aiplane_runtime::suspend::Suspend::Unavailable,
        granted_tools: None,
    }
}

/// One upstream round for the buffered `/v1` tool loop: acquire a slot for
/// `model`, POST the (already model-rewritten) `body_value`, and return the
/// upstream status + raw bytes. Emits exactly one usage row per attempt —
/// including a 502 row on a transport/read failure, matching `forward` — so
/// error accounting stays consistent across paths. Factored out of the
/// `run_with_tools` closure in [`chat_completions`] so that ~70-line
/// acquire/send/emit dance is named instead of nested three closures deep.
/// How many *extra* replicas to try when a dispatch fails before the client has
/// been given anything.
///
/// A transport failure or a gateway-class upstream status means this replica
/// produced no answer, so nothing has been billed, streamed or observed — and
/// the pool very likely has another replica that works. Returning the error
/// instead makes the client's whole turn depend on the one replica the router
/// happened to pick, which is what "the backend went down and Claude Code
/// broke" actually was. Bounded at two so a genuinely dead pool still fails
/// promptly rather than walking every backend on every round.
const DISPATCH_RETRIES: u32 = 2;

/// One upstream round for the buffered tool loop, retrying on another replica
/// when a dispatch fails outright.
///
/// The retry is safe precisely because it is pre-response: a transport error or
/// a `502`/`503`/`504` means the upstream never produced a completion, so there
/// is nothing to duplicate. A `4xx`, or any `5xx` the model server generated
/// itself, is relayed untouched — those are answers, and retrying them would
/// hide a real rejection behind a slower one.
///
/// The failing replica is marked unhealthy before the retry, so the re-route
/// skips it (and the health probe restores it within a second once it answers
/// again).
#[allow(clippy::too_many_arguments)]
async fn forward_one_round(
    state: &Arc<RamaState>,
    model: &str,
    user: &UserCtx,
    access: &aiplane_core::server::upstreams::PoolAccess,
    headers: &HeaderMap,
    rec: &RecordParams,
    body_value: Value,
    served_by: Option<&std::sync::Mutex<Option<String>>>,
) -> Result<(u16, Bytes), LoopError> {
    let mut last: Option<LoopError> = None;
    let mut context = state
        .upstreams
        .chat_context_requirement(model, access, &body_value);
    for attempt in 0..=DISPATCH_RETRIES {
        match forward_one_round_once(
            state,
            model,
            user,
            access,
            headers,
            rec,
            body_value.clone(),
            served_by,
            context,
        )
        .await
        {
            Ok((_, _, Some(wider))) if attempt < DISPATCH_RETRIES => {
                context = Some(wider);
            }
            Ok((status, _, _)) if is_retryable_dispatch_status(status) => {
                tracing::warn!(
                    model,
                    status,
                    attempt,
                    "upstream answered with a gateway-class error — trying another replica"
                );
                last = Some(LoopError::Upstream(format!(
                    "upstream returned HTTP {status}"
                )));
            }
            Ok((status, bytes, _)) => return Ok((status, bytes)),
            Err(LoopError::Upstream(msg)) => {
                tracing::warn!(
                    model, attempt, error = %msg,
                    "dispatch failed before any response — trying another replica"
                );
                last = Some(LoopError::Upstream(msg));
            }
            // Anything else is our own error (a malformed body, an exhausted
            // loop) and will fail identically on every replica.
            Err(other) => return Err(other),
        }
    }
    Err(last.unwrap_or_else(|| LoopError::Upstream("no replica accepted the request".into())))
}

/// Statuses that mean "this replica did not answer", as opposed to "this is the
/// answer". Only these are retried elsewhere.
fn is_retryable_dispatch_status(status: u16) -> bool {
    matches!(status, 502..=504)
}

#[allow(clippy::too_many_arguments)]
async fn forward_one_round_once(
    state: &Arc<RamaState>,
    model: &str,
    user: &UserCtx,
    access: &aiplane_core::server::upstreams::PoolAccess,
    headers: &HeaderMap,
    rec: &RecordParams,
    mut body_value: Value,
    // Where to record the backend this round picked, for the response header.
    // Only the *first* round writes: that is the round the affinity decision
    // was made for, and on a multi-round turn later rounds may differ.
    served_by: Option<&std::sync::Mutex<Option<String>>>,
    context: Option<i64>,
) -> Result<(u16, Bytes, Option<i64>), LoopError> {
    // Re-derived per round rather than passed in: the key comes from the system
    // prompt plus the first user turn, which the loop never rewrites, so every
    // round of one tool loop keys identically and stays on the replica holding
    // the conversation's KV prefix. That is the case where affinity pays most —
    // each round resends the whole (growing) conversation.
    let affinity =
        aiplane_core::server::upstreams::affinity::hint_for_request(headers, &body_value);
    let dispatch_model = if context.is_some() { model } else { &rec.model };
    let acquired = if rec.priority.is_some() || context.is_some() {
        aiplane_core::server::upstreams::route_or_wait_with_context(
            &state.upstreams,
            dispatch_model,
            PoolKind::Chat,
            access,
            state.upstream_wait(),
            Some(&affinity),
            rec.priority,
            context,
        )
        .await
        .map_err(LoopError::Route)?
    } else {
        state
            .upstreams
            .acquire_for_access_affine(dispatch_model, PoolKind::Chat, access, Some(&affinity))
            .map_err(|e| LoopError::Upstream(e.to_string()))?
    };
    let rec = chat_record_for_backend(state, user, rec, &acquired).await?;
    set_model_in_value(&mut body_value, &rec.model);
    state
        .upstreams
        .apply_priority(&acquired, &mut body_value, rec.priority);
    let backend_name = acquired.backend().name.clone();
    let started = Instant::now();
    let serialized = serde_json::to_vec(&body_value)
        .map_err(|e| LoopError::Upstream(format!("serialise: {e}")))?;
    let url = format!("{}/chat/completions", acquired.backend().base_url);
    let mut http = state.http.post(&url).header("accept-encoding", "identity");
    for (name, value) in headers {
        if is_request_header_forwarded(name) {
            http = http.header(name.as_str(), value.as_bytes());
        }
    }
    http = http.header("content-type", "application/json");
    if let Some(key) = acquired.backend().api_key.as_deref() {
        http = http.bearer_auth(key);
    }
    http = config::apply_extra_headers(http, &acquired.backend().extra_headers);
    // A backend was contacted, so the call is counted either way — a
    // transport/read failure records a 502 row (parallel to `forward`).
    let resp = match http.body(serialized).send().await {
        Ok(r) => r,
        Err(e) => {
            // Take it out of rotation so the caller's retry lands elsewhere.
            // The health probe puts it back within a second of it answering.
            acquired.backend().set_healthy(false);
            drop(acquired);
            rec.emit(
                &state.usage,
                &backend_name,
                StatusCode::BAD_GATEWAY.as_u16(),
                started,
                usage::TokenCounts::default(),
            );
            return Err(LoopError::Upstream(e.to_string()));
        }
    };
    let status = resp.status().as_u16();
    let bytes = match capped_read::read_capped(resp, capped_read::MODEL_ANSWER_BYTES)
        .await
        .map(Bytes::from)
    {
        Ok(b) => b,
        Err(e) => {
            acquired.backend().set_healthy(false);
            drop(acquired);
            rec.emit(
                &state.usage,
                &backend_name,
                StatusCode::BAD_GATEWAY.as_u16(),
                started,
                usage::TokenCounts::default(),
            );
            return Err(LoopError::Upstream(e.to_string()));
        }
    };
    let wider = context.and_then(|_| {
        state
            .upstreams
            .wider_context_requirement(model, access, &acquired, status, &bytes)
    });
    if wider.is_none()
        && let Some(cell) = served_by
        && let Ok(mut slot) = cell.lock()
        && slot.is_none()
    {
        *slot = Some(backend_name.clone());
    }
    drop(acquired);
    rec.emit(
        &state.usage,
        &backend_name,
        status,
        started,
        tokens_from_bytes(&bytes),
    );
    Ok((status, bytes, wider))
}

/// Byte-faithful `/v1/chat/completions` passthrough for a caller with no
/// gateway tool grants: apply admin defaults to the already resolved and
/// limit-checked `real_model`, rewrite the outgoing `model` to it, and stream
/// the upstream response through 1:1 (any client-driven tool loop is left
/// untouched). Factored out of [`chat_completions`] so its prologue reads as
/// prologue + a three-way dispatch.
async fn chat_bytedumb(
    state: &Arc<RamaState>,
    user: &UserCtx,
    model: &str,
    real_model: &str,
    access: &aiplane_core::server::upstreams::PoolAccess,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Prefix-affinity key, parsed from the client's body as-is. Best-effort:
    // an unparseable body simply routes by load (and would fail upstream
    // anyway). See `upstreams::affinity` for why this matters more than
    // balancing on self-hosted replicas.
    let affinity = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .map(|v| aiplane_core::server::upstreams::affinity::hint_for_request(&headers, &v))
        .unwrap_or_default();
    // Admin sampling/reasoning defaults key on the *real* model id (so an
    // alias inherits the target's defaults). Client keys still win —
    // `apply_defaults` only fills missing top-level fields. Then rewrite the
    // outgoing `model` to the real id (upstreams don't know the alias).
    let body =
        aiplane_core::server::model_defaults::apply_defaults_to_bytes(&state.db, real_model, body)
            .await;
    let mut context = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|request| {
            state
                .upstreams
                .chat_context_requirement(model, access, &request)
        });
    let dispatch_model = if context.is_some() { model } else { real_model };
    let rec = RecordParams::v1(
        user,
        UsageKind::Chat,
        real_model.to_string(),
        state
            .upstreams
            .enforce_limits_for_model(real_model, PoolKind::Chat),
    );
    // Dispatch, retrying on another replica while the client has seen nothing.
    // A replica that fails to answer must not cost the request: that is the
    // whole difference between an upstream restart being invisible and it
    // ending someone's turn.
    let mut last: Option<String> = None;
    for attempt in 0..=DISPATCH_RETRIES {
        let acquired = match aiplane_core::server::upstreams::route_or_wait_with_context(
            &state.upstreams,
            dispatch_model,
            PoolKind::Chat,
            access,
            state.upstream_wait(),
            Some(&affinity),
            user.priority,
            context,
        )
        .await
        {
            Ok(a) => a,
            Err(e) => return route_error_response(e),
        };
        let actual_model = acquired.resolved_model().to_owned();
        let round_rec = match chat_record_for_backend(state, user, &rec, &acquired).await {
            Ok(record) => record,
            Err(error) => return loop_error_response(error),
        };
        let body = rewrite_model_in_bytes(body.clone(), &actual_model);
        let payload = match forwarded_priority_body(state, &acquired, body, user.priority) {
            Ok(payload) => payload,
            Err(_) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "serialization_error",
                    &t(Lang::from_request(&headers), "priority-error-internal"),
                );
            }
        };
        match forward_streaming(
            state,
            acquired,
            Method::POST,
            "chat/completions",
            headers.clone(),
            payload,
            round_rec,
            context.map(|_| (model, access)),
        )
        .await
        {
            Ok((_, Some(wider))) if attempt < DISPATCH_RETRIES => context = Some(wider),
            Ok((resp, _)) => return with_resolved_model_header(resp, model, &actual_model),
            Err(msg) => {
                tracing::warn!(
                    model = %real_model, attempt, error = %msg,
                    "dispatch failed before any response — trying another replica"
                );
                last = Some(msg);
            }
        }
    }
    error_response(
        StatusCode::BAD_GATEWAY,
        "upstream_unreachable",
        &last.unwrap_or_else(|| "no replica accepted the request".into()),
    )
}

pub async fn chat_completions(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    // Captured before the split so the socket extension is still reachable.
    let client_ip = state.client_ip(&req);
    let (parts, body) = req.into_parts();
    let user = match require_bearer(&state, &parts.headers).await {
        Ok(u) => u,
        Err(refusal) => return refusal.into_response(),
    };
    let body = match read_body_to_bytes(body).await {
        Ok(b) => b,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg),
    };
    let body = strip_stream_options_when_not_streaming(body);
    let Some(model) = parse_model_field(&body) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body is missing a string `model` field",
        );
    };
    let request_value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("body is not valid JSON: {error}"),
            );
        }
    };

    // The token's whole tool surface, resolved in one place (see
    // `api_tool_layer`): what to advertise, and the overlay that dispatches it.
    // Empty when the token's master tool switch is off (the default), which is
    // what selects the byte-dumb passthrough below.
    let (allowed_tools, auto_tools, user_mcp) = state.api_tool_layer(&user).await;

    // Byte-dumb proxy: only when the user has no gateway tool grants.
    // There's nothing to inject, so route bytes 1:1 and leave any
    // client-driven tool loop untouched. When the user *does* have
    // grants we fall through to the gateway-tool path even if the
    // client brought its own `tools` — `inject_tools` unions ours in
    // and the loop runs gateway-owned calls while passing client-owned
    // ones through.
    // Per-user pool access: a model served only by pools this caller can't
    // reach routes as `UnknownModel` → 404, identical to a nonexistent model.
    let access = state.pool_access_for_token(&user).for_request(&model);
    let (routing_model, automatic_decision) = match resolve_automatic_chat_route(
        &state,
        &user,
        &model,
        &request_value,
        &access,
        &parts.headers,
        !allowed_tools.is_empty() || !auto_tools.is_empty(),
        &OpenAiRefusals,
    )
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let route_access = match &automatic_decision {
        Some(decision) => {
            access.for_route_targets(&decision.alias, [decision.effective_target.as_str()])
        }
        None => access.clone(),
    };

    // Resolve aliases + fallback once, up front: the tool loops acquire per
    // round (flattening errors into `LoopError::Upstream` → 503, so they can't
    // distinguish an unknown model), and every round must dispatch the *same*
    // resolved real id. This maps the OpenAI 404/503 before streaming starts
    // and yields the real id to forward. Resolved **without** taking a slot:
    // every dispatch below acquires its own, so a guard acquired here would be
    // dropped unused — holding capacity the request never spends and counting
    // as a dispatch it never made (which, on a dispatch-balanced picker, locks
    // the two acquisitions into strict alternation and pins every real
    // dispatch to one replica). The outage wait still applies.
    let real_model = match resolve_or_wait(&state, &routing_model, &route_access).await {
        Ok(id) => id,
        Err(e) => {
            return with_automatic_route_headers(
                route_error_response(e),
                automatic_decision.as_ref(),
            );
        }
    };
    // The limits come before the content guard, so a caller over budget does
    // not cost a guard inference on the way to its 429.
    if let Some(resp) = limit_check_for_model(&state, &user, &real_model, PoolKind::Chat).await {
        return with_automatic_route_headers(resp, automatic_decision.as_ref());
    }
    if let Some(response) =
        enforce_content_guard(&state, &user, &request_value, &routing_model, &route_access).await
    {
        return with_automatic_route_headers(response, automatic_decision.as_ref());
    }
    if allowed_tools.is_empty() && auto_tools.is_empty() {
        let response = chat_bytedumb(
            &state,
            &user,
            &routing_model,
            &real_model,
            &route_access,
            parts.headers,
            body,
        )
        .await;
        return with_automatic_route_headers(response, automatic_decision.as_ref());
    }

    // Defaults key on the resolved real id, same as the byte-dumb path.
    let body =
        aiplane_core::server::model_defaults::apply_defaults_to_bytes(&state.db, &real_model, body)
            .await;

    // Gateway-tool path: inject definitions, then run either the
    // streaming intercept or the buffered runner.
    let mut request_body: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("body is not valid JSON: {err}"),
            );
        }
    };
    // Rewrite the body's `model` to the real id so every upstream round in the
    // loop (which serialises `request_body`) targets the resolved model.
    set_model_in_value(&mut request_body, &real_model);

    let wants_streaming = request_body
        .get("stream")
        .and_then(|s| s.as_bool())
        .unwrap_or(false);
    if wants_streaming {
        let resp = stream_with_tools(
            state.clone(),
            user.clone(),
            real_model.clone(),
            routing_model.clone(),
            route_access.clone(),
            parts.headers.clone(),
            client_ip.clone(),
            request_body,
            allowed_tools,
            auto_tools,
            user_mcp,
            Box::new(OpenAiSink),
        )
        .await;
        let response = with_resolved_model_header(resp, &model, &real_model);
        return with_automatic_route_headers(response, automatic_decision.as_ref());
    }
    let outcome = buffered_with_tools(
        &state,
        &user,
        &real_model,
        &routing_model,
        route_access,
        parts.headers,
        client_ip,
        request_body,
        &allowed_tools,
        &auto_tools,
        &user_mcp,
    )
    .await;

    let outcome = match outcome {
        Ok(o) => o,
        Err(err) => return loop_error_response(err),
    };

    let served_by = outcome.backend.clone();
    let resp = Response::builder()
        .status(StatusCode::from_u16(outcome.status).unwrap_or(StatusCode::OK))
        .header(rama::http::header::CONTENT_TYPE, "application/json")
        .header("x-gateway-tool-rounds", outcome.rounds.to_string())
        .body(outcome.body.into())
        .map(|resp| with_budget_header(resp, outcome.budget_exhausted))
        .unwrap_or_else(|err| {
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                &format!("building response: {err}"),
            )
        });
    let resp = match served_by.as_deref() {
        Some(b) => with_backend_header(resp, b),
        None => resp,
    };
    let response = with_resolved_model_header(resp, &model, &real_model);
    with_automatic_route_headers(response, automatic_decision.as_ref())
}

pub async fn enforce_content_guard(
    state: &RamaState,
    user: &UserCtx,
    request: &Value,
    model: &str,
    access: &PoolAccess,
) -> Option<Response> {
    match classification_detector::evaluate_for_model(
        state,
        &Payer::of_turn(
            &user.principal,
            None,
            Some(user.user_email.clone()).filter(|email| !email.is_empty()),
            UsageSource::V1Api,
        ),
        request,
        model,
        access,
    )
    .await
    {
        Ok(Decision::Allow) => None,
        Ok(Decision::Confirm) => Some(error_response(
            StatusCode::CONFLICT,
            "content_confirmation_required",
            "Content requires user confirmation before it can be sent to this model.",
        )),
        Ok(Decision::Deny) => Some(error_response(
            StatusCode::FORBIDDEN,
            "content_policy_denied",
            "Content policy prevents sending this request to the selected model.",
        )),
        Err(error) => Some(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "content_guard_unavailable",
            &error,
        )),
    }
}

/// The bearer caller's limits, asked of the selector an automatic route is
/// about to ask on its behalf.
struct CallerGate<'a> {
    state: &'a RamaState,
    user: &'a UserCtx,
}

impl SelectorGate for CallerGate<'_> {
    fn priority(&self) -> Option<aiplane_core::server::priority::Priority> {
        self.user.priority
    }
    fn wait_budget(&self) -> std::time::Duration {
        self.state.upstream_wait()
    }

    async fn admit(
        &self,
        selector_model: &str,
    ) -> Result<(), aiplane_core::server::automatic_routing::SelectorAdmissionError> {
        match limit_exceeded_for_model(self.state, self.user, selector_model, PoolKind::SystemOne)
            .await
        {
            Some(exceeded) => Err(
                aiplane_core::server::automatic_routing::SelectorAdmissionError::Limited(exceeded),
            ),
            None => Ok(()),
        }
    }
}

/// Resolve `requested_model` through its automatic route, if it names one.
/// Every refusal renders in the caller's envelope through `refusals`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_automatic_chat_route(
    state: &Arc<RamaState>,
    user: &UserCtx,
    requested_model: &str,
    request_body: &Value,
    access: &aiplane_core::server::upstreams::PoolAccess,
    headers: &HeaderMap,
    has_gateway_tools: bool,
    refusals: &(dyn Refusals + Sync),
) -> Result<(String, Option<AutomaticRouteDecision>), Response> {
    let session_id = headers
        .get("x-gateway-session-id")
        .or_else(|| headers.get("x-gateway-session"))
        .and_then(|value| value.to_str().ok())
        .or_else(|| request_body.get("session_id").and_then(Value::as_str))
        .or_else(|| {
            request_body
                .pointer("/metadata/session_id")
                .and_then(Value::as_str)
        });
    let routing_state = routing_state(request_body, has_gateway_tools);
    let affinity = session_id.map(|session| AutomaticRouteAffinity {
        principal: &user.token_id,
        session,
    });
    let lang = Lang::from_request(headers);
    let gate = CallerGate { state, user };
    let decision = state
        .automatic_router
        .select(requested_model, &routing_state, access, affinity, &gate)
        .await
        .map_err(|error| automatic_route_error_response(error, lang, refusals))?;
    let Some(decision) = decision else {
        return Ok((requested_model.to_string(), None));
    };
    record_selector_usage(state, user, &decision);
    Ok((decision.effective_target.clone(), Some(decision)))
}

fn routing_state(request_body: &Value, has_gateway_tools: bool) -> Value {
    if !has_gateway_tools
        || request_body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty())
    {
        return request_body.clone();
    }
    let mut state = request_body.clone();
    if let Some(object) = state.as_object_mut() {
        object.insert("tools".into(), json!([{}]));
    }
    state
}

fn automatic_route_error_response(
    error: AutomaticRoutingError,
    lang: Lang,
    refusals: &(dyn Refusals + Sync),
) -> Response {
    match error {
        AutomaticRoutingError::AliasNotAllowed(alias) => {
            refusals.route_error(RouteError::ModelNotAllowed(alias))
        }
        AutomaticRoutingError::SelectorLimited(exceeded) => refusals.rate_limited(&exceeded),
        AutomaticRoutingError::SelectorUnavailable(_) => refusals.refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "automatic_route_unavailable",
            &t(lang, "auto-route-error-unavailable"),
        ),
        AutomaticRoutingError::NoEligibleCandidates { .. }
        | AutomaticRoutingError::IneligibleFallback { .. } => {
            tracing::warn!(error = %error, "automatic route is temporarily unavailable");
            let mut response = refusals.refused(
                StatusCode::SERVICE_UNAVAILABLE,
                "automatic_route_unavailable",
                &t(lang, "auto-route-error-unavailable"),
            );
            response.headers_mut().insert(
                rama::http::header::RETRY_AFTER,
                rama::http::HeaderValue::from_static("5"),
            );
            response
        }
        AutomaticRoutingError::Load { .. } => {
            tracing::error!(error = %error, "loading automatic route failed");
            refusals.refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "automatic_route_error",
                &t(lang, "auto-route-error-internal"),
            )
        }
    }
}

/// The OpenAI error envelope, for `/v1/chat/completions` and `/v1/responses`.
pub(crate) struct OpenAiRefusals;

impl Refusals for OpenAiRefusals {
    fn route_error(&self, err: RouteError) -> Response {
        route_error_response(err)
    }

    fn rate_limited(&self, err: &aiplane_core::server::limits::LimitExceeded) -> Response {
        limit_exceeded_response(err)
    }

    fn refused(&self, status: StatusCode, code: &str, message: &str) -> Response {
        error_response(status, code, message)
    }
}

fn record_selector_usage(state: &RamaState, user: &UserCtx, decision: &AutomaticRouteDecision) {
    let (Some(backend), Some(usage)) = (
        decision.selector_backend.as_deref(),
        decision.selector_usage.as_ref(),
    ) else {
        return;
    };
    state.usage.emit(UsageRecord {
        created_at: Timestamp::now(),
        user_id: user.principal.subject_id().to_string(),
        user_email: Some(user.user_email.clone()).filter(|value| !value.is_empty()),
        token_id: Some(user.token_id.clone()),
        token_name: Some(user.token_name.clone()),
        source: UsageSource::V1Api,
        kind: UsageKind::SystemOne,
        backend: backend.to_string(),
        model: decision.selector_model.clone(),
        status: 200,
        duration_ms: decision.selector_duration_ms,
        prompt_tokens: usage.input_tokens,
        completion_tokens: usage.output_tokens,
        total_tokens: match (usage.input_tokens, usage.output_tokens) {
            (Some(input), Some(output)) => Some(input + output),
            _ => None,
        },
        cached_tokens: None,
        input_units: None,
        output_units: None,
        enforce_limits: state
            .upstreams
            .enforce_limits_for_model(&decision.selector_model, PoolKind::SystemOne),
        principal_kind: user.principal.kind(),
        agent_id: None,
        chain: None,
        stop_reason: None,
    });
}

pub(crate) fn with_automatic_route_headers(
    mut response: Response,
    decision: Option<&AutomaticRouteDecision>,
) -> Response {
    let Some(decision) = decision else {
        return response;
    };
    for (name, value) in [
        ("x-gateway-route-alias", decision.alias.clone()),
        (
            "x-gateway-route-version",
            decision.policy_version.to_string(),
        ),
        ("x-gateway-route-reason", decision.reason.clone()),
        ("x-gateway-route-target", decision.effective_target.clone()),
    ] {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            rama::http::HeaderValue::from_str(&value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    if let Some(target) = decision.selected_target.as_deref()
        && let Ok(value) = rama::http::HeaderValue::from_str(target)
    {
        response
            .headers_mut()
            .insert("x-gateway-route-suggested-target", value);
    }
    if let Some(confidence) = decision.confidence
        && let Ok(value) = rama::http::HeaderValue::from_str(&confidence.to_string())
    {
        response
            .headers_mut()
            .insert("x-gateway-route-confidence", value);
    }
    if !response.headers().contains_key("x-gateway-resolved-model")
        && let Ok(value) = rama::http::HeaderValue::from_str(&decision.effective_target)
    {
        response
            .headers_mut()
            .insert("x-gateway-resolved-model", value);
    }
    response
}

/// `X-Gateway-Tool-Budget-Exhausted: true` when the gateway closed the turn
/// because its round budget ran out. Buffered responses only: a stream's
/// headers leave before the budget is known, so there the body signal is the
/// only one.
pub(crate) fn with_budget_header(mut response: Response, budget_exhausted: bool) -> Response {
    if budget_exhausted {
        response.headers_mut().insert(
            "x-gateway-tool-budget-exhausted",
            rama::http::HeaderValue::from_static("true"),
        );
    }
    response
}

pub(crate) fn loop_error_response(err: LoopError) -> Response {
    match err {
        LoopError::Route(error) => route_error_response(error),
        LoopError::RateLimited(limit) => limit_exceeded_response(&limit),
        LoopError::MalformedRequest(m) => {
            error_response(StatusCode::BAD_REQUEST, "invalid_request", &m)
        }
        LoopError::Upstream(m) => {
            error_response(StatusCode::SERVICE_UNAVAILABLE, "upstream_unreachable", &m)
        }
        LoopError::MalformedUpstream(m) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            &format!("upstream returned unparseable JSON: {m}"),
        ),
        err @ LoopError::ToolBudgetExhausted(_) => error_response(
            StatusCode::BAD_GATEWAY,
            runner::TOOL_BUDGET_EXHAUSTED_CODE,
            &err.to_string(),
        ),
    }
}

/// Buffered passthrough for `POST /v1/audio/transcriptions`. Parses the
/// multipart body, runs the `file` part through `vad::trim_silence`
/// (silence trimming before Whisper, see `vad.rs` for the why), then
/// rebuilds the multipart body with a fresh boundary before forwarding
/// upstream.
pub async fn transcribe(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let user = match require_bearer(&state, &parts.headers).await {
        Ok(u) => u,
        Err(refusal) => return refusal.into_response(),
    };
    let body = match read_body_to_bytes(body).await {
        Ok(b) => b,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg),
    };
    // Model is parsed inside; `handle_transcription` fills the real model id
    // and the resolved `enforce_limits` flag into `rec` once routing has run.
    let rec = RecordParams::v1(&user, UsageKind::Transcription, String::new(), true);
    let access = state.pool_access_for_token(&user);
    handle_transcription(
        &state,
        Caller::Bearer(&user),
        parts.headers,
        body,
        rec,
        &access,
    )
    .await
}

/// `POST /api/v0/transcriptions` — session-authed mirror of
/// `/v1/audio/transcriptions` for the in-browser voice composer. Same
/// multipart shape; auth is the signed session cookie instead of a
/// bearer. Returns the upstream JSON (`{"text": "…"}`) verbatim so
/// `app.js` can drop it into the chat textarea.
pub async fn transcribe_session(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let session = match state.sessions.lookup_from_headers(&parts.headers).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return error_response(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "no active session — sign in at /auth/login",
            );
        }
        Err(err) => {
            tracing::warn!(error = %err, "session lookup");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "session lookup failed",
            );
        }
    };
    // Browser-composer transcription is part of chat-UI usage: source
    // `chat`, no API token. Email is best-effort (one indexed read) so the
    // per-user breakdown reads nicely; user_id is always present. Skipped
    // when metrics are disabled (no extra DB read on the kill-switched path).
    // Load the user once: for the usage-row email AND to resolve their gateway
    // groups, which gate both the pools they may reach and their limits.
    let user_row = match session_user(&state, &session.user_id).await {
        Ok(row) => row,
        Err(refusal) => return refusal,
    };
    let user_email = if state.usage.is_enabled() {
        user_row
            .as_ref()
            .map(|u| u.email.clone())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let access =
        state.pool_access_for(user_row.as_ref().map(|u| u.roles.as_slice()).unwrap_or(&[]));
    let rec = RecordParams {
        priority: state.config().gateway.priority_enabled.then(|| {
            state
                .rbac
                .priority_for_roles(&access.role_ids, state.config().gateway.default_priority)
        }),
        user_id: session.user_id.clone(),
        principal_kind: aiplane_core::server::principal::PrincipalKind::User,
        user_email,
        token_id: None,
        token_name: None,
        source: UsageSource::Chat,
        kind: UsageKind::Transcription,
        model: String::new(),
        // Overwritten in `handle_transcription` once the real model resolves.
        enforce_limits: true,
        input_units: None,
        output_units: None,
    };
    let body = match read_body_to_bytes(body).await {
        Ok(b) => b,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg),
    };
    let caller = Caller::Session {
        user_id: &session.user_id,
        role_ids: &access.role_ids,
    };
    handle_transcription(&state, caller, parts.headers, body, rec, &access).await
}

/// The signed-in user's row, whose groups decide the pools a voice call may
/// reach and the limits it is held to. A failed read refuses the call rather
/// than running it as a user without groups.
async fn session_user(
    state: &RamaState,
    user_id: &str,
) -> Result<Option<aiplane_core::server::db::users::User>, Response> {
    aiplane_core::server::db::users::find_by_id(&state.db, user_id)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, user_id, "reading the user for a voice call");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "could not read your account to check its access and limits; try again",
            )
        })
}

/// Shared body of both transcription handlers: parse → VAD-trim → rebuild
/// multipart → forward. Pulled out because the bearer/session paths
/// only differ in auth, and in whose limits `caller` names.
async fn handle_transcription(
    state: &RamaState,
    caller: Caller<'_>,
    mut headers: HeaderMap,
    body: Bytes,
    mut rec: RecordParams,
    access: &PoolAccess,
) -> Response {
    let fields = match parse_multipart_fields(&headers, body).await {
        Ok(f) => f,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg),
    };
    let Some(model) = fields
        .iter()
        .find(|f| f.name == "model")
        .and_then(|f| std::str::from_utf8(&f.bytes).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "multipart body missing required `model` field",
        );
    };

    // Resolve aliases + fallback before rebuilding the multipart body, so the
    // `model` part we forward carries the real id the upstream knows, and gate
    // the caller before any audio is decoded. The slot is held across the
    // (in-memory) VAD trim + rebuild below.
    let admitted = match admit(state, caller, &model, PoolKind::Transcription, access).await {
        Ok(admitted) => admitted,
        Err(refusal) => return refusal,
    };
    let mut trimmed_fields = trim_audio_field(fields);
    let real_model = admitted.real_model.clone();
    if real_model != model
        && let Some(field) = trimmed_fields.iter_mut().find(|f| f.name == "model")
    {
        field.bytes = Bytes::from(real_model.clone());
    }

    // Sub-threshold recording guard. Voxtral (and the other
    // realtime audio LLMs we serve) embed audio at ~25 tokens/s,
    // so anything below a couple hundred milliseconds either
    // produces zero embeddings outright (`Realtime model received
    // empty multimodal embeddings for 1 input tokens` in voxtral's
    // log — repeated thousands of times as the decode loop wedges)
    // or a token sequence too short to anchor meaningful output.
    // Reject in the gateway so the upstream never gets to spin its
    // wheels on a stray mis-click. 0.4 s is the floor; even a clipped
    // single-word utterance ("hi", "yes") comfortably clears that.
    //
    // Only enforces the floor for recordings we *can* measure (16 kHz
    // mono PCM-16 — the format the browser worklet emits and the
    // only one VAD accepts). API clients submitting other formats
    // bypass this check; their failure mode is bounded by the
    // upstream's own validation.
    const MIN_AUDIO_SECONDS: f64 = 0.4;
    // Decode the PCM duration at most once: it gates the sub-threshold check
    // below and doubles as the billable duration when the upload is 16 kHz
    // mono PCM (the common browser-worklet case).
    let file_bytes = trimmed_fields
        .iter()
        .find(|f| f.name == "file")
        .map(|f| &f.bytes);
    let pcm_seconds = file_bytes.and_then(|b| vad::pcm16_mono_16k_duration_seconds(b));
    if let Some(secs) = pcm_seconds
        && secs < MIN_AUDIO_SECONDS
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "audio_too_short",
            "Recording too short — speak for at least half a second.",
        );
    }

    let (new_body, content_type) = match build_multipart(&trimmed_fields) {
        Ok(v) => v,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg),
    };

    // Replace the inbound `Content-Type` so the boundary in the body
    // matches what we just generated. `Content-Length` is in the
    // request-header denylist (rebuilt-body length differs) so we don't
    // need to touch it.
    headers.remove(rama::http::header::CONTENT_TYPE);
    if let Ok(val) = rama::http::HeaderValue::from_str(&content_type) {
        headers.insert(rama::http::header::CONTENT_TYPE, val);
    }

    rec.model = real_model.clone();
    rec.input_units = file_bytes.and_then(|b| {
        pcm_seconds
            .or_else(|| vad::wav_duration_seconds(b))
            .or_else(|| vad::encoded_audio_duration_seconds(b.clone()))
    });
    rec.enforce_limits = admitted.enforce_limits;
    let resp = forward(
        state,
        admitted.acquired,
        Method::POST,
        "audio/transcriptions",
        headers,
        new_body,
        rec,
    )
    .await;
    with_resolved_model_header(resp, &model, &real_model)
}

/// If the field set contains a `file` part, run it through VAD trim and
/// overwrite the bytes/filename/content-type with the trimmed WAV.
/// Falls back to the original part on any rejection (wrong format,
/// nothing to trim, pure silence) so this path can't break a
/// transcription that would otherwise have succeeded.
fn trim_audio_field(fields: Vec<MultipartField>) -> Vec<MultipartField> {
    let mut out = Vec::with_capacity(fields.len());
    for mut f in fields {
        if f.name == "file"
            && !f.bytes.is_empty()
            && let Some(trimmed) = vad::trim_silence(&f.bytes)
        {
            f.bytes = trimmed.bytes;
            f.filename = Some(trimmed.filename.to_string());
            f.content_type = Some(trimmed.content_type.to_string());
        }
        out.push(f);
    }
    out
}

/// `POST /v1/embeddings` — OpenAI-compatible text embeddings, relayed to the
/// **Embedding** pool. A shared embedding surface other services can call
/// instead of wiring their own backend; routing/health/keying all go through
/// the gateway like chat and transcription do.
pub async fn embeddings(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    relay_by_model(
        &state,
        req,
        PoolKind::Embedding,
        UsageKind::Embedding,
        "embeddings",
    )
    .await
}

/// `POST /v1/rerank` — reranking, relayed to the **Rerank** pool's `/rerank`,
/// the same backends knowledge search reranks with. Request and response are
/// the backend's own dialect (Cohere, Jina and vLLM share `{model, query,
/// documents, top_n?}`); the gateway does not translate between dialects.
pub async fn rerank(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    relay_by_model(&state, req, PoolKind::Rerank, UsageKind::Rerank, "rerank").await
}

/// Byte-dumb proxy for a single-round-trip JSON endpoint: authenticate, read
/// the `model`, pick a healthy backend from the `kind` pool, rewrite `model`
/// to the resolved id and relay the request/response 1:1 to
/// `upstream_path`, metered as `usage`. No streaming and no tool injection.
async fn relay_by_model(
    state: &Arc<RamaState>,
    req: Request,
    kind: PoolKind,
    usage: UsageKind,
    upstream_path: &str,
) -> Response {
    let (parts, body) = req.into_parts();
    // Bearer required; no per-model RBAC gate here, matching the chat path.
    let user = match require_bearer(state, &parts.headers).await {
        Ok(u) => u,
        Err(refusal) => return refusal.into_response(),
    };
    let body = match read_body_to_bytes(body).await {
        Ok(b) => b,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg),
    };
    let Some(model) = parse_model_field(&body) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body is missing a string `model` field",
        );
    };
    let access = state.pool_access_for_token(&user);
    let admitted = match admit(state, Caller::Bearer(&user), &model, kind, &access).await {
        Ok(admitted) => admitted,
        Err(refusal) => return refusal,
    };
    let rec = admitted.record(&user, usage);
    let body = rewrite_model_in_bytes(body, &admitted.real_model);
    let resp = forward(
        state,
        admitted.acquired,
        Method::POST,
        upstream_path,
        parts.headers,
        body,
        rec,
    )
    .await;
    with_resolved_model_header(resp, &model, &admitted.real_model)
}

/// `POST /v1/systemone` — TypeSafe System One compatible typed decisions.
/// The body is relayed without interpreting the question schema; only the
/// model field is read for routing and rewritten when an alias resolves.
pub async fn system_one(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    relay_by_model(
        &state,
        req,
        PoolKind::SystemOne,
        UsageKind::SystemOne,
        "systemone",
    )
    .await
}

/// `POST /v1/images/generations` — OpenAI-compatible image generation.
/// Byte-dumb proxy, exactly like [`embeddings`]: authenticate, read the
/// `model`, pick a healthy backend from the **Image** pool, and relay the
/// request/response 1:1. The client gets the provider's response verbatim
/// (a `b64_json` payload or a `url`), which is the correct OpenAI-compatible
/// behaviour — we don't server-side-fetch a URL the client asked us to proxy.
/// (The chat `generate_image` tool takes a different path — it needs the
/// bytes in hand to re-host in S3 — via `server::image_gen`.)
pub async fn images_generations(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    relay_by_model(
        &state,
        req,
        PoolKind::Image,
        UsageKind::Image,
        "images/generations",
    )
    .await
}

/// `POST /v1/images/edits` — OpenAI-compatible image editing (multipart:
/// `image` file + `prompt` + `model`). Mirrors [`transcribe`]'s multipart
/// relay: parse fields, resolve the `model` alias, rewrite that field to the
/// real id, rebuild the body, and forward 1:1 to the Image pool. Whether the
/// chosen backend actually supports editing is the upstream's concern here
/// (the chat `edit_image` tool gates on `supports_edit`; this raw API surface
/// stays a thin proxy).
pub async fn images_edits(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let user = match require_bearer(&state, &parts.headers).await {
        Ok(u) => u,
        Err(refusal) => return refusal.into_response(),
    };
    let mut headers = parts.headers;
    let body = match read_body_to_bytes(body).await {
        Ok(b) => b,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg),
    };
    let mut fields = match parse_multipart_fields(&headers, body).await {
        Ok(f) => f,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg),
    };
    let Some(model) = fields
        .iter()
        .find(|f| f.name == "model")
        .and_then(|f| std::str::from_utf8(&f.bytes).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "multipart body missing required `model` field",
        );
    };
    let access = state.pool_access_for_token(&user);
    let admitted = match admit(
        &state,
        Caller::Bearer(&user),
        &model,
        PoolKind::Image,
        &access,
    )
    .await
    {
        Ok(admitted) => admitted,
        Err(refusal) => return refusal,
    };
    let real_model = admitted.real_model.clone();
    if real_model != model
        && let Some(field) = fields.iter_mut().find(|f| f.name == "model")
    {
        field.bytes = Bytes::from(real_model.clone());
    }
    let (new_body, content_type) = match build_multipart(&fields) {
        Ok(v) => v,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg),
    };
    headers.remove(rama::http::header::CONTENT_TYPE);
    if let Ok(val) = rama::http::HeaderValue::from_str(&content_type) {
        headers.insert(rama::http::header::CONTENT_TYPE, val);
    }
    let mut rec = admitted.record(&user, UsageKind::Image);
    rec.input_units = image_edit_units(&fields);
    let resp = forward(
        &state,
        admitted.acquired,
        Method::POST,
        "images/edits",
        headers,
        new_body,
        rec,
    )
    .await;
    with_resolved_model_header(resp, &model, &real_model)
}

/// Bounded in-memory TTS cache for the voice-mode session path. Identical
/// `(model, voice, text)` always synthesises to identical audio, so repeats —
/// above all the fixed greeting spoken on *every* modal open — are served from
/// memory instead of re-billing the TTS backend. Keyed `model|voice|text`; only
/// short inputs (greetings + single sentences) are cached, and the map is
/// capped so a long session can't grow it without bound. Not used by the raw
/// `/v1/audio/speech` proxy, which stays a 1:1 passthrough.
static TTS_CACHE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, Bytes>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
const TTS_CACHE_MAX_ENTRIES: usize = 256;
const TTS_CACHE_MAX_TEXT_CHARS: usize = 400;

fn tts_cache_get(key: &str) -> Option<Bytes> {
    TTS_CACHE.lock().ok()?.get(key).cloned()
}

fn tts_cache_put(key: String, bytes: Bytes) {
    if let Ok(mut m) = TTS_CACHE.lock() {
        // Crude cap: clear when full. The greeting + common sentences re-cache
        // on their next use, so this is cheap and keeps memory bounded.
        if m.len() >= TTS_CACHE_MAX_ENTRIES {
            m.clear();
        }
        m.insert(key, bytes);
    }
}

/// A cached-audio response: 200 + `audio/mpeg` (voice mode always requests mp3)
/// + a private browser cache so a reopen in the same session is free too.
fn audio_response(bytes: Bytes) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(rama::http::header::CONTENT_TYPE, "audio/mpeg")
        .header(rama::http::header::CACHE_CONTROL, "private, max-age=86400")
        .body(bytes.into())
        .unwrap_or_else(|_| {
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "building audio response",
            )
        })
}

/// `POST /v1/audio/speech` — OpenAI-compatible text-to-speech. Byte-dumb
/// proxy: authenticate, read the `model`, pick a healthy backend from the
/// **Speech** pool, relay request/response 1:1 (the response body is audio).
/// No sanitising — `/v1` callers get exactly what they sent, matching every
/// other `/v1` endpoint. Voice mode's own sanitised, voice-mapped path is
/// `POST /api/v0/speech`.
pub async fn speech(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    relay_by_model(
        &state,
        req,
        PoolKind::Speech,
        UsageKind::Speech,
        "audio/speech",
    )
    .await
}

/// What `POST /api/v0/speech` reads aloud.
///
/// A field that is not a string reads as empty, so a body without a usable
/// `text` is refused as missing it rather than as malformed.
#[derive(Default, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct SpeechBody {
    /// The text to speak; Markdown, code and tables are turned into spoken
    /// markers first.
    #[serde(default, deserialize_with = "string_or_empty")]
    text: String,
    /// The language code that picks the voice, e.g. `de`.
    #[serde(default, deserialize_with = "string_or_empty")]
    language: String,
}

fn string_or_empty<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = <Value as serde::Deserialize>::deserialize(deserializer)?;
    Ok(value.as_str().unwrap_or_default().to_string())
}

/// `POST /api/v0/speech` — session-authed voice-mode TTS. Body:
/// `{"text": "...", "language": "de"}`. The text (a sentence, for streaming) is
/// sanitised to speakable prose (Markdown/code/tables → localised spoken
/// markers), the voice is resolved from the operator's language→voice map, and
/// the request is forwarded to the speech pool. Returns audio bytes for the
/// browser to play; `204 No Content` when nothing speakable remains.
pub async fn speech_session(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let session = match state.sessions.lookup_from_headers(&parts.headers).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return error_response(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "no active session — sign in at /auth/login",
            );
        }
        Err(err) => {
            tracing::warn!(error = %err, "session lookup");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "session lookup failed",
            );
        }
    };
    let body = match read_body_to_bytes(body).await {
        Ok(b) => b,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg),
    };
    let parsed: SpeechBody = match serde_json::from_slice::<Value>(&body) {
        Ok(v) => serde_json::from_value(v).unwrap_or_default(),
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("body must be JSON: {e}"),
            );
        }
    };
    let text = parsed.text.trim().to_string();
    if text.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "missing `text` field",
        );
    }
    let language = parsed.language.to_lowercase();

    // Markers are spoken, so localise them to the spoken language (fall back to
    // the request's UI language, then English). Bound to locals so the
    // SpokenMarkers borrows outlive the `to_spoken` call.
    let marker_lang =
        Lang::from_code(&language).unwrap_or_else(|| Lang::from_headers(&parts.headers));
    let code_marker = t(marker_lang, "voice-code-marker");
    let table_marker = t(marker_lang, "voice-table-marker");
    let spoken = speech::to_spoken(
        &text,
        &SpokenMarkers {
            code: &code_marker,
            table: &table_marker,
        },
    );
    if spoken.trim().is_empty() {
        // Chunk was entirely non-speakable (e.g. a bare code fence). Nothing to
        // synthesize — tell the client to skip it.
        return (StatusCode::NO_CONTENT, "").into_response();
    }

    let preferred = aiplane_core::server::feature_defaults::get(
        &state.db,
        aiplane_core::server::feature_defaults::Feature::Speech,
    )
    .await;
    let Some((model, default_voice)) = state
        .upstreams
        .speech_target(&language, preferred.as_deref())
    else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_speech_backend",
            "no speech (TTS) pool is configured",
        );
    };
    // One user row, read up front, serves four purposes below: pool access
    // (RBAC), the picked voice, the groups the limits apply to, and the usage
    // record's email. The voice and the access have to be resolved before the
    // cache is consulted, which is why this read precedes the lookup — a
    // single indexed SELECT, whereas the thing the cache is actually there to
    // avoid is the upstream round-trip.
    let me = match session_user(&state, &session.user_id).await {
        Ok(row) => row,
        Err(refusal) => return refusal,
    };
    // Gate the TTS pool to the session user's groups, same as every other route.
    let access = state.pool_access_for(me.as_ref().map(|u| u.roles.as_slice()).unwrap_or(&[]));
    // The cache is shared across users, so it is consulted only once this
    // user may reach the speech model at all: a hit answers the way an
    // uncached call would have been refused otherwise. No slot is taken.
    if let Err(err) = state
        .upstreams
        .resolve_route_access(&model, PoolKind::Speech, &access)
    {
        return route_error_response(err);
    }
    // The user's pick wins over the pool's language→voice default, but only
    // while the operator still offers it: a voice dropped from the pool config
    // must not keep reaching the upstream as an unknown id.
    let voice = me
        .as_ref()
        .and_then(|u| u.speech_voice.clone())
        .filter(|v| state.upstreams.speech_voices_for(&access).contains(v))
        .or(default_voice);
    // Cache lookup BEFORE the limit gate and routing: a hit costs no inflight
    // slot, no TTS spend and records no usage, so a spent budget has nothing
    // to refuse. Key on the pre-resolution model + voice + spoken text.
    let cache_key = format!("{model}|{}|{spoken}", voice.as_deref().unwrap_or(""));
    if let Some(bytes) = tts_cache_get(&cache_key) {
        return audio_response(bytes);
    }
    let spoken_len = spoken.chars().count();
    let caller = Caller::Session {
        user_id: &session.user_id,
        role_ids: &access.role_ids,
    };
    let admitted = match admit(&state, caller, &model, PoolKind::Speech, &access).await {
        Ok(admitted) => admitted,
        Err(refusal) => return refusal,
    };
    let real_model = admitted.real_model.clone();
    let mut req_body = json!({
        "model": real_model,
        "input": spoken,
        "response_format": "mp3",
    });
    if let Some(v) = voice {
        req_body["voice"] = json!(v);
    }

    let user_email = if state.usage.is_enabled() {
        me.map(|u| u.email).unwrap_or_default()
    } else {
        String::new()
    };
    let rec = RecordParams {
        priority: state.config().gateway.priority_enabled.then(|| {
            state
                .rbac
                .priority_for_roles(&access.role_ids, state.config().gateway.default_priority)
        }),
        user_id: session.user_id.clone(),
        principal_kind: aiplane_core::server::principal::PrincipalKind::User,
        user_email,
        token_id: None,
        token_name: None,
        source: UsageSource::Chat,
        kind: UsageKind::Speech,
        model: real_model.clone(),
        enforce_limits: admitted.enforce_limits,
        input_units: None,
        output_units: None,
    };
    let serialized = match serde_json::to_vec(&req_body) {
        Ok(v) => Bytes::from(v),
        Err(e) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                &format!("serialising speech request: {e}"),
            );
        }
    };
    // JSON body — set Content-Type accordingly (the inbound one is already
    // application/json for our own UI, but be explicit).
    let mut headers = parts.headers;
    headers.remove(rama::http::header::CONTENT_TYPE);
    headers.insert(
        rama::http::header::CONTENT_TYPE,
        rama::http::HeaderValue::from_static("application/json"),
    );
    let resp = forward(
        &state,
        admitted.acquired,
        Method::POST,
        "audio/speech",
        headers,
        serialized,
        rec,
    )
    .await;
    // Buffer the audio so a successful, short synthesis is cached for next time
    // (the greeting + repeated sentences). Non-2xx / oversized inputs pass
    // through uncached. Small clips, so buffering is cheap.
    let (parts, body) = resp.into_parts();
    let cacheable = parts.status.as_u16() == 200 && spoken_len <= TTS_CACHE_MAX_TEXT_CHARS;
    let bytes = read_body_to_bytes(body).await.unwrap_or_default();
    if cacheable {
        tts_cache_put(cache_key, bytes.clone());
    }
    Response::from_parts(parts, bytes.into())
}

/// `GET /v1/models` — lists *every* model served by any healthy backend in
/// any pool, de-duplicated by id, in OpenAI envelope shape. Synthesised from
/// the registry's cached model sets (probe-reported, with the configured
/// fallback for backends that don't expose `/models`); no upstream
/// round-trip, no inflight-slot consumption.
///
/// OpenAI parity: capability is *not* a filter here — chat, transcription,
/// embedding models all appear in one flat list, and clients select by id.
/// Bearer auth still required because the model list itself can be sensitive.
pub async fn list_models(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let (parts, _body) = req.into_parts();
    let user = match require_bearer(&state, &parts.headers).await {
        Ok(u) => u,
        Err(refusal) => return refusal.into_response(),
    };
    // Per-user model visibility: only models served by a pool this caller may
    // access. A withheld model is also unroutable for them (see `route_access`),
    // so the list is a true capability view, not a cosmetic filter.
    let access = state.pool_access_for_token(&user);
    let mut listed: Vec<ListedModel> = state
        .upstreams
        .model_catalog_for(&access)
        .into_iter()
        .map(ListedModel::from)
        .collect();
    if let Ok(routes) = aiplane_core::server::db::automatic_routes::all(&state.db).await {
        for route in routes {
            if access.allows_model(&route.alias)
                && automatic_route_available(&state, &route, &access)
                && !listed.iter().any(|m| m.id == route.alias)
            {
                listed.push(ListedModel::route(route.alias));
            }
        }
    }
    listed.sort_by(|a, b| a.id.cmp(&b.id));
    let facts = ModelFacts::load(&state).await;
    let data: Vec<Value> = listed.iter().map(|m| facts.object(m, &access)).collect();
    let body = json!({ "object": "list", "data": data });
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// `GET /v1/models/{id}` — retrieve a single model object, or `404
/// model_not_found` if no backend (in any pool, any kind) serves the id.
/// OpenAI exposes this and some clients (incl. the Vercel AI SDK) call it.
/// The route is a `{*id}` catch-all because model ids contain `/`
/// (e.g. `mistralai/Voxtral-Mini-4B-Realtime-2602`).
///
/// We deliberately do *not* use the `Path` extractor: rama's router
/// lowercases the matched path, which would mangle case-sensitive ids like
/// `Qwen/...`. Instead we read the id from the original (case-preserving)
/// request URI and strip the static prefix.
pub async fn retrieve_model(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let (parts, _body) = req.into_parts();
    let user = match require_bearer(&state, &parts.headers).await {
        Ok(u) => u,
        Err(refusal) => return refusal.into_response(),
    };
    let path = parts.uri.path_or_root();
    let raw = path.strip_prefix("/v1/models/").unwrap_or_default();
    let id = percent_decode(raw);
    let access = state.pool_access_for_token(&user);
    let automatic = if id.is_empty() || !access.allows_model(&id) {
        false
    } else {
        aiplane_core::server::db::automatic_routes::get(&state.db, &id)
            .await
            .ok()
            .flatten()
            .is_some_and(|route| automatic_route_available(&state, &route, &access))
    };
    if id.is_empty() || (!state.upstreams.knows_any_for(&id, &access) && !automatic) {
        return model_not_found_response(&id);
    }
    // `knows_any_for` admits a real id a grant reaches only through an alias,
    // which the caller's own catalog leaves out; access is settled by now, so
    // the unfiltered catalog is only read for the id's kind and alias target.
    let catalog_entry = |access: &PoolAccess| {
        state
            .upstreams
            .model_catalog_for(access)
            .into_iter()
            .find(|m| m.id == id)
    };
    let listed = match catalog_entry(&access).or_else(|| catalog_entry(&PoolAccess::all())) {
        Some(model) => ListedModel::from(model),
        None => ListedModel::route(id),
    };
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        ModelFacts::load_one(&state, &listed.real)
            .await
            .object(&listed, &access)
            .to_string(),
    )
        .into_response()
}

fn automatic_route_available(
    state: &RamaState,
    route: &aiplane_core::server::db::automatic_routes::AutomaticRoute,
    access: &aiplane_core::server::upstreams::PoolAccess,
) -> bool {
    state
        .upstreams
        .resolve_model_for(
            &route.fallback_target,
            PoolKind::Chat,
            &access.for_route_targets(&route.alias, route.members()),
        )
        .is_some()
}

/// Minimal percent-decoder for a path segment. Model ids are sent verbatim
/// (raw `/`) by the clients we care about, but decode anyway so an id a
/// client *did* encode (e.g. `%2F`) still resolves. ASCII-only ids; invalid
/// `%XX` sequences are left as-is, and the result is UTF-8-lossy.
fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One `/v1/models` entry: the id a caller names, the pool kind that serves
/// it, and the real model whose settings apply (an alias carries none of its
/// own; an automatic route is its own).
struct ListedModel {
    id: String,
    real: String,
    kind: PoolKind,
}

impl From<aiplane_core::server::upstreams::registry::CatalogModel> for ListedModel {
    fn from(model: aiplane_core::server::upstreams::registry::CatalogModel) -> Self {
        Self {
            real: model.alias_of.unwrap_or_else(|| model.id.clone()),
            id: model.id,
            kind: model.kind,
        }
    }
}

impl ListedModel {
    fn route(alias: String) -> Self {
        Self {
            real: alias.clone(),
            id: alias,
            kind: PoolKind::Chat,
        }
    }
}

/// What the gateway knows about the models it lists, read once per request.
struct ModelFacts {
    defaults:
        std::collections::HashMap<String, aiplane_core::server::db::model_defaults::ModelDefaults>,
    upstreams: Arc<aiplane_core::server::upstreams::UpstreamRegistry>,
}

impl ModelFacts {
    async fn load(state: &RamaState) -> Self {
        let defaults = aiplane_core::server::db::model_defaults::all(&state.db)
            .await
            .inspect_err(
                |err| tracing::warn!(error = %err, "reading model defaults for /v1/models"),
            )
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.model_name.clone(), row))
            .collect();
        Self {
            defaults,
            upstreams: state.upstreams.clone(),
        }
    }

    async fn load_one(state: &RamaState, model: &str) -> Self {
        let defaults = aiplane_core::server::db::model_defaults::get(&state.db, model)
            .await
            .inspect_err(|err| tracing::warn!(error = %err, model, "reading model defaults"))
            .ok()
            .flatten()
            .map(|row| (row.model_name.clone(), row))
            .into_iter()
            .collect();
        Self {
            defaults,
            upstreams: state.upstreams.clone(),
        }
    }

    /// The OpenAI model object, extended with `kind` and — only where the
    /// gateway holds the fact — the context window it compacts and budgets
    /// against, the output cap it applies by default, and the capabilities
    /// an admin confirmed or the gateway learned. Clients such as the
    /// OpenCode plugin size their requests from these.
    fn object(&self, model: &ListedModel, access: &PoolAccess) -> Value {
        let mut object = json!({
            "id": model.id,
            "object": "model",
            "created": jiff::Timestamp::now().as_second(),
            "owned_by": "aiplane",
            "kind": model.kind.as_str(),
        });
        if model.kind != PoolKind::Chat {
            return object;
        }
        let row = self.defaults.get(&model.real);
        if let Some(window) = self
            .upstreams
            .heterogeneous_alias_context_window(&model.id, access)
            .or_else(|| {
                aiplane_runtime::server::compaction::known_context_window(
                    row,
                    &self.upstreams,
                    &model.real,
                )
            })
        {
            object["context_window"] = json!(window);
        }
        let Some(row) = row else { return object };
        if let Some(max) = default_output_cap(&row.defaults_toml) {
            object["max_output_tokens"] = json!(max);
        }
        let caps = &row.capabilities;
        let mut known = serde_json::Map::new();
        for (name, value) in [("vision", caps.vision), ("tools", caps.tools)] {
            if let Some(value) = value {
                known.insert(name.to_string(), json!(value));
            }
        }
        if !known.is_empty() {
            object["capabilities"] = Value::Object(known);
        }
        object
    }
}

/// The output-token cap a model's admin defaults put on every request that
/// sets none of its own.
fn default_output_cap(defaults_toml: &str) -> Option<u64> {
    let defaults = aiplane_core::server::model_defaults::parse_defaults(defaults_toml).ok()?;
    ["max_completion_tokens", "max_tokens"]
        .into_iter()
        .find_map(|key| defaults.get(key).and_then(Value::as_u64))
}

/// Forwards a request body to the chosen upstream backend and relays the
/// response. Reads the *full* upstream body into memory before responding
/// — for the SSE-streaming chat path we'll need a different shape (next
/// slice). This works for `/v1/models` and any non-streaming response.
/// Fire-and-forget auto-learning: if an upstream error (`status` + `body`)
/// pattern-matches a rejected capability (image / tool / `response_format`),
/// record it against `model` so the gateway stops sending that content type to
/// it. `model` is the *resolved* real id — the same key the capability read
/// path uses (see [`aiplane_core::server::capabilities`]) — so a learned flag is found
/// again. Admin-set `Enabled` values are never overwritten (see
/// [`aiplane_core::server::db::model_defaults::mark_unsupported`]). No-op when the
/// error doesn't classify.
fn maybe_learn_capability(state: &RamaState, model: &str, status: u16, body: &[u8]) {
    // Only 400/422 carry capability rejections. Gate on status *before* touching
    // the body so the common error statuses (429/5xx) don't allocate a String
    // that classify_error would immediately discard — this runs on every failed
    // upstream response.
    if status != 400 && status != 422 {
        return;
    }
    // Classify a generous prefix, not a tiny 500-char one: providers often lead
    // with a long error object and put the actual rejection phrase further in,
    // so a 500-char cap misses it. 16 KiB comfortably covers any real error body
    // while still bounding work on a pathological one.
    let body_str = String::from_utf8_lossy(body)
        .chars()
        .take(16 * 1024)
        .collect::<String>();
    let Some(cap) =
        aiplane_core::server::upstreams::error_classify::classify_error(status, &body_str)
    else {
        return;
    };
    let model_key = model.to_string();
    let db = state.db.clone();
    tokio::spawn(async move {
        if let Err(e) =
            aiplane_core::server::db::model_defaults::mark_unsupported(&db, &model_key, cap).await
        {
            tracing::warn!(error = %e, "auto-learning: failed to record capability");
        } else {
            tracing::info!(
                model = %model_key,
                capability = cap.column(),
                "auto-learning: marked capability as unsupported"
            );
        }
    });
}

fn forwarded_priority_body(
    state: &RamaState,
    acquired: &Acquired,
    body: Bytes,
    priority: Option<aiplane_core::server::priority::Priority>,
) -> Result<Bytes, serde_json::Error> {
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return Ok(body);
    };
    if state
        .upstreams
        .apply_priority(acquired, &mut value, priority)
    {
        serde_json::to_vec(&value).map(Bytes::from)
    } else {
        Ok(body)
    }
}

async fn forward(
    state: &RamaState,
    acquired: Acquired,
    method: Method,
    upstream_path: &str,
    client_headers: HeaderMap,
    body: Bytes,
    mut rec: RecordParams,
) -> Response {
    // Outbound HTTP via reqwest, by design. Rama serves the inbound
    // side; reqwest handles outbound. Same split most rust web
    // projects use. `EasyHttpWebClient::default()` works for the
    // outbound role too, but it needs `rama/rustls,tls` (which pulls
    // aws-lc-sys → cmake) and its concrete type is ugly enough as a
    // struct field that the maintenance cost doesn't pay for itself.
    let body = match forwarded_priority_body(state, &acquired, body, rec.priority) {
        Ok(body) => body,
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "serialization_error",
                &t(
                    Lang::from_request(&client_headers),
                    "priority-error-internal",
                ),
            );
        }
    };
    let backend = acquired.backend();
    let backend_name = backend.name.clone();
    let model_key = acquired.resolved_model().to_string();
    let url = format!("{}/{}", backend.base_url, upstream_path);
    let started = Instant::now();
    let request_usage = request_units(rec.kind, &body);

    let mut req = state
        .http
        .request(
            // reqwest speaks the `http` crate's types, the gateway rama's.
            method
                .as_str()
                .parse()
                .expect("a method rama parsed is a valid HTTP token"),
            &url,
        )
        .header("accept-encoding", "identity");
    for (name, value) in &client_headers {
        if is_request_header_forwarded(name) {
            req = req.header(name.as_str(), value.as_bytes());
        }
    }
    if let Some(key) = backend.api_key.as_deref() {
        req = req.bearer_auth(key);
    }
    req = config::apply_extra_headers(req, &backend.extra_headers);

    let upstream = match req.body(body).send().await {
        Ok(r) => r,
        Err(err) => {
            drop(acquired);
            rec.input_units = None;
            rec.output_units = None;
            rec.emit(
                &state.usage,
                &backend_name,
                StatusCode::BAD_GATEWAY.as_u16(),
                started,
                usage::TokenCounts::default(),
            );
            return error_response(
                StatusCode::BAD_GATEWAY,
                "upstream_unreachable",
                &err.to_string(),
            );
        }
    };
    let status = upstream.status();
    let forwarded_headers: Vec<(HeaderName, HeaderValue)> = upstream
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            Some((
                HeaderName::from_bytes(name.as_str().as_bytes()).ok()?,
                HeaderValue::from_bytes(value.as_bytes()).ok()?,
            ))
        })
        .filter(|(name, _)| is_response_header_forwarded(name))
        .collect();
    let bytes = match capped_read::read_capped(upstream, capped_read::MODEL_ANSWER_BYTES)
        .await
        .map(Bytes::from)
    {
        Ok(b) => b,
        Err(err) => {
            drop(acquired);
            rec.input_units = None;
            rec.output_units = None;
            rec.emit(
                &state.usage,
                &backend_name,
                StatusCode::BAD_GATEWAY.as_u16(),
                started,
                usage::TokenCounts::default(),
            );
            return error_response(
                StatusCode::BAD_GATEWAY,
                "upstream_unreachable",
                &err.to_string(),
            );
        }
    };
    drop(acquired);

    let (tokens, response_usage) = response_metrics(rec.kind, &bytes);
    if status.is_success() {
        rec.input_units = prefer_positive(
            response_usage.input,
            prefer_positive(request_usage.input, rec.input_units),
        );
        rec.output_units = response_usage
            .output
            .or(request_usage.output)
            .or(rec.output_units);
    } else {
        rec.input_units = None;
        rec.output_units = None;
    }

    // One row per upstream call. Token and modality-specific usage are
    // normalized before the row is handed to the asynchronous writer.
    rec.emit(
        &state.usage,
        &backend_name,
        status.as_u16(),
        started,
        tokens,
    );

    // Auto-learn a rejected capability before relaying the error verbatim.
    if !status.is_success() {
        maybe_learn_capability(state, &model_key, status.as_u16(), &bytes);
    }

    let mut builder = Response::builder()
        .status(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR));
    for (name, value) in forwarded_headers {
        builder = builder.header(name, value);
    }
    builder.body(bytes.into()).unwrap_or_else(|err| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            &format!("building response: {err}"),
        )
    })
}

/// SSE chunk emitted when the loop guard stops a degenerate repetition on
/// a streaming proxy response — an OpenAI-shaped error envelope so SDKs
/// surface it rather than silently truncating.
fn loop_error_chunk() -> Bytes {
    Bytes::from(format!(
        "data: {}\n\n",
        json!({"error": {"message": aiplane_runtime::loop_guard::LOOP_MESSAGE, "type": "loop_detected"}})
    ))
}

/// Force a streaming chat request to ask the upstream for a trailing `usage`
/// frame (`stream_options.include_usage = true`), so token/cost accounting
/// works even when the client didn't opt in — otherwise a streamed `/v1` call
/// records zero tokens (and thus zero cost), a silent hole in spend tracking.
///
/// Returns the (possibly rewritten) body plus `suppress_usage_frame`: `true`
/// when we injected the option the client hadn't asked for, so the relay taps
/// the usage frame for accounting but drops it from the client-facing stream
/// (keeping the passthrough byte-faithful). Non-streaming bodies are returned
/// untouched (`stream_options` is invalid without `stream:true`), as are
/// bodies that don't parse as JSON.
fn force_usage_in_body(body: Bytes) -> (Bytes, bool) {
    let Ok(mut v) = serde_json::from_slice::<Value>(&body) else {
        return (body, false);
    };
    if !v.get("stream").and_then(Value::as_bool).unwrap_or(false) {
        return (body, false);
    }
    let client_opted = v
        .pointer("/stream_options/include_usage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(obj) = v.as_object_mut() {
        let so = obj.entry("stream_options").or_insert_with(|| json!({}));
        if let Some(m) = so.as_object_mut() {
            m.insert("include_usage".into(), Value::Bool(true));
        }
    }
    match serde_json::to_vec(&v) {
        Ok(b) => (Bytes::from(b), !client_opted),
        Err(_) => (body, false),
    }
}

/// Relay one upstream call to the client, streaming the body through 1:1.
///
/// Reports a **pre-response** dispatch failure to the caller instead of turning
/// it into a `502`.
///
/// `Err` means this replica produced nothing: the connection failed, or it
/// answered with a gateway-class status. Nothing has been billed or written to
/// the client, so the caller may simply ask another replica — which is the
/// difference between an upstream restart being invisible and it ending the
/// request. Once the upstream's own status and headers are relayed, every later
/// failure is in-band and this returns `Ok`.
#[allow(clippy::too_many_arguments)]
async fn forward_streaming(
    state: &RamaState,
    acquired: Acquired,
    method: Method,
    upstream_path: &str,
    client_headers: HeaderMap,
    body: Bytes,
    rec: RecordParams,
    smart_alias: Option<(&str, &PoolAccess)>,
) -> Result<(Response, Option<i64>), String> {
    use rama::futures::StreamExt;

    let backend = acquired.backend();
    let backend_name = backend.name.clone();
    // The spawned relay task takes ownership of `backend_name`; this copy stays
    // behind for the response header (see `with_backend_header`).
    let served_by = backend_name.clone();
    let model_key = acquired.resolved_model().to_string();
    let url = format!("{}/{}", backend.base_url, upstream_path);
    let started = Instant::now();

    // Ensure streaming calls report a trailing usage frame (else zero
    // tokens/cost); hide it from the client if they didn't opt in.
    let (body, suppress_usage_frame) = force_usage_in_body(body);

    let mut req = state
        .http
        .request(
            // reqwest speaks the `http` crate's types, the gateway rama's.
            method
                .as_str()
                .parse()
                .expect("a method rama parsed is a valid HTTP token"),
            &url,
        )
        .header("accept-encoding", "identity");
    for (name, value) in &client_headers {
        if is_request_header_forwarded(name) {
            req = req.header(name.as_str(), value.as_bytes());
        }
    }
    if let Some(key) = backend.api_key.as_deref() {
        req = req.bearer_auth(key);
    }
    req = config::apply_extra_headers(req, &backend.extra_headers);

    let upstream = match req.body(body).send().await {
        Ok(r) => r,
        Err(err) => {
            // Take it out of rotation so a retry lands elsewhere; the health
            // probe restores it a second after it answers again.
            acquired.backend().set_healthy(false);
            drop(acquired);
            rec.emit(
                &state.usage,
                &backend_name,
                StatusCode::BAD_GATEWAY.as_u16(),
                started,
                usage::TokenCounts::default(),
            );
            return Err(err.to_string());
        }
    };
    let status = upstream.status();
    let forwarded_headers: Vec<(HeaderName, HeaderValue)> = upstream
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            Some((
                HeaderName::from_bytes(name.as_str().as_bytes()).ok()?,
                HeaderValue::from_bytes(value.as_bytes()).ok()?,
            ))
        })
        .filter(|(name, _)| is_response_header_forwarded(name))
        .collect();

    // An upstream error on a streaming request isn't SSE — it's a plain JSON
    // error body. Buffer it so we can classify a rejected capability (the
    // byte-dumb stream relay below never inspects status), then relay the same
    // status + body verbatim. Auto-learning fires before the client sees it.
    if !status.is_success() {
        let bytes = capped_read::read_capped(upstream, capped_read::MODEL_ANSWER_BYTES)
            .await
            .map(Bytes::from)
            .unwrap_or_default();
        let retryable = is_retryable_dispatch_status(status.as_u16());
        if retryable {
            acquired.backend().set_healthy(false);
        }
        let wider = smart_alias.and_then(|(model, access)| {
            state.upstreams.wider_context_requirement(
                model,
                access,
                &acquired,
                status.as_u16(),
                &bytes,
            )
        });
        drop(acquired);
        rec.emit(
            &state.usage,
            &backend_name,
            status.as_u16(),
            started,
            tokens_from_bytes(&bytes),
        );
        // A gateway-class status means this replica did not answer, so the
        // caller may ask another. Anything else is the model server's own
        // answer — including its wording, which clients match on to retry
        // without a capability — and is relayed untouched.
        if retryable {
            return Err(format!("upstream returned HTTP {}", status.as_u16()));
        }
        maybe_learn_capability(state, &model_key, status.as_u16(), &bytes);
        let mut builder = Response::builder().status(
            StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        );
        for (name, value) in forwarded_headers {
            builder = builder.header(name, value);
        }
        let response = builder.body(bytes.into()).unwrap_or_else(|err| {
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                &format!("building response: {err}"),
            )
        });
        return Ok((response, wider));
    }

    let usage_sink = state.usage.clone();

    // Relay each upstream SSE frame 1:1, but tap the deltas through a
    // repetition guard in parallel. If the model collapses into a loop we
    // stop relaying, emit a terminating error chunk + [DONE], and close —
    // capping a runaway that would otherwise stream until the token
    // ceiling. The guard is repetition-based only, so a long but
    // progressing answer streams through untouched (legitimate long API
    // requests are never cut short). `acquired` moves into the task so the
    // in-flight slot stays reserved for the stream's lifetime.
    let (tx, rx) = mpsc::unbounded::<Result<Bytes, std::io::Error>>();
    tokio::spawn(async move {
        let _slot = acquired;
        let mut upstream_stream = upstream.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut content_guard = aiplane_runtime::loop_guard::LoopGuard::new();
        let mut reasoning_guard = aiplane_runtime::loop_guard::LoopGuard::new();
        let mut looped = false;
        // Token counts ride the trailing `usage` frame, which we forced on via
        // `force_usage_in_body`. We forward at SSE-event granularity (not raw
        // network chunks) so that, when `suppress_usage_frame` is set (the
        // client didn't ask for usage), we can tap that frame for accounting
        // but drop it from the relayed stream — keeping the passthrough
        // byte-faithful. Re-assembled event bytes are identical to the
        // upstream's, just re-chunked on `\n\n` boundaries.
        let mut tokens: usage::TokenCounts = usage::TokenCounts::default();
        'frames: while let Some(frame) = upstream_stream.next().await {
            let Ok(frame) = frame else { break };
            buf.extend_from_slice(&frame);
            while let Some(event) = aiplane_core::server::sse::next_event(&mut buf) {
                let text = String::from_utf8_lossy(&event);
                let mut is_usage_only = false;
                for line in text.lines() {
                    let Some(payload) = aiplane_core::server::sse::data_payload(line) else {
                        continue;
                    };
                    let Ok(v) = serde_json::from_str::<Value>(payload) else {
                        continue;
                    };
                    if let Some(t) = aiplane_core::server::sse::usage_tokens(&v) {
                        tokens = t;
                        // OpenAI's trailing usage frame carries empty `choices`;
                        // a usage riding a content chunk keeps its choice.
                        is_usage_only = v.pointer("/choices/0").is_none();
                    }
                    let delta = aiplane_core::server::sse::ChatDelta::new(&v);
                    if let Some(t) = delta.content()
                        && content_guard.push(t)
                    {
                        looped = true;
                    }
                    if let Some(t) = delta.reasoning()
                        && reasoning_guard.push(t)
                    {
                        looped = true;
                    }
                }
                // Relay the event verbatim, unless it's the usage frame we're
                // hiding from a client that didn't opt in.
                if !(suppress_usage_frame && is_usage_only)
                    && tx.unbounded_send(Ok(Bytes::from(event))).is_err()
                {
                    // Client disconnected — still record the call (partial).
                    rec.emit(&usage_sink, &backend_name, status.as_u16(), started, tokens);
                    return;
                }
                if looped {
                    break 'frames;
                }
            }
        }
        if looped {
            let _ = tx.unbounded_send(Ok(loop_error_chunk()));
            let _ = tx.unbounded_send(Ok(Bytes::from("data: [DONE]\n\n")));
        } else if !buf.is_empty() {
            // Non-streaming requests also take this path: the upstream replies
            // with one plain JSON body (no `\n\n`-framed events), so `buf`
            // holds it whole here. Parse it for the `usage` block (if we
            // haven't already) and forward it verbatim.
            if tokens == usage::TokenCounts::default()
                && let Ok(v) = serde_json::from_slice::<Value>(&buf)
            {
                tokens = usage::usage_from_value(&v);
            }
            let _ = tx.unbounded_send(Ok(Bytes::from(std::mem::take(&mut buf))));
        }
        if looped {
            rec.emit_loop(&usage_sink, &backend_name, status.as_u16(), started, tokens);
        } else {
            rec.emit(&usage_sink, &backend_name, status.as_u16(), started, tokens);
        }
    });
    let body = rama::http::Body::from_stream(rx);

    let mut builder = Response::builder()
        .status(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR));
    for (name, value) in forwarded_headers {
        builder = builder.header(name, value);
    }
    // Which replica served this. Stamped here rather than at the eight dispatch
    // call sites because this is where the answer is known, and every one of
    // them funnels through it.
    let resp = builder.body(body).unwrap_or_else(|err| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            &format!("building response: {err}"),
        )
    });
    Ok((with_backend_header(resp, &served_by), None))
}

/// Why a streamed turn ended early, carrying the upstream status where there
/// was one.
///
/// The status matters because the headers have already shipped by the time
/// anything can go wrong: a `503` and a `400` both arrive as a `200` plus an
/// in-band error, and a client deciding whether to retry has only the error's
/// *type* to go on. Losing the status turns "the backend was momentarily
/// busy" into "this request is hopeless".
#[derive(Debug)]
pub(crate) struct StreamFailure {
    /// Upstream HTTP status, when the failure was an upstream response rather
    /// than a transport error or a decision of ours.
    pub(crate) status: Option<u16>,
    pub(crate) message: String,
    /// Machine-readable `code` for a failure of ours that a client must be
    /// able to tell apart from the rest, such as
    /// [`runner::TOOL_BUDGET_EXHAUSTED_CODE`].
    pub(crate) code: Option<&'static str>,
}

impl StreamFailure {
    fn with_status(status: u16, message: impl Into<String>) -> Self {
        Self {
            status: Some(status),
            message: message.into(),
            code: None,
        }
    }

    fn from_loop_error(err: &LoopError) -> Self {
        let (status, message) = err.status_and_message();
        Self {
            status: Some(status),
            message,
            code: match err {
                LoopError::ToolBudgetExhausted(_) => Some(runner::TOOL_BUDGET_EXHAUSTED_CODE),
                LoopError::Route(RouteError::ContextLengthExceeded { .. }) => {
                    Some("context_length_exceeded")
                }
                _ => None,
            },
        }
    }
}

/// Every `?` inside the loop yields a bare message; those are ours, not an
/// upstream's, so they carry no status.
impl From<String> for StreamFailure {
    fn from(message: String) -> Self {
        Self {
            status: None,
            message,
            code: None,
        }
    }
}

/// Where the streaming tool loop writes its output — and, with it, *in which
/// wire format*.
///
/// The loop below is the gateway's whole agentic turn: it acquires a backend
/// per round, hides the tool calls it owns, runs them, re-submits, and hands
/// back the calls it doesn't own. None of that is format-specific, but the
/// bytes it emits are: an OpenAI client wants `chat.completion.chunk` frames
/// terminated by `data: [DONE]`, an Anthropic client wants a named event
/// sequence from `message_start` to `message_stop`. Putting the difference
/// behind this trait keeps *one* loop — the alternative, a second copy for
/// `/v1/messages`, is how the two formats would drift apart on the next fix.
///
/// [`OpenAiSink`] is byte-for-byte what the loop used to emit inline; the
/// Anthropic implementation lives in [`crate::rama_server::messages`].
pub(crate) trait StreamSink: Send {
    /// Frames to write before the loop starts, while the first backend slot
    /// is still being acquired.
    fn prologue(&mut self) -> Vec<Bytes> {
        Vec::new()
    }

    /// One upstream event the client should see. `chunk` is its parsed
    /// `data:` payload when it had one; `raw` is the event verbatim.
    fn visible_chunk(&mut self, chunk: Option<&Value>, raw: Vec<u8>) -> Vec<Bytes>;

    /// The round's final token counts — the same numbers, at the same moment,
    /// that the usage row is billed on. Called once per round rather than per
    /// chunk so a backend that repeats cumulative usage across several frames
    /// can't make the client-visible totals disagree with the billed ones.
    fn round_usage(&mut self, tokens: usage::TokenCounts) {
        let _ = tokens;
    }

    /// The turn calls a tool the gateway doesn't own: the client must run it
    /// and re-submit, so it needs the whole turn back.
    fn client_tool_calls(
        &mut self,
        meta: &ChunkMeta,
        acc: &BTreeMap<usize, ToolCallAcc>,
    ) -> Vec<Bytes>;

    /// Work that must be done before [`Self::finish`] tells the client the
    /// turn is complete — storing the result a follow-up request may
    /// reference the moment it sees the end of this one.
    fn before_finish(
        &mut self,
    ) -> Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>> {
        None
    }

    /// The loop ended normally.
    fn finish(&mut self) -> Vec<Bytes>;

    /// The loop failed.
    fn error(&mut self, failure: &StreamFailure) -> Vec<Bytes>;

    /// Keep-alive cadence and frame, for a format whose client watches for
    /// silence. `None` (the default) means no keep-alives.
    fn heartbeat(&self) -> Option<(std::time::Duration, Bytes)> {
        None
    }

    /// A rewrite applied to every frame as it leaves for the client, in the
    /// order the client receives them — keep-alives included, which are sent
    /// from another task. For a format that numbers its events. `None` (the
    /// default) sends frames as they are.
    fn outbound(&self) -> Option<Outbound> {
        None
    }
}

/// See [`StreamSink::outbound`].
pub(crate) type Outbound = Box<dyn FnMut(Bytes) -> Bytes + Send>;

/// The OpenAI sink: relay upstream events verbatim, terminate with `[DONE]`.
struct OpenAiSink;

impl StreamSink for OpenAiSink {
    fn visible_chunk(&mut self, _chunk: Option<&Value>, raw: Vec<u8>) -> Vec<Bytes> {
        vec![Bytes::from(raw)]
    }

    fn client_tool_calls(
        &mut self,
        meta: &ChunkMeta,
        acc: &BTreeMap<usize, ToolCallAcc>,
    ) -> Vec<Bytes> {
        synth_client_tool_call_chunks(meta, acc)
    }

    fn finish(&mut self) -> Vec<Bytes> {
        vec![Bytes::from_static(b"data: [DONE]\n\n")]
    }

    fn error(&mut self, failure: &StreamFailure) -> Vec<Bytes> {
        let chunk = format!(
            "data: {}\n\n",
            json!({"error": {
                "message": failure.message,
                "type": failure.code.unwrap_or("internal_error"),
                "code": failure.code,
            }})
        );
        vec![Bytes::from(chunk), Bytes::from_static(b"data: [DONE]\n\n")]
    }
}

/// One whole buffered agentic turn: inject the gateway's tools, run the
/// tool loop to the model's final answer (or to the point where it calls a
/// tool the client owns), and hand back the raw result.
///
/// The buffered counterpart of [`stream_with_tools`], and it exists for the
/// same reason: everything up to the final `LoopOutput` — the tool context,
/// the per-round usage row, the composite tool source, the round callback — is
/// format-neutral, and the only difference between the two `/v1` surfaces is
/// how they render the result. No trait is needed here because the shared half
/// ends in a value rather than a stream.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn buffered_with_tools(
    state: &Arc<RamaState>,
    user: &UserCtx,
    real_model: &str,
    routing_model: &str,
    access: aiplane_core::server::upstreams::PoolAccess,
    headers: HeaderMap,
    client_ip: Option<String>,
    request_body: Value,
    allowed_tools: &[String],
    auto_tools: &[String],
    user_mcp: &aiplane_runtime::server::tools::mcp::manager::UserMcpLayer,
) -> Result<runner::LoopOutput, LoopError> {
    let tool_ctx = proxy_tool_ctx(
        state,
        user.principal.clone(),
        user.token_id.clone(),
        access.clone(),
        client_ip,
        Some(real_model.to_string()),
    );
    // One usage row per upstream round — built per request, finished off with
    // backend/status/latency/tokens inside the loop closure.
    let rec = RecordParams::v1(
        user,
        UsageKind::Chat,
        real_model.to_string(),
        state
            .upstreams
            .enforce_limits_for_model(real_model, PoolKind::Chat),
    );

    // Reuse the layer the caller built (same ids it advertised) for dispatch.
    let comfyui = state
        .comfyui()
        .as_ref()
        .map(|h| aiplane_runtime::server::comfyui_tool::ComfyuiToolSource::new((**h).clone()));
    // Bound, not chained: `tools()` returns an owned snapshot and the composite
    // source borrows from it for the rest of the request.
    let tools = state.tools();
    let tool_source = aiplane_runtime::server::tools::mcp::manager::CompositeToolSource::new(
        tools.as_ref(),
        user_mcp,
    )
    .with_comfyui(comfyui.as_ref());
    let tool_source = aiplane_runtime::server::tools::discovery::DiscoverableToolSource::new(
        &tool_source,
        allowed_tools,
        auto_tools,
    );
    let offered = tool_source.offered_ids();
    let budget = runner::RoundBudget::new(
        state
            .upstreams
            .serving_profile(real_model, PoolKind::Chat, &access)
            .honors_tool_choice,
    );

    let round_state = state.clone();
    let round_user = user.clone();
    let round_model = routing_model.to_owned();
    // Which replica the *first* round landed on. Recorded by the dispatch
    // closure — the only thing that knows — and reported to the client as
    // `X-Gateway-Backend`. First round rather than last: it is the one the
    // affinity decision was made for, and on a multi-round turn later rounds
    // can legitimately differ.
    let served_by: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let round_served_by = Arc::clone(&served_by);
    let outcome = runner::run_with_tools(
        &tool_source,
        &offered,
        &tool_ctx,
        request_body,
        budget,
        move |body_value| {
            let state = round_state.clone();
            let model = round_model.clone();
            let user = round_user.clone();
            let access = access.clone();
            let headers = headers.clone();
            let rec = rec.clone();
            let served_by = Arc::clone(&round_served_by);
            async move {
                forward_one_round(
                    &state,
                    &model,
                    &user,
                    &access,
                    &headers,
                    &rec,
                    body_value,
                    Some(&served_by),
                )
                .await
            }
        },
    )
    .await;

    // An upstream that rejected a capability teaches the model registry, once,
    // wherever the turn was driven from.
    if let Ok(out) = &outcome
        && out.status >= 400
    {
        maybe_learn_capability(state, real_model, out.status, &out.body);
    }
    let mut outcome = outcome;
    if let Ok(out) = &mut outcome {
        out.backend = served_by.lock().ok().and_then(|g| g.clone());
    }
    outcome
}

/// Streaming variant of the tool path. Forwards each upstream SSE
/// chunk to the client *and* accumulates `delta.tool_calls` in
/// parallel; when an upstream round ends, runs gateway-owned tools
/// and re-issues the next round upstream, with the whole thing
/// hidden behind a single client-facing SSE stream.
///
/// Hide policy in the forwarded stream:
///
/// * **Hide** every chunk that carries `delta.tool_calls` — those are
///   gateway-owned tools the client neither defined nor can execute,
///   so leaking them just confuses the SDK.
/// * **Hide** every chunk whose `finish_reason` is `tool_calls`,
///   for the same reason.
/// * **Hide** the upstream `[DONE]` between rounds; emit a single
///   final `[DONE]` once the whole loop terminates.
///
/// Errors mid-stream surface as a `data: {"error": …}` chunk
/// followed by `[DONE]` — we can't change the response status after
/// the headers have shipped.
///
/// The frames themselves come from the [`StreamSink`]: [`OpenAiSink`] relays
/// the upstream's own chunks, the Anthropic sink re-encodes them.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_with_tools(
    state: Arc<RamaState>,
    user: UserCtx,
    model: String,
    routing_model: String,
    access: aiplane_core::server::upstreams::PoolAccess,
    client_headers: HeaderMap,
    client_ip: Option<String>,
    mut request_body: Value,
    allowed_tools: Vec<String>,
    auto_tools: Vec<String>,
    user_mcp: aiplane_runtime::server::tools::mcp::manager::UserMcpLayer,
    mut sink: Box<dyn StreamSink>,
) -> Response {
    // Use the layer built once by the caller (same ids it advertised) for
    // injection here and for dispatch inside the loop.
    let comfyui = state
        .comfyui()
        .as_ref()
        .map(|h| aiplane_runtime::server::comfyui_tool::ComfyuiToolSource::new((**h).clone()));
    // Bound, not chained: `tools()` returns an owned snapshot and the composite
    // source borrows from it for the rest of the request.
    let tools = state.tools();
    let tool_source = aiplane_runtime::server::tools::mcp::manager::CompositeToolSource::new(
        tools.as_ref(),
        &user_mcp,
    )
    .with_comfyui(comfyui.as_ref());
    // Inject gateway tools, force stream:true. `stream_options` can
    // stay (vLLM accepts it with stream:true).
    let discoverable = aiplane_runtime::server::tools::discovery::DiscoverableToolSource::new(
        &tool_source,
        &allowed_tools,
        &auto_tools,
    );
    if let Err(err) = runner::inject_tools(
        &mut request_body,
        &discoverable,
        &discoverable.offered_ids(),
    ) {
        return loop_error_response(err);
    }
    if let Some(obj) = request_body.as_object_mut() {
        obj.insert("stream".into(), Value::Bool(true));
    }

    // The handler's access, which resolved `model`: shared by routing and
    // the tool loop, so every round may route what the requested name (an
    // alias, an automatic route's target) resolved to.
    let tool_ctx = proxy_tool_ctx(
        &state,
        user.principal.clone(),
        user.token_id.clone(),
        access.clone(),
        client_ip,
        Some(model.clone()),
    );

    // One usage row per upstream round; built here where the bearer's
    // identity + token are known, finished off inside the loop.
    let rec = RecordParams::v1(
        &user,
        UsageKind::Chat,
        model.clone(),
        state
            .upstreams
            .enforce_limits_for_model(&model, PoolKind::Chat),
    );

    // rama::futures::channel::mpsc::unbounded matches the pattern used by
    // the chat-page SSE producer (`pages/chat/mod.rs`).
    let (mut tx, rx) = mpsc::unbounded::<Result<Bytes, std::io::Error>>();
    let body = match sink.outbound() {
        Some(mut outbound) => {
            use rama::futures::StreamExt;
            rama::http::Body::from_stream(rx.map(move |frame| frame.map(&mut outbound)))
        }
        None => rama::http::Body::from_stream(rx),
    };

    tokio::spawn(async move {
        for frame in sink.prologue() {
            let _ = tx.unbounded_send(Ok(frame));
        }
        // Keep-alives, where the format's client expects them. A round that
        // runs a slow gateway tool (a sandbox command, a web fetch) relays no
        // upstream bytes for its whole duration, and a client watching for
        // silence would abort a turn that is merely working.
        let heartbeat = sink.heartbeat().map(|(every, frame)| {
            let ping_tx = tx.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(every).await;
                    if ping_tx.unbounded_send(Ok(frame.clone())).is_err() {
                        return;
                    }
                }
            })
        });

        let outcome = drive_streaming_tool_loop(
            state,
            user,
            model,
            routing_model,
            request_body,
            allowed_tools,
            auto_tools,
            client_headers,
            tool_ctx,
            rec,
            user_mcp,
            access,
            sink.as_mut(),
            &mut tx,
        )
        .await;
        // Stop pinging before the terminators, so no keep-alive can land
        // after the frame that ends the message.
        if let Some(handle) = heartbeat {
            handle.abort();
        }
        if outcome.is_ok()
            && let Some(work) = sink.before_finish()
        {
            work.await;
        }
        let closing = match outcome {
            Ok(()) => sink.finish(),
            Err(failure) => sink.error(&failure),
        };
        for frame in closing {
            let _ = tx.unbounded_send(Ok(frame));
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(rama::http::header::CONTENT_TYPE, "text/event-stream")
        .header(rama::http::header::CACHE_CONTROL, "no-cache, no-transform")
        .header("x-accel-buffering", "no")
        .body(body)
        .unwrap_or_else(|err| {
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                &format!("building response: {err}"),
            )
        })
}

/// Top-level envelope fields lifted off the upstream's own SSE chunks so
/// any chunk we synthesize (see [`synth_client_tool_call_chunks`]) carries
/// the same `id` / `created` / `model` / `system_fingerprint` the client
/// has already been seeing this turn. Absorbed field-by-field because not
/// every chunk repeats every field (`system_fingerprint` often rides only
/// the first).
#[derive(Default)]
pub(crate) struct ChunkMeta {
    id: Value,
    created: Value,
    model: Value,
    system_fingerprint: Value,
}

impl ChunkMeta {
    fn absorb(&mut self, chunk: &Value) {
        for (field, slot) in [
            ("id", &mut self.id),
            ("created", &mut self.created),
            ("model", &mut self.model),
            ("system_fingerprint", &mut self.system_fingerprint),
        ] {
            if let Some(v) = chunk.get(field) {
                *slot = v.clone();
            }
        }
    }

    fn envelope(&self, choices: Value) -> Value {
        json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "system_fingerprint": self.system_fingerprint,
            "choices": choices,
        })
    }
}

/// Re-materialise the tool_calls we suppressed during streaming as the SSE
/// the client would have seen had the gateway not been intercepting: one
/// assistant delta carrying every accumulated call (arguments already
/// complete), then a `finish_reason: "tool_calls"` chunk. Used when a turn
/// carries a client-owned tool_call — the client must run its tools and
/// re-submit, so it needs the full turn back. Both `data:` frames are
/// returned ready to send; the caller appends the terminating `[DONE]`.
fn synth_client_tool_call_chunks(
    meta: &ChunkMeta,
    tool_acc: &BTreeMap<usize, ToolCallAcc>,
) -> Vec<Bytes> {
    let tool_calls: Vec<Value> = tool_acc
        .iter()
        .map(|(index, acc)| {
            json!({
                "index": index,
                "id": acc.id,
                "type": "function",
                "function": {"name": acc.name, "arguments": runner::normalize_tool_arguments(&acc.arguments)},
            })
        })
        .collect();

    let delta = meta.envelope(json!([{
        "index": 0,
        "delta": {"role": "assistant", "content": Value::Null, "tool_calls": tool_calls},
        "finish_reason": Value::Null,
    }]));
    let finish = meta.envelope(json!([{
        "index": 0,
        "delta": {},
        "finish_reason": "tool_calls",
    }]));

    vec![
        Bytes::from(format!("data: {delta}\n\n")),
        Bytes::from(format!("data: {finish}\n\n")),
    ]
}

#[allow(clippy::too_many_arguments)]
async fn drive_streaming_tool_loop(
    state: Arc<RamaState>,
    user: UserCtx,
    model: String,
    routing_model: String,
    request_body: Value,
    allowed_tools: Vec<String>,
    auto_tools: Vec<String>,
    client_headers: HeaderMap,
    tool_ctx: ToolContext,
    rec: RecordParams,
    user_mcp: aiplane_runtime::server::tools::mcp::manager::UserMcpLayer,
    access: aiplane_core::server::upstreams::PoolAccess,
    sink: &mut dyn StreamSink,
    tx: &mut mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
) -> Result<(), StreamFailure> {
    // Free the turn's sandbox lease on every exit of the loop below — the
    // explicit, awaited counterpart to the chat path's `run_turn` and the
    // buffered path's `run_with_tools` wrapper (the `Drop` guard is only the
    // backstop). Clone the lease handle out before `tool_ctx` is moved in.
    let lease = tool_ctx.sandbox_lease.clone();
    let browser = tool_ctx.browser_lease.clone();
    let out = drive_streaming_tool_loop_inner(
        state,
        user,
        model,
        routing_model,
        request_body,
        allowed_tools,
        auto_tools,
        client_headers,
        tool_ctx,
        rec,
        user_mcp,
        access,
        sink,
        tx,
    )
    .await;
    if let Some(lease) = &lease {
        lease.release().await;
    }
    if let Some(lease) = &browser {
        lease.release().await;
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn drive_streaming_tool_loop_inner(
    state: Arc<RamaState>,
    user: UserCtx,
    model: String,
    routing_model: String,
    mut request_body: Value,
    allowed_tools: Vec<String>,
    auto_tools: Vec<String>,
    client_headers: HeaderMap,
    tool_ctx: ToolContext,
    rec: RecordParams,
    user_mcp: aiplane_runtime::server::tools::mcp::manager::UserMcpLayer,
    access: aiplane_core::server::upstreams::PoolAccess,
    sink: &mut dyn StreamSink,
    tx: &mut mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
) -> Result<(), StreamFailure> {
    use rama::futures::StreamExt;

    // The caller's connected-connector MCP tools, unioned onto the registry so
    // the ownership split + dispatch below recognise + run them too.
    let comfyui = state
        .comfyui()
        .as_ref()
        .map(|h| aiplane_runtime::server::comfyui_tool::ComfyuiToolSource::new((**h).clone()));
    // Bound, not chained: `tools()` returns an owned snapshot and the composite
    // source borrows from it for the rest of the request.
    let tools = state.tools();
    let tool_source = aiplane_runtime::server::tools::mcp::manager::CompositeToolSource::new(
        tools.as_ref(),
        &user_mcp,
    )
    .with_comfyui(comfyui.as_ref());
    let tool_source = aiplane_runtime::server::tools::discovery::DiscoverableToolSource::new(
        &tool_source,
        &allowed_tools,
        &auto_tools,
    );

    // Force a trailing usage frame each round so token/cost accounting works
    // even when the client didn't opt in; hide it from the client stream
    // unless they asked (fits the existing per-round hide policy below).
    let client_wants_usage = request_body
        .pointer("/stream_options/include_usage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(obj) = request_body.as_object_mut() {
        let so = obj.entry("stream_options").or_insert_with(|| json!({}));
        if let Some(m) = so.as_object_mut() {
            m.insert("include_usage".into(), Value::Bool(true));
        }
    }
    let suppress_usage_frame = !client_wants_usage;

    // The same round budget, and the same way of closing it, as the buffered
    // runner and the chat driver.
    let budget = runner::RoundBudget::new(
        state
            .upstreams
            .serving_profile(&model, PoolKind::Chat, &access)
            .honors_tool_choice,
    );
    let mut rounds = 0u32;
    // Set once the model ignored its final round: the next request is the one
    // closing round past the budget.
    let mut closing = false;
    let mut repeated_calls = aiplane_runtime::repeated_calls::RepeatedCallGuard::new();

    loop {
        let final_round = closing || budget.is_final(rounds);
        let mut round_body = request_body.clone();
        if closing {
            runner::prepare_closing_round(&mut round_body);
        } else if final_round {
            runner::prepare_final_round(&mut round_body, budget.honors_tool_choice);
            tracing::info!(
                max_rounds = budget.max_rounds,
                tools_withheld = !budget.honors_tool_choice,
                "tool-round budget reached; requesting final answer with tool choice none"
            );
        }
        // See the note in `buffered_round`: keyed off the unchanging head of the
        // conversation, so every round of this loop lands on the same replica.
        // Taken from the unrestricted body: the final-round notice rewrites the
        // system message, which would otherwise move the last round elsewhere.
        let affinity = aiplane_core::server::upstreams::affinity::hint_for_request(
            &client_headers,
            &request_body,
        );
        // Acquire, then open the upstream stream — retrying on another replica
        // while nothing of *this round* has been relayed yet.
        //
        // This is the path an agent client actually uses, and it was the one
        // place a backend restart still killed a turn. The response headers left
        // long ago (an SSE body is streamed), so a failure here cannot be
        // answered with a status code — but it can be answered by simply asking
        // a different replica, because a `send()` that fails, or an upstream
        // that answers 502/503/504, has produced no frames to duplicate. Only a
        // failure *after* frames have been forwarded is genuinely unrecoverable.
        //
        // The acquire waits out an outage exactly as the pre-flight resolve
        // does, so a replica coming back mid-turn resumes the turn instead of
        // ending it.
        let mut context =
            state
                .upstreams
                .chat_context_requirement(&routing_model, &access, &round_body);
        let dispatch_model = if context.is_some() {
            &routing_model
        } else {
            &model
        };
        let (acquired, upstream, backend_name, started, rec) = {
            let mut attempt = 0;
            loop {
                let acquired = aiplane_core::server::upstreams::route_or_wait_with_context(
                    &state.upstreams,
                    dispatch_model,
                    PoolKind::Chat,
                    &access,
                    state.upstream_wait(),
                    Some(&affinity),
                    rec.priority,
                    context,
                )
                .await
                // No replica came back within the budget: the backend is
                // unavailable, not the request wrong — say so, so a client can
                // retry.
                .map_err(|e| StreamFailure::from_loop_error(&LoopError::Route(e)))?;
                let round_rec = chat_record_for_backend(&state, &user, &rec, &acquired)
                    .await
                    .map_err(|error| StreamFailure::from_loop_error(&error))?;
                let backend_name = acquired.backend().name.clone();
                let started = Instant::now();
                let url = format!("{}/chat/completions", acquired.backend().base_url);
                let mut outgoing_body = round_body.clone();
                set_model_in_value(&mut outgoing_body, acquired.resolved_model());
                state
                    .upstreams
                    .apply_priority(&acquired, &mut outgoing_body, rec.priority);
                let serialized = serde_json::to_vec(&outgoing_body).map_err(|e| e.to_string())?;

                let mut http = state
                    .http
                    .post(&url)
                    .header("content-type", "application/json")
                    .header("accept", "text/event-stream")
                    .header("accept-encoding", "identity")
                    .body(serialized);
                for (name, value) in &client_headers {
                    if is_request_header_forwarded(name) {
                        http = http.header(name.as_str(), value.as_bytes());
                    }
                }
                if let Some(key) = acquired.backend().api_key.as_deref() {
                    http = http.bearer_auth(key);
                }
                http = config::apply_extra_headers(http, &acquired.backend().extra_headers);

                let failure = match http.send().await {
                    Ok(u) if context.is_some() && matches!(u.status().as_u16(), 400 | 413) => {
                        let status = u.status().as_u16();
                        let bytes = capped_read::read_capped(u, capped_read::MODEL_ANSWER_BYTES)
                            .await
                            .unwrap_or_default();
                        round_rec.emit(
                            &state.usage,
                            &backend_name,
                            status,
                            started,
                            usage::TokenCounts::default(),
                        );
                        if let Some(wider) = state.upstreams.wider_context_requirement(
                            &routing_model,
                            &access,
                            &acquired,
                            status,
                            &bytes,
                        ) && attempt < DISPATCH_RETRIES
                        {
                            context = Some(wider);
                            attempt += 1;
                            continue;
                        }
                        let body = String::from_utf8_lossy(&bytes);
                        maybe_learn_capability(
                            &state,
                            acquired.resolved_model(),
                            status,
                            &Bytes::from(bytes.clone()),
                        );
                        return Err(StreamFailure::with_status(
                            status,
                            format!("upstream {status}: {body}"),
                        ));
                    }
                    Ok(u) if !is_retryable_dispatch_status(u.status().as_u16()) => {
                        break (acquired, u, backend_name, started, round_rec);
                    }
                    Ok(u) => format!("upstream returned HTTP {}", u.status().as_u16()),
                    Err(e) => {
                        // Take it out of rotation so the retry lands elsewhere;
                        // the probe restores it a second after it answers again.
                        acquired.backend().set_healthy(false);
                        e.to_string()
                    }
                };
                round_rec.emit(
                    &state.usage,
                    &backend_name,
                    StatusCode::BAD_GATEWAY.as_u16(),
                    started,
                    usage::TokenCounts::default(),
                );
                drop(acquired);
                if attempt >= DISPATCH_RETRIES {
                    return Err(StreamFailure::with_status(
                        StatusCode::BAD_GATEWAY.as_u16(),
                        failure,
                    ));
                }
                tracing::warn!(
                    model, attempt, error = %failure,
                    "streaming dispatch failed before any frame — trying another replica"
                );
                attempt += 1;
            }
        };
        if !upstream.status().is_success() {
            let status = upstream.status();
            let bytes = capped_read::read_capped(upstream, capped_read::MODEL_ANSWER_BYTES)
                .await
                .map(Bytes::from)
                .unwrap_or_default();
            drop(acquired);
            rec.emit(
                &state.usage,
                &backend_name,
                status.as_u16(),
                started,
                usage::TokenCounts::default(),
            );
            let body_str = String::from_utf8_lossy(&bytes)
                .chars()
                .take(500)
                .collect::<String>();
            maybe_learn_capability(&state, &model, status.as_u16(), &bytes);
            return Err(StreamFailure::with_status(
                status.as_u16(),
                format!("upstream {status}: {body_str}"),
            ));
        }
        let status_code = upstream.status().as_u16();

        let mut tool_acc: BTreeMap<usize, ToolCallAcc> = BTreeMap::new();
        let mut chunk_meta = ChunkMeta::default();
        let mut byte_buf: Vec<u8> = Vec::new();
        // Per-round repetition guards. A degenerate loop in either channel
        // ends the stream cleanly (error chunk + [DONE]) instead of running
        // until the token ceiling. Repetition-based only, so a long but
        // progressing answer is never cut short.
        let mut content_guard = aiplane_runtime::loop_guard::LoopGuard::new();
        let mut reasoning_guard = aiplane_runtime::loop_guard::LoopGuard::new();
        // Token counts ride the trailing `usage` frame when the client opted
        // into `stream_options.include_usage` (we never inject it on /v1).
        let mut round_tokens: usage::TokenCounts = usage::TokenCounts::default();
        let mut held = HeldRound::default();
        let mut round_text = String::new();
        let mut sse = upstream.bytes_stream();

        while let Some(chunk) = sse.next().await {
            let chunk = chunk.map_err(|e| e.to_string())?;
            byte_buf.extend_from_slice(&chunk);

            // SSE events are separated by `\n\n`. Parse each complete
            // event out of the buffer; whatever's left is a partial
            // event for the next chunk to extend.
            while let Some(event_bytes) = aiplane_core::server::sse::next_event(&mut byte_buf) {
                let event_str = String::from_utf8_lossy(&event_bytes);

                let mut is_done = false;
                let mut hide_event = false;
                // The event's parsed payload, kept for the sink: a format
                // that re-encodes (rather than relays) needs the chunk, not
                // the bytes.
                let mut parsed: Option<Value> = None;

                for line in event_str.lines() {
                    // NB: this loop needs the `[DONE]` sentinel itself (it
                    // suppresses the upstream terminator and emits its own),
                    // so it can't use `sse::data_payload`, which folds `[DONE]`
                    // into "no payload".
                    let Some(payload) = line.strip_prefix("data:").map(str::trim_start) else {
                        continue;
                    };
                    if payload == "[DONE]" {
                        is_done = true;
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(payload) else {
                        continue;
                    };
                    chunk_meta.absorb(&v);
                    if let Some(t) = aiplane_core::server::sse::usage_tokens(&v) {
                        // Last-wins, matching what the usage row is billed on:
                        // a backend that repeats cumulative usage across frames
                        // reports a total, not an increment. Handed to the sink
                        // once the round ends, alongside `rec.emit`.
                        round_tokens = t;
                        // Hide the trailing usage-only frame (empty `choices`)
                        // from a client that didn't opt into it.
                        if suppress_usage_frame && v.pointer("/choices/0").is_none() {
                            hide_event = true;
                        }
                    }
                    let delta = aiplane_core::server::sse::ChatDelta::new(&v);
                    let looped = delta.content().is_some_and(|t| content_guard.push(t))
                        | delta.reasoning().is_some_and(|t| reasoning_guard.push(t));
                    if looped {
                        // The call was real: meter it, as stopped.
                        rec.emit_loop(
                            &state.usage,
                            &backend_name,
                            status_code,
                            started,
                            round_tokens,
                        );
                        return Err(aiplane_runtime::loop_guard::LOOP_MESSAGE.to_string().into());
                    }
                    if let Some(text) = delta.content() {
                        round_text.push_str(text);
                    }
                    if let Some(tcs) = delta.tool_calls() {
                        hide_event = true;
                        for tc in tcs {
                            let index =
                                tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                            tool_acc.entry(index).or_default().absorb(tc);
                        }
                    }
                    if let Some(fr) = v
                        .pointer("/choices/0/finish_reason")
                        .and_then(|f| f.as_str())
                        && fr == "tool_calls"
                    {
                        hide_event = true;
                    }
                    parsed = Some(v);
                }

                if is_done || hide_event {
                    continue;
                }
                if final_round {
                    held.push(parsed, event_bytes);
                    continue;
                }
                relay(tx, sink.visible_chunk(parsed.as_ref(), event_bytes))?;
            }
        }
        // Held until the round ends, so a round whose calls turn out to be a
        // repeated tool call is recorded as stopped.
        let mut round_usage =
            state
                .usage
                .defer(rec.record(&backend_name, status_code, started, round_tokens));
        // The same numbers the row above was billed on, so a re-encoding sink's
        // client-visible usage report can't drift from the accounting.
        sink.round_usage(round_tokens);
        drop(acquired);

        let has_client_owned = tool_acc
            .values()
            .any(|acc| !acc.name.is_empty() && !tool_source.contains(&acc.name));
        let gateway_owned: Vec<runner::ToolCallRef> = tool_acc
            .values()
            .filter(|acc| tool_source.contains(&acc.name))
            .map(|acc| runner::ToolCallRef {
                id: acc.id.clone(),
                name: acc.name.clone(),
                arguments_raw: acc.arguments.clone(),
            })
            .collect();

        // A turn that calls any tool we don't own (the client's own tool,
        // or a hallucinated name) goes back to the client — same rule as
        // the buffered path: the client owns the message history here, so
        // it must run its tools and re-submit. Re-emit the tool_calls we
        // hid during streaming as one synthesized assistant delta + a
        // `finish_reason:"tool_calls"` chunk so the client sees the whole
        // turn, then end the stream (the caller appends `[DONE]`).
        let wrote_out_call = held.cut_written_out_call();
        if has_client_owned {
            relay(tx, held.frames(sink))?;
            relay(tx, sink.client_tool_calls(&chunk_meta, &tool_acc))?;
            return Ok(());
        }

        if final_round {
            // A call the model made on its final (or closing) round, structured
            // or written out as text, never runs.
            let ignored = !gateway_owned.is_empty() || wrote_out_call;
            let answered = held.has_text();
            if closing && !answered {
                return Err(StreamFailure::from_loop_error(
                    &LoopError::ToolBudgetExhausted(rounds),
                ));
            }
            if !ignored || answered {
                relay(tx, held.close_frames(sink, &chunk_meta, rounds))?;
                return Ok(());
            }
            tracing::warn!(
                tool_rounds = rounds,
                ignored_calls = gateway_owned.len(),
                wrote_out_call,
                "model called tools on its final round; asking once more with the tools withheld"
            );
            relay(tx, held.frames_without_finish(sink))?;
            if !gateway_owned.is_empty() {
                let messages = request_body
                    .get_mut("messages")
                    .and_then(|m| m.as_array_mut())
                    .ok_or_else(|| "request body missing messages array".to_string())?;
                runner::push_unrun_round(messages, &gateway_owned);
            }
            closing = true;
            continue;
        }

        if gateway_owned.is_empty() {
            // Model finished without tool calls, or only unnamed/garbage
            // tool-call fragments survived — nothing to run and nothing the
            // client needs. End cleanly rather than loop with empty results.
            return Ok(());
        }

        let results = runner::execute_tool_calls_guarded(
            &tool_source,
            &tool_ctx,
            &gateway_owned,
            &mut repeated_calls,
            &InjectionScan::default(),
        )
        .await
        .map_err(|stop| {
            round_usage.stopped(StopReason::RepeatedCall);
            tracing::warn!(tool = %stop.tool, tool_rounds = rounds, "repeated identical tool call; stopping the stream");
            stop.message()
        })?;
        append_tool_round(&mut request_body, &round_text, &gateway_owned, &results)?;
        runner::inject_tools(&mut request_body, &tool_source, &tool_source.offered_ids())
            .map_err(|err| err.to_string())?;
        rounds += 1;
    }
}

fn relay(
    tx: &mut mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
    frames: Vec<Bytes>,
) -> Result<(), StreamFailure> {
    for frame in frames {
        tx.unbounded_send(Ok(frame))
            .map_err(|e| format!("client disconnected: {e}"))?;
    }
    Ok(())
}

/// The round that may close a streamed turn, held back until it is over.
///
/// Only then is it known whether the budget closed the turn (the signal rides
/// on the `finish_reason` chunk) and whether the model wrote a tool call out
/// as text instead of answering, which must never reach the client. The cost
/// is that this one round arrives in one piece instead of live.
#[derive(Default)]
struct HeldRound {
    frames: Vec<(Option<Value>, Vec<u8>)>,
}

impl HeldRound {
    fn push(&mut self, chunk: Option<Value>, raw: Vec<u8>) {
        self.frames.push((chunk, raw));
    }

    fn content(chunk: &Value) -> Option<&str> {
        chunk
            .pointer("/choices/0/delta/content")
            .and_then(Value::as_str)
    }

    fn text(&self) -> String {
        self.frames
            .iter()
            .filter_map(|(chunk, _)| chunk.as_ref().and_then(Self::content))
            .collect()
    }

    fn has_text(&self) -> bool {
        !self.text().trim().is_empty()
    }

    /// Cut a tool call the model wrote out as text, and everything after it,
    /// out of the held content. Returns whether there was one.
    fn cut_written_out_call(&mut self) -> bool {
        let Some(start) = runner::tool_call_markup_start(&self.text()) else {
            return false;
        };
        let mut pos = 0;
        for (chunk, raw) in &mut self.frames {
            let Some(chunk) = chunk else { continue };
            let Some(content) = Self::content(chunk) else {
                continue;
            };
            let len = content.len();
            if pos + len > start {
                // `start` and every chunk boundary are char boundaries of the
                // joined text, so this offset is one of `content`'s.
                let kept = content[..start.saturating_sub(pos)].to_string();
                chunk["choices"][0]["delta"]["content"] = json!(kept);
                *raw = format!("data: {chunk}\n\n").into_bytes();
            }
            pos += len;
        }
        true
    }

    fn frames(self, sink: &mut dyn StreamSink) -> Vec<Bytes> {
        self.frames
            .into_iter()
            .flat_map(|(chunk, raw)| sink.visible_chunk(chunk.as_ref(), raw))
            .collect()
    }

    /// For a round that does not end the message: a `finish_reason` here would
    /// tell the client the answer is over before the closing round writes it.
    fn frames_without_finish(mut self, sink: &mut dyn StreamSink) -> Vec<Bytes> {
        self.frames
            .retain(|(chunk, _)| !chunk.as_ref().is_some_and(has_finish_reason));
        self.frames(sink)
    }

    /// The frames that end a turn the round budget closed: the round's own
    /// `finish_reason` chunk stamped with the budget signal — or, when that
    /// chunk was a hidden `tool_calls` one, a synthesized `stop` in its place.
    fn close_frames(
        mut self,
        sink: &mut dyn StreamSink,
        meta: &ChunkMeta,
        rounds: u32,
    ) -> Vec<Bytes> {
        let finish = self
            .frames
            .iter()
            .position(|(chunk, _)| chunk.as_ref().is_some_and(has_finish_reason));
        let index = finish.unwrap_or_else(|| {
            let stop = meta.envelope(json!([{"index": 0, "delta": {}, "finish_reason": "stop"}]));
            self.frames.push((Some(stop), Vec::new()));
            self.frames.len() - 1
        });
        let (chunk, raw) = &mut self.frames[index];
        if let Some(chunk) = chunk {
            runner::mark_budget_exhausted(chunk, rounds);
            *raw = format!("data: {chunk}\n\n").into_bytes();
        }
        self.frames(sink)
    }
}

fn has_finish_reason(chunk: &Value) -> bool {
    chunk
        .pointer("/choices/0/finish_reason")
        .is_some_and(Value::is_string)
}

/// Append one round's assistant tool-call message and its results to the
/// conversation. No client-owned calls reach here, so every call is
/// gateway-owned and the assistant turn is built straight off them, keeping
/// each tool_call paired with its result.
fn append_tool_round(
    request_body: &mut Value,
    text: &str,
    calls: &[runner::ToolCallRef],
    results: &[runner::ToolResultRecord],
) -> Result<(), StreamFailure> {
    let assistant_tool_calls: Vec<Value> = calls
        .iter()
        .map(|call| {
            json!({
                "id": call.id.clone(),
                "type": "function",
                "function": {
                    "name": call.name.clone(),
                    // Normalise before replaying upstream: an empty/garbage
                    // args string (common for no-arg tools) 400s a strict
                    // re-parse (Mistral/`mistral_common`'s `json.loads`).
                    "arguments": runner::normalize_tool_arguments(&call.arguments_raw),
                }
            })
        })
        .collect();

    let messages = request_body
        .get_mut("messages")
        .and_then(|m| m.as_array_mut())
        .ok_or_else(|| "request body missing messages array".to_string())?;
    messages.push(runner::assistant_round_message(text, assistant_tool_calls));
    for (call, result) in calls.iter().zip(results.iter()) {
        let output_str = serde_json::to_string(&result.body).unwrap_or_else(|_| "{}".to_string());
        messages.push(json!({
            "role": "tool",
            "tool_call_id": &call.id,
            "content": output_str,
        }));
    }
    Ok(())
}

/// vLLM hard-rejects `stream_options` when `stream` isn't `true`
/// (`Value error, Stream options can only be defined when stream=True`).
/// OpenAI's reference accepts the combination as a no-op, and some
/// SDKs — notably `@ai-sdk/openai` — always include `stream_options`
/// even for non-streaming calls. Strip the field defensively at the
/// gateway boundary so those clients work against vLLM-backed pools.
///
/// The string-scan fast-path keeps the cost at ~one memchr-style
/// pass for the (overwhelming) majority of requests that don't
/// carry the field.
fn strip_stream_options_when_not_streaming(body: Bytes) -> Bytes {
    const NEEDLE: &[u8] = b"stream_options";
    if !body.windows(NEEDLE.len()).any(|w| w == NEEDLE) {
        return body;
    }
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&body) else {
        // Malformed JSON — let the downstream parser surface the
        // error instead of swallowing it here.
        return body;
    };
    let streaming = v.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    if streaming {
        return body;
    }
    if let Some(obj) = v.as_object_mut() {
        obj.remove("stream_options");
    }
    serde_json::to_vec(&v).map(Bytes::from).unwrap_or(body)
}

/// Pulls a string `model` field out of a JSON body without deserialising
/// the rest of the (model-specific, possibly very large) payload.
fn parse_model_field(body: &Bytes) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    v.get("model")?.as_str().map(str::to_owned)
}

/// Rewrite a JSON request body's `model` field to `real_model` — the real id an
/// alias/fallback resolved to — so the upstream (which only knows its own model
/// ids) accepts the request. A no-op when `real_model` already matches. On a
/// JSON parse failure the original bytes pass through unchanged (the upstream
/// then reports the error), mirroring `apply_defaults_to_bytes`.
fn rewrite_model_in_bytes(body: Bytes, real_model: &str) -> Bytes {
    let Ok(mut v) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    match v.get("model").and_then(|m| m.as_str()) {
        Some(current) if current == real_model => body,
        _ => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("model".into(), json!(real_model));
            }
            serde_json::to_vec(&v).map(Bytes::from).unwrap_or(body)
        }
    }
}

/// Set the `model` field of a parsed JSON body to `real_model` (the tool-loop
/// paths carry the body as a `Value`, so no re-parse is needed).
pub(crate) fn set_model_in_value(body: &mut Value, real_model: &str) {
    if let Some(obj) = body.as_object_mut() {
        obj.insert("model".into(), json!(real_model));
    }
}

/// Advertise which real model actually served the request via the
/// `X-Gateway-Resolved-Model` response header — but only when it differs from
/// what the client asked for (i.e. an alias or a fallback fired). Set on the
/// `Response` before it's returned, so it lands in the header block ahead of
/// any streamed body. A non-ASCII model id (never the case for real ids) is
/// silently skipped rather than failing the response.
/// `X-Gateway-Backend` response header: which replica actually served this
/// request.
///
/// Routing decisions were previously unobservable from outside the process. That
/// is fine until the decision is the thing you are debugging — "is my session
/// staying on one GPU?" had no answer short of reading the gateway's usage
/// table, and "why is one GPU idle?" none at all. One header answers both from
/// any client:
///
/// ```text
/// curl -sD- -o/dev/null … | grep -i x-gateway-backend
/// ```
///
/// Backend *names* are operator-chosen labels, not secrets, and the caller has
/// already been authorised to use the pool.
pub(crate) fn with_backend_header(mut resp: Response, backend: &str) -> Response {
    if let Ok(val) = rama::http::HeaderValue::from_str(backend) {
        resp.headers_mut().insert("x-gateway-backend", val);
    }
    resp
}

pub(crate) fn with_resolved_model_header(
    mut resp: Response,
    requested: &str,
    resolved: &str,
) -> Response {
    if requested != resolved
        && let Ok(val) = rama::http::HeaderValue::from_str(resolved)
    {
        resp.headers_mut().insert("x-gateway-resolved-model", val);
    }
    resp
}

/// [`UpstreamRegistry::resolve_route_access`] with the outage-parking behaviour
/// [`route_or_wait`](aiplane_core::server::upstreams::route_or_wait) gives the
/// dispatch path — for the paths that only need the resolved model id.
pub(crate) async fn resolve_or_wait(
    state: &RamaState,
    model: &str,
    access: &aiplane_core::server::upstreams::PoolAccess,
) -> Result<String, RouteError> {
    let deadline = Instant::now() + state.upstream_wait();
    loop {
        let err = match state
            .upstreams
            .resolve_route_access(model, PoolKind::Chat, access)
        {
            Ok(id) => return Ok(id),
            Err(e) => e,
        };
        if !matches!(err, RouteError::Acquire(_)) || Instant::now() >= deadline {
            return Err(err);
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// `Retry-After` for an upstream outage, in seconds — see the Anthropic path's
/// twin. Short on purpose: the wait already happened server-side.
const OUTAGE_RETRY_AFTER_SECS: u32 = 5;

pub(crate) fn route_error_response(err: RouteError) -> Response {
    // The status and wording are the error's own (see
    // `RouteError::status_and_message`); only the envelope is OpenAI's. The
    // two model errors keep their distinct shapes — OpenAI clients (the Vercel
    // AI SDK among them) branch on `param` and `code`, not on the message.
    let (status, message) = err.status_and_message();
    let code = match err {
        RouteError::UnknownModel(_) => "model_not_found",
        RouteError::ModelNotAllowed(_) => "model_not_allowed",
        RouteError::ContextLengthExceeded { .. } => "context_length_exceeded",
        RouteError::Acquire(_) => "upstream_unreachable",
    };
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if matches!(err, RouteError::Acquire(_)) {
        // The gateway already parked this request for the whole wait budget
        // (`upstreams::wait`), so the outage is real. Keep the `503` OpenAI
        // clients understand, but attach `Retry-After` so their backoff has a
        // number to work from rather than guessing.
        let mut resp = error_response(status, code, &message);
        if let Ok(v) = rama::http::HeaderValue::from_str(&OUTAGE_RETRY_AFTER_SECS.to_string()) {
            resp.headers_mut()
                .insert(rama::http::header::RETRY_AFTER, v);
        }
        return resp;
    }
    // With `param: "model"` so clients treat it as a bad request rather than
    // something to retry.
    let param = if matches!(err, RouteError::ContextLengthExceeded { .. }) {
        "messages"
    } else {
        "model"
    };
    request_error_response(status, code, Some(param), &message)
}

/// OpenAI's request-error shape: `type: "invalid_request_error"`, the `code`,
/// and the request parameter at fault, when there is one. SDKs branch on
/// `param` and `code`, not on the message.
pub(crate) fn request_error_response(
    status: StatusCode,
    code: &str,
    param: Option<&str>,
    message: &str,
) -> Response {
    let body = json!({
        "error": {
            "message": message,
            "type": "invalid_request_error",
            "param": param,
            "code": code,
        }
    });
    (
        status,
        [("content-type", "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// OpenAI's `404 model_not_found` for a model no backend serves.
///
/// Still its own function because `GET /v1/models/{id}` produces this without
/// a `RouteError` to ask — but it asks one anyway, so the wording has a single
/// source.
fn model_not_found_response(model: &str) -> Response {
    route_error_response(RouteError::UnknownModel(model.to_string()))
}

/// OpenAI-shaped error envelope. Matches the axum side so existing
/// clients don't need to special-case the rama path.
pub(crate) fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    aiplane_api::pages::json_error(status, code, message)
}

const REQUEST_HEADER_DENYLIST: &[&str] = &[
    "authorization",
    // The same gateway credential in its other spelling (an Anthropic-format
    // client sets one or the other, and Claude Code's model discovery sets
    // both). Forwarding it would hand our caller's token to the backend.
    "x-api-key",
    "host",
    "content-length",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "expect",
    // Gateway-internal routing hint (see `upstreams::affinity`). It names the
    // caller's *session*, which is nobody's business upstream — least of all a
    // third-party provider's, where forwarding it would disclose a stable
    // per-session identifier for no reason. It is consumed here and stops here.
    aiplane_core::server::upstreams::affinity::AFFINITY_HEADER,
    aiplane_core::server::upstreams::affinity::LEGACY_AFFINITY_HEADER,
    // We inspect upstream bytes for usage and SSE frames, so every outbound
    // path requests identity explicitly and a client preference cannot replace it.
    "accept-encoding",
];

const RESPONSE_HEADER_DENYLIST: &[&str] = &[
    "content-length",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn is_request_header_forwarded(name: &HeaderName) -> bool {
    !REQUEST_HEADER_DENYLIST
        .iter()
        .any(|n| n.eq_ignore_ascii_case(name.as_str()))
}

fn is_response_header_forwarded(name: &HeaderName) -> bool {
    !RESPONSE_HEADER_DENYLIST
        .iter()
        .any(|n| n.eq_ignore_ascii_case(name.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: &Bytes) -> serde_json::Value {
        serde_json::from_slice(body).unwrap()
    }

    fn tokens_of(kind: UsageKind, body: serde_json::Value) -> usage::TokenCounts {
        response_metrics(kind, &Bytes::from(body.to_string())).0
    }

    #[test]
    fn a_bare_total_counts_as_input_for_input_only_kinds() {
        let bare = json!({"usage": {"total_tokens": 9}});
        for kind in [UsageKind::Embedding, UsageKind::Rerank] {
            assert_eq!(
                tokens_of(kind, bare.clone()),
                usage::TokenCounts::new(Some(9), None, Some(9), None)
            );
        }
    }

    #[test]
    fn a_bare_total_stays_unsplit_for_a_chat_call() {
        let bare = json!({"usage": {"total_tokens": 9}});
        assert_eq!(
            tokens_of(UsageKind::Chat, bare),
            usage::TokenCounts::new(None, None, Some(9), None)
        );
    }

    #[test]
    fn a_reported_prompt_count_is_kept_as_is() {
        let full = json!({"usage": {"prompt_tokens": 4, "total_tokens": 9}});
        assert_eq!(
            tokens_of(UsageKind::Embedding, full),
            usage::TokenCounts::new(Some(4), None, Some(9), None)
        );
    }

    /// The gateway's own routing hint must not travel further than the gateway.
    ///
    /// `x-aiplane-affinity` names the caller's session. Upstream it means
    /// nothing, and on a cloud pool it would hand a third party a stable
    /// per-session identifier for no reason at all.
    #[test]
    fn the_affinity_header_is_consumed_not_forwarded() {
        let affinity =
            HeaderName::from_static(aiplane_core::server::upstreams::affinity::AFFINITY_HEADER);
        assert!(!is_request_header_forwarded(&affinity));
        // Including under the spelling it had before the rename, which is
        // still honoured and so must still be stripped.
        assert!(!is_request_header_forwarded(&HeaderName::from_static(
            aiplane_core::server::upstreams::affinity::LEGACY_AFFINITY_HEADER
        )));
        // The caller's credential must not travel either, in either spelling.
        assert!(!is_request_header_forwarded(&HeaderName::from_static(
            "authorization"
        )));
        assert!(!is_request_header_forwarded(&HeaderName::from_static(
            "x-api-key"
        )));
        // An ordinary client header still does.
        assert!(is_request_header_forwarded(&HeaderName::from_static(
            "anthropic-beta"
        )));
    }

    #[test]
    fn force_usage_injects_on_streaming_and_reports_client_opt_in() {
        // Streaming client that DIDN'T ask for usage → we inject it and flag
        // suppression (tap-but-hide the frame).
        let body = Bytes::from(r#"{"model":"m","stream":true,"messages":[]}"#);
        let (out, suppress) = force_usage_in_body(body);
        assert_eq!(parse(&out)["stream_options"]["include_usage"], json!(true));
        assert!(
            suppress,
            "client didn't opt in → hide the injected usage frame"
        );

        // Streaming client that DID ask → keep it, don't suppress.
        let body = Bytes::from(
            r#"{"model":"m","stream":true,"stream_options":{"include_usage":true},"messages":[]}"#,
        );
        let (out, suppress) = force_usage_in_body(body);
        assert_eq!(parse(&out)["stream_options"]["include_usage"], json!(true));
        assert!(!suppress, "client opted in → forward the usage frame");
    }

    #[test]
    fn force_usage_leaves_non_streaming_untouched() {
        // `stream_options` is invalid without `stream:true`, so a non-streaming
        // body must pass through unchanged (no injection, no suppression).
        let body = Bytes::from(r#"{"model":"m","messages":[]}"#);
        let (out, suppress) = force_usage_in_body(body);
        assert!(parse(&out).get("stream_options").is_none());
        assert!(!suppress);
    }

    #[test]
    fn percent_decode_passes_through_unencoded() {
        // Raw `/` (the form real clients send) is untouched.
        assert_eq!(
            percent_decode("mistralai/Voxtral-Mini-4B-Realtime-2602"),
            "mistralai/Voxtral-Mini-4B-Realtime-2602"
        );
    }

    #[test]
    fn percent_decode_decodes_encoded_slash_preserving_case() {
        assert_eq!(
            percent_decode("Qwen%2FQwen3.6-35B-A3B-FP8"),
            "Qwen/Qwen3.6-35B-A3B-FP8"
        );
        // Lowercase hex digits too.
        assert_eq!(percent_decode("a%2fb"), "a/b");
    }

    #[test]
    fn percent_decode_leaves_truncated_sequences_alone() {
        assert_eq!(percent_decode("ends-with-%2"), "ends-with-%2");
        assert_eq!(percent_decode("bad-%zz-seq"), "bad-%zz-seq");
    }

    #[test]
    fn model_not_found_response_is_openai_shaped_404() {
        let resp = model_not_found_response("ghost-model");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn strip_drops_stream_options_when_stream_missing() {
        let body =
            Bytes::from(r#"{"model":"m","messages":[],"stream_options":{"include_usage":true}}"#);
        let out = strip_stream_options_when_not_streaming(body);
        let v = parse(&out);
        assert!(v.get("stream_options").is_none());
        assert_eq!(v["model"], "m");
    }

    #[test]
    fn strip_drops_stream_options_when_stream_false() {
        let body =
            Bytes::from(r#"{"model":"m","stream":false,"stream_options":{"include_usage":true}}"#);
        let out = strip_stream_options_when_not_streaming(body);
        let v = parse(&out);
        assert!(v.get("stream_options").is_none());
        assert_eq!(v["stream"], false);
    }

    #[test]
    fn routing_state_includes_gateway_owned_tool_requirement() {
        let state = routing_state(
            &serde_json::json!({"model": "default", "messages": []}),
            true,
        );
        assert_eq!(state["tools"].as_array().map(Vec::len), Some(1));

        let client_tools = serde_json::json!({"tools": [{"type": "function"}]});
        assert_eq!(routing_state(&client_tools, true), client_tools);
    }

    #[test]
    fn strip_keeps_stream_options_when_stream_true() {
        let body =
            Bytes::from(r#"{"model":"m","stream":true,"stream_options":{"include_usage":true}}"#);
        let out = strip_stream_options_when_not_streaming(body);
        let v = parse(&out);
        assert!(v.get("stream_options").is_some());
        assert_eq!(v["stream"], true);
    }

    #[test]
    fn strip_passes_through_when_field_absent() {
        // Fast-path: same Bytes instance returned (no parse, no realloc).
        let body = Bytes::from(r#"{"model":"m","messages":[]}"#);
        let ptr_before = body.as_ptr();
        let out = strip_stream_options_when_not_streaming(body);
        assert_eq!(out.as_ptr(), ptr_before);
    }

    #[test]
    fn strip_passes_malformed_json_through_unchanged() {
        // Garbage body should reach the downstream parser, not get
        // silently rewritten here. (The needle still has to match —
        // otherwise we hit the fast path.)
        let body = Bytes::from(r#"{ not valid json stream_options here"#);
        let out = strip_stream_options_when_not_streaming(body.clone());
        assert_eq!(&out[..], &body[..]);
    }

    #[test]
    fn image_edit_units_counts_both_multipart_image_names() {
        let fields = vec![
            MultipartField {
                name: "image[]".into(),
                filename: None,
                content_type: None,
                bytes: Bytes::new(),
            },
            MultipartField {
                name: "image".into(),
                filename: None,
                content_type: None,
                bytes: Bytes::new(),
            },
        ];
        assert_eq!(image_edit_units(&fields), Some(2.0));
    }

    #[test]
    fn zero_provider_duration_uses_measured_duration() {
        assert_eq!(prefer_positive(Some(0.0), Some(4.5)), Some(4.5));
        assert_eq!(prefer_positive(Some(2.0), Some(4.5)), Some(2.0));
    }

    #[test]
    fn chunk_meta_absorbs_envelope_fields_field_by_field() {
        let mut meta = ChunkMeta::default();
        // First chunk carries id + system_fingerprint; later chunks drop
        // the fingerprint but keep id. Absorb must retain each field's
        // last seen value rather than clobbering with the missing ones.
        meta.absorb(&serde_json::json!({
            "id": "chatcmpl-1", "created": 100, "model": "qwen",
            "system_fingerprint": "fp_x"
        }));
        meta.absorb(&serde_json::json!({"id": "chatcmpl-1", "created": 100, "model": "qwen"}));
        let env = meta.envelope(serde_json::json!([]));
        assert_eq!(env["id"], "chatcmpl-1");
        assert_eq!(env["system_fingerprint"], "fp_x");
        assert_eq!(env["object"], "chat.completion.chunk");
    }

    #[test]
    fn synth_client_tool_call_chunks_reemits_full_turn() {
        let mut meta = ChunkMeta::default();
        meta.absorb(&serde_json::json!({"id": "chatcmpl-9", "created": 1, "model": "m"}));
        let mut acc = BTreeMap::new();
        acc.insert(
            0,
            ToolCallAcc {
                id: "call_a".into(),
                name: "client_tool".into(),
                arguments: r#"{"x":1}"#.into(),
            },
        );
        let chunks = synth_client_tool_call_chunks(&meta, &acc);
        assert_eq!(chunks.len(), 2);

        // First frame: assistant delta carrying the complete tool_call.
        let first = String::from_utf8(chunks[0].to_vec()).unwrap();
        let payload = first.strip_prefix("data: ").unwrap().trim_end();
        let v: Value = serde_json::from_str(payload).unwrap();
        let tc = &v["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(tc["id"], "call_a");
        assert_eq!(tc["function"]["name"], "client_tool");
        assert_eq!(tc["function"]["arguments"], r#"{"x":1}"#);
        assert!(v["choices"][0]["finish_reason"].is_null());

        // Second frame: the finish_reason terminator the client expects.
        let second = String::from_utf8(chunks[1].to_vec()).unwrap();
        let payload = second.strip_prefix("data: ").unwrap().trim_end();
        let v: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
    }
}
