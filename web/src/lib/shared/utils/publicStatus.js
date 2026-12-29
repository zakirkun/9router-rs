/**
 * Shared client utilities for the Public Model Status board (`/status` and `/landing`).
 * Backed by `GET /api/public/status` (unauthenticated, strictly redacted).
 */

export async function fetchPublicStatus(signal) {
  const res = await fetch("/api/public/status", {
    cache: "no-store",
    signal,
  });
  if (!res.ok) {
    throw new Error(`Gateway status unavailable (HTTP ${res.status})`);
  }
  return res.json();
}

export async function fetchAuthStatus(signal) {
  const res = await fetch("/api/auth/status", {
    cache: "no-store",
    signal,
  });
  if (!res.ok) return null;
  return res.json();
}

export async function pingModel(modelId) {
  const res = await fetch("/api/models/test", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ model: modelId, kind: "llm" }),
  });
  let data = null;
  try {
    data = await res.json();
  } catch {
    data = null;
  }
  if (!res.ok) {
    return {
      ok: false,
      status: res.status,
      latencyMs: data?.latencyMs ?? 0,
      error: data?.error || `HTTP ${res.status}`,
      note: null,
    };
  }
  return {
    ok: Boolean(data?.ok ?? data?.valid),
    status: data?.status ?? res.status,
    latencyMs: data?.latencyMs ?? 0,
    error: data?.error ?? null,
    note: data?.note ?? null,
  };
}

export function formatNumber(n) {
  if (n === null || n === undefined || Number.isNaN(Number(n))) return "0";
  return Number(n).toLocaleString();
}

export function formatCompactNumber(n) {
  const value = Number(n);
  if (!Number.isFinite(value) || value === 0) return "0";
  return new Intl.NumberFormat("en", {
    notation: "compact",
    maximumFractionDigits: 1,
  }).format(value);
}

export function formatUsd(n) {
  const value = Number(n);
  if (!Number.isFinite(value) || value <= 0) return "$0.00";
  if (value < 1) return `$${value.toFixed(4)}`;
  return `$${value.toFixed(2)}`;
}

export function formatContext(n) {
  if (!n || typeof n !== "number" || n <= 0) return "—";
  if (n >= 1_000_000) {
    const val = n / 1_000_000;
    return `${Number.isInteger(val) ? val : val.toFixed(1)}M`;
  }
  if (n >= 1_000) {
    const val = n / 1_000;
    return `${Number.isInteger(val) ? val : val.toFixed(0)}K`;
  }
  return String(n);
}

export function formatUptime(totalSeconds) {
  const secs = Math.max(0, Math.floor(Number(totalSeconds) || 0));
  const days = Math.floor(secs / 86400);
  const hours = Math.floor((secs % 86400) / 3600);
  const mins = Math.floor((secs % 3600) / 60);
  const remSecs = secs % 60;
  if (days > 0) return `${days}d ${hours}h`;
  if (hours > 0) return `${hours}h ${mins}m`;
  if (mins > 0) return `${mins}m ${String(remSecs).padStart(2, "0")}s`;
  return `${remSecs}s`;
}

export function formatRemaining(ms) {
  const totalSec = Math.max(0, Math.ceil((Number(ms) || 0) / 1000));
  const hours = Math.floor(totalSec / 3600);
  const mins = Math.floor((totalSec % 3600) / 60);
  const secs = totalSec % 60;
  if (hours > 0) return `${hours}h ${String(mins).padStart(2, "0")}m`;
  if (mins > 0) return `${mins}m ${String(secs).padStart(2, "0")}s`;
  return `${secs}s`;
}

export function getLiveRemainingMs(item, nowMs) {
  if (!item) return null;
  if (item.cooldownUntil) {
    const ms = Date.parse(item.cooldownUntil) - nowMs;
    return Number.isFinite(ms) ? Math.max(0, ms) : item.remainingMs ?? null;
  }
  return item.remainingMs ?? null;
}

export function getGatewayStatusMeta(gatewayStatus) {
  switch (gatewayStatus) {
    case "operational":
      return {
        label: "All Systems Operational",
        shortLabel: "Operational",
        variant: "success",
        dotClass: "bg-emerald-500",
        pulse: true,
      };
    case "partial":
      return {
        label: "Partial Degradation",
        shortLabel: "Partial",
        variant: "warning",
        dotClass: "bg-amber-500",
        pulse: false,
      };
    case "degraded":
      return {
        label: "Service Degraded",
        shortLabel: "Degraded",
        variant: "error",
        dotClass: "bg-red-500",
        pulse: false,
      };
    case "unconfigured":
      return {
        label: "Catalog Mode",
        shortLabel: "Catalog",
        variant: "info",
        dotClass: "bg-blue-500",
        pulse: false,
      };
    default:
      return {
        label: "Connecting",
        shortLabel: "Connecting",
        variant: "default",
        dotClass: "bg-gray-400",
        pulse: false,
      };
  }
}

export function getModelStatusMeta(status) {
  switch (status) {
    case "operational":
      return { label: "Operational", variant: "success", dotClass: "bg-emerald-500" };
    case "cooldown":
      return { label: "Cooldown", variant: "warning", dotClass: "bg-amber-500" };
    case "degraded":
      return { label: "Degraded", variant: "error", dotClass: "bg-red-500" };
    default:
      return { label: "Catalog", variant: "default", dotClass: "bg-gray-400" };
  }
}

export function buildRequestSnippets(modelId, origin = "http://localhost:20128") {
  const cleanOrigin = String(origin || "http://localhost:20128").replace(/\/+$/, "");
  const safeId = String(modelId || "");
  return {
    curl: `curl ${cleanOrigin}/v1/chat/completions \\
  -H "Content-Type: application/json" \\
  -H "Authorization: Bearer sk-9router-local" \\
  -d '{
    "model": "${safeId}",
    "stream": false,
    "messages": [
      {"role": "user", "content": "Hello from 9Router"}
    ]
  }'`,
    openaiPython: `from openai import OpenAI

client = OpenAI(
    base_url="${cleanOrigin}/v1",
    api_key="sk-9router-local",
)

resp = client.chat.completions.create(
    model="${safeId}",
    messages=[{"role": "user", "content": "Hello from 9Router"}],
    stream=True,
)
for chunk in resp:
    print(chunk.choices[0].delta.content or "", end="")`,
    openaiJs: `import OpenAI from "openai";

const client = new OpenAI({
  baseURL: "${cleanOrigin}/v1",
  apiKey: "sk-9router-local",
});

const resp = await client.chat.completions.create({
  model: "${safeId}",
  messages: [{ role: "user", content: "Hello from 9Router" }],
});
console.log(resp.choices[0].message.content);`,
    anthropic: `import anthropic

client = anthropic.Anthropic(
    base_url="${cleanOrigin}",
    api_key="sk-9router-local",
)

msg = client.messages.create(
    model="${safeId}",
    max_tokens=512,
    messages=[{"role": "user", "content": "Hello from 9Router"}],
)
print(msg.content[0].text)`,
  };
}

export function buildCliEnvSnippet(origin = "http://localhost:20128") {
  const cleanOrigin = String(origin || "http://localhost:20128").replace(/\/+$/, "");
  return [
    `export OPENAI_BASE_URL="${cleanOrigin}/v1"`,
    `export OPENAI_API_KEY="sk-9router-local"`,
    `export ANTHROPIC_BASE_URL="${cleanOrigin}"`,
    `export ANTHROPIC_API_KEY="sk-9router-local"`,
  ].join("\n");
}
