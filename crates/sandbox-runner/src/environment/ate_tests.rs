// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Tests of the ate runtime. ate's control API is stood up in-process over
//! TLS with the generated server stub: the real one needs a cluster.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use rama::Layer as _;
use rama::graceful::WeakScope;
use rama::http::grpc::{Code, Request, Response, Status};
use rama::http::server::HttpServer;
use rama::http::{Body, Request as HttpRequest, Response as HttpResponse};
use rama::service::service_fn;
use rama::tcp::server::TcpListener;
use rama::tls::rustls::server::{
    DynamicConfigProvider, RustlsServerConfigExt as _, TlsAcceptorLayer,
};
use rama::tls::server::TlsServerConfig;
use rcgen::{
    BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384, PKCS_ED25519, SanType, SignatureAlgorithm,
};
use rustls::client::ResolvesClientCert;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use shared::sandbox::{EnvironmentState, EnvironmentStatus, OwnedAgentWorkspace};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::ate::{
    self, Ate, RUNNING_POLLS, actor_template, egress_policy, environment_status,
    template_difference,
};
use super::{EnvironmentError, EnvironmentRuntime as _, ForwardedRequest};
use crate::config::Config;
use crate::workspace::WorkspaceError;

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const AGENT: &str = "12345678-1234-4234-8234-123456789abc";

fn agent(owner: &str) -> OwnedAgentWorkspace {
    OwnedAgentWorkspace {
        owner_user_id: owner.into(),
        agent_id: AGENT.into(),
    }
}

/// The parsed configuration of a runner whose ate-api is `api` and whose
/// router is `router`.
fn configuration(
    api: &str,
    router: &str,
    ca_file: &Path,
    credential_file: &Path,
) -> ate::AteConfig {
    let mut config = Config::for_test();
    config.ate_api_url = Some(api.to_owned());
    config.ate_ca_file = Some(ca_file.to_path_buf());
    config.ate_client_credential_file = Some(credential_file.to_path_buf());
    config.ate_router_url = Some(router.to_owned());
    config.ate_atespace = Some("aiplane".into());
    config.ate_environment_image = Some(format!("ghcr.io/croit/aiplane-sandbox@sha256:{DIGEST}"));
    config.ate_worker_selector = Some("ate.dev/pool=aiplane".into());
    config.ate_environment_cpu_millicores = Some("2000".into());
    config.ate_environment_memory_bytes = Some("4294967296".into());
    config
        .ate()
        .unwrap()
        .expect("the configuration is complete")
}

/// The SPIFFE id of the runner's pod certificate in these tests.
const RUNNER: &str = "spiffe://aiplane.example/ns/aiplane/sa/sandbox-runner";

/// A private directory with a throwaway certificate authority, a certificate
/// for `localhost` that it signed, and the files a runner is configured with:
/// the trust bundle, and a credential bundle at `credential` holding the pod
/// certificate `leaf` with its private key and chain.
struct Authority {
    directory: PathBuf,
    ca_file: PathBuf,
    credential: PathBuf,
    leaf: CertificateDer<'static>,
    issuer_pem: String,
    server: Vec<CertificateDer<'static>>,
    /// The server key, PKCS#8.
    key: Vec<u8>,
    issuer: CertificateParams,
    issuer_key: KeyPair,
}

impl Authority {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "aiplane-ate-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let directory = std::fs::canonicalize(directory).unwrap();

        let issuer_key = KeyPair::generate().unwrap();
        let mut issuer = CertificateParams::new(Vec::<String>::new()).unwrap();
        issuer.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let issuer_pem = issuer.self_signed(&issuer_key).unwrap().pem();
        let key = KeyPair::generate().unwrap();
        let mut server = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        server.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let server = server
            .signed_by(&key, &Issuer::new(issuer.clone(), &issuer_key))
            .unwrap();

        let mut authority = Self {
            ca_file: directory.join("trust-bundle.pem"),
            credential: directory.join("credential-bundle.pem"),
            leaf: CertificateDer::from(vec![]),
            issuer_pem,
            server: vec![server.der().clone()],
            key: key.serialize_der(),
            issuer,
            issuer_key,
            directory,
        };
        std::fs::write(&authority.ca_file, &authority.issuer_pem).unwrap();
        let (leaf, bundle) = authority.credential("a", RUNNER, &PKCS_ECDSA_P256_SHA256);
        std::fs::write(&authority.credential, bundle).unwrap();
        authority.leaf = leaf;
        authority
    }

    /// A pod certificate called `name` in the authority's common name, with
    /// `spiffe` as its URI subject alternative name, signed by the authority
    /// with a key of `algorithm`: its leaf, and the credential bundle holding
    /// it with the private key and the chain.
    fn credential(
        &self,
        name: &str,
        spiffe: &str,
        algorithm: &'static SignatureAlgorithm,
    ) -> (CertificateDer<'static>, String) {
        let key = KeyPair::generate_for(algorithm).unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        if !spiffe.is_empty() {
            params.subject_alt_names = vec![SanType::URI(spiffe.try_into().unwrap())];
        }
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        let leaf = params
            .signed_by(&key, &Issuer::new(self.issuer.clone(), &self.issuer_key))
            .unwrap();
        (
            leaf.der().clone(),
            format!(
                "{}\n{}\n{}",
                key.serialize_pem(),
                leaf.pem(),
                self.issuer_pem
            ),
        )
    }

    /// The runner's private work root, inside the authority's directory.
    fn work_root(&self) -> PathBuf {
        let root = self.directory.join("work");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::canonicalize(root).unwrap()
    }
}

impl Drop for Authority {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// Sets when `path` was last modified, so no test waits for the clock.
fn modified_at(path: &Path, when: SystemTime) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(when)
        .unwrap();
}

/// The leaf certificate each client of a test server presented, one per
/// handshake, in order.
#[derive(Debug, Default)]
struct Shown(Mutex<Vec<Vec<u8>>>);

impl Shown {
    fn leaves(&self) -> Vec<Vec<u8>> {
        self.0.lock().unwrap().clone()
    }
}

/// The client-certificate check of a test server: it notes the certificate a
/// client presented, then verifies it exactly as rustls does against the
/// roots the server trusts.
#[derive(Debug)]
struct RecordingVerifier {
    inner: Arc<dyn ClientCertVerifier>,
    shown: Arc<Shown>,
}

impl ClientCertVerifier for RecordingVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.shown
            .0
            .lock()
            .unwrap()
            .push(end_entity.as_ref().to_vec());
        self.inner
            .verify_client_cert(end_entity, intermediates, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }
}

/// Serves `$service` over TLS on a free loopback port with `$server`'s
/// certificate, and lets in only clients that present a certificate
/// `$trusted` signed. Awaits to the URL and to what its clients presented.
macro_rules! tls_server {
    ($server:expr, $trusted:expr, $service:expr $(,)?) => {{
        // Bound outside the coroutine: inside one expanded from a macro, a
        // field access would capture the whole authority by value.
        let (server, trusted, service) = ($server, $trusted, $service);
        async move {
            let scope = WeakScope::detached();
            let shown = Arc::new(Shown::default());
            let mut roots = rustls::RootCertStore::empty();
            let certificates: Vec<CertificateDer<'static>> =
                CertificateDer::pem_slice_iter(&std::fs::read(&trusted.ca_file).unwrap())
                    .collect::<Result<_, _>>()
                    .unwrap();
            roots.add_parsable_certificates(certificates);
            let verifier = RecordingVerifier {
                inner: WebPkiClientVerifier::builder_with_provider(
                    Arc::new(roots),
                    ate::provider(),
                )
                .build()
                .unwrap(),
                shown: shown.clone(),
            };
            // The hybrid group alone: a client gets through only by negotiating it.
            let mut hybrid_only = (*ate::provider()).clone();
            hybrid_only.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
            let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(hybrid_only))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_client_cert_verifier(Arc::new(verifier))
                .with_single_cert(
                    server.server.clone(),
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(server.key.clone())),
                )
                .unwrap();
            tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            let acceptor =
                TlsServerConfig::new().with_dynamic_config(Arc::new(FixedConfig(Arc::new(tls))));
            let http = HttpServer::auto(scope.clone()).service(service);
            let service = TlsAcceptorLayer::new(acceptor).into_layer(http);
            let listener = TcpListener::bind_address("127.0.0.1:0", scope)
                .await
                .unwrap();
            let url = format!(
                "https://localhost:{}",
                listener.local_addr().unwrap().port()
            );
            tokio::spawn(async move { listener.serve(service).await });
            (url, shown)
        }
    }};
}

/// Serves one finished rustls configuration. rama builds a static
/// configuration with the process-wide default provider before its modify
/// hook runs, and the runner installs none on purpose.
struct FixedConfig(Arc<rustls::ServerConfig>);

impl DynamicConfigProvider for FixedConfig {
    async fn get_config(
        &self,
        _client_hello: rustls::server::ClientHello<'_>,
        _server_name: Option<&rama::net::tls::ServerName>,
    ) -> Result<Arc<rustls::ServerConfig>, rama::error::BoxError> {
        Ok(self.0.clone())
    }
}

/// ate's control API as the runner uses it.
struct ControlApi {
    states: Mutex<BTreeMap<String, ate::pb::ActorState>>,
    templates: Mutex<Vec<ate::pb::ActorTemplate>>,
    policies: Mutex<BTreeSet<String>>,
    /// A resume that does not wake the actor, as when a worker cannot be found.
    stays_suspended: AtomicBool,
    gets: AtomicUsize,
    creates: AtomicUsize,
    resumes: AtomicUsize,
    deletes: AtomicUsize,
    policy_deletes: AtomicUsize,
}

impl ControlApi {
    fn new() -> Self {
        Self {
            states: Mutex::new(BTreeMap::new()),
            templates: Mutex::new(Vec::new()),
            policies: Mutex::new(BTreeSet::new()),
            stays_suspended: AtomicBool::new(false),
            gets: AtomicUsize::new(0),
            creates: AtomicUsize::new(0),
            resumes: AtomicUsize::new(0),
            deletes: AtomicUsize::new(0),
            policy_deletes: AtomicUsize::new(0),
        }
    }

    fn named<'a, T>(
        request: &'a Request<T>,
        reference: fn(&'a T) -> Option<&'a ate::pb::ObjectRef>,
    ) -> Result<&'a str, Status> {
        let name = reference(request.get_ref())
            .map(|reference| reference.name.as_str())
            .ok_or_else(|| Status::new(Code::InvalidArgument, "no resource named"))?;
        Ok(name)
    }

    fn actor(&self, name: &str) -> Result<ate::pb::Actor, Status> {
        let state = *self
            .states
            .lock()
            .unwrap()
            .get(name)
            .ok_or_else(|| Status::new(Code::NotFound, "no such actor"))?;
        Ok(ate::pb::Actor {
            metadata: Some(ate::pb::ResourceMetadata {
                atespace: "aiplane".into(),
                name: name.to_owned(),
                ..Default::default()
            }),
            actor_template: Some(ate::pb::ObjectRef {
                atespace: "aiplane".into(),
                name: format!("env-{}", &DIGEST[..16]),
            }),
            status: Some(ate::pb::ActorStatus {
                state: state as i32,
                ..Default::default()
            }),
            ..Default::default()
        })
    }
}

impl ate::pb::control_server::Control for ControlApi {
    async fn get_actor(
        &self,
        request: Request<ate::pb::GetActorRequest>,
    ) -> Result<Response<ate::pb::Actor>, Status> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        let name = Self::named(&request, |request| request.actor.as_ref())?;
        Ok(Response::new(self.actor(name)?))
    }

    async fn create_actor(
        &self,
        request: Request<ate::pb::CreateActorRequest>,
    ) -> Result<Response<ate::pb::Actor>, Status> {
        let name = request
            .get_ref()
            .actor
            .as_ref()
            .map(|actor| {
                actor
                    .metadata
                    .as_ref()
                    .map(|metadata| metadata.name.clone())
            })
            .unwrap_or_default()
            .ok_or_else(|| Status::new(Code::InvalidArgument, "no actor named"))?;
        let created = self
            .states
            .lock()
            .unwrap()
            .insert(name.clone(), ate::pb::ActorState::Suspended)
            .is_none();
        if !created {
            return Err(Status::new(Code::AlreadyExists, "actor exists"));
        }
        self.creates.fetch_add(1, Ordering::SeqCst);
        Ok(Response::new(self.actor(&name)?))
    }

    async fn resume_actor(
        &self,
        request: Request<ate::pb::ResumeActorRequest>,
    ) -> Result<Response<ate::pb::ResumeActorResponse>, Status> {
        let name = Self::named(&request, |request| request.actor.as_ref())?;
        let actor = self.actor(name)?;
        self.resumes.fetch_add(1, Ordering::SeqCst);
        if !self.stays_suspended.load(Ordering::SeqCst) {
            self.states
                .lock()
                .unwrap()
                .insert(name.to_owned(), ate::pb::ActorState::Running);
        }
        Ok(Response::new(ate::pb::ResumeActorResponse {
            actor: Some(actor),
            resumed: true,
        }))
    }

    async fn suspend_actor(
        &self,
        request: Request<ate::pb::SuspendActorRequest>,
    ) -> Result<Response<ate::pb::SuspendActorResponse>, Status> {
        let name = Self::named(&request, |request| request.actor.as_ref())?;
        self.states
            .lock()
            .unwrap()
            .insert(name.to_owned(), ate::pb::ActorState::Suspended);
        Ok(Response::new(ate::pb::SuspendActorResponse {
            actor: Some(self.actor(name)?),
        }))
    }

    async fn delete_actor(
        &self,
        request: Request<ate::pb::DeleteActorRequest>,
    ) -> Result<Response<ate::pb::Actor>, Status> {
        let name = Self::named(&request, |request| request.actor.as_ref())?;
        self.deletes.fetch_add(1, Ordering::SeqCst);
        self.actor(name)?;
        self.states.lock().unwrap().remove(name);
        Ok(Response::new(ate::pb::Actor {
            metadata: Some(ate::pb::ResourceMetadata {
                atespace: "aiplane".into(),
                name: name.to_owned(),
                ..Default::default()
            }),
            status: Some(ate::pb::ActorStatus {
                state: ate::pb::ActorState::Deleting as i32,
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn get_actor_egress_policy(
        &self,
        request: Request<ate::pb::GetActorEgressPolicyRequest>,
    ) -> Result<Response<ate::pb::EgressPolicy>, Status> {
        let name = Self::named(&request, |request| request.actor.as_ref())?;
        if !self.policies.lock().unwrap().contains(name) {
            return Err(Status::new(Code::NotFound, "no policy"));
        }
        Ok(Response::new(ate::pb::EgressPolicy {
            metadata: Some(ate::pb::ResourceMetadata {
                atespace: "aiplane".into(),
                name: "default".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn create_actor_egress_policy(
        &self,
        request: Request<ate::pb::CreateActorEgressPolicyRequest>,
    ) -> Result<Response<ate::pb::EgressPolicy>, Status> {
        let name = Self::named(&request, |request| request.actor.as_ref())?.to_owned();
        let policy = request.into_inner().egress_policy.unwrap_or_default();
        self.policies.lock().unwrap().insert(name.to_owned());
        Ok(Response::new(policy))
    }

    async fn delete_actor_egress_policy(
        &self,
        request: Request<ate::pb::DeleteActorEgressPolicyRequest>,
    ) -> Result<Response<ate::pb::EgressPolicy>, Status> {
        let name = Self::named(&request, |request| request.actor.as_ref())?;
        if self.policies.lock().unwrap().remove(name) {
            self.policy_deletes.fetch_add(1, Ordering::SeqCst);
        }
        Err(Status::new(Code::NotFound, "no policy"))
    }

    async fn get_actor_template(
        &self,
        request: Request<ate::pb::GetActorTemplateRequest>,
    ) -> Result<Response<ate::pb::ActorTemplate>, Status> {
        let name = Self::named(&request, |request| request.actor_template.as_ref())?;
        self.templates
            .lock()
            .unwrap()
            .iter()
            .find(|template| template.metadata.as_ref().is_some_and(|m| m.name == name))
            .cloned()
            .map(Response::new)
            .ok_or_else(|| Status::new(Code::NotFound, "no such template"))
    }

    async fn create_actor_template(
        &self,
        request: Request<ate::pb::CreateActorTemplateRequest>,
    ) -> Result<Response<ate::pb::ActorTemplate>, Status> {
        let template = request.into_inner().actor_template.unwrap_or_default();
        self.templates.lock().unwrap().push(template.clone());
        Ok(Response::new(template))
    }
}

fn running() -> EnvironmentStatus {
    EnvironmentStatus {
        state: EnvironmentState::Running,
        error: None,
    }
}

fn status(state: EnvironmentState) -> EnvironmentStatus {
    EnvironmentStatus { state, error: None }
}

fn actor_in(state: ate::pb::ActorState, crash: Option<&str>) -> ate::pb::Actor {
    ate::pb::Actor {
        status: Some(ate::pb::ActorStatus {
            state: state as i32,
            crash: crash.map(|message| ate::pb::ActorCrash {
                message: message.to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn forward(path: &'static str, body: &[u8]) -> ForwardedRequest {
    ForwardedRequest {
        path,
        body: body.to_vec(),
        timeout: Duration::from_secs(5),
    }
}

fn counts(control: &ControlApi) -> [usize; 5] {
    [
        control.gets.load(Ordering::SeqCst),
        control.creates.load(Ordering::SeqCst),
        control.resumes.load(Ordering::SeqCst),
        control.deletes.load(Ordering::SeqCst),
        control.policy_deletes.load(Ordering::SeqCst),
    ]
}

#[test]
fn a_template_is_derived_from_the_image_digest() {
    let authority = Authority::new();
    let config = configuration(
        "https://ate-api.invalid",
        "https://ate-router.invalid",
        &authority.ca_file,
        &authority.credential,
    );
    let template = actor_template(&config);

    let metadata = template.metadata.unwrap();
    assert_eq!(metadata.atespace, "aiplane");
    assert_eq!(metadata.name, "env-0123456789abcdef");
    assert_eq!(metadata.uid, "");
    assert_eq!(metadata.version, 0);
    assert_eq!(
        (
            metadata.create_time,
            metadata.update_time,
            metadata.delete_time
        ),
        (None, None, None)
    );
    assert_eq!(
        template.worker_selector.unwrap().match_labels,
        std::collections::HashMap::from([("ate.dev/pool".to_owned(), "aiplane".to_owned())])
    );

    assert_eq!(template.containers.len(), 1);
    let container = &template.containers[0];
    assert_eq!(container.name, "sandbox-agent");
    assert_eq!(
        container.image,
        format!("ghcr.io/croit/aiplane-sandbox@sha256:{DIGEST}")
    );
    assert_eq!(
        container.command,
        ["/usr/local/bin/sandbox-agent", "serve", "--port", "80"]
    );
    assert!(container.args.is_empty());
    assert!(container.env.is_empty());
    let probe = container.wakeup_probe.as_ref().unwrap();
    assert_eq!(
        probe.http_get,
        Some(ate::pb::HttpGetAction {
            path: "/healthz".into(),
            port: 80,
        })
    );
    assert_eq!(probe.timeout_seconds, 30);
    assert_eq!(
        container.volume_mounts,
        [ate::pb::VolumeMount {
            name: "workspace".into(),
            mount_path: "/workspace".into(),
        }]
    );
    assert_eq!(container.security_context, None);
    assert_eq!(container.resources, None);

    assert_eq!(
        template.volumes,
        [ate::pb::Volume {
            name: "workspace".into(),
            durable_dir: Some(ate::pb::DurableDirVolumeSource {}),
            external: None,
            system_info: None,
            image: None,
        }]
    );
    assert_eq!(
        template.snapshot_config,
        Some(ate::pb::SnapshotConfig {
            storage_location: String::new(),
            preferred_fidelity: ate::pb::SnapshotFidelity::Memory as i32,
            golden_snapshot_config: None,
        })
    );
    assert_eq!(
        template.resources,
        Some(ate::pb::ResourceRequirements {
            limits: Some(ate::pb::Resources {
                cpu_millicores: 2000,
                memory_bytes: 4_294_967_296,
            }),
        })
    );
    assert_eq!(template.golden_egress_policy, None);
    assert_eq!(template.status, None);
}

#[test]
fn an_egress_policy_allows_tls_passthrough_and_cleartext_http() {
    let authority = Authority::new();
    let config = configuration(
        "https://ate-api.invalid",
        "https://ate-router.invalid",
        &authority.ca_file,
        &authority.credential,
    );
    let policy = egress_policy(&config);

    let metadata = policy.metadata.unwrap();
    assert_eq!(metadata.atespace, "aiplane");
    assert_eq!(metadata.name, "default");
    assert_eq!(policy.rules.len(), 2);
    let [tls, http] = policy.rules.as_slice() else {
        unreachable!("two rules were just asserted")
    };
    assert_eq!(
        tls.tls_passthrough,
        Some(ate::pb::TlsPassthroughRule {
            hostnames: vec!["*".into()],
            ports: Some(ate::pb::Ports {
                all: None,
                numbers: vec![443],
            }),
        })
    );
    assert_eq!((tls.http.as_ref(), tls.https.as_ref()), (None, None));
    assert_eq!(
        http.http,
        Some(ate::pb::HttpRule {
            hostnames: vec!["*".into()],
            ports: Some(ate::pb::Ports {
                all: None,
                numbers: vec![80],
            }),
            effects: None,
        })
    );
    assert_eq!(
        (http.https.as_ref(), http.tls_passthrough.as_ref()),
        (None, None)
    );
}

#[test]
fn every_actor_state_maps_to_an_environment_state() {
    use ate::pb::ActorState;
    for (state, expected) in [
        (ActorState::Running, EnvironmentState::Running),
        (ActorState::Suspended, EnvironmentState::Suspended),
        (ActorState::Resuming, EnvironmentState::Provisioning),
        (ActorState::Suspending, EnvironmentState::Provisioning),
        (ActorState::Reverting, EnvironmentState::Provisioning),
        (ActorState::Unspecified, EnvironmentState::Provisioning),
        (ActorState::Deleting, EnvironmentState::Provisioning),
    ] {
        assert_eq!(
            environment_status(&actor_in(state, None)),
            status(expected),
            "{state:?}"
        );
    }
    assert_eq!(
        environment_status(&actor_in(ActorState::Crashed, Some("probe timed out"))),
        EnvironmentStatus {
            state: EnvironmentState::Failed,
            error: Some("probe timed out".into()),
        }
    );
    assert_eq!(
        environment_status(&actor_in(ActorState::Crashed, None))
            .error
            .as_deref(),
        Some("ate gave no reason")
    );
    // A status that was never set, or one with a state number this runner does not know, is not reported as failed.
    assert_eq!(
        environment_status(&ate::pb::Actor::default()),
        status(EnvironmentState::Provisioning)
    );
    let mut unknown = actor_in(ActorState::Running, None);
    unknown.status.as_mut().unwrap().state = 99;
    assert_eq!(
        environment_status(&unknown),
        status(EnvironmentState::Provisioning)
    );
}

#[test]
fn a_template_that_drifted_from_the_configuration_names_what_changed() {
    let authority = Authority::new();
    let config = configuration(
        "https://ate-api.invalid",
        "https://ate-router.invalid",
        &authority.ca_file,
        &authority.credential,
    );
    let wanted = actor_template(&config);
    assert_eq!(template_difference(&wanted, &wanted), None);

    let mut other = wanted.clone();
    other.containers[0].image.push('x');
    assert_eq!(
        template_difference(&other, &wanted),
        Some("image (ATE_ENVIRONMENT_IMAGE)")
    );

    let mut other = wanted.clone();
    other.worker_selector = None;
    assert_eq!(
        template_difference(&other, &wanted),
        Some("worker selector (ATE_WORKER_SELECTOR)")
    );

    let mut other = wanted.clone();
    other
        .resources
        .as_mut()
        .unwrap()
        .limits
        .as_mut()
        .unwrap()
        .cpu_millicores = 500;
    assert_eq!(
        template_difference(&other, &wanted),
        Some("resources (ATE_ENVIRONMENT_CPU_MILLICORES, ATE_ENVIRONMENT_MEMORY_BYTES)")
    );

    let mut other = wanted.clone();
    other.containers.clear();
    assert_eq!(
        template_difference(&other, &wanted),
        Some("image (ATE_ENVIRONMENT_IMAGE)")
    );
}

/// A runner against an ate-api that only its pod certificate gets into.
async fn runtime(authority: &Authority, control: Arc<ControlApi>) -> (Ate, Arc<Shown>) {
    let (api, shown) = tls_server!(
        authority,
        authority,
        ate::pb::control_server::ControlServer::from_arc(control),
    )
    .await;
    let runtime = Ate::new(
        configuration(
            &api,
            "http://127.0.0.1:9",
            &authority.ca_file,
            &authority.credential,
        ),
        authority.work_root(),
    )
    .unwrap();
    (runtime, shown)
}

#[tokio::test]
async fn a_foreign_owner_is_refused_before_ate_is_asked() {
    let authority = Authority::new();
    let control = Arc::new(ControlApi::new());
    let (runtime, _) = runtime(&authority, control.clone()).await;
    runtime.ensure(&agent("owner")).await.unwrap();
    let before = counts(&control);

    let manifest = authority
        .directory
        .join("work/agents")
        .join(AGENT)
        .join("owner.json");
    let original = std::fs::read(&manifest).unwrap();
    for operation in [
        shared::sandbox::EnvironmentOperation::Ensure,
        shared::sandbox::EnvironmentOperation::Status,
        shared::sandbox::EnvironmentOperation::Suspend,
        shared::sandbox::EnvironmentOperation::Delete,
    ] {
        let error = runtime
            .operate(&agent("foreign"), operation)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                EnvironmentError::Owner(WorkspaceError::OwnerMismatch)
            ),
            "{operation:?}: {error}"
        );
    }
    assert!(matches!(
        runtime
            .forward(&agent("foreign"), forward("/run", b"{}"))
            .await
            .unwrap_err(),
        EnvironmentError::Owner(WorkspaceError::OwnerMismatch)
    ));
    assert_eq!(std::fs::read(&manifest).unwrap(), original);
    assert_eq!(counts(&control), before);
    // The owner the record names is still served.
    assert_eq!(runtime.status(&agent("owner")).await.unwrap(), running());
}

#[test]
fn the_client_tls_offers_the_post_quantum_key_exchange_first() {
    let authority = Authority::new();
    let tls = ate::client_tls(&authority.ca_file, &authority.credential).unwrap();
    assert_eq!(
        tls.config.crypto_provider().kx_groups[0].name(),
        rustls::NamedGroup::X25519MLKEM768
    );
    assert_eq!(
        tls.config.alpn_protocols,
        [b"h2".to_vec(), b"http/1.1".to_vec()]
    );
}

#[test]
fn the_runner_identity_is_the_spiffe_id_of_its_pod_certificate() {
    let authority = Authority::new();
    let tls = ate::client_tls(&authority.ca_file, &authority.credential).unwrap();
    assert_eq!(tls.spiffe_id, RUNNER);
}

#[tokio::test]
async fn the_control_api_is_called_over_mutual_tls_with_the_pod_certificate() {
    let authority = Authority::new();
    let stranger = Authority::new();
    let control = Arc::new(ControlApi::new());
    let (api, shown) = tls_server!(
        &authority,
        &authority,
        ate::pb::control_server::ControlServer::from_arc(control.clone()),
    )
    .await;
    let work_root = authority.work_root();
    let runtime = Ate::new(
        configuration(
            &api,
            "http://127.0.0.1:9",
            &authority.ca_file,
            &authority.credential,
        ),
        work_root.clone(),
    )
    .unwrap();

    // An absent actor: one GetActor answered NotFound, on a connection that
    // presented the pod certificate.
    assert_eq!(
        runtime.status(&agent("owner")).await.unwrap(),
        super::absent()
    );
    assert_eq!(shown.leaves(), [authority.leaf.as_ref()]);
    assert_eq!(runtime.spiffe_id(), RUNNER);

    // An authority that did not sign the API's certificate is refused before
    // the runner presents anything.
    let refused = Ate::new(
        configuration(
            &api,
            "http://127.0.0.1:9",
            &stranger.ca_file,
            &authority.credential,
        ),
        work_root.clone(),
    )
    .unwrap();
    let error = refused.status(&agent("owner")).await.unwrap_err();
    assert!(matches!(error, EnvironmentError::Backend(_)), "{error}");
    assert_eq!(shown.leaves().len(), 1);

    // A pod certificate the API does not trust gets that connection refused,
    // and nothing reaches the API.
    let (untrusting, its_shown) = tls_server!(
        &authority,
        &stranger,
        ate::pb::control_server::ControlServer::from_arc(control.clone()),
    )
    .await;
    let refused = Ate::new(
        configuration(
            &untrusting,
            "http://127.0.0.1:9",
            &authority.ca_file,
            &authority.credential,
        ),
        work_root.clone(),
    )
    .unwrap();
    let error = refused.status(&agent("owner")).await.unwrap_err();
    assert!(matches!(error, EnvironmentError::Backend(_)), "{error}");
    assert_eq!(its_shown.leaves(), [authority.leaf.as_ref()]);
    assert_eq!(counts(&control)[0], 1);

    // A trust bundle that is not there, or that holds no certificate, is
    // named when the runtime is built.
    for (name, content) in [
        ("missing-ca.pem", None),
        ("empty-ca.pem", Some(b"not a certificate")),
    ] {
        let bundle = authority.directory.join(name);
        if let Some(content) = content {
            std::fs::write(&bundle, content).unwrap();
        }
        let error = format!(
            "{:?}",
            Ate::new(
                configuration(&api, "http://127.0.0.1:9", &bundle, &authority.credential),
                work_root.clone(),
            )
            .err()
            .expect("a runner without a usable trust bundle does not start")
        );
        assert!(error.contains("ATE_CA_FILE"), "{error}");
    }
}

#[tokio::test]
async fn a_rotated_credential_bundle_is_presented_by_the_next_connection() {
    let authority = Authority::new();
    let control = Arc::new(ControlApi::new());
    let (runtime, shown) = runtime(&authority, control.clone()).await;
    runtime.status(&agent("owner")).await.unwrap();
    assert_eq!(shown.leaves(), [authority.leaf.as_ref()]);

    // The kubelet's rotation: a new certificate replaces the bundle. Its
    // modification time is set on purpose: a file system may stamp both
    // writes with the same time.
    let (rotated, bundle) = authority.credential("rotated", RUNNER, &PKCS_ECDSA_P256_SHA256);
    std::fs::write(&authority.credential, bundle).unwrap();
    modified_at(
        &authority.credential,
        SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000),
    );

    // The next connection is a new one, and it presents the new certificate.
    runtime.status(&agent("owner")).await.unwrap();
    assert_eq!(shown.leaves(), [authority.leaf.as_ref(), rotated.as_ref()]);
    // The identity is the same pod's.
    assert_eq!(runtime.spiffe_id(), RUNNER);
}

#[test]
fn the_credential_is_read_again_when_its_modification_time_or_its_length_changes() {
    let authority = Authority::new();
    let resolver = ate::credential_resolver(&authority.credential).unwrap();
    let presented = |resolver: &ate::RotatingCredential| {
        resolver.resolve(&[], &[]).unwrap().cert[0]
            .as_ref()
            .to_vec()
    };
    assert_eq!(presented(&resolver), authority.leaf.as_ref());

    let (leaf_b, bundle_b) = authority.credential("b", RUNNER, &PKCS_ECDSA_P256_SHA256);
    let first = std::fs::read_to_string(&authority.credential).unwrap();
    // Both bundles padded to one length, so that only their contents differ.
    let length = first.len().max(bundle_b.len());
    let padded = |bundle: &str| format!("{bundle:\n<length$}");
    let same_time = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
    std::fs::write(&authority.credential, padded(&first)).unwrap();
    modified_at(&authority.credential, same_time);
    assert_eq!(presented(&resolver), authority.leaf.as_ref());

    // The same time and the same length: the change is not noticed yet.
    std::fs::write(&authority.credential, padded(&bundle_b)).unwrap();
    modified_at(&authority.credential, same_time);
    assert_eq!(presented(&resolver), authority.leaf.as_ref());

    // A new modification time is enough.
    let later = same_time + Duration::from_secs(60);
    modified_at(&authority.credential, later);
    assert_eq!(presented(&resolver), leaf_b.as_ref());

    // A new length is enough too, at an unchanged time.
    let (third, bundle) = authority.credential("c", RUNNER, &PKCS_ECDSA_P256_SHA256);
    std::fs::write(&authority.credential, format!("{bundle}\n\n\n")).unwrap();
    modified_at(&authority.credential, later);
    assert_eq!(presented(&resolver), third.as_ref());

    // A bundle that cannot be read leaves the last good one in use.
    std::fs::write(&authority.credential, "not a credential").unwrap();
    modified_at(&authority.credential, later + Duration::from_secs(60));
    assert_eq!(presented(&resolver), third.as_ref());
}

#[test]
fn a_credential_bundle_without_a_private_key_is_a_startup_error_naming_the_variable() {
    let authority = Authority::new();
    let bundle = std::fs::read_to_string(&authority.credential).unwrap();
    let chain_at = |bundle: &str| bundle.find("-----BEGIN CERTIFICATE").unwrap();
    let chain = &bundle[chain_at(&bundle)..];
    let key_only = &bundle[..chain_at(&bundle)];
    let other = authority.credential("b", RUNNER, &PKCS_ECDSA_P256_SHA256).1;
    for (name, content) in [
        ("without a private key", chain.to_owned()),
        ("without a certificate", key_only.to_owned()),
        ("empty", String::new()),
        (
            "a certificate of another key",
            format!("{}\n{chain}", &other[..chain_at(&other)]),
        ),
    ] {
        std::fs::write(&authority.credential, &content).unwrap();
        let error = ate::client_tls(&authority.ca_file, &authority.credential)
            .err()
            .unwrap_or_else(|| panic!("a bundle {name} must not start the runner"))
            .to_string();
        assert!(
            error.contains("ATE_CLIENT_CREDENTIAL_FILE"),
            "{name}: {error}"
        );
        assert!(!error.contains("PRIVATE KEY-----"), "{name}: {error}");
    }
    // The bundle that was there first still starts the runner.
    std::fs::write(&authority.credential, &bundle).unwrap();
    assert_eq!(
        ate::client_tls(&authority.ca_file, &authority.credential)
            .unwrap()
            .spiffe_id,
        RUNNER
    );
}

#[test]
fn a_credential_bundle_whose_key_is_not_ecdsa_p256_is_a_startup_error_naming_the_variable() {
    let authority = Authority::new();
    for algorithm in [&PKCS_ECDSA_P384_SHA384, &PKCS_ED25519] {
        let (_, bundle) = authority.credential("other-key", RUNNER, algorithm);
        std::fs::write(&authority.credential, &bundle).unwrap();
        let error = ate::client_tls(&authority.ca_file, &authority.credential)
            .err()
            .unwrap_or_else(|| panic!("a {algorithm:?} key must not start the runner"))
            .to_string();
        assert!(error.contains("ATE_CLIENT_CREDENTIAL_FILE"), "{error}");
        assert!(error.contains("ECDSA P-256"), "{error}");
    }
}

#[test]
fn a_pod_certificate_without_a_spiffe_id_is_a_startup_error_naming_the_variable() {
    let authority = Authority::new();
    let (_, bundle) = authority.credential("no-identity", "", &PKCS_ECDSA_P256_SHA256);
    std::fs::write(&authority.credential, bundle).unwrap();
    let error = ate::client_tls(&authority.ca_file, &authority.credential)
        .err()
        .expect("a certificate without a SPIFFE id must not start the runner")
        .to_string();
    assert!(error.contains("ATE_CLIENT_CREDENTIAL_FILE"), "{error}");
    assert!(error.to_lowercase().contains("spiffe"), "{error}");
}

#[tokio::test]
async fn the_forwarding_to_the_router_presents_the_pod_certificate_too() {
    use std::convert::Infallible;

    let authority = Authority::new();
    let control = Arc::new(ControlApi::new());
    let (api, _) = tls_server!(
        &authority,
        &authority,
        ate::pb::control_server::ControlServer::from_arc(control),
    )
    .await;
    let (router, shown) = tls_server!(
        &authority,
        &authority,
        service_fn(async |_request: HttpRequest| {
            Ok::<_, Infallible>(HttpResponse::new(Body::from(r#"{"exit_code":0}"#)))
        }),
    )
    .await;
    let runtime = Ate::new(
        configuration(&api, &router, &authority.ca_file, &authority.credential),
        authority.work_root(),
    )
    .unwrap();
    runtime.ensure(&agent("owner")).await.unwrap();

    let response = runtime
        .forward(&agent("owner"), forward("/run", b"{}"))
        .await
        .unwrap();

    assert_eq!(response.body, br#"{"exit_code":0}"#);
    assert_eq!(shown.leaves(), [authority.leaf.as_ref()]);
}

#[tokio::test]
async fn ensure_creates_an_environment_once_and_a_forward_resumes_it() {
    let authority = Authority::new();
    let control = Arc::new(ControlApi::new());
    let (api, _) = tls_server!(
        &authority,
        &authority,
        ate::pb::control_server::ControlServer::from_arc(control.clone()),
    )
    .await;
    let router = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/run"))
        .and(header("ate-target-actor", format!("aiplane/env-{AGENT}")))
        .and(wiremock::matchers::body_bytes(b"{}".to_vec()))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"exit_code":0}"#))
        .expect(1)
        .mount(&router)
        .await;
    let runtime = Ate::new(
        configuration(
            &api,
            &router.uri(),
            &authority.ca_file,
            &authority.credential,
        ),
        authority.work_root(),
    )
    .unwrap();
    let actor = format!("env-{AGENT}");

    assert_eq!(
        runtime.status(&agent("owner")).await.unwrap(),
        super::absent()
    );
    assert_eq!(runtime.ensure(&agent("owner")).await.unwrap(), running());
    let template = format!("env-{}", &DIGEST[..16]);
    assert_eq!(
        control
            .templates
            .lock()
            .unwrap()
            .iter()
            .map(|template| template.metadata.as_ref().unwrap().name.clone())
            .collect::<Vec<_>>(),
        [template]
    );
    assert_eq!(counts(&control), [4, 1, 1, 0, 0]);
    assert!(control.policies.lock().unwrap().contains(&actor));

    // Again: what exists is kept.
    runtime.ensure(&agent("owner")).await.unwrap();
    assert_eq!(counts(&control), [6, 1, 1, 0, 0]);
    assert_eq!(control.templates.lock().unwrap().len(), 1);

    assert_eq!(
        runtime.suspend(&agent("owner")).await.unwrap(),
        status(EnvironmentState::Suspended)
    );
    assert_eq!(
        runtime.status(&agent("owner")).await.unwrap(),
        status(EnvironmentState::Suspended)
    );

    // A run resumes the environment and reaches its agent program.
    let response = runtime
        .forward(&agent("owner"), forward("/run", b"{}"))
        .await
        .unwrap();
    assert_eq!(response.body, br#"{"exit_code":0}"#);
    assert_eq!(runtime.status(&agent("owner")).await.unwrap(), running());
    router.verify().await;

    // Delete removes the policy and the actor; a second delete finds the
    // actor gone and makes no further control calls.
    assert_eq!(
        runtime.delete(&agent("owner")).await.unwrap(),
        super::absent()
    );
    assert!(control.states.lock().unwrap().is_empty());
    assert!(control.policies.lock().unwrap().is_empty());
    let after = counts(&control);
    assert_eq!((after[2], after[3], after[4]), (2, 1, 1));
    let before = counts(&control);
    assert_eq!(
        runtime.delete(&agent("owner")).await.unwrap(),
        super::absent()
    );
    let after = counts(&control);
    // The actor is already gone, so the second delete only looks it up.
    assert_eq!(after[0], before[0] + 1);
    assert_eq!(after[1], before[1]);
    assert_eq!(after[2], before[2]);
    assert_eq!(after[3], before[3]);
    assert_eq!(after[4], before[4]);
    assert_eq!(
        runtime.status(&agent("owner")).await.unwrap(),
        super::absent()
    );
    assert!(matches!(
        runtime
            .forward(&agent("owner"), forward("/run", b"{}"))
            .await
            .unwrap_err(),
        EnvironmentError::NotFound
    ));
}

#[tokio::test]
async fn an_environment_that_does_not_wake_is_given_up_after_a_bounded_number_of_checks() {
    let authority = Authority::new();
    let control = Arc::new(ControlApi::new());
    control.stays_suspended.store(true, Ordering::SeqCst);
    let (runtime, _) = runtime(&authority, control.clone()).await;
    let runtime = runtime.with_poll_interval(Duration::ZERO);

    let error = runtime.ensure(&agent("owner")).await.unwrap_err();

    assert!(
        matches!(error, EnvironmentError::NotRunning(n) if n == RUNNING_POLLS),
        "{error}"
    );
    let after = counts(&control);
    assert_eq!((after[0], after[2]), (RUNNING_POLLS + 1, RUNNING_POLLS));
}
