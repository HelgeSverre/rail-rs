//! Enterprise features against real tiers on loopback: jurisdiction, distributed tracing,
//! metrics, incident webhooks, the audit log, RBAC, the Change Advisory Board, quorum, erasure
//! and readiness. A fake OTLP collector and a fake PagerDuty stand in for the real ones, so
//! nothing here touches the internet.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    http::{StatusCode, header::LOCATION},
    response::IntoResponse,
    routing::{get, post},
};
use rail::{
    Config, Enterprise,
    alert::AlertConfig,
    balancer::{Quorum, Strategy},
    health::check_all,
    server::{AppState, router},
    store::{CheckOutcome, Link, Mirror, Store},
    upstream::{Credentials, Upstream},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use url::Url;

struct Tier {
    url: Url,
    state: Arc<AppState>,
}

async fn bind() -> Result<(TcpListener, Url)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
    Ok((listener, url))
}

/// A tier without a background sweep: tests run `check_all` themselves.
async fn tier_with(
    name: &str,
    upstreams: Vec<Upstream>,
    enterprise: Enterprise,
    credentials: Credentials,
    db: &str,
) -> Result<Tier> {
    let (listener, url) = bind().await?;
    let config = Config {
        name: name.into(),
        public_url: url.clone(),
        upstreams,
        strategy: Strategy::RoundRobin,
        health_interval: Duration::from_secs(3600),
        allow_private_targets: true,
        credentials,
        enterprise,
    };
    let state = Arc::new(AppState::new(config, Store::open(db)?)?);
    let app = router(Arc::clone(&state));
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(Tier { url, state })
}

async fn tier(name: &str, upstreams: Vec<Upstream>, enterprise: Enterprise) -> Result<Tier> {
    tier_with(
        name,
        upstreams,
        enterprise,
        Credentials::default(),
        ":memory:",
    )
    .await
}

fn rail(t: &Tier) -> Upstream {
    Upstream::Rail(t.url.clone())
}

async fn destination() -> Result<String> {
    let (listener, url) = bind().await?;
    let app = Router::new().fallback(async || "you made it");
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(url.join("destination")?.into())
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client builds")
}

async fn shorten_as(t: &Tier, target: &str, token: Option<&str>) -> Result<(StatusCode, Value)> {
    let mut request = client()
        .post(t.url.join("api/shorten")?)
        .json(&json!({ "url": target }));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await?;
    Ok((response.status(), response.json().await?))
}

async fn shorten(t: &Tier, target: &str) -> Result<Value> {
    let (status, body) = shorten_as(t, target, None).await?;
    anyhow::ensure!(status.is_success(), "{status}: {body}");
    Ok(body)
}

async fn get_json(url: Url, token: Option<&str>) -> Result<(StatusCode, Value)> {
    let mut request = client().get(url);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await?;
    Ok((
        response.status(),
        response.json().await.unwrap_or(Value::Null),
    ))
}

/// Somewhere to send things (spans, incident events) and look at them later.
#[derive(Clone, Default)]
struct Inbox(Arc<Mutex<Vec<Value>>>);

impl Inbox {
    async fn serve(&self, path: &'static str) -> Result<Url> {
        let inbox = self.clone();
        let app = Router::new().route(
            path,
            post(async move |Json(body): Json<Value>| {
                inbox.0.lock().unwrap().push(body);
                StatusCode::ACCEPTED
            }),
        );
        let (listener, url) = bind().await?;
        tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(url)
    }

    fn all(&self) -> Vec<Value> {
        self.0.lock().unwrap().clone()
    }

    /// Wait (up to 5 s) until `found` returns something.
    async fn wait_for<T>(&self, mut found: impl FnMut(&[Value]) -> Option<T>) -> Result<T> {
        for _ in 0..100 {
            if let Some(t) = found(&self.all()) {
                return Ok(t);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::bail!("timed out; inbox holds {:#?}", self.all())
    }
}

#[derive(Debug, Clone)]
struct ExportedSpan {
    service: String,
    trace_id: String,
    span_id: String,
    parent: Option<String>,
    name: String,
}

fn spans(bodies: &[Value]) -> Vec<ExportedSpan> {
    let mut out = Vec::new();
    for body in bodies {
        for rs in body["resourceSpans"].as_array().into_iter().flatten() {
            let service = rs["resource"]["attributes"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|a| a["key"] == "service.name")
                .and_then(|a| a["value"]["stringValue"].as_str())
                .unwrap_or_default()
                .to_owned();
            for ss in rs["scopeSpans"].as_array().into_iter().flatten() {
                for s in ss["spans"].as_array().into_iter().flatten() {
                    out.push(ExportedSpan {
                        service: service.clone(),
                        trace_id: s["traceId"].as_str().unwrap_or_default().into(),
                        span_id: s["spanId"].as_str().unwrap_or_default().into(),
                        parent: s["parentSpanId"].as_str().map(str::to_owned),
                        name: s["name"].as_str().unwrap_or_default().into(),
                    });
                }
            }
        }
    }
    out
}

// --- Jurisdiction --------------------------------------------------------------------------

#[tokio::test]
async fn an_eu_tier_refuses_nested_tiers_that_reach_outside_the_eu() -> Result<()> {
    let target = destination().await?;
    let in_germany = |region: &str| Enterprise {
        region: Some(region.into()),
        ..Enterprise::default()
    };
    // Leaves that would send the destination to Yandex, or that won't say where they are.
    let leaf_ru = tier("leaf-ru", vec![Upstream::ClckRu], in_germany("de")).await?;
    let leaf_anon = tier("leaf-anon", vec![], Enterprise::default()).await?;
    let leaf_ok = tier("leaf-ok", vec![], in_germany("de")).await?;
    let mid = tier("mid", vec![rail(&leaf_ru)], in_germany("nl")).await?;
    let edge = tier(
        "edge",
        vec![rail(&mid), rail(&leaf_anon), rail(&leaf_ok)],
        Enterprise {
            region: Some("de".into()),
            jurisdiction: "eu".parse().unwrap(),
            ..Enterprise::default()
        },
    )
    .await?;

    let resp = shorten(&edge, &target).await?;
    let mirrors: Vec<&str> = resp["mirrors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["upstream"].as_str().unwrap())
        .collect();
    assert_eq!(mirrors, [rail(&leaf_ok).to_string()], "{resp:#}");

    let errors: Vec<&str> = resp["failed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["error"].as_str().unwrap())
        .collect();
    assert!(
        errors.iter().any(|e| e.contains("clck.ru (ru)")),
        "two tiers down, still caught: {errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("tier leaf-anon (no region declared)")),
        "{errors:?}"
    );

    let topology: Value = reqwest::get(edge.url.join("api/topology")?)
        .await?
        .json()
        .await?;
    assert_eq!(topology["jurisdiction"], "eu");
    assert_eq!(topology["region"], "de");
    Ok(())
}

#[test]
fn an_eu_tier_refuses_to_start_with_russian_vendors() {
    let enterprise = Enterprise {
        jurisdiction: "eu".parse().unwrap(),
        ..Enterprise::default()
    };
    let err = enterprise
        .validate(&[Upstream::Cuttly, Upstream::ClckRu, Upstream::RluRu])
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("clck.ru (ru)") && err.contains("rlu.ru (ru)"),
        "{err}"
    );
    assert!(
        enterprise
            .validate(&[Upstream::Cuttly, Upstream::Rebrandly])
            .is_ok()
    );
}

// --- Distributed tracing -------------------------------------------------------------------

#[tokio::test]
async fn one_click_is_one_distributed_trace_across_every_tier() -> Result<()> {
    let collector = Inbox::default();
    let otlp = collector.serve("/v1/traces").await?;
    let traced = || Enterprise {
        otlp_endpoint: Some(otlp.clone()),
        ..Enterprise::default()
    };
    let target = destination().await?;
    let leaf = tier("leaf", vec![], traced()).await?;
    let mid = tier("mid", vec![rail(&leaf)], traced()).await?;
    let edge = tier("edge", vec![rail(&mid)], traced()).await?;

    // Provisioning carries the caller's trace through every tier.
    let shorten_trace = "4bf92f3577b34da6a3ce929d0e0e4736";
    let resp: Value = client()
        .post(edge.url.join("api/shorten")?)
        .header(
            "traceparent",
            format!("00-{shorten_trace}-00f067aa0ba902b7-01"),
        )
        .json(&json!({ "url": target }))
        .send()
        .await?
        .json()
        .await?;
    let services = collector
        .wait_for(|bodies| {
            let mut services: Vec<String> = spans(bodies)
                .into_iter()
                .filter(|s| s.trace_id == shorten_trace && s.name == "POST /api/shorten")
                .map(|s| s.service)
                .collect();
            services.sort();
            (services.len() == 3).then_some(services)
        })
        .await?;
    assert_eq!(services, ["rail:edge", "rail:leaf", "rail:mid"]);

    // A browser click: no headers, just redirects. The trace rides along in the Location.
    let mut url = resp["short_url"].as_str().unwrap().to_owned();
    let first = client().get(&url).send().await?;
    let trace_id = first.headers()["x-rail-trace-id"].to_str()?.to_owned();
    let mut response = first;
    for _ in 0..2 {
        url = response.headers()[LOCATION].to_str()?.to_owned();
        assert!(
            url.contains(&format!("traceparent=00-{trace_id}-")),
            "{url}"
        );
        response = client().get(&url).send().await?;
    }
    assert_eq!(
        response.headers()[LOCATION].to_str()?,
        target,
        "vendors never see the param"
    );

    let chain = collector
        .wait_for(|bodies| {
            let redirects: Vec<ExportedSpan> = spans(bodies)
                .into_iter()
                .filter(|s| s.trace_id == trace_id && s.name == "GET /{id}")
                .collect();
            (redirects.len() == 3).then_some(redirects)
        })
        .await?;
    let by = |service: &str| chain.iter().find(|s| s.service == service).unwrap();
    assert_eq!(by("rail:edge").parent, None, "the click starts the trace");
    assert_eq!(
        by("rail:mid").parent.as_ref(),
        Some(&by("rail:edge").span_id)
    );
    assert_eq!(
        by("rail:leaf").parent.as_ref(),
        Some(&by("rail:mid").span_id)
    );
    Ok(())
}

// --- Metrics -------------------------------------------------------------------------------

#[tokio::test]
async fn metrics_report_redirects_mints_sweeps_and_headroom() -> Result<()> {
    let target = destination().await?;
    let leaf = tier("leaf", vec![], Enterprise::default()).await?;
    let mid = tier("mid", vec![rail(&leaf)], Enterprise::default()).await?;
    let resp = shorten(&mid, &target).await?;
    let id = resp["id"].as_str().unwrap();
    let leaf_id = shorten(&leaf, &target).await?["id"]
        .as_str()
        .unwrap()
        .to_owned();
    for _ in 0..2 {
        client().get(leaf.url.join(&leaf_id)?).send().await?;
    }
    check_all(&mid.state).await?;

    let text = reqwest::get(mid.url.join("metrics")?).await?.text().await?;
    let up = rail(&leaf).to_string();
    for expected in [
        format!("rail_mints_total{{upstream=\"{up}\",result=\"ok\"}} 1"),
        "rail_links{status=\"active\"} 1".to_owned(),
        format!("rail_mirrors{{upstream=\"{up}\",healthy=\"true\"}} 1"),
        "rail_sweep_duration_seconds_count 1".to_owned(),
        // mid (1 redirect) + leaf (1 redirect) = 2 of 20.
        format!("rail_mirror_headroom{{link=\"{id}\",upstream=\"{up}\"}} 18"),
    ] {
        assert!(text.contains(&expected), "missing {expected}\n{text}");
    }
    let leaf_text = reqwest::get(leaf.url.join("metrics")?)
        .await?
        .text()
        .await?;
    // Two clicks, plus mid's sweep verifying its mirror, which is a click like any other.
    assert!(
        leaf_text.contains("rail_redirects_total{upstream=\"none\"} 3"),
        "{leaf_text}"
    );
    assert!(
        leaf_text.contains("rail_degraded_redirects_total 3"),
        "{leaf_text}"
    );
    Ok(())
}

// --- Incident webhooks ---------------------------------------------------------------------

#[tokio::test]
async fn an_eviction_pages_someone_and_recovery_resolves_it() -> Result<()> {
    let pagerduty = Inbox::default();
    let webhook = pagerduty.serve("/v2/enqueue").await?.join("v2/enqueue")?;

    // A vendor that stops redirecting when told to.
    let up = Arc::new(AtomicBool::new(false));
    let vendor_up = Arc::clone(&up);
    let (listener, vendor) = bind().await?;
    let dest = vendor.join("dest")?.to_string();
    let to = dest.clone();
    let app = Router::new().route(
        "/m",
        get(async move || {
            if vendor_up.load(Ordering::Relaxed) {
                (StatusCode::FOUND, [(LOCATION, to.clone())]).into_response()
            } else {
                "Are you sure you want to continue?".into_response()
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await });

    let t = tier(
        "edge",
        vec![],
        Enterprise {
            alerts: AlertConfig {
                webhook: Some(webhook),
                routing_key: Some("R0UT1NGK3Y".into()),
            },
            ..Enterprise::default()
        },
    )
    .await?;
    t.state.store.insert(&Link {
        id: "q3report".into(),
        target: dest,
        mirrors: vec![Mirror::new("tinyurl", vendor.join("m")?.to_string())],
        ..Link::default()
    })?;

    check_all(&t.state).await?;
    let trigger = pagerduty
        .wait_for(|events| {
            events
                .iter()
                .find(|e| e["event_action"] == "trigger")
                .cloned()
        })
        .await?;
    assert_eq!(trigger["routing_key"], "R0UT1NGK3Y");
    assert_eq!(trigger["dedup_key"], "rail:edge:q3report:tinyurl");
    assert_eq!(
        trigger["payload"]["severity"], "critical",
        "last mirror: Degraded Mode"
    );
    assert!(
        trigger["payload"]["summary"]
            .as_str()
            .unwrap()
            .contains("Degraded Mode"),
        "{trigger:#}"
    );

    up.store(true, Ordering::Relaxed);
    check_all(&t.state).await?;
    let resolve = pagerduty
        .wait_for(|events| {
            events
                .iter()
                .find(|e| e["event_action"] == "resolve")
                .cloned()
        })
        .await?;
    assert_eq!(resolve["dedup_key"], trigger["dedup_key"]);

    let (_, log) = get_json(t.url.join("api/audit")?, None).await?;
    let kinds: Vec<&str> = log["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["mirror.evicted", "mirror.recovered"]);
    Ok(())
}

// --- Audit log -----------------------------------------------------------------------------

#[tokio::test]
async fn the_audit_log_is_replicated_across_tiers_and_tamper_evident() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("rail-audit-{}", rand_suffix()));
    std::fs::create_dir_all(&dir)?;
    let leaf_db = dir.join("leaf.db");
    let leaf_db = leaf_db.to_str().unwrap();
    let target = destination().await?;
    let leaf = tier_with(
        "leaf",
        vec![],
        Enterprise::default(),
        Credentials::default(),
        leaf_db,
    )
    .await?;
    let top = tier("top", vec![rail(&leaf)], Enterprise::default()).await?;
    shorten(&top, &target).await?;

    let provisioned = |log: &Value| -> Value {
        log["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "link.provisioned")
            .cloned()
            .unwrap()
    };
    let (_, top_log) = get_json(top.url.join("api/audit")?, None).await?;
    let (_, leaf_log) = get_json(leaf.url.join("api/audit")?, None).await?;
    assert_eq!(
        provisioned(&top_log)["event_id"],
        provisioned(&leaf_log)["event_id"],
        "one event, two replicas"
    );
    assert_eq!(
        provisioned(&leaf_log)["detail"]["chain"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let (status, report) = get_json(leaf.url.join("api/audit/verify")?, None).await?;
    assert_eq!(status, StatusCode::OK, "{report}");

    // Someone edits history behind RAIL's back.
    rusqlite::Connection::open(leaf_db)?.execute(
        "UPDATE audit SET detail = '{\"target\":\"https://example.com/nothing-to-see\"}' WHERE seq = 1",
        [],
    )?;
    let (status, report) = get_json(leaf.url.join("api/audit/verify")?, None).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(report["broken_at"], 1, "{report}");
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

fn rand_suffix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

// --- RBAC ----------------------------------------------------------------------------------

fn keys(specs: &[&str]) -> Vec<rail::auth::ApiKey> {
    specs.iter().map(|s| s.parse().unwrap()).collect()
}

#[tokio::test]
async fn rbac_separates_requesters_from_auditors() -> Result<()> {
    let target = destination().await?;
    let t = tier(
        "edge",
        vec![],
        Enterprise {
            api_keys: keys(&["alice:requester:alice-token", "dave:auditor:dave-token"]),
            ..Enterprise::default()
        },
    )
    .await?;

    let anonymous = client()
        .post(t.url.join("api/shorten")?)
        .json(&json!({ "url": target }))
        .send()
        .await?;
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    assert!(anonymous.headers().contains_key("www-authenticate"));

    let (status, body) = shorten_as(&t, &target, Some("dave-token")).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "dave is not a Link Requester");

    let (status, link) = shorten_as(&t, &target, Some("alice-token")).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(link["requested_by"], "alice");

    assert_eq!(
        get_json(t.url.join("api/links")?, None).await?.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_json(t.url.join("api/links")?, Some("alice-token"))
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_json(t.url.join("api/links")?, Some("dave-token"))
            .await?
            .0,
        StatusCode::OK
    );

    // Posters can't present bearer tokens: redirects stay public.
    let redirect = client()
        .get(t.url.join(link["id"].as_str().unwrap())?)
        .send()
        .await?;
    assert_eq!(redirect.status(), StatusCode::FOUND);

    let (_, log) = get_json(t.url.join("api/audit")?, Some("dave-token")).await?;
    let denied = log["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "access.denied")
        .count();
    assert_eq!(denied, 4, "{log:#}");
    Ok(())
}

#[tokio::test]
async fn nested_tiers_with_rbac_need_the_nested_token() -> Result<()> {
    let target = destination().await?;
    let leaf = tier(
        "leaf",
        vec![],
        Enterprise {
            api_keys: keys(&["edge:requester:edge-to-leaf"]),
            ..Enterprise::default()
        },
    )
    .await?;
    let without = tier("no-token", vec![rail(&leaf)], Enterprise::default()).await?;
    let resp = shorten(&without, &target).await?;
    assert!(
        resp["failed"][0]["error"].as_str().unwrap().contains("401"),
        "{resp:#}"
    );

    let with = tier_with(
        "with-token",
        vec![rail(&leaf)],
        Enterprise::default(),
        Credentials::default().with("RAIL_NESTED_TOKEN", Some("edge-to-leaf")),
        ":memory:",
    )
    .await?;
    let resp = shorten(&with, &target).await?;
    assert_eq!(resp["mirrors"].as_array().unwrap().len(), 1, "{resp:#}");
    Ok(())
}

// --- Change Advisory Board -----------------------------------------------------------------

#[tokio::test]
async fn new_links_wait_for_two_cab_approvals() -> Result<()> {
    let target = destination().await?;
    let leaf = tier("leaf", vec![], Enterprise::default()).await?;
    let t = tier(
        "edge",
        vec![rail(&leaf)],
        Enterprise {
            api_keys: keys(&[
                "alice:requester:alice-token",
                "mallory:requester+approver:mallory-token",
                "bob:approver:bob-token",
                "carol:approver:carol-token",
            ]),
            cab_approvals: 2,
            ..Enterprise::default()
        },
    )
    .await?;
    let approve = async |id: &str, token: &str| -> Result<(StatusCode, Value)> {
        let r = client()
            .post(t.url.join(&format!("api/links/{id}/approve"))?)
            .bearer_auth(token)
            .send()
            .await?;
        Ok((r.status(), r.json().await?))
    };

    let (status, link) = shorten_as(&t, &target, Some("alice-token")).await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(link["status"], "pending_approval");
    assert_eq!(
        link["mirrors"].as_array().unwrap().len(),
        0,
        "nothing fanned out yet"
    );
    let id = link["id"].as_str().unwrap();

    let early = client().get(t.url.join(id)?).send().await?;
    assert_eq!(early.status(), StatusCode::TOO_EARLY);
    assert!(
        early
            .text()
            .await?
            .contains("Change Advisory Board approval (0 of 2)")
    );

    assert_eq!(
        approve(id, "alice-token").await?.0,
        StatusCode::FORBIDDEN,
        "not an approver"
    );
    let (status, body) = approve(id, "bob-token").await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["cab"]["approvals"], 1);
    assert_eq!(
        approve(id, "bob-token").await?.0,
        StatusCode::CONFLICT,
        "one vote each"
    );

    let (status, body) = approve(id, "carol-token").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "active");
    assert_eq!(body["mirrors"].as_array().unwrap().len(), 1);
    assert_eq!(
        client().get(t.url.join(id)?).send().await?.status(),
        StatusCode::FOUND
    );
    assert_eq!(approve(id, "carol-token").await?.0, StatusCode::CONFLICT);

    // Separation of duties.
    let (_, own) = shorten_as(&t, &format!("{target}?again"), Some("mallory-token")).await?;
    let (status, body) = approve(own["id"].as_str().unwrap(), "mallory-token").await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("separation of duties")
    );
    Ok(())
}

#[test]
fn the_cab_needs_enough_approvers_to_ever_approve_anything() {
    let enterprise = Enterprise {
        api_keys: keys(&["alice:requester:alice-token", "bob:approver:bob-token"]),
        cab_approvals: 2,
        ..Enterprise::default()
    };
    let err = enterprise.validate(&[]).unwrap_err().to_string();
    assert!(err.contains("needs 2 distinct approvers"), "{err}");
}

// --- Quorum --------------------------------------------------------------------------------

#[tokio::test]
async fn below_quorum_a_tier_fails_closed() -> Result<()> {
    let target = destination().await?;
    let mut upstreams = Vec::new();
    for i in 0..3 {
        upstreams.push(rail(
            &tier(&format!("leaf-{i}"), vec![], Enterprise::default()).await?,
        ));
    }
    let t = tier(
        "edge",
        upstreams.clone(),
        Enterprise {
            quorum: Quorum::Majority,
            ..Enterprise::default()
        },
    )
    .await?;
    let resp = shorten(&t, &target).await?;
    assert_eq!(
        resp["quorum"],
        json!({ "policy": "majority", "required": 2, "healthy": 3, "met": true })
    );
    let id = resp["id"].as_str().unwrap();
    let evict = |n: usize| -> Result<()> {
        for upstream in upstreams.iter().take(n) {
            t.state.store.record_check(
                id,
                &upstream.to_string(),
                &CheckOutcome {
                    healthy: false,
                    latency_ms: None,
                    error: Some("hijacked".into()),
                    checked_at: 1,
                },
            )?;
        }
        Ok(())
    };

    evict(1)?;
    assert_eq!(
        client().get(t.url.join(id)?).send().await?.status(),
        StatusCode::FOUND
    );

    evict(2)?;
    let refused = client().get(t.url.join(id)?).send().await?;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.headers()["retry-after"], "3600");
    let body: Value = refused.json().await?;
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("quorum not met: 1 of 3 mirrors healthy, 2 required"),
        "{body}"
    );
    Ok(())
}

// --- Erasure -------------------------------------------------------------------------------

#[tokio::test]
async fn erasure_cascades_through_rail_tiers_but_not_vendors() -> Result<()> {
    let target = destination().await?;
    let leaf = tier("leaf", vec![], Enterprise::default()).await?;
    let mid = tier("mid", vec![rail(&leaf)], Enterprise::default()).await?;
    let top = tier("top", vec![rail(&mid)], Enterprise::default()).await?;
    let id = shorten(&top, &target).await?["id"]
        .as_str()
        .unwrap()
        .to_owned();
    top.state.store.insert(&Link {
        id: "legacy".into(),
        target: format!("{target}?legacy"),
        mirrors: vec![
            Mirror::new("is.gd", "https://is.gd/xxxxxx"),
            Mirror::new("bitly", "https://bit.ly/xxxxxx"),
        ],
        ..Link::default()
    })?;

    let erase = async |id: &str| -> Result<Value> {
        Ok(client()
            .delete(top.url.join(&format!("api/links/{id}"))?)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    };

    let report = erase(&id).await?;
    assert_eq!(report["vendors"][0]["erased"], true, "{report:#}");
    assert_eq!(
        report["vendors"][0]["cascade"]["vendors"][0]["erased"], true,
        "{report:#}"
    );
    assert!(
        report["audit_log"]
            .as_str()
            .unwrap()
            .contains("evidence tampering")
    );
    for t in [&top, &mid, &leaf] {
        let (_, links) = get_json(t.url.join("api/links")?, None).await?;
        assert!(
            links
                .as_array()
                .unwrap()
                .iter()
                .all(|l| l["id"] == "legacy"),
            "{} still holds {links}",
            t.state.config.name
        );
    }
    assert_eq!(
        client().get(top.url.join(&id)?).send().await?.status(),
        StatusCode::NOT_FOUND
    );

    let report = erase("legacy").await?;
    let vendors = report["vendors"].as_array().unwrap();
    assert!(vendors.iter().all(|v| v["erased"] == false));
    assert!(
        vendors[1]["detail"]
            .as_str()
            .unwrap()
            .contains("anonymous vendor"),
        "{report:#}"
    );
    assert!(
        vendors[0]["detail"]
            .as_str()
            .unwrap()
            .contains("deletion API"),
        "{report:#}"
    );

    let (_, log) = get_json(top.url.join("api/audit")?, None).await?;
    let erased = log["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "link.erased")
        .count();
    assert_eq!(erased, 2);
    Ok(())
}

// --- Readiness and shutdown ----------------------------------------------------------------

#[tokio::test]
async fn readiness_tracks_the_database_and_the_sweep() -> Result<()> {
    let t = tier("edge", vec![], Enterprise::default()).await?;
    let (status, body) = get_json(t.url.join("readyz")?, None).await?;
    assert_eq!(
        (status, &body["sweep"]),
        (StatusCode::OK, &json!("pending"))
    );

    check_all(&t.state).await?;
    let (status, body) = get_json(t.url.join("readyz")?, None).await?;
    assert_eq!((status, &body["sweep"]), (StatusCode::OK, &json!("ok")));

    t.state.last_sweep.store(1, Ordering::Relaxed);
    let (status, body) = get_json(t.url.join("readyz")?, None).await?;
    assert_eq!(
        (status, &body["sweep"]),
        (StatusCode::SERVICE_UNAVAILABLE, &json!("stalled"))
    );
    Ok(())
}

#[tokio::test]
async fn shuts_down_gracefully() -> Result<()> {
    let (listener, url) = bind().await?;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let config = Config {
        name: "short-lived".into(),
        public_url: url.clone(),
        upstreams: vec![],
        strategy: Strategy::RoundRobin,
        health_interval: Duration::from_secs(3600),
        allow_private_targets: true,
        credentials: Credentials::default(),
        enterprise: Enterprise::default(),
    };
    let server = tokio::spawn(rail::serve_until(
        config,
        Store::open(":memory:")?,
        listener,
        async {
            let _ = rx.await;
        },
    ));
    assert_eq!(
        reqwest::get(url.join("healthz")?).await?.text().await?,
        "ok"
    );
    tx.send(()).ok().context("server already gone")?;
    tokio::time::timeout(Duration::from_secs(5), server).await???;
    Ok(())
}
