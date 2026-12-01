//! Walk a redirect chain hop by hop, the way a browser would, minus the patience.

use std::time::Instant;

use anyhow::Result;
use percent_encoding::percent_decode_str;
use reqwest::{Client, header::LOCATION};
use serde::Serialize;
use url::Url;

use crate::otel::{SpanContext, SpanKind, TRACEPARENT, Tracer};

/// Chrome and Firefox both give up after 20 redirects. This is RAIL's hard depth limit.
pub const BROWSER_REDIRECT_LIMIT: usize = 20;

#[derive(Debug, Clone, Serialize)]
pub struct Hop {
    pub url: String,
    /// HTTP status, or `None` if the request itself failed.
    pub status: Option<u16>,
    pub latency_ms: u64,
    /// The RAIL instance that answered, if it was one.
    pub instance: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Trace {
    pub hops: Vec<Hop>,
    pub redirects: usize,
    /// Redirects left before a browser bails with ERR_TOO_MANY_REDIRECTS. Negative means it already did.
    pub headroom: i64,
    pub gave_up: bool,
    /// The chain reached the URL we were looking for, so the trace stopped without fetching it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reached: bool,
}

impl Trace {
    pub fn final_url(&self) -> Option<&str> {
        self.hops.last().map(|h| h.url.as_str())
    }

    /// Whether the chain passes through `target` at any point.
    pub fn visits(&self, target: &str) -> bool {
        Url::parse(target).is_ok_and(|target| {
            self.hops
                .iter()
                .any(|hop| Url::parse(&hop.url).is_ok_and(|u| same_resource(&u, &target)))
        })
    }

    /// Latency of the first hop: how fast this particular mirror answers.
    pub fn first_hop_ms(&self) -> Option<u64> {
        self.hops.first().map(|h| h.latency_ms)
    }
}

/// Whether two URLs name the same resource as far as a redirect chain is concerned: fragments
/// never reach the server, and `%7e` vs `%7E` vs `~` is a vendor's re-encoding, not a new page.
pub fn same_resource(a: &Url, b: &Url) -> bool {
    fn key(u: &Url) -> (String, Option<String>, Option<u16>, String, Option<String>) {
        let decode = |s: &str| percent_decode_str(s).decode_utf8_lossy().into_owned();
        (
            u.scheme().to_owned(),
            u.host_str().map(str::to_ascii_lowercase),
            u.port_or_known_default(),
            decode(u.path()),
            u.query().map(decode),
        )
    }
    key(a) == key(b)
}

/// Follow redirects from `start` until something answers without one, or until one past the
/// browser limit. `client` must not follow redirects itself.
pub async fn trace(client: &Client, start: &str) -> Result<Trace> {
    trace_until(client, start, None, None).await
}

/// Like [`trace`], but stop as soon as the chain reaches `stop`, without requesting it. The
/// health checker uses this so it never fetches (or depends on the behavior of) the target.
///
/// With `traced`, every hop is recorded as a client span under the given parent and carries a
/// `traceparent` header, so each RAIL tier on the way joins the trace.
pub async fn trace_until(
    client: &Client,
    start: &str,
    stop: Option<&Url>,
    traced: Option<(&Tracer, &SpanContext)>,
) -> Result<Trace> {
    let mut current = Url::parse(start)?;
    let mut hops = Vec::new();
    let mut redirects = 0;
    let mut reached = false;

    loop {
        if redirects > 0 && stop.is_some_and(|stop| same_resource(&current, stop)) {
            hops.push(Hop {
                url: current.into(),
                status: None,
                latency_ms: 0,
                instance: None,
                error: None,
            });
            reached = true;
            break;
        }
        let mut span = traced.map(|(tracer, parent)| {
            let mut span = tracer.child(
                format!("GET {}", current.host_str().unwrap_or("?")),
                SpanKind::Client,
                parent,
            );
            span.set("url.full", current.as_str());
            span.set("rail.hop", redirects);
            span
        });
        let mut request = client.get(current.clone());
        if let Some(span) = &span {
            request = request.header(TRACEPARENT, span.context().traceparent());
        }
        let started = Instant::now();
        let response = request.send().await;
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let response = match response {
            Ok(r) => r,
            Err(e) => {
                if let Some(span) = span.as_mut() {
                    span.error(e.to_string());
                }
                hops.push(Hop {
                    url: current.into(),
                    status: None,
                    latency_ms,
                    instance: None,
                    error: Some(e.to_string()),
                });
                break;
            }
        };

        let status = response.status();
        // Lossy, not `to_str`: servers do send raw UTF-8 in Location (`/café`), browsers follow
        // it, and `Url::join` percent-encodes it the same way they do.
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        };
        let location = status
            .is_redirection()
            .then(|| header(LOCATION.as_str()))
            .flatten();
        let instance = header("x-rail-instance");
        if let Some(span) = span.as_mut() {
            span.set("http.response.status_code", status.as_u16());
            if let Some(instance) = &instance {
                span.set("rail.instance", instance.as_str());
            }
        }
        drop(span);
        hops.push(Hop {
            url: current.to_string(),
            status: Some(status.as_u16()),
            latency_ms,
            instance,
            error: None,
        });

        let Some(location) = location else { break };
        redirects += 1;
        if redirects > BROWSER_REDIRECT_LIMIT {
            break;
        }
        match current.join(&location) {
            Ok(next) => current = next,
            Err(e) => {
                hops.push(Hop {
                    url: location,
                    status: None,
                    latency_ms: 0,
                    instance: None,
                    error: Some(format!("unparseable Location: {e}")),
                });
                break;
            }
        }
    }

    let gave_up = redirects > BROWSER_REDIRECT_LIMIT;
    Ok(Trace {
        hops,
        redirects,
        headroom: BROWSER_REDIRECT_LIMIT as i64 - redirects as i64,
        gave_up,
        reached,
    })
}
