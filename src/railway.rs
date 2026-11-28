use bytes::Bytes;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::info;

/// The type of Railway API token.
#[derive(Debug, Clone)]
pub enum TokenType {
    /// Account-level token - can access all projects.
    Account,
    /// Project-scoped token - limited to the given project ID.
    Project(String),
}

impl TokenType {
    pub fn as_str(&self) -> &str {
        match self {
            TokenType::Account => "account",
            TokenType::Project(_) => "project",
        }
    }
}

/// Detect whether a Railway token is account-level or project-scoped.
pub async fn detect_token_type(http: &Client, token: &str) -> Result<TokenType, String> {
    let query = serde_json::json!({
        "query": "query { projectToken { projectId } }"
    });
    let resp = graphql(http, token, &query).await?;

    if let Some(project_id) = resp["data"]["projectToken"]["projectId"].as_str() {
        Ok(TokenType::Project(project_id.to_string()))
    } else {
        Ok(TokenType::Account)
    }
}

/// Update or create a service variable via Railway's GraphQL API.
pub async fn upsert_variable(
    http: &Client,
    token: &str,
    project_id: &str,
    environment_id: &str,
    service_id: &str,
    name: &str,
    value: &str,
) -> Result<(), String> {
    let query = serde_json::json!({
        "query": r#"
            mutation($input: VariableUpsertInput!) {
                variableUpsert(input: $input)
            }
        "#,
        "variables": {
            "input": {
                "projectId": project_id,
                "environmentId": environment_id,
                "serviceId": service_id,
                "name": name,
                "value": value,
            }
        }
    });

    let resp = graphql(http, token, &query).await?;

    if resp.get("errors").is_some() {
        return Err(format!("variableUpsert failed: {resp}"));
    }

    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployResponse {
    pub deployment_id: Option<String>,
    pub url: Option<String>,
    pub logs_url: Option<String>,
}

/// Upload source tarball to Railway and trigger a deploy.
///
/// Uses Railway's upload endpoint at backboard.railway.com - the same one
/// the `railway up` CLI command uses internally.
pub async fn deploy(
    http: &Client,
    railway_token: &str,
    service_id: &str,
    environment_id: &str,
    tarball: Bytes,
) -> Result<DeployResponse, String> {
    // Get the project ID from the service via GraphQL
    let project_id = get_project_id(http, railway_token, service_id).await?;

    // POST tarball to Railway's upload endpoint
    // Endpoint: POST /project/{projectId}/environment/{envId}/up?serviceId={serviceId}
    // Auth: project-access-token header (for RAILWAY_TOKEN) or Authorization: Bearer
    // Body: raw gzipped tarball
    let upload_url = format!(
        "https://backboard.railway.com/project/{project_id}/environment/{environment_id}/up?serviceId={service_id}"
    );

    info!(
        "Uploading {:.1} KB to Railway (service: {service_id})",
        tarball.len() as f64 / 1024.0
    );

    let resp = http
        .post(&upload_url)
        .header("project-access-token", railway_token)
        .header("Authorization", format!("Bearer {railway_token}"))
        .header("Content-Type", "application/gzip")
        .header("x-source", "railway-gitea-bridge")
        .body(tarball)
        .send()
        .await
        .map_err(|e| format!("Upload request failed: {e}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("Railway upload returned {status}: {body}"));
    }

    let deploy_resp: DeployResponse = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse deploy response: {e}"))?;

    info!(
        "Deploy triggered: deployment_id={:?}",
        deploy_resp.deployment_id
    );

    Ok(deploy_resp)
}

#[derive(Debug, Clone, Serialize)]
pub struct RailwayService {
    pub id: String,
    pub name: String,
    pub project_id: String,
}

/// List all Railway services visible to this token.
///
/// Supports two token types:
/// - Project-scoped tokens: discovers the single project, lists its services
/// - Account tokens: lists all projects and all their services
///
/// Uses the cached token type from startup to avoid re-detecting on every call.
pub async fn list_services(
    http: &Client,
    railway_token: &str,
    token_type: &str,
) -> Result<Vec<RailwayService>, String> {
    // Use cached token type; fall back to detection if unknown
    let tt = if token_type == "unknown" {
        detect_token_type(http, railway_token).await?
    } else if token_type == "project" {
        // Need the project ID - must detect
        detect_token_type(http, railway_token).await?
    } else {
        TokenType::Account
    };

    match tt {
        TokenType::Project(project_id) => {
            info!("Project-scoped token, listing services for project {project_id}");
            return list_project_services(http, railway_token, &project_id).await;
        }
        TokenType::Account => {
            info!("Account token, listing services across all projects");
        }
    }
    let query = serde_json::json!({
        "query": r#"
            query {
                projects {
                    edges {
                        node {
                            id
                            name
                            services {
                                edges {
                                    node {
                                        id
                                        name
                                    }
                                }
                            }
                        }
                    }
                }
            }
        "#
    });

    let resp = graphql(http, railway_token, &query).await?;

    let project_edges = resp["data"]["projects"]["edges"]
        .as_array()
        .ok_or_else(|| format!("Failed to list projects (is RAILWAY_TOKEN valid?): {resp}"))?;

    let mut services = Vec::new();
    for project_edge in project_edges {
        let project = &project_edge["node"];
        let project_name = project["name"].as_str().unwrap_or("?");
        let proj_id = project["id"].as_str().unwrap_or("").to_string();
        if let Some(svc_edges) = project["services"]["edges"].as_array() {
            for edge in svc_edges {
                let node = &edge["node"];
                if let (Some(id), Some(name)) = (node["id"].as_str(), node["name"].as_str()) {
                    services.push(RailwayService {
                        id: id.to_string(),
                        name: format!("{project_name}/{name}"),
                        project_id: proj_id.clone(),
                    });
                }
            }
        }
    }

    Ok(services)
}

/// List services in a single project.
async fn list_project_services(
    http: &Client,
    railway_token: &str,
    project_id: &str,
) -> Result<Vec<RailwayService>, String> {
    let query = serde_json::json!({
        "query": "query($id: String!) { project(id: $id) { services { edges { node { id name } } } } }",
        "variables": { "id": project_id }
    });

    let resp = graphql(http, railway_token, &query).await?;

    let edges = resp["data"]["project"]["services"]["edges"]
        .as_array()
        .ok_or_else(|| format!("Failed to parse services from response: {resp}"))?;

    let services = edges
        .iter()
        .filter_map(|edge| {
            let node = &edge["node"];
            Some(RailwayService {
                id: node["id"].as_str()?.to_string(),
                name: node["name"].as_str()?.to_string(),
                project_id: project_id.to_string(),
            })
        })
        .collect();

    Ok(services)
}

#[derive(Debug, Clone, Serialize)]
pub struct RailwayEnvironment {
    pub id: String,
    pub name: String,
    pub project_id: String,
}

/// List environments in the project associated with this token.
///
/// Uses the cached token type from startup.
pub async fn list_environments(
    http: &Client,
    railway_token: &str,
    token_type: &str,
) -> Result<Vec<RailwayEnvironment>, String> {
    let tt = if token_type == "account" {
        TokenType::Account
    } else {
        detect_token_type(http, railway_token).await?
    };

    match tt {
        TokenType::Project(project_id) => {
            list_project_environments(http, railway_token, &project_id).await
        }
        TokenType::Account => list_all_environments(http, railway_token).await,
    }
}

async fn list_project_environments(
    http: &Client,
    railway_token: &str,
    project_id: &str,
) -> Result<Vec<RailwayEnvironment>, String> {
    let query = serde_json::json!({
        "query": "query($id: String!) { project(id: $id) { environments { edges { node { id name } } } } }",
        "variables": { "id": project_id }
    });

    let resp = graphql(http, railway_token, &query).await?;

    let edges = resp["data"]["project"]["environments"]["edges"]
        .as_array()
        .ok_or_else(|| format!("Failed to parse environments: {resp}"))?;

    let envs = edges
        .iter()
        .filter_map(|edge| {
            let node = &edge["node"];
            Some(RailwayEnvironment {
                id: node["id"].as_str()?.to_string(),
                name: node["name"].as_str()?.to_string(),
                project_id: project_id.to_string(),
            })
        })
        .collect();

    Ok(envs)
}

async fn list_all_environments(
    http: &Client,
    railway_token: &str,
) -> Result<Vec<RailwayEnvironment>, String> {
    let query = serde_json::json!({
        "query": r#"
            query {
                projects {
                    edges {
                        node {
                            id
                            name
                            environments {
                                edges {
                                    node {
                                        id
                                        name
                                    }
                                }
                            }
                        }
                    }
                }
            }
        "#
    });

    let resp = graphql(http, railway_token, &query).await?;

    let project_edges = resp["data"]["projects"]["edges"]
        .as_array()
        .ok_or_else(|| format!("Failed to list project environments: {resp}"))?;

    let mut envs = Vec::new();
    for project_edge in project_edges {
        let project = &project_edge["node"];
        let project_name = project["name"].as_str().unwrap_or("?");
        let proj_id = project["id"].as_str().unwrap_or("").to_string();
        if let Some(env_edges) = project["environments"]["edges"].as_array() {
            for edge in env_edges {
                let node = &edge["node"];
                if let (Some(id), Some(name)) = (node["id"].as_str(), node["name"].as_str()) {
                    envs.push(RailwayEnvironment {
                        id: id.to_string(),
                        name: format!("{project_name}/{name}"),
                        project_id: proj_id.clone(),
                    });
                }
            }
        }
    }

    Ok(envs)
}

/// Send a GraphQL request to Railway's API.
///
/// Railway accepts two auth styles:
/// - Project-scoped tokens: `project-access-token` header
/// - Account tokens: `Authorization: Bearer` header
///
/// We send both headers. Railway ignores the one that doesn't match.
async fn graphql(
    http: &Client,
    railway_token: &str,
    query: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let resp = http
        .post("https://backboard.railway.com/graphql/v2")
        .header("project-access-token", railway_token)
        .header("Authorization", format!("Bearer {railway_token}"))
        .json(query)
        .send()
        .await
        .map_err(|e| format!("GraphQL request failed: {e}"))?;

    resp.json()
        .await
        .map_err(|e| format!("Failed to parse GraphQL response: {e}"))
}

/// Check whether a Railway service still exists.
///
/// Returns `Ok(true)` if the service exists, `Ok(false)` if it has been deleted
/// (Railway returns `null` for the service field). Returns `Err` on API/network
/// failures so callers can distinguish "confirmed gone" from "couldn't check".
pub async fn check_service_exists(
    http: &Client,
    railway_token: &str,
    service_id: &str,
) -> Result<bool, String> {
    let query = serde_json::json!({
        "query": "query($id: String!) { service(id: $id) { id } }",
        "variables": { "id": service_id }
    });

    let resp = graphql(http, railway_token, &query).await?;

    if resp.get("errors").is_some() {
        return Err(format!("GraphQL errors checking service {service_id}: {resp}"));
    }

    Ok(resp["data"]["service"]["id"].as_str().is_some())
}

/// Check whether Railway's API is healthy by querying their status page.
///
/// Returns `Ok(true)` if healthy (`indicator == "none"`), `Ok(false)` if degraded.
/// Returns `Err` on network failure (caller should treat as "unknown, skip cleanup").
pub async fn check_railway_status(http: &Client) -> Result<bool, String> {
    let resp = http
        .get("https://status.railway.com/api/v2/status.json")
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("Failed to fetch Railway status: {e}"))?;

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse Railway status response: {e}"))?;

    let indicator = body["status"]["indicator"]
        .as_str()
        .unwrap_or("unknown");

    Ok(indicator == "none")
}

/// Get the project ID for a service via Railway's GraphQL API.
async fn get_project_id(
    http: &Client,
    railway_token: &str,
    service_id: &str,
) -> Result<String, String> {
    let query = serde_json::json!({
        "query": "query($serviceId: String!) { service(id: $serviceId) { projectId } }",
        "variables": { "serviceId": service_id }
    });

    let body = graphql(http, railway_token, &query).await?;

    body["data"]["service"]["projectId"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| format!("Failed to get projectId from response: {body}"))
}
