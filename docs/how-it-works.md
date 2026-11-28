# How It Works

## The problem

Railway has native integrations for GitHub and GitLab - push to your repo, Railway builds and deploys. But if your code lives on Gitea, Forgejo, or Codeberg, there's no equivalent. The only way to get new source to Railway is `railway up`, which uploads a tarball manually.

## What the bridge does

The bridge sits between your forge and Railway, relaying source code automatically:

```
You push to Gitea/Forgejo/Codeberg
    |
    v
Forge sends a webhook to the bridge
    |
    v
Bridge verifies the webhook signature (per-repo HMAC secret)
    |
    v
Bridge checks the branch (if filtered)
    |
    v
Bridge downloads the source archive from the forge
    |
    v
Bridge flattens the tarball (strips top-level directory added by the forge)
    |
    v
Bridge uploads the tarball to Railway's build system
    |
    v
Railway builds and deploys your service
```

The bridge never stores your source code. It downloads the archive, repacks it (forge archives wrap files in a `repo-name/` directory that Railway doesn't expect), uploads it, and discards it.

## What the bridge stores

Everything lives in a SQLite database on a Railway volume (`/data/bridge.db`):

- **Mappings** - which forge repo deploys to which Railway service. Each mapping has a webhook secret, optional branch filter, and optional root_directory for monorepo deploys. Multiple mappings can exist for the same repo (targeting different services, environments, or subdirectories). Mappings are auto-cleaned if the target Railway service is deleted (see [Orphan cleanup](#orphan-cleanup) below).
- **Credentials** - your passkeys (FIDO2/WebAuthn) and SSH public keys. Used for authentication only.
- **Sessions** - temporary login sessions (24-hour TTL for browser, 30-day TTL for CLI). Created when you sign in with a passkey or via `rgb login`.
- **WebAuthn state** - temporary challenge data during passkey registration/authentication (5-minute TTL, single-use).

The bridge does NOT store: source code, build artifacts, forge tokens (those are env vars), or Railway tokens (also env vars).

## Authentication

Three methods, each for a different context:

### Passkeys (FIDO2/WebAuthn) - primary

Used for the web dashboard. On first visit (zero credentials), you register a passkey without needing any other auth. On return visits, tap your passkey to sign in. You can register multiple passkeys (e.g. a backup security key).

Passkeys are bound to the domain. If the bridge URL changes, existing passkeys stop working. See [troubleshooting](troubleshooting.md) for recovery.

### SSH signatures - automation

Used for CLI and scripting. Register your SSH public key via the dashboard, then sign API requests with your private key. The bridge verifies the signature against your stored public key.

The signed message includes the HTTP method, path, timestamp, and body - so a captured signature can't be replayed on a different endpoint or after 5 minutes. The bridge ships a `rgb` CLI client that handles signing automatically - see [api-reference.md](api-reference.md#rgb-cli-client).

### Localhost bypass - recovery

Requests from 127.0.0.1 skip auth entirely. This covers `railway ssh` access - once you're inside the container, you've already authenticated with Railway. This is the recovery path when all other credentials are lost.

## Branch filtering

Each repo mapping has an optional `deploy_branch` setting:

- **Set to a branch name** (e.g. "main"): only pushes to that branch trigger a deploy. Pushes to other branches are silently ignored.
- **Left empty**: pushes to ANY branch trigger a deploy.

## Monorepo deploys

For monorepos, multiple mappings can target the same repo with different `root_directory` values. When a push webhook arrives:

1. The bridge finds all mappings for that repo
2. Downloads the source archive once
3. For each mapping, repacks the archive to include only files under the mapping's `root_directory` (stripping the prefix so Railway sees files at root)
4. Uploads each repacked archive to its target Railway service

All mappings for the same repo share a single forge webhook and HMAC secret.

## Webhook secrets

Each repo mapping gets its own randomly generated HMAC-SHA256 secret. The bridge verifies every incoming webhook against this secret. A leaked secret for one repo does not compromise others.

The bridge checks these signature headers (in order): `X-Gitea-Signature`, `X-Forgejo-Signature`, `X-Gogs-Signature`, `X-Hub-Signature-256`.

## Supported forges

The bridge works with any Gitea-compatible forge:

- **Gitea** - fully supported (webhook API, archive API)
- **Forgejo** - fully supported (Gitea-compatible API)
- **Codeberg** - fully supported (runs Forgejo). Public repos don't need a token for archive downloads, but the bridge uses the token anyway for consistency.
- **Gogs** - webhook receiving works (compatible signature format). Auto-webhook creation and repo listing may differ.

## Orphan cleanup

If you delete a Railway service that has a mapping in the bridge, the mapping becomes orphaned - pushes to that repo would fail because there's no service to deploy to. The bridge detects and removes these automatically.

On startup (which includes every wake from Railway auto-sleep) and after each passkey login, the bridge checks all mapped services against Railway's API. If the service no longer exists, the mapping is deleted. This only happens when Railway's status page confirms the API is healthy - if Railway is degraded or unreachable, cleanup is skipped to avoid deleting mappings due to a temporary outage.

The dashboard auto-refreshes when you switch back to its tab if mappings changed while you were away (from orphan cleanup or changes in another tab).

## Railway upload

The bridge uploads source tarballs to Railway the same way `railway up` does internally - via `POST backboard.railway.com/project/{id}/environment/{id}/up?serviceId={id}`. This triggers a real build (not just a container restart). Railway downloads the tarball, runs your Dockerfile or buildpack, and deploys the result.

The `RAILWAY_TOKEN` env var should be a workspace token (or account token) for multi-project deploy. Project-scoped tokens work but limit the bridge to a single project.
