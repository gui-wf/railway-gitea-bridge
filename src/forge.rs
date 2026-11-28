use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::info;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repo {
    pub id: i64,
    pub full_name: String,
    pub description: String,
    pub default_branch: String,
    pub html_url: String,
    pub topics: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookCreateResponse {
    pub id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookInfo {
    pub id: i64,
    pub config: WebhookConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookConfig {
    pub url: String,
}

/// Gitea/Forgejo-compatible API client.
/// Works with Gitea, Forgejo, Codeberg, and Gogs.
pub struct ForgeClient {
    base_url: String,
    token: String,
    http: Client,
}

impl ForgeClient {
    pub fn new(base_url: &str, token: &str, http: &Client) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http: http.clone(),
        }
    }

    /// List repositories accessible to the authenticated user.
    pub async fn list_repos(&self) -> Result<Vec<Repo>, String> {
        let mut all_repos = Vec::new();
        let mut page = 1u32;
        let limit = 50;

        loop {
            let url = format!(
                "{}/api/v1/repos/search?page={page}&limit={limit}",
                self.base_url
            );

            let resp = self
                .http
                .get(&url)
                .header("Authorization", format!("token {}", self.token))
                .send()
                .await
                .map_err(|e| format!("Failed to list repos: {e}"))?;

            if !resp.status().is_success() {
                return Err(format!(
                    "Gitea API returned {} listing repos",
                    resp.status()
                ));
            }

            let repos: GiteaSearchResult = resp
                .json()
                .await
                .map_err(|e| format!("Failed to parse repos: {e}"))?;

            let count = repos.data.len();
            for r in repos.data {
                all_repos.push(Repo {
                    id: r.id,
                    full_name: r.full_name,
                    description: r.description.unwrap_or_default(),
                    default_branch: r.default_branch,
                    html_url: r.html_url,
                    topics: r.topics,
                });
            }

            if count < limit as usize {
                break;
            }
            page += 1;
        }

        Ok(all_repos)
    }

    /// Create a webhook on a repository.
    pub async fn create_webhook(
        &self,
        owner: &str,
        repo: &str,
        webhook_url: &str,
        secret: &str,
    ) -> Result<WebhookCreateResponse, String> {
        let url = format!(
            "{}/api/v1/repos/{owner}/{repo}/hooks",
            self.base_url
        );

        let body = serde_json::json!({
            "type": "gitea",
            "config": {
                "url": webhook_url,
                "content_type": "json",
                "secret": secret,
            },
            "events": ["push"],
            "active": true,
        });

        info!("Creating webhook on {owner}/{repo} -> {webhook_url}");

        let resp = self
            .http
            .post(&url)
            .header("Authorization", format!("token {}", self.token))
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Failed to create webhook: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("Gitea API returned {status} creating webhook: {body}"));
        }

        resp.json()
            .await
            .map_err(|e| format!("Failed to parse webhook response: {e}"))
    }

    /// List webhooks on a repository.
    pub async fn list_webhooks(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<Vec<WebhookInfo>, String> {
        let url = format!(
            "{}/api/v1/repos/{owner}/{repo}/hooks",
            self.base_url
        );

        let resp = self
            .http
            .get(&url)
            .header("Authorization", format!("token {}", self.token))
            .send()
            .await
            .map_err(|e| format!("Failed to list webhooks: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!(
                "Gitea API returned {} listing webhooks",
                resp.status()
            ));
        }

        resp.json()
            .await
            .map_err(|e| format!("Failed to parse webhooks response: {e}"))
    }

    /// Delete a webhook from a repository.
    pub async fn delete_webhook(
        &self,
        owner: &str,
        repo: &str,
        hook_id: i64,
    ) -> Result<(), String> {
        let url = format!(
            "{}/api/v1/repos/{owner}/{repo}/hooks/{hook_id}",
            self.base_url
        );

        let resp = self
            .http
            .delete(&url)
            .header("Authorization", format!("token {}", self.token))
            .send()
            .await
            .map_err(|e| format!("Failed to delete webhook: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!(
                "Gitea API returned {} deleting webhook",
                resp.status()
            ));
        }

        Ok(())
    }

    /// Download repository source archive as bytes.
    pub async fn download_archive(
        &self,
        owner: &str,
        repo: &str,
        git_ref: &str,
    ) -> Result<bytes::Bytes, String> {
        let url = format!(
            "{}/api/v1/repos/{owner}/{repo}/archive/{git_ref}.tar.gz",
            self.base_url
        );

        info!("Downloading archive: {owner}/{repo}@{git_ref}");

        let resp = self
            .http
            .get(&url)
            .header("Authorization", format!("token {}", self.token))
            .send()
            .await
            .map_err(|e| format!("Failed to download archive: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!(
                "Gitea API returned {} downloading archive",
                resp.status()
            ));
        }

        resp.bytes()
            .await
            .map_err(|e| format!("Failed to read archive bytes: {e}"))
    }
}

#[derive(Deserialize)]
struct GiteaSearchResult {
    data: Vec<GiteaRepo>,
}

#[derive(Deserialize)]
struct GiteaRepo {
    id: i64,
    full_name: String,
    description: Option<String>,
    default_branch: String,
    html_url: String,
    #[serde(default)]
    topics: Vec<String>,
}
