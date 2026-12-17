//! Serverless HTTP relay deployers for Proxy Pools:
//! `POST /api/proxy-pools/{cloudflare,deno,netlify,vercel}-deploy`
//! (reference: `src/app/api/proxy-pools/{cloudflare,deno,netlify,vercel}-deploy/route.js`).

use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use serde_json::{json, Map, Value};
use std::time::Duration;

const RELAY_WORKER_JS: &str = r#"export default {
  async fetch(request) {
    const target = request.headers.get("x-relay-target");
    const relayPath = request.headers.get("x-relay-path") || "/";
    if (!target) {
      return new Response(JSON.stringify({ error: "Missing x-relay-target header" }), {
        status: 400,
        headers: { "content-type": "application/json" }
      });
    }
    const targetUrl = target.replace(/\/$/, "") + relayPath;
    const headers = new Headers(request.headers);
    headers.delete("x-relay-target");
    headers.delete("x-relay-path");
    headers.delete("host");
    const init = { method: request.method, headers };
    if (request.method !== "GET" && request.method !== "HEAD") {
      init.body = request.body;
      init.duplex = "half";
    }
    const resp = await fetch(targetUrl, init);
    return new Response(resp.body, { status: resp.status, headers: resp.headers });
  }
};"#;

async fn persist_relay_pool(
    state: &AppState,
    name: &str,
    relay_url: &str,
    platform: &str,
) -> Result<Value, String> {
    let mut data = Map::new();
    data.insert("name".into(), json!(name));
    data.insert("type".into(), json!(format!("{platform}-relay")));
    data.insert("proxyUrl".into(), json!(relay_url));
    data.insert("vercelRelayUrl".into(), json!(relay_url));
    data.insert("isActive".into(), json!(true));
    data.insert("testStatus".into(), json!("active"));
    state
        .db
        .create_proxy_pool(data)
        .await
        .map_err(|e| e.to_string())
}

/// `POST /api/proxy-pools/cloudflare-deploy`
pub async fn cloudflare_deploy(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let account_id = body
        .get("accountId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let api_token = body
        .get("apiToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if account_id.is_empty() || api_token.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Cloudflare Account ID and API Token are required" }),
            &[],
        );
    }
    let project = body
        .get("projectName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("relay-{}", chrono::Utc::now().timestamp()));

    let boundary = "----9routerCfWorkerBoundary";
    let metadata = json!({
        "main_module": "index.js",
        "compatibility_date": "2024-03-20",
        "bindings": []
    });
    let multipart = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n{metadata}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"index.js\"; filename=\"index.js\"\r\nContent-Type: application/javascript+module\r\n\r\n{RELAY_WORKER_JS}\r\n--{boundary}--\r\n"
    );

    let url = format!(
        "https://api.cloudflare.com/client/v4/accounts/{account_id}/workers/scripts/{project}"
    );
    let client = match state.http.client_for(&url, None) {
        Ok(c) => c,
        Err(e) => return json_response(502, &json!({ "error": e }), &[]),
    };
    let upload = match tokio::time::timeout(
        Duration::from_secs(30),
        client
            .put(&url)
            .header("Authorization", format!("Bearer {api_token}"))
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(multipart)
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(502, &json!({ "error": e.to_string() }), &[]),
        Err(_) => {
            return json_response(504, &json!({ "error": "Cloudflare deploy timed out" }), &[])
        }
    };
    if !upload.status().is_success() {
        let st = upload.status().as_u16();
        let err = upload.text().await.unwrap_or_default();
        return json_response(st, &json!({ "error": err }), &[]);
    }

    let _ = client
        .post(format!("{url}/subdomain"))
        .header("Authorization", format!("Bearer {api_token}"))
        .json(&json!({ "enabled": true }))
        .send()
        .await;

    let mut deploy_url = format!("https://{project}.workers.dev");
    if let Ok(sub_resp) = client
        .get(format!(
            "https://api.cloudflare.com/client/v4/accounts/{account_id}/workers/subdomain"
        ))
        .header("Authorization", format!("Bearer {api_token}"))
        .send()
        .await
    {
        if let Ok(v) = sub_resp.json::<Value>().await {
            if let Some(sub) = v.pointer("/result/subdomain").and_then(Value::as_str) {
                deploy_url = format!("https://{project}.{sub}.workers.dev");
            }
        }
    }

    match persist_relay_pool(
        &state,
        &format!("Cloudflare: {project}"),
        &deploy_url,
        "cloudflare",
    )
    .await
    {
        Ok(pool) => json_response(
            200,
            &json!({ "success": true, "url": deploy_url, "pool": pool }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e }), &[]),
    }
}

/// `POST /api/proxy-pools/deno-deploy`
pub async fn deno_deploy(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let token = body
        .get("apiToken")
        .or_else(|| body.get("token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let project_id = body
        .get("projectId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if token.is_empty() || project_id.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Deno Deploy projectId and apiToken are required" }),
            &[],
        );
    }
    let url = format!("https://api.deno.com/v1/projects/{project_id}/deployments");
    let client = match state.http.client_for(&url, None) {
        Ok(c) => c,
        Err(e) => return json_response(502, &json!({ "error": e }), &[]),
    };
    let deno_code =
        format!("const handler = ({RELAY_WORKER_JS}).fetch;\nDeno.serve((req) => handler(req));");
    let resp = match tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(&url)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "entryPointUrl": "main.ts",
                "assets": {
                    "main.ts": { "kind": "file", "content": deno_code, "encoding": "utf-8" }
                },
                "envVars": {}
            }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(502, &json!({ "error": e.to_string() }), &[]),
        Err(_) => return json_response(504, &json!({ "error": "Deno deploy timed out" }), &[]),
    };
    let st = resp.status().as_u16();
    let v: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if !(200..300).contains(&st) {
        return json_response(st, &json!({ "error": v }), &[]);
    }
    let deploy_url = v
        .pointer("/domains/0")
        .and_then(Value::as_str)
        .map(|d| format!("https://{d}"))
        .unwrap_or_else(|| format!("https://{project_id}.deno.dev"));
    match persist_relay_pool(&state, &format!("Deno: {project_id}"), &deploy_url, "deno").await {
        Ok(pool) => json_response(
            200,
            &json!({ "success": true, "url": deploy_url, "pool": pool }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e }), &[]),
    }
}

/// `POST /api/proxy-pools/vercel-deploy`
pub async fn vercel_deploy(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let token = body
        .get("apiToken")
        .or_else(|| body.get("token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if token.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Vercel API token is required" }),
            &[],
        );
    }
    let name = body
        .get("projectName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("9router-relay-{}", chrono::Utc::now().timestamp()));
    let url = "https://api.vercel.com/v13/deployments";
    let client = match state.http.client_for(url, None) {
        Ok(c) => c,
        Err(e) => return json_response(502, &json!({ "error": e }), &[]),
    };
    let edge_fn = format!(
        "export const config = {{ runtime: 'edge' }};\nexport default ({RELAY_WORKER_JS}).fetch;"
    );
    let resp = match tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(url)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "name": name,
                "files": [{ "file": "api/relay.js", "data": edge_fn }],
                "projectSettings": { "framework": Value::Null }
            }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(502, &json!({ "error": e.to_string() }), &[]),
        Err(_) => return json_response(504, &json!({ "error": "Vercel deploy timed out" }), &[]),
    };
    let st = resp.status().as_u16();
    let v: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if !(200..300).contains(&st) {
        return json_response(st, &json!({ "error": v }), &[]);
    }
    let host = v.get("url").and_then(Value::as_str).unwrap_or("");
    let deploy_url = format!("https://{host}/api/relay");
    match persist_relay_pool(&state, &format!("Vercel: {name}"), &deploy_url, "vercel").await {
        Ok(pool) => json_response(
            200,
            &json!({ "success": true, "url": deploy_url, "pool": pool }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e }), &[]),
    }
}

/// `POST /api/proxy-pools/netlify-deploy`
pub async fn netlify_deploy(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let token = body
        .get("apiToken")
        .or_else(|| body.get("token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if token.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Netlify API token is required" }),
            &[],
        );
    }
    let site_name = body
        .get("projectName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("9router-relay-{}", chrono::Utc::now().timestamp()));
    let url = "https://api.netlify.com/api/v1/sites";
    let client = match state.http.client_for(url, None) {
        Ok(c) => c,
        Err(e) => return json_response(502, &json!({ "error": e }), &[]),
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(url)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "name": site_name }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(502, &json!({ "error": e.to_string() }), &[]),
        Err(_) => return json_response(504, &json!({ "error": "Netlify deploy timed out" }), &[]),
    };
    let st = resp.status().as_u16();
    let v: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if !(200..300).contains(&st) {
        return json_response(st, &json!({ "error": v }), &[]);
    }
    let deploy_url = v
        .get("ssl_url")
        .or_else(|| v.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    match persist_relay_pool(
        &state,
        &format!("Netlify: {site_name}"),
        &deploy_url,
        "netlify",
    )
    .await
    {
        Ok(pool) => json_response(
            200,
            &json!({ "success": true, "url": deploy_url, "pool": pool }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e }), &[]),
    }
}
