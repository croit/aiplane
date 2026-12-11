// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! `sandbox-runner` — a small service that executes untrusted / LLM-
//! generated code inside ephemeral, single-use sandboxes and returns
//! stdout/stderr plus any files the run produced.
//!
//! It is the privileged half of the gateway's sandbox tool: it holds
//! podman access and spawns the isolated sandboxes, while the gateway
//! stays unprivileged and only talks HTTP to it (see `docs/sandbox.md`).
//!
//! Run:
//! ```sh
//! SANDBOX_BIND=127.0.0.1:9000 cargo run --bin sandbox-runner
//! ```

mod backend;
mod config;
mod environment;
mod isolation;
mod pool;
mod process;
mod server;
mod workspace;

use std::sync::Arc;

use anyhow::Context as _;
use clap::Parser;
use rama::net::address::SocketAddress;

use crate::backend::{
    ContainerBackend, LocalBackend, NO_CONTAINERS_RUNTIME, NoContainers, PodmanBackend,
};
use crate::config::Config;
use crate::environment::{Environments, WITHOUT_WORK_ROOT};
use crate::pool::Pool;
use crate::server::RunnerState;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,sandbox_runner=info")),
        )
        .init();

    let cfg = Arc::new(Config::parse());
    tracing::info!(
        image = %cfg.image, runtime = %cfg.runtime, pool_size = cfg.pool_size,
        max_concurrent = cfg.max_concurrent, egress = cfg.egress_available(),
        "sandbox-runner starting"
    );

    // `local-unsafe` runs code directly on the host (no container, no
    // isolation) so the feature is exercisable on a dev machine without
    // podman (e.g. macOS). Every other value drives podman.
    // Read first: a runner without containers exists only to host them.
    let environments = environments(&cfg)?;
    let containers = cfg.runs_containers();
    require_work(&cfg, &environments)?;

    let backend: Arc<dyn ContainerBackend> = if !containers {
        tracing::info!(
            "SANDBOX_RUNTIME={NO_CONTAINERS_RUNTIME}: this runner hosts only agent environments and starts no sandbox containers"
        );
        Arc::new(NoContainers)
    } else if cfg.runtime == "local-unsafe" {
        tracing::warn!(
            "SANDBOX_RUNTIME=local-unsafe — running code DIRECTLY ON THE HOST with NO \
             isolation. For local development only; NEVER use this in production."
        );
        Arc::new(LocalBackend::new().context("initialising local backend")?)
    } else {
        let podman = PodmanBackend::new(cfg.clone());
        // A previous process's containers are unusable now (the pool is empty),
        // and a crash mid-job leaves scratch directories behind. Clear both
        // before serving; normal teardown removes them in `destroy`.
        podman
            .reap_stale_containers()
            .await
            .context("confirming stale sandbox containers are absent before startup")?;
        podman.prune_orphan_scratch().await;
        if cfg.work_root.is_some()
            && let Err(error) = podman.verify_workspace_readiness().await
        {
            tracing::warn!(error = %error, "persistent agent storage readiness was not verified; workspace operations remain unavailable");
        }
        Arc::new(podman)
    };
    let pool = Pool::new(backend, cfg.clone());

    // Warm the pool in the background so we start serving immediately;
    // `refresh_image` seeds the target image id, then fills. The first few
    // default-deny calls may pay cold-start until it fills.
    if containers {
        let pool = pool.clone();
        tokio::spawn(async move { pool.refresh_image().await });
    }

    // Periodically re-resolve the workload image; on a rebuild / re-tag,
    // `refresh_image` drains the stale warm containers and re-warms on the
    // new image, so subsequent jobs pick it up without a manual restart.
    // `SANDBOX_IMAGE_CHECK_SECS=0` disables this.
    if containers && cfg.image_check_secs > 0 {
        let pool = pool.clone();
        let every = std::time::Duration::from_secs(cfg.image_check_secs);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.tick().await; // immediate first tick — boot already seeded
            loop {
                tick.tick().await;
                pool.refresh_image().await;
            }
        });
    }

    // Reap leased (kept-alive) containers whose owning turn crashed without
    // releasing them — the belt-and-braces backstop to the gateway's explicit
    // turn-end release. Idle-only (skips in-flight execs).
    pool.spawn_sweeper();

    // Verify the configured runtime actually isolates (catches a silently
    // non-isolating runtime — e.g. `--runtime` ignored over the socket).
    // Skip local-unsafe: it's intentionally not isolated and already warns.
    if containers && cfg.runtime != "local-unsafe" {
        let pool = pool.clone();
        let cfg = cfg.clone();
        tokio::spawn(async move { isolation::check(&pool, &cfg).await });
    }

    let sa: std::net::SocketAddr = cfg
        .bind
        .parse()
        .with_context(|| format!("SANDBOX_BIND `{}` is not host:port", cfg.bind))?;
    let addr = SocketAddress::new(sa.ip(), sa.port());
    tracing::info!(bind = %cfg.bind, "listening");

    let state = Arc::new(RunnerState { pool, environments });
    server::serve(state, addr).await
}

/// The runner's agent environments: none when no `ATE_*` variable is set, and
/// unavailable when the owner record of an environment has no work root.
/// A runner without containers exists only to host agent environments, so
/// it refuses to start without them.
fn require_work(cfg: &Config, environments: &Environments) -> anyhow::Result<()> {
    if !cfg.runs_containers() && !environments.available() {
        anyhow::bail!(
            "SANDBOX_RUNTIME={NO_CONTAINERS_RUNTIME} starts no sandbox containers, so it needs agent environments: set the ATE_* variables and SANDBOX_WORK_ROOT"
        );
    }
    Ok(())
}

fn environments(cfg: &Config) -> anyhow::Result<Environments> {
    let Some(ate) = cfg
        .ate()
        .context("reading the agent environment configuration")?
    else {
        return Ok(Environments::unavailable());
    };
    let Some(work_root) = cfg.work_root.clone() else {
        tracing::warn!("{}", WITHOUT_WORK_ROOT);
        return Ok(Environments::Unavailable(WITHOUT_WORK_ROOT));
    };
    let atespace = ate.atespace.clone();
    let prepared = work_root.clone();
    let runtime = environment::ate::Ate::new(ate, work_root)
        .context("building the ate client from the ATE_* configuration")?;
    workspace::prepare_root(&prepared)
        .with_context(|| format!("preparing SANDBOX_WORK_ROOT {}", prepared.display()))?;
    // The operator admits this identity at ate-api and at the router.
    tracing::info!(%atespace, spiffe_id = %runtime.spiffe_id(), "agent environments enabled");
    Ok(Environments::Available(Arc::new(runtime)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::NOT_CONFIGURED;

    fn configured() -> Config {
        let mut config = Config::for_test();
        config.ate_api_url = Some("https://ate-api.example.invalid".into());
        config.ate_ca_file = Some(config_path("trust-bundle.pem"));
        config.ate_client_credential_file = Some(config_path("credential-bundle.pem"));
        config.ate_router_url = Some("http://ate-router.example.invalid".into());
        config.ate_atespace = Some("aiplane".into());
        config.ate_environment_image = Some(format!(
            "ghcr.io/croit/aiplane-sandbox@sha256:{}",
            "0".repeat(64)
        ));
        config.ate_worker_selector = Some("ate.dev/pool=aiplane".into());
        config.ate_environment_cpu_millicores = Some("2000".into());
        config.ate_environment_memory_bytes = Some("4294967296".into());
        config
    }

    /// A path that does not exist, so that no client is built.
    fn config_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("aiplane-ate-absent-{name}"))
    }

    /// A trust bundle the runner can read, so that another bundle is what
    /// stops it. It is never connected to.
    fn readable_trust_bundle() -> std::path::PathBuf {
        let mut authority = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        authority.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let certificate = authority
            .self_signed(&rcgen::KeyPair::generate().unwrap())
            .unwrap();
        let path = std::env::temp_dir().join(format!(
            "aiplane-ate-trust-{}-{}.pem",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, certificate.pem()).unwrap();
        path
    }

    #[test]
    fn a_runner_without_ate_variables_hosts_no_environments() {
        let state = environments(&Config::for_test()).unwrap();
        assert!(matches!(state, Environments::Unavailable(NOT_CONFIGURED)));
        assert!(!state.available());
    }

    #[test]
    fn a_partly_configured_runner_does_not_start() {
        let mut config = configured();
        config.ate_atespace = None;
        let error = format!(
            "{:?}",
            environments(&config)
                .err()
                .expect("a partly configured runner does not start")
        );
        assert!(error.contains("ATE_ATESPACE"), "{error}");
    }

    #[test]
    fn a_runner_without_containers_requires_environments() {
        let mut config = Config::for_test();
        config.runtime = NO_CONTAINERS_RUNTIME.into();
        let refusal = require_work(&config, &Environments::unavailable()).unwrap_err();
        assert!(refusal.to_string().contains("ATE_*"));
        let hosted =
            Environments::Available(Arc::new(environment::fake::FakeEnvironment::default()));
        require_work(&config, &hosted).unwrap();
        require_work(&Config::for_test(), &Environments::unavailable()).unwrap();
    }

    #[test]
    fn environments_without_a_work_root_are_unavailable_and_say_so() {
        let mut config = configured();
        config.work_root = None;
        let state = environments(&config).unwrap();
        assert!(matches!(
            state,
            Environments::Unavailable(WITHOUT_WORK_ROOT)
        ));
        assert!(!state.available());
    }

    #[test]
    fn a_ca_bundle_that_cannot_be_read_stops_the_runner() {
        let mut config = configured();
        config.work_root = Some(config_path("work"));
        // The startup report prints the failure with each of its causes.
        let error = format!(
            "{:?}",
            environments(&config)
                .err()
                .expect("a runner without a readable CA bundle does not start")
        );
        assert!(error.contains("ATE_CA_FILE"), "{error}");
    }

    #[test]
    fn a_credential_bundle_that_cannot_be_read_stops_the_runner() {
        let mut config = configured();
        config.work_root = Some(config_path("work"));
        config.ate_ca_file = Some(readable_trust_bundle());
        let error = format!(
            "{:?}",
            environments(&config)
                .err()
                .expect("a runner without a readable credential bundle does not start")
        );
        assert!(error.contains("ATE_CLIENT_CREDENTIAL_FILE"), "{error}");
    }
}
