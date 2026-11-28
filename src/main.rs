mod aaguid_names;
mod auth;
mod db;
mod forge;
mod mds;
mod railway;
mod webhook;

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::Router;
use rust_embed::Embed;
use tokio::signal;
use tracing::{error, info};

#[derive(Embed)]
#[folder = "web/"]
struct Assets;

pub struct AppState {
    pub db: db::Database,
    pub forge_url: String,
    pub forge_token: Option<String>,
    pub railway_token: String,
    pub railway_token_type: String,
    /// Railway's auto-injected IDs (only present when deployed on Railway).
    pub railway_service_id: Option<String>,
    pub railway_project_id: Option<String>,
    pub railway_environment_id: Option<String>,
    pub http: reqwest::Client,
    pub webauthn: Arc<webauthn_rs::prelude::Webauthn>,
    /// Monotonic counter incremented on every mapping change (create, delete, orphan cleanup).
    /// Frontend uses this to detect stale state and refresh.
    pub data_version: AtomicU64,
    /// FIDO MDS-derived AAGUID -> authenticator description map. Populated
    /// asynchronously after startup; empty until then.
    pub mds: Arc<mds::MdsCache>,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "railway_gitea_bridge=info".into()),
        )
        .init();

    let db_path = std::env::var("DATA_DIR").unwrap_or_else(|_| "/data".into());
    let db_file = format!("{db_path}/bridge.db");

    let db = match db::Database::open(&db_file) {
        Ok(db) => db,
        Err(e) => {
            error!("Failed to open database at {db_file}: {e}");
            std::process::exit(1);
        }
    };

    let railway_token = std::env::var("RAILWAY_TOKEN").unwrap_or_default();
    if railway_token.is_empty() {
        error!("RAILWAY_TOKEN is required");
        std::process::exit(1);
    }

    let forge_url = std::env::var("GITEA_URL").unwrap_or_else(|_| "https://codeberg.org".into());
    let forge_token = std::env::var("GITEA_TOKEN").ok();

    if forge_token.is_none() {
        info!("GITEA_TOKEN not set - forge API features (list repos, auto-webhook) disabled");
    }

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);

    let webauthn = auth::build_webauthn(port);
    let http = reqwest::Client::new();

    // Detect token type at startup (best-effort, don't block on failure)
    let railway_token_type = match railway::detect_token_type(&http, &railway_token).await {
        Ok(tt) => {
            match &tt {
                railway::TokenType::Account => info!("Railway token: account-level"),
                railway::TokenType::Project(id) => {
                    info!("Railway token: project-scoped (project {id}) - multi-project features limited");
                }
            }
            tt.as_str().to_string()
        }
        Err(e) => {
            tracing::warn!("Could not detect Railway token type: {e}");
            "unknown".to_string()
        }
    };

    // Railway auto-injects these when deployed on Railway
    let railway_service_id = std::env::var("RAILWAY_SERVICE_ID").ok();
    let railway_project_id = std::env::var("RAILWAY_PROJECT_ID").ok();
    let railway_environment_id = std::env::var("RAILWAY_ENVIRONMENT_ID").ok();

    let mds_cache = Arc::new(mds::MdsCache::new());

    let state = Arc::new(AppState {
        db,
        forge_url,
        forge_token,
        railway_token,
        railway_token_type,
        railway_service_id,
        railway_project_id,
        railway_environment_id,
        http: http.clone(),
        webauthn,
        data_version: AtomicU64::new(0),
        mds: mds_cache.clone(),
    });

    // Validate mappings in background (detects orphaned services deleted from Railway).
    // Runs on every startup, which is also every wake from Railway auto-sleep.
    let state_for_validation = state.clone();
    tokio::spawn(async move {
        if let Err(e) = validate_mappings(state_for_validation).await {
            tracing::warn!("Mapping validation failed: {e}");
        }
    });

    // Background MDS refresh - fetches at startup then every 7 days. Server
    // can serve registrations immediately; the lookup falls back to the
    // vendored static list and UA parsing until MDS lands.
    mds::spawn_refresher(mds_cache, http);

    // Public routes (no auth needed)
    let public = Router::new()
        .merge(webhook::routes())
        .merge(auth::routes());

    // Protected routes (auth required)
    let protected = Router::new()
        .route("/api/mappings", get(list_mappings))
        .route("/api/mappings", post(create_mapping))
        .route("/api/mappings/{id}", delete(delete_mapping))
        .route("/api/repos", get(list_forge_repos))
        .route("/api/repos/{owner}/{repo}/enable", post(enable_repo))
        .route("/api/repos/{owner}/{repo}", delete(disable_repo))
        .route("/api/status", get(api_status))
        .route("/api/railway-token", post(upgrade_railway_token))
        .merge(auth::protected_routes())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ));

    let app = Router::new()
        .merge(public)
        .merge(protected)
        .route("/", get(serve_index))
        .route("/favicon.ico", get(serve_favicon))
        .route("/assets/{*path}", get(serve_asset))
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));

    info!("railway-gitea-bridge listening on {addr}");

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .unwrap();
}

// --- API handlers ---

async fn list_mappings(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match state.db.list_mappings() {
        Ok(mappings) => axum::Json(serde_json::json!({ "mappings": mappings })).into_response(),
        Err(e) => {
            error!("Failed to list mappings: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[derive(serde::Deserialize)]
struct CreateMappingRequest {
    forge_type: Option<String>,
    repo: String,
    railway_service_id: String,
    railway_environment_id: String,
    deploy_branch: Option<String>,
    root_directory: Option<String>,
}

async fn create_mapping(
    State(state): State<Arc<AppState>>,
    axum::Json(body): axum::Json<CreateMappingRequest>,
) -> impl IntoResponse {
    // Reuse webhook secret from sibling mappings (monorepo: same forge webhook)
    let existing = state.db.get_mappings_by_repo(&body.repo).unwrap_or_default();
    let webhook_secret = if let Some(first) = existing.first() {
        first.webhook_secret.clone()
    } else {
        generate_secret()
    };
    let mapping = db::Mapping {
        id: uuid::Uuid::new_v4().to_string(),
        forge_type: body.forge_type.unwrap_or_else(|| "gitea".into()),
        repo_full_name: body.repo.clone(),
        forge_repo_id: None,
        railway_service_id: body.railway_service_id,
        railway_environment_id: body.railway_environment_id,
        webhook_secret: webhook_secret.clone(),
        deploy_branch: body.deploy_branch,
        webhook_id: None,
        root_directory: body.root_directory,
        created_at: chrono::Utc::now().timestamp(),
    };

    if let Err(e) = state.db.insert_mapping(&mapping) {
        error!("Failed to create mapping: {e}");
        return (StatusCode::BAD_REQUEST, e).into_response();
    }

    state.data_version.fetch_add(1, Ordering::Relaxed);

    let webhook_url = format!(
        "/webhook/{}/{}", mapping.forge_type, mapping.repo_full_name
    );

    axum::Json(serde_json::json!({
        "id": mapping.id,
        "webhook_url": webhook_url,
        "webhook_secret": webhook_secret,
    }))
    .into_response()
}

async fn delete_mapping(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    // Look up the mapping first so we can clean up the webhook on the forge
    let mapping = match state.db.get_mapping_by_id(&id) {
        Ok(m) => m,
        Err(e) => {
            error!("Failed to look up mapping for deletion: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let Some(mapping) = mapping else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let repo_full_name = mapping.repo_full_name.clone();

    // Only delete webhook from forge if this is the last mapping for the repo
    let siblings = state.db.get_mappings_by_repo(&repo_full_name)
        .unwrap_or_default();
    let is_last = siblings.len() <= 1;

    if is_last {
        if let (Some(token), Some(wh_id)) = (&state.forge_token, &mapping.webhook_id) {
            if let Some((owner, repo)) = repo_full_name.split_once('/') {
                if let Ok(hook_id) = wh_id.parse::<i64>() {
                    let forge = forge::ForgeClient::new(&state.forge_url, token, &state.http);
                    if let Err(e) = forge.delete_webhook(owner, repo, hook_id).await {
                        tracing::warn!(
                            "Failed to delete webhook {hook_id} from {repo_full_name} (continuing): {e}",
                        );
                    }
                }
            }
        }
    }

    match state.db.delete_mapping(&id) {
        Ok(true) => {
            state.data_version.fetch_add(1, Ordering::Relaxed);
            axum::Json(serde_json::json!({
                "ok": true,
                "id": id,
                "repo": repo_full_name,
            })).into_response()
        }
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            error!("Failed to delete mapping: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn list_forge_repos(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let Some(ref token) = state.forge_token else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "GITEA_TOKEN not configured",
        )
            .into_response();
    };

    let forge = forge::ForgeClient::new(&state.forge_url, token, &state.http);

    // Fetch repos, Railway services, and environments in parallel
    let (repos_result, services_result, envs_result) = tokio::join!(
        forge.list_repos(),
        railway::list_services(&state.http, &state.railway_token, &state.railway_token_type),
        railway::list_environments(&state.http, &state.railway_token, &state.railway_token_type),
    );

    let repos = match repos_result {
        Ok(repos) => repos,
        Err(e) => {
            error!("Failed to list repos: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    // Railway data is best-effort - don't fail the whole request
    let railway_services = match services_result {
        Ok(services) => services,
        Err(e) => {
            tracing::warn!("Failed to list Railway services: {e}");
            vec![]
        }
    };

    let railway_environments = match envs_result {
        Ok(envs) => envs,
        Err(e) => {
            tracing::warn!("Failed to list Railway environments: {e}");
            vec![]
        }
    };

    axum::Json(serde_json::json!({
        "repos": repos,
        "railway_services": railway_services,
        "railway_environments": railway_environments,
    }))
    .into_response()
}

async fn enable_repo(
    State(state): State<Arc<AppState>>,
    axum::extract::Path((owner, repo)): axum::extract::Path<(String, String)>,
    axum::Json(body): axum::Json<EnableRepoRequest>,
) -> impl IntoResponse {
    let repo_full_name = format!("{owner}/{repo}");

    // Check for existing sibling mappings (monorepo support)
    let existing_mappings = state.db.get_mappings_by_repo(&repo_full_name)
        .unwrap_or_default();
    let has_siblings = !existing_mappings.is_empty();

    // Reuse webhook secret from sibling (same forge webhook, same HMAC)
    let webhook_secret = if let Some(first) = existing_mappings.first() {
        first.webhook_secret.clone()
    } else {
        generate_secret()
    };

    let mapping = db::Mapping {
        id: uuid::Uuid::new_v4().to_string(),
        forge_type: "gitea".into(),
        repo_full_name: repo_full_name.clone(),
        forge_repo_id: body.forge_repo_id,
        railway_service_id: body.railway_service_id,
        railway_environment_id: body.railway_environment_id,
        webhook_secret: webhook_secret.clone(),
        deploy_branch: body.deploy_branch,
        webhook_id: None,
        root_directory: body.root_directory,
        created_at: chrono::Utc::now().timestamp(),
    };

    if let Err(e) = state.db.insert_mapping(&mapping) {
        return (StatusCode::BAD_REQUEST, e).into_response();
    }

    state.data_version.fetch_add(1, Ordering::Relaxed);

    // Auto-create webhook on forge (skip if sibling already has one)
    let mut webhook_id = None;
    if has_siblings {
        // Copy webhook_id from sibling
        webhook_id = existing_mappings.iter()
            .find_map(|m| m.webhook_id.as_ref().and_then(|id| id.parse::<i64>().ok()));
    } else if let Some(ref token) = state.forge_token {
        let forge = forge::ForgeClient::new(&state.forge_url, token, &state.http);
        let base_url = std::env::var("RAILWAY_PUBLIC_DOMAIN")
            .or_else(|_| std::env::var("RAILWAY_STATIC_URL"))
            .unwrap_or_else(|_| "localhost:8080".into());
        let base_url = base_url
            .trim_end_matches('/')
            .strip_prefix("https://")
            .or_else(|| base_url.strip_prefix("http://"))
            .unwrap_or(&base_url);
        let webhook_url = format!(
            "https://{base_url}/webhook/gitea/{repo_full_name}"
        );

        // Check for existing webhooks that point to this bridge URL to avoid duplicates
        let existing_hook = match forge.list_webhooks(&owner, &repo).await {
            Ok(hooks) => hooks.into_iter().find(|h| h.config.url == webhook_url),
            Err(e) => {
                tracing::warn!("Failed to list existing webhooks (will create new): {e}");
                None
            }
        };

        if let Some(hook) = existing_hook {
            webhook_id = Some(hook.id);
            info!("Reusing existing webhook {} on {repo_full_name}", hook.id);
        } else {
            match forge.create_webhook(&owner, &repo, &webhook_url, &webhook_secret).await {
                Ok(resp) => {
                    webhook_id = Some(resp.id);
                    info!("Auto-created webhook {}", resp.id);
                }
                Err(e) => {
                    tracing::warn!("Failed to auto-create webhook (manual setup needed): {e}");
                }
            }
        }
    }

    // Persist webhook ID to database
    if let Some(wh_id) = webhook_id {
        let _ = state.db.update_mapping_webhook_id(&mapping.id, wh_id);
    }

    axum::Json(serde_json::json!({
        "id": mapping.id,
        "repo": repo_full_name,
        "webhook_secret": webhook_secret,
        "webhook_auto_created": webhook_id.is_some(),
        "webhook_id": webhook_id,
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
struct EnableRepoRequest {
    forge_repo_id: Option<i64>,
    railway_service_id: String,
    railway_environment_id: String,
    deploy_branch: Option<String>,
    root_directory: Option<String>,
}

async fn disable_repo(
    State(state): State<Arc<AppState>>,
    axum::extract::Path((owner, repo)): axum::extract::Path<(String, String)>,
) -> StatusCode {
    let repo_full_name = format!("{owner}/{repo}");
    let mappings = match state.db.get_mappings_by_repo(&repo_full_name) {
        Ok(m) => m,
        Err(e) => {
            error!("Database error: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
    };

    if mappings.is_empty() {
        return StatusCode::NOT_FOUND;
    }

    // Delete webhook from forge once (use the first mapping that has a webhook_id)
    if let Some(mapping) = mappings.iter().find(|m| m.webhook_id.is_some()) {
        if let (Some(token), Some(wh_id)) = (&state.forge_token, &mapping.webhook_id) {
            let forge = forge::ForgeClient::new(&state.forge_url, token, &state.http);
            if let Ok(id) = wh_id.parse::<i64>() {
                if let Err(e) = forge.delete_webhook(&owner, &repo, id).await {
                    tracing::warn!(
                        "Failed to delete webhook {id} from {repo_full_name} (continuing): {e}"
                    );
                }
            }
        }
    }

    // Delete all mappings for this repo
    for mapping in &mappings {
        if let Err(e) = state.db.delete_mapping(&mapping.id) {
            error!("Failed to delete mapping {}: {e}", mapping.id);
        }
    }

    state.data_version.fetch_add(1, Ordering::Relaxed);
    StatusCode::NO_CONTENT
}

async fn api_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let forge_configured = state.forge_token.is_some();
    let mappings_count = state.db.list_mappings().map(|m| m.len()).unwrap_or(0);
    let can_self_update = state.railway_service_id.is_some()
        && state.railway_project_id.is_some()
        && state.railway_environment_id.is_some();

    axum::Json(serde_json::json!({
        "forge_url": state.forge_url,
        "forge_token_configured": forge_configured,
        "railway_token_configured": !state.railway_token.is_empty(),
        "railway_token_type": state.railway_token_type,
        "railway_can_self_update": can_self_update,
        "mappings_count": mappings_count,
        "data_version": state.data_version.load(Ordering::Relaxed),
    }))
}

#[derive(serde::Deserialize)]
struct UpgradeTokenRequest {
    token: String,
}

async fn upgrade_railway_token(
    State(state): State<Arc<AppState>>,
    axum::Json(body): axum::Json<UpgradeTokenRequest>,
) -> impl IntoResponse {
    let (Some(service_id), Some(project_id), Some(environment_id)) = (
        &state.railway_service_id,
        &state.railway_project_id,
        &state.railway_environment_id,
    ) else {
        return (
            StatusCode::BAD_REQUEST,
            "Self-update unavailable: not deployed on Railway (missing RAILWAY_SERVICE_ID, RAILWAY_PROJECT_ID, or RAILWAY_ENVIRONMENT_ID)",
        ).into_response();
    };

    // Validate the new token is account-level
    match railway::detect_token_type(&state.http, &body.token).await {
        Ok(railway::TokenType::Account) => {}
        Ok(railway::TokenType::Project(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                "The provided token is project-scoped. A workspace or account token is required for multi-project deploy.",
            ).into_response();
        }
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("Could not validate token: {e}"),
            ).into_response();
        }
    }

    // Use the NEW token to update the env var on this service
    if let Err(e) = railway::upsert_variable(
        &state.http,
        &body.token,
        project_id,
        environment_id,
        service_id,
        "RAILWAY_TOKEN",
        &body.token,
    ).await {
        error!("Failed to update RAILWAY_TOKEN: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to update token: {e}")).into_response();
    }

    info!("RAILWAY_TOKEN updated via self-upgrade - Railway will redeploy");
    axum::Json(serde_json::json!({
        "ok": true,
        "message": "Token updated. The bridge will restart momentarily with the new account token.",
    })).into_response()
}

/// Validate all mappings against Railway's API and auto-delete orphans.
///
/// Only deletes when Railway's status page confirms the API is healthy AND
/// the service query returns null (confirmed gone). Skips cleanup entirely
/// if Railway is degraded or unreachable.
pub async fn validate_mappings(state: Arc<AppState>) -> Result<(), String> {
    let mappings = state.db.list_mappings()?;
    if mappings.is_empty() {
        return Ok(());
    }

    // Check Railway API health before making deletion decisions
    match railway::check_railway_status(&state.http).await {
        Ok(true) => {}
        Ok(false) => {
            info!("Railway status is degraded, skipping orphan cleanup");
            return Ok(());
        }
        Err(e) => {
            info!("Could not check Railway status ({e}), skipping orphan cleanup");
            return Ok(());
        }
    }

    // Deduplicate service IDs (monorepo siblings share a service)
    let service_ids: HashSet<&str> = mappings
        .iter()
        .map(|m| m.railway_service_id.as_str())
        .collect();

    let mut deleted_any = false;
    for service_id in service_ids {
        match railway::check_service_exists(&state.http, &state.railway_token, service_id).await {
            Ok(true) => {}
            Ok(false) => {
                // Service confirmed gone - delete all mappings referencing it
                let orphans: Vec<_> = mappings
                    .iter()
                    .filter(|m| m.railway_service_id == service_id)
                    .collect();
                for mapping in orphans {
                    info!(
                        "Removing orphaned mapping: {} -> service {} (service no longer exists)",
                        mapping.repo_full_name, service_id
                    );
                    if let Err(e) = state.db.delete_mapping(&mapping.id) {
                        tracing::warn!("Failed to delete orphaned mapping {}: {e}", mapping.id);
                    } else {
                        deleted_any = true;
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    "Could not verify service {service_id}, skipping: {e}"
                );
            }
        }
    }

    if deleted_any {
        state.data_version.fetch_add(1, Ordering::Relaxed);
    }

    Ok(())
}

fn generate_secret() -> String {
    use rand::Rng;
    let bytes: [u8; 32] = rand::rng().random();
    hex::encode(bytes)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c().await.expect("failed to listen for ctrl+c");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to listen for SIGTERM")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    info!("Shutdown signal received");
}

// --- Static asset serving ---

async fn serve_index() -> impl IntoResponse {
    match Assets::get("index.html") {
        Some(content) => axum::response::Html(content.data.to_vec()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve_favicon() -> impl IntoResponse {
    match Assets::get("favicon.svg") {
        Some(content) => (
            [(axum::http::header::CONTENT_TYPE, "image/svg+xml".to_string())],
            content.data.to_vec(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve_asset(
    axum::extract::Path(path): axum::extract::Path<String>,
) -> impl IntoResponse {
    match Assets::get(&path) {
        Some(content) => {
            let mime = mime_guess::from_path(&path)
                .first_or_octet_stream()
                .to_string();
            (
                [(axum::http::header::CONTENT_TYPE, mime)],
                content.data.to_vec(),
            )
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
