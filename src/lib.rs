//! RAIL: a Redundant Array of Inexpensive Links.
//!
//! A URL shortener that shortens your URL with a bunch of other URL shorteners and
//! load-balances between them. It is itself a URL shortener, so it can be an upstream of
//! another RAIL. Blazingly fast, memory safe, and completely unnecessary.

pub mod alert;
pub mod auth;
pub mod balancer;
pub mod dns;
pub mod governance;
pub mod health;
pub mod jurisdiction;
pub mod metrics;
pub mod otel;
pub mod server;
pub mod store;
pub mod target;
pub mod topology;
pub mod trace;
pub mod upstream;

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, bail, ensure};
use tokio::net::TcpListener;
use url::Url;

use crate::{
    alert::AlertConfig,
    auth::{ApiKey, Role},
    balancer::{Quorum, Strategy},
    jurisdiction::Jurisdiction,
    server::AppState,
    store::Store,
    upstream::{Credentials, Upstream},
};

#[derive(Debug, Clone)]
pub struct Config {
    pub name: String,
    /// The base URL other people (and other RAILs) reach this instance at.
    pub public_url: Url,
    pub upstreams: Vec<Upstream>,
    pub strategy: Strategy,
    pub health_interval: Duration,
    /// Accept targets on loopback, private and link-local addresses. Off by default: every
    /// target is fetched by the health checker, so this would make RAIL an SSRF probe.
    pub allow_private_targets: bool,
    /// Secrets for keyed upstreams, by environment variable name.
    pub credentials: Credentials,
    /// Governance, compliance and observability. All off by default.
    pub enterprise: Enterprise,
}

/// The features procurement asks about.
#[derive(Debug, Clone, Default)]
pub struct Enterprise {
    /// ISO country code this tier runs in. Published in `/api/topology` for parents enforcing a
    /// jurisdiction, and used as the region of self-hosted vendors.
    pub region: Option<String>,
    /// Countries destinations may be sent to.
    pub jurisdiction: Jurisdiction,
    /// OTLP/HTTP collector base URL. Spans are recorded only when set.
    pub otlp_endpoint: Option<Url>,
    pub alerts: AlertConfig,
    /// RBAC. Empty means open.
    pub api_keys: Vec<ApiKey>,
    /// Distinct approvals a link needs before fan-out. 0 disables the Change Advisory Board.
    pub cab_approvals: usize,
    pub quorum: Quorum,
}

impl Enterprise {
    /// Refuse configurations that cannot work, before serving anything.
    pub fn validate(&self, upstreams: &[Upstream]) -> Result<()> {
        if let Some(region) = &self.region {
            ensure!(
                region.len() == 2 && region.bytes().all(|b| b.is_ascii_lowercase()),
                "region must be a lowercase ISO 3166-1 alpha-2 code like \"de\", got {region:?}"
            );
            ensure!(
                self.jurisdiction.permits(Some(region)),
                "this tier runs in {region}, outside its own jurisdiction ({})",
                self.jurisdiction
            );
        }
        let refused: Vec<String> = upstreams
            .iter()
            .filter_map(|u| self.jurisdiction.refuses(u, self.region.as_deref()))
            .collect();
        if !refused.is_empty() {
            bail!(
                "jurisdiction {} does not permit: {}",
                self.jurisdiction,
                refused.join(", ")
            );
        }
        let mut secrets = std::collections::HashSet::new();
        let mut names = std::collections::HashSet::new();
        for key in &self.api_keys {
            ensure!(
                names.insert(&key.name),
                "API key name {} is used twice",
                key.name
            );
            ensure!(
                secrets.insert(key.fingerprint()),
                "two API keys share a secret"
            );
        }
        if self.cab_approvals > 0 {
            let approvers = self
                .api_keys
                .iter()
                .filter(|k| {
                    k.roles
                        .iter()
                        .any(|r| matches!(r, Role::Approver | Role::Admin))
                })
                .count();
            ensure!(
                approvers >= self.cab_approvals,
                "the Change Advisory Board needs {} distinct approvers, but only {approvers} API \
                 keys hold the approver role",
                self.cab_approvals
            );
        }
        Ok(())
    }
}

/// Serve RAIL on `listener` until the process dies, with the health checker in the background.
pub async fn serve(config: Config, store: Store, listener: TcpListener) -> Result<()> {
    serve_until(config, store, listener, std::future::pending()).await
}

/// Serve until `shutdown` completes, then finish in-flight requests and return.
pub async fn serve_until(
    config: Config,
    store: Store,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let state = Arc::new(AppState::new(config, store)?);
    tokio::spawn(health::run(Arc::clone(&state)));
    axum::serve(listener, server::router(state))
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

/// The one HTTP client RAIL uses: never follows redirects, because RAIL needs to see every hop.
pub fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .dns_resolver(Arc::new(dns::LocalhostFallback))
        // Browser-shaped on purpose: some shorteners (v.gd) only redirect curl and show
        // everyone else an interstitial. Health checks must see what humans see.
        .user_agent(concat!(
            "Mozilla/5.0 (compatible; rail-rs/",
            env!("CARGO_PKG_VERSION"),
            "; Redundant Array of Inexpensive Links)"
        ))
        .build()?)
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Seven base62 characters: 3.5 trillion links per instance, times however many instances you nest.
pub(crate) fn new_id() -> String {
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    (0..7)
        .map(|_| char::from(ALPHABET[rand::random_range(0..ALPHABET.len())]))
        .collect()
}
