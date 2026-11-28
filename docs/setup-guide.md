# Setup Guide

How to configure the bridge after it's been deployed. For deployment instructions, see [deployment.md](deployment.md).

## Prerequisites

- A deployed bridge instance (see [deployment.md](deployment.md))
- A Railway workspace or account token (created during deployment)
- Optionally, a forge API token for repo listing and auto-webhook creation

### About the forge token

The forge API token enables two features:
- **Repo listing** - the dashboard shows your repos so you can enable them with one click
- **Auto-webhook creation** - the bridge creates the webhook on your forge when you enable a repo

Without it the bridge still works, but you'll need to add repos manually and create webhooks yourself (see [Without a forge token](#without-a-forge-token) below).

To create one: go to your Gitea/Forgejo/Codeberg instance Settings > Applications > Manage Access Tokens. Scopes needed: `read:repository` and `write:repository`.

## Step 1: Register your passkey

1. Visit the bridge URL in your browser (Railway gives you a `*.up.railway.app` domain)
2. You'll see "First time? Register a passkey to secure your bridge."
3. Click "Set up Passkey" and follow your browser's passkey prompt
4. After registration, click "Sign in with Passkey" to log in

No tokens to paste, no passwords to remember. Your passkey is your login credential.

**Recommended**: register a second passkey (e.g. a hardware security key or a different device) as a backup. You can do this from the Security section in the dashboard after logging in.

## Step 2: Configure repos

### Enabling a repo

1. The dashboard shows repos from your forge (if `GITEA_TOKEN` is configured)
2. Click "Enable" on a repo
3. Select the Railway service from the dropdown (the bridge lists all services visible to your token)
4. The environment dropdown auto-filters to match the selected service's project
5. Optionally set a root directory (for monorepo deploys) and deploy branch
6. The bridge auto-creates a webhook on your forge

### Monorepo setup

One repo can deploy different subdirectories to different Railway services. Enable the same repo multiple times, each with a different service and root directory:

- `myorg/monorepo` -> service `api`, root directory `packages/api`
- `myorg/monorepo` -> service `web`, root directory `packages/web`

When a push arrives, the bridge downloads the archive once and deploys each subdirectory to its target service. All mappings for the same repo share a single forge webhook.

### Multi-environment setup

One repo can deploy to multiple environments of the same service, filtered by branch:

- `myorg/app` -> service `api`, environment `production`, deploy branch `main`
- `myorg/app` -> service `api`, environment `staging`, deploy branch `develop`

Push to `main` deploys to production; push to `develop` deploys to staging.

### Without a forge token

If `GITEA_TOKEN` is not set, the dashboard can't list your repos. You can still use the bridge:

1. Click "Add repo" in the dashboard (or use `POST /api/mappings`)
2. Enter the repo full name (e.g. `myorg/myrepo`), Railway service ID, and environment ID
3. The response includes a `webhook_secret`
4. Go to your repo on the forge: Settings > Webhooks > Add Webhook
5. Configure:
   - **URL**: `https://your-bridge-url/webhook/gitea/myorg/myrepo`
   - **Content Type**: `application/json`
   - **Secret**: paste the `webhook_secret`
   - **Events**: select "Push" only
   - **Active**: checked
6. Save

## Step 3: Test

Push a change to an enabled repo. The bridge receives the webhook, downloads the source, and uploads it to Railway. Check the Railway dashboard for a new deployment.

If nothing happens, see [troubleshooting.md](troubleshooting.md) for a diagnostic checklist.

## Adding more credentials

From the dashboard Security section, you can:

- **Register additional passkeys** (e.g. a backup security key or another device). New passkeys auto-name themselves from the authenticator (e.g. "iCloud Keychain", "YubiKey 5 NFC", "Bitwarden") - falling back to "Chrome on macOS" style names if the authenticator stripped its identifier for privacy.
- **Rename a credential**: click its name in the dashboard, type a new one, hit Enter. Esc cancels.
- **Spot what you just added**: credentials registered during the current page visit get a purple border and "new" pill - no need to scan timestamps.
- **Add SSH keys** for CLI/automation access. The `rgb` CLI client handles SSH signing automatically - see [api-reference.md](api-reference.md#rgb-cli-client) for installation.

### Firefox + hardware security keys

When you register a roaming hardware key (YubiKey, SoloKey, etc) in Firefox, the browser shows a prompt: "this site is requesting extended information about your security key, which may affect your privacy". Click **Allow** to get the auto-detected model name ("YubiKey 5 Series (USB+NFC)"). Click **Block** and registration still succeeds, but the label falls back to "Firefox on Linux" - rename it after the fact.

Chrome and Safari don't show this prompt; platform passkeys (Touch ID, iCloud Keychain, password managers) don't trigger it either.

## Domain change warning

WebAuthn passkeys are bound to the domain they were registered on. If you switch from `mybridge.up.railway.app` to a custom domain like `bridge.example.com`, all passkeys registered on the old domain will stop working.

**Before changing domains**: decide on your final domain before registering passkeys if possible. If you must change domains after setup, see [troubleshooting.md](troubleshooting.md) for the recovery process.

## Recovery

If you lose access to your passkey, the primary recovery path is `rgb open` - mint a one-time browser-login URL signed with an SSH key you registered earlier, no need to wipe existing credentials:

```bash
rgb open
```

This signs the request with your SSH key and opens the dashboard already authenticated. From there, register a fresh passkey.

If you also lost your SSH key, `railway ssh` lets you add one from inside the container (the bridge skips auth on localhost). If everything's gone, `POST /api/reset` is the absolute last resort.

For the full recovery tier breakdown, see [troubleshooting.md](troubleshooting.md#im-locked-out-lost-all-passkeys).
