//! Prometheus metrics, in the text exposition format, without a metrics framework.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{Mutex, PoisonError},
};

type Labels = Vec<(&'static str, String)>;

/// Sweep and vendor latencies span milliseconds (loopback) to a minute (the trace timeout).
const BUCKETS: [f64; 12] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 60.0,
];

/// Every metric RAIL exports: name, type, help.
const FAMILIES: &[(&str, &str, &str)] = &[
    ("rail_info", "gauge", "Static information about this tier."),
    ("rail_links", "gauge", "Links held by this tier, by status."),
    (
        "rail_mirrors",
        "gauge",
        "Mirrors held by this tier, by upstream and health.",
    ),
    (
        "rail_redirects_total",
        "counter",
        "Redirects served, by the upstream whose mirror was picked (\"none\" in Degraded Mode).",
    ),
    (
        "rail_degraded_redirects_total",
        "counter",
        "Redirects served straight to the destination because no mirror was healthy.",
    ),
    (
        "rail_quorum_refusals_total",
        "counter",
        "Redirects refused with 503 because fewer mirrors were healthy than the quorum requires.",
    ),
    (
        "rail_cab_holds_total",
        "counter",
        "Visits to links still awaiting Change Advisory Board approval (answered 425 Too Early).",
    ),
    (
        "rail_mints_total",
        "counter",
        "Links minted at upstream vendors, by upstream and result.",
    ),
    (
        "rail_mint_duration_seconds",
        "histogram",
        "Time an upstream vendor took to mint a link.",
    ),
    (
        "rail_evictions_total",
        "counter",
        "Mirrors evicted by a verification sweep, by upstream.",
    ),
    (
        "rail_recoveries_total",
        "counter",
        "Evicted mirrors that passed verification again, by upstream.",
    ),
    (
        "rail_sweep_duration_seconds",
        "histogram",
        "Duration of a full verification sweep.",
    ),
    (
        "rail_last_sweep_timestamp_seconds",
        "gauge",
        "Unix time the last verification sweep finished.",
    ),
    (
        "rail_mirror_headroom",
        "gauge",
        "Redirects left before ERR_TOO_MANY_REDIRECTS when a visitor starts at this tier and takes this mirror.",
    ),
    (
        "rail_alerts_total",
        "counter",
        "Incident webhooks sent, by event action and result.",
    ),
    (
        "rail_audit_events_total",
        "counter",
        "Events appended to the tamper-evident audit log, by kind.",
    ),
    (
        "rail_access_denied_total",
        "counter",
        "Requests refused by RBAC, by required role.",
    ),
    (
        "rail_jurisdiction_exclusions_total",
        "counter",
        "Upstreams excluded from a fan-out for reaching outside the configured jurisdiction.",
    ),
];

#[derive(Debug, Clone, Default)]
struct Histogram {
    buckets: [u64; BUCKETS.len()],
    count: u64,
    sum: f64,
}

#[derive(Debug, Default)]
struct Inner {
    values: BTreeMap<(&'static str, Labels), f64>,
    histograms: BTreeMap<(&'static str, Labels), Histogram>,
}

#[derive(Debug, Default)]
pub struct Metrics {
    inner: Mutex<Inner>,
}

fn labels(pairs: &[(&'static str, &str)]) -> Labels {
    pairs.iter().map(|&(k, v)| (k, v.to_owned())).collect()
}

fn escape(v: &str) -> String {
    v.replace('\\', r"\\")
        .replace('"', r#"\""#)
        .replace('\n', r"\n")
}

fn render_labels(labels: &[(&'static str, String)], extra: Option<(&str, &str)>) -> String {
    let mut parts: Vec<String> = labels
        .iter()
        .map(|(k, v)| format!("{k}=\"{}\"", escape(v)))
        .collect();
    if let Some((k, v)) = extra {
        parts.push(format!("{k}=\"{v}\""));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("{{{}}}", parts.join(","))
    }
}

impl Metrics {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn inc(&self, name: &'static str, pairs: &[(&'static str, &str)]) {
        *self
            .inner()
            .values
            .entry((name, labels(pairs)))
            .or_default() += 1.0;
    }

    pub fn set(&self, name: &'static str, pairs: &[(&'static str, &str)], value: f64) {
        self.inner().values.insert((name, labels(pairs)), value);
    }

    /// Drop every series of `name` (for gauges recomputed from scratch).
    pub fn clear(&self, name: &'static str) {
        self.inner().values.retain(|(n, _), _| *n != name);
    }

    /// Drop the series of `name` whose `label` equals `value`.
    pub fn remove(&self, name: &'static str, label: &str, value: &str) {
        self.inner()
            .values
            .retain(|(n, l), _| *n != name || !l.iter().any(|(k, v)| *k == label && v == value));
    }

    /// Drop the one series of `name` with exactly these labels.
    pub fn remove_series(&self, name: &'static str, pairs: &[(&'static str, &str)]) {
        self.inner().values.remove(&(name, labels(pairs)));
    }

    pub fn observe(&self, name: &'static str, pairs: &[(&'static str, &str)], seconds: f64) {
        let mut inner = self.inner();
        let h = inner.histograms.entry((name, labels(pairs))).or_default();
        h.count += 1;
        h.sum += seconds;
        for (bucket, le) in h.buckets.iter_mut().zip(BUCKETS) {
            if seconds <= le {
                *bucket += 1;
            }
        }
    }

    pub fn render(&self) -> String {
        let inner = self.inner();
        let mut out = String::new();
        for &(family, kind, help) in FAMILIES {
            let _ = writeln!(out, "# HELP {family} {help}\n# TYPE {family} {kind}");
            for ((_, l), v) in inner
                .values
                .range((family, Vec::new())..)
                .take_while(|((n, _), _)| *n == family)
            {
                let _ = writeln!(out, "{family}{} {v}", render_labels(l, None));
            }
            for ((_, l), h) in inner
                .histograms
                .range((family, Vec::new())..)
                .take_while(|((n, _), _)| *n == family)
            {
                for (count, le) in h.buckets.iter().zip(BUCKETS) {
                    let _ = writeln!(
                        out,
                        "{family}_bucket{} {count}",
                        render_labels(l, Some(("le", &le.to_string())))
                    );
                }
                let _ = writeln!(
                    out,
                    "{family}_bucket{} {}",
                    render_labels(l, Some(("le", "+Inf"))),
                    h.count
                );
                let _ = writeln!(out, "{family}_sum{} {}", render_labels(l, None), h.sum);
                let _ = writeln!(out, "{family}_count{} {}", render_labels(l, None), h.count);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_the_exposition_format() {
        let m = Metrics::default();
        m.inc("rail_redirects_total", &[("upstream", "is.gd")]);
        m.inc("rail_redirects_total", &[("upstream", "is.gd")]);
        m.inc("rail_redirects_total", &[("upstream", "say \"hi\"")]);
        m.observe("rail_sweep_duration_seconds", &[], 0.3);
        let text = m.render();
        assert!(
            text.contains("rail_redirects_total{upstream=\"is.gd\"} 2\n"),
            "{text}"
        );
        assert!(
            text.contains(r#"rail_redirects_total{upstream="say \"hi\""} 1"#),
            "{text}"
        );
        assert!(
            text.contains("rail_sweep_duration_seconds_bucket{le=\"0.25\"} 0\n"),
            "{text}"
        );
        assert!(
            text.contains("rail_sweep_duration_seconds_bucket{le=\"0.5\"} 1\n"),
            "{text}"
        );
        assert!(
            text.contains("rail_sweep_duration_seconds_count 1\n"),
            "{text}"
        );
        assert!(text.contains("# TYPE rail_mirror_headroom gauge"));
    }
}
