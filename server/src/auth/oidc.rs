//! OpenID Connect — Phase 1C.
//!
//! Provider registry + auth flow helpers. Supports Google and a single
//! generic IdP (Authelia, Authentik, Keycloak…) configured via env vars.

use crate::config::OidcProviderConfig;
use crate::error::{AppError, AppResult};
use anyhow::{Context, anyhow};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, CsrfToken, EmptyAdditionalClaims, IssuerUrl, Nonce,
    PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope, TokenResponse,
    core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use url::Url;

/// One configured OIDC provider, ready to be driven.
pub struct OidcProvider {
    pub id: String,
    pub display_name: String,
    pub client: CoreClient<
        openidconnect::EndpointSet,
        openidconnect::EndpointNotSet,
        openidconnect::EndpointNotSet,
        openidconnect::EndpointNotSet,
        openidconnect::EndpointMaybeSet,
        openidconnect::EndpointMaybeSet,
    >,
    pub scopes: Vec<String>,
}

/// Upper bound on one discovery attempt (metadata document + JWKS). A request
/// may be waiting on it, so it is much shorter than the HTTP client's timeout.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// After a failed attempt, answer "unavailable" for this long without
/// contacting the IdP again: `/auth/providers` is public, and a page load must
/// not cost a full timeout each time while the IdP is down.
const RETRY_COOLDOWN: Duration = Duration::from_secs(10);

/// Every configured provider, in configuration order.
///
/// Discovery needs the IdP to answer, and after a host reboot this server often
/// starts before it does. So a failed discovery is never final: it is retried
/// when someone needs the provider (the login page listing the buttons, a login,
/// a callback). Once discovered, a provider is kept and never re-checked.
#[derive(Clone)]
pub struct OidcRegistry {
    inner: Arc<Inner>,
}

struct Inner {
    slots: Vec<Slot>,
    redirect_base: String,
    http_client: reqwest::Client,
    retry_cooldown: Duration,
}

struct Slot {
    cfg: OidcProviderConfig,
    /// Set by the first successful discovery.
    ready: OnceLock<Arc<OidcProvider>>,
    /// When the last attempt failed. The lock is held during an attempt, so
    /// concurrent requests share one discovery instead of each starting theirs.
    last_failure: Mutex<Option<Instant>>,
}

impl OidcRegistry {
    /// Register the configured providers. Does no I/O: see [`Self::list`].
    pub fn new(
        configs: &[OidcProviderConfig],
        redirect_base: &str,
        http_client: &reqwest::Client,
    ) -> Self {
        Self::with_retry_cooldown(configs, redirect_base, http_client, RETRY_COOLDOWN)
    }

    fn with_retry_cooldown(
        configs: &[OidcProviderConfig],
        redirect_base: &str,
        http_client: &reqwest::Client,
        retry_cooldown: Duration,
    ) -> Self {
        let slots = configs
            .iter()
            .map(|cfg| Slot {
                cfg: cfg.clone(),
                ready: OnceLock::new(),
                last_failure: Mutex::new(None),
            })
            .collect();

        Self {
            inner: Arc::new(Inner {
                slots,
                redirect_base: redirect_base.to_string(),
                http_client: http_client.clone(),
                retry_cooldown,
            }),
        }
    }

    /// The provider if it is usable, discovering it first when it isn't yet.
    async fn ensure_ready(&self, slot: &Slot) -> Option<Arc<OidcProvider>> {
        if let Some(provider) = slot.ready.get() {
            return Some(provider.clone());
        }

        let mut last_failure = slot.last_failure.lock().await;
        // Another request may have settled it while we waited for the lock.
        if let Some(provider) = slot.ready.get() {
            return Some(provider.clone());
        }
        if last_failure.is_some_and(|at| at.elapsed() < self.inner.retry_cooldown) {
            return None;
        }

        let cfg = &slot.cfg;
        let attempt = Self::discover(cfg, &self.inner.redirect_base, &self.inner.http_client);
        let result = tokio::time::timeout(DISCOVERY_TIMEOUT, attempt)
            .await
            .unwrap_or_else(|_| Err(anyhow!("no answer within {DISCOVERY_TIMEOUT:?}")));

        match result {
            Ok(provider) => {
                tracing::info!(id = %cfg.id, issuer = %cfg.issuer_url, "OIDC provider registered");
                Some(slot.ready.get_or_init(|| Arc::new(provider)).clone())
            }
            Err(e) => {
                tracing::error!(
                    id = %cfg.id,
                    issuer = %cfg.issuer_url,
                    error = format!("{e:#}"),
                    "OIDC provider discovery failed — will retry when it is next needed"
                );
                *last_failure = Some(Instant::now());
                None
            }
        }
    }

    async fn discover(
        cfg: &OidcProviderConfig,
        redirect_base: &str,
        http_client: &reqwest::Client,
    ) -> anyhow::Result<OidcProvider> {
        let issuer = IssuerUrl::new(cfg.issuer_url.clone())
            .with_context(|| format!("invalid issuer URL: {}", cfg.issuer_url))?;

        let http = crate::http_tls::OidcHttpClient(http_client.clone());
        let metadata = CoreProviderMetadata::discover_async(issuer, &http)
            .await
            .with_context(|| format!("OIDC discovery failed for {}", cfg.id))?;

        let redirect_url = format!(
            "{}/api/auth/callback/{}",
            redirect_base.trim_end_matches('/'),
            cfg.id
        );

        let client = CoreClient::from_provider_metadata(
            metadata,
            ClientId::new(cfg.client_id.clone()),
            Some(ClientSecret::new(cfg.client_secret.clone())),
        )
        .set_redirect_uri(
            RedirectUrl::new(redirect_url.clone())
                .with_context(|| format!("invalid redirect URL: {redirect_url}"))?,
        );

        Ok(OidcProvider {
            id: cfg.id.clone(),
            display_name: cfg.display_name.clone(),
            client,
            scopes: cfg.scopes.clone(),
        })
    }

    /// The provider to run a login with. An unknown id is a 404; a configured
    /// provider whose IdP can't be reached right now is a 503.
    pub async fn get(&self, id: &str) -> AppResult<Arc<OidcProvider>> {
        let slot = self
            .inner
            .slots
            .iter()
            .find(|slot| slot.cfg.id == id)
            .ok_or(AppError::NotFound)?;

        self.ensure_ready(slot)
            .await
            .ok_or(AppError::ServiceUnavailable(
                "the identity provider is unreachable, try again in a moment",
            ))
    }

    /// `(id, display name)` of the providers a user can sign in with right now.
    pub async fn list(&self) -> Vec<(String, String)> {
        let attempts = self.inner.slots.iter().map(|slot| self.ensure_ready(slot));
        futures::future::join_all(attempts)
            .await
            .into_iter()
            .flatten()
            .map(|p| (p.id.clone(), p.display_name.clone()))
            .collect()
    }
}

/// State stored in the session between the redirect to the IdP and the callback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcPending {
    pub provider_id: String,
    pub csrf_state: String,
    pub nonce: String,
    pub pkce_verifier: String,
    pub return_to: String,
}

pub const SESSION_KEY_OIDC: &str = "oauth_pending";

/// Build the IdP authorization URL + a session-storage value to verify on callback.
pub fn build_auth_request(provider: &OidcProvider, return_to: &str) -> (Url, OidcPending) {
    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

    let mut req = provider.client.authorize_url(
        CoreAuthenticationFlow::AuthorizationCode,
        CsrfToken::new_random,
        Nonce::new_random,
    );

    for scope in &provider.scopes {
        req = req.add_scope(Scope::new(scope.clone()));
    }

    let (url, csrf, nonce) = req.set_pkce_challenge(pkce_challenge).url();

    let pending = OidcPending {
        provider_id: provider.id.clone(),
        csrf_state: csrf.secret().clone(),
        nonce: nonce.secret().clone(),
        pkce_verifier: pkce_verifier.secret().clone(),
        return_to: return_to.to_string(),
    };

    (url, pending)
}

/// Exchange the authorization code for tokens and validate the id_token.
/// Returns the verified subject + email/name/picture claims.
pub async fn complete_login(
    provider: &OidcProvider,
    http_client: &reqwest::Client,
    code: &str,
    pending: &OidcPending,
) -> AppResult<OidcClaims> {
    let pkce_verifier = PkceCodeVerifier::new(pending.pkce_verifier.clone());

    let token_response = provider
        .client
        .exchange_code(AuthorizationCode::new(code.to_string()))
        .map_err(|e| AppError::Internal(anyhow!("OIDC token request build failed: {e}")))?
        .set_pkce_verifier(pkce_verifier)
        .request_async(&crate::http_tls::OidcHttpClient(http_client.clone()))
        .await
        .map_err(|e| AppError::Internal(anyhow!("OIDC token exchange failed: {e}")))?;

    let id_token = token_response
        .id_token()
        .ok_or_else(|| AppError::Internal(anyhow!("OIDC response missing id_token")))?;

    let id_token_verifier = provider.client.id_token_verifier();
    let nonce = Nonce::new(pending.nonce.clone());
    let claims = id_token
        .claims(&id_token_verifier, &nonce)
        .map_err(|e| AppError::Internal(anyhow!("OIDC id_token verification failed: {e}")))?;

    let subject = claims.subject().to_string();
    let email = claims.email().map(|e| e.as_str().to_string());
    let name = claims
        .name()
        .and_then(|n| n.get(None).or_else(|| n.iter().next().map(|(_, v)| v)))
        .map(|n| n.as_str().to_string());
    let picture = claims
        .picture()
        .and_then(|p| p.get(None).or_else(|| p.iter().next().map(|(_, v)| v)))
        .map(|p| p.as_str().to_string());
    let preferred_username = claims.preferred_username().map(|u| u.to_string());

    Ok(OidcClaims {
        subject,
        email,
        name,
        picture,
        preferred_username,
    })
}

#[derive(Debug, Clone)]
pub struct OidcClaims {
    pub subject: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub picture: Option<String>,
    pub preferred_username: Option<String>,
}

/// Hint for `_additional_claims` if we ever need them.
#[allow(dead_code)]
type _Claims = EmptyAdditionalClaims;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::get};
    use serde_json::json;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    fn registry(addr: SocketAddr, retry_cooldown: Duration) -> OidcRegistry {
        // Same process-wide provider as `main`; another test may have set it.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let cfg = OidcProviderConfig {
            id: "generic".into(),
            display_name: "SSO".into(),
            issuer_url: format!("http://{addr}"),
            client_id: "client".into(),
            client_secret: uuid::Uuid::now_v7().to_string(),
            scopes: vec!["openid".into()],
        };
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        OidcRegistry::with_retry_cooldown(&[cfg], "http://localhost:5173", &http, retry_cooldown)
    }

    /// An address nothing listens on (the port was just released).
    async fn closed_addr() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    }

    /// Minimal IdP: metadata + empty JWKS. Returns how often it was asked.
    async fn start_idp(addr: SocketAddr) -> Arc<AtomicUsize> {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let metadata = json!({
            "issuer": format!("http://{addr}"),
            "authorization_endpoint": format!("http://{addr}/authorize"),
            "token_endpoint": format!("http://{addr}/token"),
            "jwks_uri": format!("http://{addr}/jwks"),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["RS256"],
        });
        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let metadata = metadata.clone();
                    async move { Json(metadata) }
                }),
            )
            .route("/jwks", get(|| async { Json(json!({ "keys": [] })) }));
        let listener = TcpListener::bind(addr).await.unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        hits
    }

    #[tokio::test]
    async fn a_provider_down_at_boot_comes_back_without_a_restart() {
        let addr = closed_addr().await;
        let registry = registry(addr, Duration::ZERO);

        assert!(registry.list().await.is_empty());
        assert!(matches!(
            registry.get("generic").await,
            Err(AppError::ServiceUnavailable(_))
        ));

        let hits = start_idp(addr).await;
        assert_eq!(
            registry.list().await,
            [("generic".to_string(), "SSO".to_string())]
        );
        assert!(registry.get("generic").await.is_ok());

        // Once it works it is kept: no further discovery.
        registry.list().await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_login_alone_is_enough_to_retry() {
        let addr = closed_addr().await;
        let registry = registry(addr, Duration::ZERO);
        assert!(registry.list().await.is_empty());

        start_idp(addr).await;
        assert!(registry.get("generic").await.is_ok());
    }

    #[tokio::test]
    async fn a_recent_failure_is_not_retried() {
        let addr = closed_addr().await;
        let registry = registry(addr, Duration::from_secs(3600));
        assert!(registry.list().await.is_empty());

        let hits = start_idp(addr).await;
        assert!(registry.list().await.is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_discovery() {
        let addr = closed_addr().await;
        let hits = start_idp(addr).await;
        let registry = registry(addr, Duration::ZERO);

        let lists = futures::future::join_all((0..8).map(|_| registry.list())).await;
        assert!(lists.iter().all(|l| l.len() == 1));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_unknown_provider_is_not_found() {
        let registry = registry(closed_addr().await, Duration::ZERO);
        assert!(matches!(
            registry.get("nope").await,
            Err(AppError::NotFound)
        ));
    }
}
