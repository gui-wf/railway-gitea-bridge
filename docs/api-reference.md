# API Reference

All endpoints except `/webhook/*`, `/webauthn/*`, `/cli/auth/*` (start/page/poll), and `/health` require authentication. Auth methods:

1. **Session token** - `Authorization: Bearer <session_token>` header (obtained via WebAuthn login)
2. **SSH signature** - `X-SSH-Signature` and `X-SSH-Timestamp` headers (see SSH Auth below)
3. **Localhost** - requests from 127.0.0.1 bypass auth entirely

## Authentication

### GET /health

Always returns 200. No auth required.

### GET /webauthn/available

Check whether passkeys are registered and whether the bridge is in setup mode.

```json
// Response (200)
{
  "available": true,
  "setup_mode": false
}
```

- `available`: true if at least one passkey is registered (login is possible)
- `setup_mode`: true if zero credentials exist (passkey registration open without auth)

### POST /webauthn/register/start

Start passkey registration. In setup mode (zero credentials): no auth required. After setup: requires a valid session.

```json
// Response (200)
{
  "challenge": { /* CreationChallengeResponse - pass to navigator.credentials.create() */ },
  "challenge_id": "uuid"
}
```

### POST /webauthn/register/finish

Complete passkey registration. Same auth rules as register/start.

```json
// Request
{
  "credential": { /* RegisterPublicKeyCredential from navigator.credentials.create() */ },
  "challenge_id": "uuid"
}

// Response (200)
{ "status": "ok", "credential_id": "uuid" }
```

### POST /webauthn/authenticate/start

Start passkey authentication. No auth required. Returns 404 if no passkeys registered.

```json
// Response (200)
{
  "challenge": { /* RequestChallengeResponse - pass to navigator.credentials.get() */ },
  "challenge_id": "uuid"
}
```

### POST /webauthn/authenticate/finish

Complete passkey authentication. Returns a session token.

```json
// Request
{
  "credential": { /* PublicKeyCredential from navigator.credentials.get() */ },
  "challenge_id": "uuid"
}

// Response (200)
{ "session_token": "rgb_...", "expires_at": 1712793600 }
```

Session tokens have a 24-hour TTL (browser) or 30-day TTL (CLI). After expiry, authenticate again.

## CLI Device Auth

Browser-based authentication for the `rgb` CLI. The CLI starts an auth request, opens the browser for passkey approval, then polls until approved.

### POST /cli/auth/start

Create a CLI auth request. No auth required.

```json
// Response (200)
{
  "auth_id": "uuid",
  "browser_url": "https://bridge.example.com/cli/auth/uuid",
  "expires_in": 600
}
```

### GET /cli/auth/{auth_id}

Serves the approval page. The page triggers passkey authentication and calls the approve endpoint. No auth required.

### GET /cli/auth/{auth_id}/poll

Poll for approval status. No auth required. Returns 404 if the auth request expired.

```json
// Response - pending
{ "status": "pending" }

// Response - approved
{
  "status": "approved",
  "session_token": "rgb_...",
  "expires_at": 1715385600
}

// Response - expired (404)
{ "status": "expired" }
```

### POST /cli/auth/{auth_id}/approve

Approve a CLI auth request. Requires session auth (from the passkey login on the approval page). Creates a 30-day CLI session.

```json
// Response (200)
{ "status": "approved" }
```

## SSH Auth

For CLI and automation. Register an SSH public key via the API, then sign requests with your private key.

### `rgb` CLI client

The bridge ships a CLI client that handles SSH signing automatically. Install via the Nix flake:

```bash
# Run directly
nix run github:gui-wf/railway-gitea-bridge

# Or install
nix profile install github:gui-wf/railway-gitea-bridge

# Or add to home-manager
inputs.railway-gitea-bridge.packages.${pkgs.system}.rgb
```

Usage:

```bash
# Browser-based login (no SSH key needed)
rgb login                # opens browser for passkey auth
rgb logout               # clear stored session

# SSH key management (requires login or existing SSH auth)
rgb keys list            # list registered SSH keys
rgb keys add             # register key from ssh-agent
rgb keys add ~/.ssh/id_ed25519.pub  # register specific key
rgb keys remove <id>     # remove a key

# Status
rgb status               # show bridge health

# Raw API requests (backwards compatible)
rgb GET /api/mappings
rgb POST /api/repos/myorg/myrepo/enable '{"railway_service_id":"...","railway_env_id":"..."}'
rgb DELETE /api/repos/myorg/myrepo
```

Auth priority: stored session (from `rgb login`) is used first, then SSH signature auth as fallback. Set `RGB_BRIDGE_URL=https://your-bridge.example.com` to skip Railway API lookup, or `RGB_SSH_KEY=/path/to/key` to override agent discovery.

Shell completions for fish, bash, and zsh are included in the package.

### Signing protocol

Sign the string `{METHOD}\n{PATH}\n{TIMESTAMP}\n{BODY}` with namespace `railway-gitea-bridge`:

```bash
TIMESTAMP=$(date +%s)
BODY='{"repo":"org/repo"}'
SIGNED="POST\n/api/mappings\n$TIMESTAMP\n$BODY"
SIG=$(echo -n "$SIGNED" | ssh-keygen -Y sign -f ~/.ssh/id_ed25519 -n railway-gitea-bridge)

curl -X POST https://bridge.example.com/api/mappings \
  -H "X-SSH-Signature: $SIG" \
  -H "X-SSH-Timestamp: $TIMESTAMP" \
  -H "Content-Type: application/json" \
  -d "$BODY"
```

Constraints: timestamp must be within 5 minutes of server time, body limited to 1MB.

### Manual CLI workflow

If not using `rgb`, a complete example of enabling a repo via SSH auth:

```bash
# Register your SSH key first (requires a passkey session)
curl -X POST https://bridge.example.com/api/keys \
  -H "Authorization: Bearer $SESSION_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"public_key": "'"$(cat ~/.ssh/id_ed25519.pub)"'", "label": "My key"}'

# Now use SSH auth for all subsequent requests
enable_repo() {
  TIMESTAMP=$(date +%s)
  BODY='{"railway_service_id":"svc-id","railway_environment_id":"env-id","deploy_branch":"main","root_directory":"packages/api"}'
  SIGNED="POST\n/api/repos/myorg/myrepo/enable\n$TIMESTAMP\n$BODY"
  SIG=$(printf "$SIGNED" | ssh-keygen -Y sign -f ~/.ssh/id_ed25519 -n railway-gitea-bridge 2>/dev/null)
  curl -s -X POST https://bridge.example.com/api/repos/myorg/myrepo/enable \
    -H "X-SSH-Signature: $SIG" \
    -H "X-SSH-Timestamp: $TIMESTAMP" \
    -H "Content-Type: application/json" \
    -d "$BODY"
}
```

### POST /api/keys

Register an SSH public key. Requires session auth.

```json
// Request
{
  "public_key": "ssh-ed25519 AAAA... user@host",
  "label": "My laptop key"
}

// Response (200)
{ "id": "uuid", "label": "My laptop key" }
```

### GET /api/keys

List registered SSH keys. Requires auth.

```json
// Response
{
  "keys": [
    { "id": "uuid", "label": "My laptop key", "created_at": 1712793600 }
  ]
}
```

### DELETE /api/keys/{id}

Remove an SSH key. Returns 204 on success, 404 if not found. Cannot delete the last credential (lockout protection).

## Credentials

### GET /api/credentials

List all registered credentials (passkeys and SSH keys). Requires auth.

```json
// Response
{
  "credentials": [
    { "id": "uuid", "type": "webauthn", "label": "Passkey", "created_at": 1712793600 },
    { "id": "uuid", "type": "ssh", "label": "My laptop key", "created_at": 1712793600 }
  ]
}
```

### PATCH /api/credentials/{id}

Rename a credential (passkey or SSH key). Empty/whitespace labels coerce to "Passkey"; the label is trimmed, control chars stripped, capped at 80 characters.

```json
// Request
{ "label": "Work YubiKey" }

// Response (200)
{ "id": "uuid", "label": "Work YubiKey" }
```

Returns 404 if no credential with that id exists.

### DELETE /api/credentials/{id}

Remove any credential. Returns 204 on success. Cannot delete the last credential (lockout protection).

## Mappings

### GET /api/mappings

List all registered repo-to-Railway mappings.

```json
// Response
{
  "mappings": [
    {
      "id": "uuid",
      "forge_type": "gitea",
      "repo_full_name": "org/repo",
      "railway_service_id": "...",
      "railway_environment_id": "...",
      "deploy_branch": "main",
      "root_directory": null,
      "created_at": 1712793600
    }
  ]
}
```

- `deploy_branch`: if set, only pushes to that branch trigger a deploy. If `null`, pushes to any branch trigger a deploy.
- `root_directory`: for monorepo deploys, the subdirectory to extract and deploy. If `null`, the entire repo is deployed.
- `forge_repo_id`: the forge's numeric repo ID (enables rename-resilient webhook matching).

### POST /api/mappings

Create a mapping manually (without auto-webhook).

```json
// Request
{
  "repo": "org/repo",
  "railway_service_id": "...",
  "railway_environment_id": "...",
  "deploy_branch": "main",
  "root_directory": "packages/api",
  "forge_type": "gitea"
}

// Response (200)
{
  "id": "uuid",
  "webhook_url": "/webhook/gitea/org/repo",
  "webhook_secret": "hex-encoded-secret"
}
```

Both `deploy_branch` and `root_directory` are optional. `forge_type` defaults to `"gitea"`. Multiple mappings can exist for the same repo (for monorepo deploys to different services, or multi-environment deploys to the same service with different branch filters). Sibling mappings share the same webhook secret.

### DELETE /api/mappings/{id}

Delete a mapping by ID. Returns JSON on success, 404 if not found. If other mappings exist for the same repo, the forge webhook is preserved.

```json
// Response (200)
{ "ok": true, "id": "uuid", "repo": "org/repo" }
```

## Repos

### GET /api/repos

List repos from the configured forge, along with Railway services and environments for matching. Requires `GITEA_TOKEN` to be set. Returns 503 if not configured.

```json
// Response (200)
{
  "repos": [
    { "id": 42, "full_name": "org/repo", "description": "...", "default_branch": "main", "html_url": "...", "topics": ["railway"] }
  ],
  "railway_services": [
    { "id": "uuid", "name": "project-name/service-name", "project_id": "uuid" }
  ],
  "railway_environments": [
    { "id": "uuid", "name": "project-name/production", "project_id": "uuid" }
  ]
}
```

### POST /api/repos/{owner}/{repo}/enable

Enable auto-deploy for a repo. Creates a mapping and optionally auto-creates a webhook on the forge.

```json
// Request
{
  "forge_repo_id": 42,
  "railway_service_id": "...",
  "railway_environment_id": "...",
  "deploy_branch": "main",
  "root_directory": "packages/api"
}

// Response (200)
{
  "id": "uuid",
  "repo": "org/repo",
  "webhook_secret": "hex-encoded-secret",
  "webhook_auto_created": true,
  "webhook_id": 42
}
```

`deploy_branch` and `root_directory` are optional. For monorepo setups, enable the same repo multiple times with different `railway_service_id` and `root_directory` values. For multi-environment deploys, use the same service with different environments and branch filters. The webhook secret is shared across all mappings for the same repo.

### DELETE /api/repos/{owner}/{repo}

Disable auto-deploy. Removes all mappings for this repo and deletes the webhook from the forge if one was auto-created. To remove a single mapping (e.g. one root_directory), use `DELETE /api/mappings/{id}` instead.

## Status

### GET /api/status

Connection health and configuration status.

```json
// Response
{
  "forge_url": "https://git.example.com",
  "forge_token_configured": true,
  "railway_token_configured": true,
  "railway_token_type": "account",
  "railway_can_self_update": true,
  "mappings_count": 3,
  "data_version": 7
}
```

- `railway_token_type`: `"account"` (workspace or account token), `"project"`, or `"unknown"` (detection failed at startup)
- `railway_can_self_update`: `true` when `RAILWAY_SERVICE_ID`, `RAILWAY_PROJECT_ID`, and `RAILWAY_ENVIRONMENT_ID` are all set (auto-injected by Railway on deployed services)
- `data_version`: monotonic counter incremented on every mapping mutation (create, delete, enable, disable, orphan cleanup). Clients can poll this to detect changes without fetching all mappings.

## Token upgrade

### POST /api/railway-token

Upgrade the bridge's Railway token. Validates the new token, then updates the `RAILWAY_TOKEN` env var on the bridge's own Railway service via the `variableUpsert` GraphQL mutation, triggering a redeploy.

Requires the bridge to be deployed on Railway (needs `RAILWAY_SERVICE_ID`, `RAILWAY_PROJECT_ID`, `RAILWAY_ENVIRONMENT_ID`).

```json
// Request
{ "token": "new-workspace-or-account-token" }

// Response (200)
{ "ok": true, "message": "Token updated. The bridge will restart momentarily with the new account token." }
```

Errors:
- 400: token is project-scoped, or validation failed
- 400: not deployed on Railway (missing Railway env vars)
- 500: `variableUpsert` mutation failed

## Reset

### POST /api/reset

Reset to setup mode. Deletes all credentials (passkeys + SSH keys) and sessions. **Localhost-only** - returns 403 from non-loopback addresses, even with a valid session. Intended for recovery via `railway ssh`.

```json
// Response (200)
{
  "status": "reset",
  "credentials_deleted": 2,
  "url": "https://mybridge.up.railway.app",
  "message": "Bridge is back in setup mode. Register a new passkey at: https://mybridge.up.railway.app"
}
```

### POST /api/grant-browser-session

Mint a one-time URL that logs the visitor into the dashboard. Authorized via the standard auth middleware (SSH signature, session, or localhost bypass), so any client that can call protected APIs can hand a browser session to itself. The URL is single-use and expires in 5 minutes; redeeming it creates a 24-hour session.

This is the primary passkey-loss recovery path - see [troubleshooting](troubleshooting.md#im-locked-out-lost-all-passkeys).

```json
// Response (200)
{
  "url": "https://mybridge.up.railway.app/grant/rgb_grant_abc123...",
  "expires_in": 300
}
```

The companion public route `GET /grant/{token}` consumes the token, mints a session, and returns an HTML page that stashes the session in `localStorage` before redirecting to `/`.

## Webhooks

### POST /webhook/{forge_type}/{owner}/{repo}

Receives push webhooks from forges. No auth required - verified via HMAC signature in `X-Gitea-Signature`, `X-Forgejo-Signature`, `X-Gogs-Signature`, or `X-Hub-Signature-256` header.

Returns:
- 200: deploy triggered
- 401: invalid signature
- 404: no mapping for this repo
- 500: internal error (download or upload failed)
