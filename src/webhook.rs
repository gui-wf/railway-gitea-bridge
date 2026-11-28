use std::sync::Arc;

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tracing::{error, info, warn};

use crate::AppState;
use crate::forge::ForgeClient;

type HmacSha256 = Hmac<Sha256>;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/webhook/{forge_type}/{owner}/{repo}",
        post(handle_webhook),
    )
}

#[derive(serde::Deserialize)]
struct PushEvent {
    #[serde(rename = "ref")]
    git_ref: String,
    after: String,
    repository: PushRepository,
}

#[derive(serde::Deserialize)]
struct PushRepository {
    id: Option<i64>,
    full_name: String,
}

async fn handle_webhook(
    State(state): State<Arc<AppState>>,
    Path((_forge_type, owner, repo)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let url_repo_name = format!("{owner}/{repo}");

    // Parse body early so we can use repository.id for lookup
    let event: PushEvent = match serde_json::from_slice(&body) {
        Ok(e) => e,
        Err(e) => {
            warn!("Failed to parse push event for {url_repo_name}: {e}");
            return StatusCode::BAD_REQUEST;
        }
    };

    // Look up all mappings for this repo (supports monorepo with multiple services)
    let mappings = match lookup_mappings(&state, event.repository.id, &url_repo_name, &event.repository.full_name) {
        Ok(m) if !m.is_empty() => m,
        Ok(_) => {
            warn!("No mapping found for {url_repo_name} (repo id: {:?})", event.repository.id);
            return StatusCode::NOT_FOUND;
        }
        Err(e) => {
            error!("Database error looking up {url_repo_name}: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
    };

    // Verify HMAC signature (all mappings for a repo share the same secret)
    let signature = extract_signature(&headers);
    if !verify_signature(&body, &mappings[0].webhook_secret, signature.as_deref()) {
        warn!("Invalid webhook signature for {url_repo_name}");
        return StatusCode::UNAUTHORIZED;
    }

    let repo_full_name = &event.repository.full_name;
    let push_branch = event.git_ref.strip_prefix("refs/heads/").unwrap_or(&event.git_ref);
    let commit_sha = &event.after;

    // Download archive from forge once (shared across all mappings)
    let (current_owner, current_repo) = match repo_full_name.split_once('/') {
        Some(parts) => parts,
        None => (owner.as_str(), repo.as_str()),
    };

    let forge_token = match &state.forge_token {
        Some(t) => t,
        None => {
            error!("No GITEA_TOKEN configured - cannot download archive");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
    };

    let forge = ForgeClient::new(&state.forge_url, forge_token, &state.http);
    let archive = match forge.download_archive(current_owner, current_repo, commit_sha).await {
        Ok(a) => a,
        Err(e) => {
            error!("Failed to download archive for {repo_full_name}: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
    };

    info!(
        "Downloaded {:.1} KB archive for {repo_full_name}",
        archive.len() as f64 / 1024.0
    );

    // Deploy to each mapping (different services/root_directories)
    let mut any_failed = false;
    for mapping in &mappings {
        // Check branch filter per mapping
        if let Some(ref deploy_branch) = mapping.deploy_branch {
            if push_branch != deploy_branch {
                info!(
                    "Skipping {} -> {} (branch {push_branch} != {deploy_branch})",
                    repo_full_name, mapping.railway_service_id
                );
                continue;
            }
        }

        let root_dir_label = mapping.root_directory.as_deref().unwrap_or(".");
        info!("Deploying {repo_full_name}@{commit_sha} [{root_dir_label}] -> {}", mapping.railway_service_id);

        // Flatten tarball with root_directory filter
        let flattened = match flatten_tarball(archive.clone(), mapping.root_directory.as_deref()) {
            Ok(a) => a,
            Err(e) => {
                error!("Failed to repack archive for {} [{}]: {e}", repo_full_name, root_dir_label);
                any_failed = true;
                continue;
            }
        };

        info!(
            "Repacked to {:.1} KB for {} [{}]",
            flattened.len() as f64 / 1024.0,
            mapping.railway_service_id,
            root_dir_label
        );

        // Upload to Railway
        match crate::railway::deploy(
            &state.http,
            &state.railway_token,
            &mapping.railway_service_id,
            &mapping.railway_environment_id,
            flattened,
        )
        .await
        {
            Ok(resp) => {
                info!(
                    "Deploy triggered for {} [{}]: deployment_id={:?}",
                    repo_full_name, root_dir_label, resp.deployment_id
                );
            }
            Err(e) => {
                error!("Failed to deploy {} [{}]: {e}", repo_full_name, root_dir_label);
                any_failed = true;
            }
        }
    }

    if any_failed { StatusCode::INTERNAL_SERVER_ERROR } else { StatusCode::OK }
}

/// Look up all mappings for a repo (supports monorepo with multiple services).
/// Tries forge repo ID first (rename-resilient), then falls back to name.
fn lookup_mappings(
    state: &Arc<AppState>,
    forge_repo_id: Option<i64>,
    url_repo_name: &str,
    payload_repo_name: &str,
) -> Result<Vec<crate::db::Mapping>, String> {
    // Try by forge repo ID first (survives renames)
    if let Some(repo_id) = forge_repo_id {
        let mappings = state.db.get_mappings_by_forge_repo_id(repo_id)?;
        if !mappings.is_empty() {
            // Check if the repo was renamed
            if mappings[0].repo_full_name != payload_repo_name {
                info!(
                    "Repo rename detected: {} -> {} (forge id: {})",
                    mappings[0].repo_full_name, payload_repo_name, repo_id
                );
                for m in &mappings {
                    if let Err(e) = state.db.update_mapping_repo_name(&m.id, payload_repo_name) {
                        warn!("Failed to update repo name after rename: {e}");
                    }
                }
            }
            return Ok(mappings);
        }
    }

    // Fall back to name-based lookup (for old mappings without forge_repo_id)
    state.db.get_mappings_by_repo(url_repo_name)
}

/// Extract webhook signature from headers.
/// Supports X-Gitea-Signature, X-Forgejo-Signature, X-Gogs-Signature, X-Hub-Signature-256.
fn extract_signature(headers: &HeaderMap) -> Option<String> {
    for header_name in [
        "X-Gitea-Signature",
        "X-Forgejo-Signature",
        "X-Gogs-Signature",
    ] {
        if let Some(val) = headers.get(header_name) {
            return val.to_str().ok().map(|s| s.to_string());
        }
    }

    // GitHub-style: X-Hub-Signature-256 has "sha256=" prefix
    if let Some(val) = headers.get("X-Hub-Signature-256") {
        return val
            .to_str()
            .ok()
            .and_then(|s| s.strip_prefix("sha256="))
            .map(|s| s.to_string());
    }

    None
}

/// Re-pack a .tar.gz, stripping the top-level directory that Gitea adds.
///
/// Gitea archives look like `repo-name/src/main.rs`. Railway expects `src/main.rs`.
/// This decompresses, strips the first path component, and re-compresses.
///
/// If `root_directory` is set, only files under that path are included,
/// with the root_directory prefix stripped (for monorepo deploys).
fn flatten_tarball(input: Bytes, root_directory: Option<&str>) -> Result<Bytes, String> {
    use flate2::read::GzDecoder;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Read;
    use tar::{Archive, Builder, Header};

    let root_dir = root_directory
        .map(|r| r.trim_matches('/'))
        .filter(|r| !r.is_empty());

    let decoder = GzDecoder::new(input.as_ref());
    let mut archive = Archive::new(decoder);

    let mut output = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = Builder::new(&mut output);

        for entry in archive.entries().map_err(|e| format!("read tar: {e}"))? {
            let mut entry = entry.map_err(|e| format!("read entry: {e}"))?;
            let path = entry
                .path()
                .map_err(|e| format!("read path: {e}"))?
                .to_path_buf();

            // Strip the first component (e.g. "railway-gitea-bridge/" -> "")
            let stripped: std::path::PathBuf = path.components().skip(1).collect();
            if stripped.as_os_str().is_empty() {
                continue; // skip the top-level directory entry itself
            }

            // Apply root_directory filter for monorepo deploys
            let final_path = if let Some(root) = root_dir {
                let root_prefix = format!("{root}/");
                let stripped_str = stripped.to_string_lossy();
                if stripped_str == root {
                    continue; // skip the root_directory entry itself
                } else if let Some(remainder) = stripped_str.strip_prefix(&root_prefix) {
                    if remainder.is_empty() {
                        continue;
                    }
                    std::path::PathBuf::from(remainder)
                } else {
                    continue; // outside root_directory, skip
                }
            } else {
                stripped
            };

            let mut header = Header::new_gnu();
            header.set_size(entry.size());
            header.set_mode(entry.header().mode().unwrap_or(0o644));
            header.set_entry_type(entry.header().entry_type());

            let mut data = Vec::new();
            entry.read_to_end(&mut data).map_err(|e| format!("read data: {e}"))?;

            // Pass the path to `append_data` rather than calling
            // `header.set_path` directly. `append_data` emits a GNU long-name
            // extension entry automatically when the path exceeds the USTAR
            // header limits (name field is 100 bytes), and it also sets the
            // checksum. Setting the path directly on the header would fail with
            // "provided value is too long" for paths over 100 characters.
            builder
                .append_data(&mut header, &final_path, data.as_slice())
                .map_err(|e| format!("append entry: {e}"))?;
        }

        builder.finish().map_err(|e| format!("finish tar: {e}"))?;
    }

    let compressed = output.finish().map_err(|e| format!("finish gz: {e}"))?;
    Ok(Bytes::from(compressed))
}

/// Verify HMAC-SHA256 signature.
fn verify_signature(body: &[u8], secret: &str, signature: Option<&str>) -> bool {
    let Some(sig_hex) = signature else {
        return false;
    };

    let Ok(sig_bytes) = hex::decode(sig_hex) else {
        return false;
    };

    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };

    mac.update(body);
    mac.verify_slice(&sig_bytes).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Read;
    use tar::{Archive, Builder, Header};

    /// Build a gzipped tar containing a single regular file at `path` holding
    /// `contents`, mirroring the shape Gitea produces (entries are prefixed by a
    /// top-level directory that `flatten_tarball` strips).
    fn make_tarball(path: &str, contents: &[u8]) -> Bytes {
        let mut output = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = Builder::new(&mut output);
            let mut header = Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            builder
                .append_data(&mut header, path, contents)
                .unwrap();
            builder.finish().unwrap();
        }
        Bytes::from(output.finish().unwrap())
    }

    /// Read a gzipped tar back into a map of path -> contents.
    fn read_tarball(data: &Bytes) -> std::collections::HashMap<String, Vec<u8>> {
        let decoder = GzDecoder::new(data.as_ref());
        let mut archive = Archive::new(decoder);
        let mut out = std::collections::HashMap::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).unwrap();
            out.insert(path, buf);
        }
        out
    }

    #[test]
    fn repacks_paths_over_100_chars() {
        // A path well over the 100-byte USTAR name limit. After the top-level
        // "repo/" prefix is stripped this is the real entry path (~140 chars).
        let long_inner = "tests/calibration/results/alignscore-engineer_alignscore-experiment-d554f46f-full_pr1_nonAlignReg-extra-padding-to-exceed-one-hundred-bytes.json";
        assert!(long_inner.len() > 100, "test path must exceed USTAR limit");
        let input_path = format!("repo/{long_inner}");

        let input = make_tarball(&input_path, b"calibration data");

        // The buggy version (header.set_path) errored here with
        // "set path: provided value is too long".
        let repacked = flatten_tarball(input, None).expect("repack should succeed");

        let entries = read_tarball(&repacked);
        let contents = entries
            .get(long_inner)
            .unwrap_or_else(|| panic!("long path not found in repacked tar: {:?}", entries.keys()));
        assert_eq!(contents, b"calibration data");
    }

    #[test]
    fn repacks_short_paths_unchanged() {
        let input = make_tarball("repo/src/main.rs", b"fn main() {}");
        let repacked = flatten_tarball(input, None).expect("repack should succeed");
        let entries = read_tarball(&repacked);
        assert_eq!(entries.get("src/main.rs").map(|v| v.as_slice()), Some(&b"fn main() {}"[..]));
    }
}
