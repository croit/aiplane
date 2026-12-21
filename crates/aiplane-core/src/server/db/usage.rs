// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Usage accounting: persistence + aggregation for per-user / per-backend
//! request metrics.
//!
//! Two tables (see `migrations/0022_usage.sql`), written together by the
//! batched writer in `server::usage`:
//!
//!   * `usage_events` — one raw row per upstream backend call, kept for a
//!     configurable recent window. Every period the UI offers (today …
//!     last month) falls inside that window, so they're answered from here
//!     with time-zone-correct boundaries and full detail.
//!   * `usage_daily` — daily (UTC-day) rollups kept forever, accumulated in
//!     place via UPSERT. The read source for ranges older than the raw
//!     window.
//!
//! Timestamps are stored second-precision RFC 3339 UTC
//! (`%Y-%m-%dT%H:%M:%SZ`) — the same convention `scheduled` uses — so a
//! `>= ? AND < ?` range compares lexically without the fractional-seconds
//! sort hazard (`...00.5Z` would sort *before* `...00Z`).

use std::collections::HashMap;

use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;

use super::{DbError, Pool};

/// How an event entered the gateway. The "source = access method" half of
/// the source dimension (the other half is the API token, carried on the
/// record for `/v1` calls).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageSource {
    /// The OpenAI-compatible `/v1` proxy (bearer token).
    V1Api,
    /// The built-in chat UI (session cookie).
    Chat,
    /// A cron-fired scheduled action (headless).
    Scheduled,
    /// An inbound-webhook fire (headless; triggered by `/hooks/{secret}`).
    Webhook,
    /// The RAG indexer reading documents (OCR of scans while building a
    /// collection). Has no end user: the cost belongs to the corpus, not to
    /// whoever happened to trigger the re-index.
    Indexer,
    /// An agent's own traffic, however its conversation came in — the embed
    /// widget, A2A, a parent agent's route, voice — and its side calls
    /// (router, scope guard). Booked to the agent's principal.
    Agent,
}

impl UsageSource {
    pub fn as_str(self) -> &'static str {
        match self {
            UsageSource::V1Api => "v1_api",
            UsageSource::Chat => "chat",
            UsageSource::Scheduled => "scheduled",
            UsageSource::Webhook => "webhook",
            UsageSource::Indexer => "indexer",
            UsageSource::Agent => "agent",
        }
    }
}

/// What kind of upstream the call hit — mirrors `upstreams::PoolKind`, but
/// kept local so the metrics layer doesn't couple to the registry's enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageKind {
    Chat,
    Embedding,
    Transcription,
    Image,
    Speech,
    /// Document OCR through the internal `ocr` pool. Metered like chat (the
    /// backend is a vision LLM and reports token usage), with the page count
    /// carried in `input_units` so an operator can see how much document work
    /// a user's uploads caused.
    Ocr,
    /// `POST /v1/rerank`. Priced on input tokens like an embedding; a rerank
    /// backend scores (query, document) pairs and generates nothing.
    Rerank,
    SystemOne,
}

impl UsageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            UsageKind::Chat => "chat",
            UsageKind::Embedding => "embedding",
            UsageKind::Transcription => "transcription",
            UsageKind::Image => "image",
            UsageKind::Speech => "speech",
            UsageKind::Ocr => "ocr",
            UsageKind::Rerank => "rerank",
            UsageKind::SystemOne => "system_one",
        }
    }
}

/// One measured upstream call, emitted by a hot path onto the usage channel
/// (`server::usage`) and later flushed by the batched writer. Cheap to
/// build and `Send` so it can ride the channel.
#[derive(Debug, Clone)]
pub struct UsageRecord {
    pub created_at: Timestamp,
    pub user_id: String,
    pub user_email: Option<String>,
    pub token_id: Option<String>,
    pub token_name: Option<String>,
    pub source: UsageSource,
    pub kind: UsageKind,
    pub backend: String,
    pub model: String,
    pub status: u16,
    pub duration_ms: i64,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    /// Prompt tokens served from the upstream's prompt cache; a subset of
    /// `prompt_tokens`, priced at the model's cache-read rate.
    pub cached_tokens: Option<i64>,
    /// Normalized non-token usage. For token-priced models these remain zero;
    /// for images, speech, and transcription they carry the billable units.
    pub input_units: Option<f64>,
    pub output_units: Option<f64>,
    /// Whether this call counts toward the caller's rate limits / quotas —
    /// the serving pool's `enforce_limits` flag, resolved at the call site (self-
    /// hosted pools are exempt). Recorded on every row so the dashboards still
    /// show exempt traffic while enforcement (`server::limits`) ignores it.
    pub enforce_limits: bool,
    /// Whether `user_id` is a `users.id` or a `system_principals.id`.
    pub principal_kind: crate::server::principal::PrincipalKind,
    /// The main agent at the root of the call chain, on a call made inside
    /// an agent run: whose owner budget the call spends. See [`Self::in_run`].
    pub agent_id: Option<String>,
    /// That run's serialized call chain.
    pub chain: Option<String>,
    /// Why the gateway cut the call short, if it did.
    pub stop_reason: Option<StopReason>,
}

/// Why the gateway stopped a model call before the model finished. Stored in
/// `usage_events.stop_reason`, so loops can be counted on every path that
/// meters a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The streamed text collapsed into a repetition (`loop_guard`).
    Loop,
    /// The model kept making the same tool call (`repeated_calls`).
    RepeatedCall,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Loop => "loop",
            Self::RepeatedCall => "repeated_call",
        }
    }
}

impl UsageRecord {
    /// Attribute the record to the agent run it was made in, if any. A
    /// sub-agent's call names its own principal in `user_id` but the main
    /// agent in `agent_id`, because the conversation it served is the main
    /// agent's and so is the budget.
    pub fn in_run(mut self, run: Option<&crate::server::run_chain::RunChain>) -> Self {
        self.agent_id = run.map(|r| r.agent().principal_id.clone());
        self.chain = run.map(|r| r.to_json().to_string());
        self
    }
}

/// Token counts as an upstream usage object reports them.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TokenCounts {
    pub prompt: Option<i64>,
    pub completion: Option<i64>,
    pub total: Option<i64>,
    /// Prompt tokens served from the upstream's prompt cache
    /// (`usage.prompt_tokens_details.cached_tokens`); a subset of `prompt`.
    pub cached: Option<i64>,
}

impl TokenCounts {
    pub const fn new(
        prompt: Option<i64>,
        completion: Option<i64>,
        total: Option<i64>,
        cached: Option<i64>,
    ) -> Self {
        Self {
            prompt,
            completion,
            total,
            cached,
        }
    }

    /// The cached count clamped to the prompt count it is a subset of, so a
    /// malformed usage object (more "cached" than prompt) can never price a
    /// negative fresh-token count.
    fn cached_clamped(self) -> i64 {
        let cached = self.cached.unwrap_or(0);
        let prompt = self.prompt.unwrap_or(0);
        cached.min(prompt)
    }
}

/// Pull token counts out of an OpenAI-compatible completion body or trailing
/// SSE usage frame. Both `prompt_tokens`/`completion_tokens` and
/// `input_tokens`/`output_tokens` are accepted.
pub fn usage_from_value(v: &Value) -> TokenCounts {
    let usage = v.get("usage");
    let get = |key: &str, fallback: &str| {
        usage
            .and_then(|u| u.get(key).or_else(|| u.get(fallback)))
            .and_then(Value::as_i64)
    };
    let prompt = get("prompt_tokens", "input_tokens");
    let completion = get("completion_tokens", "output_tokens");
    let total = usage
        .and_then(|u| u.get("total_tokens"))
        .and_then(Value::as_i64)
        .or_else(|| {
            prompt
                .zip(completion)
                .and_then(|(input, output)| input.checked_add(output))
        });
    let cached = usage
        .and_then(|u| u.pointer("/prompt_tokens_details/cached_tokens"))
        .and_then(Value::as_i64);
    TokenCounts::new(prompt, completion, total, cached)
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UnitUsage {
    pub input: Option<f64>,
    pub output: Option<f64>,
}

/// Read provider-neutral unit fields where providers expose them alongside
/// token usage. The response adapters add modality-specific fallbacks.
pub fn units_from_value(v: &Value) -> UnitUsage {
    let usage = v.get("usage");
    let number = |key: &str| usage.and_then(|u| u.get(key)).and_then(Value::as_f64);
    UnitUsage {
        input: number("input_units")
            .or_else(|| number("input_seconds"))
            .or_else(|| number("duration_seconds")),
        output: number("output_units"),
    }
}

/// Monetary cost of one call from its model's prices (per 1M tokens) and its
/// token counts. Prompt tokens are split at the cache: `prompt − cached`
/// prices at the input rate, `cached` at the model's cache-read rate — the
/// discount upstream providers bill (OpenRouter's MiniMax cache reads cost
/// ~80-90% less than uncached input). With no cache-read price set, the
/// cached tokens price at the input rate, so an unconfigured model keeps
/// today's full-rate cost. An unpriced model (`None`) or an unpriced side
/// costs 0, as do missing token counts — so transcription/speech rows (no
/// `usage`) and self-hosted models the operator never priced settle to 0
/// cost.
fn compute_cost(
    price: Option<&super::model_defaults::ModelPrice>,
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    cached_tokens: Option<i64>,
    input_units: Option<f64>,
    output_units: Option<f64>,
) -> f64 {
    let Some(p) = price else {
        return 0.0;
    };
    let per_million = |rate: Option<f64>, tokens: Option<i64>| -> f64 {
        rate.unwrap_or(0.0) * (tokens.unwrap_or(0) as f64) / 1_000_000.0
    };
    if p.pricing_unit == super::model_defaults::PricingUnit::Tokens {
        let counts = TokenCounts::new(prompt_tokens, completion_tokens, None, cached_tokens);
        let fresh = counts
            .prompt
            .map(|prompt| prompt - counts.cached_clamped())
            .unwrap_or(0);
        let cache_rate = p.cache_read_price.or(p.input_price);
        return per_million(p.input_price, Some(fresh))
            + per_million(cache_rate, Some(counts.cached_clamped()))
            + per_million(p.output_price, completion_tokens);
    }
    let input_cost = match input_units {
        Some(units) => p.input_price.unwrap_or(0.0) * units,
        None => per_million(p.input_price, prompt_tokens),
    };
    let output_cost = match output_units {
        Some(units) => p.output_price.unwrap_or(0.0) * units,
        None => per_million(p.output_price, completion_tokens),
    };
    input_cost + output_cost
}

fn fmt_ts(ts: Timestamp) -> String {
    ts.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn fmt_day(ts: Timestamp) -> String {
    ts.strftime("%Y-%m-%d").to_string()
}

/// Insert a batch of records in a single transaction: one raw
/// `usage_events` row each, plus an UPSERT that accumulates the matching
/// `usage_daily` rollup. Called by the writer task; collapses thousands of
/// requests into a handful of transactions per second.
pub async fn insert_batch(pool: &Pool, recs: &[UsageRecord]) -> Result<(), DbError> {
    if recs.is_empty() {
        return Ok(());
    }
    // Rates apply when the batch settles. Later refreshes never rewrite spend.
    let prices = super::model_defaults::load_prices(pool, None).await?;
    let mut tx = pool.begin().await?;
    for r in recs {
        let created = fmt_ts(r.created_at);
        let day = fmt_day(r.created_at);
        let cost: f64 = prices
            .for_backend(&r.model, &r.backend)
            .into_iter()
            .flatten()
            .map(|price| {
                compute_cost(
                    Some(&price),
                    r.prompt_tokens,
                    r.completion_tokens,
                    r.cached_tokens,
                    r.input_units,
                    r.output_units,
                )
            })
            .sum();
        sqlx::query(
            "INSERT INTO usage_events
               (id, created_at, user_id, user_email, token_id, token_name,
                source, kind, backend, model, status, duration_ms,
                 prompt_tokens, completion_tokens, total_tokens, cached_tokens,
                 input_units, output_units,
                 cost, enforce_limits, principal_kind, agent_id, chain, stop_reason)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&created)
        .bind(&r.user_id)
        .bind(r.user_email.as_deref())
        .bind(r.token_id.as_deref())
        .bind(r.token_name.as_deref())
        .bind(r.source.as_str())
        .bind(r.kind.as_str())
        .bind(&r.backend)
        .bind(&r.model)
        .bind(i64::from(r.status))
        .bind(r.duration_ms)
        .bind(r.prompt_tokens)
        .bind(r.completion_tokens)
        .bind(r.total_tokens)
        .bind(r.cached_tokens)
        .bind(r.input_units.unwrap_or(0.0))
        .bind(r.output_units.unwrap_or(0.0))
        .bind(cost)
        .bind(i64::from(r.enforce_limits))
        .bind(r.principal_kind.as_str())
        .bind(r.agent_id.as_deref())
        .bind(r.chain.as_deref())
        .bind(r.stop_reason.map(StopReason::as_str))
        .execute(&mut *tx)
        .await?;

        let is_error = i64::from(r.status >= 400);
        // `token_id` is part of the rollup key, so the "no token" case is ''
        // rather than NULL — see migration 0060: a NULL in a non-INTEGER
        // SQLite primary key compares distinct every time and would defeat
        // the upsert.
        sqlx::query(
            "INSERT INTO usage_daily
               (day, user_id, user_email, token_id, token_name, source, kind, backend, model,
                 req_count, error_count, prompt_tokens, completion_tokens, total_tokens,
                 cached_tokens, input_units, output_units, cost)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(day, user_id, token_id, source, kind, backend, model) DO UPDATE SET
                req_count         = req_count         + 1,
                error_count       = error_count       + excluded.error_count,
                prompt_tokens     = prompt_tokens     + excluded.prompt_tokens,
                 completion_tokens = completion_tokens + excluded.completion_tokens,
                 total_tokens      = total_tokens      + excluded.total_tokens,
                 cached_tokens     = cached_tokens     + excluded.cached_tokens,
                 input_units       = input_units       + excluded.input_units,
                 output_units      = output_units      + excluded.output_units,
                 cost              = cost              + excluded.cost",
        )
        .bind(&day)
        .bind(&r.user_id)
        .bind(r.user_email.as_deref())
        .bind(r.token_id.as_deref().unwrap_or(""))
        .bind(r.token_name.as_deref())
        .bind(r.source.as_str())
        .bind(r.kind.as_str())
        .bind(&r.backend)
        .bind(&r.model)
        .bind(is_error)
        .bind(r.prompt_tokens.unwrap_or(0))
        .bind(r.completion_tokens.unwrap_or(0))
        .bind(r.total_tokens.unwrap_or(0))
        .bind(r.cached_tokens.unwrap_or(0))
        .bind(r.input_units.unwrap_or(0.0))
        .bind(r.output_units.unwrap_or(0.0))
        .bind(cost)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Delete raw `usage_events` rows older than `older_than` (RFC 3339 UTC).
/// Rollups are never pruned. Returns the number of rows removed.
pub async fn prune(pool: &Pool, older_than: Timestamp) -> Result<u64, DbError> {
    let res = sqlx::query("DELETE FROM usage_events WHERE created_at < ?")
        .bind(fmt_ts(older_than))
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

// ------------------------------------------------------------------ queries

/// A reporting period. All of these are day-aligned in the viewer's
/// timezone except `Last24h`, which is a rolling sub-day window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
    Today,
    Last24h,
    ThisWeek,
    LastWeek,
    ThisMonth,
    LastMonth,
}

impl Period {
    /// Parse the `period` query param; unknown / missing → `Today`.
    pub fn parse(s: Option<&str>) -> Period {
        match s.unwrap_or("today") {
            "24h" => Period::Last24h,
            "this_week" => Period::ThisWeek,
            "last_week" => Period::LastWeek,
            "this_month" => Period::ThisMonth,
            "last_month" => Period::LastMonth,
            _ => Period::Today,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Period::Today => "today",
            Period::Last24h => "24h",
            Period::ThisWeek => "this_week",
            Period::LastWeek => "last_week",
            Period::ThisMonth => "this_month",
            Period::LastMonth => "last_month",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Period::Today => "Today",
            Period::Last24h => "Last 24 hours",
            Period::ThisWeek => "This week",
            Period::LastWeek => "Last week",
            Period::ThisMonth => "This month",
            Period::LastMonth => "Last month",
        }
    }

    pub const ALL: [Period; 6] = [
        Period::Today,
        Period::Last24h,
        Period::ThisWeek,
        Period::LastWeek,
        Period::ThisMonth,
        Period::LastMonth,
    ];
}

/// A half-open UTC instant range `[start, end)` for a period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub start: Timestamp,
    pub end: Timestamp,
}

/// Resolve a period to a UTC instant range, with day boundaries taken in
/// `tz_name` (falling back to UTC for an unknown zone). `now` is passed in
/// rather than read from the clock so this is pure and unit-testable.
pub fn period_bounds(period: Period, tz_name: &str, now: Timestamp) -> Bounds {
    let tz = jiff::tz::TimeZone::get(tz_name).unwrap_or(jiff::tz::TimeZone::UTC);
    let today = now.to_zoned_datetime(tz.clone()).date();

    // Start of a civil day, in `tz`, as a UTC instant.
    let day_start = |date: jiff::civil::Date| -> Timestamp {
        date.to_zoned_datetime(tz.clone())
            .map(|z| z.timestamp())
            .unwrap_or(now)
    };
    let add_days = |date: jiff::civil::Date, n: i64| -> jiff::civil::Date {
        date.checked_add(jiff::Span::new().days(n)).unwrap_or(date)
    };
    let add_months = |date: jiff::civil::Date, n: i64| -> jiff::civil::Date {
        date.checked_add(jiff::Span::new().months(n))
            .unwrap_or(date)
    };

    match period {
        Period::Today => Bounds {
            start: day_start(today),
            end: day_start(add_days(today, 1)),
        },
        Period::Last24h => Bounds {
            start: now
                .checked_sub(SignedDuration::from_hours(24))
                .unwrap_or(now),
            end: now,
        },
        Period::ThisWeek => {
            let from_monday = i64::from(today.weekday().to_monday_zero_offset());
            let monday = add_days(today, -from_monday);
            Bounds {
                start: day_start(monday),
                end: day_start(add_days(monday, 7)),
            }
        }
        Period::LastWeek => {
            let from_monday = i64::from(today.weekday().to_monday_zero_offset());
            let this_monday = add_days(today, -from_monday);
            Bounds {
                start: day_start(add_days(this_monday, -7)),
                end: day_start(this_monday),
            }
        }
        Period::ThisMonth => {
            let first = today.first_of_month();
            Bounds {
                start: day_start(first),
                end: day_start(add_months(first, 1)),
            }
        }
        Period::LastMonth => {
            let first = today.first_of_month();
            Bounds {
                start: day_start(add_months(first, -1)),
                end: day_start(first),
            }
        }
    }
}

/// Optional slicers applied to every aggregation query.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub source: Option<String>,
    pub backend: Option<String>,
    /// Scopes results to one user — set for the self-view, `None` for admin.
    pub user_id: Option<String>,
    /// Scopes results to one API token — the per-token drill-down.
    /// `Some(id)` is that token, `Some("")` is everything that arrived
    /// without one (chat, scheduled runs), and `None` is no filter at all.
    pub token_id: Option<String>,
}

impl Filter {
    /// `rollup` selects the `usage_daily` spelling of "no token" (`''`, the
    /// column is NOT NULL) over the raw table's (NULL). It matters for more
    /// than tidiness: wrapping the column in `COALESCE` makes SQLite ignore
    /// `usage_daily_token`, so the drill-down would range-scan by day.
    fn where_sql(&self, rollup: bool) -> (String, Vec<String>) {
        let mut sql = String::new();
        let mut binds = Vec::new();
        if let Some(s) = self.source.as_ref().filter(|s| !s.is_empty()) {
            sql.push_str(" AND source = ?");
            binds.push(s.clone());
        }
        if let Some(b) = self.backend.as_ref().filter(|s| !s.is_empty()) {
            sql.push_str(" AND backend = ?");
            binds.push(b.clone());
        }
        if let Some(u) = self.user_id.as_ref().filter(|s| !s.is_empty()) {
            sql.push_str(" AND user_id = ?");
            binds.push(u.clone());
        }
        // Any `Some` applies, empty string included: '' is not "no filter"
        // here, it selects the rows that carry no token at all (chat and
        // scheduled traffic). "No filter" is `None`.
        if let Some(t) = self.token_id.as_ref() {
            if rollup {
                sql.push_str(" AND token_id = ?");
            } else {
                // The raw table spells "no token" NULL.
                sql.push_str(" AND COALESCE(token_id, '') = ?");
            }
            binds.push(t.clone());
        }
        (sql, binds)
    }
}

/// Top-line totals for a window. `total_cost` is in the deployment currency
/// (`[usage] currency`), summed from the immutable per-row `cost`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, schemars::JsonSchema)]
pub struct Summary {
    pub requests: i64,
    pub total_tokens: i64,
    pub total_cost: f64,
    pub unique_users: i64,
    pub errors: i64,
}

/// One grouped breakdown row (by user / token / backend / source / model).
#[derive(Debug, Clone, PartialEq, serde::Serialize, schemars::JsonSchema)]
pub struct GroupCount {
    /// The grouping key (user_id, token id, backend name, source, or model).
    pub key: String,
    /// Display label (user email for by-user, token name for by-token; same
    /// as key otherwise).
    pub label: String,
    pub requests: i64,
    pub total_tokens: i64,
    pub input_units: f64,
    pub output_units: f64,
    pub cost: f64,
    pub errors: i64,
}

/// Everything the usage page renders for one window+filter.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Aggregates {
    pub summary: Summary,
    /// Empty for the self-view (a user is the only user in their own data).
    pub by_user: Vec<GroupCount>,
    /// Per-API-token breakdown. Keyed by `tokens.id`, labelled with the
    /// denormalised token name; the '' key is everything that arrived
    /// without a token (chat, scheduled runs).
    pub by_token: Vec<GroupCount>,
    pub by_backend: Vec<GroupCount>,
    pub by_source: Vec<GroupCount>,
    pub by_model: Vec<GroupCount>,
}

/// Group key for a per-token breakdown. `usage_events` spells "no token"
/// NULL and `usage_daily` spells it '', so the key normalises both to '' —
/// otherwise a window spanning both tables splits one token in two.
const TOKEN_KEY: &str = "COALESCE(token_id, '')";

/// Which physical table answers a window. Raw is precise (and serves every
/// UI period); daily rollups serve ranges older than the retention window.
struct ReadPlan {
    table: &'static str,
    time_col: &'static str,
    start: String,
    end: String,
    /// `usage_daily` pre-aggregates counts; `usage_events` is row-per-call.
    rollup: bool,
}

impl ReadPlan {
    fn req_expr(&self) -> &'static str {
        if self.rollup {
            "COALESCE(SUM(req_count), 0)"
        } else {
            "COUNT(*)"
        }
    }
    fn err_expr(&self) -> &'static str {
        if self.rollup {
            "COALESCE(SUM(error_count), 0)"
        } else {
            "COALESCE(SUM(CASE WHEN status >= 400 THEN 1 ELSE 0 END), 0)"
        }
    }
}

/// Aggregate a window into summary + breakdowns. Picks the raw table when
/// `bounds.start` is within `retention_days` of `now` (always true for the
/// UI's periods), else the daily rollups.
pub async fn aggregate(
    pool: &Pool,
    bounds: Bounds,
    filter: &Filter,
    retention_days: i64,
    now: Timestamp,
    include_by_user: bool,
) -> Result<Aggregates, DbError> {
    // Clamp to ≥1 day (a zero/negative window would route every query to the
    // coarser rollups); `saturating_mul` guards an absurd config from
    // overflowing.
    let plan = read_plan(bounds, retention_days, now);

    let summary = query_summary(pool, &plan, filter).await?;
    let by_backend = query_group(pool, &plan, filter, "backend", "backend").await?;
    let by_source = query_group(pool, &plan, filter, "source", "source").await?;
    let by_model = query_group(pool, &plan, filter, "model", "model").await?;
    let by_user = if include_by_user {
        query_group(pool, &plan, filter, "user_id", "MAX(user_email)").await?
    } else {
        Vec::new()
    };
    // Both tables carry the token, but they spell "no token" differently
    // (NULL on the raw rows, '' on the rollups) — normalise so a period that
    // crosses into the rollups doesn't split one token into two rows.
    let by_token = query_group(pool, &plan, filter, TOKEN_KEY, "MAX(token_name)").await?;

    Ok(Aggregates {
        summary,
        by_user,
        by_token,
        by_backend,
        by_source,
        by_model,
    })
}

/// Which physical table answers a window: the raw events while they are still
/// retained (precise, and every UI period lands here), the daily rollups
/// beyond that. Shared by [`aggregate`] and [`by_token`] so a caller cannot
/// pick a different table for the same window.
fn read_plan(bounds: Bounds, retention_days: i64, now: Timestamp) -> ReadPlan {
    // Clamp to >= 1 day (a zero/negative window would route every query to
    // the coarser rollups); `saturating_mul` guards an absurd config from
    // overflowing.
    let horizon = now
        .checked_sub(SignedDuration::from_hours(
            retention_days.max(1).saturating_mul(24),
        ))
        .unwrap_or(now);
    if bounds.start < horizon {
        ReadPlan {
            table: "usage_daily",
            time_col: "day",
            start: fmt_day(bounds.start),
            end: fmt_day(bounds.end),
            rollup: true,
        }
    } else {
        ReadPlan {
            table: "usage_events",
            time_col: "created_at",
            start: fmt_ts(bounds.start),
            end: fmt_ts(bounds.end),
            rollup: false,
        }
    }
}

async fn query_summary(pool: &Pool, plan: &ReadPlan, filter: &Filter) -> Result<Summary, DbError> {
    let (fsql, binds) = filter.where_sql(plan.rollup);
    let sql = format!(
        "SELECT {req} AS requests, COALESCE(SUM(total_tokens), 0) AS total_tokens, \
                COALESCE(SUM(cost), 0) AS total_cost, \
                COUNT(DISTINCT user_id) AS unique_users, {err} AS errors \
         FROM {table} WHERE {col} >= ? AND {col} < ?{fsql}",
        req = plan.req_expr(),
        err = plan.err_expr(),
        table = plan.table,
        col = plan.time_col,
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(&*sql))
        .bind(&plan.start)
        .bind(&plan.end);
    for b in &binds {
        q = q.bind(b);
    }
    let row = q.fetch_one(pool).await?;
    Ok(Summary {
        requests: row.try_get("requests")?,
        total_tokens: row.try_get("total_tokens")?,
        total_cost: row.try_get("total_cost")?,
        unique_users: row.try_get("unique_users")?,
        errors: row.try_get("errors")?,
    })
}

async fn query_group(
    pool: &Pool,
    plan: &ReadPlan,
    filter: &Filter,
    key_col: &str,
    label_expr: &str,
) -> Result<Vec<GroupCount>, DbError> {
    let (fsql, binds) = filter.where_sql(plan.rollup);
    let sql = format!(
        "SELECT {key} AS k, {label} AS label, {req} AS requests, \
                COALESCE(SUM(total_tokens), 0) AS total_tokens, \
                COALESCE(SUM(input_units), 0) AS input_units, \
                COALESCE(SUM(output_units), 0) AS output_units, \
                COALESCE(SUM(cost), 0) AS cost, {err} AS errors \
         FROM {table} WHERE {col} >= ? AND {col} < ?{fsql} \
         GROUP BY {key} ORDER BY requests DESC, k ASC",
        key = key_col,
        label = label_expr,
        req = plan.req_expr(),
        err = plan.err_expr(),
        table = plan.table,
        col = plan.time_col,
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(&*sql))
        .bind(&plan.start)
        .bind(&plan.end);
    for b in &binds {
        q = q.bind(b);
    }
    let rows = q.fetch_all(pool).await?;
    rows.iter()
        .map(|row| {
            let key: String = row.try_get("k")?;
            let label: Option<String> = row.try_get("label")?;
            Ok(GroupCount {
                label: label.unwrap_or_else(|| key.clone()),
                key,
                requests: row.try_get("requests")?,
                total_tokens: row.try_get("total_tokens")?,
                input_units: row.try_get("input_units")?,
                output_units: row.try_get("output_units")?,
                cost: row.try_get("cost")?,
                errors: row.try_get("errors")?,
            })
        })
        .collect()
}

/// Per-backend request counts bucketed across the recent window, oldest →
/// newest, for the backends-page sparkline. `bucket_minutes` is each
/// bucket's width and `buckets` how many (e.g. 5 × 12 = the last hour).
/// Backends with no recent activity are absent from the map. Counts every
/// source (a backend's total load), not just one access method.
///
/// Bucketing is done with Rust-computed RFC 3339 boundary strings + lexical
/// `>=`/`<` comparisons (the convention used everywhere else here), so it
/// doesn't depend on SQLite parsing the stored `…Z` timestamps.
pub async fn recent_buckets_by_backend(
    pool: &Pool,
    now: Timestamp,
    bucket_minutes: i64,
    buckets: i64,
) -> Result<HashMap<String, Vec<i64>>, DbError> {
    if buckets <= 0 || bucket_minutes <= 0 {
        return Ok(HashMap::new());
    }
    // `buckets + 1` edges, oldest first; bucket k spans [edges[k], edges[k+1]).
    let edges: Vec<String> = (0..=buckets)
        .rev()
        .map(|i| {
            let t = now
                .checked_sub(SignedDuration::from_mins(i * bucket_minutes))
                .unwrap_or(now);
            fmt_ts(t)
        })
        .collect();

    let mut cols = String::new();
    for k in 0..buckets {
        cols.push_str(&format!(
            ", SUM(CASE WHEN created_at >= ? AND created_at < ? THEN 1 ELSE 0 END) AS b{k}"
        ));
    }
    let sql =
        format!("SELECT backend{cols} FROM usage_events WHERE created_at >= ? GROUP BY backend");
    let mut q = sqlx::query(sqlx::AssertSqlSafe(&*sql));
    for k in 0..buckets as usize {
        q = q.bind(&edges[k]).bind(&edges[k + 1]);
    }
    q = q.bind(&edges[0]);

    let rows = q.fetch_all(pool).await?;
    let mut map = HashMap::new();
    for row in &rows {
        let backend: String = row.try_get("backend")?;
        let mut v = vec![0i64; buckets as usize];
        for (k, slot) in v.iter_mut().enumerate() {
            *slot = row.try_get(format!("b{k}").as_str())?;
        }
        map.insert(backend, v);
    }
    Ok(map)
}

/// Distinct backend names seen in the raw window — populates the page's
/// backend filter dropdown. Raw-only (the UI windows are all in-window).
pub async fn distinct_backends(pool: &Pool, bounds: Bounds) -> Result<Vec<String>, DbError> {
    let rows = sqlx::query(
        "SELECT DISTINCT backend FROM usage_events \
         WHERE created_at >= ? AND created_at < ? ORDER BY backend",
    )
    .bind(fmt_ts(bounds.start))
    .bind(fmt_ts(bounds.end))
    .fetch_all(pool)
    .await?;
    rows.iter().map(|r| Ok(r.try_get("backend")?)).collect()
}

/// Distinct `(token_id, token_name)` seen in a window, for the `/usage` token
/// picker. Scoped to one user when `user_id` is set (the self view).
///
/// Deliberately *not* derived from the page's filtered aggregate: a picker
/// built from filtered rows collapses to the option already selected, so
/// there is no way to switch to another token without first clearing the
/// filter — and none at all when the selected token has no traffic in the
/// chosen period. `distinct_backends` has the same shape for the same reason.
pub async fn distinct_tokens(
    pool: &Pool,
    bounds: Bounds,
    user_id: Option<&str>,
) -> Result<Vec<(String, String)>, DbError> {
    let mut sql = String::from(
        "SELECT COALESCE(token_id, '') AS k, COALESCE(MAX(token_name), '') AS label \
         FROM usage_events WHERE created_at >= ? AND created_at < ?",
    );
    if user_id.is_some() {
        sql.push_str(" AND user_id = ?");
    }
    sql.push_str(" GROUP BY COALESCE(token_id, '') ORDER BY label, k");
    let mut q = sqlx::query(sqlx::AssertSqlSafe(&*sql))
        .bind(fmt_ts(bounds.start))
        .bind(fmt_ts(bounds.end));
    if let Some(u) = user_id {
        q = q.bind(u);
    }
    let rows = q.fetch_all(pool).await?;
    rows.iter()
        .map(|r| Ok((r.try_get("k")?, r.try_get("label")?)))
        .collect()
}

/// One subject's metered usage of one model since an instant — a row of
/// [`usage_by_model_in_window`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WindowUsage {
    pub requests: i64,
    pub tokens: i64,
    pub cost: f64,
}

/// Month-to-date-style per-token totals for a window — one query, where
/// [`aggregate`] would run five and discard four.
///
/// `user_id` scopes it to one owner (the `/tokens` page); `None` covers the
/// whole deployment (the admin register). Shared by both so the two pages
/// cannot drift on what "this token's usage" counts.
pub async fn by_token(
    pool: &Pool,
    bounds: Bounds,
    user_id: Option<&str>,
    retention_days: i64,
    now: Timestamp,
) -> Result<Vec<GroupCount>, DbError> {
    let filter = Filter {
        user_id: user_id.map(str::to_string),
        ..Default::default()
    };
    let plan = read_plan(bounds, retention_days, now);
    query_group(pool, &plan, &filter, TOKEN_KEY, "MAX(token_name)").await
}

/// Whose usage a window read measures.
///
/// The two subjects differ only in which column they filter, so they share
/// one query rather than two copies of the model-narrowing and bind logic.
/// Lives here, next to that query, so the enforcer does not have to keep its
/// own enum just to pick between two functions.
#[derive(Debug, Clone, Copy)]
pub enum Subject<'a> {
    /// A user's whole budget: every token, plus chat and scheduled runs.
    User(&'a str),
    /// One API token's own slice of it.
    Token(&'a str),
    /// One agent's owner budget: every call made in its conversations, its
    /// sub-agents' and its router's included (`usage_events.agent_id`).
    Agent(&'a str),
}

impl<'a> Subject<'a> {
    /// The column this subject filters on. A compile-time literal, never
    /// caller input, so interpolating it into the SQL is safe.
    fn column(self) -> &'static str {
        match self {
            Subject::User(_) => "user_id",
            Subject::Token(_) => "token_id",
            Subject::Agent(_) => "agent_id",
        }
    }
    fn id(self) -> &'a str {
        match self {
            Subject::User(id) | Subject::Token(id) | Subject::Agent(id) => id,
        }
    }
}

/// Usage accumulated since an instant, for one subject, per model — the read
/// behind limit enforcement (`server::limits`), which decides per model which
/// rule a call's spend belongs to. Counts only `enforce_limits = 1` rows
/// (exempt pools never consume a budget).
pub async fn usage_by_model_in_window(
    pool: &Pool,
    subject: Subject<'_>,
    since: Timestamp,
) -> Result<Vec<(String, WindowUsage)>, DbError> {
    let sql = format!(
        "SELECT model, COUNT(*) AS requests, COALESCE(SUM(total_tokens), 0) AS tokens, \
                COALESCE(SUM(cost), 0) AS cost \
         FROM usage_events \
         WHERE {} = ? AND created_at >= ? AND enforce_limits = 1 \
         GROUP BY model",
        subject.column(),
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(&*sql))
        .bind(subject.id())
        .bind(fmt_ts(since))
        .fetch_all(pool)
        .await?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get("model")?,
                WindowUsage {
                    requests: row.try_get("requests")?,
                    tokens: row.try_get("tokens")?,
                    cost: row.try_get("cost")?,
                },
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> Pool {
        super::super::open(std::path::Path::new(":memory:"))
            .await
            .unwrap()
    }

    fn rec(
        user: &str,
        backend: &str,
        source: UsageSource,
        total: i64,
        at: Timestamp,
    ) -> UsageRecord {
        UsageRecord {
            created_at: at,
            user_id: user.into(),
            user_email: Some(format!("{user}@x")),
            token_id: None,
            token_name: None,
            source,
            kind: UsageKind::Chat,
            backend: backend.into(),
            model: "qwen".into(),
            status: 200,
            duration_ms: 10,
            prompt_tokens: Some(total / 2),
            completion_tokens: Some(total / 2),
            total_tokens: Some(total),
            cached_tokens: None,
            input_units: None,
            output_units: None,
            enforce_limits: true,
            principal_kind: crate::server::principal::PrincipalKind::User,
            agent_id: None,
            chain: None,
            stop_reason: None,
        }
    }

    /// A record with a token, for the per-token accounting tests.
    fn rec_with_token(user: &str, token: Option<&str>, total: i64, at: Timestamp) -> UsageRecord {
        UsageRecord {
            token_id: token.map(str::to_string),
            token_name: token.map(|t| format!("{t}-name")),
            source: UsageSource::V1Api,
            ..rec(user, "b", UsageSource::V1Api, total, at)
        }
    }

    /// The rollup keys on the token, and the "no token" case must collapse
    /// into a single row per day.
    ///
    /// The trap this pins: SQLite allows NULLs in a non-INTEGER primary key
    /// and treats every one as distinct, so keying the rollup on a nullable
    /// `token_id` would stop `ON CONFLICT` firing for chat traffic — one
    /// `usage_daily` row per request instead of per day, forever.
    #[tokio::test]
    async fn the_daily_rollup_keys_on_the_token_without_splitting_on_null() {
        let pool = pool().await;
        let now = Timestamp::now();
        insert_batch(
            &pool,
            &[
                rec_with_token("alice", Some("tok-a"), 10, now),
                rec_with_token("alice", Some("tok-a"), 10, now),
                rec_with_token("alice", Some("tok-b"), 5, now),
                rec_with_token("alice", None, 7, now),
                rec_with_token("alice", None, 7, now),
            ],
        )
        .await
        .unwrap();

        // Three rollup rows: tok-a, tok-b, and one for all the token-less
        // traffic — not five.
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_daily")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 3, "one rollup row per (day, token), not per request");

        let none_reqs: i64 =
            sqlx::query_scalar("SELECT req_count FROM usage_daily WHERE token_id = ''")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(none_reqs, 2, "token-less requests accumulate into one row");

        let a_tokens: i64 =
            sqlx::query_scalar("SELECT total_tokens FROM usage_daily WHERE token_id = 'tok-a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(a_tokens, 20);
    }

    #[tokio::test]
    async fn aggregate_breaks_down_by_token() {
        let pool = pool().await;
        let now = Timestamp::now();
        insert_batch(
            &pool,
            &[
                rec_with_token("alice", Some("tok-a"), 10, now),
                rec_with_token("alice", Some("tok-b"), 5, now),
                rec_with_token("alice", None, 7, now),
            ],
        )
        .await
        .unwrap();
        let bounds = Bounds {
            start: now - SignedDuration::from_hours(1),
            end: now + SignedDuration::from_hours(1),
        };
        let agg = aggregate(&pool, bounds, &Filter::default(), 90, now, false)
            .await
            .unwrap();
        assert_eq!(agg.by_token.len(), 3, "{:?}", agg.by_token);
        let a = agg
            .by_token
            .iter()
            .find(|g| g.key == "tok-a")
            .expect("tok-a row");
        assert_eq!(a.total_tokens, 10);
        assert_eq!(a.label, "tok-a-name", "the denormalised name is the label");
        assert!(
            agg.by_token.iter().any(|g| g.key.is_empty()),
            "token-less traffic gets its own row: {:?}",
            agg.by_token
        );
    }

    /// `Some("")` selects the token-less rows; `None` is no filter at all.
    /// Conflating the two is easy — the other filter fields *do* treat empty
    /// as absent — and it would make the "chat & scheduled" drill-down on
    /// /usage silently show everything instead.
    #[tokio::test]
    async fn an_empty_token_filter_selects_the_token_less_rows() {
        let pool = pool().await;
        let now = Timestamp::now();
        insert_batch(
            &pool,
            &[
                rec_with_token("alice", Some("tok-a"), 10, now),
                rec_with_token("alice", None, 7, now),
            ],
        )
        .await
        .unwrap();
        let bounds = Bounds {
            start: now - SignedDuration::from_hours(1),
            end: now + SignedDuration::from_hours(1),
        };

        let none = aggregate(
            &pool,
            bounds,
            &Filter {
                token_id: Some(String::new()),
                ..Default::default()
            },
            90,
            now,
            false,
        )
        .await
        .unwrap();
        assert_eq!(none.summary.requests, 1);
        assert_eq!(none.summary.total_tokens, 7);

        let one = aggregate(
            &pool,
            bounds,
            &Filter {
                token_id: Some("tok-a".into()),
                ..Default::default()
            },
            90,
            now,
            false,
        )
        .await
        .unwrap();
        assert_eq!(one.summary.total_tokens, 10);

        let unfiltered = aggregate(&pool, bounds, &Filter::default(), 90, now, false)
            .await
            .unwrap();
        assert_eq!(unfiltered.summary.requests, 2);
    }

    async fn window_total(pool: &Pool, subject: Subject<'_>, since: Timestamp) -> WindowUsage {
        usage_by_model_in_window(pool, subject, since)
            .await
            .unwrap()
            .into_iter()
            .fold(WindowUsage::default(), |acc, (_, u)| WindowUsage {
                requests: acc.requests + u.requests,
                tokens: acc.tokens + u.tokens,
                cost: acc.cost + u.cost,
            })
    }

    /// A token's window read must count only that token — the whole point of
    /// the second ceiling.
    #[tokio::test]
    async fn window_usage_for_token_counts_only_that_token() {
        let pool = pool().await;
        let now = Timestamp::now();
        insert_batch(
            &pool,
            &[
                rec_with_token("alice", Some("tok-a"), 10, now),
                rec_with_token("alice", Some("tok-b"), 100, now),
                rec_with_token("alice", None, 1000, now),
            ],
        )
        .await
        .unwrap();
        let since = now - SignedDuration::from_hours(1);
        let a = window_total(&pool, Subject::Token("tok-a"), since).await;
        assert_eq!((a.requests, a.tokens), (1, 10));
        // The owner's own budget still sees everything they spent.
        let user = window_total(&pool, Subject::User("alice"), since).await;
        assert_eq!((user.requests, user.tokens), (3, 1110));
    }

    /// A record made in a run names the run's main agent as `agent_id` and
    /// stores the chain, whichever principal made the call.
    #[tokio::test]
    async fn a_record_in_an_agent_run_is_charged_to_the_runs_main_agent() {
        use crate::server::principal::{GrantSet, SystemPrincipal};
        use crate::server::run_chain::{Frame, RunChain};
        let principal = |id: &str| SystemPrincipal {
            id: id.into(),
            name: format!("{id}-name"),
            grants: std::sync::Arc::new(GrantSet::default()),
        };
        let chain = RunChain::root(
            "s1",
            None,
            Frame::for_principal(&principal("main"), Some(1)),
        )
        .enter(Frame::for_principal(&principal("sub"), Some(2)))
        .unwrap();
        let pool = pool().await;
        let now = Timestamp::now();
        insert_batch(
            &pool,
            &[
                rec("sub", "b", UsageSource::Scheduled, 30, now).in_run(Some(&chain)),
                rec("main", "b", UsageSource::Scheduled, 5, now).in_run(None),
            ],
        )
        .await
        .unwrap();
        let since = now - SignedDuration::from_hours(1);
        let spent = window_total(&pool, Subject::Agent("main"), since).await;
        assert_eq!((spent.requests, spent.tokens), (1, 30));
        let stored: Option<String> =
            sqlx::query_scalar("SELECT chain FROM usage_events WHERE agent_id = 'main'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let stored: serde_json::Value = serde_json::from_str(&stored.unwrap()).unwrap();
        assert_eq!(stored, chain.to_json());
    }

    #[test]
    fn usage_from_value_reads_openai_shape() {
        let v = serde_json::json!({
            "usage": {"prompt_tokens": 12, "completion_tokens": 7, "total_tokens": 19}
        });
        assert_eq!(
            usage_from_value(&v),
            TokenCounts::new(Some(12), Some(7), Some(19), None)
        );
    }

    #[test]
    fn usage_from_value_missing_is_none() {
        let v = serde_json::json!({"choices": []});
        assert_eq!(usage_from_value(&v), TokenCounts::default());
        // Embeddings: prompt+total but no completion.
        let e = serde_json::json!({"usage": {"prompt_tokens": 5, "total_tokens": 5}});
        assert_eq!(
            usage_from_value(&e),
            TokenCounts::new(Some(5), None, Some(5), None)
        );
    }

    #[test]
    fn usage_from_value_accepts_input_output_token_names() {
        let v = serde_json::json!({
            "usage": {"input_tokens": 12, "output_tokens": 7}
        });
        assert_eq!(
            usage_from_value(&v),
            TokenCounts::new(Some(12), Some(7), Some(19), None)
        );
    }

    #[test]
    fn usage_from_value_reads_cached_prompt_tokens() {
        let v = serde_json::json!({
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 50,
                "total_tokens": 1050,
                "prompt_tokens_details": {"cached_tokens": 900}
            }
        });
        assert_eq!(
            usage_from_value(&v),
            TokenCounts::new(Some(1000), Some(50), Some(1050), Some(900))
        );
    }

    #[test]
    fn cached_count_clamps_to_prompt() {
        let healthy = TokenCounts::new(Some(1000), None, None, Some(900));
        assert_eq!(healthy.cached_clamped(), 900);
        // More "cached" than prompt: a malformed usage object.
        let malformed = TokenCounts::new(Some(10), None, None, Some(900));
        assert_eq!(malformed.cached_clamped(), 10);
        // No prompt count at all: nothing to split.
        let no_prompt = TokenCounts::new(None, None, None, Some(900));
        assert_eq!(no_prompt.cached_clamped(), 0);
    }

    #[test]
    fn token_cost_splits_prompt_at_the_cache() {
        // Per the MiniMax-on-OpenRouter shape: $0.30/M in, $0.06/M cached, $1.20/M out.
        let price = crate::server::db::model_defaults::ModelPrice {
            input_price: Some(0.30),
            output_price: Some(1.20),
            cache_read_price: Some(0.06),
            pricing_unit: crate::server::db::model_defaults::PricingUnit::Tokens,
        };
        // 1M prompt with 900k cached, 100k completion.
        let cost = compute_cost(
            Some(&price),
            Some(1_000_000),
            Some(100_000),
            Some(900_000),
            None,
            None,
        );
        // 100k × 0.30/M + 900k × 0.06/M + 100k × 1.20/M = 0.03 + 0.054 + 0.12.
        assert!((cost - 0.204).abs() < 1e-9);
    }

    #[test]
    fn token_cost_prices_cached_at_input_rate_without_cache_price() {
        let price = crate::server::db::model_defaults::ModelPrice {
            input_price: Some(0.30),
            output_price: Some(1.20),
            cache_read_price: None,
            pricing_unit: crate::server::db::model_defaults::PricingUnit::Tokens,
        };
        let cost = compute_cost(
            Some(&price),
            Some(1_000_000),
            Some(100_000),
            Some(900_000),
            None,
            None,
        );
        // 1M × 0.30/M + 100k × 1.20/M — today's full-rate behaviour.
        assert!((cost - 0.42).abs() < 1e-9);
    }

    #[test]
    fn non_token_pricing_falls_back_to_token_counts_when_units_are_missing() {
        let price = crate::server::db::model_defaults::ModelPrice {
            input_price: Some(3.0),
            output_price: Some(15.0),
            cache_read_price: None,
            pricing_unit: crate::server::db::model_defaults::PricingUnit::Seconds,
        };
        let cost = compute_cost(Some(&price), Some(100), Some(100), None, None, None);
        assert!((cost - 0.0018).abs() < 1e-9);
    }

    #[test]
    fn units_from_value_reads_provider_duration_fields() {
        let v = serde_json::json!({"usage": {"input_seconds": 12.5}});
        assert_eq!(
            units_from_value(&v),
            UnitUsage {
                input: Some(12.5),
                output: None,
            }
        );
    }

    #[test]
    fn period_bounds_today_is_local_midnight() {
        // 2026-06-20T08:00:00Z is 2026-06-20T10:00 in Berlin (UTC+2 in June),
        // so "today" starts at 2026-06-19T22:00:00Z (Berlin midnight).
        let now: Timestamp = "2026-06-20T08:00:00Z".parse().unwrap();
        let b = period_bounds(Period::Today, "Europe/Berlin", now);
        assert_eq!(fmt_ts(b.start), "2026-06-19T22:00:00Z");
        assert_eq!(fmt_ts(b.end), "2026-06-20T22:00:00Z");
    }

    #[test]
    fn period_bounds_last_month_spans_previous_calendar_month() {
        let now: Timestamp = "2026-06-20T12:00:00Z".parse().unwrap();
        let b = period_bounds(Period::LastMonth, "UTC", now);
        assert_eq!(fmt_ts(b.start), "2026-05-01T00:00:00Z");
        assert_eq!(fmt_ts(b.end), "2026-06-01T00:00:00Z");
    }

    #[test]
    fn period_bounds_this_week_starts_monday() {
        // 2026-06-20 is a Saturday → week started Monday 2026-06-15.
        let now: Timestamp = "2026-06-20T12:00:00Z".parse().unwrap();
        let b = period_bounds(Period::ThisWeek, "UTC", now);
        assert_eq!(fmt_ts(b.start), "2026-06-15T00:00:00Z");
        assert_eq!(fmt_ts(b.end), "2026-06-22T00:00:00Z");
    }

    #[tokio::test]
    async fn insert_then_aggregate_round_trips() {
        let pool = pool().await;
        let now: Timestamp = "2026-06-20T12:00:00Z".parse().unwrap();
        let batch = vec![
            rec("alice", "gpu-01", UsageSource::V1Api, 100, now),
            rec("alice", "gpu-01", UsageSource::Chat, 50, now),
            rec("bob", "gpu-02", UsageSource::V1Api, 30, now),
        ];
        insert_batch(&pool, &batch).await.unwrap();

        let bounds = period_bounds(Period::Today, "UTC", now);
        let agg = aggregate(&pool, bounds, &Filter::default(), 90, now, true)
            .await
            .unwrap();
        assert_eq!(agg.summary.requests, 3);
        assert_eq!(agg.summary.total_tokens, 180);
        assert_eq!(agg.summary.unique_users, 2);

        // alice leads by request volume.
        assert_eq!(agg.by_user[0].key, "alice");
        assert_eq!(agg.by_user[0].requests, 2);
        assert_eq!(agg.by_user[0].label, "alice@x");

        // Backend split.
        let gpu01 = agg.by_backend.iter().find(|g| g.key == "gpu-01").unwrap();
        assert_eq!(gpu01.requests, 2);
        assert_eq!(gpu01.total_tokens, 150);
    }

    #[tokio::test]
    async fn cost_is_computed_from_model_prices_at_settle() {
        use crate::server::db::model_defaults;
        let pool = pool().await;
        let now: Timestamp = "2026-06-20T12:00:00Z".parse().unwrap();
        // $3 / 1M prompt tokens, $15 / 1M completion tokens.
        model_defaults::set_pricing(&pool, "qwen", Some(3.0), Some(15.0), None)
            .await
            .unwrap();
        // `rec` splits `total` evenly across prompt/completion, so total=200 →
        // 100 prompt + 100 completion → 100/1e6*3 + 100/1e6*15 = 0.0018.
        insert_batch(
            &pool,
            &[rec("alice", "gpu-01", UsageSource::V1Api, 200, now)],
        )
        .await
        .unwrap();

        let bounds = period_bounds(Period::Today, "UTC", now);
        let agg = aggregate(&pool, bounds, &Filter::default(), 90, now, true)
            .await
            .unwrap();
        assert!((agg.summary.total_cost - 0.0018).abs() < 1e-9);
        assert!((agg.by_model[0].cost - 0.0018).abs() < 1e-9);

        // The per-row cost is stored immutably, so re-pricing doesn't move it.
        model_defaults::set_pricing(&pool, "qwen", Some(999.0), Some(999.0), None)
            .await
            .unwrap();
        let stored: f64 = sqlx::query_scalar("SELECT SUM(cost) FROM usage_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!((stored - 0.0018).abs() < 1e-9);
    }

    #[tokio::test]
    async fn openrouter_rates_fill_blank_prices_for_its_backend_only() {
        use crate::server::db::model_defaults;
        let pool = pool().await;
        sqlx::query(
            "INSERT INTO backends (id, name, base_url, provider, created_at, updated_at)
                     VALUES (1, 'or', 'https://openrouter.ai/api/v1', 'openrouter', '', '')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO openrouter_model_policies
                     (backend_id, model_id, cheapest_prompt_price, cheapest_completion_price,
                      observed_price_unit, cheapest_cache_read_price, observed_at, created_at, updated_at)
                     VALUES (1, 'qwen', 3, 10, 'tokens', 1, '2026-06-20T12:00:00Z', '', '')")
            .execute(&pool)
            .await
            .unwrap();

        for statement in [
            "INSERT INTO pools (id, name, kind, created_at, updated_at) VALUES (1, 'chat', 'chat', '', '')",
            "INSERT INTO pool_backends (pool_id, backend_id) VALUES (1, 1)",
            "INSERT INTO pool_models (pool_id, model_id) VALUES (1, 'qwen')",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }

        let prices = model_defaults::load_prices(&pool, Some("qwen"))
            .await
            .unwrap();
        assert!(
            prices.charges("qwen"),
            "an automatic rate must activate the cost limit"
        );

        let now: Timestamp = "2026-06-20T12:00:00Z".parse().unwrap();
        let cloud = rec("alice", "or", UsageSource::V1Api, 2_000_000, now);
        let local = rec("alice", "local", UsageSource::V1Api, 2_000_000, now);
        let cloud = UsageRecord {
            cached_tokens: Some(500_000),
            ..cloud
        };
        insert_batch(&pool, &[cloud.clone(), local]).await.unwrap();
        super::super::app_settings::set(&pool, "settings.usage.currency", "EUR")
            .await
            .unwrap();
        insert_batch(&pool, std::slice::from_ref(&cloud))
            .await
            .unwrap();
        super::super::app_settings::delete(&pool, "settings.usage.currency")
            .await
            .unwrap();
        sqlx::query("UPDATE openrouter_model_policies SET cheapest_prompt_price = 6")
            .execute(&pool)
            .await
            .unwrap();
        model_defaults::set_pricing(&pool, "qwen", None, Some(0.0), Some(0.0))
            .await
            .unwrap();
        insert_batch(&pool, std::slice::from_ref(&cloud))
            .await
            .unwrap();
        model_defaults::set_pricing(&pool, "qwen", Some(0.0), Some(0.0), Some(0.0))
            .await
            .unwrap();
        insert_batch(&pool, &[cloud]).await.unwrap();
        let prices = model_defaults::load_prices(&pool, Some("qwen"))
            .await
            .unwrap();
        assert!(
            !prices.charges("qwen"),
            "the zero override must also bypass the cost limit"
        );
        let costs: Vec<f64> = sqlx::query_scalar("SELECT cost FROM usage_events ORDER BY rowid")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(costs, [12.0, 0.0, 0.0, 3.0, 0.0]);
    }

    #[tokio::test]
    async fn unpriced_model_settles_to_zero_cost() {
        let pool = pool().await;
        let now: Timestamp = "2026-06-20T12:00:00Z".parse().unwrap();
        // No price set for "qwen" → self-hosted-style 0 cost.
        insert_batch(
            &pool,
            &[rec("alice", "gpu-01", UsageSource::V1Api, 500, now)],
        )
        .await
        .unwrap();
        let bounds = period_bounds(Period::Today, "UTC", now);
        let agg = aggregate(&pool, bounds, &Filter::default(), 90, now, true)
            .await
            .unwrap();
        assert_eq!(agg.summary.total_cost, 0.0);
    }

    #[tokio::test]
    async fn non_token_units_are_priced_and_roll_up() {
        use crate::server::db::model_defaults::{self, PricingUnit};
        let pool = pool().await;
        let now: Timestamp = "2026-06-20T12:00:00Z".parse().unwrap();
        model_defaults::set_pricing_with_unit(
            &pool,
            "tts",
            Some(0.01),
            None,
            None,
            PricingUnit::Characters,
        )
        .await
        .unwrap();
        insert_batch(
            &pool,
            &[UsageRecord {
                created_at: now,
                user_id: "alice".into(),
                user_email: None,
                token_id: None,
                token_name: None,
                source: UsageSource::Chat,
                kind: UsageKind::Speech,
                backend: "tts".into(),
                model: "tts".into(),
                status: 200,
                duration_ms: 10,
                prompt_tokens: None,
                completion_tokens: None,
                total_tokens: None,
                cached_tokens: None,
                input_units: Some(25.0),
                output_units: None,
                enforce_limits: true,
                principal_kind: crate::server::principal::PrincipalKind::User,
                agent_id: None,
                chain: None,
                stop_reason: None,
            }],
        )
        .await
        .unwrap();
        let bounds = period_bounds(Period::Today, "UTC", now);
        let agg = aggregate(&pool, bounds, &Filter::default(), 90, now, true)
            .await
            .unwrap();
        assert!((agg.summary.total_cost - 0.25).abs() < 1e-9);
    }

    #[tokio::test]
    async fn legacy_token_unit_does_not_overcharge_non_token_usage() {
        use crate::server::db::model_defaults::{self, PricingUnit};
        let pool = pool().await;
        let now: Timestamp = "2026-06-20T12:00:00Z".parse().unwrap();
        model_defaults::set_pricing_with_unit(
            &pool,
            "legacy-image",
            None,
            Some(2.0),
            None,
            PricingUnit::Tokens,
        )
        .await
        .unwrap();
        insert_batch(
            &pool,
            &[UsageRecord {
                created_at: now,
                user_id: "alice".into(),
                user_email: None,
                token_id: None,
                token_name: None,
                source: UsageSource::V1Api,
                kind: UsageKind::Image,
                backend: "image".into(),
                model: "legacy-image".into(),
                status: 200,
                duration_ms: 1,
                prompt_tokens: None,
                completion_tokens: None,
                total_tokens: None,
                cached_tokens: None,
                input_units: None,
                output_units: Some(1.0),
                enforce_limits: true,
                principal_kind: crate::server::principal::PrincipalKind::User,
                agent_id: None,
                chain: None,
                stop_reason: None,
            }],
        )
        .await
        .unwrap();
        let agg = aggregate(
            &pool,
            period_bounds(Period::Today, "UTC", now),
            &Filter::default(),
            90,
            now,
            true,
        )
        .await
        .unwrap();
        assert_eq!(agg.summary.total_cost, 0.0);
    }

    #[tokio::test]
    async fn rollup_accumulates_in_place() {
        let pool = pool().await;
        let now: Timestamp = "2026-06-20T12:00:00Z".parse().unwrap();
        // Five events, identical dimensions → one rollup row, req_count 5.
        let batch: Vec<_> = (0..5)
            .map(|_| rec("alice", "gpu-01", UsageSource::V1Api, 10, now))
            .collect();
        insert_batch(&pool, &batch).await.unwrap();

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_daily")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1, "same dimensions collapse to one rollup row");
        let req: i64 = sqlx::query_scalar("SELECT req_count FROM usage_daily")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(req, 5);
        let tot: i64 = sqlx::query_scalar("SELECT total_tokens FROM usage_daily")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(tot, 50);
    }

    #[tokio::test]
    async fn filter_narrows_by_source_and_backend() {
        let pool = pool().await;
        let now: Timestamp = "2026-06-20T12:00:00Z".parse().unwrap();
        insert_batch(
            &pool,
            &[
                rec("alice", "gpu-01", UsageSource::V1Api, 10, now),
                rec("alice", "gpu-02", UsageSource::Chat, 10, now),
            ],
        )
        .await
        .unwrap();
        let bounds = period_bounds(Period::Today, "UTC", now);
        let f = Filter {
            source: Some("chat".into()),
            ..Default::default()
        };
        let agg = aggregate(&pool, bounds, &f, 90, now, true).await.unwrap();
        assert_eq!(agg.summary.requests, 1);
        assert_eq!(agg.by_backend.len(), 1);
        assert_eq!(agg.by_backend[0].key, "gpu-02");
    }

    #[tokio::test]
    async fn recent_buckets_place_events_in_the_right_slot() {
        let pool = pool().await;
        let now: Timestamp = "2026-06-20T12:00:00Z".parse().unwrap();
        // One event ~2 min ago (newest bucket), one ~12 min ago (3rd-from-end
        // with 5-min buckets), one ~40 min ago, one ~90 min ago (out of a
        // 60-min window → dropped).
        let mins_ago = |m: i64| now.checked_sub(SignedDuration::from_mins(m)).unwrap();
        insert_batch(
            &pool,
            &[
                rec("alice", "gpu-01", UsageSource::V1Api, 1, mins_ago(2)),
                rec("alice", "gpu-01", UsageSource::Chat, 1, mins_ago(12)),
                rec("alice", "gpu-01", UsageSource::V1Api, 1, mins_ago(40)),
                rec("alice", "gpu-01", UsageSource::V1Api, 1, mins_ago(90)),
            ],
        )
        .await
        .unwrap();

        // 5-min buckets × 12 = last hour.
        let map = recent_buckets_by_backend(&pool, now, 5, 12).await.unwrap();
        let v = map.get("gpu-01").expect("backend present");
        assert_eq!(v.len(), 12);
        let total: i64 = v.iter().sum();
        assert_eq!(total, 3, "the 90-min-old event is outside the window");
        // Newest bucket (last slot) holds the 2-min-old event.
        assert_eq!(v[11], 1);
        // The 90-min event never lands in any slot.
        assert_eq!(v[0], 0);
    }

    #[tokio::test]
    async fn prune_drops_old_raw_rows_keeps_rollups() {
        let pool = pool().await;
        let now: Timestamp = "2026-06-20T12:00:00Z".parse().unwrap();
        let old: Timestamp = "2026-01-01T12:00:00Z".parse().unwrap();
        insert_batch(
            &pool,
            &[
                rec("alice", "gpu-01", UsageSource::V1Api, 10, old),
                rec("alice", "gpu-01", UsageSource::V1Api, 10, now),
            ],
        )
        .await
        .unwrap();
        let cutoff: Timestamp = "2026-06-01T00:00:00Z".parse().unwrap();
        let removed = prune(&pool, cutoff).await.unwrap();
        assert_eq!(removed, 1);
        let raw: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(raw, 1);
        // Rollups untouched (both days still present).
        let days: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_daily")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(days, 2);
    }
}
