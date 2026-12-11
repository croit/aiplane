// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! The operator settings, owned by the database and edited at `/admin/settings`.
//!
//! Upstream topology, groups, search and the OIDC provider have stores of
//! their own; the settings here — OCR, compaction, S3, the sandbox, ComfyUI,
//! RAG, skills, Typst, GeoIP, usage, limits, feedback, push, metrics and the
//! session/token lifetimes — are rows that [`apply`] writes over the
//! [`Config`] defaults on boot. What stays in the environment is what the
//! gateway needs before it can open the database: the listen address, the data
//! directory, the database path and the public URL fallback.
//!
//! # Shape
//!
//! One [`app_settings`] row per leaf field, keyed by its dotted path under a
//! `settings.` prefix: `sandbox.runner_url` is stored as
//! `settings.sandbox.runner_url`.
//! Not one JSON blob per block, for the reason the sibling stores give: a row
//! an operator can read and patch in a `sqlite3` shell while debugging is worth
//! more than a compact encoding, and a secret then gets its own sealed row
//! instead of hiding inside an otherwise readable object.
//!
//! # How a value reaches the code that uses it
//!
//! It does not. Nothing outside this module reads these rows. [`apply`]
//! overwrites those blocks of an in-memory [`Config`], and every existing
//! reader keeps saying `state.config().chat.ocr.dpi`. That is deliberate: the
//! alternative — teaching a hundred call sites to consult a settings store —
//! would make the in-memory config and the database two live sources instead of
//! one.
//!
//! # Drift
//!
//! [`SECTIONS`] and [`apply`] are two spellings of the same list, and a field
//! present in one and missing from the other is exactly the bug this design
//! invites: the editor would show a control that saves a row nobody reads, or
//! the code would read a row the editor cannot set. [`Settings`] therefore
//! records every key [`apply`] reads, and
//! `every_declared_field_is_actually_applied` asserts the two sets are equal.
//! Add a field to one and the test names the other.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::server::classification::{
    ClassificationConfig, ClassificationMode, GateOnMatch, Lowering, OutputMarking,
};
use crate::server::config::AllowedIps;
use crate::server::config::{
    AgentsConfig, ChatConfig, ComfyuiConfig, CompactionConfig, Config, FeedbackConfig,
    GatewayConfig, GeoipConfig, LimitsConfig, LoopsConfig, MetricsConfig, OcrConfig, PromptConfig,
    PushConfig, RagConfig, S3Config, SandboxConfig, SkillsConfig, TurnsConfig, TypstConfig,
    UsageConfig, VoiceConfig,
};
use crate::server::crypto::Crypto;
use crate::server::db::{DbError, Pool, app_settings};
use crate::server::ip_networks::{InvalidNetwork, IpNetworks, NetworkFault, split_entries};
use crate::server::upstreams::config::PoolKind;
use session_core::i18n::{Lang, args, t, t_args};

/// Prefix for every row this module owns, so the settings namespace cannot
/// collide with `oidc.*`, `setup.*`, `gateway.public_url` or the seed markers.
pub(crate) const PREFIX: &str = "settings.";

/// What kind of control edits a field, and how its text form is parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `"true"` / `"false"`.
    Bool,
    /// A signed integer. Covers every `usize`/`u32`/`u64`/`i64` field; the
    /// accessors range-check on the way out.
    Int,
    Float,
    Text,
    /// A multi-line text block: stored like [`Kind::Text`], rendered as a
    /// textarea because a single-line input would make its content
    /// unreadable.
    TextArea,
    /// The address of a service the gateway calls. Same storage and control
    /// as [`Kind::Text`], but a non-empty value must be an absolute `http` or
    /// `https` URL, or the save is refused: `runner:9000` without a scheme is
    /// accepted by a text field and then fails every request the gateway
    /// builds from it. Empty stays allowed, because empty means "off".
    Url,
    /// A filesystem path. Same storage as [`Kind::Text`]; rendered with a hint
    /// that it is resolved inside the container, which is the single most
    /// common way these get set wrong.
    Path,
    /// Sealed at rest and write-only in the UI: the editor shows whether one is
    /// set, never the value, and an empty submission leaves the stored value
    /// alone rather than clearing it.
    Secret,
    /// A list of strings, stored as a JSON array.
    List,
    /// A list of IP addresses and CIDR networks: stored and edited like
    /// [`Kind::List`], but every entry must parse as an
    /// [`IpNetworks`] entry, or the save is refused. An allowlist with an
    /// entry the gateway cannot read would guard something other than what
    /// the operator wrote.
    NetworkList,
    /// A model id, offered as a dropdown of the models actually configured in
    /// the pool of this kind — plus an "automatic" choice for the empty value,
    /// which every one of these fields already treats as "pick the first
    /// available".
    ///
    /// Carrying the [`PoolKind`] here rather than leaving these as free text is
    /// what makes the control answerable: the gateway knows precisely which
    /// models exist, so asking an operator to type one is asking them to
    /// reproduce a list the page could have shown them. It also pins the *right*
    /// list — `chat.ocr.model` has to be a model served by an `ocr`-kind pool,
    /// which is not a fact anybody should have to infer.
    Model(PoolKind),
    /// One of a fixed, closed set of values, offered as a dropdown.
    ///
    /// Free text would be wrong for the same reason [`Kind::Model`] is: the
    /// set is known, short and exhaustive, so asking an operator to type
    /// `gitlab` exactly is asking them to guess at a spelling the code
    /// already owns. Each option's label is a Fluent key derived from the
    /// field and the value (see [`FieldSpec::choice_label_key`]), so the
    /// stored value stays a stable identifier while the label translates.
    Choice(&'static [&'static str]),
}

/// Why [`FieldSpec::check`] refused a submitted value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalid {
    NotWholeNumber,
    Negative,
    NotNumber,
    NotChoice,
    NotIpNetwork(InvalidNetwork),
    NotHttpUrl,
}

impl Invalid {
    /// The sentence the editor shows under the field, in `lang`.
    pub fn message(&self, lang: Lang) -> String {
        match self {
            Self::NotWholeNumber => t(lang, "settings-invalid-whole-number"),
            Self::Negative => t(lang, "settings-invalid-negative"),
            Self::NotNumber => t(lang, "settings-invalid-number"),
            Self::NotChoice => t(lang, "settings-invalid-choice"),
            Self::NotHttpUrl => t(lang, "settings-invalid-http-url"),
            Self::NotIpNetwork(invalid) => {
                let reason = match invalid.fault {
                    NetworkFault::PrefixNotNumber => {
                        t(lang, "settings-invalid-ip-network-prefix-not-number")
                    }
                    NetworkFault::AddressDoesNotParse => {
                        t(lang, "settings-invalid-ip-network-address")
                    }
                    NetworkFault::MappedPrefixTooShort => {
                        t(lang, "settings-invalid-ip-network-mapped-prefix")
                    }
                    NetworkFault::PrefixTooLong { max } => t_args(
                        lang,
                        "settings-invalid-ip-network-prefix-too-long",
                        &args([("max", u32::from(max).into())]),
                    ),
                };
                t_args(
                    lang,
                    "settings-invalid-ip-network",
                    &args([
                        ("entry", invalid.entry.clone().into()),
                        ("reason", reason.into()),
                    ]),
                )
            }
        }
    }
}

/// How much of a section's two-column row a field's control occupies.
///
/// A DPI or a timeout is four digits; giving it the full width of the card
/// makes a section of seven numbers into a page of scrolling. A URL, a path or
/// a model id genuinely needs the room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Span {
    /// Its own row.
    Full,
    /// Half a row, so it pairs with the next `Half` field.
    Half,
}

/// The span a [`Kind`] gets unless the field says otherwise: numbers and
/// toggles are short, everything else holds a URL, a path or a list.
const fn span_for(kind: Kind) -> Span {
    match kind {
        Kind::Int | Kind::Float | Kind::Bool | Kind::Choice(_) => Span::Half,
        Kind::Text
        | Kind::Url
        | Kind::TextArea
        | Kind::Path
        | Kind::Secret
        | Kind::List
        | Kind::NetworkList
        | Kind::Model(_) => Span::Full,
    }
}

/// One editable field.
pub struct FieldSpec {
    /// The dotted path of this field, e.g.
    /// `sandbox.runner_url`, used verbatim as the row key (under [`PREFIX`]),
    /// as the form field name, and as the stem of this field's two i18n keys
    /// (see [`FieldSpec::label_key`]).
    ///
    /// The identifier itself is never translated or prettified into "Runner
    /// URL": the editor renders a localised label *and* shows this string
    /// underneath, because an operator is also matching it against
    /// the docs, a log line or a support thread, all
    /// of which call it `runner_url`.
    pub key: &'static str,
    pub kind: Kind,
    /// Whether changing this only takes effect on the next restart.
    ///
    /// Every field that was merely *derived* at boot is now rebuilt on save
    /// (see `AppState::reload_settings`), so what is left has one thing in
    /// common: it owns a **long-running background worker**. The RAG indexer
    /// and the ComfyUI job scheduler are spawned tasks that discard their
    /// `JoinHandle`, and replacing one means stopping work that is in flight —
    /// an aborted ComfyUI poll can leave a job row `pending` whose asset is
    /// never fetched, an aborted index pass a half-written index. A restart is
    /// the clean quiesce, and these are tuning values and one URL, so the
    /// trade is not worth data integrity.
    ///
    /// `rag.data_dir` is restart-only for a second, independent reason: the
    /// existing index tree does not move with it, so a silent hot swap would
    /// quietly orphan every index. What *should* happen — reindex, copy, start
    /// empty — is a product decision, not plumbing.
    ///
    /// The editor shows a badge next to these and says so in the save toast.
    pub restart: bool,
    /// How wide the control renders. Defaults from the kind via [`span_for`];
    /// [`f_half`] overrides it for a text field that holds something short.
    pub span: Span,
    /// The built-in value the gateway falls back to while no value is
    /// stored, shown in the editor and what its reset button restores.
    /// Empty for a field with no built-in.
    pub default: &'static str,
}

impl FieldSpec {
    /// Fluent key of this field's human label, e.g.
    /// `settings-f-sandbox-runner_url`.
    ///
    /// Derived from [`Self::key`] rather than declared, so a field cannot ship
    /// with a label key nobody wrote: the drift test in the settings page
    /// walks [`SECTIONS`] and asserts every derived key resolves. Only the
    /// dots become dashes — Fluent identifiers reject `.` but allow `_`, so
    /// the mapping stays reversible and greppable.
    pub fn label_key(&self) -> String {
        format!("settings-f-{}", self.key.replace('.', "-"))
    }

    /// Fluent key of this field's one-line explanation.
    pub fn help_key(&self) -> String {
        format!("{}-help", self.label_key())
    }

    /// Fluent key of one [`Kind::Choice`] option's label, e.g.
    /// `settings-f-feedback-provider-opt-gitlab`. Derived like the rest, so
    /// the drift test that walks [`SECTIONS`] catches a missing translation
    /// rather than the page rendering a raw identifier.
    pub fn choice_label_key(&self, value: &str) -> String {
        format!("{}-opt-{}", self.label_key(), value)
    }

    /// The value to store for a submission, or why it cannot be stored.
    ///
    /// The typed reads further down fall back to the default on a value they
    /// cannot use, which is right for a row already in the database but would
    /// make a save report success while the gateway ran on something else. So
    /// the save asks this first: it accepts exactly what those reads use.
    /// Every integer setting is a count, a size or a duration, so a negative
    /// one is refused too. A float is stored with a dot, whichever separator
    /// the browser's locale submitted. A list arrives comma-separated and is
    /// stored as a JSON array.
    pub fn check(&self, submitted: &str) -> Result<String, Invalid> {
        match self.kind {
            Kind::Int => match submitted.parse::<i64>() {
                Ok(v) if v < 0 => Err(Invalid::Negative),
                Ok(v) => Ok(v.to_string()),
                Err(_) => Err(Invalid::NotWholeNumber),
            },
            Kind::Float => match submitted.replace(',', ".").parse::<f64>() {
                Ok(v) if v.is_finite() => Ok(v.to_string()),
                _ => Err(Invalid::NotNumber),
            },
            Kind::Choice(values) if !values.contains(&submitted) => Err(Invalid::NotChoice),
            Kind::Url => http_url(submitted),
            Kind::List => Ok(json_list(
                submitted
                    .split(',')
                    .map(str::trim)
                    .filter(|v| !v.is_empty()),
            )),
            Kind::NetworkList => {
                let entries: Vec<&str> = split_entries(submitted).collect();
                IpNetworks::from_entries(entries.iter().copied()).map_err(Invalid::NotIpNetwork)?;
                Ok(json_list(entries.into_iter()))
            }
            _ => Ok(submitted.to_owned()),
        }
    }

    /// The options of a [`Kind::Choice`] field; empty for every other kind.
    pub fn choices(&self) -> &'static [&'static str] {
        match self.kind {
            Kind::Choice(values) => values,
            _ => &[],
        }
    }
}

/// A blank value, or an absolute `http`/`https` URL with a host, trimmed.
fn http_url(submitted: &str) -> Result<String, Invalid> {
    let value = submitted.trim();
    if value.is_empty() {
        return Ok(String::new());
    }
    match url::Url::parse(value) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host().is_some() => {
            Ok(value.to_owned())
        }
        _ => Err(Invalid::NotHttpUrl),
    }
}

fn json_list<'a>(items: impl Iterator<Item = &'a str>) -> String {
    serde_json::to_string(&items.collect::<Vec<_>>()).unwrap_or_else(|_| "[]".into())
}

/// A group of fields, rendered as one card.
pub struct SectionSpec {
    /// Block name, e.g. `chat.ocr`. Also the anchor in the page and the
    /// stem of the card's two i18n keys (see [`SectionSpec::title_key`]).
    pub name: &'static str,
    /// Which [`Category`] tab this card appears under. Mandatory, so adding a
    /// section forces a decision about where an operator will look for it
    /// rather than silently appending it to a list nobody can scan.
    pub category: Category,
    /// Whether `GET /api/v0/me` lists this section among a signed-in user's
    /// features while it is on (see [`enabled_sections`]). Off for an
    /// operator-only surface, which no user navigates to and nobody but an
    /// administrator needs to know is switched on.
    pub user_feature: bool,
    pub fields: &'static [FieldSpec],
}

impl SectionSpec {
    /// Fluent key of the card's title, e.g. `settings-s-chat-ocr`. Derived
    /// from [`Self::name`] the same way [`FieldSpec::label_key`] is.
    pub fn title_key(&self) -> String {
        format!("settings-s-{}", self.name.replace('.', "-"))
    }

    /// Fluent key of the sentence under the card's title.
    pub fn blurb_key(&self) -> String {
        format!("{}-blurb", self.title_key())
    }
}

/// The tabs `/admin/settings` groups its cards into.
///
/// Fourteen cards in one column is not a page anyone reads, so the editor shows
/// one category at a time. An enum rather than a string: the page dispatches on
/// it, and a typo'd category would otherwise mean a card that exists but is on
/// no tab — visible to the drift tests as nothing at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// What happens inside a conversation.
    Chat,
    /// Things the model can call out to.
    Tools,
    /// Where content and indexes are kept.
    Data,
    /// Who may do what, and for how long.
    Access,
    /// How people are told about things.
    Notifications,
}

impl Category {
    /// Tab order, left to right. The first is the default tab.
    ///
    /// Chat leads because it is what an operator changes most; Access is late
    /// because its defaults are usually right.
    pub const ALL: &'static [Category] = &[
        Category::Chat,
        Category::Tools,
        Category::Data,
        Category::Access,
        Category::Notifications,
    ];

    /// URL slug — `/admin/settings?tab=chat`.
    pub fn slug(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Tools => "tools",
            Self::Data => "data",
            Self::Access => "access",
            Self::Notifications => "notifications",
        }
    }

    /// Parse a `?tab=` value. `None` for anything unrecognised, so a stale
    /// bookmark falls back to the default tab rather than rendering an empty
    /// page.
    pub fn from_slug(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| c.slug() == s)
    }

    /// Fluent key for the tab label. Localised, unlike the field identifiers:
    /// this is navigation chrome, not something an operator matches against the
    /// docs or a log line.
    pub fn i18n_key(self) -> &'static str {
        match self {
            Self::Chat => "settings-tab-chat",
            Self::Tools => "settings-tab-tools",
            Self::Data => "settings-tab-data",
            Self::Access => "settings-tab-access",
            Self::Notifications => "settings-tab-notifications",
        }
    }

    /// The cards on this tab, in declaration order.
    pub fn sections(self) -> impl Iterator<Item = &'static SectionSpec> {
        SECTIONS.iter().filter(move |s| s.category == self)
    }
}

const fn f(key: &'static str, kind: Kind) -> FieldSpec {
    FieldSpec {
        key,
        kind,
        restart: false,
        span: span_for(kind),
        default: "",
    }
}

/// Same as [`f`], with the built-in value the editor shows while no value is
/// stored and its reset button restores.
const fn f_default(key: &'static str, kind: Kind, default: &'static str) -> FieldSpec {
    FieldSpec {
        key,
        kind,
        restart: false,
        span: span_for(kind),
        default,
    }
}

/// Same as [`f`], for a field whose kind defaults to full width but whose
/// values are short in practice — a currency code, a region, a repository name.
const fn f_half(key: &'static str, kind: Kind) -> FieldSpec {
    FieldSpec {
        key,
        kind,
        restart: false,
        span: Span::Half,
        default: "",
    }
}

/// Same as [`f`], for a field whose new value is only picked up on restart.
const fn r(key: &'static str, kind: Kind) -> FieldSpec {
    FieldSpec {
        key,
        kind,
        restart: true,
        span: span_for(kind),
        default: "",
    }
}

/// Every field the settings editor knows about.
///
/// The order is the order of the page. Optional blocks carry an explicit
/// `enabled` field: "leave the URL blank to turn it off" is a bad rule in a
/// form, where a cleared field looks like a mistake rather than a decision.
///
/// Titles, labels and help text live in `session-core/locales/*/settings.ftl`
/// under the keys these entries derive (see [`FieldSpec::label_key`]), not
/// here. Two copies of operator-facing prose — one in Rust for `en` and one in
/// Fluent for everyone else — would drift on the first edit, so `en` is just
/// another locale file and this table stays a table.
pub static SECTIONS: &[SectionSpec] = &[
    SectionSpec {
        name: "chat.prompt",
        category: Category::Chat,
        user_feature: false,
        fields: &[
            f("chat.prompt.enabled", Kind::Bool),
            f_default(
                "chat.prompt.text",
                Kind::TextArea,
                super::prompts::CHAT_PROMPT,
            ),
        ],
    },
    SectionSpec {
        name: "chat.welcome",
        category: Category::Chat,
        user_feature: false,
        fields: &[f_default(
            "chat.welcome.text",
            Kind::TextArea,
            super::prompts::WELCOME_TEXT,
        )],
    },
    SectionSpec {
        name: "chat.voice",
        category: Category::Chat,
        user_feature: false,
        fields: &[f_default(
            "chat.voice.directive",
            Kind::TextArea,
            super::prompts::VOICE_DIRECTIVE,
        )],
    },
    SectionSpec {
        name: "chat.ocr",
        category: Category::Chat,
        user_feature: true,
        fields: &[
            f("chat.ocr.enabled", Kind::Bool),
            f("chat.ocr.model", Kind::Model(PoolKind::Ocr)),
            f("chat.ocr.max_tokens", Kind::Int),
            f("chat.ocr.ngram_window", Kind::Int),
            f("chat.ocr.max_bytes", Kind::Int),
            f("chat.ocr.max_pages", Kind::Int),
            f("chat.ocr.dpi", Kind::Int),
            f("chat.ocr.max_output_chars", Kind::Int),
            f("chat.ocr.timeout_secs", Kind::Int),
            f("chat.ocr.max_concurrency", Kind::Int),
            f("chat.ocr.auto_min_text_chars_per_page", Kind::Int),
        ],
    },
    SectionSpec {
        name: "chat.compaction",
        category: Category::Chat,
        user_feature: true,
        fields: &[
            f("chat.compaction.enabled", Kind::Bool),
            f("chat.compaction.default_context_window", Kind::Int),
            f("chat.compaction.buffer_ratio", Kind::Float),
            f("chat.compaction.keep_tokens", Kind::Int),
            f("chat.compaction.summary_max_tokens", Kind::Int),
            f_default(
                "chat.compaction.summary_prompt",
                Kind::TextArea,
                super::prompts::SUMMARY_SYSTEM_PROMPT,
            ),
        ],
    },
    SectionSpec {
        name: "chat.turns",
        category: Category::Chat,
        user_feature: true,
        fields: &[f("chat.turns.max_parallel", Kind::Int)],
    },
    SectionSpec {
        name: "chat.loops",
        category: Category::Chat,
        user_feature: true,
        fields: &[f("chat.loops.retries", Kind::Int)],
    },
    SectionSpec {
        name: "chat.s3",
        category: Category::Data,
        user_feature: true,
        fields: &[
            f("chat.s3.enabled", Kind::Bool),
            f("chat.s3.endpoint", Kind::Text),
            f_half("chat.s3.region", Kind::Text),
            f_half("chat.s3.bucket", Kind::Text),
            f_half("chat.s3.key_prefix", Kind::Text),
            f("chat.s3.access_key", Kind::Secret),
            f("chat.s3.secret_key", Kind::Secret),
        ],
    },
    SectionSpec {
        name: "sandbox",
        category: Category::Tools,
        user_feature: true,
        fields: &[
            f("sandbox.enabled", Kind::Bool),
            f("sandbox.runner_url", Kind::Url),
            f("sandbox.timeout_secs", Kind::Int),
            f("sandbox.max_artifact_bytes", Kind::Int),
        ],
    },
    SectionSpec {
        name: "comfyui",
        category: Category::Tools,
        user_feature: true,
        fields: &[
            f("comfyui.enabled", Kind::Bool),
            // Restart-only: the job scheduler polling this URL is a running
            // task, and swapping the URL under it would abandon jobs it has
            // already queued.
            r("comfyui.base_url", Kind::Url),
            // Restart-only for the same reason; /admin/comfyui has a reload
            // button for the common case of adding a workflow.
            r("comfyui.content_dir", Kind::Path),
            f("comfyui.timeout_secs", Kind::Int),
            f("comfyui.queue_poll_interval_ms", Kind::Int),
            f("comfyui.max_concurrent_jobs", Kind::Int),
        ],
    },
    SectionSpec {
        name: "rag",
        category: Category::Data,
        user_feature: true,
        fields: &[
            // Restart-only: stopping the indexer mid-pass could leave a
            // half-written index.
            r("rag.enabled", Kind::Bool),
            // Restart-only twice over: the indexer is a running task, and
            // existing indexes do not move with the directory, so a hot swap
            // would silently orphan every one of them.
            r("rag.data_dir", Kind::Path),
            // Restart-only: the worker pool is sized once, when the indexer
            // starts.
            r("rag.clone_concurrency", Kind::Int),
            // Restart-only: the worker reads the watchdog once, when it
            // starts.
            r("rag.build_timeout_mins", Kind::Int),
        ],
    },
    SectionSpec {
        name: "skills",
        category: Category::Data,
        user_feature: true,
        fields: &[f("skills.enabled", Kind::Bool), f("skills.dir", Kind::Path)],
    },
    SectionSpec {
        name: "typst",
        category: Category::Tools,
        user_feature: true,
        fields: &[
            f("typst.enabled", Kind::Bool),
            f("typst.templates_dir", Kind::Path),
        ],
    },
    SectionSpec {
        name: "geoip",
        category: Category::Tools,
        user_feature: true,
        fields: &[
            f("geoip.enabled", Kind::Bool),
            f("geoip.db_path", Kind::Path),
            f("geoip.update_token", Kind::Secret),
        ],
    },
    SectionSpec {
        name: "usage",
        category: Category::Access,
        user_feature: true,
        fields: &[
            f("usage.enabled", Kind::Bool),
            f("usage.retention_days", Kind::Int),
            f_half("usage.currency", Kind::Text),
        ],
    },
    SectionSpec {
        name: "limits",
        category: Category::Access,
        user_feature: true,
        fields: &[f("limits.enabled", Kind::Bool)],
    },
    SectionSpec {
        name: "agents",
        category: Category::Access,
        user_feature: false,
        fields: &[
            f("agents.max_active_per_user", Kind::Int),
            f("agents.max_active_per_organization", Kind::Int),
        ],
    },
    SectionSpec {
        name: "feedback",
        category: Category::Notifications,
        user_feature: true,
        fields: &[
            f("feedback.enabled", Kind::Bool),
            // Which of the two credential sets below is live. Both stay
            // filled in across a migration; only this decides where a
            // report lands.
            f("feedback.provider", Kind::Choice(&["github", "gitlab"])),
            f_half("feedback.github_owner", Kind::Text),
            f_half("feedback.github_repo", Kind::Text),
            f("feedback.github_token", Kind::Secret),
            f("feedback.github_api_base", Kind::Text),
            f_half("feedback.assets_branch", Kind::Text),
            f_half("feedback.gitlab_url", Kind::Url),
            f_half("feedback.gitlab_project_id", Kind::Text),
            f("feedback.gitlab_token", Kind::Secret),
            f("feedback.labels", Kind::List),
            f("feedback.extraction_model", Kind::Model(PoolKind::Chat)),
            f("feedback.voice_model", Kind::Model(PoolKind::Transcription)),
        ],
    },
    SectionSpec {
        name: "push",
        category: Category::Notifications,
        user_feature: true,
        fields: &[f("push.enabled", Kind::Bool), f("push.contact", Kind::Text)],
    },
    SectionSpec {
        name: "gateway",
        category: Category::Access,
        user_feature: true,
        fields: &[
            f("gateway.token_ttl_days", Kind::Int),
            f("gateway.session_ttl_days", Kind::Int),
            f("gateway.session_absolute_max_days", Kind::Int),
            f("gateway.allow_impersonation", Kind::Bool),
            f("gateway.priority_enabled", Kind::Bool),
            f(
                "gateway.default_priority",
                Kind::Choice(&["low", "medium", "high"]),
            ),
        ],
    },
    SectionSpec {
        name: "metrics",
        category: Category::Access,
        // A scrape endpoint for Prometheus, not something a user opens.
        user_feature: false,
        fields: &[
            f("metrics.enabled", Kind::Bool),
            f("metrics.token", Kind::Secret),
            f("metrics.allowed_ips", Kind::NetworkList),
        ],
    },
];

/// Sections whose fields are stored in the settings rows but edited elsewhere,
/// so `/admin/settings` does not list them: the classification policy is saved
/// together with the levels it refers to at `/admin/classification`.
pub static STORED_SECTIONS: &[SectionSpec] = &[SectionSpec {
    name: "classification",
    category: Category::Access,
    user_feature: false,
    fields: &[
        f("classification.default_level", Kind::Text),
        f(
            "classification.lowering",
            Kind::Choice(&["never", "with_reason"]),
        ),
        f(
            "classification.gate_on_match",
            Kind::Choice(&["ask", "block"]),
        ),
        f("classification.user_override", Kind::Bool),
        f("classification.link_share_max_level", Kind::Text),
        f("classification.unknown_label_level", Kind::Text),
        f("classification.unreadable_level", Kind::Text),
        f(
            "classification.detector_model",
            Kind::Model(PoolKind::SystemOne),
        ),
        f("classification.mode", Kind::Choice(&["monitor", "enforce"])),
        f("classification.output.visible", Kind::Bool),
        f("classification.output.metadata", Kind::Bool),
        f("classification.output.filename", Kind::Bool),
        f("classification.mip_tenant_id", Kind::Text),
    ],
}];

/// Every declared field, flattened.
pub fn all_fields() -> impl Iterator<Item = &'static FieldSpec> {
    SECTIONS
        .iter()
        .chain(STORED_SECTIONS)
        .flat_map(|s| s.fields.iter())
}

/// Look up one field's spec.
/// Whether a section's feature is switched on **in the configuration the
/// gateway is actually running**, or `None` for a section that has no master
/// switch.
///
/// Deliberately reads the effective [`Config`] rather than the stored rows.
/// A missing row is not "off": it means the built-in default applies, and for
/// `chat.compaction`, `usage`, `limits` and `push` that default is *on*. The
/// editor asked the rows directly at first, so on a database with no settings
/// rows yet — a fresh install, or a field just cleared — it drew those toggles
/// as off while the gateway was using them. A control that disagrees with the
/// running system is worse than no control.
///
/// Keeping this next to [`apply`] is the point: both answer "what is in force",
/// and a new section shows up in `every_section_with_a_switch_reports_its_state`
/// if this arm is forgotten.
/// The values currently **in force**, as the editor should display them.
///
/// Built from [`snapshot`] — the inverse of [`apply`] — rather than from the
/// stored rows, because a missing row is not an empty value: it means the
/// built-in default applies. Rendering the raw rows drew every toggle on a
/// fresh database as off, including compaction, usage, limits and push, which
/// default to on and were in fact running. A control that disagrees with the
/// running gateway is worse than no control.
///
/// This also means the editor and [`apply`] agree by construction: both
/// read the same function, so there is no second place for a default to drift.
pub fn effective(config: &Config) -> Settings {
    Settings::from_map(snapshot(config).into_iter().collect())
}

/// Marks that a `restart`-flagged field has been changed and the process has
/// not come back yet.
///
/// A row rather than in-memory state on purpose: the operator who saves the
/// value and the operator who restarts the container are often not the same
/// person, and "is a restart still pending" has to survive the page being
/// closed. Cleared on boot, once the restart has actually happened.
const RESTART_PENDING_KEY: &str = "settings.restart_pending";

/// Record that a saved field only takes effect after a restart.
pub async fn mark_restart_pending(pool: &Pool, fields: &[String]) -> Result<(), DbError> {
    app_settings::set(pool, RESTART_PENDING_KEY, &fields.join(",")).await
}

/// Which `restart`-flagged fields are waiting for one, for the banner the
/// editor shows until the process comes back.
pub async fn restart_pending(pool: &Pool) -> Result<Vec<String>, DbError> {
    Ok(app_settings::get(pool, RESTART_PENDING_KEY)
        .await?
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default())
}

/// Clear the pending-restart marker. Called at boot: the process coming back
/// *is* the restart everything was waiting for.
pub async fn clear_restart_pending(pool: &Pool) -> Result<(), DbError> {
    app_settings::delete(pool, RESTART_PENDING_KEY).await
}

pub fn section_is_enabled(config: &Config, section: &SectionSpec) -> Option<bool> {
    Some(match section.name {
        "chat.prompt" => config.chat.prompt.enabled,
        "chat.ocr" => config.chat.ocr.enabled,
        "chat.compaction" => config.chat.compaction.enabled,
        "chat.s3" => config.chat.s3.is_some(),
        "sandbox" => config.sandbox.is_some(),
        "comfyui" => config.comfyui.is_some(),
        "rag" => config.rag.is_some(),
        "skills" => config.skills.is_some(),
        "typst" => config.typst.is_some(),
        "geoip" => config.geoip.is_some(),
        "usage" => config.usage.enabled,
        "limits" => config.limits.enabled,
        "feedback" => config.feedback.is_some(),
        "push" => config.push.enabled,
        "metrics" => config.metrics.enabled,
        // The `gateway` section is session and token lifetimes — always in force, no
        // master switch to report.
        _ => return None,
    })
}

/// The names of every switchable user-feature section that is currently on.
///
/// This is what the web UI navigates by: a page for a feature the operator
/// turned off should not be in the sidebar, and should say so rather than
/// error when someone opens its URL directly. Names are the section names
/// (`comfyui`, `rag`, `skills`, …) so the UI and `/admin/settings` speak one
/// vocabulary; a section with no master switch is always in force and simply
/// never appears here or in the gating.
pub fn enabled_sections(config: &Config) -> Vec<String> {
    SECTIONS
        .iter()
        .filter(|section| section.user_feature && section_is_enabled(config, section) == Some(true))
        .map(|section| section.name.to_string())
        .collect()
}

pub fn field(key: &str) -> Option<&'static FieldSpec> {
    all_fields().find(|f| f.key == key)
}

// ---------------------------------------------------------------------------
// The loaded values

/// Every settings row, unsealed, keyed by dotted path (no [`PREFIX`]).
///
/// Also records which keys [`apply`] read, which is what
/// `every_declared_field_is_actually_applied` checks the declaration against.
#[derive(Debug, Default)]
pub struct Settings {
    values: HashMap<String, String>,
    /// A `Mutex` rather than a `RefCell` so `Settings` stays `Sync`. It is
    /// held across an `.await` in the `/admin/settings` handler, and a
    /// non-`Sync` value there would make that future non-`Send` — a confusing
    /// error to hit later from an unrelated refactor, for no gain: this is
    /// locked a few dozen times per boot.
    read: std::sync::Mutex<HashSet<&'static str>>,
}

impl Settings {
    /// Build from raw key→value pairs. Keys carry no [`PREFIX`].
    pub fn from_map(values: HashMap<String, String>) -> Self {
        Self {
            values,
            read: Default::default(),
        }
    }

    /// The raw stored text, if any. Marks the key read.
    fn raw(&self, key: &'static str) -> Option<&str> {
        // A poisoned lock here would mean a panic inside `apply`, which cannot
        // happen — but losing the record is not worth propagating either, since
        // it only feeds a test.
        if let Ok(mut read) = self.read.lock() {
            read.insert(key);
        }
        self.values.get(key).map(String::as_str)
    }

    /// The text the editor should display for a field. Does **not** mark the
    /// key read — rendering a control is not the same as a config field
    /// consuming it, and conflating them would let the drift test pass on a
    /// field the gateway ignores.
    ///
    /// Refuses to hand back a [`Kind::Secret`] value, whatever the map holds.
    /// [`effective`] builds its map from [`snapshot`], which resolves secrets
    /// to plaintext so they can be sealed — and that same map is what the
    /// editor renders from. One forgetful `value:` in a control would then put
    /// a live credential in the HTML. Blocking it here makes that impossible
    /// rather than merely unlikely; `secret_is_set` still answers the only
    /// question the editor needs.
    pub fn shown(&self, key: &str) -> Option<&str> {
        if field(key).is_some_and(|f| f.kind == Kind::Secret) {
            return None;
        }
        self.values.get(key).map(String::as_str)
    }

    /// Whether a secret is stored, without revealing it.
    pub fn secret_is_set(&self, key: &str) -> bool {
        self.values.get(key).is_some_and(|v| !v.is_empty())
    }

    fn bool(&self, key: &'static str, default: bool) -> bool {
        match self.raw(key) {
            Some(v) => matches!(v.trim(), "true" | "1" | "yes" | "on"),
            None => default,
        }
    }

    /// Parsed as `i64` and converted, because every integer field in the config
    /// is a different width (`usize`, `u32`, `u64`, `i64`) and none of them
    /// wants a separate accessor. Out-of-range and unparseable both fall back
    /// to the default rather than failing the boot: a settings row is operator
    /// input, and a gateway that refuses to start over one bad number is worse
    /// than one that logs it and uses the value it shipped with.
    fn int<T: TryFrom<i64>>(&self, key: &'static str, default: T) -> T {
        match self.raw(key) {
            Some(raw) => match raw
                .trim()
                .parse::<i64>()
                .ok()
                .and_then(|v| T::try_from(v).ok())
            {
                Some(v) => v,
                None => {
                    tracing::warn!(
                        "settings.{key} is not a usable number ({raw:?}); using the default"
                    );
                    default
                }
            },
            None => default,
        }
    }

    /// Accepts a comma as the decimal separator as well as a dot.
    ///
    /// A `type="number"` input renders `0.7` as `0,7` for a browser in a German
    /// (or French, or Spanish) locale, and this product ships in six languages.
    /// Chrome normalises the submitted value, but relying on every browser to do
    /// that means a locale-dependent silent fallback to the default — the worst
    /// kind of bug to notice, because the form looks like it saved.
    fn float(&self, key: &'static str, default: f64) -> f64 {
        let Some(raw) = self.raw(key) else {
            return default;
        };
        match raw.trim().replace(',', ".").parse::<f64>() {
            Ok(v) => v,
            Err(_) => {
                tracing::warn!("settings.{key} is not a number ({raw:?}); using the default");
                default
            }
        }
    }

    /// Trimmed, with empty treated as absent — a cleared form field means "no
    /// value", not "the empty string".
    fn text(&self, key: &'static str) -> Option<String> {
        self.raw(key)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    }

    fn text_or(&self, key: &'static str, default: &str) -> String {
        self.text(key).unwrap_or_else(|| default.to_owned())
    }

    fn path_or(&self, key: &'static str, default: PathBuf) -> PathBuf {
        self.text(key).map(PathBuf::from).unwrap_or(default)
    }

    fn list(&self, key: &'static str, default: Vec<String>) -> Vec<String> {
        match self.raw(key) {
            Some(raw) => serde_json::from_str(raw).unwrap_or(default),
            None => default,
        }
    }
}

// ---------------------------------------------------------------------------
// Applying

/// Overwrite the twelve settings-owned blocks of `config` from the database.
///
/// Everything else in `config` — the listen address, the database path, the
/// public URL fallback, the upstream topology — is left as it was.
pub fn apply(settings: &Settings, config: &mut Config) {
    config.chat = ChatConfig {
        prompt: prompt(settings),
        welcome: welcome(settings),
        voice: voice(settings),
        ocr: ocr(settings),
        compaction: compaction(settings),
        turns: turns(settings),
        loops: loops(settings),
        s3: settings
            .bool("chat.s3.enabled", false)
            .then(|| s3(settings)),
    };
    config.sandbox = settings
        .bool("sandbox.enabled", false)
        .then(|| sandbox(settings));
    config.comfyui = settings
        .bool("comfyui.enabled", false)
        .then(|| comfyui(settings));
    config.rag = settings.bool("rag.enabled", true).then(|| rag(settings));
    config.skills = settings
        .bool("skills.enabled", false)
        .then(|| skills(settings));
    config.typst = settings
        .bool("typst.enabled", false)
        .then(|| typst(settings));
    config.geoip = settings
        .bool("geoip.enabled", false)
        .then(|| geoip(settings));
    config.usage = usage(settings);
    config.limits = LimitsConfig {
        enabled: settings.bool("limits.enabled", true),
    };
    config.agents = AgentsConfig {
        max_active_per_user: settings.int("agents.max_active_per_user", 4),
        max_active_per_organization: settings.int("agents.max_active_per_organization", 4),
    };
    config.classification = ClassificationConfig {
        default_level: settings.text_or("classification.default_level", ""),
        lowering: Lowering::parse(&settings.text_or("classification.lowering", "never")),
        gate_on_match: GateOnMatch::parse(&settings.text_or("classification.gate_on_match", "ask")),
        user_override: settings.bool("classification.user_override", true),
        link_share_max_level: settings.text_or("classification.link_share_max_level", ""),
        unknown_label_level: settings.text_or("classification.unknown_label_level", ""),
        unreadable_level: settings.text_or("classification.unreadable_level", ""),
        detector_model: settings.text_or("classification.detector_model", ""),
        mode: ClassificationMode::parse(&settings.text_or("classification.mode", "enforce")),
        mip_tenant_id: settings.text_or("classification.mip_tenant_id", ""),
        output: OutputMarking {
            visible: settings.bool("classification.output.visible", false),
            metadata: settings.bool("classification.output.metadata", false),
            filename: settings.bool("classification.output.filename", false),
        },
    };
    config.feedback = settings
        .bool("feedback.enabled", false)
        .then(|| feedback(settings));
    config.push = push(settings);
    config.metrics = MetricsConfig {
        enabled: settings.bool("metrics.enabled", false),
        token: settings.text("metrics.token"),
        allowed_ips: allowed_ips(settings),
    };

    // Field-by-field, not `config.gateway = …` like the blocks above: the
    // public URL fallback comes from the environment and replacing the struct
    // would erase it.
    // Missing rows fall back to the *built-in* defaults, not to whatever is
    // currently in memory — same as every block above, and what the editor's
    // clear button promises ("the built-in default applies again").
    let d = GatewayConfig::default();
    let g = &mut config.gateway;
    g.token_ttl_days = settings.int("gateway.token_ttl_days", d.token_ttl_days);
    g.session_ttl_days = settings.int("gateway.session_ttl_days", d.session_ttl_days);
    g.session_absolute_max_days = settings.int(
        "gateway.session_absolute_max_days",
        d.session_absolute_max_days,
    );
    g.priority_enabled = settings.bool("gateway.priority_enabled", false);
    g.default_priority = serde_json::from_value(serde_json::Value::String(
        settings.text_or("gateway.default_priority", "medium"),
    ))
    .unwrap_or_default();
    g.allow_impersonation = settings.bool("gateway.allow_impersonation", d.allow_impersonation);
}

fn prompt(s: &Settings) -> PromptConfig {
    let d = PromptConfig::default();
    PromptConfig {
        enabled: s.bool("chat.prompt.enabled", d.enabled),
        text: s.text_or("chat.prompt.text", ""),
    }
}

/// A missing welcome row falls back to the built-in text, but an explicitly
/// stored empty value stays empty: clearing the field is how an operator turns
/// the welcome off. `text_or` would treat both as absent, which is why this
/// one reads the raw row.
fn welcome(s: &Settings) -> String {
    match s.raw("chat.welcome.text") {
        Some(value) => value.trim().to_owned(),
        None => super::prompts::WELCOME_TEXT.to_owned(),
    }
}

fn voice(s: &Settings) -> VoiceConfig {
    VoiceConfig {
        directive: s.text_or("chat.voice.directive", ""),
    }
}

fn ocr(s: &Settings) -> OcrConfig {
    let d = OcrConfig::default();
    OcrConfig {
        enabled: s.bool("chat.ocr.enabled", d.enabled),
        model: s.text("chat.ocr.model"),
        max_tokens: s.int("chat.ocr.max_tokens", d.max_tokens),
        ngram_window: s.int("chat.ocr.ngram_window", d.ngram_window),
        max_bytes: s.int("chat.ocr.max_bytes", d.max_bytes),
        max_pages: s.int("chat.ocr.max_pages", d.max_pages),
        dpi: s.int("chat.ocr.dpi", d.dpi),
        max_output_chars: s.int("chat.ocr.max_output_chars", d.max_output_chars),
        timeout_secs: s.int("chat.ocr.timeout_secs", d.timeout_secs),
        max_concurrency: s.int("chat.ocr.max_concurrency", d.max_concurrency),
        auto_min_text_chars_per_page: s.int(
            "chat.ocr.auto_min_text_chars_per_page",
            d.auto_min_text_chars_per_page,
        ),
    }
}

fn turns(s: &Settings) -> TurnsConfig {
    let d = TurnsConfig::default();
    TurnsConfig {
        max_parallel: s.int("chat.turns.max_parallel", d.max_parallel),
    }
}

fn loops(s: &Settings) -> LoopsConfig {
    let d = LoopsConfig::default();
    LoopsConfig {
        retries: s.int("chat.loops.retries", d.retries),
    }
}

fn compaction(s: &Settings) -> CompactionConfig {
    let d = CompactionConfig::default();
    CompactionConfig {
        enabled: s.bool("chat.compaction.enabled", d.enabled),
        default_context_window: s.int(
            "chat.compaction.default_context_window",
            d.default_context_window,
        ),
        buffer_ratio: s.float("chat.compaction.buffer_ratio", d.buffer_ratio),
        keep_tokens: s.int("chat.compaction.keep_tokens", d.keep_tokens),
        summary_max_tokens: s.int("chat.compaction.summary_max_tokens", d.summary_max_tokens),
        summary_prompt: s.text_or("chat.compaction.summary_prompt", ""),
    }
}

fn s3(s: &Settings) -> S3Config {
    S3Config {
        endpoint: s.text_or("chat.s3.endpoint", ""),
        region: s.text_or("chat.s3.region", ""),
        bucket: s.text_or("chat.s3.bucket", ""),
        key_prefix: s.text_or("chat.s3.key_prefix", "chat-attachments"),
        access_key: s.text("chat.s3.access_key"),
        secret_key: s.text("chat.s3.secret_key"),
    }
}

fn sandbox(s: &Settings) -> SandboxConfig {
    SandboxConfig {
        enabled: true,
        runner_url: s.text_or("sandbox.runner_url", ""),
        timeout_secs: s.int("sandbox.timeout_secs", 120),
        max_artifact_bytes: s.int("sandbox.max_artifact_bytes", 25 * 1024 * 1024),
    }
}

fn comfyui(s: &Settings) -> ComfyuiConfig {
    ComfyuiConfig {
        enabled: true,
        base_url: s.text_or("comfyui.base_url", ""),
        content_dir: s.path_or(
            "comfyui.content_dir",
            PathBuf::from("data/comfyui-workflows"),
        ),
        timeout_secs: s.int("comfyui.timeout_secs", 600),
        queue_poll_interval_ms: s.int("comfyui.queue_poll_interval_ms", 500),
        max_concurrent_jobs: s.int("comfyui.max_concurrent_jobs", 1),
    }
}

fn rag(s: &Settings) -> RagConfig {
    let d = RagConfig::default();
    RagConfig {
        data_dir: s.path_or("rag.data_dir", d.data_dir),
        clone_concurrency: s.int("rag.clone_concurrency", d.clone_concurrency),
        build_timeout_mins: s.int("rag.build_timeout_mins", d.build_timeout_mins),
    }
}

fn skills(s: &Settings) -> SkillsConfig {
    SkillsConfig {
        dir: s.path_or("skills.dir", SkillsConfig::default().dir),
    }
}

fn typst(s: &Settings) -> TypstConfig {
    TypstConfig {
        templates_dir: s.path_or("typst.templates_dir", PathBuf::from("data/typst-templates")),
    }
}

fn geoip(s: &Settings) -> GeoipConfig {
    GeoipConfig {
        db_path: s.path_or(
            "geoip.db_path",
            PathBuf::from("data/ip2location/IP2LOCATION-LITE-DB11.BIN"),
        ),
        update_token: s.text("geoip.update_token"),
    }
}

fn usage(s: &Settings) -> UsageConfig {
    let d = UsageConfig::default();
    UsageConfig {
        enabled: s.bool("usage.enabled", d.enabled),
        retention_days: s.int("usage.retention_days", d.retention_days),
        currency: s.text_or("usage.currency", &d.currency),
    }
}

fn feedback(s: &Settings) -> FeedbackConfig {
    FeedbackConfig {
        provider: s.text_or("feedback.provider", "github"),
        github_owner: s.text_or("feedback.github_owner", ""),
        github_repo: s.text_or("feedback.github_repo", ""),
        github_token: s.text("feedback.github_token"),
        github_api_base: s.text_or("feedback.github_api_base", "https://api.github.com"),
        labels: s.list("feedback.labels", vec!["feedback".to_string()]),
        assets_branch: s.text_or("feedback.assets_branch", "feedback-assets"),
        extraction_model: s.text("feedback.extraction_model"),
        voice_model: s.text("feedback.voice_model"),
        gitlab_url: s.text_or("feedback.gitlab_url", "https://gitlab.com"),
        gitlab_project_id: s.text_or("feedback.gitlab_project_id", ""),
        gitlab_token: s.text("feedback.gitlab_token"),
    }
}

/// Parsed here, once per apply, so an unreadable row is reported once rather
/// than on every scrape — and refuses every scrape rather than vanishing.
fn allowed_ips(s: &Settings) -> AllowedIps {
    let Some(stored) = s.raw("metrics.allowed_ips") else {
        return AllowedIps::default();
    };
    if stored.trim().is_empty() {
        return AllowedIps::default();
    }
    let unreadable = |why: String| {
        tracing::error!(
            "settings.metrics.allowed_ips is unreadable ({why}); GET /metrics refuses every \
             scrape until the Prometheus metrics card is saved again at /admin/settings"
        );
        AllowedIps::Unreadable {
            stored: stored.to_owned(),
        }
    };
    let entries: Vec<String> = match serde_json::from_str(stored) {
        Ok(entries) => entries,
        Err(err) => return unreadable(format!("not a JSON list: {err}")),
    };
    match IpNetworks::from_entries(entries.iter().map(String::as_str)) {
        Ok(networks) => AllowedIps::Listed { entries, networks },
        Err(err) => unreadable(err.to_string()),
    }
}

fn push(s: &Settings) -> PushConfig {
    let d = PushConfig::default();
    PushConfig {
        enabled: s.bool("push.enabled", d.enabled),
        contact: s.text_or("push.contact", &d.contact),
    }
}

// ---------------------------------------------------------------------------
// Storage

/// Read every settings row, unsealing the secrets.
pub async fn load(pool: &Pool, crypto: &Crypto) -> Result<Settings, DbError> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM app_settings WHERE key LIKE ?")
            .bind(format!("{PREFIX}%"))
            .fetch_all(pool)
            .await?;

    let mut values = HashMap::with_capacity(rows.len());
    for (key, value) in rows {
        let Some(key) = key.strip_prefix(PREFIX) else {
            continue;
        };
        // The import marker shares the namespace but is not a field.
        if field(key).is_none() {
            continue;
        }
        let value = match field(key).map(|f| f.kind) {
            Some(Kind::Secret) => match crypto.open_from_string(&value) {
                Some(plain) => plain,
                None => {
                    // Almost always the at-rest key changing. Treat it as unset
                    // — the editor then shows "not set" and the operator can
                    // re-enter it — but say so, because a silently vanished
                    // credential is a bad morning.
                    tracing::error!(
                        "settings.{key} could not be decrypted (AIPLANE_ENCRYPTION_KEY or \
                         AIPLANE_SESSION_KEY changed?); treating it as unset"
                    );
                    continue;
                }
            },
            _ => value,
        };
        values.insert(key.to_owned(), value);
    }
    Ok(Settings::from_map(values))
}

/// Write field values, sealing the secrets. Keys carry no [`PREFIX`], and one
/// that names no declared field is refused rather than stored — an unknown key
/// can only be a typo or a stale form, and a row nothing reads is invisible.
pub async fn store(
    pool: &Pool,
    crypto: &Crypto,
    pairs: &[(String, String)],
) -> Result<(), DbError> {
    for (key, value) in pairs {
        let Some(spec) = field(key) else {
            tracing::warn!("refusing to store unknown setting {key:?}");
            continue;
        };
        let row_key = format!("{PREFIX}{key}");
        if value.is_empty() && spec.kind == Kind::Secret {
            // An empty secret submission means "leave it alone" — the editor
            // never renders the stored value, so it cannot round-trip one. It
            // is the clear button that deletes.
            continue;
        }
        let stored = match spec.kind {
            Kind::Secret => crypto.seal_to_string(value)?,
            _ => value.clone(),
        };
        app_settings::set(pool, &row_key, &stored).await?;
    }
    Ok(())
}

/// Delete one field's row, so it falls back to its built-in default.
pub async fn clear(pool: &Pool, key: &str) -> Result<(), DbError> {
    app_settings::delete(pool, &format!("{PREFIX}{key}")).await
}

// ---------------------------------------------------------------------------
// Initial settings from the deployment
// ---------------------------------------------------------------------------

/// Why an initial-settings file was refused before anything was seeded.
///
/// Messages name the offending key but never its value: a file can carry
/// secrets, and a startup error is exactly the kind of line that gets pasted
/// into a ticket.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InitialSettingsError {
    #[error("invalid JSON: {0}")]
    InvalidJson(String),
    #[error("the top-level value must be a JSON object")]
    NotAnObject,
    #[error("unknown settings key `{0}`")]
    UnknownKey(String),
    #[error("settings key `{key}` must be a string, boolean or number")]
    UnsupportedValueType { key: String },
    #[error("settings key `{key}` must be \"true\" or \"false\"")]
    InvalidBool { key: String },
    #[error("settings key `{key}` must not be empty")]
    EmptySecret { key: String },
    #[error("settings key `{key}` is invalid: {reason}")]
    InvalidValue { key: String, reason: &'static str },
}

/// What [`seed`] did, key by key.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SeedReport {
    /// Keys whose setting was (re)written from the initial-settings file.
    pub written: Vec<String>,
    /// Keys left alone: the file value was already seeded, or an existing
    /// setting was kept on the first seed.
    pub skipped: Vec<String>,
}

/// Parse and validate an initial-settings file's contents.
///
/// The file is a JSON object keyed by declared field keys (no [`PREFIX`]).
/// Values may be strings, booleans or numbers and are converted to their
/// text form (`true` → `"true"`, `3` → `"3"`); any other JSON type is
/// refused, as is a key naming no declared field. Validation then mirrors
/// the settings editor's save: a [`Kind::Bool`] must be `"true"` or
/// `"false"`, a [`Kind::Secret`] must be non-empty, and every other kind
/// goes through [`FieldSpec::check`] so the normalized result is what
/// [`seed`] stores. All-or-nothing: the first problem aborts the whole
/// file, and error messages carry the key but never the value.
pub fn parse_initial_settings(json: &str) -> Result<Vec<(String, String)>, InitialSettingsError> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| InitialSettingsError::InvalidJson(e.to_string()))?;
    let serde_json::Value::Object(object) = value else {
        return Err(InitialSettingsError::NotAnObject);
    };

    let mut entries = Vec::with_capacity(object.len());
    for (key, value) in object {
        let Some(spec) = field(&key) else {
            return Err(InitialSettingsError::UnknownKey(key));
        };
        let text = match &value {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => {
                return Err(InitialSettingsError::UnsupportedValueType { key });
            }
        };
        let normalized = match spec.kind {
            Kind::Bool => {
                if text == "true" || text == "false" {
                    text
                } else {
                    return Err(InitialSettingsError::InvalidBool { key });
                }
            }
            Kind::Secret => {
                if text.is_empty() {
                    return Err(InitialSettingsError::EmptySecret { key });
                }
                text
            }
            _ => spec
                .check(&text)
                .map_err(|invalid| InitialSettingsError::InvalidValue {
                    key: key.clone(),
                    reason: invalid_reason(&invalid),
                })?,
        };
        entries.push((key, normalized));
    }
    Ok(entries)
}

/// The static reason [`FieldSpec::check`] refused a value, without quoting
/// the value itself — a refused network entry is the value's own text, and
/// an initial-settings error must never echo what it was handed.
fn invalid_reason(invalid: &Invalid) -> &'static str {
    match invalid {
        Invalid::NotWholeNumber => "not a whole number",
        Invalid::Negative => "must not be negative",
        Invalid::NotNumber => "not a number",
        Invalid::NotChoice => "not one of the allowed choices",
        Invalid::NotIpNetwork(_) => "contains an entry that is not an IP address or CIDR network",
        Invalid::NotHttpUrl => "not an absolute http or https URL",
    }
}

/// The marker row recording what the deployment last seeded for `key`:
/// `settings.seed:<key>`. The `seed:` segment is not a declared field, so
/// [`load`] skips these rows.
/// Whether an operator, not a seed, stored this key or any other field of
/// its section: a stored row without a seed marker.
async fn operator_configured(pool: &Pool, key: &str) -> Result<bool, DbError> {
    let siblings: Vec<&str> = SECTIONS
        .iter()
        .find(|section| section.fields.iter().any(|f| f.key == key))
        .map(|section| section.fields.iter().map(|f| f.key).collect())
        .unwrap_or_else(|| vec![key]);
    for sibling in siblings {
        if app_settings::get(pool, &format!("{PREFIX}{sibling}"))
            .await?
            .is_some()
            && app_settings::get(pool, &seed_marker_key(sibling))
                .await?
                .is_none()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn seed_marker_key(key: &str) -> String {
    format!("{PREFIX}seed:{key}")
}

/// Record `value` as the last-seeded value for `key`, sealing it first for
/// a secret — a marker must never hold a secret (or a hash of one) in the
/// clear either.
async fn write_seed_marker(
    pool: &Pool,
    crypto: &Crypto,
    key: &str,
    value: &str,
) -> Result<(), DbError> {
    let stored = match field(key).map(|f| f.kind) {
        Some(Kind::Secret) => crypto.seal_to_string(value)?,
        _ => value.to_owned(),
    };
    app_settings::set(pool, &seed_marker_key(key), &stored).await
}

/// Seed already-validated `(key, normalized value)` pairs from
/// [`parse_initial_settings`] into the settings rows.
///
/// A marker row (`settings.seed:<key>`) remembers the value the deployment
/// last seeded, which is what keeps this from fighting the administrator:
///
/// - No marker and no setting: store the value and write the marker.
/// - No marker but a setting already stored (an older install, or an admin
///   who got there first): keep the setting, write the marker. Upgrading
///   must never overwrite what an operator configured. This holds for the
///   whole section: once an operator has stored any field of a section
///   themselves, unmarked keys of that section are not filled in either, as
///   a half-seeded group (an admin's S3 endpoint with the chart's region,
///   say) would be a configuration nobody chose.
/// - Marker equal to the file's value: do nothing. Whatever the admin has
///   since changed — or cleared — stands.
/// - Marker different, including a secret marker that can no longer be
///   opened: the deployment changed its mind on purpose, so store the new
///   value and update the marker.
///
/// Secrets are sealed exactly as [`store`] seals them, and their markers
/// are sealed too. Logs name keys only, never values.
pub async fn seed(
    pool: &Pool,
    crypto: &Crypto,
    entries: &[(String, String)],
) -> Result<SeedReport, DbError> {
    let mut report = SeedReport::default();
    for (key, value) in entries {
        let Some(spec) = field(key) else {
            tracing::warn!(key = %key, "refusing to seed an unknown setting");
            report.skipped.push(key.clone());
            continue;
        };

        let write_setting = match app_settings::get(pool, &seed_marker_key(key)).await? {
            None => {
                if operator_configured(pool, key).await? {
                    write_seed_marker(pool, crypto, key, value).await?;
                    report.skipped.push(key.clone());
                    false
                } else {
                    true
                }
            }
            Some(raw) => {
                let seeded = if spec.kind == Kind::Secret {
                    crypto.open_from_string(&raw)
                } else {
                    Some(raw)
                };
                if seeded.as_deref() == Some(value.as_str()) {
                    report.skipped.push(key.clone());
                    false
                } else {
                    // A different seeded value — or a secret marker that
                    // cannot be opened counts as different.
                    true
                }
            }
        };
        if !write_setting {
            continue;
        }

        store(pool, crypto, &[(key.clone(), value.clone())]).await?;
        write_seed_marker(pool, crypto, key, value).await?;
        tracing::info!(key = %key, "seeded initial setting");
        report.written.push(key.clone());
    }
    tracing::info!(
        written = report.written.len(),
        skipped = report.skipped.len(),
        "seeded initial settings"
    );
    Ok(report)
}

/// Every field's current value, as text, taken from `config`.
///
/// The inverse of [`apply`], and what [`effective`] renders the editor from.
/// Public so a fixture can write a `Config` it built in memory into the rows
/// the editor then saves over — without it, the first save in the editor
/// re-applies onto built-in defaults and silently drops everything the fixture
/// had configured.
/// Written as a flat match on the key rather than as twelve serializers so
/// that the declaration in [`SECTIONS`] stays the only list of fields — an
/// entry with no arm here fails `every_declared_field_is_snapshotted`.
pub fn snapshot(c: &Config) -> Vec<(String, String)> {
    let ocr = &c.chat.ocr;
    let comp = &c.chat.compaction;
    let s3 = c.chat.s3.as_ref();
    let sb = c.sandbox.as_ref();
    let cf = c.comfyui.as_ref();
    let rag = c.rag.as_ref();
    let sk = c.skills.as_ref();
    let ty = c.typst.as_ref();
    let gi = c.geoip.as_ref();
    let fb = c.feedback.as_ref();

    let mut out: Vec<(String, String)> = Vec::new();
    let mut put = |key: &str, value: String| out.push((key.to_owned(), value));

    put("chat.prompt.enabled", c.chat.prompt.enabled.to_string());
    put("chat.prompt.text", c.chat.prompt.text.clone());
    put("chat.welcome.text", c.chat.welcome.clone());
    put("chat.voice.directive", c.chat.voice.directive.clone());

    put("chat.ocr.enabled", ocr.enabled.to_string());
    put("chat.ocr.model", ocr.model.clone().unwrap_or_default());
    put("chat.ocr.max_tokens", ocr.max_tokens.to_string());
    put("chat.ocr.ngram_window", ocr.ngram_window.to_string());
    put("chat.ocr.max_bytes", ocr.max_bytes.to_string());
    put("chat.ocr.max_pages", ocr.max_pages.to_string());
    put("chat.ocr.dpi", ocr.dpi.to_string());
    put(
        "chat.ocr.max_output_chars",
        ocr.max_output_chars.to_string(),
    );
    put("chat.ocr.timeout_secs", ocr.timeout_secs.to_string());
    put("chat.ocr.max_concurrency", ocr.max_concurrency.to_string());
    put(
        "chat.ocr.auto_min_text_chars_per_page",
        ocr.auto_min_text_chars_per_page.to_string(),
    );

    put("chat.compaction.enabled", comp.enabled.to_string());
    put(
        "chat.compaction.default_context_window",
        comp.default_context_window.to_string(),
    );
    put(
        "chat.compaction.buffer_ratio",
        comp.buffer_ratio.to_string(),
    );
    put("chat.compaction.keep_tokens", comp.keep_tokens.to_string());
    put(
        "chat.compaction.summary_max_tokens",
        comp.summary_max_tokens.to_string(),
    );
    put(
        "chat.compaction.summary_prompt",
        comp.summary_prompt.clone(),
    );

    put(
        "chat.turns.max_parallel",
        c.chat.turns.max_parallel.to_string(),
    );
    put("chat.loops.retries", c.chat.loops.retries.to_string());

    put("chat.s3.enabled", s3.is_some().to_string());
    put("chat.s3.endpoint", opt(s3.map(|v| v.endpoint.clone())));
    put("chat.s3.region", opt(s3.map(|v| v.region.clone())));
    put("chat.s3.bucket", opt(s3.map(|v| v.bucket.clone())));
    put("chat.s3.key_prefix", opt(s3.map(|v| v.key_prefix.clone())));
    put("chat.s3.access_key", opt(s3.and_then(|v| v.access_key())));
    put("chat.s3.secret_key", opt(s3.and_then(|v| v.secret_key())));

    put("sandbox.enabled", sb.is_some_and(|v| v.enabled).to_string());
    put("sandbox.runner_url", opt(sb.map(|v| v.runner_url.clone())));
    put("sandbox.timeout_secs", num(sb.map(|v| v.timeout_secs), 120));
    put(
        "sandbox.max_artifact_bytes",
        num(sb.map(|v| v.max_artifact_bytes), 25 * 1024 * 1024),
    );

    put("comfyui.enabled", cf.is_some_and(|v| v.enabled).to_string());
    put("comfyui.base_url", opt(cf.map(|v| v.base_url.clone())));
    put(
        "comfyui.content_dir",
        path(cf.map(|v| v.content_dir.clone())),
    );
    put("comfyui.timeout_secs", num(cf.map(|v| v.timeout_secs), 600));
    put(
        "comfyui.queue_poll_interval_ms",
        num(cf.map(|v| v.queue_poll_interval_ms), 500),
    );
    put(
        "comfyui.max_concurrent_jobs",
        num(cf.map(|v| v.max_concurrent_jobs as u64), 1),
    );

    // An unset RAG block means "run with defaults", not "off".
    put("rag.enabled", "true".into());
    let rag_default = RagConfig::default();
    put(
        "rag.data_dir",
        path(Some(
            rag.map(|v| v.data_dir.clone())
                .unwrap_or(rag_default.data_dir),
        )),
    );
    put(
        "rag.clone_concurrency",
        num(
            Some(
                rag.map(|v| v.clone_concurrency)
                    .unwrap_or(rag_default.clone_concurrency) as u64,
            ),
            4,
        ),
    );
    put(
        "rag.build_timeout_mins",
        num(
            Some(
                rag.map(|v| v.build_timeout_mins)
                    .unwrap_or(rag_default.build_timeout_mins) as u64,
            ),
            360,
        ),
    );

    put("skills.enabled", sk.is_some().to_string());
    put(
        "skills.dir",
        path(Some(
            sk.map(|v| v.dir.clone())
                .unwrap_or(SkillsConfig::default().dir),
        )),
    );

    put("typst.enabled", ty.is_some().to_string());
    put(
        "typst.templates_dir",
        path(ty.map(|v| v.templates_dir.clone())),
    );

    put("geoip.enabled", gi.is_some().to_string());
    put("geoip.db_path", path(gi.map(|v| v.db_path.clone())));
    put("geoip.update_token", opt(gi.and_then(|v| v.update_token())));

    put("usage.enabled", c.usage.enabled.to_string());
    put("usage.retention_days", c.usage.retention_days.to_string());
    put("usage.currency", c.usage.currency.clone());

    put("limits.enabled", c.limits.enabled.to_string());
    put(
        "agents.max_active_per_user",
        c.agents.max_active_per_user.to_string(),
    );

    put(
        "agents.max_active_per_organization",
        c.agents.max_active_per_organization.to_string(),
    );

    let cl = &c.classification;
    put("classification.default_level", cl.default_level.clone());
    put("classification.lowering", cl.lowering.as_str().to_string());
    put(
        "classification.gate_on_match",
        cl.gate_on_match.as_str().to_string(),
    );
    put("classification.user_override", cl.user_override.to_string());
    put(
        "classification.link_share_max_level",
        cl.link_share_max_level.clone(),
    );
    put(
        "classification.unknown_label_level",
        cl.unknown_label_level.clone(),
    );
    put(
        "classification.unreadable_level",
        cl.unreadable_level.clone(),
    );
    put("classification.detector_model", cl.detector_model.clone());
    put("classification.mode", cl.mode.as_str().to_string());
    put(
        "classification.output.visible",
        cl.output.visible.to_string(),
    );
    put(
        "classification.output.metadata",
        cl.output.metadata.to_string(),
    );
    put(
        "classification.output.filename",
        cl.output.filename.to_string(),
    );
    put("classification.mip_tenant_id", cl.mip_tenant_id.clone());

    put("feedback.enabled", fb.is_some().to_string());
    put(
        "feedback.provider",
        fb.map(|v| v.provider().as_str())
            .unwrap_or("github")
            .to_string(),
    );
    put(
        "feedback.github_owner",
        opt(fb.map(|v| v.github_owner.clone())),
    );
    put(
        "feedback.github_repo",
        opt(fb.map(|v| v.github_repo.clone())),
    );
    put(
        "feedback.github_token",
        opt(fb.and_then(|v| v.github_token())),
    );
    put(
        "feedback.github_api_base",
        opt(fb.map(|v| v.github_api_base.clone())),
    );
    put(
        "feedback.labels",
        serde_json::to_string(
            &fb.map(|v| v.labels.clone())
                .unwrap_or_else(|| vec!["feedback".to_string()]),
        )
        .unwrap_or_else(|_| "[]".into()),
    );
    put(
        "feedback.assets_branch",
        opt(fb.map(|v| v.assets_branch.clone())),
    );
    put(
        "feedback.extraction_model",
        opt(fb.and_then(|v| v.extraction_model.clone())),
    );
    put(
        "feedback.voice_model",
        opt(fb.and_then(|v| v.voice_model.clone())),
    );
    put(
        "feedback.gitlab_url",
        fb.map(|v| v.gitlab_url.clone())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| "https://gitlab.com".to_string()),
    );
    put(
        "feedback.gitlab_project_id",
        opt(fb.map(|v| v.gitlab_project_id.clone())),
    );
    put(
        "feedback.gitlab_token",
        opt(fb.and_then(|v| v.gitlab_token())),
    );

    put("push.enabled", c.push.enabled.to_string());
    put("push.contact", c.push.contact.clone());

    put("metrics.enabled", c.metrics.enabled.to_string());
    put("metrics.token", opt(c.metrics.token.clone()));
    put(
        "metrics.allowed_ips",
        match &c.metrics.allowed_ips {
            AllowedIps::Listed { entries, .. } => {
                serde_json::to_string(entries).unwrap_or_else(|_| "[]".into())
            }
            AllowedIps::Unreadable { stored } => stored.clone(),
        },
    );

    put(
        "gateway.token_ttl_days",
        c.gateway.token_ttl_days.to_string(),
    );
    put(
        "gateway.session_ttl_days",
        c.gateway.session_ttl_days.to_string(),
    );
    put(
        "gateway.session_absolute_max_days",
        c.gateway.session_absolute_max_days.to_string(),
    );
    put(
        "gateway.allow_impersonation",
        c.gateway.allow_impersonation.to_string(),
    );

    put(
        "gateway.priority_enabled",
        c.gateway.priority_enabled.to_string(),
    );
    put(
        "gateway.default_priority",
        c.gateway.default_priority.as_str().into(),
    );
    out
}

fn opt(v: Option<String>) -> String {
    v.unwrap_or_default()
}

fn num(v: Option<u64>, default: u64) -> String {
    v.unwrap_or(default).to_string()
}

fn path(v: Option<PathBuf>) -> String {
    v.map(|p| p.display().to_string()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_of(pairs: &[(&str, &str)]) -> Settings {
        Settings::from_map(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        )
    }

    #[test]
    fn chat_prompt_round_trips_and_ships_enabled() {
        let mut config = Config::default();
        assert!(config.chat.prompt.enabled);
        assert!(config.chat.prompt.text.is_empty());
        apply(
            &settings_of(&[
                ("chat.prompt.enabled", "true"),
                ("chat.prompt.text", "Answer in plain German."),
            ]),
            &mut config,
        );
        assert!(config.chat.prompt.enabled);
        assert_eq!(config.chat.prompt.text, "Answer in plain German.");
        assert_eq!(
            snapshot(&config)
                .into_iter()
                .find(|(k, _)| k == "chat.prompt.text")
                .map(|(_, v)| v),
            Some("Answer in plain German.".to_owned())
        );

        let mut off = Config::default();
        apply(&settings_of(&[("chat.prompt.enabled", "true")]), &mut off);
        assert!(off.chat.prompt.enabled);
        assert!(off.chat.prompt.text.is_empty());

        let mut cleared = Config::default();
        apply(
            &settings_of(&[("chat.prompt.enabled", "true"), ("chat.prompt.text", "   ")]),
            &mut cleared,
        );
        assert!(
            cleared.chat.prompt.text.is_empty(),
            "whitespace is not a prompt"
        );
    }

    #[test]
    fn welcome_settings_round_trip() {
        let mut config = Config::default();
        assert!(config.chat.welcome.is_empty());

        // No stored row: the built-in welcome ships with the gateway.
        let mut unset = Config::default();
        apply(&settings_of(&[]), &mut unset);
        assert_eq!(
            unset.chat.welcome,
            crate::server::prompts::WELCOME_TEXT,
            "an untouched gateway still shows a welcome"
        );

        apply(
            &settings_of(&[("chat.welcome.text", "Willkommen bei uns.")]),
            &mut config,
        );
        assert_eq!(config.chat.welcome, "Willkommen bei uns.");

        assert_eq!(
            snapshot(&config)
                .into_iter()
                .find(|(k, _)| k == "chat.welcome.text")
                .map(|(_, v)| v)
                .as_deref(),
            Some("Willkommen bei uns.")
        );

        let mut cleared = Config::default();
        apply(&settings_of(&[("chat.welcome.text", "   ")]), &mut cleared);
        assert!(
            cleared.chat.welcome.is_empty(),
            "whitespace is not a welcome text"
        );
    }

    #[test]
    fn classification_settings_round_trip_and_default_to_the_safe_choice() {
        let mut unset = Config::default();
        apply(&settings_of(&[]), &mut unset);
        assert_eq!(unset.classification.lowering, Lowering::Never);
        assert_eq!(unset.classification.gate_on_match, GateOnMatch::Ask);
        assert_eq!(unset.classification.mode, ClassificationMode::Enforce);
        assert!(unset.classification.user_override);
        assert!(unset.classification.default_level.is_empty());

        let mut config = Config::default();
        apply(
            &settings_of(&[
                ("classification.default_level", "internal"),
                ("classification.lowering", "with_reason"),
                ("classification.gate_on_match", "block"),
                ("classification.user_override", "false"),
                ("classification.detector_model", "guard"),
                ("classification.mode", "monitor"),
                ("classification.output.filename", "true"),
                (
                    "classification.mip_tenant_id",
                    "72f988bf-86f1-41af-91ab-2d7cd011db47",
                ),
            ]),
            &mut config,
        );
        assert_eq!(config.classification.lowering, Lowering::WithReason);
        assert_eq!(config.classification.mode, ClassificationMode::Monitor);
        assert_eq!(
            config.classification.mip_tenant_id,
            "72f988bf-86f1-41af-91ab-2d7cd011db47"
        );
        assert!(config.classification.output.filename);
        for (key, expected) in [
            ("classification.default_level", "internal"),
            ("classification.lowering", "with_reason"),
            ("classification.gate_on_match", "block"),
            ("classification.user_override", "false"),
            ("classification.detector_model", "guard"),
            ("classification.mode", "monitor"),
            ("classification.output.filename", "true"),
        ] {
            assert_eq!(
                snapshot(&config)
                    .into_iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v)
                    .as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn chat_prompt_section_reports_its_master_switch() {
        let mut config = Config::default();
        let section = SECTIONS
            .iter()
            .find(|s| s.name == "chat.prompt")
            .expect("the chat.prompt section");
        assert_eq!(
            section_is_enabled(&config, section),
            Some(true),
            "the built-in prompt ships enabled"
        );
        apply(
            &settings_of(&[
                ("chat.prompt.enabled", "false"),
                ("chat.prompt.text", "Be terse."),
            ]),
            &mut config,
        );
        assert_eq!(section_is_enabled(&config, section), Some(false));
    }

    #[test]
    fn the_prompt_fields_carry_their_built_in_defaults() {
        assert_eq!(
            field("chat.voice.directive")
                .expect("the voice directive field")
                .default,
            super::super::prompts::VOICE_DIRECTIVE
        );
        assert_eq!(
            field("chat.compaction.summary_prompt")
                .expect("the summariser prompt field")
                .default,
            super::super::prompts::SUMMARY_SYSTEM_PROMPT
        );
        assert_eq!(
            field("chat.prompt.text")
                .expect("the chat prompt field")
                .default,
            super::super::prompts::CHAT_PROMPT
        );
    }

    #[test]
    fn compaction_and_voice_prompts_round_trip_and_default_to_empty() {
        let mut config = Config::default();
        assert!(config.chat.compaction.summary_prompt.is_empty());
        assert!(config.chat.voice.directive.is_empty());
        apply(
            &settings_of(&[
                (
                    "chat.compaction.summary_prompt",
                    "Summarise in one paragraph.",
                ),
                ("chat.voice.directive", "Speak like a calm host."),
            ]),
            &mut config,
        );
        assert_eq!(
            config.chat.compaction.summary_prompt,
            "Summarise in one paragraph."
        );
        assert_eq!(config.chat.voice.directive, "Speak like a calm host.");
        assert_eq!(
            snapshot(&config)
                .into_iter()
                .find(|(k, _)| k == "chat.compaction.summary_prompt")
                .map(|(_, v)| v),
            Some("Summarise in one paragraph.".to_owned())
        );
        assert_eq!(
            snapshot(&config)
                .into_iter()
                .find(|(k, _)| k == "chat.voice.directive")
                .map(|(_, v)| v),
            Some("Speak like a calm host.".to_owned())
        );

        let mut cleared = Config::default();
        apply(
            &settings_of(&[
                ("chat.compaction.summary_prompt", "   "),
                ("chat.voice.directive", ""),
            ]),
            &mut cleared,
        );
        assert!(
            cleared.chat.compaction.summary_prompt.is_empty(),
            "blank means the built-in default"
        );
        assert!(cleared.chat.voice.directive.is_empty());
    }

    #[test]
    fn organization_agent_limit_is_registered_independent_and_round_trips() {
        assert!(field("agents.max_active_per_organization").is_some());
        let mut config = Config::default();
        let defaults: HashMap<_, _> = snapshot(&config).into_iter().collect();
        assert_eq!(
            defaults
                .get("agents.max_active_per_organization")
                .map(String::as_str),
            Some("4")
        );
        apply(
            &settings_of(&[
                ("agents.max_active_per_organization", "7"),
                ("agents.max_active_per_user", "2"),
            ]),
            &mut config,
        );
        let stored: HashMap<_, _> = snapshot(&config).into_iter().collect();
        assert_eq!(
            stored
                .get("agents.max_active_per_organization")
                .map(String::as_str),
            Some("7")
        );
        assert_eq!(
            stored.get("agents.max_active_per_user").map(String::as_str),
            Some("2")
        );
        let mut restored = Config::default();
        apply(&Settings::from_map(stored.clone()), &mut restored);
        let again: HashMap<_, _> = snapshot(&restored).into_iter().collect();
        assert_eq!(
            again.get("agents.max_active_per_organization"),
            stored.get("agents.max_active_per_organization")
        );
    }

    #[test]
    fn enabled_sections_follow_the_master_switches() {
        // What the web UI navigates by: turn a switch off and the feature's
        // name has to leave this list, or its nav entry stays and its page
        // still claims to work.
        let mut config = Config::default();
        let all_on = Settings::from_map(
            all_fields()
                .filter(|f| f.key.ends_with(".enabled"))
                .map(|f| (f.key.to_owned(), "true".to_owned()))
                .collect(),
        );
        apply(&all_on, &mut config);
        let on = enabled_sections(&config);
        for name in ["comfyui", "rag", "skills", "usage", "limits"] {
            assert!(on.iter().any(|s| s == name), "{name} missing from {on:?}");
        }
        // `gateway` has no master switch: always in force, never gated.
        assert!(!on.iter().any(|s| s == "gateway"));
        assert!(
            !on.iter().any(|s| s == "metrics"),
            "an operator-only endpoint is not a user's feature: {on:?}"
        );

        let mut off_config = Config::default();
        let comfyui_off = Settings::from_map(
            all_fields()
                .filter(|f| f.key.ends_with(".enabled"))
                .map(|f| {
                    let value = if f.key == "comfyui.enabled" {
                        "false"
                    } else {
                        "true"
                    };
                    (f.key.to_owned(), value.to_owned())
                })
                .collect(),
        );
        apply(&comfyui_off, &mut off_config);
        let off = enabled_sections(&off_config);
        assert!(!off.iter().any(|s| s == "comfyui"), "{off:?}");
        assert!(
            off.iter().any(|s| s == "rag"),
            "one switch must not move another"
        );
    }

    #[test]
    fn every_declared_field_is_actually_applied() {
        // The drift guard this module is built around. `SECTIONS` (what the
        // editor shows) and `apply` (what the gateway reads) are two spellings
        // of one list, and a field in only one of them is silently useless: a
        // control that saves a row nobody reads, or a row nobody can set.
        // Every optional block turned on, because `apply` only builds a
        // block's fields when its `enabled` flag says to — with everything off
        // the guard would report the whole of the sandbox, ComfyUI,
        // feedback and friends sections as unread and prove nothing.
        let settings = Settings::from_map(
            all_fields()
                .filter(|f| f.key.ends_with(".enabled"))
                .map(|f| (f.key.to_owned(), "true".to_owned()))
                .collect(),
        );
        let mut config = Config::default();
        apply(&settings, &mut config);

        let declared: HashSet<&str> = all_fields().map(|f| f.key).collect();
        let read: HashSet<&str> = settings.read.lock().unwrap().iter().copied().collect();

        let unread: Vec<_> = declared.difference(&read).collect();
        assert!(
            unread.is_empty(),
            "declared in SECTIONS but never read by apply(): {unread:?}"
        );
        let undeclared: Vec<_> = read.difference(&declared).collect();
        assert!(
            undeclared.is_empty(),
            "read by apply() but not declared in SECTIONS: {undeclared:?}"
        );
    }

    #[test]
    fn every_declared_field_is_snapshotted() {
        // The other half of the same guard: `snapshot` is what the editor
        // renders from, and a field it forgets shows as its default while the
        // gateway runs with the stored value.
        let declared: HashSet<&str> = all_fields().map(|f| f.key).collect();
        let snapshotted: HashSet<String> = snapshot(&Config::default())
            .into_iter()
            .map(|(k, _)| k)
            .collect();

        let missing: Vec<_> = declared
            .iter()
            .filter(|k| !snapshotted.contains(**k))
            .collect();
        assert!(
            missing.is_empty(),
            "declared but never snapshotted: {missing:?}"
        );

        let extra: Vec<_> = snapshotted
            .iter()
            .filter(|k| !declared.contains(k.as_str()))
            .collect();
        assert!(extra.is_empty(), "snapshotted but not declared: {extra:?}");
    }

    #[test]
    fn every_section_appears_on_exactly_one_tab() {
        // The editor renders one category at a time, so a card whose category
        // is not in `Category::ALL` is a card no operator can reach — invisible
        // to every other test here, which all iterate `SECTIONS` directly.
        let on_a_tab: Vec<&str> = Category::ALL
            .iter()
            .flat_map(|c| c.sections())
            .map(|s| s.name)
            .collect();

        for section in SECTIONS {
            let times = on_a_tab.iter().filter(|n| **n == section.name).count();
            assert_eq!(
                times, 1,
                "{} appears on {times} tabs; it must appear on exactly one",
                section.name
            );
        }
        assert_eq!(
            on_a_tab.len(),
            SECTIONS.len(),
            "a tab lists a section that is not in SECTIONS"
        );
    }

    #[test]
    fn tab_slugs_round_trip_and_reject_nonsense() {
        for c in Category::ALL {
            assert_eq!(Category::from_slug(c.slug()), Some(*c));
        }
        assert_eq!(Category::from_slug("no-such-tab"), None);
        assert_eq!(Category::from_slug(""), None);
    }

    #[test]
    fn every_section_with_a_switch_reports_its_state() {
        // `section_is_enabled` is the third spelling of the same list (after
        // `SECTIONS` and `apply`), and the one the UI draws its toggles from.
        // A section with an `enabled` field but no arm here would render as
        // permanently off while the gateway happily used the feature.
        let config = Config::default();
        for section in SECTIONS {
            let has_switch = section
                .fields
                .first()
                .is_some_and(|f| f.key == format!("{}.enabled", section.name));
            assert_eq!(
                section_is_enabled(&config, section).is_some(),
                has_switch,
                "{} has a master switch: {has_switch}, but section_is_enabled disagrees",
                section.name
            );
        }
    }

    #[test]
    fn a_missing_row_reports_the_built_in_default_not_off() {
        // The regression: the editor used to read the stored rows, so on a
        // database with no settings rows every toggle drew as off — including
        // compaction, usage, limits and push, which default to *on* and were
        // in fact running.
        let mut config = Config::default();
        apply(&Settings::default(), &mut config);
        let by_name = |n: &str| SECTIONS.iter().find(|s| s.name == n).unwrap();

        for on_by_default in ["chat.compaction", "usage", "limits", "push"] {
            assert_eq!(
                section_is_enabled(&config, by_name(on_by_default)),
                Some(true),
                "{on_by_default} defaults to on and must report on"
            );
        }
        for off_by_default in ["chat.ocr", "sandbox", "comfyui", "chat.s3"] {
            assert_eq!(
                section_is_enabled(&config, by_name(off_by_default)),
                Some(false),
                "{off_by_default} defaults to off"
            );
        }
    }

    #[test]
    fn no_tab_is_empty() {
        // An empty tab renders as a heading over nothing, which reads as a bug.
        for c in Category::ALL {
            assert!(c.sections().next().is_some(), "{:?} has no sections", c);
        }
    }

    #[test]
    fn field_keys_are_unique_and_live_under_their_section() {
        let mut seen = HashSet::new();
        for section in SECTIONS {
            for field in section.fields {
                assert!(seen.insert(field.key), "duplicate field {}", field.key);
                assert!(
                    field.key.starts_with(&format!("{}.", section.name)),
                    "{} does not belong to section {}",
                    field.key,
                    section.name
                );
            }
        }
    }

    #[test]
    fn an_empty_database_reproduces_the_built_in_defaults() {
        // A fresh gateway with no settings rows must behave exactly like one
        // running on `Config::default()` — otherwise this module changes the
        // product's behaviour rather than just moving where it is configured.
        let mut applied = Config::default();
        apply(&Settings::default(), &mut applied);
        let plain = Config::default();

        assert_eq!(applied.chat.ocr.dpi, plain.chat.ocr.dpi);
        assert_eq!(applied.chat.ocr.enabled, plain.chat.ocr.enabled);
        assert_eq!(
            applied.chat.compaction.enabled,
            plain.chat.compaction.enabled
        );
        assert_eq!(
            applied.chat.compaction.buffer_ratio,
            plain.chat.compaction.buffer_ratio
        );
        assert_eq!(applied.usage.retention_days, plain.usage.retention_days);
        assert_eq!(applied.push.enabled, plain.push.enabled);
        assert_eq!(applied.limits.enabled, plain.limits.enabled);
        assert!(applied.sandbox.is_none(), "no sandbox unless configured");
        assert!(applied.comfyui.is_none());
        assert!(applied.chat.s3.is_none());
        assert!(
            applied.rag.is_some(),
            "absent [rag] has always meant defaults"
        );
    }

    #[test]
    fn values_override_the_defaults() {
        let settings = settings_of(&[
            ("chat.ocr.enabled", "true"),
            ("chat.ocr.dpi", "150"),
            ("chat.compaction.buffer_ratio", "0.9"),
            ("sandbox.enabled", "true"),
            ("sandbox.runner_url", "http://runner:9000"),
            ("sandbox.timeout_secs", "45"),
            ("usage.currency", "EUR"),
            ("feedback.enabled", "true"),
            ("feedback.labels", r#"["bug","ui"]"#),
        ]);
        let mut config = Config::default();
        apply(&settings, &mut config);

        assert!(config.chat.ocr.enabled);
        assert_eq!(config.chat.ocr.dpi, 150);
        assert_eq!(config.chat.compaction.buffer_ratio, 0.9);
        let sandbox = config.sandbox.expect("enabled");
        assert_eq!(sandbox.runner_url, "http://runner:9000");
        assert_eq!(sandbox.timeout_secs, 45);
        assert_eq!(config.usage.currency, "EUR");
        assert_eq!(
            config.feedback.expect("enabled").labels,
            vec!["bug".to_string(), "ui".to_string()]
        );
    }

    // The GitLab half of the feedback settings travels the same path as the GitHub
    // half — rows in, `FeedbackConfig` out — and the selector has to arrive
    // with it, or the editor offers a dropdown the gateway ignores.
    #[test]
    fn the_feedback_provider_and_its_gitlab_rows_reach_the_config() {
        let settings = settings_of(&[
            ("feedback.enabled", "true"),
            ("feedback.provider", "gitlab"),
            ("feedback.gitlab_url", "https://gitlab.example.com"),
            ("feedback.gitlab_project_id", "group/sub/proj"),
            ("feedback.gitlab_token", "glpat-x"),
        ]);
        let mut config = Config::default();
        apply(&settings, &mut config);

        let fb = config.feedback.expect("enabled");
        assert_eq!(
            fb.provider(),
            crate::server::config::FeedbackProvider::Gitlab
        );
        assert_eq!(fb.gitlab_url, "https://gitlab.example.com");
        assert_eq!(fb.gitlab_project_id, "group/sub/proj");
        assert_eq!(fb.gitlab_token().as_deref(), Some("glpat-x"));
        assert!(fb.is_configured());
    }

    // A database written before the selector existed has no `feedback.provider`
    // row. The missing row must mean GitHub, not "nothing is configured".
    #[test]
    fn a_missing_provider_row_keeps_an_existing_github_deployment_working() {
        let settings = settings_of(&[
            ("feedback.enabled", "true"),
            ("feedback.github_owner", "croit"),
            ("feedback.github_repo", "aiplane"),
            ("feedback.github_token", "ghp_x"),
        ]);
        let mut config = Config::default();
        apply(&settings, &mut config);

        let fb = config.feedback.expect("enabled");
        assert_eq!(
            fb.provider(),
            crate::server::config::FeedbackProvider::Github
        );
        assert!(fb.is_configured());
    }

    #[test]
    fn check_accepts_what_the_typed_reads_use() {
        let int = field("chat.ocr.dpi").unwrap();
        assert_eq!(int.check("300"), Ok("300".to_owned()));
        assert_eq!(int.check("0"), Ok("0".to_owned()));
        let float = field("chat.compaction.buffer_ratio").unwrap();
        assert_eq!(float.check("0.7"), Ok("0.7".to_owned()));
        assert_eq!(
            float.check("0,7"),
            Ok("0.7".to_owned()),
            "a German browser's decimal comma"
        );
        let choice = field("feedback.provider").unwrap();
        assert_eq!(choice.check("gitlab"), Ok("gitlab".to_owned()));
        let text = field("chat.s3.endpoint").unwrap();
        assert_eq!(text.check("anything"), Ok("anything".to_owned()));
    }

    #[test]
    fn a_service_address_must_be_an_absolute_http_url_or_blank() {
        let url = field("sandbox.runner_url").unwrap();
        assert_eq!(
            url.check(" http://sandbox-runner.aiplane.svc:9000 "),
            Ok("http://sandbox-runner.aiplane.svc:9000".to_owned())
        );
        assert_eq!(
            url.check("https://runner.example"),
            Ok("https://runner.example".to_owned())
        );
        assert_eq!(url.check(""), Ok(String::new()), "blank turns it off");
        // The reported case: accepted as text, then every request failed.
        for bad in [
            "sandbox-runner.aiplane.svc:9000",
            "runner:9000",
            "ftp://runner",
            "http://",
        ] {
            assert_eq!(url.check(bad), Err(Invalid::NotHttpUrl), "{bad:?}");
        }
    }

    #[test]
    fn check_refuses_what_the_typed_reads_would_replace_with_the_default() {
        let int = field("chat.ocr.dpi").unwrap();
        for bad in ["", "abc", "1.5", "3e2"] {
            assert_eq!(int.check(bad), Err(Invalid::NotWholeNumber), "{bad:?}");
        }
        assert_eq!(int.check("-1"), Err(Invalid::Negative));
        let float = field("chat.compaction.buffer_ratio").unwrap();
        for bad in ["", "high", "NaN", "inf"] {
            assert_eq!(float.check(bad), Err(Invalid::NotNumber), "{bad:?}");
        }
        let choice = field("feedback.provider").unwrap();
        for bad in ["", "GitHub", "bitbucket"] {
            assert_eq!(choice.check(bad), Err(Invalid::NotChoice), "{bad:?}");
        }
    }

    #[test]
    fn a_list_is_stored_as_a_json_array_of_its_trimmed_entries() {
        let list = field("feedback.labels").unwrap();
        assert_eq!(list.check("bug, ui,,"), Ok(r#"["bug","ui"]"#.to_owned()));
        assert_eq!(list.check(""), Ok("[]".to_owned()));
    }

    #[test]
    fn a_network_list_accepts_addresses_and_cidr_networks() {
        let ips = field("metrics.allowed_ips").unwrap();
        assert_eq!(
            ips.check("10.0.0.0/8, 192.0.2.7 2001:db8::/32,"),
            Ok(r#"["10.0.0.0/8","192.0.2.7","2001:db8::/32"]"#.to_owned())
        );
        assert_eq!(ips.check(""), Ok("[]".to_owned()));
    }

    #[test]
    fn a_network_list_refuses_an_entry_it_could_not_match_against() {
        let ips = field("metrics.allowed_ips").unwrap();
        for (bad, entry, fault) in [
            (
                "10.0.0.0/33",
                "10.0.0.0/33",
                NetworkFault::PrefixTooLong { max: 32 },
            ),
            (
                "10.0.0.1, prometheus.internal",
                "prometheus.internal",
                NetworkFault::AddressDoesNotParse,
            ),
        ] {
            assert_eq!(
                ips.check(bad),
                Err(Invalid::NotIpNetwork(InvalidNetwork {
                    entry: entry.into(),
                    fault
                })),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_refused_network_entry_is_named_with_its_reason() {
        let ips = field("metrics.allowed_ips").unwrap();
        let message = ips.check("10.0.0.0/33").unwrap_err().message(Lang::En);
        assert!(message.contains("10.0.0.0/33"), "{message}");
        assert!(message.contains("32"), "{message}");
        let message = ips
            .check("prometheus.internal")
            .unwrap_err()
            .message(Lang::De);
        assert!(message.contains("prometheus.internal"), "{message}");
        assert!(!message.starts_with("settings-"), "{message}");
    }

    #[test]
    fn the_metrics_settings_reach_the_config() {
        let mut config = Config::default();
        apply(
            &settings_of(&[
                ("metrics.enabled", "true"),
                ("metrics.token", "scrape-me"),
                ("metrics.allowed_ips", r#"["10.0.0.0/8"]"#),
            ]),
            &mut config,
        );
        assert!(config.metrics.enabled);
        assert_eq!(config.metrics.token.as_deref(), Some("scrape-me"));
        assert!(config.metrics.allowed_ips.is_set());
        assert!(
            config
                .metrics
                .allowed_ips
                .admits("10.1.2.3".parse().unwrap())
        );
        assert!(
            !config
                .metrics
                .allowed_ips
                .admits("192.0.2.1".parse().unwrap())
        );

        let mut off = Config::default();
        apply(&Settings::default(), &mut off);
        assert!(
            !off.metrics.enabled,
            "the endpoint is off until switched on"
        );
        assert_eq!(off.metrics.token, None);
        assert!(!off.metrics.allowed_ips.is_set());

        let mut blank = Config::default();
        apply(&settings_of(&[("metrics.token", "  ")]), &mut blank);
        assert_eq!(blank.metrics.token, None, "an empty token is no token");
    }

    #[test]
    fn an_unreadable_allowed_ip_row_stays_a_guard_that_admits_nobody() {
        for stored in ["10.0.0.0/8", r#"["10.0.0.0/8","nope"]"#, "{}"] {
            let mut config = Config::default();
            apply(
                &settings_of(&[("metrics.enabled", "true"), ("metrics.allowed_ips", stored)]),
                &mut config,
            );
            let ips = &config.metrics.allowed_ips;
            assert!(ips.is_set(), "{stored}");
            assert!(!ips.admits("10.0.0.1".parse().unwrap()), "{stored}");
            let shown: HashMap<_, _> = snapshot(&config).into_iter().collect();
            assert_eq!(
                shown["metrics.allowed_ips"], stored,
                "the editor shows what is stored, so saving it again fixes it"
            );
        }
    }

    // Every `Kind::Choice` option needs a label key, and the key is derived
    // rather than declared — so a new option ships with no way to name it
    // unless this catches the omission.
    #[test]
    fn every_choice_option_derives_a_distinct_label_key() {
        for field in all_fields().filter(|f| matches!(f.kind, Kind::Choice(_))) {
            let options = field.choices();
            assert!(
                !options.is_empty(),
                "{} is a choice field with no options",
                field.key
            );
            let keys: HashSet<String> = options.iter().map(|v| field.choice_label_key(v)).collect();
            assert_eq!(
                keys.len(),
                options.len(),
                "{} has options that collapse to the same label key",
                field.key
            );
            for value in options {
                assert_eq!(
                    field.choice_label_key(value),
                    format!("{}-opt-{value}", field.label_key())
                );
            }
        }
    }

    #[test]
    fn a_disabled_block_is_absent_no_matter_what_else_is_stored() {
        // The `enabled` flag replaces "leave the URL blank to turn it off". A
        // filled-in but disabled block must not register its tools.
        let settings = settings_of(&[
            ("sandbox.enabled", "false"),
            ("sandbox.runner_url", "http://runner:9000"),
            ("comfyui.enabled", "false"),
            ("comfyui.base_url", "http://comfy:8188"),
        ]);
        let mut config = Config::default();
        apply(&settings, &mut config);
        assert!(config.sandbox.is_none());
        assert!(config.comfyui.is_none());
    }

    #[test]
    fn a_decimal_comma_is_accepted() {
        // A `type="number"` input in a German locale shows 0.7 as "0,7", and
        // this product ships in six languages. Rejecting the comma would mean a
        // locale-dependent silent fallback to the default on a form that looked
        // like it saved.
        let mut config = Config::default();
        apply(
            &settings_of(&[("chat.compaction.buffer_ratio", "0,85")]),
            &mut config,
        );
        assert_eq!(config.chat.compaction.buffer_ratio, 0.85);
    }

    #[test]
    fn a_bad_number_falls_back_instead_of_killing_the_boot() {
        let settings = settings_of(&[
            ("chat.ocr.dpi", "not a number"),
            // Negative into a `usize` — parses as i64, then fails the
            // conversion, which is the case a plain `.parse::<usize>()` would
            // have handled differently.
            ("chat.ocr.max_pages", "-4"),
        ]);
        let mut config = Config::default();
        apply(&settings, &mut config);
        assert_eq!(config.chat.ocr.dpi, OcrConfig::default().dpi);
        assert_eq!(config.chat.ocr.max_pages, OcrConfig::default().max_pages);
    }

    #[test]
    fn a_cleared_text_field_reads_as_unset_not_as_empty() {
        let settings = settings_of(&[("chat.ocr.model", "   "), ("usage.currency", "")]);
        let mut config = Config::default();
        apply(&settings, &mut config);
        assert_eq!(config.chat.ocr.model, None);
        assert_eq!(
            config.usage.currency,
            UsageConfig::default().currency,
            "an empty value means 'no value', so the default applies"
        );
    }

    #[test]
    fn applying_settings_keeps_the_public_url_fallback() {
        // `apply` replaces whole blocks, but `gateway` is shared: the public
        // URL fallback comes from the environment, not from a settings row.
        let mut config = Config::default();
        config.gateway.public_url_fallback = "https://gw.example.com".into();

        apply(
            &settings_of(&[("gateway.token_ttl_days", "7")]),
            &mut config,
        );

        assert_eq!(config.gateway.public_url_fallback, "https://gw.example.com");
        assert_eq!(config.gateway.token_ttl_days, 7, "and the move still works");
    }

    #[test]
    fn session_and_token_lifetimes_come_from_the_database() {
        let mut config = Config::default();
        apply(
            &settings_of(&[
                ("gateway.token_ttl_days", "30"),
                ("gateway.session_ttl_days", "3"),
                ("gateway.session_absolute_max_days", "14"),
                ("gateway.allow_impersonation", "true"),
            ]),
            &mut config,
        );
        assert_eq!(config.gateway.token_ttl_days, 30);
        assert_eq!(config.gateway.session_ttl_days, 3);
        assert_eq!(config.gateway.session_absolute_max_days, 14);
        assert!(config.gateway.allow_impersonation);
    }

    async fn fresh_pool() -> Pool {
        crate::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap()
    }

    fn pair(key: &str, value: &str) -> (String, String) {
        (key.to_owned(), value.to_owned())
    }

    #[test]
    fn parse_initial_settings_accepts_scalars_and_normalizes() {
        let mut entries = parse_initial_settings(
            r#"{
                "chat.s3.enabled": true,
                "sandbox.enabled": "false",
                "chat.ocr.dpi": 300,
                "chat.compaction.buffer_ratio": 1.5,
                "gateway.token_ttl_days": "030",
                "chat.s3.bucket": "attachments",
                "sandbox.runner_url": " http://runner:9000 "
            }"#,
        )
        .unwrap();
        entries.sort();
        assert_eq!(
            entries,
            vec![
                pair("chat.compaction.buffer_ratio", "1.5"),
                pair("chat.ocr.dpi", "300"),
                pair("chat.s3.bucket", "attachments"),
                pair("chat.s3.enabled", "true"),
                pair("gateway.token_ttl_days", "30"),
                pair("sandbox.enabled", "false"),
                pair("sandbox.runner_url", "http://runner:9000"),
            ]
        );
    }

    #[test]
    fn parse_initial_settings_rejects_an_unknown_key_without_echoing_its_value() {
        let err = parse_initial_settings(r#"{"no.such.key": "should-not-appear"}"#).unwrap_err();
        assert_eq!(
            err,
            InitialSettingsError::UnknownKey("no.such.key".to_owned())
        );
        assert!(err.to_string().contains("no.such.key"), "{err}");
        assert!(!err.to_string().contains("should-not-appear"), "{err}");
    }

    #[test]
    fn parse_initial_settings_rejects_non_scalar_values() {
        for json in [
            r#"{"chat.ocr.enabled": null}"#,
            r#"{"feedback.labels": ["bug"]}"#,
            r#"{"chat.ocr.enabled": {"on": true}}"#,
        ] {
            let err = parse_initial_settings(json).unwrap_err();
            assert!(
                matches!(err, InitialSettingsError::UnsupportedValueType { .. }),
                "{json}: {err:?}"
            );
        }
    }

    #[test]
    fn parse_initial_settings_rejects_a_non_http_url_without_echoing_its_value() {
        let err = parse_initial_settings(r#"{"sandbox.runner_url": "runner:9000"}"#).unwrap_err();
        assert!(matches!(
            err,
            InitialSettingsError::InvalidValue {
                ref key,
                reason: "not an absolute http or https URL"
            } if key == "sandbox.runner_url"
        ));
        assert!(err.to_string().contains("sandbox.runner_url"), "{err}");
        assert!(!err.to_string().contains("runner:9000"), "{err}");
    }

    #[test]
    fn parse_initial_settings_rejects_an_empty_secret() {
        let err = parse_initial_settings(r#"{"chat.s3.secret_key": ""}"#).unwrap_err();
        assert_eq!(
            err,
            InitialSettingsError::EmptySecret {
                key: "chat.s3.secret_key".to_owned()
            }
        );
    }

    #[test]
    fn parse_initial_settings_rejects_a_bool_that_is_not_true_or_false() {
        for json in [
            r#"{"chat.ocr.enabled": "yes"}"#,
            r#"{"chat.ocr.enabled": 1}"#,
        ] {
            let err = parse_initial_settings(json).unwrap_err();
            assert!(
                matches!(err, InitialSettingsError::InvalidBool { .. }),
                "{json}: {err:?}"
            );
        }
    }

    #[test]
    fn parse_initial_settings_rejects_non_objects_and_invalid_json() {
        assert_eq!(
            parse_initial_settings(r#"["chat.ocr.enabled"]"#).unwrap_err(),
            InitialSettingsError::NotAnObject
        );
        assert_eq!(
            parse_initial_settings(r#""just a string""#).unwrap_err(),
            InitialSettingsError::NotAnObject
        );
        assert!(matches!(
            parse_initial_settings("{").unwrap_err(),
            InitialSettingsError::InvalidJson(_)
        ));
        assert!(matches!(
            parse_initial_settings("").unwrap_err(),
            InitialSettingsError::InvalidJson(_)
        ));
    }

    #[tokio::test]
    async fn seeding_writes_when_absent_and_records_the_marker() {
        let pool = fresh_pool().await;
        let crypto = Crypto::ephemeral();
        let entries = parse_initial_settings(
            r#"{"sandbox.runner_url": "http://runner:9000", "chat.s3.enabled": true}"#,
        )
        .unwrap();

        let report = seed(&pool, &crypto, &entries).await.unwrap();
        assert_eq!(report.written.len(), 2, "{report:?}");
        assert!(report.skipped.is_empty(), "{report:?}");

        let loaded = load(&pool, &crypto).await.unwrap();
        assert_eq!(loaded.raw("sandbox.runner_url"), Some("http://runner:9000"));
        assert_eq!(loaded.raw("chat.s3.enabled"), Some("true"));
        assert_eq!(
            app_settings::get(&pool, "settings.seed:sandbox.runner_url")
                .await
                .unwrap()
                .as_deref(),
            Some("http://runner:9000")
        );
    }

    #[tokio::test]
    async fn seeding_does_not_fill_in_a_section_an_admin_configured() {
        let pool = fresh_pool().await;
        let crypto = Crypto::ephemeral();
        // An admin's external S3, with the region left blank on purpose.
        store(
            &pool,
            &crypto,
            &[
                pair("chat.s3.enabled", "true"),
                pair("chat.s3.endpoint", "https://s3.example.com"),
            ],
        )
        .await
        .unwrap();

        let report = seed(
            &pool,
            &crypto,
            &[
                pair("chat.s3.endpoint", "http://127.0.0.1:8333"),
                pair("chat.s3.region", "us-east-1"),
                pair("sandbox.enabled", "true"),
            ],
        )
        .await
        .unwrap();
        assert_eq!(report.written, vec!["sandbox.enabled".to_owned()]);

        let loaded = load(&pool, &crypto).await.unwrap();
        assert_eq!(
            loaded.raw("chat.s3.endpoint"),
            Some("https://s3.example.com")
        );
        assert_eq!(loaded.raw("chat.s3.region"), None, "not filled in");

        // A changed file value is still the deployment's decision.
        let report = seed(&pool, &crypto, &[pair("chat.s3.region", "eu-west-1")])
            .await
            .unwrap();
        assert_eq!(report.written, vec!["chat.s3.region".to_owned()]);
    }

    #[tokio::test]
    async fn seeding_does_not_overwrite_an_admin_value_on_first_seed() {
        let pool = fresh_pool().await;
        let crypto = Crypto::ephemeral();
        // An older install or an admin has already configured this.
        store(
            &pool,
            &crypto,
            &[pair("sandbox.runner_url", "http://admin-runner:9000")],
        )
        .await
        .unwrap();

        let report = seed(
            &pool,
            &crypto,
            &[pair("sandbox.runner_url", "http://runner:9000")],
        )
        .await
        .unwrap();
        assert!(report.written.is_empty(), "{report:?}");
        assert_eq!(report.skipped, vec!["sandbox.runner_url".to_owned()]);

        let loaded = load(&pool, &crypto).await.unwrap();
        assert_eq!(
            loaded.raw("sandbox.runner_url"),
            Some("http://admin-runner:9000"),
            "the admin's value stands"
        );
        // …but the marker now records what the deployment tried to seed, so
        // a later deliberate change in the file still reapplies.
        assert_eq!(
            app_settings::get(&pool, "settings.seed:sandbox.runner_url")
                .await
                .unwrap()
                .as_deref(),
            Some("http://runner:9000")
        );
    }

    #[tokio::test]
    async fn seeding_does_not_reapply_after_the_admin_changes_or_clears_a_value() {
        let pool = fresh_pool().await;
        let crypto = Crypto::ephemeral();
        let entries = vec![pair("sandbox.runner_url", "http://runner:9000")];
        seed(&pool, &crypto, &entries).await.unwrap();

        // The admin changes it; reseeding the same file must respect that.
        store(
            &pool,
            &crypto,
            &[pair("sandbox.runner_url", "http://admin-runner:9000")],
        )
        .await
        .unwrap();
        let report = seed(&pool, &crypto, &entries).await.unwrap();
        assert!(report.written.is_empty(), "{report:?}");
        assert_eq!(
            load(&pool, &crypto)
                .await
                .unwrap()
                .raw("sandbox.runner_url"),
            Some("http://admin-runner:9000")
        );

        // The admin clears it; reseeding the same file must not resurrect it.
        clear(&pool, "sandbox.runner_url").await.unwrap();
        let report = seed(&pool, &crypto, &entries).await.unwrap();
        assert!(report.written.is_empty(), "{report:?}");
        assert_eq!(
            load(&pool, &crypto)
                .await
                .unwrap()
                .raw("sandbox.runner_url"),
            None
        );
    }

    #[tokio::test]
    async fn seeding_reapplies_when_the_file_value_changes() {
        let pool = fresh_pool().await;
        let crypto = Crypto::ephemeral();
        seed(
            &pool,
            &crypto,
            &[pair("sandbox.runner_url", "http://runner:9000")],
        )
        .await
        .unwrap();
        // Even if an admin moved it in between, a *changed* file value is a
        // deliberate deployment change and wins.
        store(
            &pool,
            &crypto,
            &[pair("sandbox.runner_url", "http://admin-runner:9000")],
        )
        .await
        .unwrap();

        let report = seed(
            &pool,
            &crypto,
            &[pair("sandbox.runner_url", "http://new-runner:9000")],
        )
        .await
        .unwrap();
        assert_eq!(report.written, vec!["sandbox.runner_url".to_owned()]);
        assert_eq!(
            load(&pool, &crypto)
                .await
                .unwrap()
                .raw("sandbox.runner_url"),
            Some("http://new-runner:9000")
        );
        assert_eq!(
            app_settings::get(&pool, "settings.seed:sandbox.runner_url")
                .await
                .unwrap()
                .as_deref(),
            Some("http://new-runner:9000")
        );
    }

    #[tokio::test]
    async fn a_seeded_secret_round_trips_sealed_and_its_marker_is_sealed_too() {
        let pool = fresh_pool().await;
        let crypto = Crypto::ephemeral();
        let secret = "seeded-s3-secret-value";
        let report = seed(&pool, &crypto, &[pair("chat.s3.secret_key", secret)])
            .await
            .unwrap();
        assert_eq!(report.written, vec!["chat.s3.secret_key".to_owned()]);

        let stored = app_settings::get(&pool, "settings.chat.s3.secret_key")
            .await
            .unwrap()
            .unwrap();
        assert!(!stored.contains(secret), "settings row: {stored}");
        let marker = app_settings::get(&pool, "settings.seed:chat.s3.secret_key")
            .await
            .unwrap()
            .unwrap();
        assert!(!marker.contains(secret), "marker row: {marker}");

        assert_eq!(
            load(&pool, &crypto)
                .await
                .unwrap()
                .raw("chat.s3.secret_key"),
            Some(secret),
            "load unseals back to the plaintext"
        );

        // Same file value again: the sealed marker compares equal after
        // opening, so an admin's later change is respected…
        store(
            &pool,
            &crypto,
            &[pair("chat.s3.secret_key", "admin-secret")],
        )
        .await
        .unwrap();
        let report = seed(&pool, &crypto, &[pair("chat.s3.secret_key", secret)])
            .await
            .unwrap();
        assert!(report.written.is_empty(), "{report:?}");
        assert_eq!(
            load(&pool, &crypto)
                .await
                .unwrap()
                .raw("chat.s3.secret_key"),
            Some("admin-secret")
        );

        // …while a changed file value reseeds, still sealed.
        let report = seed(
            &pool,
            &crypto,
            &[pair("chat.s3.secret_key", "rotated-secret-value")],
        )
        .await
        .unwrap();
        assert_eq!(report.written, vec!["chat.s3.secret_key".to_owned()]);
        assert_eq!(
            load(&pool, &crypto)
                .await
                .unwrap()
                .raw("chat.s3.secret_key"),
            Some("rotated-secret-value")
        );
    }

    #[tokio::test]
    async fn an_unopenable_secret_marker_counts_as_different() {
        let pool = fresh_pool().await;
        let crypto = Crypto::ephemeral();
        seed(
            &pool,
            &crypto,
            &[pair("chat.s3.secret_key", "seeded-secret")],
        )
        .await
        .unwrap();
        // The marker no longer opens (e.g. sealed under a replaced key) and
        // the admin has since set their own secret.
        app_settings::set(&pool, "settings.seed:chat.s3.secret_key", "not-sealed")
            .await
            .unwrap();
        store(
            &pool,
            &crypto,
            &[pair("chat.s3.secret_key", "admin-secret")],
        )
        .await
        .unwrap();

        let report = seed(
            &pool,
            &crypto,
            &[pair("chat.s3.secret_key", "seeded-secret")],
        )
        .await
        .unwrap();
        assert_eq!(report.written, vec!["chat.s3.secret_key".to_owned()]);
        assert_eq!(
            load(&pool, &crypto)
                .await
                .unwrap()
                .raw("chat.s3.secret_key"),
            Some("seeded-secret")
        );
    }

    #[tokio::test]
    async fn marker_rows_are_ignored_by_load() {
        let pool = fresh_pool().await;
        let crypto = Crypto::ephemeral();
        seed(
            &pool,
            &crypto,
            &[
                pair("sandbox.runner_url", "http://runner:9000"),
                pair("chat.s3.secret_key", "seeded-secret"),
            ],
        )
        .await
        .unwrap();
        // Even a garbage marker must not disturb the load: `seed:` keys are
        // not fields, so they are skipped before any unsealing is attempted.
        app_settings::set(&pool, "settings.seed:chat.s3.secret_key", "garbage")
            .await
            .unwrap();

        let loaded = load(&pool, &crypto).await.unwrap();
        assert!(!loaded.values.contains_key("seed:sandbox.runner_url"));
        assert!(!loaded.values.contains_key("seed:chat.s3.secret_key"));
        assert_eq!(loaded.raw("seed:sandbox.runner_url"), None);
        assert_eq!(loaded.raw("sandbox.runner_url"), Some("http://runner:9000"));
        assert_eq!(loaded.raw("chat.s3.secret_key"), Some("seeded-secret"));
    }
}
