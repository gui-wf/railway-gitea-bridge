# Deployment & Operations

How to deploy, configure, and maintain the bridge on Railway.

## Prerequisites

- Railway CLI (`railway`) - available in the Nix devShell
- A Railway account
- A Gitea/Forgejo/Codeberg account

## Initial deployment

### 1. Create the Railway project

```bash
git clone https://github.com/gui-wf/railway-gitea-bridge
cd railway-gitea-bridge
railway init --name railway-gitea-bridge
```

This creates a new project on Railway and links it to this directory.

### 2. Deploy

```bash
railway up --detach
```

This uploads the source and triggers a build using the Dockerfile. The `--detach` flag returns immediately instead of streaming logs. The output includes a link to the build logs.

### 3. Link the service

After the first deploy, a service is created automatically. Link it so subsequent commands target it:

```bash
railway service link <service-id>
```

The service ID is in the build logs URL from the previous step.

### 4. Add a volume

```bash
railway volume add --mount-path /data
```

This is critical. Without a volume at `/data`, all data (passkeys, repo mappings, sessions) is stored in the ephemeral container filesystem and lost on every deploy.

### 5. Create tokens

**Railway API token:**

1. Go to [railway.com/account/tokens](https://railway.com/account/tokens)
2. Create a workspace token (recommended) or account token for multi-project deploy

**Gitea API token:**

1. Go to your Gitea instance: Settings > Applications > Manage Access Tokens
2. Create a token with scopes:
   - `repository`: Read and Write (read for listing repos and downloading archives, write for auto-creating webhooks)

### 6. Keep the tokens somewhere safe

Store `RAILWAY_TOKEN` and `GITEA_TOKEN` in your password manager or secrets tool. The variable names must be exactly `RAILWAY_TOKEN` and `GITEA_TOKEN`; never commit their values.

### 7. Set environment variables

```bash
# Non-secret
railway variables set GITEA_URL=https://git.example.com

# Secrets (read the values from your own secret store)
railway variables set "RAILWAY_TOKEN=<your-railway-token>"
railway variables set "GITEA_TOKEN=<your-forge-api-token>"
```

Setting env vars triggers a redeploy automatically.

### 8. Attach a public domain

```bash
railway domain
```

This creates a `*.up.railway.app` domain and sets the `RAILWAY_PUBLIC_DOMAIN` env var. The bridge uses this for WebAuthn `rp_id` configuration - without it, passkey registration fails with `'rp.id' cannot be used with the current origin`.

**Important:** do not attempt passkey registration until the domain is attached and the service has restarted with `RAILWAY_PUBLIC_DOMAIN` set. You can verify by checking `railway logs` for `WebAuthn configured: rp_id=<your-domain>`.

### 9. Point the CLI at your bridge

The `rgb` CLI needs to know where your bridge lives:

```bash
export RGB_BRIDGE_URL=https://<your-domain>.up.railway.app
```

Alternatively set `RGB_PROJECT_ID`, `RGB_SERVICE_ID` and `RGB_ENV_ID` to your bridge deployment so the URL is looked up through the Railway API.

## Git remote

Add your forge as a remote and push to it as usual. For example, with Gitea, Forgejo or Codeberg over SSH:

```bash
git remote add origin ssh://git@git.example.com/<owner>/railway-gitea-bridge.git
```

The bridge only needs the forge to send push webhooks to it and to serve repository archives; see [setup-guide.md](setup-guide.md).

## Updating

Two options:

**Manual deploy:**
```bash
railway up --detach
```

**Self-deploy (after initial setup):** once the bridge is configured with its own repo as a mapping, pushing to Gitea triggers the bridge to redeploy itself.

## Optional: weekly AAGUID refresh workflow

`.forgejo/workflows/refresh-aaguids.yml` runs `scripts/refresh-aaguid-names.sh` every Monday and commits the regenerated `src/aaguid_names.rs` if upstream changed. It needs push access to the repo.

To enable it:

1. Generate a Forgejo access token with `write:repository` scope (Settings → Applications → Generate New Token).
2. Add it to the repo as a secret named `REFRESH_TOKEN` (Settings → Actions → Secrets → New Secret).
3. The workflow runs automatically on the cron schedule. Trigger it manually via the Actions tab to test.

Without the token, the workflow runs but the push step fails - harmless, just no auto-update of the static AAGUID map.

## Monitoring

```bash
# Check service status
railway service status

# Stream logs
railway logs

# Get a shell inside the container
railway ssh
```

The bridge auto-cleans orphaned mappings on startup and after each login. If a Railway service has been deleted, the bridge detects this and removes the mapping (check logs for "Removing orphaned mapping"). Cleanup only runs when Railway's status page reports healthy, so mappings are never deleted due to a Railway outage.

## Domain setup

Railway assigns a `*.up.railway.app` domain by default. To use a custom domain, configure it in the Railway dashboard under the service's Settings > Networking.

**Important:** WebAuthn passkeys are bound to the domain. Changing domains invalidates all registered passkeys. If you must change:

1. Before switching: if possible, access via `railway ssh` and delete old credentials via localhost
2. After switching: visit the new domain - with zero credentials, setup mode activates for passkey registration
3. Update webhook URLs on your forge repos (they reference the old domain)

See [troubleshooting.md](troubleshooting.md) for detailed recovery steps.

## Environment variables reference

| Variable | Required | Description |
|----------|----------|-------------|
| `RAILWAY_TOKEN` | Yes | Railway workspace or account token (for multi-project deploy; seal after setting) |
| `GITEA_URL` | No | Forge base URL (default: `https://codeberg.org`) |
| `GITEA_TOKEN` | No | Forge API token (enables repo listing and auto-webhook) |
| `DATA_DIR` | No | SQLite database directory (default: `/data`) |
| `PORT` | No | Server port (default: `8080`) |
