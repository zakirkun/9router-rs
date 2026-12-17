//! Serverless HTTP relay deployers for Proxy Pools:
//! `POST /api/proxy-pools/{cloudflare,deno,netlify,vercel}-deploy`
//! (reference: `src/app/api/proxy-pools/{cloudflare,deno,netlify,vercel}-deploy/route.js`,
//! `src/lib/network/netlifyRelay.js`).

use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

const CF_RELAY_WORKER_CODE: &str = r#"
export default {
  async fetch(request, env, ctx) {
    const target = request.headers.get("x-relay-target");
    const relayPath = request.headers.get("x-relay-path") || "/";
    
    if (!target) {
      return new Response(JSON.stringify({ error: "Missing x-relay-target header" }), {
        status: 400,
        headers: { "content-type": "application/json" },
      });
    }

    const targetUrl = target.replace(/\/$/, "") + relayPath;
    const newRequestInit = {
      method: request.method,
      headers: new Headers(request.headers),
    };

    if (request.method !== "GET" && request.method !== "HEAD") {
      newRequestInit.body = request.body;
      newRequestInit.duplex = "half";
    }

    newRequestInit.headers.delete("x-relay-target");
    newRequestInit.headers.delete("x-relay-path");
    newRequestInit.headers.delete("host");

    try {
      const response = await fetch(targetUrl, newRequestInit);
      return new Response(response.body, {
        status: response.status,
        headers: response.headers,
      });
    } catch (error) {
      return new Response(JSON.stringify({ error: error.message }), {
        status: 502,
        headers: { "content-type": "application/json" },
      });
    }
  },
};
"#;

const DENO_V2_API: &str = "https://api.deno.com/v2";

const DENO_RELAY_CODE: &str = r#"Deno.serve(async (request) => {
  const target = request.headers.get("x-relay-target");
  const relayPath = request.headers.get("x-relay-path") || "/";

  if (!target) {
    return new Response(JSON.stringify({ error: "Missing x-relay-target header" }), {
      status: 400,
      headers: { "content-type": "application/json" },
    });
  }

  const targetUrl = target.replace(/\/$/, "") + relayPath;
  const newHeaders = new Headers(request.headers);
  newHeaders.delete("x-relay-target");
  newHeaders.delete("x-relay-path");
  newHeaders.delete("host");

  const init = {
    method: request.method,
    headers: newHeaders,
  };

  if (request.method !== "GET" && request.method !== "HEAD") {
    init.body = request.body;
    init.duplex = "half";
  }

  try {
    const response = await fetch(targetUrl, init);
    return new Response(response.body, {
      status: response.status,
      headers: response.headers,
    });
  } catch (error) {
    return new Response(JSON.stringify({ error: error.message }), {
      status: 502,
      headers: { "content-type": "application/json" },
    });
  }
});"#;

const VERCEL_API: &str = "https://api.vercel.com";

const VERCEL_RELAY_FUNCTION_CODE: &str = r#"
export const config = { runtime: "edge" };

export default async function handler(req) {
  const target = req.headers.get("x-relay-target");
  const relayPath = req.headers.get("x-relay-path") || "/";
  if (!target) {
    return new Response(JSON.stringify({ error: "Missing x-relay-target header" }), {
      status: 400,
      headers: { "content-type": "application/json" },
    });
  }

  const targetUrl = target.replace(/\/$/, "") + relayPath;

  const rawHeaders = {};
  for (const [k, v] of req.headers.entries()) rawHeaders[k] = v;
  delete rawHeaders["x-relay-target"];
  delete rawHeaders["x-relay-path"];
  delete rawHeaders["host"];

  const response = await fetch(targetUrl, {
    method: req.method,
    headers: rawHeaders,
    body: req.method !== "GET" && req.method !== "HEAD" ? req.body : undefined,
    duplex: "half",
  });

  return new Response(response.body, {
    status: response.status,
    headers: response.headers,
  });
}
"#;

const NETLIFY_API: &str = "https://api.netlify.com/api/v1";
const NETLIFY_FUNCTION_NAME: &str = "relay";
const NETLIFY_FUNCTION_PATH: &str = "/.netlify/functions/relay";

const NETLIFY_RELAY_FUNCTION_CODE: &str = r#"exports.handler = async (event) => {
  const headers = {};
  for (const [k, v] of Object.entries(event.headers || {})) {
    headers[k.toLowerCase()] = v;
  }

  const target = headers["x-relay-target"];
  const relayPath = headers["x-relay-path"] || "/";

  if (!target) {
    return {
      statusCode: 400,
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ error: "Missing x-relay-target header" }),
    };
  }

  const targetUrl = target.replace(/\/$/, "") + relayPath;
  const forwardHeaders = { ...event.headers };
  for (const k of Object.keys(forwardHeaders)) {
    const lower = k.toLowerCase();
    if (lower === "x-relay-target" || lower === "x-relay-path" || lower === "host") {
      delete forwardHeaders[k];
    }
  }

  try {
    const upstream = await fetch(targetUrl, {
      method: event.httpMethod,
      headers: forwardHeaders,
      body: event.httpMethod !== "GET" && event.httpMethod !== "HEAD" && event.body
        ? event.isBase64Encoded
          ? Buffer.from(event.body, "base64")
          : event.body
        : undefined,
    });
    const responseHeaders = {};
    upstream.headers.forEach((value, key) => {
      responseHeaders[key] = value;
    });
    const contentType = upstream.headers.get("content-type") || "";
    const isText = new RegExp("^(text/|[^;]*json|[^;]*event-stream|[^;]*javascript|[^;]*xml|[^;]*urlencoded)", "i").test(contentType);
    const rawBody = await upstream.arrayBuffer();
    const responseBody = isText
      ? Buffer.from(rawBody).toString("utf8")
      : Buffer.from(rawBody).toString("base64");
    return {
      statusCode: upstream.status,
      headers: responseHeaders,
      body: responseBody,
      isBase64Encoded: !isText,
    };
  } catch (error) {
    return {
      statusCode: 502,
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ error: error.message || "Relay fetch failed" }),
    };
  }
};
"#;

const NETLIFY_INDEX_HTML: &str = "<!doctype html>\n<html><head><meta charset=\"utf-8\"><title>9Router Relay</title></head>\n<body><p>9Router relay function lives at <code>/.netlify/functions/relay</code>.</p></body></html>\n";

fn default_relay_name() -> String {
    let ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    format!("relay-{}", to_base36(ms))
}

fn to_base36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut buf = Vec::new();
    while n > 0 {
        buf.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_else(|_| "0".to_string())
}

fn sanitize_netlify_site_name(raw: Option<&str>) -> String {
    let trimmed = raw.unwrap_or("").trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return default_relay_name();
    }
    let mut cleaned = String::with_capacity(trimmed.len());
    let mut last_dash = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            cleaned.push(ch);
            last_dash = false;
        } else if !last_dash && !cleaned.is_empty() {
            cleaned.push('-');
            last_dash = true;
        }
    }
    let cleaned = cleaned.trim_matches('-');
    if cleaned.is_empty() {
        default_relay_name()
    } else {
        cleaned.to_string()
    }
}

async fn persist_relay_pool(
    state: &AppState,
    name: &str,
    deploy_url: &str,
    pool_type: &str,
) -> Result<Value, String> {
    let mut data = Map::new();
    data.insert("name".into(), json!(name));
    data.insert("proxyUrl".into(), json!(deploy_url));
    data.insert("type".into(), json!(pool_type));
    data.insert("noProxy".into(), json!(""));
    data.insert("isActive".into(), json!(true));
    data.insert("strictProxy".into(), json!(false));
    state
        .db
        .create_proxy_pool(data)
        .await
        .map_err(|e| e.to_string())
}

// ── Minimal RFC 3174 SHA-1, CRC32 and stored ZIP writer (matches netlifyRelay.js) ──

fn sha1_hex(data: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xefcd_ab89;
    let mut h2: u32 = 0x98ba_dcfe;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xc3d2_e1f0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let o = i * 4;
            *slot = u32::from_be_bytes([chunk[o], chunk[o + 1], chunk[o + 2], chunk[o + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc_u32),
                _ => (b ^ c ^ d, 0xca62_c1d6_u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex::encode(digest)
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn build_stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut offset: u32 = 0;

    for &(name, content) in files {
        let name_bytes = name.as_bytes();
        let c = crc32(content);
        let len = content.len() as u32;
        let name_len = name_bytes.len() as u16;

        // Local file header (30 bytes)
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&c.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(content);

        // Central directory header (46 bytes)
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&c.to_le_bytes());
        central.extend_from_slice(&len.to_le_bytes());
        central.extend_from_slice(&len.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);

        offset = offset
            .saturating_add(30)
            .saturating_add(name_bytes.len() as u32)
            .saturating_add(len);
    }

    let central_start = offset;
    let central_size = central.len() as u32;
    let count = files.len() as u16;
    out.extend_from_slice(&central);

    // End of central directory (22 bytes)
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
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
    let project_name = body
        .get("projectName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(default_relay_name);

    if account_id.is_empty() || api_token.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Cloudflare Account ID and API Token are required" }),
            &[],
        );
    }

    let boundary = "----9routerCfWorkerBoundary";
    let metadata = json!({
        "main_module": "index.js",
        "bindings": [],
        "compatibility_date": "2024-03-20",
        "observability": { "enabled": true }
    });
    let multipart = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n{metadata}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"index.js\"; filename=\"index.js\"\r\nContent-Type: application/javascript+module\r\n\r\n{CF_RELAY_WORKER_CODE}\r\n--{boundary}--\r\n"
    );

    let worker_url = format!(
        "https://api.cloudflare.com/client/v4/accounts/{account_id}/workers/scripts/{project_name}"
    );
    let client = match state.http.client_for(&worker_url, None) {
        Ok(c) => c,
        Err(e) => return json_response(500, &json!({ "error": e }), &[]),
    };
    let upload_res = match tokio::time::timeout(
        Duration::from_secs(30),
        client
            .put(&worker_url)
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
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => return json_response(500, &json!({ "error": "Deploy failed" }), &[]),
    };

    if !upload_res.status().is_success() {
        let st = upload_res.status().as_u16();
        let err_json: Value = upload_res.json().await.unwrap_or_else(|_| json!({}));
        let msg = err_json
            .pointer("/errors/0/message")
            .and_then(Value::as_str)
            .unwrap_or("Failed to upload Worker to Cloudflare");
        return json_response(st, &json!({ "error": msg }), &[]);
    }

    let _ = client
        .post(format!("{worker_url}/subdomain"))
        .header("Authorization", format!("Bearer {api_token}"))
        .header("Content-Type", "application/json")
        .json(&json!({ "enabled": true }))
        .send()
        .await;

    let mut deploy_url = String::new();
    if let Ok(sub_resp) = client
        .get(format!(
            "https://api.cloudflare.com/client/v4/accounts/{account_id}/workers/subdomain"
        ))
        .header("Authorization", format!("Bearer {api_token}"))
        .header("Content-Type", "application/json")
        .send()
        .await
    {
        if sub_resp.status().is_success() {
            if let Ok(v) = sub_resp.json::<Value>().await {
                if let Some(sub) = v
                    .pointer("/result/subdomain")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    deploy_url = format!("https://{project_name}.{sub}.workers.dev");
                }
            }
        }
    }

    if deploy_url.is_empty() {
        return json_response(
            400,
            &json!({
                "error": "Worker deployed but failed to retrieve workers.dev subdomain. Make sure you have setup a workers.dev subdomain in Cloudflare Dashboard."
            }),
            &[],
        );
    }

    match persist_relay_pool(&state, &project_name, &deploy_url, "cloudflare").await {
        Ok(proxy_pool) => json_response(
            201,
            &json!({ "proxyPool": proxy_pool, "deployUrl": deploy_url }),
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
    let deno_token = body
        .get("denoToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let org_domain = body
        .get("orgDomain")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let project_name = body
        .get("projectName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(default_relay_name);

    if org_domain.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Organization domain is required" }),
            &[],
        );
    }
    if deno_token.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Deno Deploy API token is required" }),
            &[],
        );
    }

    let apps_url = format!("{DENO_V2_API}/apps");
    let client = match state.http.client_for(&apps_url, None) {
        Ok(c) => c,
        Err(e) => return json_response(500, &json!({ "error": e }), &[]),
    };

    let create_res = match tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(&apps_url)
            .header("Authorization", format!("Bearer {deno_token}"))
            .header("Content-Type", "application/json")
            .json(&json!({
                "slug": project_name,
                "labels": { "custom.kind": "9router-relay" },
                "config": {
                    "install": "deno install",
                    "runtime": {
                        "type": "dynamic",
                        "entrypoint": "main.ts"
                    }
                }
            }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => return json_response(500, &json!({ "error": "Deploy failed" }), &[]),
    };

    if !create_res.status().is_success() {
        let st = create_res.status().as_u16();
        let text = create_res.text().await.unwrap_or_default();
        if st == 409 {
            return json_response(
                409,
                &json!({ "error": format!("App \"{project_name}\" already exists. Choose a different name.") }),
                &[],
            );
        }
        return json_response(
            st,
            &json!({ "error": format!("Failed to create app ({st}): {text}") }),
            &[],
        );
    }

    let app: Value = create_res.json().await.unwrap_or_else(|_| json!({}));
    let app_id = app.get("id").and_then(Value::as_str).unwrap_or("");

    let deploy_res = match tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(format!("{DENO_V2_API}/apps/{app_id}/deploy"))
            .header("Authorization", format!("Bearer {deno_token}"))
            .header("Content-Type", "application/json")
            .json(&json!({
                "assets": {
                    "main.ts": {
                        "kind": "file",
                        "content": DENO_RELAY_CODE,
                        "encoding": "utf-8"
                    }
                }
            }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => return json_response(500, &json!({ "error": "Deploy failed" }), &[]),
    };

    if !deploy_res.status().is_success() {
        let st = deploy_res.status().as_u16();
        let text = deploy_res.text().await.unwrap_or_default();
        let _ = client
            .delete(format!("{DENO_V2_API}/apps/{app_id}"))
            .header("Authorization", format!("Bearer {deno_token}"))
            .send()
            .await;
        return json_response(
            st,
            &json!({ "error": format!("Deploy failed ({st}): {text}") }),
            &[],
        );
    }

    let revision: Value = deploy_res.json().await.unwrap_or_else(|_| json!({}));
    let revision_id = revision.get("id").and_then(Value::as_str).unwrap_or("");
    let mut status = revision
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut attempts = 0usize;
    while status == "queued" || status == "building" {
        if attempts >= 30 {
            return json_response(
                500,
                &json!({ "error": "Deploy timed out after 60 seconds" }),
                &[],
            );
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let Ok(st_res) = client
            .get(format!("{DENO_V2_API}/revisions/{revision_id}"))
            .header("Authorization", format!("Bearer {deno_token}"))
            .send()
            .await
        else {
            break;
        };
        if !st_res.status().is_success() {
            break;
        }
        let st_data: Value = st_res.json().await.unwrap_or_else(|_| json!({}));
        status = st_data
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        attempts += 1;
    }

    if status != "succeeded" {
        let _ = client
            .delete(format!("{DENO_V2_API}/apps/{app_id}"))
            .header("Authorization", format!("Bearer {deno_token}"))
            .send()
            .await;
        return json_response(
            500,
            &json!({ "error": format!("Deploy failed with status: {status}") }),
            &[],
        );
    }

    let org_slug = org_domain.split('.').next().unwrap_or(org_domain);
    let deploy_url = format!("https://{project_name}.{org_slug}.deno.net");

    match persist_relay_pool(&state, &project_name, &deploy_url, "deno").await {
        Ok(proxy_pool) => json_response(
            201,
            &json!({ "proxyPool": proxy_pool, "deployUrl": deploy_url }),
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
    let vercel_token = body
        .get("vercelToken")
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_name = body
        .get("projectName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(default_relay_name);

    if vercel_token.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Vercel API token is required" }),
            &[],
        );
    }

    let url = format!("{VERCEL_API}/v13/deployments");
    let client = match state.http.client_for(&url, None) {
        Ok(c) => c,
        Err(e) => return json_response(500, &json!({ "error": e }), &[]),
    };

    let package_json = json!({ "name": project_name, "version": "1.0.0" }).to_string();
    let vercel_json =
        json!({ "rewrites": [{ "source": "/(.*)", "destination": "/api/relay" }] }).to_string();

    let deploy_res = match tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(&url)
            .header("Authorization", format!("Bearer {vercel_token}"))
            .header("Content-Type", "application/json")
            .json(&json!({
                "name": project_name,
                "files": [
                    { "file": "api/relay.js", "data": VERCEL_RELAY_FUNCTION_CODE },
                    { "file": "package.json", "data": package_json },
                    { "file": "vercel.json", "data": vercel_json }
                ],
                "projectSettings": { "framework": Value::Null },
                "target": "production"
            }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => return json_response(500, &json!({ "error": "Deploy failed" }), &[]),
    };

    if !deploy_res.status().is_success() {
        let st = deploy_res.status().as_u16();
        let err: Value = deploy_res.json().await.unwrap_or_else(|_| json!({}));
        let msg = err
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("Failed to create Vercel deployment");
        return json_response(st, &json!({ "error": msg }), &[]);
    }

    let deployment: Value = deploy_res.json().await.unwrap_or_else(|_| json!({}));
    let deployment_id = deployment
        .get("id")
        .or_else(|| deployment.get("uid"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_id = deployment
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or(&project_name);

    let _ = client
        .patch(format!("{VERCEL_API}/v9/projects/{project_id}"))
        .header("Authorization", format!("Bearer {vercel_token}"))
        .header("Content-Type", "application/json")
        .json(&json!({ "ssoProtection": Value::Null }))
        .send()
        .await;

    let started = Instant::now();
    let ready_url = loop {
        if started.elapsed() >= Duration::from_secs(120) {
            return json_response(500, &json!({ "error": "Deployment timed out" }), &[]);
        }
        let Ok(poll_res) = client
            .get(format!("{VERCEL_API}/v13/deployments/{deployment_id}"))
            .header("Authorization", format!("Bearer {vercel_token}"))
            .send()
            .await
        else {
            tokio::time::sleep(Duration::from_secs(3)).await;
            continue;
        };
        let data: Value = poll_res.json().await.unwrap_or_else(|_| json!({}));
        match data.get("readyState").and_then(Value::as_str) {
            Some("READY") => {
                let host = data.get("url").and_then(Value::as_str).unwrap_or("");
                break format!("https://{host}");
            }
            Some(state_str @ ("ERROR" | "CANCELED")) => {
                return json_response(
                    500,
                    &json!({ "error": format!("Deployment failed: {state_str}") }),
                    &[],
                );
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    };

    match persist_relay_pool(&state, &project_name, &ready_url, "vercel").await {
        Ok(proxy_pool) => json_response(
            201,
            &json!({ "proxyPool": proxy_pool, "deployUrl": ready_url }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e }), &[]),
    }
}

async fn read_netlify_error(res: reqwest::Response, fallback: &str) -> String {
    let data: Value = res.json().await.unwrap_or_else(|_| json!({}));
    data.get("message")
        .or_else(|| data.get("error"))
        .and_then(Value::as_str)
        .unwrap_or(fallback)
        .to_string()
}

/// `POST /api/proxy-pools/netlify-deploy`
pub async fn netlify_deploy(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let netlify_token = body
        .get("netlifyToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let raw_name = body
        .get("projectName")
        .or_else(|| body.get("siteName"))
        .and_then(Value::as_str);
    let site_name = sanitize_netlify_site_name(raw_name);

    if netlify_token.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Netlify API token is required" }),
            &[],
        );
    }

    let sites_url = format!("{NETLIFY_API}/sites");
    let client = match state.http.client_for(&sites_url, None) {
        Ok(c) => c,
        Err(e) => return json_response(500, &json!({ "error": e }), &[]),
    };

    let site_res = match tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(&sites_url)
            .header("Authorization", format!("Bearer {netlify_token}"))
            .header("User-Agent", "9Router")
            .header("Content-Type", "application/json")
            .json(&json!({ "name": site_name }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => return json_response(500, &json!({ "error": "Deploy failed" }), &[]),
    };

    if !site_res.status().is_success() {
        let raw_status = site_res.status().as_u16();
        let message = read_netlify_error(site_res, "Failed to create Netlify site").await;
        let status = if raw_status == 422 { 409 } else { raw_status };
        let hint = if raw_status == 422 {
            format!(" Site name \"{site_name}\" is taken — choose a different name.")
        } else {
            String::new()
        };
        return json_response(
            status,
            &json!({ "error": format!("{message}.{hint}") }),
            &[],
        );
    }

    let site: Value = site_res.json().await.unwrap_or_else(|_| json!({}));
    let site_id = site
        .get("id")
        .or_else(|| site.get("site_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let site_url = site
        .get("ssl_url")
        .or_else(|| site.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if site_id.is_empty() || site_url.is_empty() {
        return json_response(
            502,
            &json!({ "error": "Netlify site created but no site URL returned" }),
            &[],
        );
    }

    let fn_filename = format!("{NETLIFY_FUNCTION_NAME}.js");
    let zip = build_stored_zip(&[(&fn_filename, NETLIFY_RELAY_FUNCTION_CODE.as_bytes())]);
    let fn_sha256 = sha256_hex(&zip);
    let index_bytes = NETLIFY_INDEX_HTML.as_bytes();
    let index_sha1 = sha1_hex(index_bytes);

    let deploy_res = match tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(format!("{NETLIFY_API}/sites/{site_id}/deploys"))
            .header("Authorization", format!("Bearer {netlify_token}"))
            .header("User-Agent", "9Router")
            .header("Content-Type", "application/json")
            .json(&json!({
                "files": { "/index.html": index_sha1 },
                "functions": { (NETLIFY_FUNCTION_NAME): fn_sha256 }
            }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => return json_response(500, &json!({ "error": "Deploy failed" }), &[]),
    };

    if !deploy_res.status().is_success() {
        let st = deploy_res.status().as_u16();
        let message = read_netlify_error(deploy_res, "Failed to create Netlify deploy").await;
        return json_response(st, &json!({ "error": message }), &[]);
    }

    let deploy: Value = deploy_res.json().await.unwrap_or_else(|_| json!({}));
    let deploy_id = deploy.get("id").and_then(Value::as_str).unwrap_or("");
    if deploy_id.is_empty() {
        return json_response(
            502,
            &json!({ "error": "Netlify deploy created but no deploy ID returned" }),
            &[],
        );
    }

    let required_files: Vec<&str> = deploy
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let required_functions: Vec<&str> = deploy
        .get("required_functions")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    if required_files.contains(&index_sha1.as_str()) {
        if let Ok(file_res) = client
            .put(format!(
                "{NETLIFY_API}/deploys/{deploy_id}/files/index.html"
            ))
            .header("Authorization", format!("Bearer {netlify_token}"))
            .header("User-Agent", "9Router")
            .header("Content-Type", "application/octet-stream")
            .body(index_bytes.to_vec())
            .send()
            .await
        {
            if !file_res.status().is_success() {
                let st = file_res.status().as_u16();
                let message =
                    read_netlify_error(file_res, "Failed to upload site file to Netlify").await;
                return json_response(st, &json!({ "error": message }), &[]);
            }
        }
    }

    if required_functions.contains(&fn_sha256.as_str()) {
        if let Ok(fn_res) = client
            .put(format!(
                "{NETLIFY_API}/deploys/{deploy_id}/functions/{NETLIFY_FUNCTION_NAME}?runtime=js"
            ))
            .header("Authorization", format!("Bearer {netlify_token}"))
            .header("User-Agent", "9Router")
            .header("Content-Type", "application/octet-stream")
            .body(zip)
            .send()
            .await
        {
            if !fn_res.status().is_success() {
                let st = fn_res.status().as_u16();
                let message =
                    read_netlify_error(fn_res, "Failed to upload relay function to Netlify").await;
                return json_response(st, &json!({ "error": message }), &[]);
            }
        }
    }

    // Poll until ready
    let started = Instant::now();
    loop {
        if let Ok(poll_res) = client
            .get(format!("{NETLIFY_API}/deploys/{deploy_id}"))
            .header("Authorization", format!("Bearer {netlify_token}"))
            .header("User-Agent", "9Router")
            .send()
            .await
        {
            let data: Value = poll_res.json().await.unwrap_or_else(|_| json!({}));
            match data.get("state").and_then(Value::as_str) {
                Some("ready") => break,
                Some("error") => {
                    let msg = data
                        .get("error_message")
                        .and_then(Value::as_str)
                        .unwrap_or("Netlify deploy failed");
                    return json_response(500, &json!({ "error": msg }), &[]);
                }
                _ => {}
            }
        }
        if started.elapsed() > Duration::from_secs(120) {
            return json_response(500, &json!({ "error": "Netlify deploy timed out" }), &[]);
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }

    let relay_url = format!("{}{NETLIFY_FUNCTION_PATH}", site_url.trim_end_matches('/'));
    match persist_relay_pool(&state, &site_name, &relay_url, "netlify").await {
        Ok(proxy_pool) => json_response(
            201,
            &json!({ "proxyPool": proxy_pool, "deployUrl": relay_url }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e }), &[]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_standard_vector() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn stored_zip_writes_valid_headers() {
        let z = build_stored_zip(&[("relay.js", b"exports.handler = () => {};")]);
        assert_eq!(&z[0..4], b"PK\x03\x04");
        assert!(z.windows(4).any(|w| w == b"PK\x05\x06"));
    }
}
