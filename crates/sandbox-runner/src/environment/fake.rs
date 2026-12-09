// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! An in-memory stand-in for ate's control API, for tests. Forwarding is
//! real: the request goes over HTTP to the router the fake is given.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use shared::sandbox::{EnvironmentStatus, OwnedAgentWorkspace};

use super::actor_name;
use super::router::Router;
use super::{EnvironmentError, EnvironmentRuntime, ForwardedRequest, ForwardedResponse, absent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    Running,
    Suspended,
}

#[derive(Default)]
pub(crate) struct FakeEnvironment {
    actors: Mutex<BTreeMap<String, Lifecycle>>,
    calls: Mutex<Vec<(&'static str, String)>>,
    timeouts: Mutex<Vec<Duration>>,
    router: Option<Router>,
}

impl FakeEnvironment {
    /// A fake that forwards to the agent programs through `router`.
    pub(crate) fn with_router(router: Router) -> Self {
        Self {
            router: Some(router),
            ..Self::default()
        }
    }

    /// Every operation so far, in order: its name and the actor's name.
    pub(crate) fn calls(&self) -> Vec<(&'static str, String)> {
        self.calls.lock().unwrap().clone()
    }

    /// The time limits of the requests forwarded so far.
    pub(crate) fn forward_timeouts(&self) -> Vec<Duration> {
        self.timeouts.lock().unwrap().clone()
    }

    fn record(&self, call: &'static str, actor: &str) {
        self.calls.lock().unwrap().push((call, actor.to_owned()));
    }

    fn lifecycle(&self, actor: &str) -> Result<Lifecycle, EnvironmentError> {
        self.locked_lifecycle(actor)
            .ok_or(EnvironmentError::NotFound)
    }

    fn locked_lifecycle(&self, actor: &str) -> Option<Lifecycle> {
        self.actors.lock().unwrap().get(actor).copied()
    }

    fn set(&self, actor: &str, lifecycle: Lifecycle) {
        self.actors
            .lock()
            .unwrap()
            .insert(actor.to_owned(), lifecycle);
    }

    fn status(lifecycle: Lifecycle) -> EnvironmentStatus {
        EnvironmentStatus {
            state: match lifecycle {
                Lifecycle::Running => shared::sandbox::EnvironmentState::Running,
                Lifecycle::Suspended => shared::sandbox::EnvironmentState::Suspended,
            },
            error: None,
        }
    }
}

#[async_trait]
impl EnvironmentRuntime for FakeEnvironment {
    async fn ensure(
        &self,
        agent: &OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, EnvironmentError> {
        let actor = actor_name(agent)?;
        self.record("ensure", &actor);
        self.set(&actor, Lifecycle::Running);
        Ok(Self::status(Lifecycle::Running))
    }

    async fn status(
        &self,
        agent: &OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, EnvironmentError> {
        let actor = actor_name(agent)?;
        self.record("status", &actor);
        Ok(match self.locked_lifecycle(&actor) {
            Some(lifecycle) => Self::status(lifecycle),
            None => absent(),
        })
    }

    async fn suspend(
        &self,
        agent: &OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, EnvironmentError> {
        let actor = actor_name(agent)?;
        self.record("suspend", &actor);
        self.lifecycle(&actor)?;
        self.set(&actor, Lifecycle::Suspended);
        Ok(Self::status(Lifecycle::Suspended))
    }

    async fn delete(
        &self,
        agent: &OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, EnvironmentError> {
        let actor = actor_name(agent)?;
        self.record("delete", &actor);
        self.actors.lock().unwrap().remove(&actor);
        Ok(absent())
    }

    async fn forward(
        &self,
        agent: &OwnedAgentWorkspace,
        request: ForwardedRequest,
    ) -> Result<ForwardedResponse, EnvironmentError> {
        let actor = actor_name(agent)?;
        let router = self.router.as_ref().ok_or(EnvironmentError::NotFound)?;
        if self.lifecycle(&actor)? == Lifecycle::Suspended {
            self.record("resume", &actor);
            self.set(&actor, Lifecycle::Running);
        }
        self.record("forward", &actor);
        self.timeouts.lock().unwrap().push(request.timeout);
        router.forward(&actor, request).await
    }
}
