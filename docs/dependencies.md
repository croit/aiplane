# Dependency policy

## Hard rules

1. **No Node in the runtime tree.** The gateway binary and everything it serves at runtime are built without a Node process: Rust for the server, and the SvelteKit SPA (`web/`) is *compiled ahead of time* by Vite into static files the binary serves from `AIPLANE_STATIC_DIR`. Node appears in two build/test-only places, each documented in its section below: the **SPA build toolchain** (`web/package.json`, pinned versions, invoked via the `mise run *-web` tasks) and **test tooling** (Node + `@playwright/cli` via mise's `npm:` backend for the e2e suite). Neither ships in the container image — it carries the binary plus the static build output and nothing else.
2. **Every Cargo dep needs a justification.** Add it to the table below in the same PR that introduces it. A one-line "why" is enough.
3. **Prefer stdlib.** Don't pull in `chrono` for a single `Instant::now()`. Don't pull in `lazy_static` — use `std::sync::OnceLock` or `LazyLock`.
4. **Prefer crates rama already brings in.** rama re-exports `tokio`, `hyper`, `http`, `http-body`, and tower-style traits. Adding features to existing crates doesn't grow the tree — pulling in a parallel implementation does.
5. **No `*` or unbounded version ranges.** Pin a major+minor in `[workspace.dependencies]`.
6. **No `git = "..."` deps in main.** Pre-releases of `rama` are pulled by version from crates.io.

## Allowed runtime dependencies

These are pre-approved; just add them to the relevant crate's `Cargo.toml` (referencing `workspace = true` where possible).

| Crate | Used in | Why |
|---|---|---|
| `aiplane-agents` | `aiplane-tools` | Existing memory tools route personal-agent writes through the owner-scoped agent-memory accessors, without duplicating their SQL or adding a new store. |
| `rama` | `gateway`, `sandbox-runner` (normal and build) | HTTP framework + proxying primitives. Features `http-full` + `tower` everywhere. The `sandbox-runner` adds `grpc` (rama-grpc, the client for ate's control API) and `rustls`, for the connector that its own TLS configuration is handed to ([agent environments](sandbox.md#agent-environments)). rama's `ring` and `aws-lc` features stay off: the runner chooses its crypto provider itself (`rustls`, next row). The gateway itself opens no rama TLS connection. gRPC goes through rama-grpc; `tonic` is not added. |
| `rustls` (`aws_lc_rs`, `prefer-post-quantum`, `std`) | `sandbox-runner` | One TLS configuration for the runner's connections to ate-api and to the ate router, built by the runner and handed to rama's connector: the trust bundle as its only roots, and the pod certificate as the client certificate, so the runner authenticates over mutual TLS. A direct dependency because, with rama's `ring` and `aws-lc` features off, nothing else turns on a crypto provider. The provider is aws-lc-rs: the rustls provider that offers the post-quantum hybrid key exchange X25519MLKEM768, which deployment policy requires of every new TLS client. `prefer-post-quantum` is what puts that group first; without it the provider offers plain X25519 first, and a unit test pins the order. `ring` is not used. aws-lc-rs is already built for `jsonwebtoken`, without cmake or bindgen. The bundles are PEM files, read with `rustls-pki-types` through rustls; the SPIFFE id is read from the certificate with `x509-parser`, which `rama` already brings in and re-exports, so no crate is added for either ([agent environments](sandbox.md#authentication-and-identity)). |
| `rama-grpc`, `rama-grpc-build`, `prost` | `sandbox-runner` (through `rama`'s `grpc` feature; the build crate is a build dependency) | The gRPC client for ate's control API and the code generation of its messages from the vendored `crates/sandbox-runner/proto/ateapi.proto`. They come with rama, so no second gRPC crate family is added. |
| `protoc-bin-vendored` | build only, through `rama-grpc-build` | The `protoc` that compiles the vendored proto. It ships the binary for Linux, macOS and Windows, so the build needs no system protobuf and works offline once the crate is cached. |
| `serde_urlencoded` | `gateway`, `aiplane-api` | Query-string encode/decode: building the `return_to` parameter on the sign-in redirect and parsing the OIDC callback's query. (It used to parse form bodies for the page POST handlers; those are gone.) |
| `tokio` | `gateway`, `cli` | Async runtime. |
| `serde`, `serde_json` | all | Data interchange (OpenAI schema, config). |
| `schemars` (`derive`) | `gateway`, `aiplane-api` and the crates whose types cross `/api/v0` | `#[derive(JsonSchema)]` on the request, response and error types the handlers really (de)serialize, so `GET /openapi.json` describes them from the types themselves rather than from a second, hand-kept contract. Already in the tree via `serde_with`; the `derive` feature adds only its proc macro. |
| `thiserror` | all | Library-style error types, including typed webhook admission errors at the `aiplane-api` boundary; reuses the existing workspace version. |
| `tracing`, `tracing-subscriber` | `gateway`, `cli` | Structured logging. |
| `reqwest` (rustls, stream) | `gateway`, `cli` | Outbound HTTP — upstream LLM calls (gateway) + gateway-API calls (cli). TLS is rustls with the aws-lc-rs provider and the OS trust store via `rustls-platform-verifier`; both were already pulled in by `jsonwebtoken` and rama, so reqwest adds no build inputs of its own. See `crates/aiplane/src/rama_server/proxy.rs` for why AIplane keeps reqwest rather than driving rama's client side directly. |
| `openidconnect` | `gateway` | OIDC discovery + code exchange. The Rust ecosystem's standard. |
| `sqlx` (sqlite, runtime-tokio-rustls, macros, migrate) | `gateway` | Persistence for users, gateway tokens, sessions, pending_logins, audit log. |
| `hmac` + `sha2` | `gateway`, `aiplane-api` | HMAC-SHA256 for the signed session cookie; SHA-256 for indexed bearer-token lookup and opaque agent access revisions, preventing stale editors from replacing newer tool rules. Tokens are 256-bit OS-random opaque strings, so argon2id would only add CPU cost without security gain. |
| `rand` (with OsRng) | `gateway` | Session IDs and new gateway tokens from the OS RNG. |
| `aes-gcm` | `gateway` | AES-256-GCM for at-rest secret sealing (`server::crypto`: MCP OAuth tokens, connector secrets, backend API keys) and AES-128-GCM for Web Push payload encryption (`aiplane_features::server::push`, RFC 8291). |
| `p256` (+ `ecdh`) | `gateway` | Web Push (`aiplane_features::server::push`): P-256 ECDSA (ES256) for VAPID request signing (RFC 8292) + P-256 ECDH for payload encryption (RFC 8291). Already in the tree via `jsonwebtoken`; the `ecdh` feature is the only real addition. |
| `mail-parser` | `aiplane-features` | Mailing-list RAG source: RFC 5322 + MIME parsing for HyperKitty mbox archives. Hand-rolling multipart walking, transfer-encodings and charset transcoding is a bug farm — the real `ceph-users` archive is 100% multipart across eight years of mail clients. Pure Rust; 1.0 drops `encoding_rs` for `encodify` (charset transcoding) and adds `hashify`, `simdutf8` and `memchr` (the last already in the tree). |
| `flate2` | `aiplane-features`, `gateway` (dev) | Gunzip for the `.mbox.gz` archive exports; the dev-dependency is the integration test gzipping a fixture archive to serve. Already in the tree transitively. |
| `sha1` + `data-encoding` | `aiplane-features` | HyperKitty derives a message's permalink as `base32(sha1(Message-ID))`, so citations are computed offline rather than costing a request each. Both already in the tree transitively. |
| `hkdf` | `gateway` | HKDF-SHA256 key schedule for RFC 8291 Web Push payload encryption (`aiplane_features::server::push`). Already transitive via `elliptic-curve`. |
| `base64` | `gateway` | base64url (no-pad) for the Web Push wire format (`aiplane_features::server::push`): VAPID JWT segments, the VAPID public key, and decoding subscription keys. Unconditionally in the tree already via `reqwest`/`hyper` (see the note below on why the crate is used). |
| `uuid` (v4, serde) | `gateway` | Stable IDs for tokens. |
| `url` | `gateway` | OIDC redirect-URI construction and parsing. |
| `clap` (derive) | `sandbox-runner` | Argument parsing. The standard. |
| `toml` | `aiplane-core`, `aiplane-features`, `aiplane-tools` | Operator-authored TOML: model request defaults, ComfyUI and Typst manifests, TOML documents the document tool edits. |
| `anyhow` | `gateway`, `sandbox-runner` (binaries only) | Error chains in binary code paths. **Not** allowed in `shared` or any code whose errors cross an API boundary — those use `thiserror`. See `docs/errors.md`. |
| `jiff` | `gateway`, `shared` | Timestamps, durations, TTLs (token expiry, health-check intervals, audit-log times). Chosen over `chrono` and `time` for the cleaner API and serde support. |
| `jsonwebtoken` | `gateway`, `aiplane-core`, `aiplane-runtime` | RS256 verification of OIDC ID tokens (via `openidconnect`'s plumbing) and signing of test-only ID tokens in `tests/oidc_integration.rs`; HS256/RS256/ES256 verification of an embedding website's identity tokens (`agents::verifier::host_jwt`), including its `jwk` module for JWKS keys. Already in the workspace — the runtime crate only references it. |
| `multer` | `gateway` | Streaming multipart parser for `/v1/audio/transcriptions`, `/v1/audio/translations`, and the chat composer's attachment submit (`POST /api/v0/chat/sessions/{id}/messages` is `multipart/form-data` when there are files, so each lands as a `name=attachment` part alongside the `model` + `message` text fields). |
| `rust-s3` (tokio-rustls-tls) | `gateway` | S3 (or S3-compatible) client for chat attachment uploads. Each attached file lands at `<key_prefix>/<turn_id>/<filename>`; the resulting object URL is what goes into OpenAI's `image_url` content parts + the `[gw-attachment …]` marker we persist in `chat_turns.user_text` for history replay. Path-style requests so MinIO/Backblaze work without DNS gymnastics. |
| `futures-util` | `gateway` | Stream + sink combinators used in the proxy streaming path. |
| `bytes` | `gateway` | `Bytes`-typed bodies for rama handlers. |
| `markdown` | `session-core` | CommonMark→HTML on the one server-side path that still produces HTML: conversation export (`session_core::export`, which feeds the Markdown/PDF downloads). GFM features (tables, strikethrough, autolinks); raw HTML and `javascript:` / `vbscript:` URLs rejected by default so a `<script>` inside LLM output renders as escaped text. The chat UI itself renders markdown in the browser now (`marked` + `dompurify`, see the SPA table below) — the JSON wire carries the raw text. |
| `earshot` | `aiplane-features` | Pure-Rust neural VAD (~110 KiB, no ONNX runtime) on the transcription upload paths (`/v1/audio/transcriptions`, the chat composer, the embed widget's `/api/v0/embed/transcribe`). Strips leading/trailing silence + clips long pauses before forwarding to Whisper, since silence is the dominant source of Whisper hallucinations. |
| `symphonia` | `aiplane-features` | Pure-Rust audio format probing for transcription billing. Reads frame counts and sample rates from WAV, MP3, FLAC, Ogg/Vorbis, and ISO-MP4 uploads when providers omit duration; decoder features are limited to common transcription formats. |
| `lumis` (`default-features = false` + explicit grammar list) | `session-core` | Syntax highlighting for fenced code blocks in exported conversations. Enables nearly all tree-sitter grammars but excludes `lang-caddy` (GPL-3.0, license-incompatible with our AGPL-3.0 binary). See [Notes](#notes-on-specific-deps) for the licensing/build trade-off and theme handling. |
| `regex` | `session-core`, `aiplane-runtime`, `aiplane-tools`, `aiplane-features` | Already a transitive dep via `tracing-subscriber`'s env-filter, so pulling it in explicitly costs nothing. Used for attachment-marker parsing, RAG chunk matching, and sandbox output scanning; in `aiplane-features` also the classification word lists, stamp matching and pattern candidates. |
| `ip2location` | `gateway` | Reads an IP2Location LITE DB11 `.BIN` (memory-mapped, sync, `Send + Sync`) to resolve a caller's source IP → coarse city/country/lat-lon for the `get_user_location` tool. Optional at runtime: with no DB file the feature is simply inactive. |
| `notify` | `gateway` | Filesystem watcher that hot-reloads the GeoIP `.BIN` when it changes (operator drop-in or the weekly updater) without a gateway restart. Cross-platform backend (inotify/FSEvents/…) via default features. |
| `zip` (default-features off, `deflate` only) | `gateway` | Unpacks the IP2Location LITE distribution downloaded by the optional weekly GeoIP updater. `deflate`-only — the LITE archives use standard deflate, so the C-backed bzip2/lzma/zstd codecs in zip's defaults stay out of the tree. |
| `async-trait` | `session-core`, `aiplane-runtime`, `gateway` (dev: the `AgentTurnRunner` test double), `sandbox-runner` | Trait `SessionDriver` has an async method that needs to be `dyn`-compatible (we hand `Box<dyn SessionDriver>` to the spawned worker harness). Native async-fn-in-traits is dyn-safe in latest Rust but `async_trait` makes the lifetime semantics explicit and the trait shape Rustfmt-stable. |
| `fluent-templates` | `session-core` | UI i18n (`session_core::i18n`). `static_loader!` embeds every locale's `.ftl` files into the binary at compile time (no runtime filesystem access) and gives the `Loader::lookup`/`try_lookup`/`try_lookup_with_args` API the `t`/`t_args` wrappers call. Chosen over simpler flat-map i18n crates (e.g. `rust-i18n`) because Fluent correctly handles locale plural/grammar rules — notably Russian's `one`/`few`/`many`/`other` split, which a plain `HashMap<key, String>` can't express. |
| `fluent-bundle` | `session-core` | Not re-exported by `fluent-templates`, so pulled in directly to construct `FluentValue`/the args map `t_args` takes for interpolated/pluralised messages (`i18n::args(...)`). Same version `fluent-templates` depends on internally — pinned together in `[workspace.dependencies]` so they can't drift. |
| `usearch` (default-features off) | `gateway` | In-process HNSW vector index for the RAG subsystem (one index file per collection, mmap'd on open). Single-header C++ statically linked via the crate's build.rs — no runtime `.so` / `.dylib`, no network at build time, single static gateway binary preserved. `default-features = false` drops `numkong` (Unum's SIMD helper); its FP8 / SME-dispatch C files segfault Apple-Silicon clang. usearch falls back to its built-in distance kernels — plenty for codebase RAG at tens of thousands of chunks per collection. `simsimd` and `openmp` deliberately off. |
| `pdf-extract` | `gateway` | Pure-Rust (via `lopdf`) text-layer extraction for the `fetch_attachment` PDF reader's default `mode="text"` tier. No native deps; a born-digital PDF reads back like any text attachment. |
| `pdfium-render` | `gateway` | Optional `mode="images"` escalation tier for the `fetch_attachment` PDF reader: rasterises scanned-PDF pages for a vision model when the text layer is empty. The one runtime native-library exception to the static-binary rule (loads Chromium's `pdfium`, BSD-3, dynamically). See [Notes](#notes-on-specific-deps). |
| `image` (default-features off, `png` + `jpeg` + `webp`) | `aiplane-api`, `aiplane-features`, `aiplane-tools` (`aiplane`: dev, test fixtures) | Encodes the bitmaps `pdfium-render` produces to PNG for the vision `image_url` parts; renders the QR tool's codes; decodes and resamples the operator's raster logo uploads (branding) before they land in the database. Version matches `pdfium-render`'s `image_latest` so the two unify on one copy. |
| `qrcode` (default-features off) | `aiplane-tools` | Pure-Rust QR matrix generation for the `generate_qr_code` tool (URL, WiFi, vCard, SEPA). Default features are off: the tool rasterises the matrix itself through `image`, so the crate's own encoder is not pulled in. |
| `quick-xml` | `aiplane-features` | WebDAV `multistatus` parsing for the fileshare RAG source (Nextcloud) and the classification XML text extractor. XML is a correctness and security bug farm (entities, namespaces, encodings); a hand-rolled reader is the wrong place to save a dependency. |
| `libc` | `sandbox-runner` | The sandbox workspace uses the `*at` family (`openat`, `renameat`, `mkdirat`) with `O_NOFOLLOW` to keep a run inside its own directory, plus `geteuid` for the root check. `std` has no `*at` API, so there is no stdlib substitute. |

### Notes on specific deps

Detailed rationale that's too long for the table cells above.

**`lumis` — grammar set, licensing, and themes.** We enable lumis' full `all-languages` set **minus `lang-caddy`**: `tree-sitter-caddy` is GPL-3.0, the only copyleft grammar in the set, and would force the binary to GPL — incompatible with our AGPL-3.0 license. The remaining ~116 grammars (all MIT/Apache-2.0) compile via build.rs, adding a few seconds to cold builds. The trade-off is accepted so anything an LLM emits (svelte, zig, terraform, kotlin, …) renders coloured rather than monochrome; only Caddyfile blocks fall back to plain text. Highlighting is rendered to inline-styled spans by the render post-pass, so no client-side highlighter is shipped. Light/dark switching uses `HtmlMultiThemesBuilder` with `tokyonight_day` + `tokyonight_night` and `default_theme = "light-dark()"`, so the browser flips colours from the document's `color-scheme` (which `app.css` sets per `data-theme`) without a re-render.

**`fluent-templates`/`fluent-bundle` — transitive `once_cell`.** The Fluent stack's own transitive deps (`unic-langid-impl`, `intl-memoizer`) use `once_cell` internally. The "explicitly not allowed" rule below is about *direct* additions to code we write — it doesn't reach into an approved crate's own dependency choices, so this isn't an oversight of that rule.

**`base64` — why the crate, not a hand-rolled helper.** `reqwest`/`hyper-util` pull `base64` unconditionally, so it is compiled regardless; a hand-rolled helper saves no dependency. `rama_server::session` (and an OIDC test) carry a tiny inline `base64url_nopad`. `aiplane_features::server::push` needs both base64url encode **and** validating decode across several call sites (VAPID JWT, subscription keys), where the crate's `URL_SAFE_NO_PAD` engine is safer than growing the hand-rolled helper. The existing inline helpers are left as-is (not worth the churn); new code uses the crate.

**`pdfium-render` — the runtime native-library exception.** This is the one runtime native-library exception to the static-binary rule. It loads Chromium's `pdfium` (BSD-3) *dynamically at runtime* via pre-generated bindings, so there's no bindgen/clang at build time and the build never needs the lib. It's optional: with no `pdfium` deployed, the `mode="images"` tier returns a clean "renderer unavailable" note (`server::pdf::bind_pdfium`) and the text tier is unaffected. Operators enable it by dropping `libpdfium` on the system search path or pointing `PDFIUM_LIB_PATH` at it.

## Allowed dev-dependencies

| Crate | Used in | Why |
|---|---|---|
| `wiremock` | `gateway` tests, `sandbox-runner` tests | Mock upstream LLM endpoints and the OIDC IdP (`tests/oidc_integration.rs`); in the sandbox runner, the mock ate router that receives the requests forwarded to agent environments. The mocking exception to "minimize deps". |
| `rcgen` (`aws_lc_rs`, `pem`) | `sandbox-runner` tests | Creates the throwaway certificate authority, the server certificate and the pod certificates for the in-process stand-ins for ate-api and its router: the ones the runner must present, a rotated one, and the ones it must refuse. Signed with the same aws-lc-rs provider. |
| `tempfile` | tests | Scratch directories for SQLite + credential-file tests. |
| `http-body-util` | tests | `BodyExt::collect()` for draining rama response bodies in tests. |
| `rsa` (features: sha2) | `gateway` tests | Generates a throw-away RSA keypair per OIDC integration test run: the public half feeds the mock JWKS endpoint, the private half signs the ID token AIplane verifies. Test-only; never linked into the binary. |

## Test-tooling carve-out (Node + Playwright)

Pinned in `mise.toml`:

| Tool | Why |
|---|---|
| `node = "24"` | Runtime for the Playwright lib + Node's built-in `node:test` runner. |
| `npm:@playwright/cli` | Brings in the `playwright` JS lib + the chromium-headless-shell download. |

Used by:
- `e2e/*.test.mjs` — Playwright-driven browser tests for the SPA + plain-fetch tests for the public HTTP surface. Run via `mise run e2e`.
- `mise run test-web` — Node's own `node --test` (with type stripping) over the SPA's `web/src/lib/*.test.ts` unit tests. No test framework dependency, no jsdom.
- `.claude/skills/take-screenshots/screenshot.mjs` — generates the README screenshots (`docs/img/*.png`) against the seeded `dev_ui` example. See that skill for the flow.

None of these touch `web/node_modules`: the Playwright scripts `import` the library directly out of the mise tool's install directory (path overridable via `$PLAYWRIGHT_DIR`), and `test-web` runs on Node alone. The SPA's `package.json` is for building the SPA, not for testing AIplane. Adding any other Node tool needs the same justification step as a Cargo dep.

## SPA build dependencies (`web/package.json`)

Compiled away at build time — nothing here runs in production; the container
image contains only the Rust binary plus the static `target/frontend/build/`
output (see the Dockerfile).

| Package | Why |
|---|---|
| `svelte`, `@sveltejs/kit`, `@sveltejs/adapter-static`, `@sveltejs/vite-plugin-svelte`, `vite` | The SPA framework + static-output adapter. Output is plain files; no Node server at runtime. |
| `tailwindcss` + `@tailwindcss/vite` | The styling stack, compiled to one content-hashed CSS bundle. The Vite plugin scans `web/src` itself, so there are no `@source` globs to keep in sync. The SPA's component classes live in `web/src/app.css` on the croit-identity tokens; the embed widget (`web/embed`) keeps its own daisyUI theme in `web/embed/embed.css`, because it is a standalone bundle that must not pull in the SPA. |
| `marked` | Client-side Markdown rendering of chat replies: the JSON event wire carries markdown text, and rendering moved to the client by design. |
| `dompurify` | Sanitises `marked` output before `{@html}` — model output is untrusted input like any other. |
| `typescript`, `svelte-check`, `@types/node` | `mise run check-web` / `mise run test-web` gates. |
| `deepmerge` (patched, `web/vendor/`) | Transitive build dependency of `@sveltejs/vite-plugin-svelte`. Upstream 4.3.1 has no fixed release for GHSA-gcqx-w48m-w2h4 (prototype poisoning in `mergeObject`, low, build-time only); `web/package.json` depends on the patched tarball and overrides the transitive copy. Drop the override once upstream publishes a fix. |

## Explicitly not allowed (yet)

| Crate | Why not |
|---|---|
| any npm package at **runtime** | The image ships the Rust binary plus static files. Everything in `web/package.json` is compiled away by `vite build`; a package that needs a Node process, or that must be fetched by the browser from a CDN, does not belong here. |
| `chrono`, `time` | `jiff` is the chosen time crate. Don't mix. |
| `lazy_static`, `once_cell` | `std::sync::OnceLock` / `LazyLock` cover it. |
| `jsonschema`, `boon`, `valico` | The finish contract (`aiplane_runtime::finish`) validates a run's result with a ~100-line subset validator — `type`, `properties`, `required`, `enum`, `items`, boolean `additionalProperties` — and refuses any other keyword when the contract is built. A full validator would pull in regex engines, URI/format checkers and remote `$ref` resolution for schemas an operator writes by hand. Revisit if contracts need `$ref`, `oneOf` or formats. |
| `serde_yaml` | The formats in use are JSON and TOML; no third one. |
| `figment` | Hand-roll config layering until it stops being trivial. |
| `axum`, `tower-sessions`, `tower-http` | The server stack is rama-only. Sessions are hand-rolled (`rama_server::session`); HTTP-layer concerns ride on rama services. Bringing axum back would mean running two routers in parallel. |
| `dioxus`, `dioxus-primitives`, `dioxus-icons` | Dropped during the rama spike. The UI went server-rendered (plait + datastar) and then, in the SPA migration, to SvelteKit — see `web/` and [`ui.md`](ui.md). Don't reopen this; two UI frameworks is one too many. |
| `plait` | **Removed** with the server-rendered pages. It provided the `html! { ... }` macro that rendered them inline in rama handlers. AIplane produces no HTML for the UI at all: the wire carries JSON, and the SPA owns the pixels. Do not reintroduce it to hand-render a fragment — that is how two UIs start. |
| `datastar` (vendored JS) | **Removed** with the server-rendered pages. It drove `datastar-patch-elements` SSE DOM patches; the SPA gets structured JSON events instead (`session_core::chat_json`) and renders them itself, so there is no `include_bytes!`'d JS bundle left to vendor. |

## Adding a dep — checklist

1. Does an existing dep do this? (Check `cargo tree` first.)
2. Is the crate maintained? (Look at last release + issue traffic.)
3. What's its dep tree? (Run `cargo tree -e features -p <crate>` mentally — if it pulls in 30 transitive crates, push back.)
4. Add a row to the table above with the one-line justification.
5. Pin in `[workspace.dependencies]`, reference via `workspace = true` in member crates.
