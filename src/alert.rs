//! Incident alerting: page someone when a vendor stops redirecting.
//!
//! Events use the PagerDuty Events API v2 format, so `--pagerduty-routing-key` alone pages
//! PagerDuty, and `--alert-webhook` sends the same payload anywhere else (Opsgenie and most
//! incident tools accept it, or put a relay in front). An eviction triggers an incident keyed by
//! tier, link and vendor; recovery resolves the same incident.

use serde_json::{Value, json};
use tracing::warn;
use url::Url;

use crate::metrics::Metrics;

pub const PAGERDUTY_EVENTS: &str = "https://events.pagerduty.com/v2/enqueue";

#[derive(Debug, Clone, Default)]
pub struct AlertConfig {
    pub webhook: Option<Url>,
    pub routing_key: Option<String>,
}

impl AlertConfig {
    /// Where events go: the webhook if set, else PagerDuty if a routing key is set.
    pub fn endpoint(&self) -> Option<Url> {
        self.webhook.clone().or_else(|| {
            self.routing_key
                .as_ref()
                .and_then(|_| Url::parse(PAGERDUTY_EVENTS).ok())
        })
    }
}

#[derive(Debug)]
pub enum MirrorEvent<'a> {
    Evicted {
        error: &'a str,
        /// This was the link's last healthy mirror: it now serves in Degraded Mode.
        degraded: bool,
    },
    Recovered,
}

pub struct Incident<'a> {
    pub instance: &'a str,
    pub link_id: &'a str,
    pub target: &'a str,
    pub upstream: &'a str,
    pub short_url: &'a str,
}

/// The Events v2 body for `event` on `incident`.
pub fn payload(config: &AlertConfig, incident: &Incident<'_>, event: &MirrorEvent<'_>) -> Value {
    let dedup_key = format!(
        "rail:{}:{}:{}",
        incident.instance, incident.link_id, incident.upstream
    );
    let routing_key = config.routing_key.as_deref().unwrap_or_default();
    match event {
        MirrorEvent::Evicted { error, degraded } => json!({
            "routing_key": routing_key,
            "event_action": "trigger",
            "dedup_key": dedup_key,
            "payload": {
                "summary": if *degraded {
                    format!(
                        "[{}] Link {} is in Degraded Mode: {} was its last healthy mirror ({error})",
                        incident.instance, incident.link_id, incident.upstream
                    )
                } else {
                    format!(
                        "[{}] Mirror {} of link {} evicted: {error}",
                        incident.instance, incident.upstream, incident.link_id
                    )
                },
                "source": incident.instance,
                "severity": if *degraded { "critical" } else { "error" },
                "component": incident.upstream,
                "group": incident.link_id,
                "class": "mirror-eviction",
                "custom_details": {
                    "short_url": incident.short_url,
                    "destination": incident.target,
                    "error": error,
                    "runbook": "Wait for the vendor to come back. There is nothing else you can do.",
                },
            },
        }),
        MirrorEvent::Recovered => json!({
            "routing_key": routing_key,
            "event_action": "resolve",
            "dedup_key": dedup_key,
        }),
    }
}

/// Send `event` in the background. Failures are logged and counted, never retried: if the
/// incident tool is down too, that is a separate incident.
pub fn send(
    client: &reqwest::Client,
    config: &AlertConfig,
    metrics: &std::sync::Arc<Metrics>,
    incident: &Incident<'_>,
    event: &MirrorEvent<'_>,
) {
    let Some(endpoint) = config.endpoint() else {
        return;
    };
    let body = payload(config, incident, event);
    let action = if matches!(event, MirrorEvent::Recovered) {
        "resolve"
    } else {
        "trigger"
    };
    let client = client.clone();
    let metrics = std::sync::Arc::clone(metrics);
    tokio::spawn(async move {
        let sent = client.post(endpoint.clone()).json(&body).send().await;
        let ok = match sent.map(reqwest::Response::error_for_status) {
            Ok(Ok(_)) => true,
            Ok(Err(e)) | Err(e) => {
                warn!("alert to {endpoint} failed: {e}");
                false
            }
        };
        metrics.inc(
            "rail_alerts_total",
            &[
                ("action", action),
                ("result", if ok { "sent" } else { "failed" }),
            ],
        );
    });
}
