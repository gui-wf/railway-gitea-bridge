use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use sha2::{Digest, Sha256};
use ssh_key::{PublicKey, SshSig};
use tracing::info;
use webauthn_rs::prelude::*;
use webauthn_rs_proto::{AttestationConveyancePreference, AuthenticatorTransport};

use crate::AppState;
use crate::db::Session;

// Fixed UUID for the single admin user (single-admin model)
const ADMIN_UUID: uuid::Uuid = uuid::Uuid::from_bytes([
    0x72, 0x67, 0x62, 0x2d, 0x61, 0x64, 0x6d, 0x69,
    0x6e, 0x2d, 0x75, 0x73, 0x65, 0x72, 0x2d, 0x31,
]);

const SSH_NAMESPACE: &str = "railway-gitea-bridge";
const SSH_BODY_LIMIT: usize = 1_048_576; // 1MB
const SSH_TIMESTAMP_WINDOW: i64 = 300; // 5 minutes

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/health", get(health))
        .route("/webauthn/available", get(webauthn_available))
        .route("/webauthn/register/start", post(webauthn_register_start))
        .route("/webauthn/register/finish", post(webauthn_register_finish))
        .route("/webauthn/authenticate/start", post(webauthn_authenticate_start))
        .route("/webauthn/authenticate/finish", post(webauthn_authenticate_finish))
        .route("/cli/auth/start", post(cli_auth_start))
        .route("/cli/auth/{auth_id}", get(cli_auth_page))
        .route("/cli/auth/{auth_id}/poll", get(cli_auth_poll))
        .route("/grant/{token}", get(grant_redeem_page))
}

pub fn protected_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/keys", get(list_ssh_keys))
        .route("/api/keys", post(add_ssh_key))
        .route("/api/keys/{id}", axum::routing::delete(delete_ssh_key))
        .route("/api/credentials", get(list_credentials))
        .route("/api/credentials/{id}", patch(rename_credential))
        .route("/api/credentials/{id}", axum::routing::delete(delete_credential))
        .route("/api/reset", post(reset_to_setup))
        .route("/api/grant-browser-session", post(grant_browser_session))
        .route("/cli/auth/{auth_id}/approve", post(cli_auth_approve))
}

/// Build Webauthn instance from environment
pub fn build_webauthn(port: u16) -> Arc<Webauthn> {
    let domain = std::env::var("RAILWAY_PUBLIC_DOMAIN")
        .or_else(|_| std::env::var("RAILWAY_STATIC_URL"))
        .unwrap_or_else(|_| format!("localhost:{port}"));

    // Strip any scheme prefix
    let domain = domain
        .strip_prefix("https://")
        .or_else(|| domain.strip_prefix("http://"))
        .unwrap_or(&domain);

    // rp_id is the domain without port
    let rp_id = domain.split(':').next().unwrap_or(domain);

    let scheme = if rp_id == "localhost" { "http" } else { "https" };
    let origin = if domain.contains(':') {
        url::Url::parse(&format!("{scheme}://{domain}")).expect("Invalid origin URL")
    } else {
        url::Url::parse(&format!("{scheme}://{domain}")).expect("Invalid origin URL")
    };

    info!("WebAuthn configured: rp_id={rp_id}, origin={origin}");

    // Problem: webauthn-rs start_securitykey_registration defaults to
    // credProtect level 3 (UserVerificationRequired). FIDO2 hardware keys
    // honor this and mark the credential as UV-required. During authentication,
    // if only user presence (touch) is provided without UV (PIN), the key
    // refuses to release the credential - CTAP2_ERR_NO_CREDENTIALS, surfaced
    // by browsers as NotAllowedError AFTER the user touches the key.
    //
    // Alternatives considered:
    // - Set userVerification:"required" during authentication (forces PIN on
    //   every sign-in - bad UX for a single-admin bridge, touch should suffice)
    // - Override credProtect in the registration request extensions (webauthn-rs
    //   0.5 doesn't expose this in start_securitykey_registration's public API)
    // - Use the Passkey API instead (requires resident keys + UV, even heavier)
    //
    // Chosen fix: danger_set_user_presence_only_security_keys(true) sets
    // cred_protect to None during registration, so credentials work with just
    // a touch. The "danger" prefix is because this lowers the protection level,
    // but for a single-admin self-hosted bridge, user presence is sufficient.
    // Existing credentials must be re-registered after enabling this.
    let builder = WebauthnBuilder::new(rp_id, &origin)
        .expect("Invalid WebAuthn configuration")
        .rp_name("Railway-Gitea Bridge")
        .danger_set_user_presence_only_security_keys(true);

    let builder = if rp_id == "localhost" {
        builder.allow_any_port(true)
    } else {
        builder
    };

    Arc::new(builder.build().expect("Failed to build Webauthn"))
}

async fn health() -> StatusCode {
    StatusCode::OK
}

// --- WebAuthn ---

/// Reports whether passkeys are registered and whether we're in setup mode.
/// Setup mode = zero credentials of any type, so first passkey can be registered without auth.
async fn webauthn_available(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let all_creds = state.db.list_credentials().unwrap_or_default();
    let has_passkeys = all_creds.iter().any(|c| c.cred_type == "webauthn");
    let setup_mode = all_creds.is_empty();
    axum::Json(serde_json::json!({
        "available": has_passkeys,
        "setup_mode": setup_mode,
    }))
}

/// Register a new passkey.
/// In setup mode (zero credentials): public, no auth needed.
/// After setup: requires a valid session (Bearer token).
async fn webauthn_register_start(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let _ = state.db.cleanup_expired_webauthn_state();

    let all_creds = state.db.list_credentials().unwrap_or_default();
    let setup_mode = all_creds.is_empty();

    // After setup, require auth
    if !setup_mode {
        if !is_authenticated(&state, &headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
    }

    // Load existing credentials to exclude (prevent re-registration)
    let existing = state.db.list_credentials_by_type("webauthn").unwrap_or_default();
    let exclude: Vec<CredentialID> = existing
        .iter()
        .filter_map(|c| {
            serde_json::from_slice::<SecurityKey>(&c.credential_data)
                .ok()
                .map(|sk| sk.cred_id().clone())
        })
        .collect();

    let exclude_ref = if exclude.is_empty() { None } else { Some(exclude) };

    match state.webauthn.start_securitykey_registration(
        ADMIN_UUID,
        "admin",
        "Admin",
        exclude_ref,
        None, // no attestation CA list
        None, // no authenticator attachment hint
    ) {
        Ok((mut ccr, reg_state)) => {
            // Request "direct" attestation conveyance from the browser.
            // Firefox zeros AAGUID for roaming hardware keys (YubiKey etc)
            // under "none" conveyance for privacy; under "direct" it ships
            // the real AAGUID in authData. webauthn-rs's verifier skips CA
            // validation when no AttestationCaList is configured (see
            // register_credential_internal, line 671), so the response
            // round-trips even though we don't validate any cert chain.
            // We only want AAGUID for naming - extracted via raw CBOR
            // in webauthn_register_finish.
            ccr.public_key.attestation = Some(AttestationConveyancePreference::Direct);

            let challenge_id = uuid::Uuid::new_v4().to_string();
            let state_json = match serde_json::to_string(&reg_state) {
                Ok(j) => j,
                Err(e) => {
                    tracing::error!("Failed to serialize registration state: {e}");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            };

            if let Err(e) = state.db.insert_webauthn_state(&challenge_id, &state_json, "registration") {
                tracing::error!("Failed to store webauthn state: {e}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }

            axum::Json(serde_json::json!({
                "challenge": ccr,
                "challenge_id": challenge_id,
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!("WebAuthn registration start failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[derive(serde::Deserialize)]
struct WebauthnRegisterFinishRequest {
    credential: RegisterPublicKeyCredential,
    challenge_id: String,
    /// navigator.userAgent from the registering browser. Used as fallback
    /// for label synthesis when AAGUID is unknown or zeroed.
    #[serde(default)]
    user_agent: Option<String>,
}

/// Pull AAGUID out of the raw attestation object directly. webauthn-rs only
/// exposes AAGUID via `AttestationMetadata::Packed/Tpm`, which require
/// "direct" attestation conveyance - and we request "none" by default. Most
/// authenticators (including Bitwarden, Apple Passwords, etc) still include
/// AAGUID in the attested credential data regardless of conveyance, they
/// just hide it from the high-level metadata enum.
///
/// attestationObject = CBOR map { "fmt": _, "attStmt": _, "authData": bytes }.
/// authData layout: rpIdHash[32] flags[1] signCount[4] [AAGUID[16] ...]
/// AAGUID is present when the AT flag (bit 6) is set, which is always the
/// case for registration.
fn extract_aaguid_raw(attestation_object: &[u8]) -> Option<uuid::Uuid> {
    let value: ciborium::Value = ciborium::de::from_reader(attestation_object).ok()?;
    let map = value.as_map()?;
    let auth_data = map.iter().find_map(|(k, v)| {
        if k.as_text()? == "authData" { v.as_bytes() } else { None }
    })?;

    if auth_data.len() < 53 {
        return None;
    }
    let flags = auth_data[32];
    if flags & 0x40 == 0 {
        // AT (Attested credential data) flag not set
        return None;
    }
    let aaguid_bytes: [u8; 16] = auth_data[37..53].try_into().ok()?;
    let uuid = uuid::Uuid::from_bytes(aaguid_bytes);
    if uuid.is_nil() { None } else { Some(uuid) }
}

/// Synthesize a friendly default label for a newly registered passkey.
/// Lookup order: FIDO MDS (richest, hardware-specific marketing name) ->
/// vendored static list (covers platform passkeys MDS misses) -> UA-derived
/// name ("Chrome on macOS") -> generic "Passkey".
///
/// When the name comes from AAGUID lookup and the credential reports
/// non-platform transports, suffix them ("YubiKey 5 Series (USB+NFC)")
/// so multiple of the same model can be told apart at a glance.
fn synthesize_passkey_label(
    mds: &crate::mds::MdsCache,
    metadata: &AttestationMetadata,
    raw_aaguid: Option<uuid::Uuid>,
    transports: Option<&[AuthenticatorTransport]>,
    user_agent: Option<&str>,
) -> String {
    let aaguid: Option<uuid::Uuid> = match metadata {
        AttestationMetadata::Packed { aaguid } => Some(*aaguid),
        AttestationMetadata::Tpm { aaguid, .. } => Some(*aaguid),
        _ => None,
    }
    .or(raw_aaguid);

    if let Some(uuid) = aaguid.as_ref() {
        // Zero AAGUID = privacy-stripped, treat as unknown
        if !uuid.is_nil() {
            // FIDO MDS first: rich marketing names for certified hardware
            // keys (e.g. "YubiKey 5 NFC" vs "YubiKey 5C NFC FIPS").
            let base = mds.lookup(uuid).or_else(|| {
                // Static list: platform passkeys and the long tail.
                let key = uuid.as_hyphenated().to_string();
                crate::aaguid_names::lookup(&key).map(str::to_string)
            });
            if let Some(name) = base {
                return match transports.and_then(|t| transport_suffix(t, &name)) {
                    Some(suffix) => format!("{name} ({suffix})"),
                    None => name,
                };
            }
        }
    }

    if let Some(ua) = user_agent {
        if let Some(parsed) = parse_user_agent(ua) {
            return parsed;
        }
    }

    "Passkey".into()
}

/// Render a transports list as a parenthetical suffix ("USB+NFC",
/// "cross-device"). Returns None for platform authenticators (where
/// transport is meaningless) and when the base name already mentions
/// the same transport ("YubiKey 5 Series with NFC" + [NFC] would be
/// redundant).
fn transport_suffix(transports: &[AuthenticatorTransport], name: &str) -> Option<String> {
    let mut parts: Vec<&'static str> = Vec::new();
    for t in transports {
        match t {
            AuthenticatorTransport::Internal => return None,
            AuthenticatorTransport::Usb => parts.push("USB"),
            AuthenticatorTransport::Nfc => parts.push("NFC"),
            AuthenticatorTransport::Ble => parts.push("BLE"),
            AuthenticatorTransport::Hybrid => parts.push("cross-device"),
            _ => {}
        }
    }
    if parts.is_empty() {
        return None;
    }
    let lower = name.to_lowercase();
    if parts.iter().any(|p| lower.contains(&p.to_lowercase())) {
        return None;
    }
    Some(parts.join("+"))
}

/// Extract a short "Browser on OS" string from a User-Agent header.
/// Best-effort, falls back to None if it can't recognize anything.
fn parse_user_agent(ua: &str) -> Option<String> {
    let browser = if ua.contains("Firefox/") {
        "Firefox"
    } else if ua.contains("Edg/") {
        "Edge"
    } else if ua.contains("Chrome/") && !ua.contains("Edg/") {
        "Chrome"
    } else if ua.contains("Safari/") && !ua.contains("Chrome/") {
        "Safari"
    } else {
        return None;
    };

    let os = if ua.contains("Mac OS X") || ua.contains("Macintosh") {
        "macOS"
    } else if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("Android") {
        "Android"
    } else if ua.contains("iPhone") || ua.contains("iPad") {
        "iOS"
    } else if ua.contains("Linux") {
        "Linux"
    } else {
        return Some(format!("Passkey via {browser}"));
    };

    Some(format!("{browser} on {os}"))
}

async fn webauthn_register_finish(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<WebauthnRegisterFinishRequest>,
) -> impl IntoResponse {
    let all_creds = state.db.list_credentials().unwrap_or_default();
    let setup_mode = all_creds.is_empty();

    if !setup_mode {
        if !is_authenticated(&state, &headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
    }

    let Some((state_json, state_type)) = state
        .db
        .get_and_delete_webauthn_state(&body.challenge_id)
        .unwrap_or(None)
    else {
        return (StatusCode::BAD_REQUEST, "Invalid or expired challenge").into_response();
    };

    if state_type != "registration" {
        return (StatusCode::BAD_REQUEST, "Wrong challenge type").into_response();
    }

    let reg_state: SecurityKeyRegistration = match serde_json::from_str(&state_json) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Failed to deserialize registration state: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    // Pull AAGUID from the raw attestationObject before handing the
    // credential to webauthn-rs - the high-level API hides it when
    // attestation conveyance is "none" (our default).
    let raw_aaguid = extract_aaguid_raw(body.credential.response.attestation_object.as_ref());

    match state.webauthn.finish_securitykey_registration(&body.credential, &reg_state) {
        Ok(seckey) => {
            tracing::debug!(
                "Passkey attestation: metadata={:?}, raw_aaguid={:?}",
                seckey.attestation().metadata,
                raw_aaguid,
            );
            let label = synthesize_passkey_label(
                &state.mds,
                &seckey.attestation().metadata,
                raw_aaguid,
                body.credential.response.transports.as_deref(),
                body.user_agent.as_deref(),
            );

            let cred_data = match serde_json::to_vec(&seckey) {
                Ok(d) => d,
                Err(e) => {
                    tracing::error!("Failed to serialize passkey: {e}");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            };

            let cred = crate::db::Credential {
                id: uuid::Uuid::new_v4().to_string(),
                cred_type: "webauthn".into(),
                credential_data: cred_data,
                label,
                created_at: chrono::Utc::now().timestamp(),
            };

            if let Err(e) = state.db.insert_credential(&cred) {
                tracing::error!("Failed to store credential: {e}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }

            info!("WebAuthn passkey registered: {}", cred.label);
            axum::Json(serde_json::json!({
                "status": "ok",
                "credential_id": cred.id,
                "label": cred.label,
            })).into_response()
        }
        Err(e) => {
            tracing::error!("WebAuthn registration finish failed: {e}");
            (StatusCode::BAD_REQUEST, format!("Registration failed: {e}")).into_response()
        }
    }
}

async fn webauthn_authenticate_start(
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let _ = state.db.cleanup_expired_webauthn_state();

    let creds = state.db.list_credentials_by_type("webauthn").unwrap_or_default();
    if creds.is_empty() {
        return (StatusCode::NOT_FOUND, "No passkeys registered").into_response();
    }

    let seckeys: Vec<SecurityKey> = creds
        .iter()
        .filter_map(|c| {
            match serde_json::from_slice::<SecurityKey>(&c.credential_data) {
                Ok(sk) => Some(sk),
                Err(e) => {
                    tracing::warn!("Failed to deserialize credential {}: {e}", c.id);
                    None
                }
            }
        })
        .collect();

    if seckeys.is_empty() {
        return (StatusCode::NOT_FOUND, "No valid passkeys found").into_response();
    }

    tracing::debug!("Starting authentication with {} security key(s)", seckeys.len());

    match state.webauthn.start_securitykey_authentication(&seckeys) {
        Ok((rcr, auth_state)) => {
            let challenge_id = uuid::Uuid::new_v4().to_string();
            let state_json = match serde_json::to_string(&auth_state) {
                Ok(j) => j,
                Err(e) => {
                    tracing::error!("Failed to serialize auth state: {e}");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            };

            if let Err(e) = state.db.insert_webauthn_state(&challenge_id, &state_json, "authentication") {
                tracing::error!("Failed to store webauthn state: {e}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }

            axum::Json(serde_json::json!({
                "challenge": rcr,
                "challenge_id": challenge_id,
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!("WebAuthn auth start failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[derive(serde::Deserialize)]
struct WebauthnAuthenticateFinishRequest {
    credential: PublicKeyCredential,
    challenge_id: String,
}

async fn webauthn_authenticate_finish(
    State(state): State<Arc<AppState>>,
    axum::Json(body): axum::Json<WebauthnAuthenticateFinishRequest>,
) -> impl IntoResponse {
    let Some((state_json, state_type)) = state
        .db
        .get_and_delete_webauthn_state(&body.challenge_id)
        .unwrap_or(None)
    else {
        return (StatusCode::BAD_REQUEST, "Invalid or expired challenge").into_response();
    };

    if state_type != "authentication" {
        return (StatusCode::BAD_REQUEST, "Wrong challenge type").into_response();
    }

    let auth_state: SecurityKeyAuthentication = match serde_json::from_str(&state_json) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Failed to deserialize auth state: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    match state.webauthn.finish_securitykey_authentication(&body.credential, &auth_state) {
        Ok(auth_result) => {
            // Update credential counter
            let creds = state.db.list_credentials_by_type("webauthn").unwrap_or_default();
            for cred in &creds {
                if let Ok(mut seckey) = serde_json::from_slice::<SecurityKey>(&cred.credential_data) {
                    if seckey.update_credential(&auth_result).is_some() {
                        if let Ok(updated) = serde_json::to_vec(&seckey) {
                            let _ = state.db.update_credential_data(&cred.id, &updated);
                        }
                        break;
                    }
                }
            }

            match create_session(&state, Some("webauthn".into())) {
                Ok(resp) => {
                    info!("New session created via WebAuthn");
                    // Validate mappings in background on login (catches orphans
                    // when the server has been running without sleeping)
                    let state_for_validation = state.clone();
                    tokio::spawn(async move {
                        if let Err(e) = crate::validate_mappings(state_for_validation).await {
                            tracing::warn!("Post-login mapping validation failed: {e}");
                        }
                    });
                    resp.into_response()
                }
                Err(e) => {
                    tracing::error!("Failed to create session: {e}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Err(e) => {
            tracing::error!("WebAuthn auth finish failed: {e}");
            (StatusCode::UNAUTHORIZED, format!("Authentication failed: {e}")).into_response()
        }
    }
}

// --- SSH Key Management ---

#[derive(serde::Deserialize)]
struct AddSshKeyRequest {
    public_key: String,
    label: Option<String>,
}

async fn add_ssh_key(
    State(state): State<Arc<AppState>>,
    axum::Json(body): axum::Json<AddSshKeyRequest>,
) -> impl IntoResponse {
    // Validate the key parses
    let pubkey = match PublicKey::from_openssh(&body.public_key) {
        Ok(k) => k,
        Err(e) => {
            return (StatusCode::BAD_REQUEST, format!("Invalid SSH public key: {e}")).into_response();
        }
    };

    let label = body.label.unwrap_or_else(|| {
        pubkey.comment().to_string()
    });
    let label = if label.is_empty() {
        format!("{} key", pubkey.algorithm())
    } else {
        label
    };

    let cred = crate::db::Credential {
        id: uuid::Uuid::new_v4().to_string(),
        cred_type: "ssh".into(),
        credential_data: body.public_key.as_bytes().to_vec(),
        label,
        created_at: chrono::Utc::now().timestamp(),
    };

    if let Err(e) = state.db.insert_credential(&cred) {
        tracing::error!("Failed to store SSH key: {e}");
        return (StatusCode::BAD_REQUEST, e).into_response();
    }

    info!("SSH key registered: {}", cred.label);
    axum::Json(serde_json::json!({ "id": cred.id, "label": cred.label })).into_response()
}

async fn list_ssh_keys(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match state.db.list_credentials_by_type("ssh") {
        Ok(keys) => {
            let keys: Vec<_> = keys
                .iter()
                .map(|k| {
                    serde_json::json!({
                        "id": k.id,
                        "label": k.label,
                        "created_at": k.created_at,
                    })
                })
                .collect();
            axum::Json(serde_json::json!({ "keys": keys })).into_response()
        }
        Err(e) => {
            tracing::error!("Failed to list SSH keys: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn delete_ssh_key(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> StatusCode {
    match state.db.delete_credential(&id) {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::NOT_FOUND,
        Err(e) => {
            tracing::error!("Failed to delete SSH key: {e}");
            StatusCode::BAD_REQUEST
        }
    }
}

async fn delete_credential(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    match state.db.delete_credential(&id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct RenameCredentialRequest {
    label: String,
}

const CREDENTIAL_LABEL_MAX_LEN: usize = 80;

async fn rename_credential(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::Json(body): axum::Json<RenameCredentialRequest>,
) -> impl IntoResponse {
    // Trim + strip control chars; empty → fall back to "Passkey".
    let cleaned: String = body
        .label
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let label = if cleaned.is_empty() {
        "Passkey".to_string()
    } else if cleaned.chars().count() > CREDENTIAL_LABEL_MAX_LEN {
        cleaned.chars().take(CREDENTIAL_LABEL_MAX_LEN).collect()
    } else {
        cleaned
    };

    match state.db.update_credential_label(&id, &label) {
        Ok(true) => {
            info!("Credential {id} renamed to: {label}");
            axum::Json(serde_json::json!({ "id": id, "label": label })).into_response()
        }
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!("Rename failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn list_credentials(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match state.db.list_credentials() {
        Ok(creds) => {
            let creds: Vec<_> = creds
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "id": c.id,
                        "type": c.cred_type,
                        "label": c.label,
                        "created_at": c.created_at,
                    })
                })
                .collect();
            axum::Json(serde_json::json!({ "credentials": creds })).into_response()
        }
        Err(e) => {
            tracing::error!("Failed to list credentials: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Delete all credentials and sessions, returning the bridge to setup mode.
/// Only reachable via localhost (railway ssh) due to the auth middleware's
/// loopback bypass - remote callers need a valid session, which is the
/// thing they're trying to reset.
async fn reset_to_setup(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> impl IntoResponse {
    // Extra safety: only allow from loopback even though the auth middleware
    // already enforces this. Belt and suspenders for a destructive operation.
    let is_local = request
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .is_some_and(|ConnectInfo(addr)| addr.ip().is_loopback());

    if !is_local {
        return (StatusCode::FORBIDDEN, "Reset is only available via localhost").into_response();
    }

    let creds = state.db.list_credentials().unwrap_or_default();
    let mut deleted = 0;
    for cred in &creds {
        if state.db.force_delete_credential(&cred.id).unwrap_or(false) {
            deleted += 1;
        }
    }

    // Clear all sessions too
    let _ = state.db.clear_all_sessions();

    let base_url = public_url();

    info!("Reset to setup mode: deleted {deleted} credential(s)");
    axum::Json(serde_json::json!({
        "status": "reset",
        "credentials_deleted": deleted,
        "url": base_url,
        "message": format!("Bridge is back in setup mode. Register a new passkey at: {base_url}"),
    }))
    .into_response()
}

// --- CLI Device Auth ---

const CLI_AUTH_EXPIRY: i64 = 600; // 10 minutes for the auth request

async fn cli_auth_start(
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let _ = state.db.cleanup_expired_cli_auth();

    let auth_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().timestamp();
    let expires_at = now + CLI_AUTH_EXPIRY;

    if let Err(e) = state.db.insert_cli_auth(&auth_id, expires_at) {
        tracing::error!("Failed to create CLI auth request: {e}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let base_url = public_url();
    let browser_url = format!("{base_url}/cli/auth/{auth_id}");

    info!("CLI auth request created: {auth_id}");
    axum::Json(serde_json::json!({
        "auth_id": auth_id,
        "browser_url": browser_url,
        "expires_in": CLI_AUTH_EXPIRY,
    }))
    .into_response()
}

async fn cli_auth_page(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(auth_id): axum::extract::Path<String>,
) -> impl IntoResponse {
    // Check the auth request exists and isn't expired
    match state.db.get_cli_auth(&auth_id) {
        Ok(Some(_)) => {}
        _ => {
            return (StatusCode::NOT_FOUND, axum::response::Html(
                "<html><body><h1>Invalid or expired link</h1><p>This CLI login link has expired. Run <code>rgb login</code> again.</p></body></html>"
            )).into_response();
        }
    }

    let html = format!(r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>CLI Login - Railway Gitea Bridge</title>
<style>
  body {{ font-family: system-ui, sans-serif; background: #0f0f1a; color: #e0e0e0; display: flex; justify-content: center; align-items: center; min-height: 100vh; margin: 0; }}
  .card {{ background: #1a1a2e; border: 1px solid #333; border-radius: 12px; padding: 2rem; max-width: 400px; text-align: center; }}
  h1 {{ font-size: 1.4rem; margin-bottom: 0.5rem; }}
  p {{ color: #999; margin-bottom: 1.5rem; }}
  button {{ background: #7c3aed; color: white; border: none; padding: 0.8rem 2rem; border-radius: 8px; font-size: 1rem; cursor: pointer; }}
  button:hover {{ background: #6d28d9; }}
  button:disabled {{ background: #555; cursor: not-allowed; }}
  .success {{ color: #4ade80; }}
  .error {{ color: #f87171; }}
  code {{ background: #2a2a3e; padding: 0.2rem 0.4rem; border-radius: 4px; font-size: 0.9rem; }}
</style>
</head>
<body>
<div class="card">
  <h1 id="title">CLI Login Request</h1>
  <p id="msg">Approve this login to authenticate your <code>rgb</code> CLI.</p>
  <button id="btn" onclick="approve()">Approve with Passkey</button>
</div>
<script>
const authId = {auth_id_json};

function base64urlToBuffer(b) {{
  let s = b.replace(/-/g, '+').replace(/_/g, '/');
  while (s.length % 4) s += '=';
  const raw = atob(s);
  const buf = new Uint8Array(raw.length);
  for (let i = 0; i < raw.length; i++) buf[i] = raw.charCodeAt(i);
  return buf.buffer;
}}

function bufferToBase64url(buf) {{
  const bytes = new Uint8Array(buf);
  let s = '';
  for (const b of bytes) s += String.fromCharCode(b);
  return btoa(s).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}}

function preparePublicKeyOptions(opts) {{
  const o = JSON.parse(JSON.stringify(opts));
  if (o.challenge) o.challenge = base64urlToBuffer(o.challenge);
  if (o.allowCredentials) {{
    o.allowCredentials = o.allowCredentials.map(c => ({{ ...c, id: base64urlToBuffer(c.id) }}));
  }}
  return o;
}}

function serializeCredential(cred) {{
  const r = {{
    id: cred.id,
    rawId: bufferToBase64url(cred.rawId),
    type: cred.type,
    response: {{
      authenticatorData: bufferToBase64url(cred.response.authenticatorData),
      clientDataJSON: bufferToBase64url(cred.response.clientDataJSON),
      signature: bufferToBase64url(cred.response.signature),
    }},
  }};
  if (cred.response.userHandle) {{
    r.response.userHandle = bufferToBase64url(cred.response.userHandle);
  }}
  return r;
}}

async function approve() {{
  const btn = document.getElementById('btn');
  const title = document.getElementById('title');
  const msg = document.getElementById('msg');
  btn.disabled = true;
  btn.textContent = 'Waiting for passkey...';

  try {{
    // Step 1: Start passkey authentication
    const startResp = await fetch('/webauthn/authenticate/start', {{ method: 'POST' }});
    if (!startResp.ok) throw new Error('No passkeys registered');
    const startData = await startResp.json();

    const publicKey = preparePublicKeyOptions(startData.challenge.publicKey);
    const credential = await navigator.credentials.get({{ publicKey }});

    // Step 2: Finish passkey authentication (get session token)
    const finishResp = await fetch('/webauthn/authenticate/finish', {{
      method: 'POST',
      headers: {{ 'Content-Type': 'application/json' }},
      body: JSON.stringify({{
        credential: serializeCredential(credential),
        challenge_id: startData.challenge_id,
      }}),
    }});
    if (!finishResp.ok) throw new Error('Authentication failed');
    const data = await finishResp.json();

    // Step 3: Approve the CLI auth request
    const approveResp = await fetch('/cli/auth/' + authId + '/approve', {{
      method: 'POST',
      headers: {{
        'Content-Type': 'application/json',
        'Authorization': 'Bearer ' + data.session_token,
      }},
    }});
    if (!approveResp.ok) throw new Error('Failed to approve CLI login');

    title.textContent = 'Approved';
    title.className = 'success';
    msg.textContent = 'CLI is now authenticated. You can close this tab.';
    btn.style.display = 'none';
  }} catch (e) {{
    let errMsg = e.message || 'Authentication failed';
    if (e.name === 'NotAllowedError') {{
      errMsg = 'Passkey cancelled. If a password manager intercepted, disable its passkey feature and try again.';
    }}
    msg.textContent = errMsg;
    msg.className = 'error';
    btn.disabled = false;
    btn.textContent = 'Try Again';
  }}
}}
</script>
</body>
</html>"#,
        auth_id_json = serde_json::json!(auth_id),
    );

    axum::response::Html(html).into_response()
}

async fn cli_auth_poll(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(auth_id): axum::extract::Path<String>,
) -> impl IntoResponse {
    // First check if approved (delete-on-read to clear plaintext token from DB)
    match state.db.take_cli_auth_token(&auth_id) {
        Ok(Some(token)) => {
            // Look up the actual session expiry (30 days), not the auth request expiry (10 min)
            let token_hash = hash_token(&token);
            let session_expires = state.db.get_session(&token_hash)
                .ok()
                .flatten()
                .map(|s| s.expires_at)
                .unwrap_or(0);
            return axum::Json(serde_json::json!({
                "status": "approved",
                "session_token": token,
                "expires_at": session_expires,
            }))
            .into_response();
        }
        Ok(None) => {} // not approved yet, check if still pending below
        Err(e) => {
            tracing::error!("Failed to poll CLI auth: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    // Check if the request still exists (pending) or has expired
    match state.db.get_cli_auth(&auth_id) {
        Ok(Some(_)) => {
            axum::Json(serde_json::json!({ "status": "pending" })).into_response()
        }
        Ok(None) => {
            (StatusCode::NOT_FOUND, axum::Json(serde_json::json!({ "status": "expired" }))).into_response()
        }
        Err(e) => {
            tracing::error!("Failed to poll CLI auth: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn cli_auth_approve(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(auth_id): axum::extract::Path<String>,
) -> impl IntoResponse {
    // Check auth request exists and is pending
    match state.db.get_cli_auth(&auth_id) {
        Ok(Some((None, _))) => {} // pending, good
        Ok(Some((Some(_), _))) => {
            return (StatusCode::CONFLICT, "Already approved").into_response();
        }
        Ok(None) => {
            return (StatusCode::NOT_FOUND, "Invalid or expired auth request").into_response();
        }
        Err(e) => {
            tracing::error!("Failed to check CLI auth: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    // Create a long-lived CLI session
    let resp = match create_session_with_duration(&state, Some("cli".into()), CLI_SESSION_DURATION) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Failed to create CLI session: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let session_token = resp.0["session_token"].as_str().unwrap().to_string();

    // Store token in the auth request for CLI polling
    if let Err(e) = state.db.approve_cli_auth(&auth_id, &session_token) {
        tracing::error!("Failed to approve CLI auth: {e}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    info!("CLI auth approved: {auth_id}");
    axum::Json(serde_json::json!({ "status": "approved" })).into_response()
}

// --- Browser session grants ---

const BROWSER_GRANT_EXPIRY: i64 = 300; // 5 minutes
const BROWSER_GRANT_SESSION_DURATION: i64 = 86400; // 24 hours

/// Mint a one-time URL that, when opened in a browser, logs the visitor in.
/// Authorized via the standard auth middleware (SSH signature, session, or
/// localhost bypass), so any client that can already hit protected APIs can
/// hand a browser session to itself.
async fn grant_browser_session(
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let _ = state.db.cleanup_expired_browser_grants();

    let token = generate_grant_token();
    let token_hash = hash_token(&token);
    let expires_at = chrono::Utc::now().timestamp() + BROWSER_GRANT_EXPIRY;

    if let Err(e) = state.db.insert_browser_grant(&token_hash, expires_at) {
        tracing::error!("Failed to create browser grant: {e}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let base_url = public_url();
    let url = format!("{base_url}/grant/{token}");

    info!("Browser grant created (expires in {BROWSER_GRANT_EXPIRY}s)");
    axum::Json(serde_json::json!({
        "url": url,
        "expires_in": BROWSER_GRANT_EXPIRY,
    }))
    .into_response()
}

/// Redeem a browser grant token: consumes it, mints a session, and returns
/// HTML that stashes the session token in localStorage before redirecting
/// to the dashboard.
async fn grant_redeem_page(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(token): axum::extract::Path<String>,
) -> impl IntoResponse {
    let token_hash = hash_token(&token);

    let consumed = match state.db.take_browser_grant(&token_hash) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Failed to consume browser grant: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    if !consumed {
        return (StatusCode::NOT_FOUND, axum::response::Html(
            "<html><body><h1>Invalid or expired link</h1><p>This link has already been used or has expired. Run <code>rgb open</code> again.</p></body></html>"
        )).into_response();
    }

    let session = match create_session_with_duration(&state, Some("grant".into()), BROWSER_GRANT_SESSION_DURATION) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Failed to create grant session: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let session_token = match session.0["session_token"].as_str() {
        Some(t) => t.to_string(),
        None => {
            tracing::error!("Missing session_token in grant session response");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    info!("Browser grant redeemed");

    let html = format!(r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Signing you in...</title>
<style>
  body {{ font-family: system-ui, sans-serif; background: #0f0f1a; color: #e0e0e0; display: flex; justify-content: center; align-items: center; min-height: 100vh; margin: 0; }}
  .card {{ background: #1a1a2e; border: 1px solid #333; border-radius: 12px; padding: 2rem; text-align: center; }}
</style>
</head>
<body>
<div class="card"><p>Signing you in...</p></div>
<script>
  localStorage.setItem('rgb_session', {token_json});
  window.location.replace('/');
</script>
</body>
</html>"#,
        token_json = serde_json::json!(session_token),
    );

    axum::response::Html(html).into_response()
}

fn generate_grant_token() -> String {
    use rand::Rng;
    let bytes: [u8; 32] = rand::rng().random();
    format!("rgb_grant_{}", hex::encode(bytes))
}

// --- Auth Middleware ---

/// Middleware that checks authentication.
/// Auth methods (checked in order):
/// 1. Localhost bypass (railway ssh)
/// 2. SSH signature (X-SSH-Signature header)
/// 3. Bearer session token (Authorization header)
pub async fn require_auth(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Response {
    // 1. Localhost bypass
    if let Some(ConnectInfo(addr)) = request.extensions().get::<ConnectInfo<std::net::SocketAddr>>() {
        if addr.ip().is_loopback() {
            return next.run(request).await;
        }
    }

    // 2. SSH signature auth
    if headers.contains_key("x-ssh-signature") {
        return ssh_auth(state, headers, request, next).await;
    }

    // 3. Bearer token auth
    let Some(auth_header) = headers.get("authorization") else {
        return StatusCode::UNAUTHORIZED.into_response();
    };

    let Ok(auth_str) = auth_header.to_str() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };

    let Some(token) = auth_str.strip_prefix("Bearer ") else {
        return StatusCode::UNAUTHORIZED.into_response();
    };

    let token_hash = hash_token(token);
    match state.db.get_session(&token_hash) {
        Ok(Some(_)) => next.run(request).await,
        Ok(None) => StatusCode::UNAUTHORIZED.into_response(),
        Err(e) => {
            tracing::error!("Session lookup failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn ssh_auth(
    state: Arc<AppState>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Response {
    // Validate timestamp
    let timestamp_str = match headers.get("x-ssh-timestamp").and_then(|v| v.to_str().ok()) {
        Some(t) => t.to_string(),
        None => return (StatusCode::UNAUTHORIZED, "Missing X-SSH-Timestamp").into_response(),
    };

    let timestamp: i64 = match timestamp_str.parse() {
        Ok(t) => t,
        Err(_) => return (StatusCode::UNAUTHORIZED, "Invalid timestamp").into_response(),
    };

    let now = chrono::Utc::now().timestamp();
    if (now - timestamp).abs() > SSH_TIMESTAMP_WINDOW {
        return (StatusCode::UNAUTHORIZED, "Timestamp expired").into_response();
    }

    // Parse signature from header
    let sig_str = match headers.get("x-ssh-signature").and_then(|v| v.to_str().ok()) {
        Some(s) => s.to_string(),
        None => return StatusCode::UNAUTHORIZED.into_response(),
    };

    // The header uses literal \n for line breaks in the PEM
    let sig_pem = sig_str.replace("\\n", "\n");

    let signature = match sig_pem.parse::<SshSig>() {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!("Invalid SSH signature: {e}");
            return (StatusCode::UNAUTHORIZED, "Invalid signature format").into_response();
        }
    };

    // Buffer the body (with size limit)
    let method = request.method().to_string();
    let path = request.uri().path().to_string();
    let (parts, body) = request.into_parts();

    let body_bytes = match axum::body::to_bytes(body, SSH_BODY_LIMIT).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, "Body too large").into_response(),
    };

    // Reconstruct signed data: METHOD\nPATH\nTIMESTAMP\nBODY
    let signed_data = format!("{method}\n{path}\n{timestamp_str}\n");
    let mut message = signed_data.into_bytes();
    message.extend_from_slice(&body_bytes);

    // Load SSH credentials and verify
    let ssh_creds = match state.db.list_credentials_by_type("ssh") {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Failed to load SSH credentials: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    for cred in &ssh_creds {
        let key_str = String::from_utf8_lossy(&cred.credential_data);
        if let Ok(pubkey) = PublicKey::from_openssh(&key_str) {
            if pubkey.verify(SSH_NAMESPACE, &message, &signature).is_ok() {
                // Reconstruct request with buffered body
                let request = Request::from_parts(parts, Body::from(body_bytes));
                return next.run(request).await;
            }
        }
    }

    (StatusCode::UNAUTHORIZED, "No matching SSH key").into_response()
}

// --- Helpers ---

/// Check if a request has a valid session token (for use outside the middleware).
fn is_authenticated(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(auth_header) = headers.get("authorization") else {
        return false;
    };
    let Ok(auth_str) = auth_header.to_str() else {
        return false;
    };
    let Some(token) = auth_str.strip_prefix("Bearer ") else {
        return false;
    };
    let token_hash = hash_token(token);
    matches!(state.db.get_session(&token_hash), Ok(Some(_)))
}

const CLI_SESSION_DURATION: i64 = 30 * 86400; // 30 days

fn create_session(state: &AppState, credential_id: Option<String>) -> Result<axum::Json<serde_json::Value>, String> {
    create_session_with_duration(state, credential_id, 86400) // 24 hours
}

fn create_session_with_duration(state: &AppState, credential_id: Option<String>, duration_secs: i64) -> Result<axum::Json<serde_json::Value>, String> {
    let session_token = generate_session_token();
    let token_hash = hash_token(&session_token);
    let now = chrono::Utc::now().timestamp();
    let expires_at = now + duration_secs;

    let session = Session {
        token_hash,
        credential_id,
        created_at: now,
        expires_at,
    };

    state.db.insert_session(&session)?;
    let _ = state.db.cleanup_expired_sessions();

    Ok(axum::Json(serde_json::json!({
        "session_token": session_token,
        "expires_at": expires_at,
    })))
}

fn public_url() -> String {
    std::env::var("RAILWAY_PUBLIC_DOMAIN")
        .or_else(|_| std::env::var("RAILWAY_STATIC_URL"))
        .map(|d| {
            let d = d.strip_prefix("https://").or(d.strip_prefix("http://")).unwrap_or(&d);
            format!("https://{d}")
        })
        .unwrap_or_else(|_| {
            let port = std::env::var("PORT").unwrap_or_else(|_| "8080".into());
            format!("http://localhost:{port}")
        })
}

fn generate_session_token() -> String {
    use rand::Rng;
    let bytes: [u8; 32] = rand::rng().random();
    format!("rgb_{}", hex::encode(bytes))
}

pub fn hash_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}
