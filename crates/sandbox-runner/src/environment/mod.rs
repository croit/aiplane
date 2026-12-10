// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Persistent agent environments: the runtime behind `POST /environment`
//! and behind run and file requests that an environment executes
//! (docs/agents-environment.md).

pub(crate) mod ate;
#[cfg(test)]
mod ate_tests;
#[cfg(test)]
pub(crate) mod fake;
pub(crate) mod router;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rama::http::HeaderValue;
use rama::http::StatusCode;
use shared::sandbox::{
    EnvironmentOperation, EnvironmentState, EnvironmentStatus, OwnedAgentWorkspace,
};
use thiserror::Error;

use crate::workspace::{WorkspaceError, validate_identity};

/// A runtime that hosts no environments because no `ATE_*` variable is set.
pub const NOT_CONFIGURED: &str = "agent environments are not configured on this runner; set ATE_API_URL, ATE_CA_FILE, ATE_CLIENT_CREDENTIAL_FILE, ATE_ROUTER_URL, ATE_ATESPACE, ATE_ENVIRONMENT_IMAGE, ATE_WORKER_SELECTOR, ATE_ENVIRONMENT_CPU_MILLICORES and ATE_ENVIRONMENT_MEMORY_BYTES (see docs/sandbox.md)";

/// `ATE_*` is set, but the owner record of an environment has nowhere to live.
pub const WITHOUT_WORK_ROOT: &str = "agent environments are configured but unavailable on this runner; set SANDBOX_WORK_ROOT, the private work root that holds each environment's owner record (see docs/sandbox.md)";

/// The runtime behind a runner's agent environments, or why it has none.
pub enum Environments {
    Available(Arc<dyn EnvironmentRuntime>),
    Unavailable(&'static str),
}

impl Environments {
    /// The state of a runner that was started without any `ATE_*` variable.
    pub fn unavailable() -> Self {
        Self::Unavailable(NOT_CONFIGURED)
    }

    /// Whether the runner hosts environments.
    pub fn available(&self) -> bool {
        matches!(self, Self::Available(_))
    }
}

/// One request for an environment's agent program.
#[derive(Debug)]
pub struct ForwardedRequest {
    /// `/run` or `/workspace`.
    pub path: &'static str,
    pub body: Vec<u8>,
    /// How long the agent program may take to answer, job included.
    pub timeout: Duration,
}

/// An agent program's answer.
#[derive(Debug)]
pub struct ForwardedResponse {
    pub status: StatusCode,
    pub content_type: Option<HeaderValue>,
    pub body: Vec<u8>,
}

/// Why an environment request failed. Its text reaches the gateway and the
/// log, so it never contains a token: at most the file a token is read from.
#[derive(Debug, Error)]
pub enum EnvironmentError {
    /// The agent id is not a canonical lowercase UUID.
    #[error(
        "agent identity is not canonical; an agent environment is named after the agent's canonical lowercase UUID"
    )]
    InvalidIdentity,
    /// The agent's private owner record names another owner, or cannot be read.
    #[error(transparent)]
    Owner(#[from] WorkspaceError),
    #[error("the agent environment does not exist; ensure it first")]
    NotFound,
    #[error("the agent environment crashed: {0}")]
    Crashed(String),
    #[error(
        "the agent environment did not become running within {0} checks; retry, or read its status"
    )]
    NotRunning(usize),
    /// The agent program, or something in front of it, answered with an error.
    #[error("the agent environment answered HTTP {0} for {1}")]
    Upstream(StatusCode, &'static str),
    /// ate or its router could not be reached, refused the call, or answered
    /// something else than expected.
    #[error(transparent)]
    Backend(#[from] anyhow::Error),
}

impl EnvironmentError {
    /// The failure and each of its causes, on one line: what the gateway is
    /// told and what the runner logs.
    pub fn describe(&self) -> String {
        let error: &(dyn std::error::Error + 'static) = match self {
            Self::Backend(error) => error.as_ref(),
            error => error,
        };
        std::iter::successors(Some(error), |error| error.source())
            .map(describe_cause)
            .collect::<Vec<_>>()
            .join(": ")
    }
}

/// One cause on one line. An ate status names its code and its message.
fn describe_cause(error: &(dyn std::error::Error + 'static)) -> String {
    match error.downcast_ref::<rama::http::grpc::Status>() {
        Some(status) => {
            format!("ate answered {:?}: {}", status.code(), status.message()).replace('\n', " ")
        }
        None => error.to_string().replace('\n', " "),
    }
}

/// A runner's persistent agent environments, one per agent.
///
/// Every method compares the agent's owner with the runner's private owner
/// record first, so a request that claims another owner never reaches ate.
#[async_trait]
pub trait EnvironmentRuntime: Send + Sync {
    /// Create the environment if it is absent, then make it usable. Calling
    /// it again for an existing environment is harmless.
    async fn ensure(
        &self,
        agent: &OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, EnvironmentError>;

    /// The environment's current state.
    async fn status(
        &self,
        agent: &OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, EnvironmentError>;

    /// Checkpoint the environment now.
    async fn suspend(
        &self,
        agent: &OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, EnvironmentError>;

    /// Delete the environment and everything in it. An absent environment is
    /// deleted successfully.
    async fn delete(
        &self,
        agent: &OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, EnvironmentError>;

    /// Send one request to the environment's agent program, resuming the
    /// environment first when it is suspended.
    async fn forward(
        &self,
        agent: &OwnedAgentWorkspace,
        request: ForwardedRequest,
    ) -> Result<ForwardedResponse, EnvironmentError>;

    /// Run one operation of `POST /environment`.
    async fn operate(
        &self,
        agent: &OwnedAgentWorkspace,
        operation: EnvironmentOperation,
    ) -> Result<EnvironmentStatus, EnvironmentError> {
        match operation {
            EnvironmentOperation::Ensure => self.ensure(agent).await,
            EnvironmentOperation::Status => self.status(agent).await,
            EnvironmentOperation::Suspend => self.suspend(agent).await,
            EnvironmentOperation::Delete => self.delete(agent).await,
        }
    }
}

/// Name of an agent's actor: `env-` and its canonical agent UUID.
pub fn actor_name(agent: &OwnedAgentWorkspace) -> Result<String, EnvironmentError> {
    validate_identity(agent).map_err(|_| EnvironmentError::InvalidIdentity)?;
    Ok(format!("env-{}", agent.agent_id))
}

/// The state of an environment whose actor does not exist.
pub fn absent() -> EnvironmentStatus {
    EnvironmentStatus {
        state: EnvironmentState::Absent,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::workspace::WorkspaceError;

    fn agent(agent_id: &str) -> OwnedAgentWorkspace {
        OwnedAgentWorkspace {
            owner_user_id: "person".into(),
            agent_id: agent_id.into(),
        }
    }

    #[test]
    fn an_actor_is_named_after_the_canonical_agent_uuid() {
        let name = actor_name(&agent("12345678-1234-4234-8234-123456789abc")).unwrap();
        assert_eq!(name, "env-12345678-1234-4234-8234-123456789abc");
    }

    #[test]
    fn a_non_canonical_agent_id_names_no_actor() {
        for agent_id in [
            "../escape",
            "12345678-1234-4234-8234-123456789ABC",
            "",
            "not-a-uuid",
        ] {
            assert!(
                matches!(
                    actor_name(&agent(agent_id)),
                    Err(EnvironmentError::InvalidIdentity)
                ),
                "{agent_id}"
            );
        }
    }

    #[test]
    fn environments_report_whether_a_runtime_is_available() {
        let runtime: Arc<dyn EnvironmentRuntime> = Arc::new(fake::FakeEnvironment::default());
        assert!(Environments::Available(runtime).available());
        let unavailable = Environments::unavailable();
        assert!(!unavailable.available());
        assert!(matches!(
            unavailable,
            Environments::Unavailable(NOT_CONFIGURED)
        ));
        for variable in [
            "ATE_API_URL",
            "ATE_CA_FILE",
            "ATE_CLIENT_CREDENTIAL_FILE",
            "ATE_ROUTER_URL",
            "ATE_ATESPACE",
            "ATE_ENVIRONMENT_IMAGE",
            "ATE_WORKER_SELECTOR",
            "ATE_ENVIRONMENT_CPU_MILLICORES",
            "ATE_ENVIRONMENT_MEMORY_BYTES",
        ] {
            assert!(NOT_CONFIGURED.contains(variable), "{variable}");
        }
        assert!(WITHOUT_WORK_ROOT.contains("SANDBOX_WORK_ROOT"));
        for reason in [NOT_CONFIGURED, WITHOUT_WORK_ROOT] {
            assert!(reason.contains("docs/sandbox.md"), "{reason}");
        }
    }

    #[test]
    fn an_environment_failure_is_described_with_its_causes_on_one_line() {
        let status =
            rama::http::grpc::Status::new(rama::http::grpc::Code::PermissionDenied, "not\nallowed");
        let error = EnvironmentError::Backend(
            anyhow::Error::from(status).context("CreateActor on ate failed"),
        );
        assert_eq!(
            error.describe(),
            "CreateActor on ate failed: ate answered PermissionDenied: not allowed"
        );
        assert_eq!(
            EnvironmentError::Crashed("probe timed out".into()).describe(),
            "the agent environment crashed: probe timed out"
        );
        assert_eq!(
            EnvironmentError::Owner(WorkspaceError::Retired).describe(),
            WorkspaceError::Retired.to_string()
        );
    }

    #[test]
    fn an_invalid_identity_is_described() {
        assert!(
            EnvironmentError::InvalidIdentity
                .describe()
                .contains("canonical lowercase UUID")
        );
    }

    #[test]
    fn environment_errors_say_what_to_do_without_a_token_or_a_path() {
        let owner = EnvironmentError::Owner(WorkspaceError::OwnerMismatch);
        assert!(owner.to_string().contains("owner"));
        assert!(!EnvironmentError::NotFound.to_string().is_empty());
        assert_eq!(
            EnvironmentError::Upstream(StatusCode::BAD_GATEWAY, "/run").to_string(),
            "the agent environment answered HTTP 502 Bad Gateway for /run"
        );
    }
}
