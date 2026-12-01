//! Change Advisory Board approval and GDPR erasure.

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    auth::Role,
    now,
    otel::{RequestSpan, SpanKind, TRACEPARENT, hex},
    server::{AppError, SharedState, ShortenResponse, extend_chain},
    store::LinkStatus,
    upstream::{NESTED_TOKEN, Upstream},
};

/// `POST /api/links/{id}/approve`: one Link Approver's vote. The last required vote fans the
/// link out to the vendors. Nobody may approve their own request.
pub async fn approve(
    State(state): State<SharedState>,
    Extension(span): Extension<RequestSpan>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<ShortenResponse>), AppError> {
    let principal = state.authorize(&headers, Role::Approver, &span)?;
    let link = state
        .store
        .get(&id)?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such link"))?;
    if link.status != LinkStatus::PendingApproval {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            format!(
                "link {id} is already active; the Change Advisory Board has nothing to approve"
            ),
        ));
    }
    if principal.name == link.requested_by {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            format!(
                "separation of duties: {} requested this link and cannot approve it",
                principal.name
            ),
        ));
    }
    if !state.store.approve(&id, &principal.name, now())? {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            format!(
                "{} already approved this link; the next approval needs a different approver",
                principal.name
            ),
        ));
    }
    let required = state.config.enterprise.cab_approvals;
    let link = state
        .store
        .get(&id)?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such link"))?;
    state.audit(
        &span.ctx,
        "link.approved",
        &principal.name,
        Some(&id),
        &json!({ "approvals": link.approvals.len(), "required": required }),
    )?;
    if link.approvals.len() < required {
        return Ok((
            StatusCode::ACCEPTED,
            Json(state.response(link, Vec::new(), None)),
        ));
    }

    let chain = Arc::new(extend_chain(&state, &headers)?);
    let _target_lock = state.lock_target(&link.target).await;
    // Two final approvals racing: only the first fans out.
    let link = state
        .store
        .get(&id)?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such link"))?;
    if link.status == LinkStatus::Active {
        return Ok((StatusCode::OK, Json(state.response(link, Vec::new(), None))));
    }
    let (mirrors, failed) = state.provision(&span.ctx, chain, &link.target).await;
    state.store.activate(&id, &mirrors)?;
    state.audit(
        &span.ctx,
        "link.provisioned",
        &principal.name,
        Some(&id),
        &json!({
            "target": link.target,
            "mirrors": mirrors.iter().map(|m| &m.upstream).collect::<Vec<_>>(),
            "failed": failed,
            "approved_by": link.approvals.iter().map(|a| &a.approver).collect::<Vec<_>>(),
        }),
    )?;
    let link = state
        .store
        .get(&id)?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such link"))?;
    Ok((StatusCode::OK, Json(state.response(link, failed, None))))
}

#[derive(Debug, Serialize)]
pub struct VendorErasure {
    pub upstream: String,
    pub short_url: String,
    pub erased: bool,
    pub detail: String,
    /// What the nested RAIL tier reported, for mirrors that are RAIL tiers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cascade: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct ErasureReport {
    pub id: String,
    pub erased: bool,
    pub vendors: Vec<VendorErasure>,
    pub audit_log: &'static str,
}

const AUDIT_RETAINED: &str = "retained: earlier audit entries still contain the destination, and \
    removing them would break the hash chain, which is evidence tampering";

/// `DELETE /api/links/{id}`: erase a link here and in every nested RAIL tier holding one of its
/// mirrors. Third-party vendors keep their copies, and the report says so.
pub async fn erase(
    State(state): State<SharedState>,
    Extension(span): Extension<RequestSpan>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ErasureReport>, AppError> {
    let principal = state.authorize(&headers, Role::Dpo, &span)?;
    let link = state
        .store
        .get(&id)?
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "no such link"))?;

    let mut vendors = Vec::new();
    for mirror in &link.mirrors {
        let (erased, detail, cascade) = match mirror.upstream.parse::<Upstream>() {
            Ok(Upstream::Rail(base)) => cascade(&state, &span, &base, &mirror.short_url).await,
            Ok(upstream) if upstream.secrets().is_empty() => (
                false,
                "anonymous vendor: there is no account to ask, so the mirror stays live until the \
                 vendor expires it"
                    .to_owned(),
                None,
            ),
            Ok(_) => (
                false,
                "RAIL does not call this vendor's deletion API; delete the link in the vendor's \
                 dashboard"
                    .to_owned(),
                None,
            ),
            Err(_) => (false, "unknown vendor".to_owned(), None),
        };
        vendors.push(VendorErasure {
            upstream: mirror.upstream.clone(),
            short_url: mirror.short_url.clone(),
            erased,
            detail,
            cascade,
        });
    }

    state.store.delete(&id)?;
    state.metrics.remove("rail_mirror_headroom", "link", &id);
    state.audit(
        &span.ctx,
        "link.erased",
        &principal.name,
        Some(&id),
        &json!({
            "target_sha256": hex(&Sha256::digest(link.target.as_bytes())),
            "vendors_erased": vendors.iter().filter(|v| v.erased).count(),
            "vendors_retaining": vendors.iter().filter(|v| !v.erased).count(),
        }),
    )?;
    Ok(Json(ErasureReport {
        id,
        erased: true,
        vendors,
        audit_log: AUDIT_RETAINED,
    }))
}

/// Ask the nested tier at `base` to erase the link behind `short_url`.
async fn cascade(
    state: &SharedState,
    span: &RequestSpan,
    base: &url::Url,
    short_url: &str,
) -> (bool, String, Option<Value>) {
    let Some(child) = url::Url::parse(short_url)
        .ok()
        .and_then(|u| u.path_segments()?.next_back().map(str::to_owned))
    else {
        return (
            false,
            "cannot tell the nested link's id from its URL".into(),
            None,
        );
    };
    let Ok(endpoint) = base.join(&format!("api/links/{child}")) else {
        return (false, "cannot build the nested tier's URL".into(), None);
    };
    let mut call = state
        .tracer
        .child(format!("erase {base}"), SpanKind::Client, &span.ctx);
    let mut request = state
        .client
        .delete(endpoint)
        .header(TRACEPARENT, call.context().traceparent());
    if let Some(token) = state.config.credentials.get(NESTED_TOKEN) {
        request = request.bearer_auth(token);
    }
    match request.send().await {
        Ok(r) if r.status().is_success() => {
            let body = r.json::<Value>().await.ok();
            (true, "erased by the nested tier".into(), body)
        }
        Ok(r) if r.status() == StatusCode::NOT_FOUND => {
            (true, "the nested tier no longer holds it".into(), None)
        }
        Ok(r) => {
            let status = r.status();
            let body = r.json::<Value>().await.ok();
            call.error(status.to_string());
            (false, format!("the nested tier refused: {status}"), body)
        }
        Err(e) => {
            call.error(e.to_string());
            (false, format!("the nested tier is unreachable: {e}"), None)
        }
    }
}
