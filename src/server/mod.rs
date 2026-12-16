//! Axum HTTP router, URL rewrites, CORS, body limit, request tracing and guard middleware
//! (reference: `next.config.mjs`, `src/dashboardGuard.js`, `custom-server.js`).

pub mod api;
pub mod guard;
pub mod peer;
pub mod static_ui;

use crate::handlers::{chat, count_tokens, embeddings, gemini_native, media, models};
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
            "/api/v1/responses/compact",
            post(media::handle_responses_compact),
        )
        .route("/responses", post(chat::handle_chat))
        .route("/codex/{*path}", post(chat::handle_chat))
        // Ollama native client endpoints
        .route("/api/tags", get(media::handle_ollama_tags))
        .route("/api/chat", post(chat::handle_chat))
        .route("/v1/api/chat", post(chat::handle_chat))
        .route("/api/v1/api/chat", post(chat::handle_chat))
        // Media endpoints (images, TTS)
        .route(
            "/v1/images/generations",
            post(media::handle_images_generations),
        )
        .route(
            "/api/v1/images/generations",
            post(media::handle_images_generations),
        )
        .route("/v1/audio/speech", post(media::handle_audio_speech))
        .route("/api/v1/audio/speech", post(media::handle_audio_speech))
        // Root /v1 alias (used by some OpenAI-compatible clients)
        .route("/v1", post(chat::handle_chat))
        .route("/v1/v1", post(chat::handle_chat))
        .route("/api/v1", post(chat::handle_chat))
        // Models
        .route("/v1/models", get(models::handle_models))
        .route("/v1/v1/models", get(models::handle_models))
        .route("/api/v1/models", get(models::handle_models))
        // Embeddings
        .route("/v1/embeddings", post(embeddings::handle_embeddings))
        .route("/v1/v1/embeddings", post(embeddings::handle_embeddings))
        .route("/api/v1/embeddings", post(embeddings::handle_embeddings))
        // Gemini native `/v1beta/models/*`
        .route("/v1beta/models", get(models::handle_models))
        .route("/api/v1beta/models", get(models::handle_models))
        .route(
            "/v1beta/models/{*path}",
            post(gemini_native::handle_gemini_native),
        )
        .route(
            "/api/v1beta/models/{*path}",
            post(gemini_native::handle_gemini_native),
        );

    let api_routes = Router::new()
        // Public health / bootstrap / version
        .route("/api/health", get(api::misc::health))
        .route("/api/init", get(api::misc::init))
        .route("/api/version", get(api::misc::version))
        .route(
            "/api/settings/require-login",
            get(api::settings::get_require_login),
        )
        // Auth
        .route("/api/auth/login", post(api::auth::login))
        .route("/api/auth/logout", post(api::auth::logout))
        .route("/api/auth/status", get(api::auth::status))
        .route("/api/auth/reset-password", post(api::auth::reset_password))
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
        // Shutdown
        .route("/api/shutdown", post(api::misc::shutdown))
        .route("/api/version/shutdown", post(api::misc::shutdown))
        // Pricing
        .route(
            "/api/pricing",
            get(api::pricing::get_pricing)
                .patch(api::pricing::patch_pricing)
                .delete(api::pricing::delete_pricing),
        )
        // Proxy pools
        .route(
            "/api/proxy-pools",
            get(api::proxy_pools::list_proxy_pools).post(api::proxy_pools::create_proxy_pool),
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
        // Combos
        .route(
            "/api/combos",
            get(api::combos::list_combos).post(api::combos::create_combo),
        )
        .route(
            "/api/combos/{id}",
            get(api::combos::get_combo)
                .put(api::combos::update_combo)
                .delete(api::combos::delete_combo),
        )
        // Models management (aliases, custom models, disabled models)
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
        // Provider connections
        .route(
            "/api/providers",
            get(api::providers::list_providers).post(api::providers::create_provider),
        )
        .route(
            "/api/providers/{id}",
            get(api::providers::get_provider)
                .put(api::providers::update_provider)
                .delete(api::providers::delete_provider),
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
            "/api/provider-nodes/{id}",
            put(api::nodes::update_node).delete(api::nodes::delete_node),
        )
        // Usage & observability
        .route("/api/usage/history", get(api::misc::usage_history))
        .route("/api/usage/stats", get(api::misc::usage_stats))
        .route("/api/usage/chart", get(api::misc::usage_chart))
        .route("/api/usage/providers", get(api::misc::usage_providers))
        .route(
            "/api/usage/request-details",
            get(api::misc::usage_request_details),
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
