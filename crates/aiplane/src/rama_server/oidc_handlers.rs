// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! `/auth/login`, `/auth/callback`, `/auth/logout` for the rama server.
//!
//! Re-implements the axum version (`aiplane_core::server::api::auth`) on top of
//! our hand-rolled session store + a new `pending_logins` DB table. The
//! tower-sessions key/value bag is replaced by a row keyed on the OIDC
//! `state` parameter — that value already round-trips through the IdP
//! and back to `/auth/callback`, so no cookie is needed to carry the
//! in-flight CSRF/PKCE/nonce trio.
//!
//! The OidcClient itself is unchanged; it has no axum coupling.

use std::sync::Arc;

use jiff::Timestamp;
use rama::http::service::web::extract::State;
use rama::http::{Request, Response, StatusCode, header};
use serde::Deserialize;
use serde_json::json;

use aiplane_core::rama_server::session::{clear_cookie, read_cookie, secure_cookies};
use aiplane_core::server::auth::pending::{self, BINDING_COOKIE, Purpose, clear_binding_cookie};
use aiplane_core::server::db::users;
use aiplane_runtime::rama_server::state::RamaState;
use session_core::i18n::{Lang, t};

#[derive(Deserialize)]
pub struct LoginParams {
    /// Where to send the user after login. Optional; defaults to `/`.
    pub return_to: Option<String>,
}

/// GET /auth/login — starts the OIDC dance.
pub async fn login(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let params: LoginParams = req
        .uri()
        .query()
        .and_then(|q| serde_urlencoded::from_str::<LoginParams>(&q.as_encoded_str()).ok())
        .unwrap_or(LoginParams { return_to: None });
    let headers = req.headers();
    // Unconfigured gateways never get here: `rama_server::first_run` redirects
    // `/auth/login` to the wizard before routing. `/auth/callback` below is the
    // one `/auth` route it deliberately lets through, because the wizard's own
    // test login lands there.
    let Some(oidc) = state.oidc() else {
        return failure(
            &state,
            headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            Failure::Failed,
            "OIDC is not configured on this gateway",
        );
    };

    let start = oidc.begin();
    let return_to = params
        .return_to
        .filter(|rt| aiplane_core::rama_server::session::is_safe_return_to(rt));

    if let Err(err) = pending::insert(&state.db, &start, return_to.as_deref(), Purpose::Login).await
    {
        tracing::warn!(error = %err, "persisting pending login");
        return failure(
            &state,
            headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            Failure::Failed,
            "could not persist pending login state",
        );
    }

    // Bind the flow to this browser (see `pending::BINDING_COOKIE`): the
    // callback must echo `state` back via this cookie or we reject it.
    pending::authorization_redirect(&start)
}

#[derive(Deserialize, Default)]
pub struct CallbackParams {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

/// GET /auth/callback — receives the IdP's redirect. Takes the whole
/// `Request` (not a `Query` extractor) so it can also read the
/// browser-binding cookie set by `/auth/login`.
pub async fn callback(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let params: CallbackParams = req
        .uri()
        .query()
        .and_then(|q| serde_urlencoded::from_str::<CallbackParams>(&q.as_encoded_str()).ok())
        .unwrap_or_default();
    let headers = req.headers();
    if let Some(err) = params.error {
        let desc = params.error_description.unwrap_or_default();
        return failure(
            &state,
            headers,
            StatusCode::BAD_REQUEST,
            Failure::Provider,
            &format!("OIDC provider returned an error: {err} ({desc})"),
        );
    }
    let Some(code) = params.code else {
        return failure(
            &state,
            headers,
            StatusCode::BAD_REQUEST,
            Failure::Missing,
            "OIDC callback missing `code`",
        );
    };
    let Some(state_param) = params.state else {
        return failure(
            &state,
            headers,
            StatusCode::BAD_REQUEST,
            Failure::Missing,
            "OIDC callback missing `state`",
        );
    };

    // Bind the callback to the browser that began login. `state` is
    // unguessable + single-use, but on its own it does not prove the
    // callback landed in the same browser — without this a phisher could
    // feed a victim their own `code`+`state` and silently log the victim
    // into the *attacker's* account (login CSRF / session fixation).
    if read_cookie(headers, BINDING_COOKIE).as_deref() != Some(state_param.as_str()) {
        return failure(
            &state,
            headers,
            StatusCode::BAD_REQUEST,
            Failure::Stale,
            "OIDC callback was not initiated by this browser — restart at /auth/login",
        );
    }

    // Pull the in-flight row. Missing → either expired, already consumed,
    // or never started — all "go back to /auth/login" from the user POV.
    type PendingRow = (String, String, Option<String>, String, String);
    let pending: Option<PendingRow> = match sqlx::query_as(
        "SELECT pkce_verifier, nonce, return_to, expires_at, purpose
             FROM pending_logins WHERE state = ?",
    )
    .bind(&state_param)
    .fetch_optional(&state.db)
    .await
    {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(error = %err, "pending login lookup");
            return failure(
                &state,
                headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                Failure::Failed,
                "session lookup failed",
            );
        }
    };
    let Some((verifier, nonce, return_to, expires_at_raw, purpose)) = pending else {
        return failure(
            &state,
            headers,
            StatusCode::BAD_REQUEST,
            Failure::Stale,
            "OIDC callback without an in-flight session — restart at /auth/login",
        );
    };
    if let Ok(expires_at) = expires_at_raw.parse::<Timestamp>()
        && expires_at < Timestamp::now()
    {
        let _ = sqlx::query("DELETE FROM pending_logins WHERE state = ?")
            .bind(&state_param)
            .execute(&state.db)
            .await;
        return failure(
            &state,
            headers,
            StatusCode::BAD_REQUEST,
            Failure::Stale,
            "OIDC pending login has expired — restart at /auth/login",
        );
    }

    // The row is single-use whether the exchange succeeds or not.
    let _ = sqlx::query("DELETE FROM pending_logins WHERE state = ?")
        .bind(&state_param)
        .execute(&state.db)
        .await;

    // Exhaustive on purpose, so a future third purpose cannot silently fall
    // into the branch that mints a session. An unparseable value is rejected
    // rather than guessed at.
    let Some(purpose) = Purpose::from_stored(&purpose) else {
        tracing::warn!(%purpose, "pending login row has an unrecognised purpose; rejecting");
        return failure(
            &state,
            headers,
            StatusCode::BAD_REQUEST,
            Failure::Stale,
            "This sign-in could not be completed — restart at /auth/login",
        );
    };
    match purpose {
        // A setup probe finishes in the wizard it was started from: it
        // verifies the code against the *draft* provider being tested (the
        // live one is typically absent on a fresh install), then hands the
        // claims back. Deliberately no user upsert and no session — nothing
        // has authorised anyone yet.
        //
        // There is one wizard now (the SPA), so the probe always lands back
        // in it. The pending row still carries a `return_to` and the handler
        // still redirects there; it simply has nothing to disambiguate.
        Purpose::Setup => {
            return crate::rama_server::setup_api::setup_probe_callback(
                &state,
                req.headers(),
                &code,
                &verifier,
                &nonce,
            )
            .await;
        }
        Purpose::Login => {}
    }

    let Some(oidc) = state.oidc() else {
        return failure(
            &state,
            headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            Failure::Failed,
            "OIDC is not configured on this gateway",
        );
    };
    let claims = match oidc.complete(&code, &verifier, &nonce).await {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(error = %err, "OIDC token exchange");
            return failure(
                &state,
                headers,
                StatusCode::BAD_GATEWAY,
                Failure::Failed,
                &format!("OIDC token exchange failed: {err}"),
            );
        }
    };

    let now = Timestamp::now();
    if let Err(err) = users::upsert(
        &state.db,
        &users::User {
            id: claims.subject.clone(),
            email: claims.email,
            name: claims.name,
            roles: claims.roles,
            created_at: now,
            updated_at: now,
            // Timezone is set later by the browser via
            // `POST /api/v0/me/timezone`. `upsert` doesn't touch it on
            // conflict, so an existing user's previously-saved value
            // survives a re-login.
            timezone: None,
            // Same for the picked TTS voice: chosen in the chat header, not by
            // the identity provider, and outside `upsert`'s column list.
            speech_voice: None,
        },
    )
    .await
    {
        tracing::warn!(error = %err, "user upsert");
        return failure(
            &state,
            headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            Failure::Failed,
            "could not persist user",
        );
    }
    // The login may have changed the roles a system token's cap is taken
    // from.
    state.grant_caps.invalidate();

    // Browser flow: mint a session, set the signed cookie, redirect.
    let session = match state.sessions.create(&claims.subject).await {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(error = %err, "minting session");
            return failure(
                &state,
                headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                Failure::Failed,
                "could not mint session",
            );
        }
    };
    let cookie = state
        .sessions
        .cookie(&session.id, secure_cookies(&state.public_url()));
    // Default landing is the chat surface — a freshly signed-in user
    // should drop straight into a conversation, not a dashboard. An
    // explicit, same-origin `return_to` still wins.
    let target = return_to
        .filter(|rt| aiplane_core::rama_server::session::is_safe_return_to(rt))
        .unwrap_or_else(|| "/chat".into());
    // Flow complete — clear the login-binding cookie.
    let clear_binding = clear_binding_cookie();
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, target)
        .header(header::SET_COOKIE, cookie)
        .header(header::SET_COOKIE, clear_binding)
        .body("".into())
        .unwrap()
}

/// POST /auth/logout — destroy the current session.
pub async fn logout(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let (parts, _body) = req.into_parts();
    if let Ok(Some(session)) = state.sessions.lookup_from_headers(&parts.headers).await {
        let _ = state.sessions.delete(&session.id).await;
    }
    // Tell the browser to clear the cookie regardless — handles the case
    // where the cookie is stale-but-valid-HMAC against a deleted row.
    let expire = clear_cookie(secure_cookies(&state.public_url()));
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, "/")
        .header(header::SET_COOKIE, expire)
        .body("".into())
        .unwrap()
}

/// Which sign-in failure a browser is told about, in its own language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// The callback was opened without a result: no `code` or `state`.
    Missing,
    /// The identity provider answered with an error.
    Provider,
    /// The flow belongs to another browser, expired, or was used.
    Stale,
    /// The gateway itself could not finish.
    Failed,
}

impl Failure {
    fn message_key(self) -> &'static str {
        match self {
            Self::Missing => "nav-sign-in-error-missing",
            Self::Provider => "nav-sign-in-error-provider",
            Self::Stale => "nav-sign-in-error-stale",
            Self::Failed => "nav-sign-in-error-failed",
        }
    }
}

/// A browser lands on these routes by navigation, mid-flow, with no app
/// loaded, so it gets a page it can read with a way to start again: the
/// wizard while no provider is live, the login otherwise. Any other client
/// keeps the JSON envelope, with the same status either way.
fn failure(
    state: &RamaState,
    headers: &header::HeaderMap,
    status: StatusCode,
    failure: Failure,
    detail: &str,
) -> Response {
    if !wants_html(headers) {
        return error_json(status, detail);
    }
    let lang = Lang::from_headers(headers);
    let restart = if state.oidc().is_some() {
        "/auth/login"
    } else {
        "/setup"
    };
    aiplane_api::pages::sign_in_error_page(
        lang,
        status,
        &t(lang, failure.message_key()),
        detail,
        restart,
    )
}

fn wants_html(headers: &header::HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| accept.contains("text/html"))
}

fn error_json(status: StatusCode, message: &str) -> Response {
    // Same OpenAI-ish JSON envelope as the proxy routes so monitoring
    // tooling parses both paths uniformly. /auth/* errors aren't really
    // OpenAI-shaped but consistency matters more than realism here.
    let body = json!({
        "error": {
            "message": message,
            "type": "auth_error",
            "code": "auth_error",
        }
    });
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.to_string().into())
        .unwrap()
}
