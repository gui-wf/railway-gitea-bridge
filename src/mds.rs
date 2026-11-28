//! FIDO Metadata Service (MDS) integration.
//!
//! Pulls the FIDO Alliance's MDS BLOB at startup (cached to disk on the
//! Railway volume) and parses just enough of it to build an AAGUID ->
//! description map. We deliberately don't pull in the `fido-mds` crate -
//! the upstream parser is fragile against new schema fields (we hit
//! `unknown field iconDark` once already). All we want is one string per
//! authenticator, so a tolerant in-house parser is both smaller and more
//! durable.
//!
//! Refresh runs once on startup and then weekly in the background. If the
//! fetch or parse fails, we keep serving with whatever's currently loaded;
//! registration falls back to the static list (`aaguid_names`) and UA
//! parsing as before.
//!
//! Signature verification: skipped. We trust the HTTPS channel to
//! `mds3.fidoalliance.org` for what amounts to a friendly-name lookup.
//! If the data is ever used for security decisions (attestation trust,
//! revocation), this needs to grow JWT verification.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::RwLock;
use std::time::{Duration, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use tracing::{info, warn};
use uuid::Uuid;

const MDS_URL: &str = "https://mds3.fidoalliance.org/";
const CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 3600); // 7 days
const REFRESH_INTERVAL: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Default)]
pub struct MdsCache {
    inner: RwLock<HashMap<Uuid, String>>,
}

impl MdsCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lookup(&self, aaguid: &Uuid) -> Option<String> {
        self.inner.read().ok()?.get(aaguid).cloned()
    }

    fn replace(&self, map: HashMap<Uuid, String>) {
        if let Ok(mut guard) = self.inner.write() {
            let count = map.len();
            *guard = map;
            info!("MDS cache loaded: {count} FIDO2 entries");
        }
    }
}

fn cache_path() -> PathBuf {
    let dir = std::env::var("DATA_DIR").unwrap_or_else(|_| "/data".into());
    PathBuf::from(dir).join("mds-cache.jwt")
}

fn cache_is_fresh(path: &PathBuf) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
        .is_some_and(|age| age < CACHE_TTL)
}

/// Minimal subset of the MDS BLOB JSON we care about. Unknown fields are
/// ignored by default - serde_json is tolerant unless told otherwise -
/// which is the whole point of rolling our own.
#[derive(serde::Deserialize)]
struct Blob {
    #[serde(default)]
    entries: Vec<Entry>,
}

#[derive(serde::Deserialize)]
struct Entry {
    #[serde(default)]
    aaguid: Option<String>,
    #[serde(default, rename = "metadataStatement")]
    metadata_statement: Option<MetadataStatement>,
}

#[derive(serde::Deserialize)]
struct MetadataStatement {
    #[serde(default)]
    description: Option<String>,
}

fn parse_blob(jwt: &str) -> Result<HashMap<Uuid, String>, String> {
    let payload_b64 = jwt
        .trim()
        .split('.')
        .nth(1)
        .ok_or("MDS JWT missing payload segment")?;
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|e| format!("MDS JWT base64 decode failed: {e}"))?;
    let blob: Blob = serde_json::from_slice(&payload_bytes)
        .map_err(|e| format!("MDS JSON parse failed: {e}"))?;

    let map: HashMap<Uuid, String> = blob
        .entries
        .into_iter()
        .filter_map(|e| {
            let aaguid_str = e.aaguid?;
            let aaguid = Uuid::parse_str(&aaguid_str).ok()?;
            let desc = e.metadata_statement?.description?;
            Some((aaguid, desc))
        })
        .collect();

    Ok(map)
}

async fn fetch_and_parse(client: &reqwest::Client) -> Result<HashMap<Uuid, String>, String> {
    let path = cache_path();
    let jwt = if cache_is_fresh(&path) {
        info!("MDS cache fresh, reading from {}", path.display());
        std::fs::read_to_string(&path).map_err(|e| format!("MDS cache read failed: {e}"))?
    } else {
        info!("Fetching MDS BLOB from {MDS_URL}");
        let resp = client
            .get(MDS_URL)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| format!("MDS fetch failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("MDS fetch returned HTTP {}", resp.status()));
        }
        let body = resp.text().await.map_err(|e| format!("MDS body read: {e}"))?;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = std::fs::write(&path, &body) {
            warn!("Failed to cache MDS to {}: {e}", path.display());
        }
        body
    };

    parse_blob(&jwt)
}

/// Run MDS fetch+parse once now, then forever every REFRESH_INTERVAL.
pub fn spawn_refresher(cache: std::sync::Arc<MdsCache>, http: reqwest::Client) {
    tokio::spawn(async move {
        loop {
            match fetch_and_parse(&http).await {
                Ok(map) => cache.replace(map),
                Err(e) => warn!("MDS refresh failed (using existing cache): {e}"),
            }
            tokio::time::sleep(REFRESH_INTERVAL).await;
        }
    });
}
