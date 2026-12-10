// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Agent environments on ate: one actor per agent, created from one actor
//! template per image (docs/sandbox.md, "Agent environments").

use std::future::Future;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use anyhow::anyhow;
use async_trait::async_trait;
use rama::http::grpc::{Code, Response, Status};
use rama::net::tls::client::TlsClientConfig;
use rama::tls::rustls::client::RustlsClientConfigExt as _;
use rustls::SignatureScheme;
use rustls::client::ResolvesClientCert;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::pem::PemObject;
use rustls::sign::CertifiedKey;
use shared::sandbox::{EnvironmentState, EnvironmentStatus, OwnedAgentWorkspace};

use super::router::{Http, Router, http_client};
use super::{
    EnvironmentError, EnvironmentRuntime, ForwardedRequest, ForwardedResponse, absent, actor_name,
};
pub(crate) use crate::config::AteConfig;
use crate::workspace::bind_owner;

/// ate's control API, generated from `proto/ateapi.proto`. Most of it is
/// never sent by the runner, and its doc comments are ate's.
#[allow(dead_code, clippy::doc_overindented_list_items)]
pub(super) mod pb {
    rama::http::grpc::include_proto!("substrate.ateapi.v1");
}

/// States read while waiting for a resumed environment, at most.
pub(super) const RUNNING_POLLS: usize = 60;
/// Time between two of those states.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Time ate has to answer a call that only reads or writes a record.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Time ate has to create a template or to resume an actor, which boots the
/// image and waits for its wakeup probe.
const START_TIMEOUT: Duration = Duration::from_secs(300);
/// The most read from the trust bundle or from the credential bundle.
const MAX_BUNDLE_BYTES: u64 = 1024 * 1024;

type Client = pb::control_client::ControlClient<Http>;

/// The crypto provider of the runner's TLS: aws-lc-rs, the rustls provider
/// that offers the post-quantum hybrid key exchange X25519MLKEM768, first.
pub(super) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// The runner's TLS to ate: one configuration for its control API and for its
/// router. The runner authenticates with its pod certificate, so its identity
/// is that certificate's SPIFFE id.
pub(super) struct Tls {
    pub config: rustls::ClientConfig,
    /// The SPIFFE id in the pod certificate: what ate-api and the router admit.
    pub spiffe_id: String,
}

/// The runner's TLS: aws-lc-rs, the certificates in `ca_file` as its only
/// roots, the pod certificate in `credential_file` as its identity, and
/// HTTP/2 before HTTP/1.1. Reading the credential bundle is the startup
/// check: nothing starts with a bundle that cannot be used.
pub(super) fn client_tls(ca_file: &Path, credential_file: &Path) -> anyhow::Result<Tls> {
    let provider = provider();
    // rama's connector builds a configuration of its own before it takes this
    // one, from the process default provider. A workspace build compiles more
    // than one provider, so rustls then has no default by itself.
    let _ = (*provider).clone().install_default();
    let roots = roots(ca_file)?;
    let credential = credential_resolver_with(credential_file, provider.clone())?;
    let key = credential.current()?;
    let spiffe_id = spiffe_id(&key).map_err(|reason| {
        anyhow!(
            "ATE_CLIENT_CREDENTIAL_FILE: {}: {reason}",
            credential_file.display()
        )
    })?;
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| {
            anyhow!("the aws-lc-rs provider supports no TLS protocol version: {error}")
        })?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    // Every connection presents the certificate on disk now. A resumed
    // session inherits the authentication of the handshake that established
    // it, so a connection made after a rotation would still be the previous
    // certificate to ate, and a withdrawn one would stay admitted until its
    // sessions expire. The runner opens few connections; the full handshake
    // costs nothing that matters.
    config.resumption = rustls::client::Resumption::disabled();
    config.client_auth_cert_resolver = Arc::new(credential);
    Ok(Tls { config, spiffe_id })
}

/// The runner's client TLS for rama's connector. The connector takes no
/// finished configuration, so this is the hook through which the runner
/// replaces the one the connector builds.
fn private_tls(config: Arc<rustls::ClientConfig>) -> TlsClientConfig {
    TlsClientConfig::new().with_modify_rustls_config(move |_| Ok(config.as_ref().clone()))
}

/// The pod certificate of the credential bundle at `path`, as last read.
#[cfg(test)]
pub(super) fn credential_resolver(path: &Path) -> anyhow::Result<RotatingCredential> {
    credential_resolver_with(path, provider())
}

fn credential_resolver_with(
    path: &Path,
    provider: Arc<rustls::crypto::CryptoProvider>,
) -> anyhow::Result<RotatingCredential> {
    let credential = RotatingCredential {
        path: path.to_path_buf(),
        provider,
        loaded: Mutex::new(None),
    };
    credential.current()?;
    Ok(credential)
}

/// The certificate the runner presents, read again whenever its bundle
/// changed on disk.
///
/// The kubelet rotates the pod certificate by replacing the bundle, so it is
/// not read once at startup: every handshake asks for it, and the file is
/// read again when its modification time **or** its length differs from the
/// ones recorded with the bundle in use. Two signals, because each alone
/// misses a case: a file system may stamp two writes within its time
/// granularity with the same modification time, and a new certificate may
/// have the same length as the old one. A change that keeps both is noticed
/// only at the next one.
#[derive(Debug)]
pub(super) struct RotatingCredential {
    path: PathBuf,
    provider: Arc<rustls::crypto::CryptoProvider>,
    loaded: Mutex<Option<Loaded>>,
}

#[derive(Debug)]
struct Loaded {
    /// When the bundle was last modified and how long it was, as read.
    modified_and_length: (SystemTime, u64),
    key: Arc<CertifiedKey>,
}

impl RotatingCredential {
    /// The certificate for the next handshake.
    fn current(&self) -> anyhow::Result<Arc<CertifiedKey>> {
        let named = |operation: &str| {
            format!(
                "ATE_CLIENT_CREDENTIAL_FILE: {operation} {}",
                self.path.display()
            )
        };
        let metadata = std::fs::metadata(&self.path)
            .with_context(|| named("reading the modification time of"))?;
        let modified = metadata
            .modified()
            .with_context(|| named("reading the modification time of"))?;
        let modified_and_length = (modified, metadata.len());
        let mut loaded = self.loaded.lock().unwrap();
        if let Some(loaded) = loaded.as_ref()
            && loaded.modified_and_length == modified_and_length
        {
            return Ok(loaded.key.clone());
        }
        let key = Arc::new(read_credential(&self.path, &self.provider)?);
        *loaded = Some(Loaded {
            modified_and_length,
            key: key.clone(),
        });
        Ok(key)
    }
}

impl ResolvesClientCert for RotatingCredential {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        _signature_schemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        match self.current() {
            Ok(key) => Some(key),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "the ate client credential could not be read again; the certificate read last stays in use"
                );
                self.loaded
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|loaded| loaded.key.clone())
            }
        }
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// The pod certificate and its private key in the bundle at `path`, checked:
/// the key is an ECDSA P-256 key and belongs to the certificate. The errors
/// name the file, never what is in it.
fn read_credential(
    path: &Path,
    provider: &rustls::crypto::CryptoProvider,
) -> anyhow::Result<CertifiedKey> {
    let invalid = |what: &str| anyhow!("ATE_CLIENT_CREDENTIAL_FILE: {} {what}", path.display());
    let pem = read_bounded(path).with_context(|| {
        format!(
            "ATE_CLIENT_CREDENTIAL_FILE: reading {} failed",
            path.display()
        )
    })?;
    let key =
        PrivateKeyDer::from_pem_slice(&pem).map_err(|_| invalid("holds no private key in PEM"))?;
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<_, _>>()
        .map_err(|_| invalid("holds a certificate that is not PEM"))?;
    if chain.is_empty() {
        return Err(invalid("holds no certificate"));
    }
    let key = provider
        .key_provider
        .load_private_key(key)
        .map_err(|error| invalid(&format!("holds a private key that cannot be used: {error}")))?;
    if key
        .choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])
        .is_none()
    {
        return Err(invalid(
            "holds a private key that is not an ECDSA P-256 key; the pod certificate is issued for ECDSAP256",
        ));
    }
    let key = CertifiedKey::new(chain, key);
    match key.keys_match() {
        Ok(()) => Ok(key),
        Err(_) => Err(invalid(
            "holds a private key that does not belong to the first certificate in it",
        )),
    }
}

/// The first SPIFFE id among a certificate's URI subject alternative names.
fn spiffe_id(key: &CertifiedKey) -> anyhow::Result<String> {
    use rama::crypto::dep::x509_parser::extensions::{GeneralName, ParsedExtension};

    let certificate = key
        .end_entity_cert()
        .map_err(|_| anyhow!("holds no certificate"))?;
    let (_, certificate) =
        rama::crypto::dep::x509_parser::parse_x509_certificate(certificate.as_ref())
            .map_err(|_| anyhow!("holds a certificate that cannot be read"))?;
    certificate
        .extensions()
        .iter()
        .filter_map(|extension| match extension.parsed_extension() {
            ParsedExtension::SubjectAlternativeName(names) => {
                names.general_names.iter().find_map(|name| match name {
                    GeneralName::URI(uri) if uri.starts_with("spiffe://") => {
                        Some((*uri).to_owned())
                    }
                    _ => None,
                })
            }
            _ => None,
        })
        .next()
        .ok_or_else(|| {
            anyhow!("holds a certificate without a SPIFFE id as a URI subject alternative name")
        })
}

/// The file's bytes, if it is small enough for a bundle.
fn read_bounded(path: &Path) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::io::Read::take(std::fs::File::open(path)?, MAX_BUNDLE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BUNDLE_BYTES {
        return Err(anyhow!(
            "{} is larger than {MAX_BUNDLE_BYTES} bytes",
            path.display()
        ));
    }
    Ok(bytes)
}

/// The certificates in `ca_file`, as the runner's only roots.
fn roots(ca_file: &Path) -> anyhow::Result<rustls::RootCertStore> {
    let named = |error: String| format!("{}: {error}", ca_file.display());
    let pem = read_bounded(ca_file)
        .with_context(|| format!("ATE_CA_FILE: reading {} failed", ca_file.display()))?;
    let certificates: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<_, _>>()
        .map_err(|error| anyhow!("ATE_CA_FILE: {}", named(error.to_string())))?;
    let mut roots = rustls::RootCertStore::empty();
    let (added, ignored) = roots.add_parsable_certificates(certificates);
    if ignored > 0 {
        tracing::warn!(
            ignored,
            "ATE_CA_FILE holds certificates that could not be parsed; they are not trusted"
        );
    }
    if added == 0 {
        return Err(anyhow!(
            "ATE_CA_FILE: {} holds no usable certificate ({ignored} ignored); it must be the trust bundle that signed ate-api's and the ate router's serving certificates",
            ca_file.display()
        ));
    }
    Ok(roots)
}

/// The status of an ate error, when it is one.
fn status_of(error: &anyhow::Error) -> Option<&Status> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<Status>())
}

fn refused(error: &anyhow::Error, code: Code) -> bool {
    status_of(error).is_some_and(|status| status.code() == code)
}

/// ate's control API, for one atespace.
struct Control {
    client: Client,
    atespace: String,
}

impl Control {
    fn reference(&self, name: &str) -> pb::ObjectRef {
        pb::ObjectRef {
            atespace: self.atespace.clone(),
            name: name.to_owned(),
        }
    }

    /// The actor named `name`, or `None` when ate has none.
    async fn actor(&self, name: &str) -> anyhow::Result<Option<pb::Actor>> {
        self.optional(
            "GetActor",
            CALL_TIMEOUT,
            self.client.get_actor(pb::GetActorRequest {
                actor: Some(self.reference(name)),
            }),
        )
        .await
    }

    /// Creates the actor `name` from the template `template`.
    async fn create_actor(&self, name: &str, template: &str) -> anyhow::Result<()> {
        let actor = pb::Actor {
            metadata: Some(pb::ResourceMetadata {
                atespace: self.atespace.clone(),
                name: name.to_owned(),
                ..Default::default()
            }),
            actor_template: Some(self.reference(template)),
            ..Default::default()
        };
        self.created(
            "CreateActor",
            CALL_TIMEOUT,
            self.client
                .create_actor(pb::CreateActorRequest { actor: Some(actor) }),
        )
        .await
    }

    async fn resume(&self, name: &str) -> anyhow::Result<()> {
        self.call(
            "ResumeActor",
            START_TIMEOUT,
            self.client.resume_actor(pb::ResumeActorRequest {
                actor: Some(self.reference(name)),
                options: None,
            }),
        )
        .await
        .map(|_: pb::ResumeActorResponse| ())
    }

    async fn suspend(&self, name: &str) -> anyhow::Result<pb::Actor> {
        let response: pb::SuspendActorResponse = self
            .call(
                "SuspendActor",
                START_TIMEOUT,
                self.client.suspend_actor(pb::SuspendActorRequest {
                    actor: Some(self.reference(name)),
                    options: None,
                }),
            )
            .await?;
        response
            .actor
            .with_context(|| format!("SuspendActor returned no actor for {name}"))
    }

    async fn delete_actor(&self, name: &str) -> anyhow::Result<()> {
        self.removed(
            "DeleteActor",
            START_TIMEOUT,
            self.client.delete_actor(pb::DeleteActorRequest {
                actor: Some(self.reference(name)),
                options: None,
            }),
        )
        .await
    }

    /// The actor's egress policy, or `None` when it has none.
    async fn egress_policy(&self, name: &str) -> anyhow::Result<Option<pb::EgressPolicy>> {
        self.optional(
            "GetActorEgressPolicy",
            CALL_TIMEOUT,
            self.client
                .get_actor_egress_policy(pb::GetActorEgressPolicyRequest {
                    actor: Some(self.reference(name)),
                    name: EGRESS_POLICY_NAME.to_owned(),
                }),
        )
        .await
    }

    async fn create_egress_policy(
        &self,
        name: &str,
        policy: pb::EgressPolicy,
    ) -> anyhow::Result<()> {
        self.created(
            "CreateActorEgressPolicy",
            CALL_TIMEOUT,
            self.client
                .create_actor_egress_policy(pb::CreateActorEgressPolicyRequest {
                    actor: Some(self.reference(name)),
                    egress_policy: Some(policy),
                }),
        )
        .await
    }

    async fn delete_egress_policy(&self, name: &str) -> anyhow::Result<()> {
        self.removed(
            "DeleteActorEgressPolicy",
            CALL_TIMEOUT,
            self.client
                .delete_actor_egress_policy(pb::DeleteActorEgressPolicyRequest {
                    actor: Some(self.reference(name)),
                    name: EGRESS_POLICY_NAME.to_owned(),
                    options: None,
                }),
        )
        .await
    }

    async fn template(&self, name: &str) -> anyhow::Result<Option<pb::ActorTemplate>> {
        self.optional(
            "GetActorTemplate",
            CALL_TIMEOUT,
            self.client.get_actor_template(pb::GetActorTemplateRequest {
                actor_template: Some(self.reference(name)),
            }),
        )
        .await
    }

    /// Creates the actor template and returns what ate stored. A template
    /// another request created in the meantime counts as created: it is read
    /// back, and the caller still compares it with the configuration.
    async fn create_template(
        &self,
        template: pb::ActorTemplate,
    ) -> anyhow::Result<pb::ActorTemplate> {
        let name = template
            .metadata
            .as_ref()
            .map(|metadata| metadata.name.clone())
            .unwrap_or_default();
        match self
            .call(
                "CreateActorTemplate",
                START_TIMEOUT,
                self.client
                    .create_actor_template(pb::CreateActorTemplateRequest {
                        actor_template: Some(template),
                    }),
            )
            .await
        {
            Ok(created) => Ok(created),
            Err(error) if refused(&error, Code::AlreadyExists) => {
                self.template(&name).await?.with_context(|| {
                    format!(
                        "ate reports the actor template {name} as existing, then does not find it"
                    )
                })
            }
            Err(error) => Err(error),
        }
    }

    /// A call for a resource that may not exist. `None` then.
    async fn optional<M>(
        &self,
        what: &'static str,
        timeout: Duration,
        call: impl Future<Output = Result<Response<M>, Status>>,
    ) -> anyhow::Result<Option<M>> {
        match self.call(what, timeout, call).await {
            Ok(message) => Ok(Some(message)),
            Err(error) if refused(&error, Code::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// A call that creates a resource. One that another request created in
    /// the meantime counts as created.
    async fn created<M>(
        &self,
        what: &'static str,
        timeout: Duration,
        call: impl Future<Output = Result<Response<M>, Status>>,
    ) -> anyhow::Result<()> {
        match self.call(what, timeout, call).await {
            Ok(_) => Ok(()),
            Err(error) if refused(&error, Code::AlreadyExists) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// A call that removes a resource. One that is already gone counts as
    /// removed.
    async fn removed<M>(
        &self,
        what: &'static str,
        timeout: Duration,
        call: impl Future<Output = Result<Response<M>, Status>>,
    ) -> anyhow::Result<()> {
        match self.call(what, timeout, call).await {
            Ok(_) => Ok(()),
            Err(error) if refused(&error, Code::NotFound) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Runs one call and returns its message. A status from ate, a timeout
    /// and a transport failure each say which call failed.
    async fn call<M>(
        &self,
        what: &'static str,
        timeout: Duration,
        call: impl Future<Output = Result<Response<M>, Status>>,
    ) -> anyhow::Result<M> {
        let response = tokio::time::timeout(timeout, call)
            .await
            .with_context(|| format!("ate did not answer {what} within {timeout:?}"))?
            .with_context(|| format!("{what} on ate failed"))?;
        Ok(response.into_inner())
    }
}

/// Name every actor's single egress policy has.
const EGRESS_POLICY_NAME: &str = "default";

/// Name of the volume an environment keeps its files on.
const WORKSPACE_VOLUME: &str = "workspace";

/// The actor template of the configured image: one container that runs
/// `sandbox-agent serve`, with a durable `/workspace`, kept together with its
/// memory when it is checkpointed.
pub(super) fn actor_template(config: &AteConfig) -> pb::ActorTemplate {
    pb::ActorTemplate {
        metadata: Some(pb::ResourceMetadata {
            atespace: config.atespace.clone(),
            name: config.template_name(),
            ..Default::default()
        }),
        worker_selector: Some(pb::Selector {
            match_labels: config.worker_selector.clone().into_iter().collect(),
        }),
        containers: vec![pb::Container {
            name: "sandbox-agent".into(),
            image: config.image.clone(),
            command: vec![
                "/usr/local/bin/sandbox-agent".into(),
                "serve".into(),
                "--port".into(),
                "80".into(),
            ],
            volume_mounts: vec![pb::VolumeMount {
                name: WORKSPACE_VOLUME.into(),
                mount_path: "/workspace".into(),
            }],
            wakeup_probe: Some(pb::WakeupProbe {
                http_get: Some(pb::HttpGetAction {
                    path: "/healthz".into(),
                    port: 80,
                }),
                timeout_seconds: 30,
            }),
            ..Default::default()
        }],
        volumes: vec![pb::Volume {
            name: WORKSPACE_VOLUME.into(),
            durable_dir: Some(pb::DurableDirVolumeSource {}),
            ..Default::default()
        }],
        snapshot_config: Some(pb::SnapshotConfig {
            preferred_fidelity: pb::SnapshotFidelity::Memory as i32,
            ..Default::default()
        }),
        resources: Some(pb::ResourceRequirements {
            limits: Some(pb::Resources {
                cpu_millicores: config.cpu_millicores,
                memory_bytes: config.memory_bytes,
            }),
        }),
        ..Default::default()
    }
}

/// The egress policy of every environment: TLS to every host on port 443,
/// passed through unread so the environment keeps its own certificate trust,
/// and cleartext HTTP on port 80. ate allows no other protocol.
pub(super) fn egress_policy(config: &AteConfig) -> pb::EgressPolicy {
    fn ports(number: i32) -> pb::Ports {
        pb::Ports {
            all: None,
            numbers: vec![number],
        }
    }
    pb::EgressPolicy {
        metadata: Some(pb::ResourceMetadata {
            atespace: config.atespace.clone(),
            name: EGRESS_POLICY_NAME.into(),
            ..Default::default()
        }),
        rules: vec![
            pb::EgressRule {
                tls_passthrough: Some(pb::TlsPassthroughRule {
                    hostnames: vec!["*".into()],
                    ports: Some(ports(443)),
                }),
                ..Default::default()
            },
            pb::EgressRule {
                http: Some(pb::HttpRule {
                    hostnames: vec!["*".into()],
                    ports: Some(ports(80)),
                    effects: None,
                }),
                ..Default::default()
            },
        ],
    }
}

/// Where an existing actor template differs from the configured one, naming
/// the variables that set it. `None` when they agree.
///
/// Only what the `ATE_*` variables set is compared: an operator who changes
/// one must hear that the template on ate did not, because ate templates are
/// immutable and the difference would otherwise be silent.
pub(super) fn template_difference(
    existing: &pb::ActorTemplate,
    wanted: &pb::ActorTemplate,
) -> Option<&'static str> {
    if template_image(existing) != template_image(wanted) {
        Some("image (ATE_ENVIRONMENT_IMAGE)")
    } else if template_selector(existing) != template_selector(wanted) {
        Some("worker selector (ATE_WORKER_SELECTOR)")
    } else if existing.resources != wanted.resources {
        Some("resources (ATE_ENVIRONMENT_CPU_MILLICORES, ATE_ENVIRONMENT_MEMORY_BYTES)")
    } else {
        None
    }
}

fn template_image(template: &pb::ActorTemplate) -> Option<&str> {
    template
        .containers
        .first()
        .map(|container| container.image.as_str())
}

fn template_selector(
    template: &pb::ActorTemplate,
) -> Option<std::collections::HashMap<String, String>> {
    template
        .worker_selector
        .as_ref()
        .map(|selector| selector.match_labels.clone())
}

/// Why an actor crashed, as ate told it.
fn crash_message(status: &pb::ActorStatus) -> String {
    status
        .crash
        .as_ref()
        .map(|crash| crash.message.trim())
        .filter(|message| !message.is_empty())
        .unwrap_or("ate gave no reason")
        .to_owned()
}

/// Maps an actor to the state the gateway is told.
///
/// `Resuming`, `Suspending` and `Reverting` end on their own, and so does an
/// actor that is going away (`Deleting`); an actor whose state was never set
/// (`Unspecified`, also what an unknown state number reads as) has not
/// started. All of those are [`EnvironmentState::Provisioning`]: in progress,
/// not failed.
pub(super) fn environment_status(actor: &pb::Actor) -> EnvironmentStatus {
    let status = actor.status.clone().unwrap_or_default();
    let state = match status.state() {
        pb::ActorState::Running => EnvironmentState::Running,
        pb::ActorState::Suspended => EnvironmentState::Suspended,
        pb::ActorState::Crashed => {
            return EnvironmentStatus {
                state: EnvironmentState::Failed,
                error: Some(crash_message(&status)),
            };
        }
        pb::ActorState::Resuming
        | pb::ActorState::Suspending
        | pb::ActorState::Reverting
        | pb::ActorState::Unspecified
        | pb::ActorState::Deleting => EnvironmentState::Provisioning,
    };
    EnvironmentStatus { state, error: None }
}

/// Turns ate's answer for an actor it does not have into `NotFound`.
fn found<T>(result: anyhow::Result<T>) -> Result<T, EnvironmentError> {
    result.map_err(|error| {
        if refused(&error, Code::NotFound) {
            EnvironmentError::NotFound
        } else {
            error.into()
        }
    })
}

/// The runner's agent environments on ate.
pub(crate) struct Ate {
    control: Control,
    config: AteConfig,
    router: Router,
    work_root: PathBuf,
    poll_interval: Duration,
    spiffe_id: String,
}

impl Ate {
    /// Builds the runtime. Fails when the trust bundle or the credential
    /// bundle cannot be read or used.
    pub(crate) fn new(config: AteConfig, work_root: PathBuf) -> anyhow::Result<Self> {
        let tls = client_tls(&config.ca_file, &config.client_credential_file)?;
        let spiffe_id = tls.spiffe_id;
        // One TLS configuration for both connections: to the control API and
        // to the router.
        let tls = Arc::new(tls.config);
        let client = Client::new(
            http_client(private_tls(tls.clone())),
            config.api_url.clone(),
        );
        let router = Router::new(
            http_client(private_tls(tls)),
            config.router_url.clone(),
            &config.atespace,
        );
        Ok(Self {
            control: Control {
                client,
                atespace: config.atespace.clone(),
            },
            config,
            router,
            work_root,
            poll_interval: POLL_INTERVAL,
            spiffe_id,
        })
    }

    /// The runner's identity at ate: the SPIFFE id of its pod certificate.
    pub(crate) fn spiffe_id(&self) -> &str {
        &self.spiffe_id
    }

    /// How long to wait between two checks for a resumed environment.
    #[cfg(test)]
    pub(super) fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    /// Compares the agent's owner with the runner's private owner record.
    async fn bind(&self, agent: &OwnedAgentWorkspace) -> Result<(), EnvironmentError> {
        let (root, agent) = (self.work_root.clone(), agent.clone());
        tokio::task::spawn_blocking(move || bind_owner(&root, &agent))
            .await
            .map_err(|_| anyhow!("checking the owner record of an agent environment failed"))?
            .map_err(EnvironmentError::Owner)
    }

    /// Creates the image's actor template once. One that exists must agree
    /// with the configuration, or ate's immutability would hide the change.
    async fn ensure_template(&self) -> anyhow::Result<()> {
        let wanted = actor_template(&self.config);
        let name = wanted
            .metadata
            .as_ref()
            .map(|metadata| metadata.name.clone())
            .unwrap_or_default();
        let existing = match self.control.template(&name).await? {
            Some(existing) => existing,
            None => self.control.create_template(wanted.clone()).await?,
        };
        match template_difference(&existing, &wanted) {
            None => Ok(()),
            Some(difference) => Err(anyhow!(
                "the actor template {name} on ate has another {difference}; ate templates are immutable, so restore the variable or use an atespace without that template"
            )),
        }
    }

    /// Resumes `name` when it is suspended, then waits until it runs: at most
    /// [`RUNNING_POLLS`] states, [`Self::poll_interval`] apart.
    async fn running(&self, name: &str) -> Result<pb::Actor, EnvironmentError> {
        let mut remaining = RUNNING_POLLS;
        loop {
            let actor = found(self.control.actor(name).await)?.ok_or(EnvironmentError::NotFound)?;
            let status = actor.status.clone().unwrap_or_default();
            match status.state() {
                pb::ActorState::Running => return Ok(actor),
                pb::ActorState::Crashed => {
                    return Err(EnvironmentError::Crashed(crash_message(&status)));
                }
                pb::ActorState::Deleting => {
                    return Err(anyhow!("the agent environment {name} is being deleted").into());
                }
                pb::ActorState::Suspended | pb::ActorState::Unspecified => {
                    self.control.resume(name).await?;
                }
                pb::ActorState::Resuming
                | pb::ActorState::Suspending
                | pb::ActorState::Reverting => {}
            }
            if remaining <= 1 {
                return Err(EnvironmentError::NotRunning(RUNNING_POLLS));
            }
            remaining -= 1;
            tokio::time::sleep(self.poll_interval).await;
        }
    }
}

#[async_trait]
impl EnvironmentRuntime for Ate {
    async fn ensure(
        &self,
        agent: &OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, EnvironmentError> {
        let name = actor_name(agent)?;
        self.bind(agent).await?;
        self.ensure_template().await?;
        if self.control.actor(&name).await?.is_none() {
            self.control
                .create_actor(&name, &self.config.template_name())
                .await?;
        }
        if self.control.egress_policy(&name).await?.is_none() {
            let policy = egress_policy(&self.config);
            self.control.create_egress_policy(&name, policy).await?;
        }
        let actor = self.running(&name).await?;
        Ok(environment_status(&actor))
    }

    async fn status(
        &self,
        agent: &OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, EnvironmentError> {
        let name = actor_name(agent)?;
        self.bind(agent).await?;
        Ok(match self.control.actor(&name).await? {
            Some(actor) => environment_status(&actor),
            None => absent(),
        })
    }

    async fn suspend(
        &self,
        agent: &OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, EnvironmentError> {
        let name = actor_name(agent)?;
        self.bind(agent).await?;
        let actor = found(self.control.suspend(&name).await)?;
        Ok(environment_status(&actor))
    }

    async fn delete(
        &self,
        agent: &OwnedAgentWorkspace,
    ) -> Result<EnvironmentStatus, EnvironmentError> {
        let name = actor_name(agent)?;
        self.bind(agent).await?;
        // Deleting an actor that is already gone is success: the caller
        // cannot tell, and a retry after the delete is idempotent.
        if self.control.actor(&name).await?.is_none() {
            return Ok(absent());
        }
        self.control.delete_egress_policy(&name).await?;
        self.control.delete_actor(&name).await?;
        Ok(absent())
    }

    async fn forward(
        &self,
        agent: &OwnedAgentWorkspace,
        request: ForwardedRequest,
    ) -> Result<ForwardedResponse, EnvironmentError> {
        let name = actor_name(agent)?;
        self.bind(agent).await?;
        self.running(&name).await?;
        self.router.forward(&name, request).await
    }
}
