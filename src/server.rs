//! HTTP surface: shorten, redirect, introspect.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, PoisonError,
        atomic::{AtomicI64, Ordering},
    },
    time::Instant,
};

use anyhow::anyhow;
use axum::{
    Extension, Json, Router,
    extract::{MatchedPath, Path, Query, Request, State},
    http::{
        HeaderMap, HeaderName, HeaderValue, StatusCode,
        header::{CACHE_CONTROL, CONTENT_TYPE, LOCATION, RETRY_AFTER, WWW_AUTHENTICATE},
    },
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
};
use qrcode::{QrCode, render::svg};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, OwnedMutexGuard},
    task::JoinSet,
};
use tracing::warn;
use url::Url;

use crate::{
    Config,
    auth::{self, Denied, Principal, Role},
    balancer::{Balancer, Quorum, Strategy},
    governance,
    metrics::Metrics,
    new_id, now,
    otel::{self, RequestSpan, SpanContext, SpanKind, TRACEPARENT, Tracer},
    store::{Link, LinkStatus, Mirror, Store},
    target,
    topology::{self, Topology, TreeNode},
    trace::{BROWSER_REDIRECT_LIMIT, Trace, trace},
    upstream::{ShortenContext, Upstream, X_RAIL_CHAIN},
};

pub const X_RAIL_INSTANCE: HeaderName = HeaderName::from_static("x-rail-instance");
pub const X_RAIL_UPSTREAM: HeaderName = HeaderName::from_static("x-rail-upstream");
pub const X_RAIL_TRACE_ID: HeaderName = HeaderName::from_static("x-rail-trace-id");

pub struct AppState {
    pub config: Config,
    /// Random per-process identity, published in `/api/topology` and `X-Rail-Chain`.
    pub id: String,
    pub store: Store,
    /// Never follows redirects: RAIL needs to see every hop.
    pub client: Client,
    pub balancer: Balancer,
    pub tracer: Tracer,
    pub metrics: Arc<Metrics>,
    /// Unix time the last verification sweep finished; 0 before the first.
    pub last_sweep: AtomicI64,
    /// One lock per target being shortened right now, so concurrent requests for the same URL
    /// produce one link instead of racing between lookup and insert.
    inflight: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

/// Holds a target's lock; dropping it releases the lock and forgets idle locks.
pub(crate) struct TargetGuard<'a> {
    state: &'a AppState,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for TargetGuard<'_> {
    fn drop(&mut self) {
        self.guard.take();
        self.state
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, lock| Arc::strong_count(lock) > 1);
    }
}

impl AppState {
    pub fn new(config: Config, store: Store) -> anyhow::Result<Self> {
        let client = crate::http_client()?;
        let id = format!("{:016x}", rand::random::<u64>());
        let tracer = match &config.enterprise.otlp_endpoint {
            Some(endpoint) => Tracer::otlp(endpoint, &format!("rail:{}", config.name), &id)?,
            None => Tracer::disabled(),
        };
        Ok(Self {
            id,
            balancer: Balancer::new(config.strategy),
            config,
            store,
            client,
            tracer,
            metrics: Arc::default(),
            last_sweep: AtomicI64::new(0),
            inflight: std::sync::Mutex::default(),
        })
    }

    pub(crate) async fn lock_target(&self, target: &str) -> TargetGuard<'_> {
        let lock = Arc::clone(
            self.inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(target.to_owned())
                .or_default(),
        );
        TargetGuard {
            state: self,
            guard: Some(lock.lock_owned().await),
        }
    }

    fn short_url(&self, id: &str) -> String {
        self.config
            .public_url
            .join(id)
            .map_or_else(|_| id.to_owned(), String::from)
    }

    fn topology(&self) -> Topology {
        let jurisdiction = &self.config.enterprise.jurisdiction;
        Topology {
            id: self.id.clone(),
            instance: self.config.name.clone(),
            public_url: self.config.public_url.clone(),
            upstreams: self
                .config
                .upstreams
                .iter()
                .map(ToString::to_string)
                .collect(),
            region: self.config.enterprise.region.clone(),
            jurisdiction: (!jurisdiction.is_unrestricted()).then(|| jurisdiction.to_string()),
        }
    }

    /// Who is calling, if they may do what needs `role`. Refusals are counted and audited.
    pub(crate) fn authorize(
        &self,
        headers: &HeaderMap,
        role: Role,
        span: &RequestSpan,
    ) -> Result<Principal, AppError> {
        let denied = match auth::authorize(&self.config.enterprise.api_keys, headers, role) {
            Ok(principal) => {
                span.set("enduser.id", principal.name.as_str());
                return Ok(principal);
            }
            Err(denied) => denied,
        };
        self.metrics
            .inc("rail_access_denied_total", &[("role", role.title())]);
        let (actor, error) = match &denied {
            Denied::Unauthenticated => (
                "unauthenticated".to_owned(),
                AppError::new(
                    StatusCode::UNAUTHORIZED,
                    format!("this needs a bearer token for a {role}"),
                )
                .with_header(WWW_AUTHENTICATE, "Bearer realm=\"rail\""),
            ),
            Denied::Forbidden { principal, role } => (
                principal.clone(),
                AppError::new(
                    StatusCode::FORBIDDEN,
                    format!("{principal} is not a {role}"),
                ),
            ),
        };
        self.audit(
            &span.ctx,
            "access.denied",
            &actor,
            None,
            &json!({ "required_role": role, "error": error.error.to_string() }),
        )?;
        Err(error)
    }

    /// Append to the audit log.
    pub(crate) fn audit(
        &self,
        ctx: &SpanContext,
        kind: &str,
        actor: &str,
        link_id: Option<&str>,
        detail: &Value,
    ) -> anyhow::Result<()> {
        self.store
            .audit(&ctx.trace_id_hex(), kind, actor, link_id, detail)?;
        self.metrics
            .inc("rail_audit_events_total", &[("kind", kind)]);
        Ok(())
    }

    /// Upstreams safe to shorten with right now. Rail upstreams that lead back here, or whose
    /// subtree reaches outside the jurisdiction, are skipped.
    async fn usable_upstreams(&self) -> (Vec<Upstream>, Vec<Failure>) {
        let mut usable = Vec::new();
        let mut skipped = Vec::new();
        let me = &self.config.public_url;
        let identity = topology::Identity {
            id: &self.id,
            url: me,
        };
        let jurisdiction = &self.config.enterprise.jurisdiction;
        for upstream in &self.config.upstreams {
            if let Upstream::Rail(base) = upstream {
                let fetch = |u: Url| {
                    let client = self.client.clone();
                    async move { topology::fetch(&client, &u).await }
                };
                if let Some(path) = topology::find_cycle(identity, base, fetch).await {
                    let shown = std::iter::once(me)
                        .chain(&path)
                        .map(|u| u.as_str().trim_end_matches('/'))
                        .collect::<Vec<_>>()
                        .join(" -> ");
                    warn!(upstream = %upstream, "skipping cyclic upstream: {shown}");
                    skipped.push(Failure {
                        upstream: upstream.to_string(),
                        error: format!("cycle: {shown}"),
                    });
                    continue;
                }
                if !jurisdiction.is_unrestricted() {
                    let violations = match topology::fetch(&self.client, base).await {
                        Ok(t) => jurisdiction.violations(&topology::tree(&self.client, t).await),
                        Err(e) => vec![format!(
                            "{base} (unreachable, so its vendors cannot be verified: {e:#})"
                        )],
                    };
                    if !violations.is_empty() {
                        warn!(upstream = %upstream, "skipping upstream outside jurisdiction {jurisdiction}");
                        self.metrics.inc("rail_jurisdiction_exclusions_total", &[]);
                        skipped.push(Failure {
                            upstream: upstream.to_string(),
                            error: format!(
                                "jurisdiction {jurisdiction}: reaches {}",
                                violations.join(", ")
                            ),
                        });
                        continue;
                    }
                }
            }
            usable.push(upstream.clone());
        }
        (usable, skipped)
    }

    /// Mint `target` at every usable upstream concurrently, one client span per vendor.
    pub(crate) async fn provision(
        &self,
        parent: &SpanContext,
        chain: Arc<Vec<String>>,
        target: &str,
    ) -> (Vec<Mirror>, Vec<Failure>) {
        let (upstreams, mut failed) = self.usable_upstreams().await;
        let credentials = Arc::new(self.config.credentials.clone());
        let mut tasks = JoinSet::new();
        for upstream in upstreams {
            let mut span = self
                .tracer
                .child(format!("mint {upstream}"), SpanKind::Client, parent);
            span.set("rail.upstream", upstream.to_string());
            let ctx = ShortenContext {
                client: self.client.clone(),
                chain: Arc::clone(&chain),
                credentials: Arc::clone(&credentials),
                traceparent: Some(span.context().traceparent()),
            };
            let target = target.to_owned();
            let metrics = Arc::clone(&self.metrics);
            tasks.spawn(async move {
                let started = Instant::now();
                let minted = upstream.shorten(&ctx, &target).await;
                let name = upstream.to_string();
                metrics.observe(
                    "rail_mint_duration_seconds",
                    &[("upstream", &name)],
                    started.elapsed().as_secs_f64(),
                );
                metrics.inc(
                    "rail_mints_total",
                    &[
                        ("upstream", &name),
                        ("result", if minted.is_ok() { "ok" } else { "error" }),
                    ],
                );
                match &minted {
                    Ok(short) => span.set("rail.short_url", short.as_str()),
                    Err(e) => span.error(format!("{e:#}")),
                }
                (upstream, minted)
            });
        }

        let mut mirrors = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            let (upstream, minted) = match joined {
                Ok(done) => done,
                Err(e) => {
                    warn!("a mint task died: {e}");
                    continue;
                }
            };
            match minted {
                Ok(short_url) => mirrors.push(Mirror::new(upstream.to_string(), short_url)),
                Err(e) => {
                    warn!(upstream = %upstream, "shorten failed: {e:#}");
                    failed.push(Failure {
                        upstream: upstream.to_string(),
                        error: format!("{e:#}"),
                    });
                }
            }
        }
        mirrors.sort_by(|a, b| a.upstream.cmp(&b.upstream));
        (mirrors, failed)
    }

    pub(crate) fn response(
        &self,
        link: Link,
        failed: Vec<Failure>,
        reused: Option<bool>,
    ) -> ShortenResponse {
        let short_url = self.short_url(&link.id);
        let ratio = short_url.len() as f64 / link.target.len().max(1) as f64;
        let healthy = link.mirrors.iter().filter(|m| m.healthy).count();
        let quorum = self.config.enterprise.quorum;
        let cab_required = self.config.enterprise.cab_approvals;
        ShortenResponse {
            // Whatever the reason (none minted, all evicted), this is when `/{id}` serves the
            // raw target.
            degraded: link.status == LinkStatus::Active && healthy == 0,
            compression_ratio: (ratio * 100.0).round() / 100.0,
            short_url,
            reused,
            failed,
            quorum: (quorum != Quorum::Off).then(|| {
                let required = quorum.required(link.mirrors.len());
                QuorumStatus {
                    policy: quorum.to_string(),
                    required,
                    healthy,
                    met: healthy >= required,
                }
            }),
            cab: (cab_required > 0 || link.status == LinkStatus::PendingApproval).then_some(
                CabStatus {
                    required: cab_required,
                    approvals: link.approvals.len(),
                },
            ),
            link,
        }
    }
}

pub type SharedState = Arc<AppState>;

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/healthz", get(async || "ok"))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/api/shorten", post(shorten))
        .route("/api/links", get(list_links))
        .route("/api/links/{id}", delete(governance::erase))
        .route("/api/links/{id}/approve", post(governance::approve))
        .route("/api/audit", get(audit_log))
        .route("/api/audit/verify", get(audit_verify))
        .route("/api/topology", get(get_topology))
        .route("/api/tree", get(get_tree))
        .route("/{id}", get(redirect))
        .route("/{id}/info", get(info))
        .route("/{id}/trace", get(trace_link))
        .route("/{id}/qr", get(qr))
        .layer(middleware::from_fn_with_state(Arc::clone(&state), observe))
        .with_state(state)
}

/// Paths too boring to trace: probes and scrapes.
const UNTRACED: [&str; 3] = ["/healthz", "/readyz", "/metrics"];

/// The incoming trace context: the `traceparent` header (set by RAIL tiers and well-behaved
/// clients) wins over the `traceparent` query parameter (set by the tier that redirected a
/// browser here), because the header comes from the immediate caller.
fn incoming_context(req: &Request) -> Option<SpanContext> {
    req.headers()
        .get(TRACEPARENT)
        .and_then(|v| v.to_str().ok())
        .and_then(SpanContext::parse)
        .or_else(|| {
            url::form_urlencoded::parse(req.uri().query()?.as_bytes())
                .find(|(k, _)| k == TRACEPARENT)
                .and_then(|(_, v)| SpanContext::parse(&v))
        })
}

/// Server span for every request, continuing the caller's trace if there is one.
async fn observe(State(state): State<SharedState>, mut req: Request, next: Next) -> Response {
    if UNTRACED.contains(&req.uri().path()) {
        return next.run(req).await;
    }
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| req.uri().path().to_owned(), |m| m.as_str().to_owned());
    let incoming = incoming_context(&req);
    let ctx = incoming.map_or_else(|| SpanContext::root(state.tracer.enabled()), |p| p.child());
    let handle = RequestSpan {
        ctx,
        attributes: Arc::default(),
    };
    req.extensions_mut().insert(handle.clone());

    let mut span = state.tracer.span(
        format!("{} {route}", req.method()),
        SpanKind::Server,
        ctx,
        incoming.as_ref(),
    );
    span.set("http.request.method", req.method().as_str());
    span.set("http.route", route);
    span.set("rail.instance", state.config.name.as_str());

    let mut response = next.run(req).await;

    let status = response.status();
    span.set("http.response.status_code", status.as_u16());
    if status.is_server_error() {
        span.error(status.to_string());
    }
    let attrs = std::mem::take(
        &mut *handle
            .attributes
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
    );
    for (k, v) in attrs {
        span.set(k, v);
    }
    if let Ok(v) = HeaderValue::from_str(&ctx.trace_id_hex()) {
        response.headers_mut().insert(X_RAIL_TRACE_ID, v);
    }
    response
}

pub struct AppError {
    status: StatusCode,
    error: anyhow::Error,
    headers: Vec<(HeaderName, &'static str)>,
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error: e.into(),
            headers: Vec::new(),
        }
    }
}

impl AppError {
    pub(crate) fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        Self {
            status,
            error: anyhow!(msg.into()),
            headers: Vec::new(),
        }
    }

    fn with_header(mut self, name: HeaderName, value: &'static str) -> Self {
        self.headers.push((name, value));
        self
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let body = Json(json!({ "error": format!("{:#}", self.error) }));
        let mut response = (self.status, body).into_response();
        for (name, value) in self.headers {
            response
                .headers_mut()
                .insert(name, HeaderValue::from_static(value));
        }
        response
    }
}

#[derive(Debug, Deserialize)]
pub struct ShortenBody {
    pub url: String,
}

#[derive(Debug, Serialize)]
pub struct Failure {
    pub upstream: String,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct QuorumStatus {
    pub policy: String,
    pub required: usize,
    pub healthy: usize,
    pub met: bool,
}

#[derive(Debug, Serialize)]
pub struct CabStatus {
    pub required: usize,
    pub approvals: usize,
}

#[derive(Debug, Serialize)]
pub struct ShortenResponse {
    pub short_url: String,
    /// Short URL length over target length. Above 1.0 means we made it longer. Congratulations.
    pub compression_ratio: f64,
    /// No healthy mirror: this instance redirects straight to the target.
    pub degraded: bool,
    /// On shorten: the target was already shortened before, so no shorteners were bothered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reused: Option<bool>,
    pub failed: Vec<Failure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quorum: Option<QuorumStatus>,
    /// Change Advisory Board progress.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cab: Option<CabStatus>,
    #[serde(flatten)]
    pub link: Link,
}

/// Parse `X-Rail-Chain` and refuse requests that already passed through this instance or that
/// would nest deeper than a browser could ever follow.
pub(crate) fn extend_chain(state: &AppState, headers: &HeaderMap) -> Result<Vec<String>, AppError> {
    let mut chain: Vec<String> = headers
        .get(X_RAIL_CHAIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if chain.contains(&state.id) {
        return Err(AppError::new(
            StatusCode::LOOP_DETECTED,
            format!(
                "loop detected: {} is already in this shorten chain",
                state.config.name
            ),
        ));
    }
    if chain.len() >= BROWSER_REDIRECT_LIMIT {
        return Err(AppError::new(
            StatusCode::LOOP_DETECTED,
            format!(
                "shorten chain is {} instances deep, past the browser redirect limit",
                chain.len()
            ),
        ));
    }
    chain.push(state.id.clone());
    Ok(chain)
}

fn status_for(link: &Link) -> StatusCode {
    match link.status {
        LinkStatus::Active => StatusCode::OK,
        LinkStatus::PendingApproval => StatusCode::ACCEPTED,
    }
}

async fn shorten(
    State(state): State<SharedState>,
    Extension(span): Extension<RequestSpan>,
    headers: HeaderMap,
    Json(body): Json<ShortenBody>,
) -> Result<(StatusCode, Json<ShortenResponse>), AppError> {
    let principal = state.authorize(&headers, Role::Requester, &span)?;
    let chain = Arc::new(extend_chain(&state, &headers)?);
    let target = target::validate(&body.url, state.config.allow_private_targets)
        .await
        .map_err(|e| AppError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
    let target = String::from(target);

    let _target_lock = state.lock_target(&target).await;
    if let Some(link) = state.store.find_by_target(&target)? {
        state.audit(
            &span.ctx,
            "link.reused",
            &principal.name,
            Some(&link.id),
            &json!({ "chain": *chain }),
        )?;
        span.set("rail.link", link.id.as_str());
        return Ok((
            status_for(&link),
            Json(state.response(link, Vec::new(), Some(true))),
        ));
    }

    let mut link = Link {
        id: new_id(),
        target,
        created_at: now(),
        requested_by: principal.name.clone(),
        ..Link::default()
    };
    span.set("rail.link", link.id.as_str());

    let cab = state.config.enterprise.cab_approvals;
    if cab > 0 {
        link.status = LinkStatus::PendingApproval;
        state.store.insert(&link)?;
        state.audit(
            &span.ctx,
            "link.submitted",
            &principal.name,
            Some(&link.id),
            &json!({ "target": link.target, "approvals_required": cab, "chain": *chain }),
        )?;
        return Ok((
            StatusCode::ACCEPTED,
            Json(state.response(link, Vec::new(), Some(false))),
        ));
    }

    let (mirrors, failed) = state
        .provision(&span.ctx, Arc::clone(&chain), &link.target)
        .await;
    link.mirrors = mirrors;
    state.store.insert(&link)?;
    state.audit(
        &span.ctx,
        "link.provisioned",
        &principal.name,
        Some(&link.id),
        &json!({
            "target": link.target,
            "mirrors": link.mirrors.iter().map(|m| &m.upstream).collect::<Vec<_>>(),
            "failed": failed,
            "chain": *chain,
        }),
    )?;
    Ok((
        StatusCode::OK,
        Json(state.response(link, failed, Some(false))),
    ))
}

async fn redirect(
    State(state): State<SharedState>,
    Extension(span): Extension<RequestSpan>,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let link = state
        .store
        .get(&id)?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such link"))?;
    let instance = state.config.name.as_str();

    if link.status == LinkStatus::PendingApproval {
        state.metrics.inc("rail_cab_holds_total", &[]);
        span.set("rail.cab", "pending");
        let message = format!(
            "This link is awaiting Change Advisory Board approval ({} of {}).\n\
             Please try again after the next CAB meeting.\n",
            link.approvals.len(),
            state.config.enterprise.cab_approvals
        );
        return Ok((
            StatusCode::TOO_EARLY,
            [
                (CACHE_CONTROL, "no-store"),
                (CONTENT_TYPE, "text/plain; charset=utf-8"),
                (X_RAIL_INSTANCE, instance),
            ],
            message,
        )
            .into_response());
    }

    let healthy = link.mirrors.iter().filter(|m| m.healthy).count();
    let required = state.config.enterprise.quorum.required(link.mirrors.len());
    if healthy < required {
        state.metrics.inc("rail_quorum_refusals_total", &[]);
        span.set("rail.quorum", "not met");
        let retry_after = state.config.health_interval.as_secs().to_string();
        let mut response = (
            StatusCode::SERVICE_UNAVAILABLE,
            [(CACHE_CONTROL, "no-store"), (X_RAIL_INSTANCE, instance)],
            Json(json!({
                "error": format!(
                    "quorum not met: {healthy} of {} mirrors healthy, {required} required. \
                     Failing closed.",
                    link.mirrors.len()
                ),
            })),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&retry_after) {
            response.headers_mut().insert(RETRY_AFTER, v);
        }
        return Ok(response);
    }

    let (location, upstream) = match state.balancer.pick(&link.id, &link.mirrors) {
        // Another RAIL tier gets the trace context in the URL: a browser won't forward headers.
        Some(mirror) if span.ctx.sampled && mirror.upstream.starts_with("rail+") => (
            otel::with_traceparent(&mirror.short_url, &span.ctx),
            mirror.upstream.as_str(),
        ),
        Some(mirror) => (mirror.short_url.clone(), mirror.upstream.as_str()),
        None => {
            state.metrics.inc("rail_degraded_redirects_total", &[]);
            (
                link.target.clone(),
                "none (degraded: serving the raw URL like an animal)",
            )
        }
    };
    state.metrics.inc(
        "rail_redirects_total",
        &[("upstream", upstream.split(' ').next().unwrap_or(upstream))],
    );
    span.set("rail.link", link.id.as_str());
    span.set("rail.upstream", upstream);
    // 302, never 301: a cached permanent redirect would bypass the load balancer entirely.
    Ok((
        StatusCode::FOUND,
        [
            (LOCATION, location.as_str()),
            (CACHE_CONTROL, "no-store"),
            (X_RAIL_INSTANCE, instance),
            (X_RAIL_UPSTREAM, upstream),
        ],
    )
        .into_response())
}

async fn info(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<ShortenResponse>, AppError> {
    let link = state
        .store
        .get(&id)?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such link"))?;
    Ok(Json(state.response(link, Vec::new(), None)))
}

async fn trace_link(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Trace>, AppError> {
    if state.store.get(&id)?.is_none() {
        return Err(AppError::new(StatusCode::NOT_FOUND, "no such link"));
    }
    Ok(Json(trace(&state.client, &state.short_url(&id)).await?))
}

/// A printed QR code should point at a buffer, not the final URL. This one points at a buffer
/// of buffers of buffers.
async fn qr(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    if state.store.get(&id)?.is_none() {
        return Err(AppError::new(StatusCode::NOT_FOUND, "no such link"));
    }
    let svg = QrCode::new(state.short_url(&id).as_bytes())?
        .render::<svg::Color<'_>>()
        .min_dimensions(256, 256)
        .build();
    Ok(([(CONTENT_TYPE, "image/svg+xml")], svg).into_response())
}

async fn list_links(
    State(state): State<SharedState>,
    Extension(span): Extension<RequestSpan>,
    headers: HeaderMap,
) -> Result<Json<Vec<Link>>, AppError> {
    state.authorize(&headers, Role::Auditor, &span)?;
    Ok(Json(state.store.all()?))
}

#[derive(Debug, Deserialize)]
struct AuditQuery {
    #[serde(default)]
    after: i64,
    limit: Option<u32>,
}

async fn audit_log(
    State(state): State<SharedState>,
    Extension(span): Extension<RequestSpan>,
    headers: HeaderMap,
    Query(q): Query<AuditQuery>,
) -> Result<Json<Value>, AppError> {
    state.authorize(&headers, Role::Auditor, &span)?;
    let events = state
        .store
        .audit_log(q.after, q.limit.unwrap_or(100).min(1000))?;
    Ok(Json(
        json!({ "instance": state.config.name, "events": events }),
    ))
}

async fn audit_verify(
    State(state): State<SharedState>,
    Extension(span): Extension<RequestSpan>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    state.authorize(&headers, Role::Auditor, &span)?;
    let report = state.store.verify_audit()?;
    let status = if report.ok {
        StatusCode::OK
    } else {
        StatusCode::CONFLICT
    };
    Ok((status, Json(report)).into_response())
}

async fn get_topology(State(state): State<SharedState>) -> Json<Topology> {
    Json(state.topology())
}

async fn get_tree(State(state): State<SharedState>) -> Json<TreeNode> {
    Json(topology::tree(&state.client, state.topology()).await)
}

/// Ready when the database answers and the verification sweep is not stuck. Never unready just
/// because vendors are down: with one replica per tier, that would turn a vendor outage into a
/// RAIL outage.
async fn readyz(State(state): State<SharedState>) -> Response {
    let database = state.store.ping().is_ok();
    let last = state.last_sweep.load(Ordering::Relaxed);
    let stale_after =
        i64::try_from(state.config.health_interval.as_secs() * 3 + 60).unwrap_or(i64::MAX);
    let sweep = match last {
        0 => "pending",
        last if now() - last > stale_after => "stalled",
        _ => "ok",
    };
    let ready = database && sweep != "stalled";
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = json!({
        "ready": ready,
        "database": if database { "ok" } else { "unavailable" },
        "sweep": sweep,
        "last_sweep": (last > 0).then_some(last),
    });
    (status, Json(body)).into_response()
}

async fn metrics(State(state): State<SharedState>) -> Result<Response, AppError> {
    let links = state.store.all()?;
    let m = &state.metrics;
    m.clear("rail_links");
    m.clear("rail_mirrors");
    let mut by_status: BTreeMap<&str, usize> =
        BTreeMap::from([("active", 0), ("pending_approval", 0)]);
    let mut by_mirror: BTreeMap<(&str, bool), usize> = BTreeMap::new();
    for link in &links {
        let status = match link.status {
            LinkStatus::Active => "active",
            LinkStatus::PendingApproval => "pending_approval",
        };
        *by_status.entry(status).or_default() += 1;
        for mirror in &link.mirrors {
            *by_mirror
                .entry((&mirror.upstream, mirror.healthy))
                .or_default() += 1;
        }
    }
    for (status, n) in by_status {
        m.set("rail_links", &[("status", status)], n as f64);
    }
    for ((upstream, healthy), n) in by_mirror {
        m.set(
            "rail_mirrors",
            &[
                ("upstream", upstream),
                ("healthy", if healthy { "true" } else { "false" }),
            ],
            n as f64,
        );
    }
    let strategy = serde_json::to_value(state.balancer.strategy())
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    m.clear("rail_info");
    m.set(
        "rail_info",
        &[
            ("instance", &state.config.name),
            ("version", env!("CARGO_PKG_VERSION")),
            ("strategy", &strategy),
            (
                "jurisdiction",
                &state.config.enterprise.jurisdiction.to_string(),
            ),
            (
                "region",
                state.config.enterprise.region.as_deref().unwrap_or(""),
            ),
        ],
        1.0,
    );
    Ok((
        [(CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        m.render(),
    )
        .into_response())
}

#[derive(Serialize)]
struct IndexInfo<'a> {
    instance: &'a str,
    strategy: Strategy,
    upstreams: Vec<String>,
    /// RBAC is on: the portal asks for an API key.
    auth: bool,
    cab_approvals: usize,
}

async fn index(State(state): State<SharedState>) -> Html<String> {
    let info = IndexInfo {
        instance: &state.config.name,
        strategy: state.balancer.strategy(),
        upstreams: state
            .config
            .upstreams
            .iter()
            .map(ToString::to_string)
            .collect(),
        auth: !state.config.enterprise.api_keys.is_empty(),
        cab_approvals: state.config.enterprise.cab_approvals,
    };
    let json = serde_json::to_string(&info).unwrap_or_else(|_| "{}".into());
    Html(include_str!("index.html").replace("/*RAIL_INFO*/null", &json))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_link_whose_mirrors_are_all_down_is_degraded() -> anyhow::Result<()> {
        let state = AppState::new(
            Config {
                name: "t".into(),
                public_url: Url::parse("http://rail.test/")?,
                upstreams: vec![],
                strategy: Strategy::RoundRobin,
                health_interval: Duration::from_secs(1),
                allow_private_targets: false,
                credentials: Default::default(),
                enterprise: Default::default(),
            },
            Store::open(":memory:")?,
        )?;
        let mut mirror = Mirror::new("is.gd", "https://is.gd/x");
        let link = |mirrors: Vec<Mirror>| Link {
            id: "abc".into(),
            target: "https://example.com/".into(),
            mirrors,
            ..Link::default()
        };
        assert!(
            !state
                .response(link(vec![mirror.clone()]), vec![], None)
                .degraded
        );
        mirror.healthy = false;
        assert!(state.response(link(vec![mirror]), vec![], None).degraded);
        assert!(state.response(link(vec![]), vec![], None).degraded);
        Ok(())
    }
}
