//! Provider & model brand icon resolution.
//!
//! The icon files are the unmodified reference `public/providers/*` assets (plus favicon,
//! PWA icons, backgrounds and i18n literals), copied into `web/static/` and compiled into
//! the binary through [`crate::server::static_ui`]. Resolution mirrors the reference
//! (`src/shared/utils/providerIcon.js` aliases and `providers/page.js#getHeaderIconPath`
//! compatible-node marks), with two Rust-side refinements:
//! - only icons that actually exist in the embedded bundle are returned (no 404 probing),
//! - SVG-only marks (`codewhale`, `pi`, `smelt`, ...) are found when no PNG exists.

use crate::registry;
use crate::server::static_ui::embedded_asset_exists;

/// `ICON_ALIASES` from `src/shared/utils/providerIcon.js` (related brands share a mark).
const ICON_ALIASES: &[(&str, &str)] = &[
    ("perplexity-agent", "perplexity"),
    ("gitlab-duo", "gitlab"),
    ("vercel-ai-gateway", "vercel"),
    ("ollama-search", "ollama"),
    ("minimax-code", "minimax"),
    ("minimax-code-global", "minimax"),
    ("opencode-zen", "opencode"),
    ("deepseek-web", "deepseek"),
    ("muse-web", "muse"),
    ("gemini-web", "gemini"),
    ("chatgpt-web", "openai"),
    ("chatgpt", "openai"),
];

/// Model-family marks used when a model is served through an aggregator/reseller
/// provider (OpenRouter, Copilot, OpenCode, Kilo, ...). Order matters: first match wins.
const MODEL_FAMILY_ICONS: &[(&str, &str)] = &[
    ("claude", "claude"),
    ("gpt-", "openai"),
    ("chatgpt", "openai"),
    ("codex", "codex"),
    ("o1", "openai"),
    ("o3", "openai"),
    ("o4-", "openai"),
    ("gemini", "gemini"),
    ("gemma", "gemini"),
    ("grok", "xai"),
    ("deepseek", "deepseek"),
    ("qwen", "qwen"),
    ("qwq", "qwen"),
    ("glm", "glm"),
    ("kimi", "kimi"),
    ("moonshot", "kimi"),
    ("mistral", "mistral"),
    ("codestral", "mistral"),
    ("devstral", "mistral"),
    ("magistral", "mistral"),
    ("minimax", "minimax"),
    ("mimo", "xiaomi-mimo"),
    ("command-", "cohere"),
    ("nemotron", "nvidia"),
    ("sonar", "perplexity"),
    ("hermes", "nous"),
];

fn normalize(id: &str) -> String {
    id.trim().to_ascii_lowercase()
}

/// Resolve a provider id (or alias) to its icon file stem after brand aliasing.
pub fn resolve_icon_id(provider_id: &str) -> String {
    let id = normalize(provider_id);
    if id.is_empty() {
        return id;
    }
    if registry::is_openai_compatible(&id) {
        return if id.starts_with("openai-compatible-responses-") {
            "oai-r".to_string()
        } else {
            "oai-cc".to_string()
        };
    }
    if registry::is_anthropic_compatible(&id) {
        return "anthropic-m".to_string();
    }
    if registry::is_custom_embedding(&id) {
        return "selfhosted-embedding".to_string();
    }
    if let Some((_, target)) = ICON_ALIASES.iter().find(|(from, _)| *from == id) {
        return (*target).to_string();
    }
    id
}

fn icon_url_for_stem(stem: &str) -> Option<String> {
    if stem.is_empty()
        || !stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        || stem.contains("..")
    {
        return None;
    }
    ["png", "svg"].iter().find_map(|ext| {
        let rel = format!("providers/{stem}.{ext}");
        embedded_asset_exists(&rel).then(|| format!("/{rel}"))
    })
}

/// `/providers/{id}.png|svg` for a provider (id or alias), or `None` when no mark ships.
pub fn provider_icon_url(provider_id: &str) -> Option<String> {
    let stem = resolve_icon_id(provider_id);
    icon_url_for_stem(&stem).or_else(|| {
        // Fall back to the canonical id <-> alias counterpart (e.g. `cc` -> `claude`).
        let id = normalize(provider_id);
        let canonical = registry::resolve_provider_alias(&id);
        let alias = registry::provider_alias(&canonical);
        [canonical, alias]
            .into_iter()
            .filter(|c| *c != id)
            .find_map(|c| icon_url_for_stem(&resolve_icon_id(&c)))
    })
}

/// Icon for a specific model: the model family's mark when recognisable, otherwise the
/// serving provider's mark.
pub fn model_icon_url(provider_id: &str, model_id: &str) -> Option<String> {
    let short = model_id
        .rsplit_once('/')
        .map(|(_, m)| m)
        .unwrap_or(model_id)
        .to_ascii_lowercase();
    MODEL_FAMILY_ICONS
        .iter()
        .filter(|(needle, _)| {
            short.starts_with(needle)
                || short.contains(&format!("-{needle}"))
                || (needle.len() > 3 && short.contains(needle))
        })
        .find_map(|(_, stem)| icon_url_for_stem(stem))
        .or_else(|| provider_icon_url(provider_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_aliases_and_compatible_nodes() {
        assert_eq!(resolve_icon_id("ChatGPT-Web"), "openai");
        assert_eq!(resolve_icon_id("minimax-code-global"), "minimax");
        assert_eq!(resolve_icon_id("openai-compatible-chat-abc"), "oai-cc");
        assert_eq!(resolve_icon_id("openai-compatible-responses-abc"), "oai-r");
        assert_eq!(resolve_icon_id("anthropic-compatible-xyz"), "anthropic-m");
        assert_eq!(resolve_icon_id("openai"), "openai");
        assert_eq!(resolve_icon_id("  "), "");
    }

    #[test]
    fn rejects_unsafe_stems() {
        assert_eq!(icon_url_for_stem("../secret"), None);
        assert_eq!(icon_url_for_stem("a/b"), None);
        assert_eq!(icon_url_for_stem(""), None);
    }
}
