//! Axum HTTP router, URL rewrites, CORS, body limit, request tracing and guard middleware
//! (reference: `next.config.mjs`, `src/dashboardGuard.js`, `custom-server.js`).

pub mod api;
pub mod guard;
pub mod icons;
pub mod peer;
pub mod static_ui;

use crate::handlers::{
    chat, count_tokens, embeddings, gemini_native, media, media_adapters, models, systemone, video,
};
use crate::state::AppState;
use axum::extract::DefaultBodyLimit;
use axum::http::Method;
use axum::middleware;
use axum::routing::{any, get, post, put};
use axum::Router;
use tower_http::cors::{Any, CorsLayer};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::TraceLayer;

/// Build the complete HTTP application router.
pub fn build_router(state: AppState) -> Router {
    let max_body = state.config.max_body_bytes;

    let llm_routes = Router::new()
        // Chat completions (OpenAI)
        .route("/v1/chat/completions", post(chat::handle_chat))
        .route("/v1/v1/chat/completions", post(chat::handle_chat))
        .route("/api/v1/chat/completions", post(chat::handle_chat))
        // Claude Messages & count_tokens
        .route("/v1/messages", post(chat::handle_chat))
        .route("/v1/v1/messages", post(chat::handle_chat))
        .route("/api/v1/messages", post(chat::handle_chat))
        .route(
            "/v1/messages/count_tokens",
            post(count_tokens::handle_count_tokens),
        )
        .route(
            "/v1/v1/messages/count_tokens",
            post(count_tokens::handle_count_tokens),
        )
        .route(
            "/api/v1/messages/count_tokens",
            post(count_tokens::handle_count_tokens),
        )
        // OpenAI Responses API + Codex rewrites (`next.config.mjs`)
        .route("/v1/responses", post(chat::handle_chat))
        .route("/v1/v1/responses", post(chat::handle_chat))
        .route("/api/v1/responses", post(chat::handle_chat))
        .route(
            "/v1/responses/compact",
            post(media::handle_responses_compact),
        )
        .route(
            "/v1/v1/responses/compact",
            post(media::handle_responses_compact),
        )
        .route(
            "/api/v1/responses/compact",
            post(media::handle_responses_compact),
        )
        .route("/responses", post(chat::handle_chat))
        .route("/codex/{*path}", post(chat::handle_chat))
        // Ollama native client endpoints
        .route("/api/tags", get(media::handle_ollama_tags))
        .route("/api/chat", post(chat::handle_chat))
        .route("/v1/api/chat", post(chat::handle_chat))
        .route("/v1/v1/api/chat", post(chat::handle_chat))
        .route("/api/v1/api/chat", post(chat::handle_chat))
        // Media endpoints (images, TTS, STT, web fetch & search)
        .route(
            "/v1/images/generations",
            post(media::handle_images_generations),
        )
        .route(
            "/v1/v1/images/generations",
            post(media::handle_images_generations),
        )
        .route(
            "/api/v1/images/generations",
            post(media::handle_images_generations),
        )
        .route("/v1/images/edits", post(media::handle_images_edits))
        .route("/v1/v1/images/edits", post(media::handle_images_edits))
        .route("/api/v1/images/edits", post(media::handle_images_edits))
        .route("/v1/audio/speech", post(media::handle_audio_speech))
        .route("/v1/v1/audio/speech", post(media::handle_audio_speech))
        .route("/api/v1/audio/speech", post(media::handle_audio_speech))
        .route(
            "/v1/audio/transcriptions",
            post(media::handle_audio_transcriptions),
        )
        .route(
            "/v1/v1/audio/transcriptions",
            post(media::handle_audio_transcriptions),
        )
        .route(
            "/api/v1/audio/transcriptions",
            post(media::handle_audio_transcriptions),
        )
        .route("/v1/web/fetch", post(media::handle_web_fetch))
        .route("/v1/v1/web/fetch", post(media::handle_web_fetch))
        .route("/api/v1/web/fetch", post(media::handle_web_fetch))
        .route("/v1/fetch", post(media::handle_web_fetch))
        .route("/v1/v1/fetch", post(media::handle_web_fetch))
        .route("/api/v1/fetch", post(media::handle_web_fetch))
        .route("/v1/search", post(media::handle_web_search))
        .route("/v1/v1/search", post(media::handle_web_search))
        .route("/api/v1/search", post(media::handle_web_search))
        .route("/v1/audio/voices", get(media_adapters::handle_audio_voices))
        .route(
            "/v1/v1/audio/voices",
            get(media_adapters::handle_audio_voices),
        )
        .route(
            "/api/v1/audio/voices",
            get(media_adapters::handle_audio_voices),
        )
        // System One decision/extraction API
        .route("/v1/systemone", post(systemone::handle_systemone))
        .route("/v1/v1/systemone", post(systemone::handle_systemone))
        .route("/api/v1/systemone", post(systemone::handle_systemone))
        .route("/systemone", post(systemone::handle_systemone))
        // Video Generation API
        .route(
            "/v1/videos/generations",
            post(video::handle_video_generations),
        )
        .route(
            "/v1/v1/videos/generations",
            post(video::handle_video_generations),
        )
        .route(
            "/api/v1/videos/generations",
            post(video::handle_video_generations),
        )
        .route("/v1/videos/edits", post(video::handle_video_edits))
        .route("/v1/v1/videos/edits", post(video::handle_video_edits))
        .route("/api/v1/videos/edits", post(video::handle_video_edits))
        .route(
            "/v1/videos/extensions",
            post(video::handle_video_extensions),
        )
        .route(
            "/v1/v1/videos/extensions",
            post(video::handle_video_extensions),
        )
        .route(
            "/api/v1/videos/extensions",
            post(video::handle_video_extensions),
        )
        .route("/v1/videos/{id}", get(video::handle_video_get))
        .route("/v1/v1/videos/{id}", get(video::handle_video_get))
        .route("/api/v1/videos/{id}", get(video::handle_video_get))
        // Root /v1 alias (`GET` lists models per reference `api/v1/route.js`; `POST` routes chat)
        .route("/v1", get(models::handle_models).post(chat::handle_chat))
        .route("/v1/v1", get(models::handle_models).post(chat::handle_chat))
        .route(
            "/api/v1",
            get(models::handle_models).post(chat::handle_chat),
        )
        // Models (list, info, single-model lookup)
        .route("/v1/models", get(models::handle_models))
        .route("/v1/v1/models", get(models::handle_models))
        .route("/api/v1/models", get(models::handle_models))
        .route("/v1/models/info", get(models::handle_model_info))
        .route("/v1/v1/models/info", get(models::handle_model_info))
        .route("/api/v1/models/info", get(models::handle_model_info))
        .route("/v1/models/{*model}", get(models::handle_model_by_id))
        .route("/v1/v1/models/{*model}", get(models::handle_model_by_id))
        .route("/api/v1/models/{*model}", get(models::handle_model_by_id))
        // Embeddings
        .route("/v1/embeddings", post(embeddings::handle_embeddings))
        .route("/v1/v1/embeddings", post(embeddings::handle_embeddings))
        .route("/api/v1/embeddings", post(embeddings::handle_embeddings))
        // Gemini native `/v1beta/models/*`
        .route("/v1beta/models", get(models::handle_gemini_models))
        .route("/api/v1beta/models", get(models::handle_gemini_models))
        .route(
            "/v1beta/models/{*path}",
            post(gemini_native::handle_gemini_native),
        )
        .route(
            "/api/v1beta/models/{*path}",
            post(gemini_native::handle_gemini_native),
        );

    let api_routes = Router::new()
        // Public health / bootstrap / version / status board
        .route("/api/health", get(api::misc::health))
        .route("/api/init", get(api::misc::init))
        .route("/api/version", get(api::misc::version))
        .route("/api/public/status", get(api::status::public_status))
        // Media Provider TTS catalog routes (exact reference paths)
        .route(
            "/api/media-providers/tts/voices",
            get(media_adapters::handle_media_tts_voices),
        )
        .route(
            "/api/media-providers/tts/deepgram/voices",
            get(media_adapters::handle_deepgram_tts_voices),
        )
        .route(
            "/api/media-providers/tts/elevenlabs/voices",
            get(media_adapters::handle_elevenlabs_voices),
        )
        .route(
            "/api/media-providers/tts/elevenlabs/models",
            get(media_adapters::handle_elevenlabs_models),
        )
        .route(
            "/api/media-providers/tts/inworld/voices",
            get(media_adapters::handle_inworld_tts_voices),
        )
        .route(
            "/api/media-providers/tts/minimax/voices",
            get(media_adapters::handle_minimax_tts_voices),
        )
        .route(
            "/api/settings/require-login",
            get(api::settings::get_require_login),
        )
        // Auth + Enterprise SSO (OIDC & SAML 2.0)
        .route("/api/auth/login", post(api::auth::login))
        .route("/api/auth/logout", post(api::auth::logout))
        .route("/api/auth/status", get(api::auth::status))
        .route("/api/auth/reset-password", post(api::auth::reset_password))
        .route("/api/auth/oidc/start", get(api::sso::oidc_start))
        .route("/api/auth/oidc/callback", get(api::sso::oidc_callback))
        .route("/api/auth/oidc/test", post(api::sso::oidc_test))
        .route("/api/auth/saml/start", get(api::sso::saml_start))
        .route("/api/auth/saml/acs", post(api::sso::saml_acs))
        .route("/api/auth/saml/metadata", get(api::sso::saml_metadata))
        .route("/api/auth/saml/test", post(api::sso::saml_test))
        // Settings, database export/import & proxy test
        .route(
            "/api/settings",
            get(api::settings::get_settings).patch(api::settings::patch_settings),
        )
        .route(
            "/api/settings/database",
            get(api::database::export_database).post(api::database::import_database),
        )
        .route(
            "/api/settings/proxy-test",
            post(api::proxy_pools::test_outbound_proxy),
        )
        // Shutdown & Update
        .route("/api/shutdown", post(api::misc::shutdown))
        .route("/api/version/shutdown", post(api::misc::version_shutdown))
        .route(
            "/api/version/update",
            post(api::aux_services::version_update),
        )
        // Pricing
        .route(
            "/api/pricing",
            get(api::pricing::get_pricing)
                .patch(api::pricing::patch_pricing)
                .delete(api::pricing::delete_pricing),
        )
        // Proxy pools + serverless relay deployers (static paths before {id})
        .route(
            "/api/proxy-pools",
            get(api::proxy_pools::list_proxy_pools).post(api::proxy_pools::create_proxy_pool),
        )
        .route(
            "/api/proxy-pools/cloudflare-deploy",
            post(api::proxy_deploy::cloudflare_deploy),
        )
        .route(
            "/api/proxy-pools/deno-deploy",
            post(api::proxy_deploy::deno_deploy),
        )
        .route(
            "/api/proxy-pools/netlify-deploy",
            post(api::proxy_deploy::netlify_deploy),
        )
        .route(
            "/api/proxy-pools/vercel-deploy",
            post(api::proxy_deploy::vercel_deploy),
        )
        .route(
            "/api/proxy-pools/{id}",
            get(api::proxy_pools::get_proxy_pool)
                .put(api::proxy_pools::update_proxy_pool)
                .delete(api::proxy_pools::delete_proxy_pool),
        )
        .route(
            "/api/proxy-pools/{id}/test",
            post(api::proxy_pools::test_proxy_pool),
        )
        // API Keys
        .route(
            "/api/keys",
            get(api::keys::list_keys).post(api::keys::create_key),
        )
        .route(
            "/api/keys/{id}",
            get(api::keys::get_key)
                .put(api::keys::update_key)
                .delete(api::keys::delete_key),
        )
        // Organizations + organization API keys (additive fork extension)
        .route(
            "/api/organizations",
            get(api::organizations::list_organizations)
                .post(api::organizations::create_organization),
        )
        .route(
            "/api/organizations/{id}",
            get(api::organizations::get_organization)
                .put(api::organizations::update_organization)
                .delete(api::organizations::delete_organization),
        )
        .route(
            "/api/organizations/{id}/keys",
            get(api::organizations::list_organization_keys)
                .post(api::organizations::create_organization_key),
        )
        // Combos + presets
        .route(
            "/api/combos",
            get(api::combos::list_combos).post(api::combos::create_combo),
        )
        .route(
            "/api/combos/presets",
            get(api::combos::preview_presets).post(api::combos::create_presets),
        )
        .route(
            "/api/combos/{id}",
            get(api::combos::get_combo)
                .put(api::combos::update_combo)
                .delete(api::combos::delete_combo),
        )
        // Models management (catalog, catalog-sync, aliases, custom, disabled, availability, kind-dispatched live test)
        .route(
            "/api/models",
            get(api::models_mgmt::list_all_models_catalog).put(api::models_mgmt::put_models_alias),
        )
        .route(
            "/api/models/catalog-sync",
            get(api::models_mgmt::catalog_sync_get).post(api::models_mgmt::catalog_sync_post),
        )
        .route(
            "/api/models/alias",
            get(api::misc::get_aliases)
                .put(api::misc::set_alias)
                .delete(api::misc::delete_alias),
        )
        .route(
            "/api/models/custom",
            get(api::models_mgmt::list_custom_models)
                .post(api::models_mgmt::add_custom_model)
                .delete(api::models_mgmt::delete_custom_model),
        )
        .route(
            "/api/models/disabled",
            get(api::models_mgmt::get_disabled_models)
                .post(api::models_mgmt::disable_models)
                .delete(api::models_mgmt::enable_models),
        )
        .route(
            "/api/models/availability",
            get(api::availability::get_availability).post(api::availability::post_availability),
        )
        .route(
            "/api/models/test",
            post(api::providers_ext::test_model_by_kind),
        )
        // Translator live debugger, console logs, stage files & live send
        .route(
            "/api/translator/translate",
            post(api::translator::translate_step),
        )
        .route(
            "/api/translator/console-logs",
            get(api::translator::get_console_logs).delete(api::translator::clear_console_logs),
        )
        .route(
            "/api/translator/console-logs/stream",
            get(api::translator::stream_console_logs),
        )
        .route(
            "/api/translator/load",
            get(api::translator::load_stage_file),
        )
        .route(
            "/api/translator/save",
            post(api::translator::save_stage_file),
        )
        .route("/api/translator/send", post(api::translator::send_live))
        // Locale
        .route(
            "/api/locale",
            get(api::misc::get_locale).post(api::misc::set_locale),
        )
        // Static OAuth / token import endpoints + local auto-imports (before dynamic {provider}/{action})
        .route(
            "/api/oauth/codex/import-token",
            post(api::oauth_import::codex_import_token),
        )
        .route(
            "/api/oauth/codex/bulk-import",
            post(api::oauth_import::codex_bulk_import),
        )
        .route(
            "/api/oauth/commandcode/auto-import",
            get(api::oauth_import::commandcode_auto_import),
        )
        .route(
            "/api/oauth/cursor/auto-import",
            get(api::oauth_import::cursor_auto_import),
        )
        .route(
            "/api/oauth/cursor/import",
            get(api::oauth_import::cursor_import_get).post(api::oauth_import::cursor_import),
        )
        .route("/api/oauth/gitlab/pat", post(api::oauth_import::gitlab_pat))
        .route(
            "/api/oauth/grok-cli/bulk-import",
            post(api::oauth_import::grok_cli_bulk_import),
        )
        .route(
            "/api/oauth/iflow/cookie",
            post(api::oauth_import::iflow_cookie),
        )
        .route(
            "/api/oauth/kiro/api-key",
            post(api::oauth_import::kiro_api_key),
        )
        .route(
            "/api/oauth/kiro/auto-import",
            get(api::oauth_import::kiro_auto_import),
        )
        .route(
            "/api/oauth/kiro/import",
            post(api::oauth_import::kiro_import),
        )
        .route(
            "/api/oauth/kiro/import-cli-proxy",
            post(api::oauth_import::kiro_import_cli_proxy),
        )
        .route(
            "/api/oauth/kiro/social-authorize",
            get(api::oauth_import::kiro_social_authorize),
        )
        .route(
            "/api/oauth/kiro/social-exchange",
            post(api::oauth_import::kiro_social_exchange),
        )
        .route(
            "/api/oauth/xiaomi-mimo/api-key",
            post(api::oauth_import::xiaomi_mimo_api_key),
        )
        .route(
            "/api/oauth/xiaomi-mimo/auto-import",
            get(api::oauth_import::xiaomi_mimo_auto_import),
        )
        .route(
            "/api/oauth/xiaomi-mimo/login/start",
            post(api::oauth_import::xiaomi_mimo_login_start),
        )
        .route(
            "/api/oauth/xiaomi-mimo/login/status",
            get(api::oauth_import::xiaomi_mimo_login_status),
        )
        .route(
            "/api/oauth/zed/auto-import",
            get(api::oauth_import::zed_auto_import),
        )
        .route("/api/oauth/zed/import", post(api::oauth_import::zed_import))
        // Dynamic interactive OAuth engine (`authorize`, `exchange`, `device-code`, `poll`, `start-proxy`, ...)
        .route(
            "/api/oauth/{provider}/{action}",
            get(api::oauth_engine::oauth_action_get).post(api::oauth_engine::oauth_action_post),
        )
        // Provider connections (static paths before {id})
        .route(
            "/api/providers",
            get(api::providers::list_providers).post(api::providers::create_provider),
        )
        .route(
            "/api/providers/client",
            get(api::providers_ext::list_client_providers),
        )
        .route(
            "/api/providers/kilo/free-models",
            get(api::providers_ext::kilo_free_models),
        )
        .route(
            "/api/providers/suggested-models",
            get(api::providers_ext::suggested_models),
        )
        .route(
            "/api/providers/validate",
            post(api::providers::validate_provider),
        )
        .route(
            "/api/providers/test-batch",
            post(api::providers::test_batch),
        )
        .route(
            "/api/providers/reorder",
            post(api::providers::reorder_providers),
        )
        .route(
            "/api/providers/web-login",
            get(api::aux_services::providers_web_login_get)
                .post(api::aux_services::providers_web_login_post)
                .delete(api::aux_services::providers_web_login_delete),
        )
        .route(
            "/api/providers/{id}",
            get(api::providers::get_provider)
                .put(api::providers::update_provider)
                .delete(api::providers::delete_provider),
        )
        .route(
            "/api/providers/{id}/models",
            get(api::providers_ext::provider_models_live)
                .post(api::providers_ext::provider_models_refresh),
        )
        .route(
            "/api/providers/{id}/test-models",
            post(api::providers_ext::test_provider_models),
        )
        .route(
            "/api/providers/{id}/test",
            post(api::providers::test_provider),
        )
        .route(
            "/api/providers/{id}/overrides",
            get(api::providers::get_provider_overrides)
                .put(api::providers::update_provider_overrides),
        )
        // Provider nodes
        .route(
            "/api/provider-nodes",
            get(api::nodes::list_nodes).post(api::nodes::create_node),
        )
        .route(
            "/api/provider-nodes/validate",
            post(api::nodes::validate_node),
        )
        .route(
            "/api/provider-nodes/{id}",
            put(api::nodes::update_node).delete(api::nodes::delete_node),
        )
        // Usage, live quotas & observability (static paths before {connection_id})
        .route("/api/usage/history", get(api::misc::usage_history))
        .route("/api/usage/keys", get(api::misc::usage_keys))
        .route("/api/usage/stats", get(api::misc::usage_stats))
        .route("/api/usage/chart", get(api::misc::usage_chart))
        .route("/api/usage/providers", get(api::misc::usage_providers))
        .route("/api/usage/stream", get(api::usage_live::usage_stream_live))
        .route("/api/usage/logs", get(api::usage_live::usage_live_logs))
        .route(
            "/api/usage/request-logs",
            get(api::usage_live::usage_live_logs),
        )
        .route(
            "/api/usage/request-details",
            get(api::misc::usage_request_details),
        )
        .route(
            "/api/usage/{connection_id}",
            get(api::usage_live::connection_usage),
        )
        .route(
            "/api/usage/{connection_id}/claude-reset",
            post(api::usage_live::claude_reset),
        )
        .route(
            "/api/usage/{connection_id}/codex-reset-credits",
            get(api::usage_live::codex_reset_credits_get)
                .post(api::usage_live::codex_reset_credits_post),
        )
        // CLI tools settings, profiles, Cowork MCP registry & Antigravity MITM (all 27 reference routes)
        .route(
            "/api/cli-tools/all-statuses",
            get(api::cli_tools::all_statuses),
        )
        .route(
            "/api/cli-tools/antigravity-mitm",
            get(api::cli_tools::antigravity_mitm_get)
                .post(api::cli_tools::antigravity_mitm_post)
                .delete(api::cli_tools::antigravity_mitm_delete)
                .patch(api::cli_tools::antigravity_mitm_patch),
        )
        .route(
            "/api/cli-tools/antigravity-mitm/alias",
            get(api::cli_tools::antigravity_mitm_alias_get)
                .put(api::cli_tools::antigravity_mitm_alias_put),
        )
        .route(
            "/api/cli-tools/claude-settings",
            get(api::cli_tools::claude_settings_get)
                .post(api::cli_tools::claude_settings_post)
                .delete(api::cli_tools::claude_settings_delete),
        )
        .route(
            "/api/cli-tools/cline-settings",
            get(api::cli_tools::cline_settings_get)
                .post(api::cli_tools::cline_settings_post)
                .delete(api::cli_tools::cline_settings_delete),
        )
        .route(
            "/api/cli-tools/codewhale-settings",
            get(api::cli_tools::codewhale_settings_get)
                .post(api::cli_tools::codewhale_settings_post)
                .delete(api::cli_tools::codewhale_settings_delete),
        )
        .route(
            "/api/cli-tools/codex-profiles",
            get(api::cli_tools::codex_profiles_get)
                .post(api::cli_tools::codex_profiles_post)
                .delete(api::cli_tools::codex_profiles_delete),
        )
        .route(
            "/api/cli-tools/codex-settings",
            get(api::cli_tools::codex_settings_get)
                .post(api::cli_tools::codex_settings_post)
                .delete(api::cli_tools::codex_settings_delete),
        )
        .route(
            "/api/cli-tools/copilot-settings",
            get(api::cli_tools::copilot_settings_get)
                .post(api::cli_tools::copilot_settings_post)
                .delete(api::cli_tools::copilot_settings_delete),
        )
        .route(
            "/api/cli-tools/cowork-mcp-registry",
            get(api::cli_tools::cowork_mcp_registry),
        )
        .route(
            "/api/cli-tools/cowork-mcp-tools",
            post(api::cli_tools::cowork_mcp_tools),
        )
        .route(
            "/api/cli-tools/cowork-settings",
            get(api::cli_tools::cowork_settings_get)
                .post(api::cli_tools::cowork_settings_post)
                .delete(api::cli_tools::cowork_settings_delete),
        )
        .route(
            "/api/cli-tools/crush-settings",
            get(api::cli_tools::crush_settings_get)
                .post(api::cli_tools::crush_settings_post)
                .delete(api::cli_tools::crush_settings_delete),
        )
        .route(
            "/api/cli-tools/deepseek-tui-settings",
            get(api::cli_tools::deepseek_tui_settings_get)
                .post(api::cli_tools::deepseek_tui_settings_post)
                .delete(api::cli_tools::deepseek_tui_settings_delete),
        )
        .route(
            "/api/cli-tools/devin-settings",
            get(api::cli_tools::devin_settings_get),
        )
        .route(
            "/api/cli-tools/droid-settings",
            get(api::cli_tools::droid_settings_get)
                .post(api::cli_tools::droid_settings_post)
                .delete(api::cli_tools::droid_settings_delete),
        )
        .route(
            "/api/cli-tools/forge-settings",
            get(api::cli_tools::forge_settings_get)
                .post(api::cli_tools::forge_settings_post)
                .delete(api::cli_tools::forge_settings_delete),
        )
        .route(
            "/api/cli-tools/grok-build-settings",
            get(api::cli_tools::grok_build_settings_get)
                .post(api::cli_tools::grok_build_settings_post)
                .delete(api::cli_tools::grok_build_settings_delete),
        )
        .route(
            "/api/cli-tools/hermes-profiles",
            get(api::cli_tools::hermes_profiles_get),
        )
        .route(
            "/api/cli-tools/hermes-settings",
            get(api::cli_tools::hermes_settings_get)
                .post(api::cli_tools::hermes_settings_post)
                .delete(api::cli_tools::hermes_settings_delete),
        )
        .route(
            "/api/cli-tools/jcode-settings",
            get(api::cli_tools::jcode_settings_get)
                .post(api::cli_tools::jcode_settings_post)
                .delete(api::cli_tools::jcode_settings_delete),
        )
        .route(
            "/api/cli-tools/kilo-settings",
            get(api::cli_tools::kilo_settings_get)
                .post(api::cli_tools::kilo_settings_post)
                .delete(api::cli_tools::kilo_settings_delete),
        )
        .route(
            "/api/cli-tools/omp-settings",
            get(api::cli_tools::omp_settings_get)
                .post(api::cli_tools::omp_settings_post)
                .delete(api::cli_tools::omp_settings_delete),
        )
        .route(
            "/api/cli-tools/openclaw-settings",
            get(api::cli_tools::openclaw_settings_get)
                .post(api::cli_tools::openclaw_settings_post)
                .delete(api::cli_tools::openclaw_settings_delete),
        )
        .route(
            "/api/cli-tools/opencode-settings",
            get(api::cli_tools::opencode_settings_get)
                .post(api::cli_tools::opencode_settings_post)
                .patch(api::cli_tools::opencode_settings_patch)
                .delete(api::cli_tools::opencode_settings_delete),
        )
        .route(
            "/api/cli-tools/pi-settings",
            get(api::cli_tools::pi_settings_get)
                .post(api::cli_tools::pi_settings_post)
                .delete(api::cli_tools::pi_settings_delete),
        )
        .route(
            "/api/cli-tools/smelt-settings",
            get(api::cli_tools::smelt_settings_get)
                .post(api::cli_tools::smelt_settings_post)
                .delete(api::cli_tools::smelt_settings_delete),
        )
        // Local-only MCP stdio-to-SSE bridge
        .route("/api/mcp/{plugin}/sse", get(api::mcp::mcp_sse))
        .route("/api/mcp/{plugin}/message", post(api::mcp::mcp_message))
        // Tunnel & Tailscale manager
        .route("/api/tunnel/status", get(api::aux_services::tunnel_status))
        .route("/api/tunnel/enable", post(api::aux_services::tunnel_enable))
        .route(
            "/api/tunnel/disable",
            post(api::aux_services::tunnel_disable),
        )
        .route(
            "/api/tunnel/tailscale-check",
            get(api::aux_services::tailscale_check),
        )
        .route(
            "/api/tunnel/tailscale-enable",
            post(api::aux_services::tailscale_enable),
        )
        .route(
            "/api/tunnel/tailscale-disable",
            post(api::aux_services::tailscale_disable),
        )
        .route(
            "/api/tunnel/tailscale-install",
            post(api::aux_services::tailscale_install),
        )
        // Headroom proxy manager
        .route(
            "/api/headroom/status",
            get(api::aux_services::headroom_status),
        )
        .route(
            "/api/headroom/start",
            post(api::aux_services::headroom_start),
        )
        .route("/api/headroom/stop", post(api::aux_services::headroom_stop))
        .route(
            "/api/headroom/restart",
            post(api::aux_services::headroom_restart),
        )
        .route(
            "/api/headroom/extras",
            get(api::aux_services::headroom_extras_get)
                .post(api::aux_services::headroom_extras_post)
                .delete(api::aux_services::headroom_extras_delete),
        )
        .route(
            "/api/headroom/proxy/{*path}",
            any(api::aux_services::headroom_proxy),
        )
        // pxpipe manager
        .route("/api/pxpipe/status", get(api::aux_services::pxpipe_status))
        .route(
            "/api/pxpipe/health",
            get(api::aux_services::pxpipe_health).post(api::aux_services::pxpipe_health),
        )
        .route("/api/pxpipe/stats", get(api::aux_services::pxpipe_stats))
        .route("/api/pxpipe/logs", get(api::aux_services::pxpipe_logs))
        .route(
            "/api/pxpipe/install",
            post(api::aux_services::pxpipe_install),
        )
        .route("/api/pxpipe/start", post(api::aux_services::pxpipe_action))
        .route("/api/pxpipe/stop", post(api::aux_services::pxpipe_action))
        .route(
            "/api/pxpipe/restart",
            post(api::aux_services::pxpipe_action),
        );

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(Any);

    let x_request_id = axum::http::HeaderName::from_static("x-request-id");

    Router::new()
        .merge(llm_routes)
        .merge(api_routes)
        .fallback(any(static_ui::serve_static_or_embedded))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            guard::dashboard_guard,
        ))
        .layer(cors)
        .layer(DefaultBodyLimit::max(max_body))
        .layer(
            TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<_>| {
                let req_id = req
                    .headers()
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-");
                tracing::info_span!(
                    "http_request",
                    request_id = %req_id,
                    method = %req.method(),
                    uri = %req.uri().path(),
                )
            }),
        )
        .layer(PropagateRequestIdLayer::new(x_request_id.clone()))
        .layer(SetRequestIdLayer::new(x_request_id, MakeRequestUuid))
        .with_state(state)
}
