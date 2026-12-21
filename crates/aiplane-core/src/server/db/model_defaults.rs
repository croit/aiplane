// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Per-model sampling defaults — the rows behind `/admin/models`.
//!
//! Each row stores the raw TOML string the admin typed in the UI;
//! we round-trip it verbatim on edit so re-rendering doesn't
//! silently re-format the operator's input. Parsing happens at
//! request-merge time, with a save-time syntactic validation that
//! rejects obviously-broken submissions.
//!
//! Schema lives in `migrations/0006_model_defaults.sql`.

use std::collections::HashMap;

use jiff::Timestamp;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use super::{DbError, Pool};

/// One stored row, surface-exposed to the admin UI.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelDefaults {
    pub model_name: String,
    /// Raw TOML — what the admin typed. Round-tripped verbatim on
    /// re-render. May be empty (operator cleared the textarea +
    /// hit save — equivalent to deleting the row, but tolerated).
    pub defaults_toml: String,
    /// The operator's one-line description of the model, shown under its name
    /// in the chat picker. Empty means the picker shows none.
    pub description: String,
    /// How this model expresses its reasoning budget on the wire
    /// (`qwen` | `openai` | `glm` | `anthropic` | `none`). `None` =
    /// auto-detect from the model name at request time. Drives
    /// [`crate::server::reasoning::apply_effort`].
    pub reasoning_style: Option<String>,
    /// Per-level token budgets for token-budget styles (Qwen, Anthropic).
    /// `None` = use the built-in default for that level. Stored as SQLite
    /// INTEGER; see migrations 0030 and 0079.
    pub thinking_budget_low: Option<i64>,
    pub thinking_budget_medium: Option<i64>,
    pub thinking_budget_high: Option<i64>,
    pub thinking_budget_xhigh: Option<i64>,
    /// Per-level `reasoning_effort` values for effort-level styles (OpenAI,
    /// GLM, Ollama). `None` = use the built-in default for that level.
    pub reasoning_effort_low: Option<String>,
    pub reasoning_effort_medium: Option<String>,
    pub reasoning_effort_high: Option<String>,
    pub reasoning_effort_xhigh: Option<String>,
    /// The model's context window in tokens. Drives the auto-compaction
    /// trigger threshold (a fraction of this window). `None` = fall back
    /// to the global `[chat.compaction] default_context_window`. See
    /// migration 0032.
    pub context_window: Option<i64>,
    /// Input price in the deployment currency. The unit is `pricing_unit`:
    /// tokens are priced per 1,000,000; images, characters, and seconds are
    /// priced per one unit. `None` means unpriced.
    pub input_price: Option<f64>,
    /// Output price using the same `pricing_unit` as `input_price`.
    pub output_price: Option<f64>,
    /// Price of prompt-cache reads, in the same unit as `input_price` (per
    /// 1M tokens for chat models). `None` = cached tokens price at the input
    /// rate.
    pub cache_read_price: Option<f64>,
    pub pricing_unit: PricingUnit,
    /// What this model can/cannot do (vision, tools, …). Tri-state per field:
    /// `None` = unknown, `Some(true)` = supported, `Some(false)` = confirmed
    /// unsupported. See [`ModelCapabilities`].
    pub capabilities: ModelCapabilities,
    pub updated_at: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PricingUnit {
    #[default]
    Tokens,
    Images,
    Characters,
    Seconds,
}

impl PricingUnit {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tokens => "tokens",
            Self::Images => "images",
            Self::Characters => "characters",
            Self::Seconds => "seconds",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "images" => Self::Images,
            "characters" => Self::Characters,
            "seconds" => Self::Seconds,
            _ => Self::Tokens,
        }
    }
}

/// Per-model capability flags and fallback references.
///
/// Each flag is tri-state: `None` = unknown (try and learn from upstream
/// errors), `Some(true)` = confirmed supported, `Some(false)` = confirmed
/// unsupported (either learned via [`mark_unsupported`] or set by an admin).
///
/// `fallback_vision` holds the model id to use for transparent
/// describe-and-inject when the primary model lacks vision. `None` = no
/// fallback configured (the image is sent as-is).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelCapabilities {
    pub vision: Option<bool>,
    pub audio_input: Option<bool>,
    pub pdf_input: Option<bool>,
    pub tools: Option<bool>,
    pub parallel_tools: Option<bool>,
    pub structured_output: Option<bool>,
    pub fallback_vision: Option<String>,
}

fn map_row(row: &SqliteRow) -> Result<ModelDefaults, DbError> {
    let model_name: String = row.try_get("model_name")?;
    let defaults_toml: String = row.try_get("defaults_toml")?;
    let description: String = row.try_get("description")?;
    let reasoning_style: Option<String> = row.try_get("reasoning_style")?;
    let thinking_budget_low: Option<i64> = row.try_get("thinking_budget_low")?;
    let thinking_budget_medium: Option<i64> = row.try_get("thinking_budget_medium")?;
    let thinking_budget_high: Option<i64> = row.try_get("thinking_budget_high")?;
    let thinking_budget_xhigh: Option<i64> = row.try_get("thinking_budget_xhigh")?;
    let reasoning_effort_low: Option<String> = row.try_get("reasoning_effort_low")?;
    let reasoning_effort_medium: Option<String> = row.try_get("reasoning_effort_medium")?;
    let reasoning_effort_high: Option<String> = row.try_get("reasoning_effort_high")?;
    let reasoning_effort_xhigh: Option<String> = row.try_get("reasoning_effort_xhigh")?;
    let context_window: Option<i64> = row.try_get("context_window")?;
    let input_price: Option<f64> = row.try_get("input_price")?;
    let output_price: Option<f64> = row.try_get("output_price")?;
    let cache_read_price: Option<f64> = row.try_get("cache_read_price")?;
    let pricing_unit: String = row.try_get("pricing_unit")?;
    let capabilities = map_capabilities(row)?;
    let updated_at_s: String = row.try_get("updated_at")?;
    let updated_at: Timestamp = updated_at_s
        .parse()
        .map_err(|e: jiff::Error| DbError::Decode {
            column: "updated_at",
            source: e.into(),
        })?;
    Ok(ModelDefaults {
        model_name,
        defaults_toml,
        description,
        reasoning_style,
        thinking_budget_low,
        thinking_budget_medium,
        thinking_budget_high,
        thinking_budget_xhigh,
        reasoning_effort_low,
        reasoning_effort_medium,
        reasoning_effort_high,
        reasoning_effort_xhigh,
        context_window,
        input_price,
        output_price,
        cache_read_price,
        pricing_unit: PricingUnit::parse(&pricing_unit),
        capabilities,
        updated_at,
    })
}

fn map_capabilities(row: &SqliteRow) -> Result<ModelCapabilities, DbError> {
    fn nb(row: &SqliteRow, col: &str) -> Result<Option<bool>, DbError> {
        let v: Option<i64> = row.try_get(col)?;
        Ok(v.map(|x| x != 0))
    }
    Ok(ModelCapabilities {
        vision: nb(row, "cap_vision")?,
        audio_input: nb(row, "cap_audio_input")?,
        pdf_input: nb(row, "cap_pdf_input")?,
        tools: nb(row, "cap_tools")?,
        parallel_tools: nb(row, "cap_parallel_tools")?,
        structured_output: nb(row, "cap_structured_output")?,
        fallback_vision: row.try_get("fallback_vision")?,
    })
}

/// Look up one row. `None` means "no defaults set" — callers fall
/// through to forwarding the client body verbatim.
pub async fn get(pool: &Pool, model_name: &str) -> Result<Option<ModelDefaults>, DbError> {
    let row = sqlx::query(
        r#"SELECT model_name, defaults_toml, description, reasoning_style,
                  thinking_budget_low, thinking_budget_medium,
                  thinking_budget_high, thinking_budget_xhigh,
                  reasoning_effort_low, reasoning_effort_medium,
                  reasoning_effort_high, reasoning_effort_xhigh,
                   context_window, input_price, output_price, cache_read_price, pricing_unit,
                  cap_vision, cap_audio_input, cap_pdf_input,
                  cap_tools, cap_parallel_tools, cap_structured_output,
                  fallback_vision,
                  updated_at
           FROM model_defaults
           WHERE model_name = ?"#,
    )
    .bind(model_name)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(map_row).transpose()
}

/// Set (or clear, with `None`) the reasoning style for a model without
/// touching its sampling defaults. Inserts a row with empty defaults if none
/// exists yet, so an admin can configure reasoning before any sampling
/// defaults; on conflict only `reasoning_style` is updated, preserving any
/// stored TOML.
pub async fn set_reasoning_style(
    pool: &Pool,
    model_name: &str,
    reasoning_style: Option<&str>,
) -> Result<(), DbError> {
    let now = Timestamp::now().to_string();
    sqlx::query(
        r#"INSERT INTO model_defaults (model_name, defaults_toml, reasoning_style, updated_at)
           VALUES (?, '', ?, ?)
           ON CONFLICT(model_name) DO UPDATE SET
             reasoning_style = excluded.reasoning_style,
             updated_at      = excluded.updated_at"#,
    )
    .bind(model_name)
    .bind(reasoning_style)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Set (or clear, with `None`) the token prices for a model without touching
/// its sampling defaults, reasoning config, or context window.
/// Inserts a row with empty defaults if none exists yet; on conflict only the
/// two price columns are updated, so it composes with the other setters in any
/// order. `None` clears a price (the model becomes unpriced → 0 cost).
pub async fn set_pricing(
    pool: &Pool,
    model_name: &str,
    input_price: Option<f64>,
    output_price: Option<f64>,
    cache_read_price: Option<f64>,
) -> Result<(), DbError> {
    let now = Timestamp::now().to_string();
    sqlx::query(
        r#"INSERT INTO model_defaults
              (model_name, defaults_toml, input_price, output_price, cache_read_price, updated_at)
           VALUES (?, '', ?, ?, ?, ?)
           ON CONFLICT(model_name) DO UPDATE SET
               input_price      = excluded.input_price,
               output_price     = excluded.output_price,
               cache_read_price = excluded.cache_read_price,
               updated_at       = excluded.updated_at"#,
    )
    .bind(model_name)
    .bind(input_price)
    .bind(output_price)
    .bind(cache_read_price)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Set prices and the billable unit for a model. Token prices are per million
/// tokens; non-token prices are per image, character, or second.
pub async fn set_pricing_with_unit(
    pool: &Pool,
    model_name: &str,
    input_price: Option<f64>,
    output_price: Option<f64>,
    cache_read_price: Option<f64>,
    pricing_unit: PricingUnit,
) -> Result<(), DbError> {
    let now = Timestamp::now().to_string();
    sqlx::query(
        r#"INSERT INTO model_defaults
              (model_name, defaults_toml, input_price, output_price, cache_read_price, pricing_unit, updated_at)
           VALUES (?, '', ?, ?, ?, ?, ?)
           ON CONFLICT(model_name) DO UPDATE SET
               input_price      = excluded.input_price,
               output_price     = excluded.output_price,
               cache_read_price = excluded.cache_read_price,
               pricing_unit     = excluded.pricing_unit,
               updated_at       = excluded.updated_at"#,
    )
    .bind(model_name)
    .bind(input_price)
    .bind(output_price)
    .bind(cache_read_price)
    .bind(pricing_unit.as_str())
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Set all capability flags + fallback references for a model. Admin-UI path.
/// Inserts a row with empty defaults if none exists yet; on conflict only the
/// capability columns are updated, composing with the other setters.
pub async fn set_capabilities(
    pool: &Pool,
    model_name: &str,
    caps: &ModelCapabilities,
) -> Result<(), DbError> {
    let now = Timestamp::now().to_string();
    sqlx::query(
        r#"INSERT INTO model_defaults
              (model_name, defaults_toml,
               cap_vision, cap_audio_input, cap_pdf_input,
               cap_tools, cap_parallel_tools, cap_structured_output,
               fallback_vision,
               cap_updated_at, updated_at)
           VALUES (?, '', ?, ?, ?, ?, ?, ?, ?, ?, ?)
           ON CONFLICT(model_name) DO UPDATE SET
               cap_vision            = excluded.cap_vision,
               cap_audio_input       = excluded.cap_audio_input,
               cap_pdf_input         = excluded.cap_pdf_input,
               cap_tools             = excluded.cap_tools,
               cap_parallel_tools    = excluded.cap_parallel_tools,
               cap_structured_output = excluded.cap_structured_output,
               fallback_vision       = excluded.fallback_vision,
               cap_updated_at        = excluded.cap_updated_at,
               updated_at            = excluded.updated_at"#,
    )
    .bind(model_name)
    .bind(caps.vision.map(|b| b as i64))
    .bind(caps.audio_input.map(|b| b as i64))
    .bind(caps.pdf_input.map(|b| b as i64))
    .bind(caps.tools.map(|b| b as i64))
    .bind(caps.parallel_tools.map(|b| b as i64))
    .bind(caps.structured_output.map(|b| b as i64))
    .bind(&caps.fallback_vision)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Mark a single capability as unsupported. Used by auto-learning when the
/// gateway observes a rejection error from the upstream (e.g. a vision 400).
/// Only writes the one column — other capabilities and admin-set values are
/// preserved. Does NOT overwrite an existing `Some(true)` set by an admin.
pub async fn mark_unsupported(
    pool: &Pool,
    model_name: &str,
    field: CapabilityField,
) -> Result<(), DbError> {
    let col = field.column();
    let now = Timestamp::now().to_string();
    let sql = format!(
        r#"INSERT INTO model_defaults (model_name, defaults_toml, {col}, cap_updated_at, updated_at)
           VALUES (?, '', 0, ?, ?)
           ON CONFLICT(model_name) DO UPDATE SET
               {col} = CASE WHEN {col} = 1 THEN 1 ELSE 0 END,
               cap_updated_at = excluded.cap_updated_at,
               updated_at     = excluded.updated_at"#,
    );
    sqlx::query(sqlx::AssertSqlSafe(&*sql))
        .bind(model_name)
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await?;
    Ok(())
}

/// Which capability column to mark in [`mark_unsupported`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityField {
    Vision,
    AudioInput,
    PdfInput,
    Tools,
    ParallelTools,
    StructuredOutput,
}

impl CapabilityField {
    pub fn column(self) -> &'static str {
        match self {
            Self::Vision => "cap_vision",
            Self::AudioInput => "cap_audio_input",
            Self::PdfInput => "cap_pdf_input",
            Self::Tools => "cap_tools",
            Self::ParallelTools => "cap_parallel_tools",
            Self::StructuredOutput => "cap_structured_output",
        }
    }
}

/// The eight per-level override columns, grouped so the setter signature
/// stays small. `None` in any field clears that level (falls back to the
/// built-in default). Budgets are token counts; efforts are `reasoning_effort`
/// levels.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReasoningOverrideCols {
    pub budget_low: Option<i64>,
    pub budget_medium: Option<i64>,
    pub budget_high: Option<i64>,
    pub budget_xhigh: Option<i64>,
    pub effort_low: Option<String>,
    pub effort_medium: Option<String>,
    pub effort_high: Option<String>,
    pub effort_xhigh: Option<String>,
}

/// Set the per-effort reasoning overrides for a model without touching its
/// sampling defaults or reasoning style. Inserts a row with empty defaults if
/// none exists yet; on conflict only the eight override columns are updated, so
/// it composes with [`upsert`] and [`set_reasoning_style`] in either order.
pub async fn set_reasoning_overrides(
    pool: &Pool,
    model_name: &str,
    cols: &ReasoningOverrideCols,
) -> Result<(), DbError> {
    let now = Timestamp::now().to_string();
    sqlx::query(
        r#"INSERT INTO model_defaults
             (model_name, defaults_toml,
              thinking_budget_low, thinking_budget_medium,
              thinking_budget_high, thinking_budget_xhigh,
              reasoning_effort_low, reasoning_effort_medium,
              reasoning_effort_high, reasoning_effort_xhigh,
              updated_at)
           VALUES (?, '', ?, ?, ?, ?, ?, ?, ?, ?, ?)
           ON CONFLICT(model_name) DO UPDATE SET
             thinking_budget_low = excluded.thinking_budget_low,
             thinking_budget_medium = excluded.thinking_budget_medium,
             thinking_budget_high = excluded.thinking_budget_high,
             thinking_budget_xhigh = excluded.thinking_budget_xhigh,
             reasoning_effort_low = excluded.reasoning_effort_low,
             reasoning_effort_medium = excluded.reasoning_effort_medium,
             reasoning_effort_high = excluded.reasoning_effort_high,
             reasoning_effort_xhigh = excluded.reasoning_effort_xhigh,
             updated_at = excluded.updated_at"#,
    )
    .bind(model_name)
    .bind(cols.budget_low)
    .bind(cols.budget_medium)
    .bind(cols.budget_high)
    .bind(cols.budget_xhigh)
    .bind(cols.effort_low.as_deref())
    .bind(cols.effort_medium.as_deref())
    .bind(cols.effort_high.as_deref())
    .bind(cols.effort_xhigh.as_deref())
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Insert or replace the row for `model_name`. The caller is
/// responsible for syntactic validation of `defaults_toml` — this
/// function only enforces the DB-level constraints (NOT NULL,
/// PRIMARY KEY).
pub async fn upsert(pool: &Pool, model_name: &str, defaults_toml: &str) -> Result<(), DbError> {
    let now = Timestamp::now().to_string();
    sqlx::query(
        r#"INSERT INTO model_defaults (model_name, defaults_toml, updated_at)
           VALUES (?, ?, ?)
           ON CONFLICT(model_name) DO UPDATE SET
             defaults_toml = excluded.defaults_toml,
             updated_at    = excluded.updated_at"#,
    )
    .bind(model_name)
    .bind(defaults_toml)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Every admin-editable field of a model_defaults row, for the consolidated
/// `/admin/models/save` endpoint. Unlike the per-facet setters (which touch
/// disjoint columns so they compose), [`set_all`] writes the whole row in one
/// statement, so a value left `None`/empty here clears that column.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AllFields {
    pub defaults_toml: String,
    pub description: String,
    pub reasoning_style: Option<String>,
    pub overrides: ReasoningOverrideCols,
    pub context_window: Option<i64>,
    pub input_price: Option<f64>,
    pub output_price: Option<f64>,
    pub cache_read_price: Option<f64>,
    pub pricing_unit: PricingUnit,
    pub capabilities: ModelCapabilities,
}

/// Insert or replace every admin-editable column of a model's row in one
/// `INSERT … ON CONFLICT DO UPDATE`, so the consolidated save is atomic (no
/// window where some facets are saved and others aren't). The caller is
/// responsible for validating `defaults_toml`, budgets, efforts, prices, and
/// context window before calling. A `None`/empty field clears that column.
pub async fn set_all(pool: &Pool, model_name: &str, f: &AllFields) -> Result<(), DbError> {
    let now = Timestamp::now().to_string();
    sqlx::query(
        r#"INSERT INTO model_defaults
              (model_name, defaults_toml, description, reasoning_style,
               thinking_budget_low, thinking_budget_medium,
               thinking_budget_high, thinking_budget_xhigh,
               reasoning_effort_low, reasoning_effort_medium,
               reasoning_effort_high, reasoning_effort_xhigh,
               context_window, input_price, output_price, cache_read_price, pricing_unit,
               cap_vision, cap_audio_input, cap_pdf_input,
               cap_tools, cap_parallel_tools, cap_structured_output,
               fallback_vision,
               cap_updated_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
           ON CONFLICT(model_name) DO UPDATE SET
               defaults_toml             = excluded.defaults_toml,
               description               = excluded.description,
               reasoning_style           = excluded.reasoning_style,
               thinking_budget_low = excluded.thinking_budget_low,
               thinking_budget_medium = excluded.thinking_budget_medium,
               thinking_budget_high = excluded.thinking_budget_high,
               thinking_budget_xhigh = excluded.thinking_budget_xhigh,
               reasoning_effort_low = excluded.reasoning_effort_low,
               reasoning_effort_medium = excluded.reasoning_effort_medium,
               reasoning_effort_high = excluded.reasoning_effort_high,
               reasoning_effort_xhigh = excluded.reasoning_effort_xhigh,
                context_window            = excluded.context_window,
                input_price               = excluded.input_price,
                output_price              = excluded.output_price,
                cache_read_price          = excluded.cache_read_price,
                pricing_unit              = excluded.pricing_unit,
               cap_vision                = excluded.cap_vision,
               cap_audio_input           = excluded.cap_audio_input,
               cap_pdf_input             = excluded.cap_pdf_input,
               cap_tools                 = excluded.cap_tools,
               cap_parallel_tools        = excluded.cap_parallel_tools,
               cap_structured_output     = excluded.cap_structured_output,
               fallback_vision           = excluded.fallback_vision,
               cap_updated_at            = excluded.cap_updated_at,
               updated_at                = excluded.updated_at"#,
    )
    .bind(model_name)
    .bind(&f.defaults_toml)
    .bind(&f.description)
    .bind(f.reasoning_style.as_deref())
    .bind(f.overrides.budget_low)
    .bind(f.overrides.budget_medium)
    .bind(f.overrides.budget_high)
    .bind(f.overrides.budget_xhigh)
    .bind(f.overrides.effort_low.as_deref())
    .bind(f.overrides.effort_medium.as_deref())
    .bind(f.overrides.effort_high.as_deref())
    .bind(f.overrides.effort_xhigh.as_deref())
    .bind(f.context_window)
    .bind(f.input_price)
    .bind(f.output_price)
    .bind(f.cache_read_price)
    .bind(f.pricing_unit.as_str())
    .bind(f.capabilities.vision.map(|b| b as i64))
    .bind(f.capabilities.audio_input.map(|b| b as i64))
    .bind(f.capabilities.pdf_input.map(|b| b as i64))
    .bind(f.capabilities.tools.map(|b| b as i64))
    .bind(f.capabilities.parallel_tools.map(|b| b as i64))
    .bind(f.capabilities.structured_output.map(|b| b as i64))
    .bind(&f.capabilities.fallback_vision)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// A model's per-1M-token prices. Either side may be `None` (unpriced →
/// that side contributes 0 cost).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ModelPrice {
    pub input_price: Option<f64>,
    pub output_price: Option<f64>,
    pub cache_read_price: Option<f64>,
    pub pricing_unit: PricingUnit,
}

impl ModelPrice {
    fn has_rates(self) -> bool {
        self.input_price.is_some() || self.output_price.is_some() || self.cache_read_price.is_some()
    }

    fn charges(self) -> bool {
        self.input_price.is_some_and(|price| price > 0.0)
            || self.output_price.is_some_and(|price| price > 0.0)
            || (self.pricing_unit == PricingUnit::Tokens
                && self.cache_read_price.is_some_and(|price| price > 0.0))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ModelPriceQuote {
    Unpriced,
    Single(ModelPrice),
    Varies,
}

impl ModelPriceQuote {
    pub fn price(self) -> Option<ModelPrice> {
        match self {
            Self::Single(price) => Some(price),
            Self::Unpriced | Self::Varies => None,
        }
    }
}

#[derive(Default)]
pub struct ModelPrices {
    manual: HashMap<String, ModelPrice>,
    openrouter: HashMap<String, HashMap<String, ModelPrice>>,
}

impl ModelPrices {
    /// Prices applicable to the backend that actually served an event. If an
    /// override uses a different unit, keep both rates in their original units.
    pub(super) fn for_backend(&self, model: &str, backend: &str) -> [Option<ModelPrice>; 2] {
        let automatic = self
            .openrouter
            .get(model)
            .and_then(|prices| prices.get(backend))
            .copied();
        self.with_automatic(model, automatic)
    }

    fn with_automatic(
        &self,
        model: &str,
        automatic: Option<ModelPrice>,
    ) -> [Option<ModelPrice>; 2] {
        let manual = self.manual.get(model).copied();
        let (Some(manual), Some(automatic)) = (manual, automatic) else {
            return [manual.or(automatic), None];
        };
        if manual.pricing_unit == automatic.pricing_unit {
            return [
                Some(ModelPrice {
                    input_price: manual.input_price.or(automatic.input_price),
                    output_price: manual.output_price.or(automatic.output_price),
                    cache_read_price: manual.cache_read_price.or(automatic.cache_read_price),
                    pricing_unit: manual.pricing_unit,
                }),
                None,
            ];
        }
        let remaining = ModelPrice {
            input_price: manual
                .input_price
                .is_none()
                .then_some(automatic.input_price)
                .flatten(),
            output_price: manual
                .output_price
                .is_none()
                .then_some(automatic.output_price)
                .flatten(),
            cache_read_price: manual
                .cache_read_price
                .is_none()
                .then_some(automatic.cache_read_price)
                .flatten(),
            pricing_unit: automatic.pricing_unit,
        };
        [Some(manual), remaining.has_rates().then_some(remaining)]
    }

    /// The catalog can show one effective price when its serving backends
    /// agree and the rates share a unit.
    pub fn quote<'a>(
        &self,
        model: &str,
        backends: impl IntoIterator<Item = &'a str>,
    ) -> ModelPriceQuote {
        let mut rates = backends
            .into_iter()
            .map(|backend| self.for_backend(model, backend));
        let first = rates
            .next()
            .unwrap_or([self.manual.get(model).copied(), None]);
        if first[1].is_some() || rates.any(|price| price != first) {
            return ModelPriceQuote::Varies;
        }
        first[0].map_or(ModelPriceQuote::Unpriced, ModelPriceQuote::Single)
    }

    /// Show the observed rate as an editor placeholder when the OpenRouter
    /// backends serving the model publish the same rates.
    pub fn openrouter_price<'a>(
        &self,
        model: &str,
        backends: impl IntoIterator<Item = &'a str>,
    ) -> Option<ModelPrice> {
        let prices = self.openrouter.get(model)?;
        let mut rates = backends
            .into_iter()
            .filter_map(|backend| prices.get(backend));
        let first = rates.next()?;
        rates.all(|rate| rate == first).then_some(*first)
    }

    pub fn has_price(&self, model: &str) -> bool {
        self.manual.contains_key(model) || self.openrouter.contains_key(model)
    }

    /// Limits are checked before the backend is acquired, so any potentially
    /// charged serving backend is enough to keep the cost limit in force.
    pub fn charges(&self, model: &str) -> bool {
        self.manual.get(model).is_some_and(|price| price.charges())
            || self.openrouter.get(model).is_some_and(|backends| {
                backends.keys().any(|backend| {
                    self.for_backend(model, backend)
                        .into_iter()
                        .flatten()
                        .any(ModelPrice::charges)
                })
            })
    }
}

/// Read manual prices and eligible OpenRouter observations together. The
/// usage writer loads them once per flush. A model filter keeps limit checks
/// scoped to the requested model. Prices from OpenRouter are denominated in
/// USD, so deployments accounting in another currency use manual prices.
pub async fn load_prices(pool: &Pool, model: Option<&str>) -> Result<ModelPrices, DbError> {
    let rows = sqlx::query(
        "SELECT model_name, NULL AS backend, input_price, output_price, cache_read_price, pricing_unit
           FROM model_defaults
          WHERE (?1 IS NULL OR model_name = ?1)
            AND (input_price IS NOT NULL OR output_price IS NOT NULL OR cache_read_price IS NOT NULL)
          UNION ALL
         SELECT p.model_id, b.name, p.cheapest_prompt_price, p.cheapest_completion_price,
                p.cheapest_cache_read_price, p.observed_price_unit
           FROM openrouter_model_policies p
           JOIN backends b ON b.id = p.backend_id
          WHERE (?1 IS NULL OR p.model_id = ?1)
            AND upper(COALESCE(NULLIF((
                SELECT trim(value, char(9, 10, 11, 12, 13, 32))
                  FROM app_settings WHERE key = 'settings.usage.currency'
            ), ''), ?2)) = 'USD'
            AND b.provider = 'openrouter' AND b.enabled = 1 AND p.available = 1
            AND p.observed_price_unit IS NOT NULL
            AND EXISTS (
                SELECT 1 FROM pool_backends pb WHERE pb.backend_id = b.id AND (
                    EXISTS (SELECT 1 FROM backend_models bm
                             WHERE bm.backend_id = b.id AND bm.model_id = p.model_id)
                    OR (
                        NOT EXISTS (SELECT 1 FROM backend_models bm WHERE bm.backend_id = b.id)
                        AND EXISTS (SELECT 1 FROM pool_models pm
                                     WHERE pm.pool_id = pb.pool_id AND pm.model_id = p.model_id)
                    )
                )
            )",
    )
    .bind(model)
    .bind(crate::server::config::UsageConfig::default().currency)
    .fetch_all(pool)
    .await?;
    let mut prices = ModelPrices::default();
    for row in rows {
        let name: String = row.try_get("model_name")?;
        let price = ModelPrice {
            input_price: row.try_get("input_price")?,
            output_price: row.try_get("output_price")?,
            cache_read_price: row.try_get("cache_read_price")?,
            pricing_unit: PricingUnit::parse(row.try_get("pricing_unit")?),
        };
        if price.has_rates() {
            if let Some(backend) = row.try_get::<Option<String>, _>("backend")? {
                prices
                    .openrouter
                    .entry(name)
                    .or_default()
                    .insert(backend, price);
            } else {
                prices.manual.insert(name, price);
            }
        }
    }
    Ok(prices)
}

/// Drop the row entirely. No-op if it didn't exist — callers don't
/// need to pre-check.
/// Every stored overrides row.
///
/// The admin editor needs the rows themselves, not just their names, and it
/// needs all of them at once — fetching name-by-name made that page's cost
/// scale with the number of models the gateway offers.
pub async fn all(pool: &Pool) -> Result<Vec<ModelDefaults>, DbError> {
    let rows = sqlx::query(
        r#"SELECT model_name, defaults_toml, description, reasoning_style,
                  thinking_budget_low, thinking_budget_medium,
                  thinking_budget_high, thinking_budget_xhigh,
                  reasoning_effort_low, reasoning_effort_medium,
                  reasoning_effort_high, reasoning_effort_xhigh,
                   context_window, input_price, output_price, cache_read_price, pricing_unit,
                  cap_vision, cap_audio_input, cap_pdf_input,
                  cap_tools, cap_parallel_tools, cap_structured_output,
                  fallback_vision,
                  updated_at
           FROM model_defaults
           ORDER BY model_name"#,
    )
    .fetch_all(pool)
    .await?;
    rows.iter().map(map_row).collect()
}

/// `false` when the model had no stored row.
pub async fn delete(pool: &Pool, model_name: &str) -> Result<bool, DbError> {
    let deleted = sqlx::query("DELETE FROM model_defaults WHERE model_name = ?")
        .bind(model_name)
        .execute(pool)
        .await?;
    Ok(deleted.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::db::open;
    use std::path::Path;

    async fn fresh() -> Pool {
        open(Path::new(":memory:")).await.unwrap()
    }

    #[tokio::test]
    async fn round_trip_get_after_upsert() {
        let pool = fresh().await;
        upsert(&pool, "Qwen/Qwen3-72B", "temperature = 0.7\ntop_p = 0.95")
            .await
            .unwrap();
        let row = get(&pool, "Qwen/Qwen3-72B").await.unwrap().unwrap();
        assert_eq!(row.model_name, "Qwen/Qwen3-72B");
        assert!(row.defaults_toml.contains("temperature = 0.7"));
    }

    #[tokio::test]
    async fn upsert_replaces_existing_row() {
        let pool = fresh().await;
        upsert(&pool, "m", "a = 1").await.unwrap();
        upsert(&pool, "m", "b = 2").await.unwrap();
        let row = get(&pool, "m").await.unwrap().unwrap();
        assert_eq!(row.defaults_toml, "b = 2");
    }

    #[tokio::test]
    async fn get_returns_none_when_missing() {
        let pool = fresh().await;
        assert!(get(&pool, "nope").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_reports_whether_a_row_was_there() {
        let pool = fresh().await;
        assert!(!delete(&pool, "never-existed").await.unwrap());
        upsert(&pool, "m", "x = 1").await.unwrap();
        assert!(delete(&pool, "m").await.unwrap());
        assert!(get(&pool, "m").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn reasoning_overrides_round_trip() {
        let pool = fresh().await;
        let cols = ReasoningOverrideCols {
            budget_low: Some(1_024),
            budget_medium: Some(2_048),
            budget_high: Some(4_096),
            budget_xhigh: None,
            effort_low: Some("low".into()),
            effort_medium: Some("medium".into()),
            effort_high: None,
            effort_xhigh: Some("max".into()),
        };
        set_reasoning_overrides(&pool, "m", &cols).await.unwrap();
        let row = get(&pool, "m").await.unwrap().unwrap();
        assert_eq!(row.thinking_budget_low, Some(1_024));
        assert_eq!(row.thinking_budget_medium, Some(2_048));
        assert_eq!(row.thinking_budget_high, Some(4_096));
        assert_eq!(row.thinking_budget_xhigh, None);
        assert_eq!(row.reasoning_effort_low.as_deref(), Some("low"));
        assert_eq!(row.reasoning_effort_medium.as_deref(), Some("medium"));
        assert_eq!(row.reasoning_effort_high, None);
        assert_eq!(row.reasoning_effort_xhigh.as_deref(), Some("max"));
    }

    /// The three setters touch disjoint columns and compose in any order.
    #[tokio::test]
    async fn overrides_style_and_toml_are_independent() {
        let pool = fresh().await;
        let cols = ReasoningOverrideCols {
            budget_high: Some(8_192),
            ..Default::default()
        };
        set_reasoning_overrides(&pool, "m", &cols).await.unwrap();
        set_reasoning_style(&pool, "m", Some("qwen")).await.unwrap();
        upsert(&pool, "m", "temperature = 0.5").await.unwrap();

        let row = get(&pool, "m").await.unwrap().unwrap();
        assert_eq!(row.thinking_budget_high, Some(8_192));
        assert_eq!(row.reasoning_style.as_deref(), Some("qwen"));
        assert_eq!(row.defaults_toml, "temperature = 0.5");
    }

    #[tokio::test]
    async fn pricing_round_trips_and_composes() {
        let pool = fresh().await;
        // Prices set on a model that already has TOML defaults — the setter
        // touches only the price columns.
        upsert(&pool, "m", "temperature = 0.5").await.unwrap();
        set_pricing(&pool, "m", Some(3.0), Some(15.0), None)
            .await
            .unwrap();
        let row = get(&pool, "m").await.unwrap().unwrap();
        assert_eq!(row.input_price, Some(3.0));
        assert_eq!(row.output_price, Some(15.0));
        assert_eq!(row.defaults_toml, "temperature = 0.5");

        // Clearing one side leaves the other intact.
        set_pricing(&pool, "m", None, Some(15.0), None)
            .await
            .unwrap();
        let row = get(&pool, "m").await.unwrap().unwrap();
        assert_eq!(row.input_price, None);
        assert_eq!(row.output_price, Some(15.0));
    }

    #[test]
    fn price_quotes_use_only_the_supplied_backends() {
        let rate = ModelPrice {
            input_price: Some(3.0),
            ..Default::default()
        };
        let prices = ModelPrices {
            openrouter: HashMap::from([("model".into(), HashMap::from([("or".into(), rate)]))]),
            ..Default::default()
        };
        let quote = prices.quote("model", ["local"]);
        assert_eq!(quote, ModelPriceQuote::Unpriced);
        assert!(quote.price().is_none());
        assert_eq!(prices.quote("model", ["or"]).price(), Some(rate));
        let quote = prices.quote("model", ["local", "or"]);
        assert_eq!(quote, ModelPriceQuote::Varies);
        assert!(quote.price().is_none());
    }

    #[tokio::test]
    async fn all_prices_skips_unpriced_models() {
        let pool = fresh().await;
        set_pricing(&pool, "cloud", Some(3.0), Some(15.0), None)
            .await
            .unwrap();
        // Priced on one side only — still included.
        set_pricing(&pool, "half", Some(1.0), None, None)
            .await
            .unwrap();
        // A row that exists but was never priced — excluded from the map.
        upsert(&pool, "gpu-local", "temperature = 0.7")
            .await
            .unwrap();

        let map = load_prices(&pool, None).await.unwrap().manual;
        assert_eq!(map.len(), 2);
        assert_eq!(map["cloud"].input_price, Some(3.0));
        assert_eq!(map["cloud"].output_price, Some(15.0));
        assert_eq!(map["half"].input_price, Some(1.0));
        assert_eq!(map["half"].output_price, None);
        assert!(!map.contains_key("gpu-local"));
    }

    #[tokio::test]
    async fn capabilities_round_trip() {
        let pool = fresh().await;
        let caps = ModelCapabilities {
            vision: Some(false),
            tools: Some(true),
            structured_output: Some(false),
            fallback_vision: Some("qwen-vl".into()),
            ..Default::default()
        };
        set_capabilities(&pool, "m", &caps).await.unwrap();
        let row = get(&pool, "m").await.unwrap().unwrap();
        assert_eq!(row.capabilities.vision, Some(false));
        assert_eq!(row.capabilities.tools, Some(true));
        assert_eq!(row.capabilities.structured_output, Some(false));
        assert_eq!(row.capabilities.audio_input, None);
        assert_eq!(row.capabilities.fallback_vision.as_deref(), Some("qwen-vl"));
    }

    #[tokio::test]
    async fn set_all_round_trips_every_column() {
        let pool = fresh().await;
        let fields = AllFields {
            defaults_toml: "temperature = 0.7".into(),
            description: "Karl local — data stays in the house".into(),
            reasoning_style: Some("qwen".into()),
            overrides: ReasoningOverrideCols {
                budget_medium: Some(4_096),
                budget_high: Some(16_384),
                budget_xhigh: None,
                ..Default::default()
            },
            context_window: Some(262_144),
            input_price: Some(0.15),
            output_price: Some(0.60),
            cache_read_price: Some(0.03),
            pricing_unit: PricingUnit::Tokens,
            capabilities: ModelCapabilities {
                vision: Some(true),
                tools: Some(true),
                structured_output: Some(false),
                fallback_vision: Some("glm-5.2".into()),
                ..Default::default()
            },
        };
        set_all(&pool, "m", &fields).await.unwrap();
        let row = get(&pool, "m").await.unwrap().unwrap();
        assert_eq!(row.defaults_toml, "temperature = 0.7");
        assert_eq!(row.description, "Karl local — data stays in the house");
        assert_eq!(row.reasoning_style.as_deref(), Some("qwen"));
        assert_eq!(row.thinking_budget_medium, Some(4_096));
        assert_eq!(row.thinking_budget_high, Some(16_384));
        assert_eq!(row.thinking_budget_xhigh, None);
        assert_eq!(row.context_window, Some(262_144));
        assert_eq!(row.input_price, Some(0.15));
        assert_eq!(row.output_price, Some(0.60));
        assert_eq!(row.cache_read_price, Some(0.03));
        assert_eq!(row.capabilities.vision, Some(true));
        assert_eq!(row.capabilities.structured_output, Some(false));
        assert_eq!(row.capabilities.fallback_vision.as_deref(), Some("glm-5.2"));
    }

    /// A second `set_all` with cleared fields overwrites the whole row (unlike
    /// the composing per-facet setters).
    #[tokio::test]
    async fn set_all_clears_omitted_columns() {
        let pool = fresh().await;
        set_all(
            &pool,
            "m",
            &AllFields {
                input_price: Some(3.0),
                context_window: Some(1_000),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        set_all(&pool, "m", &AllFields::default()).await.unwrap();
        let row = get(&pool, "m").await.unwrap().unwrap();
        assert_eq!(row.input_price, None);
        assert_eq!(row.context_window, None);
        assert_eq!(row.defaults_toml, "");
    }

    #[tokio::test]
    async fn set_pricing_preserves_non_token_unit() {
        let pool = fresh().await;
        set_pricing_with_unit(&pool, "image", None, Some(1.0), None, PricingUnit::Images)
            .await
            .unwrap();
        set_pricing(&pool, "image", None, Some(2.0), None)
            .await
            .unwrap();
        let row = get(&pool, "image").await.unwrap().unwrap();
        assert_eq!(row.pricing_unit, PricingUnit::Images);
        assert_eq!(row.output_price, Some(2.0));
    }

    #[tokio::test]
    async fn set_pricing_does_not_replace_unit_when_row_is_updated() {
        let pool = fresh().await;
        set_pricing_with_unit(&pool, "image", None, Some(1.0), None, PricingUnit::Images)
            .await
            .unwrap();
        set_pricing(&pool, "image", Some(2.0), Some(3.0), None)
            .await
            .unwrap();
        assert_eq!(
            get(&pool, "image").await.unwrap().unwrap().pricing_unit,
            PricingUnit::Images
        );
    }

    #[tokio::test]
    async fn mark_unsupported_does_not_overwrite_admin_true() {
        let pool = fresh().await;
        // Admin sets vision = true.
        let caps = ModelCapabilities {
            vision: Some(true),
            ..Default::default()
        };
        set_capabilities(&pool, "m", &caps).await.unwrap();

        // Auto-learning tries to mark vision as unsupported — must NOT
        // overwrite the admin's explicit Some(true).
        mark_unsupported(&pool, "m", CapabilityField::Vision)
            .await
            .unwrap();
        let row = get(&pool, "m").await.unwrap().unwrap();
        assert_eq!(row.capabilities.vision, Some(true));
    }

    #[tokio::test]
    async fn mark_unsupported_sets_false_on_unknown() {
        let pool = fresh().await;
        upsert(&pool, "m", "temperature = 0.5").await.unwrap();

        // Vision is None (unknown) → auto-learning sets it to Some(false).
        mark_unsupported(&pool, "m", CapabilityField::Vision)
            .await
            .unwrap();
        let row = get(&pool, "m").await.unwrap().unwrap();
        assert_eq!(row.capabilities.vision, Some(false));
        assert_eq!(row.defaults_toml, "temperature = 0.5");
    }
}
