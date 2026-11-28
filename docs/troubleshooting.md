# Troubleshooting

Organized by symptom. Find what you're experiencing and follow the fix.

## I can't sign in

### "Authentication failed" after clicking passkey

**Likely cause: domain changed.** WebAuthn passkeys are bound to the domain they were registered on. If you moved from `mybridge.up.railway.app` to `bridge.example.com` (or vice versa), all passkeys registered on the old domain stop working.

**Fix:**
1. Run `railway ssh` to get a shell inside the bridge container
2. Reset to setup mode: `curl -X POST http://localhost:8080/api/reset`
3. Visit the bridge on the new domain - you'll see the setup screen
4. Register a new passkey

**Prevention:** decide on your final domain before registering passkeys. If you must change domains, register a new passkey on the new domain first (via `railway ssh` + localhost).

### "NotAllowedError" or "The request is not allowed" after touching hardware key

**Likely cause: credProtect mismatch.** If the credential was registered with `credProtect: userVerificationRequired` (the webauthn-rs default for security keys), the FIDO2 key will refuse to release it unless a PIN is entered. Browsers surface this as `NotAllowedError` after the key touch, which is misleading.

The bridge disables credProtect via `danger_set_user_presence_only_security_keys`, so this shouldn't happen with credentials registered on the current version. If you see this error, the credential was likely registered on an older version.

**Fix:** reset and re-register:
```bash
railway ssh
curl -X POST http://localhost:8080/api/reset
```
Refresh the browser and register a new passkey.

**Other cause: browser extension interference.** Password managers like Bitwarden and 1Password can intercept WebAuthn ceremonies. The bridge retries once automatically on `NotAllowedError`. If it persists, disable the extension's passkey feature for this site and try again.

### Passkey prompt never appears

Your browser may not support WebAuthn, or the bridge may not be served over HTTPS. WebAuthn requires a secure context (HTTPS or localhost). Railway provides HTTPS by default on `*.up.railway.app` domains.

### Session expired

Sessions last 24 hours. Just sign in again with your passkey.

### New hardware key registered as "Firefox on Linux" (or similar)

You probably clicked **Block** on Firefox's "extended information about your security key" prompt during registration. The key is registered fine, but Firefox stripped the AAGUID before sending it to the bridge, so the auto-name fell back to the User-Agent string.

Fix: click the name on the dashboard, type the real model, hit Enter. (Alternatively, remove and re-register, this time clicking Allow.) Chrome and Safari don't show this prompt and don't suffer the issue. Platform passkeys (Touch ID, password managers) don't either.

## I'm locked out (lost all passkeys)

Recovery has three tiers - try them in order. Each tier preserves more state than the next.

### Tier 1: SSH key registered -> `rgb open`

If you still have an SSH key registered with the bridge, open the dashboard signed in from the CLI:

```bash
rgb open
```

This signs the request with your SSH key, the server returns a short-lived URL, your browser opens it, and you're logged in for 24 hours. From there, register a new passkey via the dashboard.

The link is single-use and expires in 5 minutes. No existing credentials are touched.

### Tier 2: SSH key lost too -> add a new one via `railway ssh`

The bridge skips auth for connections from localhost, so you can add an SSH key from inside the container, then fall back to Tier 1.

```bash
railway ssh
# inside container:
curl -X POST http://localhost:8080/api/keys \
  -H "Content-Type: application/json" \
  -d '{"label":"recovery","public_key":"ssh-ed25519 AAAA... user@host"}'
```

Then exit the container and run `rgb open`.

### Tier 3: Last resort -> reset everything

Destroys all credentials and sessions. Use only if Tiers 1 and 2 are impossible.

```bash
railway ssh
curl -X POST http://localhost:8080/api/reset
```

Then open the bridge in your browser - it's now in setup mode and lets you register a new passkey without auth.

### Can't use `railway ssh`

If you don't have the Railway CLI or access to the Railway project, you need someone with Railway project access to run `railway ssh` for you. This is the ultimate recovery path.

## Push doesn't trigger a deploy

Work through this checklist in order:

### 1. Is the webhook configured on your forge?

Go to your repo settings on Gitea/Forgejo/Codeberg and check Webhooks. You should see one pointing to `https://your-bridge-url/webhook/gitea/owner/repo`.

If there's no webhook:
- The bridge only auto-creates webhooks when `GITEA_TOKEN` is set and has `write:repository` scope
- See [Manual webhook setup](#manual-webhook-setup) below

### 2. Is the webhook firing?

Check the webhook delivery log in your forge repo settings. Each delivery shows the status code returned.

- **No deliveries**: the push event might not be configured. Edit the webhook, ensure "Push" is checked under Events.
- **Connection error**: the forge can't reach your bridge URL. Check that the bridge is running and the URL is correct.
- **401 response**: webhook signature mismatch. The secret in the forge webhook doesn't match what the bridge expects. Disable and re-enable the repo to get a fresh secret.
- **404 response**: no mapping found for this repo. Check the dashboard to see if the repo is enabled.

### 3. Is the branch filtered?

If you set a `deploy_branch` when enabling the repo, only pushes to that branch trigger deploys. Pushes to other branches are silently ignored (by design).

If `deploy_branch` is empty/null, pushes to ANY branch trigger a deploy. This can be surprising.

### 4. Check bridge logs

Run `railway logs` to see what the bridge reports. Look for:
- `Deploying owner/repo@sha (branch: main)` - webhook received, deploy starting
- `Ignoring push to feature-x for owner/repo (deploy branch: main)` - branch filter skipped it
- `Downloading archive: owner/repo@sha` - fetching source from forge
- `Repacked to 66.3 KB for Railway` - tarball flattened (stripped top-level directory)
- `Uploading 66.3 KB to Railway (service: uuid)` - uploading to Railway
- `Deploy triggered: deployment_id=Some("uuid")` - success

## Deploy triggered but build fails

### Archive download fails

**Symptom:** bridge logs show an error downloading the archive from the forge.

**Causes:**
- `GITEA_TOKEN` expired or revoked - create a new one and update the env var
- Token lacks required scopes - re-create with `read:repository` + `write:repository`
- Private repo and no token - public repos on Codeberg don't need a token, but private repos do
- Forge is down or rate-limiting - check forge status, try again later

### Railway upload fails

**Symptom:** bridge logs show an error uploading to Railway.

**Causes:**
- `RAILWAY_TOKEN` expired - create a new workspace or account token and update the env var
- Token is project-scoped - project tokens are limited to one Railway project. Use a workspace token for multi-project deploy.
- Railway API outage - check [Railway status](https://status.railway.com/)

### Build fails on Railway

If the upload succeeds but the build fails, that's a Railway build issue, not a bridge issue. Check the Railway dashboard for build logs. Common causes: missing Dockerfile, missing dependencies, build command errors.

## Data disappeared after redeploy

**Cause:** volume not mounted. The bridge stores everything (passkeys, mappings, sessions) in SQLite at `/data/bridge.db`. Without a Railway volume mounted at `/data`, this file lives in the ephemeral container filesystem and gets wiped on every deploy.

**Fix:**
1. Add a volume to your bridge service on Railway, mounted at `/data`
2. Re-register your passkey and re-enable your repos

**Prevention:** always mount a volume at `/data` when deploying. This is the single most important deployment requirement.

## Monorepo: only some services deploy

If you have multiple mappings for the same repo (monorepo setup) and only some services get deployed:

1. **Check root_directory paths** - they should not have leading or trailing slashes. Use `packages/api`, not `/packages/api/`.
2. **Check deploy_branch per mapping** - each mapping has its own branch filter. If one mapping is set to `main` and another to `develop`, only matching branches trigger that mapping.
3. **Check bridge logs** - `railway logs` shows which mappings were skipped (branch mismatch) and which failed (deploy error).

## Mapping disappeared on its own

**Cause:** the bridge auto-cleans orphaned mappings. On startup (every wake from auto-sleep) and after each login, it checks whether mapped Railway services still exist. If a service has been deleted on Railway and Railway's status page confirms the API is healthy, the mapping is automatically removed.

Check `railway logs` for messages like `Removing orphaned mapping: org/repo -> service svc-xxx (service no longer exists)`.

This is intentional - orphaned mappings would cause deploy failures on every push. If you deleted a service and want to re-map the repo to a new service, just enable it again from the dashboard.

## Second mapping fails with UNIQUE constraint

If you get a UNIQUE constraint error when creating a second mapping for the same repo, the database migration has not run. Restart the bridge (redeploy on Railway) to trigger the migration to `UNIQUE(repo_full_name, railway_service_id, railway_environment_id)`.

## Available repos list is empty

**Cause:** `GITEA_TOKEN` is not set, or the token doesn't have repo list permissions.

Without `GITEA_TOKEN`, the bridge can't call the forge API to list repos. You can still use the bridge - you just have to add repos manually via the "Add repo" button or the `POST /api/mappings` API endpoint.

To fix: create a Gitea API token with `read:repository` + `write:repository` scopes and set it as the `GITEA_TOKEN` env var.

## Manual webhook setup

When the bridge can't auto-create webhooks (no `GITEA_TOKEN`, insufficient scopes, or the forge API is incompatible), create the webhook manually:

1. Enable the repo in the bridge dashboard or via API (`POST /api/repos/{owner}/{repo}/enable`)
2. Note the `webhook_secret` from the response
3. Go to your repo settings on the forge, then Webhooks > Add Webhook
4. Configure:
   - **URL**: `https://your-bridge-url/webhook/gitea/owner/repo`
   - **Content Type**: `application/json`
   - **Secret**: paste the `webhook_secret` from step 2
   - **Events**: select "Push" only
   - **Active**: checked
5. Save and test - click "Test Delivery" if available

## Environment variable changes

### Changing GITEA_TOKEN

Update the env var on Railway and redeploy. No other changes needed. Existing webhooks and mappings are unaffected.

### Changing RAILWAY_TOKEN

Update the env var on Railway and redeploy. Use a workspace token for multi-project deploy. Existing mappings are unaffected (they store service IDs, not tokens). The bridge also supports upgrading from a project-scoped token to a workspace token via the getting started guide in the dashboard.

### Changing GITEA_URL

Update the env var and redeploy. But note: existing webhooks on the old forge still point to the bridge. You'll need to disable and re-enable repos to create webhooks on the new forge. Old mappings for repos on the previous forge should be removed.

### Changing domain (custom domain)

This is the most disruptive change. WebAuthn passkeys are bound to the domain. If you change from `mybridge.up.railway.app` to `bridge.example.com`:

1. **Before switching**: if possible, register a new passkey while on the new domain (this requires the domain to already be pointing to the bridge)
2. **After switching**: if locked out, use `railway ssh` + localhost to recover (see "I'm locked out" above)
3. Update any webhook URLs on your forge repos (they reference the old domain)

## Multiple Railway projects

The bridge is designed for multi-project deploy. Use a **workspace token** (recommended) or account token so the bridge can access services across all projects in your workspace.

If you're currently using a project-scoped token, the getting started guide in the dashboard will flag this and offer to upgrade the token in place.

Project-scoped tokens limit the bridge to a single Railway project, which defeats its purpose.
