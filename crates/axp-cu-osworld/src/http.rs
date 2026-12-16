use std::time::Duration;

use axp_cu_core::{CuError, CuResult, ExecResult};
use serde_json::Value;

pub(crate) fn build_client() -> CuResult<reqwest::Client> {
    reqwest::Client::builder()
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(5))
        .pool_max_idle_per_host(4)
        .build()
        .map_err(|e| CuError::Transport(format!("failed to build HTTP client: {e}")))
}

pub(crate) async fn post_execute(
    client: &reqwest::Client,
    vm_url: &str,
    payload: &Value,
) -> CuResult<ExecResult> {
    let url = format!("{}/execute", vm_url.trim_end_matches('/'));
    let resp = client
        .post(&url)
        .json(payload)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| CuError::Transport(format!("POST {url} failed: {e}")))?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(CuError::Backend(format!(
            "POST {url} returned HTTP {status}: {text}"
        )));
    }

    let text = resp
        .text()
        .await
        .map_err(|e| CuError::Transport(format!("read execute response body failed: {e}")))?;

    match serde_json::from_str::<Value>(&text) {
        Ok(val) => Ok(ExecResult {
            status: val
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("ok")
                .to_string(),
            output: val
                .get("output")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            error: val
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            returncode: val
                .get("returncode")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())
                .unwrap_or(0),
        }),
        Err(_) => Ok(ExecResult {
            status: "ok".to_string(),
            output: text,
            error: String::new(),
            returncode: 0,
        }),
    }
}

pub(crate) async fn get_screenshot(client: &reqwest::Client, vm_url: &str) -> CuResult<Vec<u8>> {
    let url = format!("{}/screenshot", vm_url.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| CuError::Transport(format!("GET {url} failed: {e}")))?;

    if !resp.status().is_success() {
        return Err(CuError::Backend(format!(
            "GET {url} returned HTTP {}",
            resp.status()
        )));
    }

    let bytes = resp
        .bytes()
        .await
        .map_err(|e| CuError::Transport(format!("read screenshot body failed: {e}")))?;
    Ok(bytes.to_vec())
}

pub(crate) async fn probe_endpoint(
    client: &reqwest::Client,
    vm_url: &str,
    path: &str,
) -> Result<String, String> {
    let url = format!(
        "{}/{}",
        vm_url.trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map_err(|e| format!("GET {url} failed: {e}"))?;

    let status = resp.status();
    if status.is_success() {
        Ok(format!("GET {url} responded HTTP {status}"))
    } else {
        Err(format!("GET {url} returned HTTP {status}"))
    }
}

pub(crate) async fn get_accessibility(client: &reqwest::Client, vm_url: &str) -> CuResult<String> {
    let url = format!("{}/accessibility", vm_url.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| CuError::Transport(format!("GET {url} failed: {e}")))?;

    if !resp.status().is_success() {
        return Err(CuError::Backend(format!(
            "GET {url} returned HTTP {}",
            resp.status()
        )));
    }

    let body: Value = resp
        .json()
        .await
        .map_err(|e| CuError::Protocol(format!("invalid JSON from {url}: {e}")))?;

    body.get("AT")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| {
            CuError::Protocol("missing 'AT' field in /accessibility response".to_string())
        })
}
