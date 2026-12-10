// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Runner configuration, read from the environment (with flag overrides).
//!
//! Every knob has a safe, security-first default: no network, a fresh
//! single-use sandbox per job, conservative resource caps, and a bounded
//! output size. Operators tune them via the `sandbox-runner.container`
//! Quadlet's `Environment=` lines.

use std::time::Duration;

use clap::Parser;

/// `sandbox-runner` — executes untrusted/LLM-generated code in ephemeral,
/// single-use sandboxes and returns stdout/stderr + produced files.
#[derive(Debug, Clone, Parser)]
#[command(name = "sandbox-runner", version)]
pub struct Config {
    /// Address to bind the HTTP API to. Keep this on an internal network
    /// — the API runs arbitrary code and must never be publicly reachable.
    #[arg(long, env = "SANDBOX_BIND", default_value = "127.0.0.1:9000")]
    pub bind: String,

    /// OCI image holding the workload toolchain (python, LibreOffice,
    /// pandoc, typst, ffmpeg, chromium, …) plus `/usr/local/bin/sandbox-agent`.
    #[arg(
        long,
        env = "SANDBOX_IMAGE",
        default_value = "ghcr.io/croit/aiplane-sandbox:latest"
    )]
    pub image: String,

    /// OCI runtime to execute each sandbox under. Defaults to `runsc` (gVisor)
    /// — a real OCI runtime podman drives directly, with its own userspace
    /// kernel (a strong untrusted-code boundary). `crun`/`runc` are for
    /// trusted local testing only (they share the host kernel — no isolation).
    /// The special value `local-unsafe` bypasses the container runtime
    /// entirely and runs code on the host — dev only.
    #[arg(long, env = "SANDBOX_RUNTIME", default_value = "runsc")]
    pub runtime: String,

    /// `podman` binary to drive. A remote client (`CONTAINER_HOST` set to
    /// the host socket) works too — this is just the executable name.
    #[arg(long, env = "SANDBOX_PODMAN", default_value = "podman")]
    pub podman: String,

    /// How many pre-booted, idle sandboxes to keep warm so a tool call
    /// doesn't pay cold-start latency. Each is used at most once.
    #[arg(long, env = "SANDBOX_POOL_SIZE", default_value_t = 3)]
    pub pool_size: usize,

    /// Hard ceiling on concurrent in-flight jobs (warm + on-demand).
    /// Bounds host resource use under load.
    #[arg(long, env = "SANDBOX_MAX_CONCURRENT", default_value_t = 6)]
    pub max_concurrent: usize,

    /// How often (seconds) to re-resolve the workload image's id and, if it
    /// changed (a rebuild / re-tag), drain and rebuild the warm pool so the
    /// next jobs run the new image — no manual `systemctl restart` needed.
    /// `0` disables the check (pool only ever reflects the image present at
    /// boot). The warm pool is always single-use, so this only affects which
    /// image freshly-booted containers use.
    #[arg(long, env = "SANDBOX_IMAGE_CHECK_SECS", default_value_t = 60)]
    pub image_check_secs: u64,

    /// Default per-job wall-clock budget when the caller doesn't specify.
    #[arg(long, env = "SANDBOX_TIMEOUT_SECS", default_value_t = 60)]
    pub default_timeout_secs: u64,

    /// Upper bound the caller's requested timeout is clamped to.
    #[arg(long, env = "SANDBOX_MAX_TIMEOUT_SECS", default_value_t = 300)]
    pub max_timeout_secs: u64,

    /// Memory cap per sandbox (passed to `podman --memory`).
    #[arg(long, env = "SANDBOX_MEMORY", default_value = "1024m")]
    pub memory: String,

    /// CPU cap per sandbox (passed to `podman --cpus`).
    #[arg(long, env = "SANDBOX_CPUS", default_value = "2")]
    pub cpus: String,

    /// Process-count cap per sandbox (passed to `podman --pids-limit`).
    #[arg(long, env = "SANDBOX_PIDS_LIMIT", default_value_t = 256)]
    pub pids_limit: i64,

    /// Size of the writable `/work` scratch tmpfs (the job's CWD). It is
    /// RAM-backed and charged to the `--memory` cgroup, so
    /// `work_size + tmp_size` plus the job's own RAM must fit under
    /// `SANDBOX_MEMORY`. Raise all three together for large-file work like
    /// video transcoding.
    #[arg(long, env = "SANDBOX_WORK_SIZE", default_value = "512m")]
    pub work_size: String,

    /// Size of the writable `/tmp` tmpfs (exec-mounted; chromium and
    /// LibreOffice drop helper binaries here). Same RAM-backed caveat as
    /// [`Self::work_size`].
    #[arg(long, env = "SANDBOX_TMP_SIZE", default_value = "512m")]
    pub tmp_size: String,

    /// Host directory backing each sandbox's `/work` and `/tmp` with bind
    /// mounts instead of runtime-internal tmpfs. Unset keeps the tmpfs
    /// behaviour (and its `size=` caps).
    ///
    /// Why it exists: gVisor implements a `--tmpfs` mount inside its own
    /// Sentry, so the host cannot see the files a job produced — not even via
    /// `podman cp`. Everything therefore had to come back through
    /// `podman exec` stdout, which gVisor caps at 64 KiB per call. Measured on
    /// llm01: 141 ms per exec, i.e. **426 KiB/s**, so a 100 MiB artifact cost
    /// 244 s of pure transport. With a bind mount the runner opens the file
    /// directly and that cost disappears (measured 4.6 GiB/s).
    ///
    /// SECURITY: a bind mount is a writable host path the sandbox controls, so
    /// it can plant symlinks (`out.mp4` → `/etc/shadow`) hoping the runner
    /// reads them back. Reads therefore go through
    /// [`crate::backend::read_sandbox_file`], which opens with `O_NOFOLLOW`,
    /// insists on a regular file, and rejects anything outside the
    /// container's own subdirectory.
    ///
    /// QUOTA: unlike `--tmpfs size=`, a bind mount has no size cap of its
    /// own. Point this at a filesystem whose *size is* the cap — a dedicated
    /// volume or a loopback image — never at the root filesystem, or a
    /// runaway job fills `/`.
    #[arg(long, env = "SANDBOX_WORK_ROOT")]
    pub work_root: Option<std::path::PathBuf>,

    /// Truncate combined stdout/stderr to this many bytes in the response.
    /// Kept context-safe by default (128 KiB ≈ 30–40k tokens): stdout is fed
    /// straight back to the model, and ~1 MiB of text alone can overflow a
    /// model's context window. Raise it for jobs that must return more, but
    /// prefer having the code print a summary, not raw dumps.
    #[arg(long, env = "SANDBOX_MAX_OUTPUT_BYTES", default_value_t = 131_072)]
    pub max_output_bytes: usize,

    /// Podman network to attach a sandbox to when a call requests (and is
    /// granted) egress. This network must route only to the egress proxy.
    /// Empty disables network for every call regardless of the request.
    #[arg(long, env = "SANDBOX_EGRESS_NETWORK", default_value = "")]
    pub egress_network: String,

    /// `HTTP(S)_PROXY` value injected into network-enabled sandboxes so
    /// pip / browsers go through the allowlisting egress proxy. Empty →
    /// no proxy env set (and, with no egress network, no network at all).
    #[arg(long, env = "SANDBOX_EGRESS_PROXY", default_value = "")]
    pub egress_proxy: String,

    /// How long (seconds) a leased (kept-alive) container may sit idle before
    /// the background sweeper reaps it. Leases are freed explicitly by the
    /// gateway at turn end; this is the crash/leak backstop for a gateway that
    /// died mid-turn. MUST exceed `max_timeout_secs` so a single long-running
    /// exec is never swept out from under itself (the sweeper skips containers
    /// with an in-flight job regardless, but the margin is belt-and-braces).
    #[arg(long, env = "SANDBOX_LEASE_TTL_SECS", default_value_t = 600)]
    pub lease_ttl_secs: u64,

    /// Hard ceiling on simultaneously-leased (kept-alive) containers. A leased
    /// container pins host RAM the whole time it's idle (its `/work` + `/tmp`
    /// are RAM-backed tmpfs charged to `--memory`), so this bounds that
    /// commitment independently of `max_concurrent` (which only counts
    /// in-flight execs). When the cap is hit, a keep-alive request still runs
    /// its job — single-use — and returns no `container_id`, so the caller
    /// gracefully loses persistence rather than the runner over-committing RAM.
    /// Budget `(pool_size + max_leases) × SANDBOX_MEMORY` against host RAM.
    #[arg(long, env = "SANDBOX_MAX_LEASES", default_value_t = 6)]
    pub max_leases: usize,

    /// Base URL of ate's control API, over which the runner manages agent
    /// environments. Must be `https://`. Set together with the other `ATE_*`
    /// variables or not at all; see [`Config::ate`].
    #[arg(long, env = "ATE_API_URL")]
    pub ate_api_url: Option<String>,

    /// PEM bundle that the serving certificates of ate-api and of the ate
    /// router are verified against: the cluster trust bundle, projected into
    /// the pod at `/run/substrate-servicedns/trust-bundle.pem`.
    #[arg(long, env = "ATE_CA_FILE")]
    pub ate_ca_file: Option<std::path::PathBuf>,

    /// One PEM file with the pod's private key and its certificate chain,
    /// with which the runner authenticates to ate: the pod certificate,
    /// projected into the pod at `/run/substrate-podidentity/credential-bundle.pem`.
    /// It is read again whenever the file changes, so the kubelet may rotate it.
    #[arg(long, env = "ATE_CLIENT_CREDENTIAL_FILE")]
    pub ate_client_credential_file: Option<std::path::PathBuf>,

    /// Base URL the runner reaches an environment's agent program through.
    #[arg(long, env = "ATE_ROUTER_URL")]
    pub ate_router_url: Option<String>,

    /// Atespace the runner creates its actor template and its actors in: a
    /// DNS label.
    #[arg(long, env = "ATE_ATESPACE")]
    pub ate_atespace: Option<String>,

    /// Image an environment runs, pinned by digest: `name@sha256:<64 hex digits>`.
    #[arg(long, env = "ATE_ENVIRONMENT_IMAGE")]
    pub ate_environment_image: Option<String>,

    /// One Kubernetes label, `key=value`, that selects the ate worker pool
    /// environments run on.
    #[arg(long, env = "ATE_WORKER_SELECTOR")]
    pub ate_worker_selector: Option<String>,

    /// CPU of one environment, in millicores (1000 is one core). At least 1.
    #[arg(long, env = "ATE_ENVIRONMENT_CPU_MILLICORES")]
    pub ate_environment_cpu_millicores: Option<String>,

    /// Memory of one environment, in bytes. At least 1.
    #[arg(long, env = "ATE_ENVIRONMENT_MEMORY_BYTES")]
    pub ate_environment_memory_bytes: Option<String>,
}

/// The `ATE_*` variables of a runner that hosts agent environments, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AteConfig {
    pub api_url: rama::http::Uri,
    pub ca_file: std::path::PathBuf,
    pub client_credential_file: std::path::PathBuf,
    pub router_url: rama::http::Uri,
    pub atespace: String,
    /// The environment image: `name@sha256:<digest>`.
    pub image: String,
    /// The image digest: 64 lowercase hex digits.
    pub image_digest: String,
    /// The one `key=value` label that selects the worker pool.
    pub worker_selector: std::collections::BTreeMap<String, String>,
    pub cpu_millicores: i64,
    pub memory_bytes: i64,
}

impl AteConfig {
    /// Name of the actor template an image has: `env-` and the first 16
    /// digits of its digest, which is a Kubernetes short name.
    pub fn template_name(&self) -> String {
        format!("env-{}", &self.image_digest[..16])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AteConfigError {
    #[error(
        "agent environments are only partly configured on this runner; also set {missing}, or none of the ATE_* variables (see docs/sandbox.md)"
    )]
    Incomplete { missing: String },
    #[error("{variable} is invalid: {reason}")]
    Invalid {
        variable: &'static str,
        reason: String,
    },
}

impl Config {
    /// The ate settings when this runner hosts agent environments.
    ///
    /// `Ok(None)` when no `ATE_*` variable is set. A partial set names what is
    /// missing, and a value that does not parse names its variable.
    pub fn ate(&self) -> Result<Option<AteConfig>, AteConfigError> {
        const IMAGE: &str = "ATE_ENVIRONMENT_IMAGE";
        const SELECTOR: &str = "ATE_WORKER_SELECTOR";
        const CPU: &str = "ATE_ENVIRONMENT_CPU_MILLICORES";
        const MEMORY: &str = "ATE_ENVIRONMENT_MEMORY_BYTES";
        let presence = [
            ("ATE_API_URL", self.ate_api_url.is_some()),
            ("ATE_CA_FILE", self.ate_ca_file.is_some()),
            (
                "ATE_CLIENT_CREDENTIAL_FILE",
                self.ate_client_credential_file.is_some(),
            ),
            ("ATE_ROUTER_URL", self.ate_router_url.is_some()),
            ("ATE_ATESPACE", self.ate_atespace.is_some()),
            (IMAGE, self.ate_environment_image.is_some()),
            (SELECTOR, self.ate_worker_selector.is_some()),
            (CPU, self.ate_environment_cpu_millicores.is_some()),
            (MEMORY, self.ate_environment_memory_bytes.is_some()),
        ];
        if presence.iter().all(|(_, set)| !set) {
            return Ok(None);
        }
        let missing: Vec<_> = presence
            .iter()
            .filter(|(_, set)| !set)
            .map(|(variable, _)| *variable)
            .collect();
        if !missing.is_empty() {
            return Err(AteConfigError::Incomplete {
                missing: missing.join(", "),
            });
        }
        let api_url = self
            .ate_variable("ATE_API_URL")
            .and_then(|value| ate_url("ATE_API_URL", value, true))?;
        let router_url = self
            .ate_variable("ATE_ROUTER_URL")
            .and_then(|value| ate_url("ATE_ROUTER_URL", value, false))?;
        let atespace = self
            .ate_variable("ATE_ATESPACE")
            .and_then(|value| ate_dns_label("ATE_ATESPACE", value))?;
        let (image, image_digest) = self.ate_variable(IMAGE).and_then(ate_image)?;
        let worker_selector = self.ate_variable(SELECTOR).and_then(ate_selector)?;
        let cpu_millicores = self
            .ate_variable(CPU)
            .and_then(|value| ate_number(CPU, value, 999_999, "millicores"))?;
        let memory_bytes = self
            .ate_variable(MEMORY)
            .and_then(|value| ate_number(MEMORY, value, i64::MAX as u64, "bytes"))?;
        Ok(Some(AteConfig {
            api_url,
            ca_file: self.ate_path("ATE_CA_FILE")?,
            client_credential_file: self.ate_path("ATE_CLIENT_CREDENTIAL_FILE")?,
            router_url,
            atespace: atespace.to_owned(),
            image,
            image_digest,
            worker_selector,
            cpu_millicores,
            memory_bytes,
        }))
    }

    /// One text variable of the ate configuration, which must not be empty.
    fn ate_variable<'a>(&'a self, variable: &'static str) -> Result<&'a str, AteConfigError> {
        let value = match variable {
            "ATE_API_URL" => self.ate_api_url.as_deref(),
            "ATE_ROUTER_URL" => self.ate_router_url.as_deref(),
            "ATE_ATESPACE" => self.ate_atespace.as_deref(),
            "ATE_ENVIRONMENT_IMAGE" => self.ate_environment_image.as_deref(),
            "ATE_WORKER_SELECTOR" => self.ate_worker_selector.as_deref(),
            "ATE_ENVIRONMENT_CPU_MILLICORES" => self.ate_environment_cpu_millicores.as_deref(),
            "ATE_ENVIRONMENT_MEMORY_BYTES" => self.ate_environment_memory_bytes.as_deref(),
            _ => None,
        };
        value
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ate_invalid(variable, "is empty"))
    }

    /// One file path variable of the ate configuration, which must not be empty.
    fn ate_path(&self, variable: &'static str) -> Result<std::path::PathBuf, AteConfigError> {
        let value = match variable {
            "ATE_CA_FILE" => self.ate_ca_file.as_deref(),
            "ATE_CLIENT_CREDENTIAL_FILE" => self.ate_client_credential_file.as_deref(),
            _ => None,
        };
        value
            .filter(|value| !value.as_os_str().is_empty())
            .map(std::path::Path::to_path_buf)
            .ok_or_else(|| ate_invalid(variable, "is empty"))
    }

    /// Whether this runner starts sandbox containers at all; `false` for a
    /// runner that hosts only agent environments.
    pub fn runs_containers(&self) -> bool {
        self.runtime != crate::backend::NO_CONTAINERS_RUNTIME
    }

    /// Whether the deployment is wired for any egress at all.
    pub fn egress_available(&self) -> bool {
        !self.egress_network.is_empty()
    }

    /// Resolve the effective timeout for a request: caller value (if any)
    /// clamped to `[1, max_timeout_secs]`, else the default.
    pub fn effective_timeout(&self, requested: Option<u64>) -> Duration {
        let secs = requested
            .unwrap_or(self.default_timeout_secs)
            .clamp(1, self.max_timeout_secs.max(1));
        Duration::from_secs(secs)
    }
}

impl Config {
    /// Fully-populated config for tests, so a new field doesn't have to be
    /// added to every fixture in the crate.
    #[cfg(test)]
    pub fn for_test() -> Config {
        Config {
            bind: "127.0.0.1:9000".into(),
            image: "img".into(),
            runtime: "runsc".into(),
            podman: "podman".into(),
            pool_size: 3,
            max_concurrent: 6,
            image_check_secs: 60,
            default_timeout_secs: 60,
            max_timeout_secs: 300,
            memory: "1024m".into(),
            cpus: "2".into(),
            pids_limit: 256,
            work_size: "512m".into(),
            tmp_size: "512m".into(),
            work_root: None,
            max_output_bytes: 131_072,
            egress_network: String::new(),
            egress_proxy: String::new(),
            lease_ttl_secs: 600,
            max_leases: 6,
            ate_api_url: None,
            ate_ca_file: None,
            ate_client_credential_file: None,
            ate_router_url: None,
            ate_atespace: None,
            ate_environment_image: None,
            ate_worker_selector: None,
            ate_environment_cpu_millicores: None,
            ate_environment_memory_bytes: None,
        }
    }
}

fn ate_invalid(variable: &'static str, reason: &str) -> AteConfigError {
    AteConfigError::Invalid {
        variable,
        reason: reason.to_owned(),
    }
}

/// An absolute http(s) URL with a host and without a query.
fn ate_url(
    variable: &'static str,
    value: &str,
    secure_only: bool,
) -> Result<rama::http::Uri, AteConfigError> {
    let expected = if secure_only {
        "an https:// URL"
    } else {
        "an http:// or https:// URL"
    };
    let malformed = || ate_invalid(variable, &format!("must be {expected} with a host"));
    let uri = value.parse::<rama::http::Uri>().map_err(|_| malformed())?;
    let scheme = uri.scheme_str();
    let scheme_ok = scheme == Some("https") || (!secure_only && scheme == Some("http"));
    if !scheme_ok || uri.host().is_none() {
        return Err(malformed());
    }
    if uri.query().is_some() {
        return Err(ate_invalid(variable, "must not contain a query"));
    }
    Ok(uri)
}

fn ate_dns_label<'a>(variable: &'static str, value: &'a str) -> Result<&'a str, AteConfigError> {
    if ate_label_bytes(value, |byte| byte.is_ascii_lowercase()) {
        Ok(value)
    } else {
        Err(ate_invalid(
            variable,
            "must be a DNS label: 1 to 63 lowercase letters, digits or '-', starting and ending with a letter or digit",
        ))
    }
}

/// Whether `value` is 1 to 63 bytes of digits, `-` and the given letters,
/// starting and ending with a letter or digit.
fn ate_label_bytes(value: &str, letter: fn(byte: u8) -> bool) -> bool {
    let bytes = value.as_bytes();
    (1..=63).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_digit() || letter(*byte) || *byte == b'-')
}

/// Splits the image reference into its name and its sha256 digest.
fn ate_image(value: &str) -> Result<(String, String), AteConfigError> {
    const VARIABLE: &str = "ATE_ENVIRONMENT_IMAGE";
    let digest = value
        .rsplit_once('@')
        .filter(|(_, digest)| digest.starts_with("sha256:"))
        .map(|(_, digest)| &digest["sha256:".len()..])
        .ok_or_else(|| {
            ate_invalid(
                VARIABLE,
                "must pin the image by digest: name@sha256:<64 lowercase hex digits>",
            )
        })?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(ate_invalid(
            VARIABLE,
            "the digest must be 64 lowercase hex digits",
        ));
    }
    let name = &value[..value.len() - digest.len() - "sha256:@".len()];
    if name.is_empty()
        || !name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"./:-_".contains(&byte)
        })
    {
        return Err(ate_invalid(VARIABLE, "is not an image reference"));
    }
    Ok((value.to_owned(), digest.to_owned()))
}

/// Parses the one `key=value` label that selects the worker pool.
fn ate_selector(value: &str) -> Result<std::collections::BTreeMap<String, String>, AteConfigError> {
    const VARIABLE: &str = "ATE_WORKER_SELECTOR";
    let not_a_label = || {
        ate_invalid(
            VARIABLE,
            "must be one Kubernetes label, key=value, of 1 to 63 letters, digits, '-', '_' or '.' on each side; the key may carry a DNS prefix",
        )
    };
    let (key, label) = value.split_once('=').ok_or_else(not_a_label)?;
    if label.contains('=') || !ate_label_bytes(label, |byte| byte.is_ascii_alphabetic()) {
        return Err(not_a_label());
    }
    let name = match key.rsplit_once('/') {
        Some((prefix, name)) => {
            if prefix.is_empty()
                || prefix.len() > 253
                || !prefix
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'.')
            {
                return Err(not_a_label());
            }
            name
        }
        None => key,
    };
    if !ate_label_bytes(name, |byte| byte.is_ascii_alphabetic()) {
        return Err(not_a_label());
    }
    Ok(std::collections::BTreeMap::from([(
        key.to_owned(),
        label.to_owned(),
    )]))
}

/// A positive whole number of at most `maximum`.
fn ate_number(
    variable: &'static str,
    value: &str,
    maximum: u64,
    unit: &str,
) -> Result<i64, AteConfigError> {
    value
        .parse::<u64>()
        .ok()
        .filter(|number| (1..=maximum).contains(number))
        .map(|number| number as i64)
        .ok_or_else(|| {
            ate_invalid(
                variable,
                &format!("must be a whole number of {unit} from 1 to {maximum}"),
            )
        })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn base() -> Config {
        Config {
            bind: "127.0.0.1:9000".into(),
            image: "img".into(),
            runtime: "runsc".into(),
            podman: "podman".into(),
            pool_size: 3,
            max_concurrent: 6,
            image_check_secs: 60,
            default_timeout_secs: 60,
            max_timeout_secs: 300,
            memory: "1024m".into(),
            cpus: "2".into(),
            pids_limit: 256,
            work_size: "512m".into(),
            tmp_size: "512m".into(),
            work_root: None,
            max_output_bytes: 1_048_576,
            egress_network: String::new(),
            egress_proxy: String::new(),
            lease_ttl_secs: 600,
            max_leases: 6,
            ate_api_url: None,
            ate_ca_file: None,
            ate_client_credential_file: None,
            ate_router_url: None,
            ate_atespace: None,
            ate_environment_image: None,
            ate_worker_selector: None,
            ate_environment_cpu_millicores: None,
            ate_environment_memory_bytes: None,
        }
    }

    #[test]
    fn timeout_clamps_to_max_and_floor() {
        let c = base();
        assert_eq!(c.effective_timeout(None), Duration::from_secs(60));
        assert_eq!(c.effective_timeout(Some(10)), Duration::from_secs(10));
        assert_eq!(c.effective_timeout(Some(99_999)), Duration::from_secs(300));
        assert_eq!(c.effective_timeout(Some(0)), Duration::from_secs(1));
    }

    #[test]
    fn egress_off_by_default() {
        assert!(!base().egress_available());
    }

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    const ATE_VARIABLES: [&str; 9] = [
        "ATE_API_URL",
        "ATE_CA_FILE",
        "ATE_CLIENT_CREDENTIAL_FILE",
        "ATE_ROUTER_URL",
        "ATE_ATESPACE",
        "ATE_ENVIRONMENT_IMAGE",
        "ATE_WORKER_SELECTOR",
        "ATE_ENVIRONMENT_CPU_MILLICORES",
        "ATE_ENVIRONMENT_MEMORY_BYTES",
    ];

    /// Sets one `ATE_*` variable, by the name the error messages use.
    fn set(config: &mut Config, variable: &str, value: &str) {
        let text = || Some(value.to_owned());
        let path = || Some(PathBuf::from(value));
        match variable {
            "ATE_API_URL" => config.ate_api_url = text(),
            "ATE_CA_FILE" => config.ate_ca_file = path(),
            "ATE_CLIENT_CREDENTIAL_FILE" => config.ate_client_credential_file = path(),
            "ATE_ROUTER_URL" => config.ate_router_url = text(),
            "ATE_ATESPACE" => config.ate_atespace = text(),
            "ATE_ENVIRONMENT_IMAGE" => config.ate_environment_image = text(),
            "ATE_WORKER_SELECTOR" => config.ate_worker_selector = text(),
            "ATE_ENVIRONMENT_CPU_MILLICORES" => config.ate_environment_cpu_millicores = text(),
            "ATE_ENVIRONMENT_MEMORY_BYTES" => config.ate_environment_memory_bytes = text(),
            other => panic!("unknown ATE variable {other}"),
        }
    }

    fn valid(variable: &str) -> String {
        match variable {
            "ATE_API_URL" => "https://ate-api.example.invalid/apis/substrate.ateapi.v1",
            "ATE_CA_FILE" => "/run/substrate-servicedns/trust-bundle.pem",
            "ATE_CLIENT_CREDENTIAL_FILE" => "/run/substrate-podidentity/credential-bundle.pem",
            "ATE_ROUTER_URL" => "https://ate-router.example.invalid",
            "ATE_ATESPACE" => "aiplane",
            "ATE_WORKER_SELECTOR" => "ate.dev/pool=aiplane",
            "ATE_ENVIRONMENT_CPU_MILLICORES" => "2000",
            "ATE_ENVIRONMENT_MEMORY_BYTES" => "4294967296",
            "ATE_ENVIRONMENT_IMAGE" => {
                return format!("ghcr.io/croit/aiplane-sandbox@sha256:{DIGEST}");
            }
            other => panic!("unknown ATE variable {other}"),
        }
        .to_owned()
    }

    /// A config with every `ATE_*` variable set to a valid value.
    fn ate() -> Config {
        let mut config = Config::for_test();
        for variable in ATE_VARIABLES {
            set(&mut config, variable, &valid(variable));
        }
        config
    }

    fn names(error: &AteConfigError) -> Vec<&'static str> {
        ATE_VARIABLES
            .iter()
            .copied()
            .filter(|name| error.to_string().contains(name))
            .collect()
    }

    #[test]
    fn all_ate_variables_make_environments_available() {
        let ate = ate().ate().unwrap().expect("environments are configured");
        assert_eq!(ate.api_url.to_string(), valid("ATE_API_URL"));
        // A `Uri` prints an empty path as `/`.
        assert_eq!(
            ate.router_url.to_string(),
            "https://ate-router.example.invalid/"
        );
        assert_eq!(ate.ca_file, PathBuf::from(valid("ATE_CA_FILE")));
        assert_eq!(
            ate.client_credential_file,
            PathBuf::from(valid("ATE_CLIENT_CREDENTIAL_FILE"))
        );
        assert_eq!(ate.atespace, "aiplane");
        assert_eq!(ate.image, valid("ATE_ENVIRONMENT_IMAGE"));
        assert_eq!(
            ate.worker_selector.iter().collect::<Vec<_>>(),
            vec![(&"ate.dev/pool".to_string(), &"aiplane".to_string())]
        );
        assert_eq!(ate.cpu_millicores, 2000);
        assert_eq!(ate.memory_bytes, 4_294_967_296);
        assert_eq!(ate.template_name(), "env-0123456789abcdef");
    }

    #[test]
    fn no_ate_variable_leaves_environments_unavailable_without_an_error() {
        assert_eq!(Config::for_test().ate().unwrap(), None);
    }

    #[test]
    fn a_partly_configured_runner_names_the_missing_ate_variables() {
        // One variable alone names the other eight.
        for variable in ATE_VARIABLES {
            let mut config = Config::for_test();
            set(&mut config, variable, &valid(variable));
            let error = config.ate().unwrap_err();
            assert_eq!(
                names(&error),
                ATE_VARIABLES
                    .iter()
                    .copied()
                    .filter(|name| *name != variable)
                    .collect::<Vec<_>>(),
                "{variable}"
            );
        }
        // All but one names exactly that one.
        for missing in ATE_VARIABLES {
            let mut config = Config::for_test();
            for variable in ATE_VARIABLES.iter().filter(|name| **name != missing) {
                set(&mut config, variable, &valid(variable));
            }
            assert_eq!(names(&config.ate().unwrap_err()), vec![missing]);
        }
    }

    #[test]
    fn an_invalid_ate_value_names_its_variable() {
        let cases: [(&str, &[&str]); 9] = [
            (
                "ATE_API_URL",
                &[
                    "",
                    "ate-api.example.invalid",
                    "http://ate-api.example.invalid",
                    "https:///apis/substrate.ateapi.v1",
                    "https://ate-api.example.invalid?x=1",
                ],
            ),
            ("ATE_CA_FILE", &[""]),
            ("ATE_CLIENT_CREDENTIAL_FILE", &[""]),
            (
                "ATE_ROUTER_URL",
                &[
                    "",
                    "ate-router.example.invalid",
                    "ftp://ate-router.example.invalid",
                ],
            ),
            (
                "ATE_ATESPACE",
                &["", "AIPLANE", "-aiplane", "aiplane-", "a/b", "ate plane"],
            ),
            (
                "ATE_ENVIRONMENT_IMAGE",
                &[
                    "",
                    "ghcr.io/croit/aiplane-sandbox:latest",
                    "ghcr.io/croit/aiplane-sandbox",
                    "name@sha256:abc",
                    &format!("name@sha256:{}", &DIGEST[..63]),
                    &format!("name@sha256:{}", DIGEST.to_uppercase()),
                    &format!("name@sha512:{DIGEST}"),
                    &format!("@sha256:{DIGEST}"),
                    &format!("name with spaces@sha256:{DIGEST}"),
                ],
            ),
            (
                "ATE_WORKER_SELECTOR",
                &[
                    "",
                    "pool",
                    "=aiplane",
                    "pool=",
                    "pool=aiplane=extra",
                    "pool=ai plane",
                    "ate.dev/pool=aiplane,other=value",
                ],
            ),
            (
                "ATE_ENVIRONMENT_CPU_MILLICORES",
                &["", "two", "0", "-1", "1_000_000", "2000.5"],
            ),
            (
                "ATE_ENVIRONMENT_MEMORY_BYTES",
                &["", "four", "0", "-8", "9223372036854775808"],
            ),
        ];
        for (variable, values) in cases {
            for value in values {
                let mut config = ate();
                set(&mut config, variable, value);
                let error = config.ate().unwrap_err();
                assert_eq!(names(&error), vec![variable], "{variable}={value:?}");
            }
        }
    }
}
