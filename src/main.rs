use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use rail::{
    Config, Enterprise,
    alert::AlertConfig,
    auth::ApiKey,
    balancer::{Quorum, Strategy},
    jurisdiction::Jurisdiction,
    otel::{SpanContext, SpanKind, Tracer},
    store::Store,
    trace::trace_until,
    upstream::Credentials,
};
use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::EnvFilter;
use url::Url;

/// RAIL: Redundant Array of Inexpensive Links.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// Log format. `json` is for your SIEM.
    #[arg(
        long,
        env = "RAIL_LOG_FORMAT",
        value_enum,
        default_value_t,
        global = true
    )]
    log_format: LogFormat,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Copy, Default, ValueEnum)]
enum LogFormat {
    #[default]
    Text,
    Json,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run a RAIL instance.
    Serve(Box<ServeArgs>),
    /// Follow a short URL hop by hop and report how close it is to the browser redirect limit.
    /// With OTEL_EXPORTER_OTLP_ENDPOINT set, the trace is exported and every RAIL tier joins it.
    Trace {
        url: String,
        #[arg(long, env = "OTEL_EXPORTER_OTLP_ENDPOINT")]
        otlp_endpoint: Option<Url>,
    },
    /// Inspect a tier's tamper-evident audit log.
    Audit {
        #[command(subcommand)]
        command: AuditCommand,
    },
}

#[derive(Debug, Subcommand)]
enum AuditCommand {
    /// Recompute every hash in the audit log. Exits non-zero if the chain is broken.
    Verify {
        #[arg(long, env = "RAIL_DB", default_value = "rail.db")]
        db: String,
    },
    /// Print the audit log as JSON lines.
    Log {
        #[arg(long, env = "RAIL_DB", default_value = "rail.db")]
        db: String,
    },
}

#[derive(Debug, clap::Args)]
struct ServeArgs {
    /// Instance name, reported in the X-Rail-Instance header.
    #[arg(long, env = "RAIL_NAME", default_value = "rail")]
    name: String,
    #[arg(long, env = "RAIL_LISTEN", default_value = "0.0.0.0:8080")]
    listen: String,
    /// Base URL this instance is reachable at. Short URLs are minted under it.
    #[arg(long, env = "RAIL_PUBLIC_URL", default_value = "http://localhost:8080")]
    public_url: Url,
    /// Comma-separated upstreams (see the README for the list), rail+, yourls+, kutt+ or
    /// shlink+ followed by a base URL, or "none". Keyed upstreams read their secrets from
    /// RAIL_*_KEY / RAIL_*_TOKEN environment variables.
    #[arg(
        long = "upstream",
        env = "RAIL_UPSTREAMS",
        value_delimiter = ',',
        default_value = "is.gd,tinyurl,da.gd,spoo.me"
    )]
    upstreams: Vec<String>,
    #[arg(long, env = "RAIL_STRATEGY", value_enum, default_value_t)]
    strategy: Strategy,
    /// SQLite database path.
    #[arg(long, env = "RAIL_DB", default_value = "rail.db")]
    db: String,
    /// Seconds between health sweeps. Each nested layer sweeps independently, so be polite.
    #[arg(long, env = "RAIL_HEALTH_INTERVAL", default_value_t = 300)]
    health_interval: u64,
    /// Accept targets on loopback, private and link-local addresses (intranet deployments).
    #[arg(long, env = "RAIL_ALLOW_PRIVATE_TARGETS")]
    allow_private_targets: bool,
    /// API token for the tinyurl-api upstream.
    #[arg(long, env = "RAIL_TINYURL_TOKEN", hide_env_values = true)]
    tinyurl_token: Option<String>,
    /// Secret signature token for yourls+<url> upstreams.
    #[arg(long, env = "RAIL_YOURLS_SIGNATURE", hide_env_values = true)]
    yourls_signature: Option<String>,
    /// ISO country code this tier runs in (e.g. de). Published to parent tiers enforcing a
    /// jurisdiction; also the region of self-hosted vendors.
    #[arg(long, env = "RAIL_REGION")]
    region: Option<String>,
    /// Countries destinations may be sent to: any, eu, eea, or country codes (eu,gb).
    #[arg(long, env = "RAIL_JURISDICTION", default_value = "any")]
    jurisdiction: Jurisdiction,
    /// OTLP/HTTP collector base URL (e.g. http://localhost:4318). Enables tracing.
    #[arg(long, env = "OTEL_EXPORTER_OTLP_ENDPOINT")]
    otlp_endpoint: Option<Url>,
    /// URL to POST incident events (PagerDuty Events v2 format) to when a mirror is evicted or
    /// recovers.
    #[arg(long, env = "RAIL_ALERT_WEBHOOK")]
    alert_webhook: Option<Url>,
    /// PagerDuty Events v2 routing key. Without --alert-webhook, events go to PagerDuty.
    #[arg(long, env = "RAIL_PAGERDUTY_ROUTING_KEY", hide_env_values = true)]
    pagerduty_routing_key: Option<String>,
    /// API keys as name:role[+role]:secret, comma-separated in the environment. Roles:
    /// requester, approver, auditor, dpo, admin. Without any, RAIL is open.
    #[arg(
        long = "api-key",
        env = "RAIL_API_KEYS",
        value_delimiter = ',',
        hide_env_values = true
    )]
    api_keys: Vec<ApiKey>,
    /// Distinct Link Approvers a new link needs before it is fanned out. 0 disables the
    /// Change Advisory Board.
    #[arg(long, env = "RAIL_CAB_APPROVALS", default_value_t = 0)]
    cab_approvals: usize,
    /// Healthy mirrors a link needs to be redirected: off (Degraded Mode), majority, or a
    /// number. Below it the tier answers 503.
    #[arg(long, env = "RAIL_QUORUM", default_value = "off")]
    quorum: Quorum,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    match cli.log_format {
        LogFormat::Text => tracing_subscriber::fmt().with_env_filter(filter).init(),
        LogFormat::Json => tracing_subscriber::fmt()
            .json()
            .flatten_event(true)
            .with_env_filter(filter)
            .init(),
    }

    match cli.command {
        Command::Serve(args) => serve(*args).await,
        Command::Audit { command } => audit(command),
        Command::Trace { url, otlp_endpoint } => {
            let client = rail::http_client()?;
            let tracer = match &otlp_endpoint {
                Some(endpoint) => Tracer::otlp(endpoint, "rail:cli", "cli")?,
                None => Tracer::disabled(),
            };
            let root = SpanContext::root(true);
            let mut span = tracer.span("rail trace", SpanKind::Internal, root, None);
            span.set("url.full", url.as_str());
            let t = trace_until(&client, &url, None, Some((&tracer, &root))).await?;
            span.set("rail.redirects", t.redirects);
            span.set("rail.headroom", t.headroom);
            drop(span);
            for (i, hop) in t.hops.iter().enumerate() {
                let status = hop
                    .status
                    .map_or_else(|| "ERR".to_owned(), |s| s.to_string());
                let via = hop
                    .instance
                    .as_deref()
                    .map(|n| format!("  [rail:{n}]"))
                    .unwrap_or_default();
                println!(
                    "{i:>3}  {status}  {:>5}ms  {}{via}",
                    hop.latency_ms, hop.url
                );
            }
            println!(
                "\n{} redirects, headroom {} before ERR_TOO_MANY_REDIRECTS{}",
                t.redirects,
                t.headroom,
                if t.gave_up {
                    " (a browser would have given up)"
                } else {
                    ""
                }
            );
            println!("trace id {}", root.trace_id_hex());
            if tracer.enabled() {
                // Let the exporter's batch window close before the runtime goes away.
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            Ok(())
        }
    }
}

fn audit(command: AuditCommand) -> Result<()> {
    match command {
        AuditCommand::Verify { db } => {
            let report = Store::open(&db)?.verify_audit()?;
            if report.ok {
                println!(
                    "audit log intact: {} entries, every hash checks out",
                    report.entries
                );
                Ok(())
            } else {
                bail!(
                    "audit log broken at entry {}: {}",
                    report.broken_at.unwrap_or_default(),
                    report.reason.unwrap_or_default()
                )
            }
        }
        AuditCommand::Log { db } => {
            let store = Store::open(&db)?;
            let mut after = 0;
            loop {
                let page = store.audit_log(after, 1000)?;
                let Some(last) = page.last() else { break };
                after = last.seq;
                for event in &page {
                    println!("{}", serde_json::to_string(event)?);
                }
            }
            Ok(())
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    info!("shutting down: finishing in-flight redirects. Links stay provisioned at every vendor.");
}

async fn serve(args: ServeArgs) -> Result<()> {
    let credentials = Credentials::from_env()
        .with("RAIL_TINYURL_TOKEN", args.tinyurl_token)
        .with("RAIL_YOURLS_SIGNATURE", args.yourls_signature);
    let upstreams =
        rail::upstream::parse_all(args.upstreams.iter().map(String::as_str), &credentials)?;
    let config = Config {
        name: args.name,
        public_url: args.public_url,
        upstreams,
        strategy: args.strategy,
        health_interval: Duration::from_secs(args.health_interval.max(1)),
        allow_private_targets: args.allow_private_targets,
        credentials,
        enterprise: Enterprise {
            region: args.region.map(|r| r.to_ascii_lowercase()),
            jurisdiction: args.jurisdiction,
            otlp_endpoint: args.otlp_endpoint,
            alerts: AlertConfig {
                webhook: args.alert_webhook,
                routing_key: args.pagerduty_routing_key,
            },
            api_keys: args.api_keys,
            cab_approvals: args.cab_approvals,
            quorum: args.quorum,
        },
    };
    config.enterprise.validate(&config.upstreams)?;
    let store = Store::open(&args.db)?;
    let listener = TcpListener::bind(&args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    info!(
        name = config.name,
        public_url = %config.public_url,
        upstreams = ?config.upstreams.iter().map(ToString::to_string).collect::<Vec<_>>(),
        strategy = ?config.strategy,
        jurisdiction = %config.enterprise.jurisdiction,
        rbac = !config.enterprise.api_keys.is_empty(),
        cab_approvals = config.enterprise.cab_approvals,
        quorum = %config.enterprise.quorum,
        tracing = config.enterprise.otlp_endpoint.is_some(),
        "RAIL online"
    );
    rail::serve_until(config, store, listener, shutdown_signal()).await
}
