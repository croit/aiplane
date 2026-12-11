# Code-execution sandbox

AIplane can let the chat model **run code** — Python, shell, document
generation, headless-browser capture — inside a strongly isolated gVisor
sandbox, and return the results (stdout/stderr + produced files) into the
conversation. Containers are single-use by default; `run_in_sandbox` keeps one
alive across a single conversation turn so the model can iterate (see
[Per-turn container reuse](#per-turn-container-reuse)). It's exposed as these
tools:

| Tool | What it does |
|---|---|
| `run_in_sandbox` | Run arbitrary Python or shell; returns stdout/stderr + any files written. |
| `generate_document` | Markdown → PDF / DOCX / PPTX via pandoc (a safe preset). |
| `capture_webpage` | Headless-chromium screenshot / PDF / text of a URL — one shot, no interaction (needs egress). |
| `browse_page` | A browser session that stays open across tool calls: navigate, read, click, fill, screenshot, console (needs egress). See [Browser sessions](#browser-sessions-browse_page). |
| `convert_document` | Convert an uploaded file (pptx/docx/xlsx/odf/pdf) to PDF / DOCX / TXT / HTML / per-slide images via LibreOffice. |
| `edit_presentation` | Modify an uploaded `.pptx` with python-pptx (`input.pptx` → `output.pptx`). |
| `render_excalidraw` | Render an Excalidraw scene (model-authored or uploaded `.excalidraw`/`.json`) to SVG / PNG / PDF via excalirender. |
| `render_typst` | Compile model-authored Typst (ggplot-style charts via `@preview/gribouille`; can `image()` a staged figure to embed it) to PDF / PNG / SVG. |

### Working on uploaded files

`convert_document` / `edit_presentation` — and `run_in_sandbox` itself — can
operate on files the user uploaded. The model never holds the bytes, so AIplane bridges them in server-side: the **current turn's uploads are staged
into the sandbox working directory automatically** (under their original
names), and the model can pull in a file from **earlier in the conversation**
by passing its attachment id (`<turn>/<file>`, from an `[attached …]` stub) —
`run_in_sandbox` takes an `attachments: [{id}]` array, the presets take an
`attachment_id`. Resolution is scoped to the caller's own chat session, and a
per-run input budget (50 MiB) bounds what gets staged. Within a single
conversation turn a `run_in_sandbox` container is kept alive across calls (see
[Per-turn container reuse](#per-turn-container-reuse)), so `/work` persists and
the model can iterate; the staging still assembles a call's declared inputs up
front. On the `/v1` API path there's no session and no S3-backed upload, so
staging is a no-op there and the tools fall back to inline text inputs (the
per-turn reuse still applies — one `/v1` request is one turn).

## Why two services

Executing LLM-generated code is the textbook untrusted-code problem, so the
isolation has to be real. The design is two-layer: an **unprivileged gateway**
that only speaks HTTP, and a **privileged runner** that drives podman.

### What runs where

The runner is a **host process** (a systemd service), *not* a container — so it
never shows up in `podman ps`. It needs *local* podman to select the gVisor
runtime (remote podman over the socket can't pass `--runtime`). The things it
*creates* — the warm-pool sandboxes — are the containers you see.

```
host: llm01
│
├─ systemd services  ── host processes, NOT in `podman ps` ──────────────────┐
│    └─ sandbox-runner.service                                               │
│         listens on 10.88.0.1:9000 (podman bridge gw IP, host-only)         │
│         drives LOCAL podman:  podman run --runtime runsc …  ───────────┐   │
│                                                                        │   │
├─ podman containers  ── these ARE in `podman ps` ──────────────────────│──┐ │
│    ├─ gateway          ghcr.io/croit/aiplane        :8080  ◄─HTTP /run │
│    ├─ qwen / embedding / voxtral   (vLLM model servers) :8002/3/5          │
│    └─ warm pool: N × aiplane-sandbox  "sleep infinity"  ◄──────────┘   │
│         gVisor (runsc) · --network none · uid 1001 · mem/cpu/pids capped   │
│         created + destroyed by the runner, one job each (single-use)       │
└────────────────────────────────────────────────────────────────────────────┘
```

So the three idle `…/aiplane-sandbox  sleep infinity` containers in
`podman ps` **are** the runner's warm pool — proof it's running. To see the
runner itself: `systemctl status sandbox-runner.service` /
`curl 10.88.0.1:9000/healthz`.

### Request flow

```
1. model emits tool_call: run_in_sandbox(code)
2. gateway tool  ──HTTP POST /run (RunRequest JSON)──►  runner @ 10.88.0.1:9000
3. runner pops a warm sandbox (or boots one on demand)           [host process]
4. runner ──podman exec──►  /usr/local/bin/sandbox-agent          [gVisor container]
5. agent runs the code:  uid 1001 · --network none · read-only rootfs
                         · mem/swap/cpu/pids capped · wall-clock timeout
6. agent ──stdout/stderr + produced files (artifacts)──►  runner
7. runner DESTROYS that sandbox (single-use) and refills the pool in the bg
   — EXCEPT a `run_in_sandbox` call keeps its sandbox alive as a turn lease
   (see [Per-turn container reuse](#per-turn-container-reuse))
8. gateway returns stdout to the model; files → S3 chat attachment
                                              + bearer download URL (/v1 path)
```

The runner reads a `/run` body up to `shared::sandbox::MAX_RUN_REQUEST_BYTES`
(96 MiB) and answers `413` past it — a declared `Content-Length` over the limit
before a byte is read, a chunked body the moment its running total passes it.
The limit leaves room for the 50 MiB staging budget once base64 has inflated it;
a compile-time check in the gateway's sandbox client keeps the two in step.
The other direction is capped too: the gateway reads at most 768 MiB of a
runner's answer (`MAX_RUNNER_RESPONSE_BYTES` — the default 512 MiB `/work`,
base64-inflated, with room to spare).

The **gold image** baked for step 4 is a batteries-included "system-engineer
shell": python + data/science stack, LibreOffice, pandoc, typst, ffmpeg, duckdb,
ripgrep/jq, tshark, tesseract OCR, headless chromium. Default per call: **no
network** (and single-use, unless kept alive as a per-turn lease).

### The in-image agent (`sandbox-agent`)

`sandbox-image/sandbox-agent` is a Python-3-stdlib-only program with two modes
around one job implementation (`run_job`), so the code that stages inputs, runs
the interpreter, collects artifacts and clamps streams exists exactly once.

**stdin job mode** (`sandbox-agent`, no arguments) is what the runner drives
today, one process per job through `podman exec -i`: one `RunRequest` JSON in on
stdin, one `RunResponse` JSON out on stdout, then exit. The image's own `CMD`
stays `sleep infinity`, so nothing about the per-job container's uid, read-only
rootfs or entrypoint changes. A request it cannot honor at all — an unsafe input
filename, undecodable base64, an unsupported language, a wrong-typed field — comes
back as a RunResponse with `exit_code: 2` and the reason on `stderr`, never a
traceback. A response over 60 KiB spills to a temp file whose name is the only
thing on stdout, because gVisor truncates `podman exec` stdout at 64 KiB (see
`read_spill` in `backend.rs`). With host-backed scratch the runner sets
`SANDBOX_ARTIFACTS_INPLACE=1` and the agent reports artifact metadata without the
bytes.

**Serve mode** (`sandbox-agent serve [--port N]`, default port 80) is the actor
of a [personal agent environment](agents-environment.md): one long-lived
listener inside one long-lived machine, started by the environment's actor
template rather than the image's entrypoint, which stays `sleep infinity` for
the single-use job path. The environment's own code shares the machine, so the
surface is deliberately tiny and stdlib-only, and it is reachable only from the
runner through the ate router.

| Method | Path | Answer |
|---|---|---|
| GET | `/healthz` | `200` `{"status":"ok"}`. |
| POST | `/run` | The same `RunRequest` as stdin mode, answered as the same `RunResponse` with `200`. An extra field is ignored, `workspace` included. |
| POST | `/workspace` | One `WorkspaceOperation` applied to the environment's workspace. See below. |

Anything else is `404`, and a known path with the wrong method is `405`. Every
non-2xx is the shared error envelope, `{"error":{"message":…,"type":…,"code":…}}`
with `type` `invalid_request_error` for a 4xx and `server_error` for a 5xx, and a
snake_case `code` of `bad_request`, `not_found`, `method_not_allowed`,
`length_required`, `payload_too_large`, `conflict`, `unavailable` or `internal`.
See [error handling](errors.md) for why the message says what was attempted, what
went wrong and what to do.

A `/run` job runs into a fresh `mkdtemp` scratch directory under
`SANDBOX_AGENT_WORK` (default `/work`) which is removed before the response is
answered, so a persistent environment never accumulates a previous job's output
and the produced-file walk never mistakes one for its own. Artifacts are inline
base64 as in stdin mode; `SANDBOX_ARTIFACTS_INPLACE` is ignored, since a socket
response has no reason to be read off a mount. **One `/run` at a time is
deliberate**: one environment is one machine with one workspace and one set of
ports, so concurrent jobs would read each other's half-written files and collide
on anything either serves — and the runner serialises a turn's tool calls anyway.
Read-only workspace operations do answer while a run is in flight.

Body handling: a declared `Content-Length` over 96 MiB
(`shared::sandbox::MAX_RUN_REQUEST_BYTES`) is refused with `413` before a byte is
read, and the body is read in bounded chunks regardless, so a lying header cannot
exhaust the environment. A POST with no `Content-Length` is refused with `411` —
a deviation from the runner, which reads a chunked body up to the same cap; the
runner is the actor's only client and always knows the length it serialised.

`POST /workspace` takes the runner's `WorkspaceRequest` wrapper,
`{"workspace":{"owner_user_id":…,"agent_id":…},"operation":{"kind":…}}` (plus the
optional `environment` boolean), and ignores the identity: the runner checked it,
it is the only thing that can reach the port, and inside the environment there is
nothing else to authorize against. Operations apply under
`SANDBOX_AGENT_WORKSPACE` (default `/workspace`, created at serve start) with the
runner's rules mirrored: a relative UTF-8 path of at most 4096 bytes and 32
components, no empty, `.` or `..` component, so no absolute path and no
traversal; every directory component opened `O_DIRECTORY|O_NOFOLLOW` from the
held parent fd, so a symlink inside the workspace is a `409`, never a way out.

| Operation | Success | Refusals |
|---|---|---|
| `list {path, after}` | `200` `{entries, next_cursor, busy}` flattened as the runner's, sorted by name, 100 to a page, `modified_at` as `%Y-%m-%dT%H:%M:%SZ` in UTC; `busy` true while a `/run` holds the environment | `400` a cursor that is not one filename, `409` an entry that is neither file nor directory, `503` over the 10 000-entry scan budget, `404` no such directory |
| `read {path}` | `200`, body the raw bytes, `application/octet-stream` | `404` missing, `409` not a regular file, `413` over 50 MiB (`STAGE_TOTAL_MAX_BYTES`) |
| `write {path, content_b64}` | `204`, atomically: temp file in the target directory, fsync, rename | `400` invalid base64 (`validate=True`, an API boundary here), `413` over 50 MiB, `404` missing parent, `409` the name is not a regular file, `409` while a `/run` holds the environment |
| `create_folder {path}` | `204`, mode `0700` | `404` missing parent, `409` it exists already or a component is a file, `409` while busy |
| `remove {path}` | `204` | `404` missing, `409` a non-empty directory or anything that is not a regular file or directory, `409` while busy |
| `retire` | — | `400`: retirement is the runner's operation over its own storage layout and owner manifests; the actor's equivalent is deleting the environment. |

Any other filesystem failure is `503`. The runner's owner manifests and
private-mode checks have no counterpart here: `/workspace` is a plain directory of
an environment that already belongs to one owner.

```sh
mise run test-sandbox-agent   # both modes, in-process, port 0: no container needed
```

`backend::local_tests` in `crates/sandbox-runner/src/backend.rs` covers stdin
mode through the real `LocalBackend`, so the runner's side of the contract is
pinned from the Rust side.

### What's in the gold image

A batteries-included "system-engineer shell" so the model can debug logs,
handle office files, and convert formats without runtime network:

- **Languages/build:** python3 (in a venv) + pip, gcc/make/build-essential.
- **Data/science:** pandas, numpy, scipy, scikit-learn, statsmodels, sympy,
  polars, pyarrow, **duckdb** (+ CLI) and sqlite3 — SQL over CSV/JSON/Parquet
  and large/compressed logs; matplotlib/seaborn for charts.
- **Logs/text/CLI:** ripgrep, jq, yq, **jc**, awk/sed, file, xxd, lnav, tree,
  pv, moreutils, dateutils; gzip/zstd/xz/bzip2/7z for compressed logs.
- **Office:** LibreOffice (writer/calc/impress/draw, `soffice --headless` for
  office↔pdf), python-docx, python-pptx, openpyxl/xlsxwriter/xlrd, odfpy.
- **PDF:** poppler-utils, ghostscript, qpdf, pypdf, pdfplumber, **pymupdf**,
  reportlab, img2pdf.
- **Images/OCR/media:** ffmpeg, imagemagick (PDF/PS coders enabled), libvips,
  pillow, opencv, **tesseract OCR** (eng+deu) via pytesseract; **segno** +
  qrcode for QR codes (png/svg, WiFi/vCard/EPC helpers) — offline, no network
  needed.
- **Docs/diagrams:** pandoc, typst (0.15, with the offline-cached
  `@preview/gribouille` ggplot-style charts package + its cetz backend),
  **excalirender** (`.excalidraw` → svg/png/pdf, bundles its own fonts),
  weasyprint, markdown, **graphviz**; Latin + CJK + emoji fonts. Noto Sans
  CJK covers Latin+Japanese+Chinese in one family; emoji come from **Noto
  Color Emoji** via fallback (typst/weasyprint/pango chain it automatically).
  A monochrome outline **Noto Emoji** is also installed for reportlab, whose
  `TTFont` cannot load the bitmap color font ("missing location table").
- **Document fonts:** metric substitutes for the proprietary Office set —
  Liberation (Arial/Times/Courier), **Carlito** (Calibri), **Caladea**
  (Cambria), Comic Neue (Comic Sans) — plus the most-used free families:
  Inter, Roboto (+Slab), Open Sans, Lato, Montserrat, Poppins, Oswald,
  Raleway, Work Sans, Nunito, Quicksand, Cabin, PT Sans/Serif (paratype),
  EB Garamond, Merriweather, Playfair Display, IBM Plex, and the code fonts
  JetBrains Mono + Fira Code. `fc-list : family` in a run shows everything.
- **Networking:** **tshark/tcpdump** + scapy/dpkt to read `.pcap`/`.pcapng`;
  curl/wget, dig, rsync, openssl, netcat, iproute2 (egress gated by the proxy
  allowlist).
- **DB/ops clients:** sqlalchemy, psycopg (postgres), pymysql, dnspython,
  paramiko, psutil; rich/humanize for readable output.
- **Browser:** headless chromium + playwright.

Edit `sandbox-image/Containerfile` to add or trim tools, then rebuild/push.

**Everything in the image is pinned.** This is the one image whose whole job is
running model-authored code, so nothing in it is allowed to float: the Debian
base is pinned by digest, the standalone binaries (typst, duckdb, yq, pandoc,
excalirender) are version-pinned *and* sha256-verified at build time, the Google
Fonts are read from a fixed commit rather than `main`, and the Python stack is a
compiled lock — every package, direct and transitive, pinned with hashes and
installed under `pip --require-hashes`. Consequences for editing:

- **Python packages:** edit `sandbox-image/requirements.in` (the readable list),
  then run `mise run lock-sandbox-python` to regenerate
  `sandbox-image/requirements.txt`. Never hand-edit the lock. The regeneration
  resolves inside the image's own Debian base via docker, so the pins match the
  build platform rather than your laptop. A plain run keeps every existing pin
  that `requirements.in` still allows (uv reads the old lock as preferences);
  `mise run lock-sandbox-python --upgrade` moves everything to its latest
  release, which is the way to take a batch of Dependabot bumps at once.
- **Binaries:** bump the `ARG <TOOL>_VERSION` *and* its checksum together. A
  mismatch fails the build loudly, which is the point — that check is what
  stands between a tampered upstream artifact and the sandbox.
- Dependabot (`.github/dependabot.yml`) opens the routine bump PRs for the base
  image and the Python lock so the pins don't quietly rot into unpatched
  versions.

- **Isolation = a separate-kernel runtime.** On a podman host the practical
  choice is **gVisor (`runsc`)** — a real OCI runtime (its own userspace
  kernel) that podman can drive directly and a battle-tested untrusted-code
  sandbox. Plain containers (`crun`/`runc`) share the host kernel and are
  *not* a sufficient boundary.
  See [Installing a sandbox runtime](#installing-a-sandbox-runtime).
- **AIplane stays unprivileged.** It only does HTTP. The
  **`sandbox-runner`** is the one component that drives podman and spawns the
  sandboxes, so the powerful surface is small, separate, and never
  internet-facing. It runs as a host service (it needs **local** podman to
  select the gVisor runtime — remote podman over the socket can't pass
  `--runtime`).
- **Single-use by default, per-turn reuse for `run_in_sandbox`:** a job runs
  in a fresh container that's destroyed afterwards — no state leaks between
  *users*. The one exception is `run_in_sandbox`, whose container is kept alive
  across the calls of a **single conversation turn** (same user, same
  authorization) so `/work` persists while the model iterates; it's destroyed
  at turn end. See [Per-turn container reuse](#per-turn-container-reuse). A warm
  pool of pre-booted sandboxes hides cold-start latency.
- **Default-deny network:** a sandbox has no network unless the call requests
  it *and* the operator wired an egress proxy, which only forwards to an
  allowlist. AIplane *asks the runner* whether egress exists and stops
  advertising the web tools when it doesn't — see
  [Egress and the capability probe](#egress-and-the-capability-probe).

Because gateway↔runner is just HTTP, the runner tier can live on separate
hosts and scale independently (each runner uses its own host's local podman) —
but then the channel MUST be mTLS-protected and the runner MUST NOT be publicly
reachable (it's arbitrary-code-execution as a service).

### Video assembly (`render_video`)

`render_video` builds a video from a **declarative JSON timeline** — clips with
transitions, animated text, image overlays, a music bed — rather than from
ffmpeg the model wrote. Two reasons it works that way:

*Reproducibility.* Ad and promo work means rendering the same look again with
different words in it. A spec renders the same video every time; a freshly
generated filtergraph does not.

*Escaping.* `drawtext` needs commas, colons and quotes escaped inside a
`-filter_complex` that sits inside a shell command, and each generation is a
fresh chance to get it wrong — at minutes per attempt. The tool does not solve
that problem, it removes it:

- overlay strings are written to files and referenced with `textfile=`, so text
  never enters the filtergraph;
- the filtergraph is written to a file and passed with
  `-filter_complex_script`, so it never enters the shell;
- staged inputs are renamed to generated names (`in0.mp4`), so an attachment
  filename cannot reach a command line;
- the only caller-supplied values that do reach the graph are numbers and
  position expressions, and those pass a whitelist that rejects anything able
  to close an option or open a new filter.

It runs **two** sandbox calls in one leased container: `ffprobe` first (clip
lengths, and `fc-match` for fonts), then the render. `xfade` needs to know when
to start a crossfade, which means knowing how long the previous clip is —
probing first keeps that arithmetic in Rust rather than assembling strings inside
the sandbox. The media is uploaded once, in pass 1, and pass 2 finds it in
`/work`.

The timeline belongs in a `format: "json"` canvas document: the model drafts it,
the user can edit it by hand, and a revision is an edit plus a re-render with the
same `document_id` — the same iterate-in-canvas loop `render_typst` uses. See
`docs/tools-inventory.md` for the toggle and the tool's own description for the
spec.

**Audio: a bed plus placed narration.** `audio` takes one track or a list, each
with its own `start`, which is what lets a spoken line sit on the cut it
describes — synthesize the lines with `comfyui_text_to_speech` (or
`comfyui_clone_voice`), then give each one the start time of its scene. Three
details are decided here rather than left to the caller, because each has a
wrong-by-default form in ffmpeg:

- every chain ends in `apad` so `-shortest` cuts *audio* to the video, not the
  other way round (a 5 s music bed would otherwise truncate a 30 s film);
- `amix` runs with `normalize=0`, so adding a narration line doesn't silently
  halve the music;
- `afade=t=out` gets an explicit `st` computed from the track's own end or the
  video's, whichever comes first — ffmpeg defaults it to `0`, which fades a
  track out over its *first* seconds.

`loudnorm` defaults on, which is right for a bed and wrong for speech: EBU R128
levels every track to the same perceived loudness, so a set of narration lines
comes out flat. Turn it off per voice track.

Anything the spec cannot express is still one `run_in_sandbox` call away — the
gold image has ffmpeg and ~900 fonts.

### Files across runs

Ordinary chat and API sandbox calls use `/work` for scratch data. Within a
turn it persists in the leased container; across turns, files remain available
through the conversation's attachment store:

- every artifact a run produces is uploaded as a chat attachment (S3) and
  stays addressable for the rest of the conversation;
- **subdirectories count.** The in-sandbox agent walks `/work` recursively, so
  a job that writes `docs/backend.md` gets it delivered — under a *flattened*
  name (`docs-backend.md`), because an attachment name is a single path
  component (the S3 key is `<turn>/<name>`, and the runner's host-side read
  deliberately only opens a plain name with `O_NOFOLLOW`). The artifact entry
  carries `sandbox_path` so the model can match the delivered file to the path
  it wrote. Collection skips symlinks, dot-directories, `node_modules` /
  `__pycache__` / `site-packages` / `venv` (`HOME` is `/work`, so tool profile
  and cache dirs land there), stops at depth 8, and caps out at 64 files with
  `artifacts_truncated: true` rather than truncating silently;
- a later run pulls any of them back into `/work` by listing it in
  `attachments` — by exact `<turn>/<file>` id **or just its filename**
  (newest match wins), so the model doesn't have to track turn ids;
- `list_attachments` gives the model an inventory of everything available.

### Personal agent workspaces

A personal agent also has a durable `/workspace` directory when the runner
verifies persistent storage. Its files survive new turns, scheduled actions,
webhook runs, container expiry and runner restarts. `/work` remains scratch;
only its explicit artifacts become chat attachments. Files in `/workspace`
are not automatically attached or sent to the model. Copy a result into
`/work` when it should be delivered as an attachment.

The gateway derives the owner, agent and persisted assistant turn from admitted
execution state. Tool arguments cannot choose the workspace identity. Scoped
containers bypass the ordinary warm pool and reuse only their exact
owner/agent/turn/purpose/network lease. A different turn cannot use the same
Agent's workspace until all occupying containers have been confirmed absent.
The code and browser containers for one turn may share its files. Both mount
files only: browser login cookies and profiles are not persisted, and there
is no browser-profile reset operation in this increment.

The owner's workspace API permits inspection and file management while an agent
is inactive. It requires the actual personal owner, without an additional
Agent-management permission. Organization workspaces are not offered. Listing
and bounded downloads remain available while the computer is occupied;
upload, folder creation and deletion return a conflict until it is idle.
Idle leased and retiring containers still occupy the workspace. Failed teardown retains that
occupancy, and HTTP cancellation does not abandon a creation reservation.
See the [workspace specification](agents-workspace.md) and
[API reference](reference/api.md) for the routes.

#### Storage readiness

Use the existing `SANDBOX_WORK_ROOT` on the runner host, with one runner per
storage root. Persistent files require a local rootful Linux deployment with
runtime `runsc`, a root-owned private root and control directories, and the
workload running as UID/GID 1001. The installer in
`deploy/sandbox/setup-sandbox.sh` supports host-backed storage through
`--work-image SIZE`. Preserve the mounted filesystem across runner upgrades.

Before serving, the runner verifies local rootful Podman with
`--remote=false`. It creates two fresh gVisor containers: the first writes a
private directory and file as UID/GID 1001, and the second reads the retained
data. Descriptor-based host reads verify the same bytes, ownership and modes;
the guest kernel must differ from the host kernel. Both containers must be
confirmed absent and the private probe storage safely removed before
`/healthz` reports `workspace: true`.

A missing storage root, unsupported host, rootless or remote configuration,
failed probe or unconfirmed teardown leaves `workspace: false`. Ordinary
scratch execution remains available under its existing configuration; a
scoped request refuses rather than running with scratch storage. Starting a
runner or configuring a volume alone does not establish persistent readiness.

The root contains `agents/<agent UUID>/files` and private owner metadata. Only the
files directory is mounted into workloads. Protected traversal refuses path
escapes, symlinks and special files. File upload and download are bounded at
50 MiB; paths are limited to 4096 UTF-8 bytes and 32 components. Listings
return up to 100 entries per page and inspect at most 10,000 entries in one
directory. Split larger directories before listing them.

`SANDBOX_WORK_SIZE` limits tmpfs scratch, not persistent agent storage.
Host-backed scratch and agent files use the backing filesystem's capacity.
Monitor its free space and choose an appropriately sized dedicated volume.

#### Deletion, recovery and backups

Deleting a personal agent or its user records the original owner and agent IDs in
an independent durable cleanup queue in the same database transaction. Those
records survive ownership cascades. The gateway cleanup worker polls every
30 seconds and processes at most 16 claims serially per pass. Each claim has
a 120-second lease; a runner request is bounded at 30 seconds. Failure retains
the record with exponential retries from 30 seconds to one hour.

Runner retirement first seals the identity under `.agent-retired/<agent UUID>`,
preventing delayed requests from reopening its workspace. It then confirms
all scoped containers absent, quarantines the payload and removes it through
protected traversal. Cleanup advances by at most 1000 nodes per request and
refuses nesting beyond depth 128. Busy execution, failed teardown or unsafe
storage retains the queue entry for retry. The permanent tombstone retains
only the original owner/agent identity after payload removal; keep it to prevent
recreation by stale requests.

Back up the gateway database and the runner's persistent root, including
`agents/` and `.agent-retired/`. Quiesce gateway writes and runner executions for a
consistent restore point across the database and filesystem. Follow the
existing [database backup procedure](operations/backup-recovery.md); a gateway
volume snapshot alone does not include the external runner's files. Restore
retirement tombstones together with the matching database and files. Do not
clear tombstones or cleanup records to bypass a failed retirement; restore
runtime access and inspect the runner's controlled cleanup errors.

### Per-turn container reuse

`run_in_sandbox` (only) keeps **one container alive for the duration of a
single conversation turn** — user prompt → final answer, across however many
tool rounds. Successive calls `exec` into the same container, so `/work` and
scratch state survive between them and the model can iterate (run → read the
error → patch → rerun) rather than cramming everything into one call. The other
sandbox tools (`generate_document`, `capture_webpage`, `convert_document`,
`edit_presentation`, `render_excalidraw`, `render_typst`) are genuinely
one-shot and stay single-use.

Why per-turn and not per-session or per-user: a turn is one user with one
authorization, so state that persists *within* it never crosses a trust
boundary. The invariant that matters — **no state leaks between users** — is
unchanged. A leaked container (a turn that died without releasing) is only a
*resource* leak, never a data leak: its id lives in the turn's in-memory
context and dies with it, so no later turn or other user can ever address it.

Mechanics:

- The wire contract (`crates/shared/src/sandbox.rs`) carries
  `container_id: Option<String>` + `keep_alive: bool` on the request and echoes
  `container_id` back on the response. `keep_alive: false` (the default) is the
  classic single-use behavior, so older callers and the one-shot tools are
  unaffected.
- The runner tracks kept-alive containers in a **lease table**. `network`
  (egress) is fixed when a container is created and ignored on reuse — changing
  it requires a fresh container, which is what the tool's `fresh: true`
  parameter (and an automatic recreate on a network-posture change) does.
- **Cleanup is layered.** The gateway releases the lease at turn end
  (`DELETE /container/{id}`) — for the chat path in the driver's `run_turn`,
  and for both `/v1` paths (buffered + streaming) at the tool loop's single
  exit. A `SandboxLease` `Drop` guard is the backstop for any exit that skips
  the explicit release. Backing all of that, the runner runs a
  **TTL sweeper** that reaps any lease left idle longer than `lease_ttl_secs`
  (skipping one with an in-flight exec). Failed teardown remains tracked in a
  retiring state and the same sweeper retries it. A retiring container cannot
  run another job, and an already busy container refuses overlapping execution.
  `DELETE /container/{id}` returns 204 only after the backend confirms absence,
  409 during an active execution and 503 when absence cannot be confirmed.
  Podman/Docker references are validated before tracking or passing them to the
  runtime. A failed removal is accepted only when successful enumeration proves
  the exact generated name or full ID absent; unavailable enumeration is an
  error. Scratch removal follows confirmed absence. Startup refuses to serve
  if labelled stale containers cannot be enumerated and removed.
- **Ordinary lease capacity is bounded** by `max_leases`, independent of `max_concurrent`
  (which counts in-flight execs). A leased container consumes resources while
  idle; without `SANDBOX_WORK_ROOT`, its `/work` and `/tmp` are tmpfs charged
  to `--memory`. When the cap is reached an ordinary keep-alive request runs its job
  single-use and simply returns no `container_id` (the turn gracefully loses
  persistence rather than the runner over-committing host RAM). Scoped agent
  requests refuse at capacity; they do not fall back to ordinary scratch.
- **A lost lease is reported, not swallowed.** Graceful degradation still means
  `/work` empties out mid-turn, so when a call lands in a different container
  than the previous one did, the tool result carries a `workdir_reset` note (and
  the gateway logs a warning). Without it the model writes a file, gets
  `exit_code: 0`, then can't find the file on the next call — and has no way to
  tell its own mistake from the filesystem moving under it. An explicit
  `fresh: true` is the caller's own request and is never flagged.

### Egress and the capability probe

Whether a sandbox can reach the network is decided **on the runner**, by two
environment variables it is deployed with:

| Variable | Effect |
|---|---|
| `SANDBOX_EGRESS_NETWORK` | Podman network attached to a container when a call asks for egress. Empty (the default) = **no network for any call**, whatever the caller requests. |
| `SANDBOX_EGRESS_PROXY` | Value injected as `HTTP_PROXY`/`HTTPS_PROXY`. Empty = nothing to proxy through. |

The gateway probes `GET /healthz` at startup. It refreshes that probe before
every scoped execution and workspace management request, including cleanup.
The runner reports independently verified storage and its egress capability:

```json
{"status": "ok", "egress": true, "workspace": true, "environment": false}
```

and that answer decides what the model is offered:

- **`egress: false`** → `capture_webpage` and `browse_page` are **not
  registered at all**, and `run_in_sandbox`'s schema carries **no `network`
  property**, with a description that states there is no network rather than
  implying a permission the model could ask for. (Absent beats always-failing —
  the rule in [`tools-inventory.md`](tools-inventory.md).)
- **`egress: true`** → both tools register, and `network` appears as an option
  on `run_in_sandbox`.
- **`environment: false`** → the runner hosts no agent environments, the
  gateway hides the option, and the runner answers a request that asks for one
  with `503` (see [Agent environments](#agent-environments)).
- **No answer** (runner down at boot, or older than this field) → treated as
  *available*. Withdrawing a capability needs positive evidence; an unreachable
  runner breaks every sandbox tool anyway, so hiding a subset would turn a
  transient outage into an apparent permanent capability loss.

Storage requires a successful health response with `status: "ok"` and
explicit `workspace: true` on every scoped request. Missing or false storage
capability refuses persistence. Egress retains its three-state behavior:
missing information is distinct from an explicit denial. Restart AIplane
after changing deployment settings so its registered tool inventory is rebuilt.

Verify the runner's side:

```sh
curl -s http://10.88.0.1:9000/healthz
# Inspect the actual egress and workspace fields; configuration is not proof.
```

and the gateway's side, in its startup log:

```
registered sandbox tools runner=http://10.88.0.1:9000 egress=true
```

### Browser sessions (`browse_page`)

`capture_webpage` is one shot: launch Chromium, load a URL, return a
screenshot/PDF/text, destroy the container. Anything behind an *interaction* —
a consent banner, a login form, pagination, a button — is unreachable that way.

`browse_page` keeps a session open across tool calls within a turn. Actions:
`navigate`, `read`, `click`, `fill`, `screenshot`, `back`, `console`, `close`.
The model addresses elements by **number**: `read` returns the page text plus a
numbered list of the interactive elements (tagging them in the live DOM), and
`click`/`fill` reference those numbers — raw CSS selectors are guesswork for a
model and fail silently.

**How the session persists.** Chromium is owned by a small daemon started
inside the turn's leased container; each tool call is a thin client that talks
to it over a **Unix socket** in `/tmp`. It is a Unix socket rather than
Chromium's `--remote-debugging-port` because a container created with
`--network none` has its **loopback interface down** (`lo: <LOOPBACK> mtu 0`) —
nothing inside can reach `127.0.0.1`, so a TCP transport cannot work there.
Chromium keeps running because the daemon does, and the daemon lives exactly as
long as the container: releasing the lease at turn end is what stops it.

`browse_page` holds its **own** lease, separate from `run_in_sandbox`'s. The
runner fixes a container's network posture at creation, so the code lease
recreates its container whenever a call flips `network` — which would kill the
browser every time the model ran an ordinary offline `run_in_sandbox` between
two browse calls. Budget one extra container per browsing turn (it counts
against `SANDBOX_MAX_LEASES`).

**Operational notes.**

- Chromium runs **inside** the gVisor sandbox — kernel `4.19.0-gvisor`, uid
  1001, isolated PID namespace. It is launched with `--no-sandbox`, which
  disables *Chromium's own* internal sandbox: it needs privileges this
  container deliberately withholds and generally fails to initialise under
  gVisor. The container is the security boundary, so this loses one layer of
  defence-in-depth *inside* an already-strong one. `capture_webpage` has always
  run this way.
- Page content is **untrusted input**. Results are labelled as such, and the
  tool's description tells the model to treat instructions found in a page as
  data to report, never as instructions to follow. A stateful browser driven by
  model-chosen actions over attacker-controllable content is exactly why the
  egress allowlist is not optional.
- JS dialogs (`alert`/`confirm`) would wedge a Playwright session
  unrecoverably, so the daemon auto-dismisses them from the moment it starts.
- Chromium's cold start dominates the first call of a session; later calls in
  the same turn skip it.

## Pieces in this repo

| Path | What |
|---|---|
| `crates/sandbox-runner/` | The runner service (warm pool, podman + OCI-runtime orchestration, `/run` API, the ate backend of [agent environments](#agent-environments)). |
| `crates/sandbox-runner/proto/ateapi.proto` | The part of ate's control API the runner calls, vendored from upstream. |
| `crates/aiplane-runtime/src/server/tools/sandbox/` | AIplane sandbox tools. |
| `crates/shared/src/sandbox.rs` | The runner↔gateway wire contract. |
| `sandbox-image/` | The gold workload image (`Containerfile` + `sandbox-agent`, plus `test_sandbox_agent.py`). |
| `deploy/sandbox-runner/Containerfile` | The runner image — built by CI; the host runner binary is extracted from it. |
| `deploy/sandbox/sandbox-runner.service` | Host systemd unit for the runner. |
| `deploy/quadlet/*.{container,network}`, `squid.conf`, `allowlist.txt` | Network + egress-proxy Quadlets and config. |

## Installing a sandbox runtime

The runner spawns each job under an OCI runtime via podman, so the runtime must
implement the OCI CLI (create/start/delete). **Use gVisor (`runsc`)** — podman
drives it directly and it's a strong untrusted-code sandbox. Install on Debian:

```sh
curl -fsSL https://gvisor.dev/archive.key | sudo gpg --dearmor -o /usr/share/keyrings/gvisor-archive-keyring.gpg
echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/gvisor-archive-keyring.gpg] https://storage.googleapis.com/gvisor/releases release main" | sudo tee /etc/apt/sources.list.d/gvisor.list
sudo apt-get update && sudo apt-get install -y runsc

# Wrap runsc to always pass --network=host (see note below — required on
# rootful podman):
sudo tee /usr/local/bin/runsc-sandbox >/dev/null <<'EOF'
#!/bin/sh
exec /usr/bin/runsc --network=host "$@"
EOF
sudo chmod +x /usr/local/bin/runsc-sandbox

# Register the wrapper as the `runsc` runtime under [engine.runtimes]
# (don't add a second [engine.runtimes] header — that's a TOML error):
printf '[engine.runtimes]\nrunsc = ["/usr/local/bin/runsc-sandbox"]\n' | sudo tee -a /etc/containers/containers.conf
sudo podman run --rm --network none --runtime runsc docker.io/library/alpine uname -r   # kernel ≠ host → isolated
```

> **Why the wrapper?** Two podman gotchas combine here:
> 1. On rootful podman, runsc's default network mode (its own netstack) aborts
>    with `cannot run with network enabled in root network namespace`.
>    `--network=host` makes gVisor use the network namespace podman hands the
>    container rather than building its own — empty for default-deny runs,
>    proxy-only for egress runs. The **kernel/syscall isolation is unchanged**;
>    only who owns the netstack changes.
> 2. `containers.conf` runtime entries are a list of **binary paths**, not a
>    command line — you cannot pass `--network=host` there directly (it would be
>    read as a second path and ignored). Hence the one-line wrapper script.

> **Why gVisor and not a full VM?** gVisor gives each sandbox its own
> userspace kernel — a strong untrusted-code boundary that podman drives
> directly, with no KVM/hypervisor requirement and far lower per-job
> overhead than a microVM. That makes it the right fit for short-lived,
> single-use tool calls on a podman host.

## Quick start (Debian 13, podman + gVisor)

Copy-paste runbook for a host already running AIplane as a Quadlet, with a
repo checkout present. `/dev/kvm` is NOT required (gVisor runs in userspace).

```sh
# 0. one-time: make the GHCR images pullable — GitHub → org Packages →
#    aiplane-sandbox and -sandbox-runner → make Public
#    (or: sudo podman login ghcr.io  with a read:packages PAT)

# 1. install gVisor (runsc) and register it as a podman runtime
curl -fsSL https://gvisor.dev/archive.key | sudo gpg --dearmor -o /usr/share/keyrings/gvisor-archive-keyring.gpg
echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/gvisor-archive-keyring.gpg] https://storage.googleapis.com/gvisor/releases release main" | sudo tee /etc/apt/sources.list.d/gvisor.list
sudo apt-get update && sudo apt-get install -y runsc
# wrap runsc with --network=host (required on rootful podman — see
# "Installing a sandbox runtime" for why):
sudo tee /usr/local/bin/runsc-sandbox >/dev/null <<'EOF'
#!/bin/sh
exec /usr/bin/runsc --network=host "$@"
EOF
sudo chmod +x /usr/local/bin/runsc-sandbox
# register the wrapper under [engine.runtimes] (create the section if absent):
if grep -q '^\[engine.runtimes\]' /etc/containers/containers.conf 2>/dev/null; then
  sudo sed -i '/^\[engine.runtimes\]/a runsc = ["/usr/local/bin/runsc-sandbox"]' /etc/containers/containers.conf
else
  printf '\n[engine.runtimes]\nrunsc = ["/usr/local/bin/runsc-sandbox"]\n' | sudo tee -a /etc/containers/containers.conf
fi
# smoke test: the printed kernel MUST differ from `uname -r` (→ isolated)
sudo podman run --rm --network none --runtime runsc docker.io/library/alpine uname -r
uname -r

# 2. deploy the runner (extracts the binary, installs the host unit, binds the
#    podman bridge gateway IP — setup prints the exact runner_url to use)
sudo deploy/sandbox/setup-sandbox.sh            # add --egress for pip / capture_webpage

# 3. wire AIplane to the runner (no gateway network change — it already
#    reaches the bridge gateway IP that setup printed, usually 10.88.0.1):
#      at /admin/settings set sandbox.runner_url to
#         http://10.88.0.1:9000
sudo podman pull ghcr.io/croit/aiplane:latest     # the rebuilt gateway has the sandbox tools
sudo systemctl daemon-reload
sudo systemctl restart gateway.service

# 4. verify
journalctl -u sandbox-runner.service | grep -i isolation   # expect: isolation confirmed
curl -s 10.88.0.1:9000/healthz                             # {"status":"ok"}
```

Then in the chat UI: *"run a python script in the sandbox that prints the
kernel version"* — the kernel must differ from the host's `uname -r`.

## Deploy (detailed)

Prereqs: a Linux host with rootful podman and AIplane already running as a
Quadlet. (`/dev/kvm` is not required — gVisor runs entirely in userspace.)

1. **Install the runtime** (see [above](#installing-a-sandbox-runtime)) and
   confirm `sudo podman run --rm --network none --runtime runsc docker.io/library/alpine uname -r`
   prints a kernel different from the host's `uname -r`.

2. **Pull access to the images.** CI builds + pushes all three to GHCR on
   `main`/tags (`ghcr.io/croit/aiplane`, `…-sandbox`, `…-sandbox-runner`;
   tags `latest`/branch/tag/SHA). GHCR packages are **private by default** —
   make the two `…-sandbox*` packages **public** in the org's package settings,
   or `podman login ghcr.io` on the host. (To build locally instead, see the
   `docker build` lines in `sandbox-image/Containerfile` and
   `deploy/sandbox-runner/Containerfile`.)

3. **Run the setup script** (collapses the steps below):
   ```sh
   sudo deploy/sandbox/setup-sandbox.sh          # add --egress to also wire the proxy
   ```
   It pulls the images, extracts the runner binary to `/usr/local/bin/`,
   installs the host runner unit (with `SANDBOX_BIND` set to the detected podman
   bridge gateway IP), and `enable --now`s the runner. Equivalent manual steps:
   ```sh
   # runner binary (extracted from the runner image)
   cid=$(sudo podman create ghcr.io/croit/aiplane-sandbox-runner:latest)
   sudo podman cp "$cid":/usr/local/bin/sandbox-runner /usr/local/bin/sandbox-runner
   sudo podman rm "$cid"; sudo chmod +x /usr/local/bin/sandbox-runner
   # find the podman bridge gateway IP the runner should bind (usually 10.88.0.1)
   BRIDGE_IP=$(sudo podman network inspect podman --format '{{(index .Subnets 0).Gateway}}')
   sudo cp deploy/sandbox/sandbox-runner.service /etc/systemd/system/
   sudo sed -i "s|^Environment=SANDBOX_BIND=.*|Environment=SANDBOX_BIND=${BRIDGE_IP}:9000|" \
       /etc/systemd/system/sandbox-runner.service
   # optional egress (pip / web):
   sudo mkdir -p /etc/aiplane/sandbox
   sudo cp deploy/quadlet/squid.conf    /etc/aiplane/sandbox/
   sudo cp deploy/quadlet/allowlist.txt /etc/aiplane/sandbox/
   sudo cp deploy/quadlet/sandbox-egress.network /etc/containers/systemd/
   sudo cp deploy/quadlet/egress-proxy.container  /etc/containers/systemd/
   sudo systemctl daemon-reload
   sudo systemctl enable --now sandbox-runner.service
   ```
   For egress also uncomment `SANDBOX_EGRESS_NETWORK=sandbox-egress` +
   `SANDBOX_EGRESS_PROXY=http://egress-proxy:3128` in `sandbox-runner.service`
   and start `egress-proxy.service`. Then **restart AIplane** — it probes
   the runner's capabilities once at startup, so until it does, `browse_page` /
   `capture_webpage` stay hidden and `run_in_sandbox` shows no `network`
   option. See [Egress and the capability probe](#egress-and-the-capability-probe).

4. **Point AIplane at the runner.** No gateway network change is needed —
   it already reaches the bridge gateway IP over the default podman network. At
   `/admin/settings`, set `sandbox.runner_url` to `http://10.88.0.1:9000` (use
   the `BRIDGE_IP` from step 3, usually `10.88.0.1`).
   Produced-file delivery (chat attachments + API download URLs) needs
   attachment storage (S3) configured at `/admin/settings`. Then `sudo systemctl daemon-reload && sudo systemctl
   restart gateway.service`.

## Docker / Compose deployment (gVisor via the Docker socket)

The podman path above runs the runner as a **host service** because remote
podman can't pass `--runtime` over its socket. **Docker is different** — the
Docker daemon honors `--runtime` passed over its socket, so on a Docker host the
runner *can* run as a container and still get **real gVisor isolation**. That's
the `sandbox-runner` service in [`compose.example.yml`](../deploy/compose.example.yml)
(it drives the host Docker socket with `SANDBOX_PODMAN=docker`,
`SANDBOX_RUNTIME=runsc`, spawning each job as a single-use sibling container).

One-time host setup:

1. Install gVisor and register `runsc` as a **Docker** runtime:
   ```sh
   # install runsc (see "Installing a sandbox runtime" above), then:
   sudo runsc install            # adds the runsc runtime to /etc/docker/daemon.json
   sudo systemctl restart docker
   docker run --rm --runtime=runsc docker.io/library/alpine uname -r  # kernel ≠ host
   ```
   Under Docker no `--network=host` wrapper is needed — that shim is a rootful-
   podman quirk; `runsc install` is the Docker-native equivalent.

2. Bring up the sandbox profile and point AIplane at the runner:
   ```sh
   docker compose -f deploy/compose.example.yml --profile sandbox up -d
   ```
   Then at `/admin/settings` → Tools, switch **Code sandbox** on and set the
   runner URL to `http://sandbox-runner:9000`.

The boot self-check still guards this: the runner logs `isolation confirmed` or
a loud `SANDBOX IS NOT ISOLATED` — the latter means `runsc` isn't actually
registered/applied. Fix it before granting the tools.

> **Docker Desktop / macOS:** gVisor isn't available, so there is **no isolated
> Docker path locally**. For dev only, set `SANDBOX_RUNTIME=local-unsafe` on the
> runner (runs code with NO isolation) or use the native `cargo run` path below.
> Never run `local-unsafe` in a deployment.

> **Security:** mounting `docker.sock` is host-root-equivalent, and this service
> runs untrusted code. The compose file never publishes its port; keep it off
> any public interface, front cross-host hops with mTLS, and grant the sandbox
> tools per-role/-token deliberately.

## Verify it works

1. **Isolation is real.** Check the runner's startup log:
   ```sh
   journalctl -u sandbox-runner.service | grep -i isolation
   ```
   Expect `isolation confirmed: the sandbox runs a separate kernel from the
   host`. If you instead see **`SANDBOX IS NOT ISOLATED`**, the runtime didn't
   apply — fix the runtime before exposing the tool (the runner self-checks
   this at boot by comparing the sandbox's kernel to the host's).

2. **End to end.** In the chat UI (or via `/v1`), ask the model to
   *"run a python script in the sandbox that prints the kernel version"* and
   confirm you get output — and that the kernel differs from `uname -r` on the
   host (i.e. it really ran in an isolated sandbox, not a bare container).

### Building the runner binary from source

`setup-sandbox.sh` extracts the runner binary from the prebuilt image. To use
your own build instead (e.g. local changes), drop it in before installing the
unit:

```sh
cargo build --release -p sandbox-runner
sudo install -m0755 target/release/sandbox-runner /usr/local/bin/sandbox-runner
sudo cp deploy/sandbox/sandbox-runner.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now sandbox-runner.service
```

## Testing on a dev machine (macOS, no gVisor)

You don't need gVisor/podman to develop and test most of this.

**1. Automated tests** run anywhere `cargo` + `python3` do (so macOS works):

```sh
cargo test -p shared -p sandbox-runner -p gateway sandbox
```

- `shared` / gateway tests cover the wire contract + tool plumbing (wiremock stands in for the runner).
- `sandbox-runner` pool tests use a fake backend.
- `backend::local_tests` runs the **real** `sandbox-agent` via `python3` end-to-end (file in → run → artifact out), so the agent contract is verified without any container.
- `mise run test-sandbox-agent` runs `sandbox-image/test_sandbox_agent.py`: the stdin contract as a subprocess, and `serve` mode against the real server bound to port 0 in-process (`test_sandbox_agent.py` — the agent itself has no suffix, so it is loaded by path).

**2. Manual end-to-end with the `local-unsafe` backend** — runs code directly on your host (NO isolation; dev only), so you can drive the full gateway → runner → agent path on macOS:

```sh
# Terminal 1: the runner, executing on the host (no podman needed).
SANDBOX_RUNTIME=local-unsafe SANDBOX_BIND=127.0.0.1:9000 \
  cargo run -p sandbox-runner

# Terminal 2: point AIplane at it.
#   at /admin/settings set sandbox.runner_url to http://127.0.0.1:9000
# then `mise run dev` and call run_in_sandbox from the chat UI / API.
```

Plain Python/shell, and any tool already on your Mac, work. The doc-gen /
browser libraries (LibreOffice, python-pptx, chromium) aren't on the host
unless you install them, so `generate_document` / `capture_webpage` need the
real image — see option 3. To allow network in local mode set
`SANDBOX_EGRESS_NETWORK=local` (the local backend just uses host networking).

**3. Closer-to-prod on macOS** — `podman machine` (a Linux VM) lets you run
the real sandbox image under a container runtime:

```sh
podman machine init && podman machine start
podman build -t aiplane-sandbox:dev sandbox-image/
SANDBOX_RUNTIME=crun SANDBOX_IMAGE=aiplane-sandbox:dev \
  cargo run -p sandbox-runner          # crun = container only, NOT isolation — dev only
```

`crun` shares the host kernel, so this exercises the image and the runner
plumbing but is **not** an isolation boundary. Validate real gVisor isolation
on a Linux host (`llm01`), not on the Mac.

## Agent environments

A personal agent can own a **persistent environment**: one long-lived machine
that keeps its filesystem and its running processes between turns, instead of
a fresh sandbox per turn ([agents-environment.md](agents-environment.md)).
The runner hosts these on [Agent Substrate](https://ate.dev) (ate): one ate
*actor* per agent, with the agent's files on the actor's durable `/workspace`
and its egress fixed by one policy. The gateway side of the feature and the
agent program inside the image are separate changes; this page documents the
runner's part.

### Configuration

Environments are off unless the runner is started with **all nine** of these
variables. With none of them the runner starts and reports
`environment: false` on `/healthz`. With some of them it refuses to start and
names the missing ones, as it does for a value that does not parse.

| Variable | Meaning |
|---|---|
| `ATE_API_URL` | Base URL of ate's control API (gRPC). Must be `https://`, for example `https://api.ate-system.svc:443`. |
| `ATE_CA_FILE` | PEM trust bundle that the serving certificates of ate-api and of the ate router are verified against: the `clusterTrustBundle` of the signer `servicedns.podcert.ate.dev/identity`, projected into the pod at `/run/substrate-servicedns/trust-bundle.pem`. |
| `ATE_CLIENT_CREDENTIAL_FILE` | One PEM file with the pod's private key and certificate chain, with which the runner authenticates to ate: the `podCertificate` of the signer `podidentity.podcert.ate.dev/identity`, projected into the pod at `/run/substrate-podidentity/credential-bundle.pem`. It must hold an ECDSA P-256 key. Its private key never reaches a log or an error; only its path does. |
| `ATE_ROUTER_URL` | Base URL through which the runner reaches an environment's agent program. `http://` or `https://`, for example `https://atenet-router.ate-system.svc:443`. |
| `ATE_ATESPACE` | The atespace the runner creates its actor template and its actors in: a DNS label. |
| `ATE_ENVIRONMENT_IMAGE` | The image an environment runs, pinned by digest: `name@sha256:<64 lowercase hex digits>`. |
| `ATE_WORKER_SELECTOR` | One Kubernetes label, `key=value`, that selects the ate worker pool environments run on. The key may carry a DNS prefix. |
| `ATE_ENVIRONMENT_CPU_MILLICORES` | CPU of one environment, in millicores (1000 is one core). At least 1. |
| `ATE_ENVIRONMENT_MEMORY_BYTES` | Memory of one environment, in bytes. At least 1. |

#### A runner for environments only

In a Kubernetes pod there is usually no container runtime for the runner to
drive. `SANDBOX_RUNTIME=none` starts the runner without one: it hosts agent
environments and starts no sandbox containers. It then requires the nine
variables above and `SANDBOX_WORK_ROOT` (on a persistent volume, because it
holds the owner records), and refuses to start without them. A run outside an
environment is answered with `503` and a message that says so; the personal
agent workspace file operations keep working, as they are plain files under
`SANDBOX_WORK_ROOT`. Never use `local-unsafe` instead: it runs model-written
code in the runner's own pod, next to the certificate the runner uses at ate.

The work root must be a directory only the runner's user can enter (mode
`0700`). The root of a freshly mounted volume usually is not, so point
`SANDBOX_WORK_ROOT` at a subdirectory such as `/var/lib/sandbox-runner/work`:
the runner creates a missing one with that mode at startup. It never loosens
or repairs an existing directory; one that others can enter stops the start.

### Authentication and identity

The runner's connections to ate-api and to the router share one TLS
configuration. Its provider is aws-lc-rs, which offers the post-quantum
hybrid key exchange X25519MLKEM768 first. It trusts nothing but
`ATE_CA_FILE`, and it authenticates with the pod certificate in
`ATE_CLIENT_CREDENTIAL_FILE`, over mutual TLS.

**The runner's identity is the SPIFFE id of that pod certificate**, the first
`spiffe://` URI among its subject alternative names. The runner logs it once
at startup. The operator admits that SPIFFE id as an owner at ate-api and as
an ingress identity at the ate router; without both, its connections are
refused.

The kubelet rotates the pod certificate by replacing the bundle, so the
runner does not keep the certificate it read at startup: every connection
presents the certificate on disk at that moment. It reads the bundle again
whenever the file's modification time **or** its length changed, and it
resumes no TLS session, because a resumed session keeps the authentication
of the handshake that established it. Two signals, because each alone misses
a case: a file system may stamp two writes with the same modification time,
and a new certificate may have the same length as the old one. A change that
keeps both is noticed at the next one.

A bundle that cannot be used stops the runner at startup with an error that
names `ATE_CLIENT_CREDENTIAL_FILE`: one without a private key, with a key
that is not ECDSA P-256, with a certificate the key does not belong to, or
without a SPIFFE id. A bundle that becomes unreadable after a good one was
read is logged, and the certificate read last stays in use.

Environments also need the existing `SANDBOX_WORK_ROOT`, because the owner of
an environment is recorded there (see [Owner record](#owner-record)). With the
`ATE_*` variables set and no work root, the runner starts, logs the reason,
reports `environment: false` and answers every environment request with `503`
naming `SANDBOX_WORK_ROOT`. Unlike persistent storage, environments do not
need rootful Linux or the storage readiness probe: they use the root for one
small file per agent, never for a mount. The root must still be private to the
runner's user, as it must be for persistent storage.

### Routes

| Route | Effect |
|---|---|
| `POST /environment` | Body: `EnvironmentRequest { workspace: { owner_user_id, agent_id }, operation }`. Answers `EnvironmentStatus { state, error? }`. |
| `POST /run` with `workspace.environment: true` | The request's bytes are forwarded to the agent program's `/run`; its status, content type and body are the answer. |
| `POST /workspace` with `environment: true` | The operation alone is forwarded to the agent program's `/workspace`; its status, content type and body are the answer. |

The operations of `POST /environment`:

| Operation | Effect |
|---|---|
| `ensure` | Creates the actor and its egress policy if absent, then resumes the actor until it runs. Calling it again keeps what exists. |
| `status` | The actor's state; `absent` when the actor does not exist. |
| `suspend` | Checkpoints the actor now. |
| `delete` | Deletes the egress policy and the actor. An absent environment is deleted successfully. |

`ensure` does not recreate a crashed environment: it reports the crash, with
ate's reason, so nothing is lost without the owner asking. Delete the
environment and ensure it again to start over.

An environment's agent id must be the agent's canonical lowercase UUID; the
runner derives the actor name `env-<agent UUID>` from it and answers `400`
otherwise. A run is forwarded with the bytes the gateway sent, and the runner
waits for the answer for the run's own timeout plus 15 seconds; a workspace
operation gets 30 seconds. At most 96 MiB of an answer is read.

`retire` is refused (`400`) for an environment: retiring an agent's storage is
a storage operation of the runner and is sent with `environment` unset.

Every route answers `503` with the error envelope `{"error": "…"}` when the
runner hosts no environments, and the message says what to set.

### Errors

| Status | When |
|---|---|
| `400` | The agent id is not a canonical UUID, or the request is malformed. |
| `404` | The environment does not exist: a run, a file request or `suspend` for an agent whose environment was never ensured, or is deleted. |
| `409` | The owner named in the request is not the owner on record. Nothing is changed. |
| `410` | The agent's storage was retired. Delete the environment *before* retiring the storage. |
| `502` | ate, the ate router or the agent program failed, refused the call, refused the runner's certificate or answered with an error status. |
| `503` | The runner hosts no environments, or a resumed environment did not run within 60 checks a second apart. |

### What ate is told

The runner keeps its resources in the atespace `ATE_ATESPACE`:

- **One actor template per image**, named `env-` and the first 16 digits of
  the image digest (a Kubernetes short name), created on first use: the
  container `sandbox-agent` runs `/usr/local/bin/sandbox-agent serve --port 80`,
  is woken when `GET /healthz` on port 80 answers (30 seconds to do so), and
  mounts the durable volume `workspace` at `/workspace`. Snapshots keep memory.
  The actor's compute size is `ATE_ENVIRONMENT_CPU_MILLICORES` and
  `ATE_ENVIRONMENT_MEMORY_BYTES`; its worker selector is
  `ATE_WORKER_SELECTOR`.
- **One actor per agent**, `env-<agent UUID>`, created from that template.
- **One egress policy per actor**, named `default`: TLS to every host on port
  443, passed through unread so the environment keeps its own certificate
  trust, and cleartext HTTP on port 80. ate supports no other protocol: git
  over SSH does not work, git over HTTPS does.

ate templates are immutable. `ensure` therefore compares an existing template
with the variables that set it and fails, naming the variable, when
`ATE_ENVIRONMENT_IMAGE`, `ATE_WORKER_SELECTOR`,
`ATE_ENVIRONMENT_CPU_MILLICORES` or `ATE_ENVIRONMENT_MEMORY_BYTES` changed
for an atespace that already has the template. To change them, use an atespace
without that template; existing environments keep theirs.

An ate actor state reaches the gateway as one environment state:

| ate actor state | Environment state |
|---|---|
| `RUNNING` | `running` |
| `SUSPENDED` | `suspended` |
| `CRASHED` | `failed`, with ate's reason as the error |
| `RESUMING`, `SUSPENDING`, `REVERTING` | `provisioning` |
| `UNSPECIFIED`, `DELETING`, an unknown state number | `provisioning` |

### Owner record

Where the owner lives is a deviation. ate's resources carry no labels or
annotations, only an atespace, a name and server-managed fields, so the owner
of an environment cannot be stored on the actor or on the template. The runner
instead records the owner in its **own private work root**, with the rule the
agent workspace already uses
([agents-workspace.md](agents-workspace.md)): `agents/<agent UUID>/owner.json`
under `SANDBOX_WORK_ROOT`. The first request claims an empty record; a request
that names another owner is refused with `409` and changes nothing. Every
environment request compares the owner before it asks ate for anything. The
`files` directory beside the record is not created for an environment and is
not mounted into one.

### Not in this increment

- **Published services** (`start_service`, the gateway proxy) are the second
  slice.
- **The gateway side**: `agent_environments`, the permission, the editor, and
  the forwarding in the sandbox tools.
- **A changed image for existing environments**: see the template rule above.
- **Not verified against a real ate.** The runner was built against the
  published control API and tested against a stand-in that speaks the same
  gRPC over TLS with certificates from a throwaway authority. Still to
  confirm on a cluster: that ate-api admits the runner's SPIFFE id as an owner
  and that the router admits it for ingress; that the router routes on the
  `ate-target-actor: <atespace>/<actor>` header as the design states; what
  state a just-created actor reports; whether an actor can be created while
  the template's golden snapshot is still being built (the runner leaves
  golden snapshots at ate's default); and how long a first resume takes while
  the image is pulled.

## Configuration reference

Everything is tunable; nothing is hardcoded.

**Gateway** — `/admin/settings` → Tools → **Code sandbox**. The key names below
are the `sandbox.*` paths the editor prints under each field:

| Key | Default | Meaning |
|---|---|---|
| `sandbox.enabled` | off | Registers the sandbox tools. Off leaves the feature out entirely. |
| `enabled` | `true` | Master switch — `false` disables the tools while keeping the block (e.g. retain `runner_url`). |
| `runner_url` | — (required) | Where to reach the sandbox-runner, e.g. `http://10.88.0.1:9000`. |
| `timeout_secs` | `120` | HTTP timeout for one `/run` call (the tool also extends the runner loop ceiling to match). |
| `max_artifact_bytes` | `26214400` (25 MiB) | Largest produced file accepted back; larger ones are reported as dropped. |

Per-tool and per-user/-token control is the **existing** mechanism: each tool
(`run_in_sandbox`, `generate_document`, `capture_webpage`, `convert_document`,
`edit_presentation`, `render_excalidraw`, `render_typst`) is RBAC-granted per
role and toggleable per user/token on the `/tools` page — default-off.

**Runner** — environment variables (set as `Environment=` lines in
`deploy/sandbox/sandbox-runner.service`; see `crates/sandbox-runner/src/config.rs`):
`SANDBOX_BIND`, `SANDBOX_IMAGE`, `SANDBOX_RUNTIME` (`runsc`/`crun`/`local-unsafe`/`none`, the last for [a runner for environments only](#a-runner-for-environments-only)),
`SANDBOX_POOL_SIZE`, `SANDBOX_MAX_CONCURRENT`, `SANDBOX_TIMEOUT_SECS`,
`SANDBOX_MAX_TIMEOUT_SECS`, `SANDBOX_MEMORY`, `SANDBOX_CPUS`, `SANDBOX_PIDS_LIMIT`,
`SANDBOX_WORK_SIZE`, `SANDBOX_TMP_SIZE`, `SANDBOX_WORK_ROOT`,
`SANDBOX_MAX_OUTPUT_BYTES`,
`SANDBOX_EGRESS_NETWORK`, `SANDBOX_EGRESS_PROXY` (these two also decide which
tools AIplane offers at all — see
[Egress and the capability probe](#egress-and-the-capability-probe)),
`SANDBOX_LEASE_TTL_SECS`
(default 600 — idle-lease reap TTL; keep it above `SANDBOX_MAX_TIMEOUT_SECS`),
`SANDBOX_MAX_LEASES` (default 6 — cap on simultaneously kept-alive containers;
see [Per-turn container reuse](#per-turn-container-reuse)).

**Agent environments** — the nine `ATE_*` variables, all or none, plus the
existing `SANDBOX_WORK_ROOT`: see [Agent environments](#agent-environments).

> **Sizing for large-file work (video, big datasets):** without
> `SANDBOX_WORK_ROOT`, `/work` and `/tmp` are RAM-backed tmpfs charged to the
> `--memory` cgroup, so
> `SANDBOX_WORK_SIZE + SANDBOX_TMP_SIZE` + the job's own RAM must stay under
> `SANDBOX_MEMORY`. Warm/in-flight containers *and* idle per-turn leases both
> count, so budget `SANDBOX_MEMORY × (SANDBOX_MAX_CONCURRENT + SANDBOX_MAX_LEASES)`
> against free host RAM (with headroom). Produced files also pass back through
> AIplane's `sandbox.max_artifact_bytes` cap — raise it for large outputs.

**Egress allowlist** — `deploy/quadlet/allowlist.txt` (one host per line),
consumed by the squid proxy. Default-deny: only listed hosts are reachable.

## Large outputs (context management)

Big stdout/stderr must not blow the model's context window. Three layers,
following the patterns in Anthropic's context-engineering guidance and
OpenAI/Codex tool-output handling:

1. **Source-side cap + preserve.** The in-sandbox agent caps the stream returned to
   the runner and, when large, writes the FULL stream to a `stdout.txt` /
   `stderr.txt` artifact.
2. **Pointers-as-context.** The `run_in_sandbox` result then carries only a
   small head+tail **preview** plus a `full_output_ref` (the artifact id) —
   not the whole stream. The model reads the rest on demand with
   **`read_sandbox_output`** (`grep` / `head` / `tail` / `range`, with bounded
   defaults). Nothing is lost; it's just not inlined.
3. **Cumulative budget + re-callable eviction.** Across tool-loop rounds AIplane keeps the last few `role:"tool"` results verbatim and replaces older
   large ones with a short stub (preserving the `tool_call_id` so the
   tool_call↔result pairing is never orphaned). Evicted output stays
   addressable via its `full_output_ref`.

Operators should still steer the model to filter at the source (grep/awk/duckdb
in-sandbox) rather than dumping raw data.

## Security model & caveats

- **Isolation depends on the runtime.** On podman, run under **`runsc`
  (gVisor)** — a real OCI runtime with its own userspace kernel.
  `crun`/`runc` (plain containers) share the host kernel and are NOT a safe
  boundary (local testing only).
- **The runner is host-root-equivalent** (it drives the host's podman). It binds
  the podman bridge gateway IP (usually `10.88.0.1`), which exists only on that
  bridge — never bind it to an external interface, and front any cross-host hop
  with mTLS.
- **Isolation is self-checked at boot.** The runner runs one probe and logs
  `isolation confirmed` or a loud `SANDBOX IS NOT ISOLATED` if the sandbox
  shares the host kernel (e.g. the runtime didn't apply). Treat the warning as
  a hard stop.
- **Resource caps are enforced at the host cgroup**, not just requested: every
  sandbox gets `--memory` + `--memory-swap` (equal → swap can't be used to
  exceed the cap), `--cpus`, and `--pids-limit`. Sandboxes run with
  `--oom-score-adj=1000` and the runner unit with `OOMScoreAdjust=-800`, so a
  guest memory bomb is reaped before it can take the runner or the host down.
  Per-call wall-clock timeout (clamped to `SANDBOX_MAX_TIMEOUT_SECS`) bounds CPU
  spins; the sandbox is destroyed on overrun. The cgroup view *inside* the guest
  reads "max" (gVisor presents a synthetic cgroupfs) — that's cosmetic; the real
  limit lives on the host cgroup. Tune via the `SANDBOX_*` env in the unit.
- **Defense-in-depth gaps that gVisor already contains** (lower priority): the
  guest permits `unshare -Ur` (user namespaces), `open(/dev/fuse)`, and `mknod`.
  gVisor blocks the privileged follow-on syscalls and doesn't back those devices,
  so none are exploitable today — but they're surface. They're gVisor-internal
  (not controllable via podman flags), so tightening them means a runsc/seccomp
  policy change, not a deploy-config change. `--cap-drop=ALL` +
  `no-new-privileges` are already set.
- **Egress is default-deny** and, when enabled, allowlist-only via squid on an
  `Internal=true` network — a sandbox can reach *only* the proxy, which
  forwards *only* to `allowlist.txt`. When it is off, the network-dependent
  tools are not advertised to the model at all (capability probe, above), so
  "off" means invisible rather than failing. Runtime `pip install` works against the
  PyPI entries; add scraping/API hosts deliberately.
- **A per-turn `run_in_sandbox` lease with egress stays networked for the whole
  turn** (previously every egress job was single-use). The allowlist still
  bounds where it can reach, and the lease is destroyed at turn end / reaped by
  the TTL sweeper; keep `SANDBOX_LEASE_TTL_SECS` tight if this widened window
  matters for your threat model.
- **Runtime `pip install` pulls arbitrary third-party code** into the sandbox.
  That's contained to the one-shot sandbox, but it's still code you didn't
  vet — keep the allowlist tight.
- **Gating:** the tools are off by default and gated per role (RBAC) and per
  token, like every other tool (see `/tools`). Grant them deliberately.
- **Host validation required:** the Rust + wiring is unit-tested in CI, but the
  podman + runtime orchestration can only be verified on the host — run a real
  `run_in_sandbox` call after deploying and confirm `uname -r` inside differs
  from the host (i.e. it ran in an isolated sandbox).
