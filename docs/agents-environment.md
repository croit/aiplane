# Agent environments

Status: the slice 1 gateway, migration, runner client and JSON API are
implemented, and so is the Environment tab in the personal agent editor
(toggle, live status, suspend, delete). The runner ate backend is still
pending, as are services and publishing (slice 2) and the environment's tool
MCP servers (slice 3); until the runner backend ships, no deployment hosts
environments and the tab shows the option as unavailable.

A personal agent can optionally own a **persistent environment**: one long-lived,
isolated machine that keeps its whole filesystem and its running processes
between turns. In it the agent installs software, downloads data, develops code,
runs services such as small web servers, and publishes them to its owner.
Without the option, the agent keeps today's behavior: a fresh sandbox
container per turn plus the durable `/workspace` directory
([agent workspace](agents-workspace.md)).

The agent loop does not move. It still runs in the gateway with the agent's
principal, tools, approvals, memory and metering. Only the place where its
sandbox tools execute changes.

## Runtime

Environments run on [Agent Substrate](https://ate.dev) (ate) on Kubernetes. Each
environment is one ate *actor* in the gVisor sandbox class, in an atespace
dedicated to the AIplane deployment. ate checkpoints an idle actor (memory and
filesystem) to object storage and resumes it on the next request, so many idle
environments cost storage, not compute, and a published service wakes its
environment on its first request.

The `sandbox-runner` service is the only component that talks to ate. It runs
inside the cluster and is reached by the gateway at the existing
`sandbox.runner_url`. A runner without ate configuration reports
`environment: false` on `/healthz`, and the gateway then hides the option.

## Shared mechanisms

Reused:

- the gateway→runner protocol in `crates/shared/src/sandbox.rs`
  (`RunRequest`, `RunResponse`, `WorkspaceRequest`, `WorkspaceOperation`,
  `OwnedAgentWorkspace`, `RunnerHealth`) and the gateway's `SandboxClient`;
- `run_in_sandbox` and its wrappers, the workspace file API and the agent
  **Files** tab: with an environment they operate on the environment's
  `/workspace`;
- the gateway-derived workspace scope (`PersonalAgentExecution.binding()`):
  tool arguments never choose the environment;
- group permissions in `gateway_groups` and the RBAC resolver;
- approvals (`chat_turn_suspensions`), the agent activity log, the active-agent
  limit;
- the in-image `sandbox-agent` program, extended with a long-running HTTP mode;
- rama's gRPC client (`rama-grpc`, `prost`) for the ate control API; no new
  crate family.

Added:

- table `agent_environments` (core migration, accessors in `aiplane-agents`);
- group permission `can_use_agent_environment`;
- runner endpoint `POST /environment` and an ate environment backend;
- `sandbox-agent serve`;
- slice 2: the tools `start_service`, `list_services`, `stop_service`,
  `publish_service`, `unpublish_service` and the gateway's service proxy.

## Rights

`can_use_agent_environment` is a group permission like
`can_manage_personal_agents`: administrators hold it, other groups default to
disabled. Turning an environment on, running tools in it and reaching its
published services require the permission at the time of the request. Only the
agent's personal owner manages and reaches an environment; organization agents
are out of scope.

## Data model

```sql
agent_environments:
    agent_id    TEXT PRIMARY KEY REFERENCES agents(principal_id) ON DELETE CASCADE
    state       TEXT NOT NULL   -- provisioning | ready | failed | deleting
    error       TEXT NULL       -- the last provisioning or deletion failure, as reported
    created_at  TEXT NOT NULL
    updated_at  TEXT NOT NULL
```

A row means the owner turned the environment on. Whether the actor is currently
running or suspended, and which services run, comes live from the runner;
nothing about the environment's inside is copied into the gateway database.

## Runner protocol

`RunnerHealth.environment: Option<bool>` reports whether the runner can host
environments.

`POST /environment` takes an `EnvironmentRequest { workspace:
OwnedAgentWorkspace, operation }` with the operations:

| Operation | Effect |
|---|---|
| `ensure` | Creates the actor and its egress policy if absent; idempotent. |
| `status` | Returns the actor state (`running`, `suspended`, `provisioning`, `failed`) and the services. |
| `suspend` | Checkpoints the actor now. |
| `delete` | Deletes the actor and its egress policy; the environment's files are gone. |

Execution and files reuse the existing endpoints. A `RunRequest` whose
`workspace` scope carries `environment: true`, and a `WorkspaceRequest` with
`environment: true`, are forwarded by the runner to the agent's actor instead of
a podman container (the `purpose` stays `workspace` or `browser`; the
environment is a separate flag the gateway derives, never a purpose). The
runner resumes a suspended actor first.

Inside the actor `sandbox-agent serve` listens on port 80 and serves
`POST /run`, `POST /workspace` and, in slice 2, `/services`. The ate router
admits only the runner's identity, so nothing else reaches it. `/run` executes
into a scratch dir that never outlives the response and one at a time;
`/workspace` applies the operation under `SANDBOX_AGENT_WORKSPACE` (default
`/workspace`) with the runner's path rules and statuses, and answers `busy` for a
`list` while a run holds the environment. `retire` is the runner's operation, so
the actor refuses it, and a body must declare `Content-Length`. The endpoints,
the error envelope and both deviations are in
[the in-image agent](sandbox.md#the-in-image-agent-sandbox-agent).

## Network

Egress is on: the actor's egress policy allows TLS to every host on port 443
(`tls_passthrough`, so package managers keep their own certificate trust) and
cleartext HTTP on port 80. ate supports no other protocols: git over SSH and
raw TCP do not work; git over HTTPS does.

Published services (slice 2) are reached through the gateway, never directly:
`https://<service>-<id>.<apps domain>` → gateway (login, permission and owner
check) → runner → ate router → actor port. Each service gets its own host under
a domain separate from the gateway's, so code the agent writes never runs on
the gateway's origin and cannot use the visitor's gateway session.

## Slices

1. Environment on/off and status in the agent editor; `run_in_sandbox` and the
   Files tab operate in the environment; runner ate backend.
2. Services and publishing through the gateway proxy.
3. MCP servers the agent runs in its environment become its tools through the
   existing MCP connectors.
