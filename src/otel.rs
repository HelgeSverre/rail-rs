//! W3C Trace Context propagation and a small OTLP/HTTP (JSON) span exporter.
//!
//! A click on a short link becomes one distributed trace across every RAIL tier it passes
//! through. Between tiers the context travels in the `traceparent` header (shorten fan-out,
//! health checks, `rail trace`) or, for browsers, in a `traceparent` query parameter that a tier
//! appends to the `Location` of a redirect to another RAIL tier. Third-party vendors ignore both.

use std::{
    fmt::Write as _,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tracing::warn;
use url::Url;

pub const TRACEPARENT: &str = "traceparent";

/// One span's identity, as carried by a `traceparent` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpanContext {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    /// The W3C `sampled` flag: whether anyone along the chain is recording this trace.
    pub sampled: bool,
}

fn random_nonzero<const N: usize>() -> [u8; N] {
    loop {
        let bytes: [u8; N] = rand::random();
        if bytes.iter().any(|&b| b != 0) {
            return bytes;
        }
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

impl SpanContext {
    /// The first span of a new trace.
    pub fn root(sampled: bool) -> Self {
        Self {
            trace_id: random_nonzero(),
            span_id: random_nonzero(),
            sampled,
        }
    }

    /// A new span in the same trace.
    #[must_use]
    pub fn child(&self) -> Self {
        Self {
            span_id: random_nonzero(),
            ..*self
        }
    }

    /// Parse a version-00 `traceparent`. Anything malformed is ignored, as the spec requires.
    pub fn parse(traceparent: &str) -> Option<Self> {
        let mut parts = traceparent.trim().split('-');
        let (version, trace, span, flags) =
            (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        if version == "ff"
            || unhex::<1>(version).is_none()
            || (version == "00" && parts.next().is_some())
        {
            return None;
        }
        let trace_id = unhex::<16>(trace).filter(|t| t.iter().any(|&b| b != 0))?;
        let span_id = unhex::<8>(span).filter(|s| s.iter().any(|&b| b != 0))?;
        let [flags] = unhex::<1>(flags)?;
        Some(Self {
            trace_id,
            span_id,
            sampled: flags & 1 == 1,
        })
    }

    pub fn traceparent(&self) -> String {
        format!(
            "00-{}-{}-{:02x}",
            hex(&self.trace_id),
            hex(&self.span_id),
            u8::from(self.sampled)
        )
    }

    pub fn trace_id_hex(&self) -> String {
        hex(&self.trace_id)
    }
}

/// `url` with `traceparent` set as a query parameter, replacing any one already there.
pub fn with_traceparent(url: &str, ctx: &SpanContext) -> String {
    let Ok(mut parsed) = Url::parse(url) else {
        return url.to_owned();
    };
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| k != TRACEPARENT)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    parsed
        .query_pairs_mut()
        .clear()
        .extend_pairs(kept)
        .append_pair(TRACEPARENT, &ctx.traceparent());
    parsed.into()
}

#[derive(Debug, Clone, Copy)]
pub enum SpanKind {
    Internal = 1,
    Server = 2,
    Client = 3,
}

#[derive(Debug)]
struct SpanData {
    ctx: SpanContext,
    parent: Option<[u8; 8]>,
    name: String,
    kind: SpanKind,
    start: SystemTime,
    end: SystemTime,
    attributes: Vec<(String, Value)>,
    error: Option<String>,
}

/// Records spans and ships them to an OTLP/HTTP collector, or does nothing when no collector is
/// configured. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct Tracer {
    tx: Option<mpsc::UnboundedSender<SpanData>>,
}

impl Tracer {
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Export to `endpoint` (an OTLP/HTTP base URL, e.g. `http://jaeger:4318`) as `service`.
    /// Must be called inside a Tokio runtime.
    pub fn otlp(endpoint: &Url, service: &str, instance_id: &str) -> anyhow::Result<Self> {
        let endpoint = endpoint.join("v1/traces")?;
        let resource = json!({
            "attributes": [
                attr("service.name", json!(service)),
                attr("service.instance.id", json!(instance_id)),
                attr("service.version", json!(env!("CARGO_PKG_VERSION"))),
                attr("rail.category", json!("Link Resilience Platform")),
            ]
        });
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(export_loop(rx, endpoint, resource));
        Ok(Self { tx: Some(tx) })
    }

    pub fn enabled(&self) -> bool {
        self.tx.is_some()
    }

    /// Start a span as `ctx`, the child of `parent`. Ends (and exports) when dropped.
    pub fn span(
        &self,
        name: impl Into<String>,
        kind: SpanKind,
        ctx: SpanContext,
        parent: Option<&SpanContext>,
    ) -> Span {
        Span {
            tx: self.tx.clone().filter(|_| ctx.sampled),
            data: Some(SpanData {
                ctx,
                parent: parent.map(|p| p.span_id),
                name: name.into(),
                kind,
                start: SystemTime::now(),
                end: SystemTime::now(),
                attributes: Vec::new(),
                error: None,
            }),
        }
    }

    /// Start a child span of `parent`.
    pub fn child(&self, name: impl Into<String>, kind: SpanKind, parent: &SpanContext) -> Span {
        self.span(name, kind, parent.child(), Some(parent))
    }
}

/// A span being recorded. Exported when dropped.
#[derive(Debug)]
pub struct Span {
    tx: Option<mpsc::UnboundedSender<SpanData>>,
    data: Option<SpanData>,
}

impl Span {
    pub fn context(&self) -> SpanContext {
        self.data
            .as_ref()
            .map_or(SpanContext::root(false), |d| d.ctx)
    }

    pub fn set(&mut self, key: impl Into<String>, value: impl Into<Value>) {
        if let Some(d) = self.data.as_mut() {
            d.attributes.push((key.into(), value.into()));
        }
    }

    pub fn error(&mut self, message: impl Into<String>) {
        if let Some(d) = self.data.as_mut() {
            d.error = Some(message.into());
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let (Some(tx), Some(mut data)) = (self.tx.take(), self.data.take()) {
            data.end = SystemTime::now();
            let _ = tx.send(data);
        }
    }
}

fn attr(key: &str, value: Value) -> Value {
    let value = match value {
        Value::Bool(b) => json!({ "boolValue": b }),
        // OTLP/JSON encodes 64-bit integers as strings.
        Value::Number(n) if n.is_i64() || n.is_u64() => json!({ "intValue": n.to_string() }),
        Value::Number(n) => json!({ "doubleValue": n }),
        Value::String(s) => json!({ "stringValue": s }),
        other => json!({ "stringValue": other.to_string() }),
    };
    json!({ "key": key, "value": value })
}

fn nanos(t: SystemTime) -> String {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
        .to_string()
}

fn encode(span: SpanData) -> Value {
    let mut out = json!({
        "traceId": hex(&span.ctx.trace_id),
        "spanId": hex(&span.ctx.span_id),
        "name": span.name,
        "kind": span.kind as u8,
        "startTimeUnixNano": nanos(span.start),
        "endTimeUnixNano": nanos(span.end),
        "attributes": span.attributes.into_iter().map(|(k, v)| attr(&k, v)).collect::<Vec<_>>(),
        "status": match &span.error {
            Some(message) => json!({ "code": 2, "message": message }),
            None => json!({ "code": 0 }),
        },
    });
    if let Some(parent) = span.parent {
        out["parentSpanId"] = json!(hex(&parent));
    }
    out
}

async fn export_loop(mut rx: mpsc::UnboundedReceiver<SpanData>, endpoint: Url, resource: Value) {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap_or_default();
    while let Some(first) = rx.recv().await {
        let mut batch = vec![first];
        let deadline = tokio::time::sleep(Duration::from_millis(250));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                Some(span) = rx.recv(), if batch.len() < 512 => batch.push(span),
                () = &mut deadline => break,
                else => break,
            }
        }
        let body = json!({
            "resourceSpans": [{
                "resource": resource,
                "scopeSpans": [{
                    "scope": { "name": "rail", "version": env!("CARGO_PKG_VERSION") },
                    "spans": batch.into_iter().map(encode).collect::<Vec<_>>(),
                }],
            }],
        });
        let sent = client.post(endpoint.clone()).json(&body).send().await;
        match sent.map(reqwest::Response::error_for_status) {
            Ok(Ok(_)) => {}
            Ok(Err(e)) | Err(e) => warn!("exporting spans to {endpoint} failed: {e}"),
        }
    }
}

/// Shared handle used by request handlers to add attributes to the server span the tracing
/// middleware owns.
#[derive(Debug, Clone)]
pub struct RequestSpan {
    pub ctx: SpanContext,
    pub attributes: Arc<std::sync::Mutex<Vec<(String, Value)>>>,
}

impl RequestSpan {
    pub fn set(&self, key: &str, value: impl Into<Value>) {
        if let Ok(mut attrs) = self.attributes.lock() {
            attrs.push((key.to_owned(), value.into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_traceparent() {
        let raw = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let ctx = SpanContext::parse(raw).unwrap();
        assert!(ctx.sampled);
        assert_eq!(ctx.traceparent(), raw);
        assert_eq!(ctx.child().trace_id, ctx.trace_id);
        assert_ne!(ctx.child().span_id, ctx.span_id);
    }

    #[test]
    fn rejects_malformed_traceparents() {
        for bad in [
            "",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e473-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra",
            "00-xyz92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        ] {
            assert!(SpanContext::parse(bad).is_none(), "{bad:?} parsed");
        }
    }

    #[test]
    fn appends_traceparent_to_a_url() {
        let ctx =
            SpanContext::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01").unwrap();
        let once = with_traceparent("http://mid.rail.localhost:8091/abc", &ctx);
        assert_eq!(
            once,
            "http://mid.rail.localhost:8091/abc?traceparent=00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
        );
        assert_eq!(
            with_traceparent(&once, &ctx),
            once,
            "replaced, not appended twice"
        );
    }
}
