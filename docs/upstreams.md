# Upstreams (multi-provider routing + load balancing)

AIplane routes each request to one of several upstream LLM backends based on the requested model name. **Routes are not declared statically** — the health probe parses each backend's `/models` response and the registry routes by what each upstream reports it serves. Load a model on a backend in the right kind of pool and it becomes routable automatically. The exception is a backend with models configured for it: those are its catalog, and it is not asked (see [Configured models](#configured-models)).

## Core abstraction

```text
request.model ──► [walk pools matching kind] ──► [pool whose backends advertise model]
              ──► [pool picker among healthy backends that have the model] ──► HTTP upstream
```

- A **`Backend`** is a single addressable upstream: base URL, optional API key, weight, `max_inflight`, plus a runtime-populated set of advertised model IDs.
- A **`Pool`** is an ordered set of backends sharing a `kind` (`chat` | `transcription` | `embedding` | `image` | `speech` | `system_one` | `ocr` | `rerank`) and a picker strategy. Pools own:
    - A health-check loop per backend.
    - A picker strategy (`prefix_affinity`, `least_inflight`, `round_robin`). Default: `least_inflight`; prefer `prefix_affinity` for chat pools with several self-hosted replicas — see [Picking strategies](#picking-strategies).
    - Implicit "what we serve" — the union of all backends' advertised-model sets.

`crates/aiplane-core/src/server/upstreams/` owns the runtime: the topology is loaded from the database (edited in the UI at `/admin/upstreams`), `registry.rs` walks pools per request, and `health.rs` runs the probe loop.

## Configuring pools & backends

Pools, backends, and per-model settings are configured **in the admin UI at `/admin/upstreams`** — the only supported path; there is no config-file topology. This section describes the fields you set there and how they behave; the [operator workflow](#operator-workflow) below has the click-path.

A **pool** has a name, a `kind` (`chat` | `transcription` | `embedding` | `image` | `speech` | `system_one` | `ocr` | `rerank`), a picker `strategy` (`prefix_affinity` — recommended for multi-replica chat pools — `least_inflight`, or `round_robin`), a rate-limit-exemption toggle, and an optional offline-fallback model. `ocr` is an internal capability pool rather than a public model endpoint. `rerank` is a public kind like `embedding`: it backs `POST /v1/rerank`, and its models are listed by `/v1/models`, offered in token model restrictions and grantable to system principals; the pool's allowed groups apply to those callers. Knowledge search also reranks through it, as a gateway-internal call that is neither subject to the searching person's pool groups nor metered. A rerank pool without allowed groups is therefore reachable through `/v1/rerank` and listed in `/v1/models` for every token with default pool access; set the pool's allowed groups to limit who may call it (knowledge search is unaffected), or restrict individual tokens to a model list.

A **backend** can belong to one or more pools and carries a name, base URL, an API key (entered once, stored encrypted; an env-var name can be given as a fallback), weight, max in-flight, health path, an optional model list, an optional [extra-header map](#extra-headers), and a capability flag. Client-facing aliases are not a backend field; they are edited in one place, see [Model aliases](#model-aliases). Each pool gets its own runtime view of that backend, so pool-specific model policy stays isolated even when the name, URL, and credentials are shared:

- **Supports image editing** (`supports_edit`, default off). Marks an image backend as capable of editing. The `edit_image` tool is only registered when some image backend sets this, and, like every tool, carries a classification level: see [data classification](classification.md#tools).

### Extra headers

A backend can carry a small map of **extra HTTP headers** that the gateway sends with *every* request to that backend — the health probe, model discovery, server identification, the connection test, and live traffic alike. The **Extra headers** field in the Add/Edit backend form takes one `name: value` per line.

The case it exists for: a provider that demands a header an OpenAI client never sends. Anthropic's API refuses a request without `anthropic-version`, so an Anthropic backend needs the one line

```
anthropic-version: 2023-06-01
```

and both **Test connection** and normal traffic then work against `https://api.anthropic.com/v1`. A refusal that carries the provider's own body — the banner shows it, e.g. `anthropic-version: header is required` — is the signal that a header like this one is missing.

Gateway side calls such as title generation and compaction omit `temperature`
by default. Keep unsupported sampling parameters out of the model request
defaults when using Claude through this endpoint.

The map is validated on save and on test, so a malformed entry is a `400` at the form:

- at most 16 headers per backend, each value at most 512 characters;
- names must be valid HTTP tokens (alphanumerics and `!#$%&'*+-.^_`|~` only);
- `authorization`, `host`, `content-type`, `content-length`, `transfer-encoding` and `proxy-authorization` are refused, because the gateway sets them itself — above all `authorization`, where the stored key must stay authoritative.

Headers are attached after the API key's `Authorization` header, on every upstream request site through the same helper, so a backend's headers reach the probe and the traffic together.

A **speech** pool also takes an optional voice map — one voice id per spoken language (lowercase ISO-639-1), plus a default used when no language matches; voice mode resolves the voice from the language the STT detected. Unlike other kinds, a speech pool has **no unknown-model fallback** — a mistyped model or voice just surfaces the backend's own error. The chat UI's voice mode appears only when both a speech pool and a transcription model exist (see [`ui.md`](ui.md)).

Beside the map, a speech pool takes a list of **selectable voices** (`offer_voices`; one id per line in the admin form, order preserved). That is a different question from the map's: the map answers "which voice for German" and holds exactly one voice per language, while the list is the menu the chat header's per-user voice picker shows — three German voices are expressible in the list and not in the map. Leave it empty and the picker falls back to offering whatever the map resolves to, which in a single-voice deployment is one entry and hides the picker. A user's stored pick wins over the map on every synthesis, but only while it is still on the list (or in the map): drop a voice from the config and everyone who had picked it silently returns to the default rather than sending the provider an id it doesn't know.

An **ocr** pool is used internally for document parsing and is not exposed through
the public chat model list. Its backend is an internal document-aware OCR
sidecar, not the raw vLLM OpenAI endpoint. The sidecar may use the official
`infer.py --pdf` wrapper; it owns PDF rasterization and sends the model's
required image requests and `vllm_xargs` values itself.

A **system_one** pool serves the TypeSafe-compatible `POST /v1/systemone` endpoint. The gateway does not translate its question or answer schema. Its models follow the same rule as every other kind: a dedicated System One server (jeff) lists exactly its System One models on `/models`, so leave the pool's models blank and they are discovered. A multi-capability backend such as OpenRouter can be linked to both a normal chat pool and a System One pool; its `/models` is the *chat* catalog and does not list the System One ids, so put them on the `system_one` pool — `~typesafe/jev-latest`, or a versioned id such as `typesafe/jev-1.13` — and that pool's view of the backend is pinned to them while the chat pool keeps discovering.

## Pool level

A pool's classification level is the row `(kind='pool', id=<pool name>)` of `classification_assignments`; database triggers keep it in step when a pool is renamed or deleted. `UpstreamPoolConfig.level_rank` carries the level's rank (0 when unassigned) into the registry, and a model's level is the lowest rank among the pools that serve it. The model picker, the turn check and the detector compare ranks only. See [data classification](classification.md).

There is no static model table: each backend's `/models` response is the source of truth for what it serves, unless models are configured for it. API keys are stored encrypted at rest; the optional env-var fallback is the only place key material comes from the environment.

For aliases and the two fallback mechanisms, see [Model aliases](#model-aliases) and [Fallback models](#fallback-models) below.

Semantic model selection is a separate layer. A centrally configured automatic
route presents a normal model alias to clients, filters its candidate targets
through the caller's pool access, and uses a `system_one` model to pick one
before this registry performs ordinary static-alias, pool, replica, and fallback
routing. See [`automatic-routing.md`](automatic-routing.md).

## Configured models

A model list on the backend, or failing that on the pool, **is** that backend's catalog in that pool: exactly those ids are served and advertised, and nothing is discovered — the probe still checks liveness and still reads context windows off the `/models` body, but never the ids. Blank means discover. There is no third mode, so there is no per-backend discovery switch.

Configure models where `/models` cannot tell the truth:

- it lists a *different* capability than the pool serves — z.AI's general endpoint and OpenAI answer `/models` with their chat catalog behind an image or speech pool, OpenRouter's behind a System One pool;
- it omits a model that is nonetheless served — OpenRouter's `~` "latest" aliases, or a server with no `/models` at all (Voxtral realtime, the OCR sidecar on `/healthz`);
- you want a multi-model provider to offer only some of its models — list the ones to serve.

A model the upstream stops serving stays advertised until it is removed from the list; requests for it surface the upstream's own error.

## OpenRouter

OpenRouter is a **provider type** on a backend, not a second topology. The
**+ OpenRouter** button on `/admin/upstreams` is the setup path: enter a name
(default `openrouter`) and one key, and the save creates the backend. The
**OpenRouter panel** at the top of the page is the account view: the stored
key (change it in one field, it applies to every kind), the account's credit
state, and one row per model kind it serves — chat, embedding, transcription,
speech, image, rerank, System One. Ticking a kind joins the account to the
`openrouter-<kind>` pool, created with defaults when missing; unticking
leaves it, and a pool auto-created under that name with no other backend is
removed with it. Pools that already hold another backend are never joined
from the panel: a pool has one model list, and mixing would pin the other
backend to this allowlist — for that, edit the pool's backend list. Every
kind starts collapsed and its header ends in **Show models** / **Hide
models**, so opening one is a visible action rather than a hidden click.
Opening a kind shows its model table: selection plus per-model price ceilings
and provider strategy, saved per kind. The catalog is the account-filtered
`GET /models/user`, read once per kind with the matching `output_modalities`
value, so the models the account can actually use appear without being typed
in.

Both tables sort from their column headers and open on the cheapest output
tokens (`sortModels` / `sortEndpoints` in `lib/openrouter-sort.ts`, missing
measurements last); a duration-priced model's providers open on the cheapest
input second instead, because its output is always zero. A selected model is
tinted and carries a primary edge, so the allowlist is readable at a glance.
Expanding a model shows its providers filtered live by the ceiling fields
above: a side left empty does not filter, and every provider the ceilings
exclude is hidden — the table closes with how many, instead of leaving the
reader to compare numbers. The row also counts what still fits (`x of y fit`),
so a ceiling change is visible before the table is opened. For chat, the
cheapest eligible provider is the one with the lowest output-token price,
using input-token price to break ties. **Use the cheapest** copies both rates
from that provider into the draft ceilings.

Below `sm` the panel never nests the two tables: a kind opens a full-screen
model list (search, price filter, sort, and All / Selected / Fitting chips),
and tapping a model pushes a second full-screen view with its ceilings,
strategy and provider cards — one vertical scroll, no sideways table. Both
views edit the same draft, so Save works from either, and the flow opens in a
native dialog above the app's sticky mobile header. Kinds open only when the
operator taps one.

Selecting a model is an explicit allowlist, not discovery: an OpenRouter
backend with nothing selected serves nothing. The selection is stored per pool,
so one backend can carry a different model list for chat and for System One.
A pool has one model list, so give OpenRouter its own pool per kind: putting it
in a pool that also holds a self-hosted backend pins that backend to the same
list. The panel warns when the chosen pool has other backends.

Each selected model carries **two optional purchase-price ceilings** — input
and output — plus a provider strategy. An empty side does not filter: with
both empty every provider is eligible and the strategy picks among all of
them; a model that was saved with no ceiling therefore needs no extra
confirmation. What the ceilings are expressed in follows the model: chat and
token-priced transcription use USD per 1M tokens, whisper-class transcription
uses **USD per audio second** (OpenRouter's `pricing.prompt` for a
duration-priced model is a per-second rate; Microsoft's MAI transcription
models are the one catalog exception, quoting an hourly rate that the gateway
divides by 3600). The panel labels each model's columns, ceilings and cheapest
provider with its own unit, and a transcription catalog that mixes both units
shows a separate maximum-price filter for each.

| Strategy | `provider` sent to OpenRouter |
|---|---|
| `cheapest` | `order` preferring the cheapest eligible chat endpoint from the price refresh, or `sort: "price"` when its slug is unavailable. Supports optional `preferred_min_throughput`. |
| `fastest` | `sort: "throughput"` |
| `balanced` | no `sort`; OpenRouter's own effective-cost routing |

Every chat request also carries `max_price` for the ceilings that are set,
plus `require_parameters: true`. OpenRouter can fall back to another provider
within the ceilings if the preferred endpoint cannot serve the request. The
block is **gateway-owned**: unlike the
per-model sampling defaults, a client cannot replace it, because that would
bypass the ceiling the account is protected by. OpenRouter's
speech-to-text endpoint does not apply `max_price`, so a duration-priced
transcription model is guarded by the availability check below instead; the
panel never shows a ceiling that would not be enforced.

A model with no provider under both ceilings is removed from the running
advertised set, so it disappears from `/v1/models`, the chat picker and
routing; a direct API call gets `model_not_found` rather than a silent
downgrade to another model. The selection is kept, so the model returns when a
price drops again. Prices and per-provider performance are re-read every ten
minutes (and on **Refresh prices**); for chat, `max_price` is the hard guard
between refreshes. `max_price` does not cover cache read/write prices or
conditional long-context overrides, so a provider whose cache price exceeds
the ceiling is not excluded by it.

The model editor and usage accounting can also use those observations as USD
rates. Billing uses the latest observation of the cheapest eligible endpoint
for the OpenRouter backend that served the request. This is separate from the
purchase-price ceilings. See [OpenRouter usage rates](admin/models.md#openrouter-usage-rates).

Speech pools get their voice menu from the account too: on every selection save
and catalog refresh, the pool's `offer_voices` is replaced with the
de-duplicated union of the selected TTS models' `supported_voices` (the field
the OpenRouter models API carries for every speech model). The read-aloud
picker therefore offers exactly what the account can synthesise — no manual
voice list to maintain. Transcription models need no such list: the STT
picker is the model list itself.

## Model discovery

Every 5 s, each backend gets a `GET <base_url>/models` probe (with the backend's bearer token, if configured). A backend linked into several pools is probed **once** per tick, and identified once per topology write; every pool's view of it takes the answer by its own model rule. On 200 + a parseable model envelope, the backend's advertised-model set is **replaced wholesale** with the names it lists: OpenAI's `{"data": [{"id": ...}, ...]}` (`data[].id`), or TypeSafe System One's `{"models": [{"name": ...}, ...]}` (`models[].name`), so a TypeSafe-native server such as jeff is discovered without speaking OpenAI's shape. On 401 or non-parseable 200, the backend is marked alive but its model set is left as-is (so a previously-populated set survives a transient parser failure). On network error, timeout, or 5xx, the probe counts toward the unhealthy threshold.

At startup, `health::spawn` runs an initial parallel probe round and awaits it before returning, so the first request lands on a registry that already knows what each backend serves. Worst case (every backend unreachable): AIplane waits the 2 s probe timeout and starts serving with empty model sets, returning `400 invalid_request` until the looping probe populates them. [Backend identification](#backend-profiles-what-kind-of-server-is-this) runs concurrently with that round, on the same 2 s budget, so it costs no extra startup time.

## Backend profiles (what kind of server is this?)

The OpenAI wire is the right abstraction for *requests* and the wrong one for two facts a request depends on. Both were answered for years by assuming vLLM, and both failed in silence against anything else:

- **How much context does this model have?** vLLM reports `max_model_len` per model on `/models`. llama.cpp reports the model's trained context as `meta.n_ctx_train` and the context it was actually started with on `/props`. Ollama reports neither — its context is a server setting (`OLLAMA_CONTEXT_LENGTH`), divided by `OLLAMA_NUM_PARALLEL`, and invisible on the OpenAI surface; its own `/api/ps` does state what the running instance allocated, which on a default install is **4096**. A hosted OpenAI-compatible server states a window only when it chooses to, and then in its own field — `max_input_tokens`, `context_length` or `max_context_length` — which the probe reads from the same `/models` body; most state nothing, and that stays the honest *not reported*. Output caps are not windows: `max_tokens` and `max_output_tokens` cap the answer, and reading one as a context window would shrink a model to the size of its reply. Falling back to the global 32768 guess against a smaller allocation means the server truncates the prompt rather than AIplane compacting it. No error is raised anywhere; the model simply appears to forget the start of the conversation.
- **How is "think harder" spelled?** Ollama re-encodes every request through its own API, so `chat_template_kwargs` never reaches the template no matter which model is loaded. A model called `qwen3:8b` got Qwen's spelling from its *name*, Ollama discarded the field without a word, and the effort control did nothing.

So AIplane identifies the server. `upstreams::profile::detect` fires five cheap GETs (`/api/version`, `/props`, `/v1/models`, `/get_model_info`, `/api/ps`) in parallel and resolves one of `vllm` | `ollama` | `llamacpp` | `sglang` | `generic`. **`generic` is not a failure** — it is the honest answer for hosted providers and anything unrecognised, and it reproduces exactly the pre-profile behaviour.

The operator never configures a profile and never picks a server name from a list. The profile exists so that "context" and "effort" stay one vocabulary in the UI while meaning different bytes on the wire.

| | context window | reasoning spelling | honours `tool_choice` |
|---|---|---|---|
| vLLM | `max_model_len` | from the model name | yes |
| llama.cpp | `meta.n_ctx_train`, capped by `/props` `n_ctx` every tick | from the model name | yes |
| SGLang | `/models`, when present | from the model name | yes |
| Ollama | `/api/ps` `context_length`, per loaded model, every tick | `reasoning_effort`, server-dictated, on a scale with an *off* (`none`…`max`) | **no** |
| generic / hosted | `max_input_tokens` / `context_length` / `max_context_length`, when the body carries one | from the model name | yes |

Only Ollama dictates a spelling. Every other server passes model-specific parameters through untouched, so there the model family really is the right signal and name detection keeps deciding. An explicit `reasoning_style` on `/admin/models` still beats both.

Ollama gets its own style rather than reusing OpenAI's for one reason that shows up in the UI: its scale has an off switch. OpenAI's reasoning models always reason, so that style offers no *off* level and maps a `/v1` client's `off` to the cheapest `"low"`; on Ollama, `none` is what lets *off* mean off.

### Effort levels on the wire

One scale everywhere — `off · low · medium · high · xhigh`, the default `low`:

| level | Qwen (`chat_template_kwargs`) | OpenAI `reasoning_effort` | Ollama `reasoning_effort` | GLM | Anthropic `budget_tokens` |
|---|---|---|---|---|---|
| off | `enable_thinking: false` | `low` (no off; not offered) | `none` | `thinking.type: disabled` | thinking disabled |
| low | `enable_thinking: true`, `reasoning_effort: low` | `low` | `low` | `low` | 2048 |
| medium | `reasoning_effort: medium` | `medium` | `medium` | `medium` | 4096 |
| high | `reasoning_effort: xhigh` | `high` | `high` | `high` | 16384 |
| xhigh | `reasoning_effort: xhigh` | `high` | `max` | `max` | 32768 |

Qwen3.8's chat template knows `low`, `medium` and `xhigh` and thinks at `xhigh` when the variable is missing, so every thinking level names one; templates of earlier Qwen generations ignore it. `high` and `xhigh` differ for Qwen by their tool-round cap and by the per-level token budget an admin sets.

### Thinking budgets

A per-level token budget (`/admin/models`) caps how long a model may think. Anthropic's budget is part of its own request format. For an open-weight model the *server* has to enforce it, and a server that does not know the parameter drops it without an error, so identification records whether and how each backend enforces one (`backend_detected.thinking_budget`):

| server | spelling | enforced when |
|---|---|---|
| vLLM | top-level `thinking_token_budget` | the server runs a `--reasoning-parser` (needed for reasoning output anyway) |
| SGLang | `custom_params.thinking_budget` | the server was started with `--enable-strict-thinking`, which its `/server_info` reports |
| others | — | never: no budget is sent and the admin page hides the fields |

A model is offered budget fields only when every backend serving it enforces the same spelling; a pool where one replica would ignore the cap gets none. The answer is read at identification, so after relaunching an SGLang with or without the flag, save the topology again (or restart AIplane) to re-identify it. Budgets below 1024 tokens are refused: measured on Qwen3.8 under SGLang, a 300-token cap made the model carry on thinking in its visible answer (90 KB of it), while 1000 and more ended cleanly.

`tool_choice` is the third consequence. The final tool round normally keeps the tool definitions in the request and sends `tool_choice: "none"`, because some templates need the definitions present to render an explicit no-tools turn. Ollama has no `tool_choice` field, so on that profile the definitions are **withheld** instead — cruder, and the only thing that actually stops a model calling a tool on the round meant to end the turn.

### Two cadences, because two different things are being learned

**What a server *is*** — its profile, version, slot count — changes only when someone reconfigures it. That is read on every topology **write** (the admin save → `apply_topology` → `health::spawn`), and previewed by the backend editor's **Test** button. Results are persisted (`backend_detected`, migration 0067) and re-seeded at boot, so an instance that starts while a backend is down still knows what that backend is rather than reading back as `generic`.

**What a server currently *has loaded*** is runtime state, and is read by the existing 5 s health probe, on the same tick and concurrently with `/models` (`BackendProfile::context_endpoint` says where). This is not a refinement: Ollama loads models on first use, so at save time `/api/ps` reports nothing at all. Reading the context only at identification would leave every model with no window and drop it onto the 32768 guess against a 4096 allocation — the failure this feature exists to remove, arriving through its own refresh policy. A model used for the first time now has its real window within five seconds.

Because the probe keeps the readings current, nothing needs applying after a server is reconfigured: raise `OLLAMA_CONTEXT_LENGTH`, restart, and AIplane follows within a tick. The **Test** button is a preview against the address being *typed*, which is the one thing the probe cannot offer — it only knows about backends that are already saved.

A profile is only ever overwritten by a *positive* identification. `detect` cannot fail — an unreachable server comes back as `generic` — so writing that result would undo the boot seed milliseconds after it ran, and persist the loss.

### Context window: detected, overridable, and warned about

Resolution order for a model's context window, most specific first:

1. `model_defaults.context_window` — what an operator set on `/admin/models`;
2. what the serving backends reported, capped by what they said they allocated (the smallest wins when several serve the same model — a request may land on any of them);
3. the global `chat.compaction.default_context_window` setting (32768).

An operator may always override. **Lowering** is legitimate — capping a model to save VRAM — and passes without comment. **Raising it above what the backend reports** gets a warning next to the field, because that is the silent-truncation failure in new packaging: nothing here compacts the prompt, and the server discards the overflow without an error.

Where nothing was detected there is no ceiling to compare against, so the field says so rather than inventing a warning. On Ollama that is per model rather than per backend: `/api/ps` answers only for models the server currently has **loaded**, so a model nobody has used yet has no window until it is — at which point the next probe tick supplies one. Everywhere else it means a hosted provider, where an operator has to supply the figure.

### Concurrency

llama.cpp reports its slot count; where that is **below** the configured `max_inflight`, the backend's board row marks it with `▲` and its expanded details name the server's figure.

Ollama has the more dangerous default — one request per model (`OLLAMA_NUM_PARALLEL`), queueing up to 512 rather than rejecting, so the picker sees free slots, keeps dispatching, and back-pressure quietly stops applying, with nothing erroring and everything getting slower. It reports that number nowhere, so **the badge cannot warn about it**. Set `max_inflight` to match `OLLAMA_NUM_PARALLEL` by hand.

### Routing rules

When a request arrives with `model = "X"` and the handler asks for `PoolKind::Chat`:

1. Walk pools where `pool.kind == Chat`.
2. Find the first one with at least one **healthy** backend whose advertised set contains `"X"`.
3. From that pool, the picker strategy orders the candidate set; the first non-saturated backend gets an inflight slot.

If two pools of the same kind advertise the same model, the first one we iterate wins. `HashMap` iteration order isn't deterministic, so production deployments shouldn't rely on a tie-breaker — keep one pool per kind in practice.

## Model aliases

An **alias** is a stable, client-facing name that routes to a real model, decoupling *what clients ask for* from *which model is actually loaded*. The problem it solves: without aliases a client hardcodes `Qwen/Qwen2.5-72B-Instruct`; the day you load `Qwen/Qwen3-235B` instead, the old id vanishes and every connected client `404`s until it's reconfigured. Point clients at the alias `qwen`, swap the loaded model, keep the alias — and nothing downstream changes.

Aliases are edited in one place, **Models & routing → Aliases** (`/admin/models?tab=aliases`), not in the backend form. An alias is a name plus one or more targets; a target is a backend and either a specific real model on it or **Sole model**, which binds to whatever single model that backend serves and survives a model swap. The same alias on several backends forms a **routing group**: the pool picker selects among the alias targets that can serve the request. Both the alias *and* the real id are routable, and both appear in `/v1/models` — asking for the real id still pins that exact model.

When a chat alias resolves to backends with at least two different known context limits, the gateway uses those limits before its pool picker. Capacity waiting and retries keep the context requirement. A context overflow raises that requirement above the rejecting backend's window without putting the backend out of rotation. The next tool round estimates its own request size. An explicit output cap above every known window is refused before dispatch. Backend limits that were not reported cannot establish a context tier. The same health probe values supply the per-model context shown in **Upstreams** and **Aliases**.

There are two forms, and you pick **one per backend**:

- **Bare name** (the GPU norm) — a name with no target (leave the `=target` off, e.g. just `qwen`). It binds to the one model that backend serves, so it needs no target.
- **`name=target`** — required on a **multi-model** backend (e.g. a cloud provider serving many models behind one base URL), where a bare name couldn't tell which model it means. For example `smart=glm-4.6` and `cheap=glm-4.5-air` on two lines.

Both target forms combine freely *across* backends into one group — a sole-model target on a GPU box and an explicit `glm-4.6` target on a cloud box share the same alias group. A real model id always wins over an alias of the same spelling, so the editor refuses an alias whose name is already a real model id. One backend appears at most once per alias; the alias editor shows whether each target resolves right now, and flags one it does not.

When a request routes through an alias AIplane **rewrites the outgoing request body's `model` field to the resolved real id** — upstreams only know their own model ids, never the alias. The response therefore reports the real model that ran, and an `X-Gateway-Resolved-Model` response header records what the alias resolved to (only when it differs from what the client sent). Admin sampling/reasoning defaults key on the **real id**, so aliases inherit them automatically — configure defaults once, under the real model name.

### Alias validation

- **At registry build — refuse to start.** An alias name that collides with a real model id in the topology is invalid. If a backend has a nonempty configured model list in any pool, an explicit target must appear in that backend's effective model list in at least one pool or be discoverable there. An explicit alias is attached only to pools that list its target or discover models. The effective model list uses the backend's own list when set and the pool's list otherwise. OpenRouter uses the operator's model selection.
- **At runtime — log + disable.** A backend's real model set is discovered from its `/models` probe, so some conflicts can't be known at boot. A *bare* alias needs **exactly one** effective model to bind to, and both other counts disable it: more than one is ambiguous (`ERROR` — give it an explicit target), and **zero** means the backend advertises nothing at all (`WARN`), which is almost always a probe that never returned data. Detection runs when the probe updates the model set — on the transition only, not every probe.

### The two ways an alias goes quiet

Both of these produce an alias that is configured, listed in the editor, and routes nowhere. Together they caused a production outage, so the upstream board flags them twice: the pool band's problem strip names every alias that routes nowhere (`backend:alias`), and the backend's expanded row shows the affected chip in amber, with a tooltip naming the target that the backend does not advertise.

- **A bare alias with nothing to bind to.** The classic cause is an `api_key_env` naming a variable that isn't set: `/models` answers `401`, which counts as *reachable* — so the row shows its green lamp — while the model set stays empty, so the alias binds to nothing and clients get `404`. The row also names the rejected credential (*Key rejected*) and the empty model set (*No models advertised*), and the pool band lists the backends whose key was rejected or which advertise nothing.
- **An explicit target that isn't served.** `default → qwen-32b` against a server that advertises `unsloth/Qwen3.8-27B-NVFP4` looks completely correct in the alias editor. Self-hosted servers report full repo paths, not the short name anyone would guess, so use **Test connection** in the backend editor: it calls the upstream with the credentials currently typed in, reports the HTTP status and whether authentication was accepted, and lists the exact model ids to pick from when defining the target.

## Fallback models

Two independent safety nets for two different failures. Both are optional; leaving them unset reproduces the previous behavior exactly (`404` / `503`).

- **Unknown-model fallback (per kind).** When a request names a model that is neither a real id nor any alias, substitute a configured default *for that request kind*. Answers "the client asked for something we've never heard of" — a typo, or a model that got renamed. Unset ⇒ `404 model_not_found`. Set these in the **Fallbacks** tab on `/admin/models?tab=fallbacks` (one auto-saving picker per kind).
- **Offline fallback (per pool).** When a model *is* known but no healthy backend can currently serve it, spill to a backup model — typically a different tier (local GPUs down → a cloud model). Answers "we know this model, our capacity for it is just down right now." Unset ⇒ `503`. Set it in the pool editor's **offline fallback** field.

For example: an unknown chat model routes to `qwen` and an unknown embedding model to `text-embedding-3-small` (leave a kind's picker empty to keep returning `404`); a chat pool whose replicas all go down spills to `glm-4.6`.

A fallback target is **re-resolved through the normal path**, so it may itself be an alias/group and lands on whatever healthy pool serves it. Fallback is a **single hop**: if the fallback target is *also* unavailable, AIplane returns the original `404`/`503` rather than chaining — no loops. Saturation (a healthy model whose backends are all at `max_inflight`) is **not** a fallback trigger — that stays a `503`, so a request never silently downgrades to a weaker model under mere load. Note the RAG embedding path deliberately does **not** apply `fallback_offline`: embeddings from a different model aren't comparable and would corrupt the index.

### Resolution order

The alias group is itself the first line of resilience: with `qwen` on both `gpu-a` and `gpu-b`, one backend failing still routes to the other — `fallback_offline` only fires when the *whole* group is down.

```mermaid
flowchart TD
    A["request: model = M, kind = K"] --> B{"M is a real id, or an alias<br/>on a backend of kind K?"}
    B -- "yes — a healthy backend serves it" --> C["acquire in-flight slot<br/>rewrite body model → resolved real id<br/><b>forward upstream</b>"]
    B -- "no healthy backend" --> D{"is M known to a pool of kind K?<br/>(i.e. all its replicas are down)"}
    D -- "yes — known but offline" --> E{"pool.fallback_offline set?"}
    D -- "no — M is unknown" --> F{"[fallback].K set?"}
    E -- yes --> G["re-resolve the fallback target<br/>(single hop — no chaining)"]
    E -- no --> H["503 — no healthy backend"]
    F -- yes --> G
    F -- no --> I["404 model_not_found"]
    G --> C
```

## Health checks

The same probe drives liveness *and* discovery. Three consecutive failures mark a backend `unhealthy`; one success returns to `healthy`. Unhealthy backends are skipped both for routing and for discovery (their previous model set lingers but doesn't contribute matches because the registry filters by `is_healthy()`).

For backends that don't serve `/models`, override `health_path` per backend and [configure their models](#configured-models). The probe then marks liveness from the HTTP status alone.

## Picking strategies

All three skip backends that are unhealthy, drained for maintenance, or not advertising the requested model, and all three respect `weight`.

- **`prefix_affinity` — recommended for chat pools with several self-hosted replicas.** Sends a conversation back to the replica that already holds its KV prefix. Each vLLM instance caches prefixes separately, so an agent session whose consecutive turns alternate between two GPUs pays a *full prefill on every turn* — the balancing costs far more than it saves, and it is invisible: every request succeeds, just slowly and on cold caches. See [How prefix affinity decides](#how-prefix-affinity-decides).
- **`least_inflight`** (the default): in-flight count per backend, normalised by `weight`; lowest wins, **ties broken round-robin**. The tie-break is load-bearing, not a refinement: `inflight` counts what is running *right now*, so a client that waits for each answer before sending the next finds every backend at zero every time, and a plain sort resolved all of those ties to the same backend — one GPU at 100%, its twin idle.
- **`round_robin`**: weighted rotation — a backend with `weight = 3` takes three turns for every one its `weight = 1` neighbour takes.

### How prefix affinity decides

Two mechanisms, in priority order, because they answer different questions and the better answer is not always available.

**1. An exact conversation key, when something can supply one.**

- `x-aiplane-affinity: <anything>` on the request (the former spelling `x-gateway-affinity` is still read). Any value works — a uuid, a pid, a branch name — it is hashed, not interpreted. Claude Code reads `ANTHROPIC_CUSTOM_HEADERS` once at launch, so one value per terminal is exactly one value per session:

  ```bash
  ANTHROPIC_CUSTOM_HEADERS="x-aiplane-affinity: $$-$(date +%s)" claude
  ```

- AIplane's own chat UI needs no header: it keys on the conversation's session id, which it already owns.

Keys map onto backends by **weighted rendezvous hash**. Rendezvous rather than a modulo or a hash-ring position because draining one replica must move only *its* share — anything else reshuffles the whole pool and cold-starts every conversation at once.

**2. Otherwise, block-wise prefix matching.** The prefill (system prompt plus every message, in order) is split into 64-character blocks, chained into a rolling hash, and each replica is scored by how many *leading* blocks it was recently sent. Longest match wins, provided at least 30% of the prompt matches; below that there is little cache to preserve and the request is load-balanced instead. The index is per pool, approximate, TTL'd at 10 minutes and capped — it records what AIplane *sent*, not what a replica still holds, because a real KV cache evicts without telling anyone. Being wrong costs one ordinary prefill, which is what load-only routing pays every time anyway.

Deriving the key from the request rather than from a client id is not a shortcut — nothing in either wire format identifies a conversation. `metadata.user_id` exists but is per *user*, the wrong granularity exactly when it matters: several parallel agent sessions from one person would collapse onto one replica.

Prefix matching gets two things an exact key cannot:

- **Cross-session sharing.** Several agent windows on one repo send the same enormous system prompt. Whichever replica already holds those blocks can start a brand-new session warm.
- **Recovery after a rewrite.** Compaction, an edited turn, a branch — each changes the conversation's opening, so a sticky key re-rolls and the session lands cold. Block matching still matches the unchanged head of the prompt and stays put.

**The load valve.** Cache locality is overridden only when the imbalance is real: a replica must be both **≥ 4 in-flight requests per unit of weight** above the least-loaded one **and** more than **1.5×** its load. Both tests are needed. The absolute one alone spills on noise once every replica is busy; the relative one alone spills far too eagerly when the pool is nearly idle, where 0 vs 1 in flight is a ratio of infinity and means nothing. The thresholds and the 30% match ratio follow SGLang's `balance_abs_threshold` / `balance_rel_threshold` / `cache_threshold`, whose defaults are the same shape.

**Prior art.** This is the design inference routers converged on: [SGLang's cache-aware policy](https://docs.sglang.io/advanced_features/sgl_model_gateway.html) keeps an approximate radix tree per worker and switches to shortest-queue on imbalance; [llm-d's `approx-prefix-cache-producer`](https://llm-d.ai/docs/architecture/advanced/kv-management/prefix-cache-aware-routing) splits the prompt into fixed-size blocks, chains a rolling hash and keeps an LRU index of prefix hash → pod; [vLLM's production-stack](https://docs.vllm.ai/projects/production-stack/en/latest/use_cases/prefix-aware-routing.html) calls it prefix-aware routing and offers session stickiness alongside it. This AIplane takes the llm-d shape, which needs neither a tokenizer nor model-server cooperation. Two findings from that work shaped the details above: SGLang measured **69% → 96% cache hits and 678 → ~1080 output tokens/s** on a multi-turn coding-agent benchmark once conversation affinity was explicit rather than derived ([sgl-project/sglang#26263](https://github.com/sgl-project/sglang/issues/26263)) — which is why the header exists and is preferred; and the same issue records the failure mode of keying on the first message only, where decisions end up dominated by the system-prompt overlap every session shares rather than the multi-turn prefix that actually drives reuse — which is why the chain covers the whole prefill.

**Seeing what it decided.** Every response carries `X-Gateway-Backend` naming the replica that served it — except on the streamed tool-loop path (`/v1/messages` or `/v1/responses` with `stream: true`), where the routing decision happens inside the already-started stream and there is no header left to set; read those from the usage table or the per-backend counters on `/admin/upstreams`. Turning on `RUST_LOG=aiplane_core::server::upstreams::registry=debug` logs each decision and its inputs:

```text
prefix-affinity: too little of this prompt is cached anywhere — balancing  blocks=102 best=0
prefix-affinity scoring  blocks=137 best=102 scores=[("qwen", 102, 42), ("qwen-gpu0", 60, 0)]
prefix-affinity: the match is shared boilerplate, not this conversation — balancing  blocks=102 best=60
```

The triples are `(replica, total matched blocks, conversation-specific blocks)`. The middle line is a conversation being returned to the replica holding its history; the last is a *new* conversation whose only match is the shared system prompt, correctly being balanced instead.

**One transient to expect.** The second conversation ever seen follows the first onto the same replica. A prefix only becomes recognisable as shared once two conversations have extended it differently, and the second one *is* that divergence — so it is routed before the evidence exists. From the third onwards, new conversations balance. Verified live: five conversations, two on one replica and three on the other, each stable across its turns.

**What is not implemented.** Token-exact matching (llm-d's "precise" mode reads vLLM's KV-cache events over ZMQ) and prefill/decode disaggregation. Both need model-server cooperation this AIplane deliberately does not require.

Note that a **broken alias silently removes a backend from every strategy's candidate set**: `serves_model` is false for it, so the picker never considers it. A pool of two replicas where one backend's alias points at a model it does not serve keeps answering every request, on half the hardware. The upstream board shows this on the pool band: its models stat drops to `1/2 models`, and the band's problem strip names each advertised model that not every backend can serve.

## In-flight accounting + back-pressure

A backend's `max_inflight` is a hard cap. When every backend in a pool that advertises the requested model is at cap, or none is available, AIplane **holds the request** and retries routing until one frees up — see [Waiting out an outage](#waiting-out-an-outage).

## Waiting out an outage

A GPU box restarting, a model being swapped, an upstream that OOMs and comes back: these are seconds-to-minutes outages, and the request that arrives during one is almost always still worth serving thirty seconds later. Failing it immediately pushes the whole problem onto the client, and for an agent client that is expensive — an interactive turn that loses its request loses the tool loop it was in the middle of.

So AIplane parks it. `upstreams::wait::route_or_wait` retries the normal routing decision every 250 ms until a backend is available or the budget runs out. Nothing has been written to the client at that point — not a byte, not a status line — so a request that waits and then succeeds is indistinguishable from a slow one and the client's stream starts normally.

- **Budget**: `gateway.upstream_wait_secs`, default `120`. `0` restores fail-immediately behaviour. Keep it well below the client's own request timeout; the point is to absorb outages the client would otherwise see, not to out-wait the client.
- **Only capacity failures wait.** An unknown model name is a typo or a misconfiguration, and waiting for it would turn a clear `404` into a long hang.
- **No slot is held while parked** — a parked request costs a task and a timer, nothing on the backend.
- **Recovery latency is the probe's, not the poll's.** A backend that is known down is re-probed every second rather than every five, because that interval is what every parked request pays.
- **A replica that fails to answer costs a retry, not the request.** A dispatch
  that dies at the socket, or an upstream that answers `502`/`503`/`504`, has
  produced nothing — so AIplane takes that replica out of rotation and asks
  another, up to twice. This holds on the **streamed** path too, where the
  response headers left long ago: a `send()` that fails has emitted no frames,
  so there is nothing to duplicate. Only a failure *after* frames have been
  forwarded is unrecoverable.
- **Past the budget the answer is still retryable**: `/v1/messages` returns `529 overloaded_error` with `Retry-After`, `/v1/chat/completions` and `/v1/responses` a `503` with `Retry-After`, so the client's own backoff continues where AIplane left off. Never a `4xx` — a `404` is the one thing no SDK retries.

### Verified against two live replicas

With one replica of a two-replica pool killed, requests are served by the other
with no client-visible error (`X-Gateway-Backend` shows the switch, the heartbeat
logs `DEGRADED … qwen=1/2`).

With **both** killed and no fallback configured, a streamed request was held
open for the whole outage and completed normally the moment one replica came
back — `HTTP 200`, real model output, no error at any point. That is the
behaviour an agent client needs: an upstream restart becomes a pause in the
turn, not the end of it.

Note the interaction with `fallback_offline`: on a pool that has one, a full
outage **does not park at all** — it re-resolves to the backup model
immediately, which is better than waiting. Parking is what happens when there is
nothing to fall back to.

### An outage must never look like a missing model

Model discovery is per-process, so an instance that *started* while a backend was down would know of no models at all: the request would get `404 model_not_found` ("that model does not exist or you do not have access to it"), which clients do not retry and which sends the user to check their configuration rather than the GPU. The model would also vanish from `GET /v1/models`.

The last model set each backend was seen serving is therefore persisted (`backend_probed_models`, migration 0062) and seeded into the registry on boot. That gives a restarted instance exactly the in-process behaviour: the model stays **known** (listed, and `503` while down) without being **routable** — health is still granted only by a live probe. A backend whose loadout changed while AIplane was down self-corrects on its first successful probe, which replaces the remembered set wholesale.

## Maintenance switch

Each backend has a **Serving traffic** toggle on `/admin/upstreams`. Off means "do not route here", and nothing else: the row keeps every setting, the health probe keeps running (so the page still shows whether the box is back), and the models it serves stay *known* to AIplane. A request for one therefore lands on a sibling backend, or — if this was the last one — waits out the drain as a temporary outage rather than a missing model.

It takes effect on the **next request**: a maintenance switch that needs a second confirmation step is not a maintenance switch. The flip is written to the database as well, so it survives a restart (`backends.enabled`, migration 0063).

## Streaming caveat

For streaming requests, "in-flight" lasts until the response body is fully drained. Accounting goes through the `Acquired` RAII guard returned by `acquire_for(model, kind)`.

## Transcription (Whisper-style)

`POST /v1/audio/transcriptions` accepts `multipart/form-data` with `file`, `model`, optional `language`, `prompt`, `response_format`, `temperature`. AIplane:
- Verifies auth + RBAC against the `model` field.
- Routes via `acquire_for(model, PoolKind::Transcription)` — same routing layer, same discovery path as chat.
- VAD-trims the audio and forwards the multipart body to the upstream.
- Returns the upstream response as-is.

We do **not** transcode audio in AIplane — upstreams handle the formats they support.

## Operator workflow

- Add, edit, or remove pools and backends at **Models & routing → Upstreams** (`/admin/models?tab=upstreams`; `/admin/upstreams` opens the same board). Every save applies to the running registry immediately — no restart, no apply step.
- Add a model on a backend → it shows up in `/v1/models` and the chat picker within 5 s.
- Drop a model → it disappears from routing within 5 s (next probe).
- Want to verify? Check `tracing` output: every model-set change logs `advertised models updated added=[...] removed=[...] total=N`, and every topology write logs one `identified backend profile=… context_windows=N` per *enabled* backend (drained ones keep what they had).
- Adding an Ollama or llama.cpp backend needs nothing special: point `base_url` at `…/v1`, save, and the context window and effort spelling are worked out for you. A model shows no window until it has been used once — Ollama loads on demand — and then gets one within five seconds. A detected **4096** is Ollama's small-VRAM default and worth raising with `OLLAMA_CONTEXT_LENGTH`, not working around in AIplane.

## Request priority

When `gateway.priority_enabled` is enabled in the DB-backed operator settings, `route_or_wait` orders executable waiting requests High → Medium → Low, FIFO within each class. It retains `PoolAccess`, fallback routing and prefix affinity, and releases canceled queue entries and assigned slots. The queue belongs to one gateway process. Backend configurations use `priority = { mode = "auto" }`, `{ mode = "gateway" }`, or `{ mode = "custom", mapping = { field = "priority", low = 1, medium = 0, high = -1 } }`. Manual mappings require the upstream scheduler to be enabled. See [Request priority](request-priority.md) for capability detection and flags.
