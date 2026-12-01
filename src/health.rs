//! Periodically walk every mirror's redirect chain and evict the ones that stopped
//! pointing at the target. Each nested layer does this independently, so a deep enough
//! tower politely DDoSes is.gd.

use std::{sync::atomic::Ordering, time::Duration};

use anyhow::{Result, anyhow};
use futures_util::{StreamExt, stream};
use serde_json::json;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use tracing::{info, warn};

use crate::{
    alert::{self, Incident, MirrorEvent},
    now,
    otel::{SpanContext, SpanKind},
    server::AppState,
    store::{CheckOutcome, Link, Mirror},
    trace::{BROWSER_REDIRECT_LIMIT, trace_until},
};
use url::Url;

pub async fn run(state: std::sync::Arc<AppState>) {
    let mut tick = interval(state.config.health_interval);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if let Err(e) = check_all(&state).await {
            warn!("health sweep failed: {e:#}");
        }
    }
}

/// How many mirrors are traced at once during a sweep.
const CONCURRENCY: usize = 8;
/// Upper bound on one mirror's trace: 21 hops at the client's 10 s timeout would be minutes.
const TRACE_TIMEOUT: Duration = Duration::from_secs(60);

struct Checked<'a> {
    link: &'a Link,
    mirror: &'a Mirror,
    outcome: CheckOutcome,
    /// Redirects from this tier to the target through this mirror, when it got there.
    redirects: Option<usize>,
}

/// Check every mirror of every link once. One mirror's failure (or a database error recording
/// it) never stops the rest of the sweep.
pub async fn check_all(state: &AppState) -> Result<()> {
    let started = Instant::now();
    let sweep_ctx = SpanContext::root(state.tracer.enabled());
    let mut sweep = state
        .tracer
        .span("health.sweep", SpanKind::Internal, sweep_ctx, None);
    sweep.set("rail.instance", state.config.name.as_str());

    let links = state.store.all()?;
    // Collected rather than lazy: a borrowed iterator chain in a spawned future trips the
    // compiler's `Send` inference.
    let checks: Vec<(usize, usize)> = links
        .iter()
        .enumerate()
        .flat_map(|(l, link)| (0..link.mirrors.len()).map(move |m| (l, m)))
        .collect();
    sweep.set("rail.mirrors", checks.len());
    let links_ref = &links;
    let outcomes: Vec<(usize, usize, CheckOutcome, Option<usize>)> = stream::iter(checks)
        .map(|(l, m)| async move {
            let link = &links_ref[l];
            let (outcome, redirects) = check(state, &sweep_ctx, link, &link.mirrors[m]).await;
            (l, m, outcome, redirects)
        })
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await;
    let results: Vec<Checked<'_>> = outcomes
        .into_iter()
        .map(|(l, m, outcome, redirects)| Checked {
            link: &links[l],
            mirror: &links[l].mirrors[m],
            outcome,
            redirects,
        })
        .collect();

    let mut evictions = 0;
    for checked in &results {
        record(state, &sweep_ctx, checked, &results);
        if checked.mirror.healthy && !checked.outcome.healthy {
            evictions += 1;
        }
    }

    sweep.set("rail.evictions", evictions);
    let elapsed = started.elapsed().as_secs_f64();
    state
        .metrics
        .observe("rail_sweep_duration_seconds", &[], elapsed);
    let finished = now();
    state
        .metrics
        .set("rail_last_sweep_timestamp_seconds", &[], finished as f64);
    state.last_sweep.store(finished, Ordering::Relaxed);
    Ok(())
}

/// Persist one result and react to a change in health: log, count, page, audit.
fn record(state: &AppState, sweep: &SpanContext, c: &Checked<'_>, all: &[Checked<'_>]) {
    let (link, mirror, outcome) = (c.link, c.mirror, &c.outcome);
    let upstream = mirror.upstream.as_str();
    let incident = Incident {
        instance: &state.config.name,
        link_id: &link.id,
        target: &link.target,
        upstream,
        short_url: &mirror.short_url,
    };
    let transition = match (mirror.healthy, outcome.healthy) {
        (true, false) => {
            let error = outcome.error.as_deref().unwrap_or("unknown");
            warn!(link = link.id, upstream, "mirror evicted: {error}");
            state
                .metrics
                .inc("rail_evictions_total", &[("upstream", upstream)]);
            // Degraded if no mirror of this link is still healthy after this sweep.
            let degraded = !all
                .iter()
                .any(|other| other.link.id == link.id && other.outcome.healthy);
            let event = MirrorEvent::Evicted { error, degraded };
            alert::send(
                &state.client,
                &state.config.enterprise.alerts,
                &state.metrics,
                &incident,
                &event,
            );
            Some((
                "mirror.evicted",
                json!({ "upstream": upstream, "error": error, "degraded": degraded }),
            ))
        }
        (false, true) => {
            info!(link = link.id, upstream, "mirror recovered");
            state
                .metrics
                .inc("rail_recoveries_total", &[("upstream", upstream)]);
            alert::send(
                &state.client,
                &state.config.enterprise.alerts,
                &state.metrics,
                &incident,
                &MirrorEvent::Recovered,
            );
            Some(("mirror.recovered", json!({ "upstream": upstream })))
        }
        _ => None,
    };
    if let Some((kind, detail)) = transition
        && let Err(e) = state.audit(sweep, kind, "health-sweep", Some(&link.id), &detail)
    {
        warn!(link = link.id, upstream, "could not audit {kind}: {e:#}");
    }

    let labels = [("link", link.id.as_str()), ("upstream", upstream)];
    match c.redirects {
        Some(redirects) if outcome.healthy => {
            // One redirect for this tier, then the mirror's own chain.
            let headroom = BROWSER_REDIRECT_LIMIT as f64 - 1.0 - redirects as f64;
            state.metrics.set("rail_mirror_headroom", &labels, headroom);
        }
        _ => state.metrics.remove_series("rail_mirror_headroom", &labels),
    }

    if let Err(e) = state.store.record_check(&link.id, upstream, outcome) {
        warn!(link = link.id, upstream, "could not record check: {e:#}");
    }
}

async fn check(
    state: &AppState,
    sweep: &SpanContext,
    link: &Link,
    mirror: &Mirror,
) -> (CheckOutcome, Option<usize>) {
    let target = link.target.as_str();
    let mut span = state.tracer.child(
        format!("verify {}", mirror.upstream),
        SpanKind::Internal,
        sweep,
    );
    span.set("rail.link", link.id.as_str());
    span.set("rail.upstream", mirror.upstream.as_str());
    let ctx = span.context();

    let stop = Url::parse(target).ok();
    let traced = timeout(
        TRACE_TIMEOUT,
        trace_until(
            &state.client,
            &mirror.short_url,
            stop.as_ref(),
            Some((&state.tracer, &ctx)),
        ),
    )
    .await
    .unwrap_or_else(|_| Err(anyhow!("trace took longer than {TRACE_TIMEOUT:?}")));
    let mut redirects = None;
    let (healthy, latency_ms, error) = match traced {
        // Reaching the target is all a mirror has to do; what the target does next is not its fault.
        Ok(t) if t.reached || t.visits(target) => {
            redirects = Some(t.redirects);
            (true, t.first_hop_ms(), None)
        }
        Ok(t) if t.gave_up => (
            false,
            t.first_hop_ms(),
            Some("redirect chain exceeds the browser limit".into()),
        ),
        Ok(t) if t.redirects == 0 && t.hops.last().is_some_and(|h| h.error.is_some()) => (
            false,
            None,
            Some(format!(
                "unreachable: {}",
                t.hops
                    .last()
                    .and_then(|h| h.error.as_deref())
                    .unwrap_or("unknown")
            )),
        ),
        Ok(t) if t.redirects == 0 => (
            false,
            t.first_hop_ms(),
            Some(format!(
                "answered {} instead of redirecting (interstitial page? expired?)",
                t.hops
                    .last()
                    .and_then(|h| h.status)
                    .map_or_else(|| "nothing".into(), |s| s.to_string())
            )),
        ),
        Ok(t) => (
            false,
            t.first_hop_ms(),
            Some(format!(
                "chain ended at {} without reaching the target (hijacked?)",
                t.final_url().unwrap_or("nowhere")
            )),
        ),
        Err(e) => (false, None, Some(format!("{e:#}"))),
    };
    span.set("rail.healthy", healthy);
    if let Some(error) = &error {
        span.error(error.as_str());
    }
    (
        CheckOutcome {
            healthy,
            latency_ms,
            error,
            checked_at: now(),
        },
        redirects,
    )
}
