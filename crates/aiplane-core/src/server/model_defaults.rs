// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Apply per-model default sampling parameters to a chat-completion
//! request body before forwarding it upstream.
//!
//! The admin UI at `/admin/models` stores a TOML key=value blob per
//! model name. At request time both the chat-page path
//! (`openai_driver.rs`) and the /v1 proxy path (`proxy.rs`) call
//! [`apply_defaults`], which:
//!
//! 1. Looks up the row keyed by the request body's `model` field.
//! 2. Parses the row's TOML into a table of scalars, arrays of scalars,
//!    and one level of extension tables (e.g. OpenRouter's `provider`).
//! 3. For each top-level key the *request* didn't already set,
//!    inserts the stored default.
//!
//! Client-supplied values always win — that's the whole contract,
//! and what makes the admin UI a "defaults" surface rather than an
//! override surface.

use serde_json::Value;
use thiserror::Error;

use crate::server::db::{Pool, model_defaults as db};

#[derive(Debug, Error)]
pub enum DefaultsError {
    #[error("TOML parse: {0}")]
    TomlParse(#[from] toml::de::Error),
    /// Top level must be a table of scalars, arrays of scalars, or one level
    /// of such tables (a `provider`-style extension). Reject anything that
    /// nests further — a deeper table would silently fail to merge into the
    /// request body.
    #[error(
        "`{0}` is not a scalar, an array of scalars, or a table of those; request defaults nest at most one level"
    )]
    NotScalar(String),
    #[error("db: {0}")]
    Db(#[from] crate::server::db::DbError),
}

/// Look up the stored defaults for the request's `model` and merge
/// them in. No-op (and no DB hit on the cached-empty path) when the
/// model isn't in the body, or when the stored row is missing /
/// empty.
pub async fn apply_defaults(pool: &Pool, body: &mut Value) -> Result<(), DefaultsError> {
    let Some(model) = body.get("model").and_then(|m| m.as_str()) else {
        return Ok(());
    };
    let model = model.to_string();
    if let Some(row) = db::get(pool, &model).await?
        && !row.defaults_toml.trim().is_empty()
    {
        let defaults = parse_defaults(&row.defaults_toml)?;
        fill_missing_keys(body, &defaults);
    }
    apply_openrouter_policy(pool, &model, body).await;
    Ok(())
}

/// Overlay the gateway-owned OpenRouter `provider` block. Unlike the admin's
/// sampling defaults, this is an **override**, not a default: the ceiling and
/// the routing strategy are the operator's spend policy, and a client that
/// could replace them could bypass the ceiling the account is protected by.
async fn apply_openrouter_policy(pool: &Pool, model: &str, body: &mut Value) {
    let Ok(Some(policy)) =
        crate::server::db::upstreams_config::get_openrouter_policy_for_model(pool, model).await
    else {
        return;
    };
    let Some(object) = body.as_object_mut() else {
        return;
    };
    object.insert("provider".into(), provider_block(&policy));
}

/// The `provider` object OpenRouter receives. `max_price` is in the model's
/// billing unit — USD per 1M tokens for chat, USD per audio second for
/// duration-priced transcription. A missing ceiling omits that side; with no
/// side left there is no `max_price` at all. Duration-priced models use the
/// price refresh's availability gate because OpenRouter's speech-to-text API
/// does not apply `max_price`.
pub fn provider_block(policy: &crate::server::db::upstreams_config::OpenRouterPolicyRow) -> Value {
    let mut provider = serde_json::Map::new();
    let token_priced = policy.price_unit == crate::server::upstreams::openrouter::PriceUnit::Token;
    if token_priced {
        let mut max_price = serde_json::Map::new();
        if let Some(prompt) = policy.max_prompt_price {
            max_price.insert("prompt".into(), serde_json::json!(prompt));
        }
        if let Some(completion) = policy.max_completion_price {
            max_price.insert("completion".into(), serde_json::json!(completion));
        }
        if !max_price.is_empty() {
            provider.insert("max_price".into(), Value::Object(max_price));
        }
    }
    // Only providers that actually honour the parameters the request carries.
    provider.insert("require_parameters".into(), Value::Bool(true));
    match policy.strategy.as_str() {
        "cheapest" => {
            if let Some(endpoint) = policy
                .cheapest_provider
                .as_deref()
                .filter(|endpoint| token_priced && policy.available && !endpoint.is_empty())
            {
                provider.insert("order".into(), serde_json::json!([endpoint]));
            } else {
                provider.insert("sort".into(), Value::String("price".into()));
            }
            if let Some(min) = policy.min_throughput {
                provider.insert(
                    "preferred_min_throughput".into(),
                    serde_json::Number::from_f64(min)
                        .map(Value::Number)
                        .unwrap_or(Value::Null),
                );
            }
        }
        "fastest" => {
            provider.insert("sort".into(), Value::String("throughput".into()));
        }
        // `balanced`: leave routing to OpenRouter's own effective-cost model,
        // with the ceiling still applied.
        _ => {}
    }
    Value::Object(provider)
}

/// Bytes-oriented variant for the /v1 proxy's pass-through path,
/// which holds the request body as raw `Bytes` until just before
/// forwarding. Short-circuits on the common "no stored row" case so
/// the fast path stays fast (one indexed DB lookup, no parse).
/// On any error (TOML broken, JSON malformed) we log + return the
/// original bytes — the upstream's own response handles the
/// downstream-visible failure.
pub async fn apply_defaults_to_bytes(
    pool: &Pool,
    model: &str,
    body: rama::bytes::Bytes,
) -> rama::bytes::Bytes {
    let row = match db::get(pool, model).await {
        Ok(Some(r)) if !r.defaults_toml.trim().is_empty() => Some(r),
        Ok(_) => None,
        Err(err) => {
            tracing::warn!(error = %err, %model, "model_defaults: db lookup failed");
            None
        }
    };
    let policy = crate::server::db::upstreams_config::get_openrouter_policy_for_model(pool, model)
        .await
        .ok()
        .flatten();
    if row.is_none() && policy.is_none() {
        return body;
    }
    let defaults = match row.as_ref().map(|r| parse_defaults(&r.defaults_toml)) {
        Some(Ok(d)) => Some(d),
        Some(Err(err)) => {
            tracing::warn!(error = %err, %model, "model_defaults: TOML parse failed");
            None
        }
        None => None,
    };
    let mut value: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            tracing::warn!(error = %err, %model, "model_defaults: body not JSON; passing through");
            return body;
        }
    };
    if let Some(defaults) = &defaults {
        fill_missing_keys(&mut value, defaults);
    }
    if let Some(policy) = &policy
        && let Some(object) = value.as_object_mut()
    {
        object.insert("provider".into(), provider_block(policy));
    }
    match serde_json::to_vec(&value) {
        Ok(out) => rama::bytes::Bytes::from(out),
        Err(err) => {
            tracing::warn!(error = %err, %model, "model_defaults: re-serialise failed");
            body
        }
    }
}

/// Parse a TOML blob into a JSON object of scalars, arrays of scalars, and
/// one level of tables holding those. Save-time validator + request-time
/// parser share this implementation so what's saved is exactly what
/// `apply_defaults` will accept later.
pub fn parse_defaults(toml_text: &str) -> Result<serde_json::Map<String, Value>, DefaultsError> {
    let parsed: toml::Value = toml::from_str(toml_text)?;
    let table = match parsed {
        toml::Value::Table(t) => t,
        _ => return Err(DefaultsError::NotScalar("(root)".to_string())),
    };
    let mut out = serde_json::Map::with_capacity(table.len());
    for (k, v) in table {
        let json_value = toml_to_json_value(&k, v, 0)?;
        out.insert(k, json_value);
    }
    Ok(out)
}

/// Top-level merge: any key from `defaults` not already present in
/// `body` gets inserted. Doesn't recurse into nested structures — a
/// stored table (e.g. `provider`) is inserted as a whole, and a
/// client-supplied top-level key wins. Non-object request bodies are
/// left untouched (the upstream will reject them anyway).
fn fill_missing_keys(body: &mut Value, defaults: &serde_json::Map<String, Value>) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    for (k, v) in defaults {
        if !obj.contains_key(k) {
            obj.insert(k.clone(), v.clone());
        }
    }
}

/// Convert one TOML value to JSON. Tables are allowed one level deep
/// (a `provider`-style table of scalars); deeper nesting is rejected —
/// request fields are flat, and one table is the most any upstream
/// extension (OpenRouter's `provider`) needs.
fn toml_to_json_value(key: &str, v: toml::Value, depth: usize) -> Result<Value, DefaultsError> {
    Ok(match v {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(i) => Value::Number(i.into()),
        toml::Value::Float(f) => serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Array(arr) => {
            // Allow `stop = ["END", "<|im_end|>"]` — useful for stop
            // tokens — but require each element be a scalar.
            let mut out = Vec::with_capacity(arr.len());
            for (idx, elem) in arr.into_iter().enumerate() {
                match elem {
                    toml::Value::String(s) => out.push(Value::String(s)),
                    toml::Value::Integer(i) => out.push(Value::Number(i.into())),
                    toml::Value::Float(f) => out.push(
                        serde_json::Number::from_f64(f)
                            .map(Value::Number)
                            .unwrap_or(Value::Null),
                    ),
                    toml::Value::Boolean(b) => out.push(Value::Bool(b)),
                    _ => {
                        return Err(DefaultsError::NotScalar(format!("{key}[{idx}]")));
                    }
                }
            }
            Value::Array(out)
        }
        toml::Value::Table(table) if depth == 0 => {
            let mut out = serde_json::Map::with_capacity(table.len());
            for (k, v) in table {
                let json = toml_to_json_value(&k, v, depth + 1)?;
                out.insert(k, json);
            }
            Value::Object(out)
        }
        _ => return Err(DefaultsError::NotScalar(key.to_string())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_accepts_typical_sampling_params() {
        let toml = r#"
temperature      = 0.7
top_p            = 0.95
top_k            = 40
min_p            = 0.05
repeat_penalty   = 1.1
frequency_penalty= 0.0
presence_penalty = 0.0
max_tokens       = 2048
stop             = ["END", "<|im_end|>"]
        "#;
        let parsed = parse_defaults(toml).unwrap();
        assert_eq!(parsed["temperature"], json!(0.7));
        assert_eq!(parsed["top_k"], json!(40));
        assert_eq!(parsed["stop"], json!(["END", "<|im_end|>"]));
    }

    #[test]
    fn parse_accepts_one_level_of_nesting() {
        let toml = r#"
temperature = 0.7

[provider]
only = ["together"]
allow_fallbacks = false
        "#;
        let parsed = parse_defaults(toml).unwrap();
        assert_eq!(parsed["temperature"], json!(0.7));
        assert_eq!(
            parsed["provider"],
            json!({"only": ["together"], "allow_fallbacks": false})
        );
    }

    #[test]
    fn parse_accepts_dotted_nested_keys() {
        let toml = r#"
provider.only = ["together"]
provider.allow_fallbacks = false
        "#;
        let parsed = parse_defaults(toml).unwrap();
        assert_eq!(
            parsed["provider"],
            json!({"only": ["together"], "allow_fallbacks": false})
        );
    }

    #[test]
    fn parse_rejects_two_levels_of_nesting() {
        let toml = r#"
[provider.route]
only = ["together"]
        "#;
        let err = parse_defaults(toml).unwrap_err();
        assert!(matches!(err, DefaultsError::NotScalar(_)));
    }

    #[test]
    fn merge_fills_a_missing_nested_key_and_client_wins() {
        let mut body = json!({"model": "m", "messages": []});
        let defaults = parse_defaults("[provider]\nonly = [\"together\"]").unwrap();
        fill_missing_keys(&mut body, &defaults);
        assert_eq!(body["provider"], json!({"only": ["together"]}));
        // A client-supplied top-level key wins wholesale — no deep merge.
        let mut body = json!({"model": "m", "provider": {"only": ["anthropic"]}});
        fill_missing_keys(&mut body, &defaults);
        assert_eq!(body["provider"], json!({"only": ["anthropic"]}));
    }

    #[tokio::test]
    async fn apply_defaults_round_trip_nested_against_db() {
        let pool = crate::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        crate::server::db::model_defaults::upsert(
            &pool,
            "m",
            "[provider]\nonly = [\"together\"]\nallow_fallbacks = false",
        )
        .await
        .unwrap();
        let mut body = json!({"model": "m", "messages": []});
        apply_defaults(&pool, &mut body).await.unwrap();
        assert_eq!(
            body["provider"],
            json!({"only": ["together"], "allow_fallbacks": false})
        );
    }

    #[test]
    fn parse_rejects_invalid_toml() {
        let err = parse_defaults("temperature = ").unwrap_err();
        assert!(matches!(err, DefaultsError::TomlParse(_)), "{err:?}");
    }

    #[test]
    fn merge_fills_missing_keys() {
        let mut body = json!({"model": "m", "messages": [], "temperature": 0.2});
        let defaults = parse_defaults("temperature = 0.7\ntop_p = 0.95").unwrap();
        fill_missing_keys(&mut body, &defaults);
        // Client value wins.
        assert_eq!(body["temperature"], json!(0.2));
        // Stored default fills in.
        assert_eq!(body["top_p"], json!(0.95));
    }

    #[test]
    fn merge_noop_for_non_object_body() {
        let mut body = json!([1, 2, 3]);
        let defaults = parse_defaults("temperature = 0.7").unwrap();
        fill_missing_keys(&mut body, &defaults);
        assert_eq!(body, json!([1, 2, 3]));
    }

    #[tokio::test]
    async fn apply_defaults_round_trip_against_db() {
        let pool = crate::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        crate::server::db::model_defaults::upsert(
            &pool,
            "m",
            "temperature = 0.7\nmax_tokens = 1024",
        )
        .await
        .unwrap();
        let mut body = json!({"model": "m", "messages": []});
        apply_defaults(&pool, &mut body).await.unwrap();
        assert_eq!(body["temperature"], json!(0.7));
        assert_eq!(body["max_tokens"], json!(1024));
    }

    #[tokio::test]
    async fn apply_defaults_skips_when_no_row() {
        let pool = crate::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        let mut body = json!({"model": "untouched", "messages": []});
        apply_defaults(&pool, &mut body).await.unwrap();
        assert_eq!(body, json!({"model": "untouched", "messages": []}));
    }

    fn policy(
        strategy: &str,
        min: Option<f64>,
    ) -> crate::server::db::upstreams_config::OpenRouterPolicyRow {
        crate::server::db::upstreams_config::OpenRouterPolicyRow {
            model_id: "deepseek/deepseek-v4.1".into(),
            max_prompt_price: Some(0.30),
            max_completion_price: Some(1.20),
            price_unit: crate::server::upstreams::openrouter::PriceUnit::Token,
            strategy: strategy.into(),
            min_throughput: min,
            available: true,
            cheapest_prompt_price: Some(0.27),
            cheapest_completion_price: Some(1.10),
            cheapest_provider: Some("deepseek".into()),
            observed_at: None,
        }
    }

    #[test]
    fn the_provider_block_always_carries_the_price_ceiling() {
        let block = provider_block(&policy("balanced", None));
        assert_eq!(
            block["max_price"],
            json!({"prompt": 0.30, "completion": 1.20})
        );
        assert_eq!(block["require_parameters"], json!(true));
        // Balanced leaves routing to OpenRouter: no sort key.
        assert!(block.get("sort").is_none());
    }

    #[test]
    fn a_missing_ceiling_omits_that_side() {
        let mut row = policy("balanced", None);
        row.max_prompt_price = None;
        let block = provider_block(&row);
        assert_eq!(block["max_price"], json!({"completion": 1.20}));
    }

    #[test]
    fn no_ceiling_sends_no_max_price_at_all() {
        let mut row = policy("balanced", None);
        row.max_prompt_price = None;
        row.max_completion_price = None;
        let block = provider_block(&row);
        assert!(block.get("max_price").is_none());
        assert_eq!(block["require_parameters"], json!(true));
    }

    #[test]
    fn a_duration_priced_policy_is_not_sent_as_a_token_ceiling() {
        let mut row = policy("cheapest", None);
        row.price_unit = crate::server::upstreams::openrouter::PriceUnit::Second;
        row.max_prompt_price = Some(0.00001);
        row.max_completion_price = None;
        let block = provider_block(&row);
        assert!(
            block.get("max_price").is_none(),
            "OpenRouter's speech-to-text endpoint does not apply max_price"
        );
        assert_eq!(block["sort"], json!("price"));
    }

    #[test]
    fn cheapest_prefers_the_observed_endpoint_and_keeps_a_throughput_preference() {
        let block = provider_block(&policy("cheapest", Some(40.0)));
        assert_eq!(block["order"], json!(["deepseek"]));
        assert!(block.get("sort").is_none());
        assert_eq!(block["preferred_min_throughput"], json!(40.0));
    }

    #[test]
    fn cheapest_uses_openrouter_price_sort_until_an_endpoint_is_observed() {
        let mut row = policy("cheapest", None);
        row.cheapest_provider = None;
        let block = provider_block(&row);
        assert!(block.get("order").is_none());
        assert_eq!(block["sort"], json!("price"));
    }

    #[test]
    fn fastest_sorts_by_throughput() {
        let block = provider_block(&policy("fastest", None));
        assert_eq!(block["sort"], json!("throughput"));
    }

    #[tokio::test]
    async fn a_client_cannot_raise_the_openrouter_ceiling() {
        let pool = crate::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        crate::server::db::upstreams_config::upsert_backend(
            &pool,
            &crate::server::db::upstreams_config::BackendRow {
                quantization: None,
                provider: crate::server::upstreams::config::ProviderKind::OpenRouter,
                priority: Default::default(),
                name: "or".into(),
                base_url: "https://openrouter.ai/api/v1".into(),
                api_key_env: None,
                api_key_ct: None,
                api_key_nonce: None,
                weight: 1,
                max_inflight: 16,
                health_path: "/models".into(),
                supports_edit: false,
                enabled: true,
                extra_headers: Default::default(),
                models: Vec::new(),
                aliases: Vec::new(),
                created_at: jiff::Timestamp::now(),
                updated_at: jiff::Timestamp::now(),
            },
        )
        .await
        .unwrap();
        crate::server::db::upstreams_config::upsert_openrouter_policy(
            &pool,
            "or",
            &policy("cheapest", Some(40.0)),
        )
        .await
        .unwrap();

        let mut body = json!({
            "model": "deepseek/deepseek-v4.1",
            "messages": [],
            "provider": { "max_price": { "prompt": 999.0, "completion": 999.0 }, "sort": "throughput" }
        });
        apply_defaults(&pool, &mut body).await.unwrap();
        assert_eq!(
            body["provider"]["max_price"],
            json!({"prompt": 0.30, "completion": 1.20})
        );
        assert_eq!(body["provider"]["order"], json!(["deepseek"]));
    }
}
