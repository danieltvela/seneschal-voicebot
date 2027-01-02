//! Thin REST client for the opaque review surfaces (issue #60).
//!
//! The Rust shell stays wire-generic (`serde_json::Value`); the Svelte view
//! owns the typed rendering of memory provenance, audit actions and durable
//! task approvals.

use serde_json::Value;
use std::time::Duration;

const REVIEW_TIMEOUT: Duration = Duration::from_secs(10);

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(REVIEW_TIMEOUT)
        .build()
        .expect("failed to build review HTTP client")
}

async fn ensure_success(response: reqwest::Response) -> anyhow::Result<Value> {
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(anyhow::anyhow!(
            "Review request failed (HTTP {}): {}",
            status.as_u16(),
            body
        ));
    }
    Ok(body)
}

pub async fn get_memory_review(base_url: &str, token: &str) -> anyhow::Result<Value> {
    let response = crate::auth::bearer(client().get(format!("{base_url}/control/memory")), token)
        .send()
        .await?;
    ensure_success(response).await
}

pub async fn get_tasks_review(base_url: &str, token: &str) -> anyhow::Result<Value> {
    let response = crate::auth::bearer(client().get(format!("{base_url}/control/tasks")), token)
        .send()
        .await?;
    ensure_success(response).await
}

pub async fn revert_action(base_url: &str, token: &str, id: &str) -> anyhow::Result<Value> {
    let response = crate::auth::bearer(
        client().post(format!("{base_url}/control/actions/{id}/revert")),
        token,
    )
    .header(reqwest::header::CONTENT_TYPE, "application/json")
    .body("{}")
    .send()
    .await?;
    ensure_success(response).await
}

pub async fn resolve_approval(
    base_url: &str,
    token: &str,
    id: &str,
    allow: bool,
) -> anyhow::Result<Value> {
    let action = if allow { "approve" } else { "deny" };
    let response = crate::auth::bearer(
        client().post(format!("{base_url}/control/approvals/{id}/{action}")),
        token,
    )
    .send()
    .await?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(anyhow::anyhow!(
            "Approval request failed (HTTP {}): {}",
            status.as_u16(),
            body
        ));
    }
    Ok(serde_json::json!({ "ok": true }))
}
