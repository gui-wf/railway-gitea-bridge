<p align="center">
  <img src="web/favicon.svg" width="256" height="256" alt="Railway Gitea Bridge logo">
</p>

# Railway Gitea Bridge

Auto-deploy from Gitea, Forgejo, or Codeberg to Railway. Push to your repo, Railway builds and deploys - just like GitHub/GitLab integration, but for any Gitea-compatible forge.

<!-- TODO: uncomment once Railway template is created
[![Deploy on Railway](https://railway.com/button.svg)](https://railway.com/new/template/XXXXXX)
-->

## How it works

The bridge runs as a Railway service. When you push to your forge, it:

1. Receives the webhook from your forge
2. Downloads the source archive
3. Uploads it to Railway's build system
4. Railway builds and deploys your service

No GitHub mirror needed. No CI runner to maintain. Push and deploy.

## Supported forges

- **Gitea** - fully supported
- **Forgejo** - fully supported (Gitea-compatible API)
- **Codeberg** - fully supported (runs Forgejo)
- **Gogs** - webhook receiving works; auto-webhook creation may differ

## What you need

- A Gitea, Forgejo, or Codeberg instance with your repos
- A Railway account with a project to deploy to
- A Railway workspace or account token (required)
- A forge API token (optional - enables repo listing and auto-webhook creation)

## Setup

1. Deploy this service to Railway
2. **Mount a volume at `/data`** - without this, all data is lost on every deploy
3. Set environment variables:

| Variable | Required | Description |
|----------|----------|-------------|
| `RAILWAY_TOKEN` | Yes | Railway workspace or account token (for multi-project deploy) |
| `GITEA_URL` | No | Your forge URL (default: `https://codeberg.org`) |
| `GITEA_TOKEN` | No | Forge API token (`read:repository` + `write:repository` scopes) |

4. Visit the bridge URL - register a passkey on first visit
5. Select repos to enable - pick a Railway service from the dropdown, optionally set a root directory for monorepo deploys. The bridge auto-creates webhooks on your forge
6. Push to a repo and watch Railway build

## Documentation

- [Deployment](docs/deployment.md) - deploy and maintain the bridge on Railway
- [Setup guide](docs/setup-guide.md) - configure repos, passkeys, and webhooks
- [How it works](docs/how-it-works.md) - architecture, auth model, webhook flow
- [API reference](docs/api-reference.md) - all endpoints, SSH signing protocol
- [Troubleshooting](docs/troubleshooting.md) - symptom-based diagnostic guide

## Auth

The admin interface supports three auth methods:

- **FIDO2/WebAuthn** - register a passkey on first visit, sign in with it on return. Primary auth method.
- **SSH signatures** - sign API requests with your SSH key for CLI/automation use
- **Localhost bypass** - access via `railway ssh` without any auth (recovery path if passkey is lost)

No passwords, no tokens to paste. The Railway token (`RAILWAY_TOKEN` env var) is only used for Railway API operations, never for login.

## API

The bridge exposes a REST API for automation. See [docs/api-reference.md](docs/api-reference.md).

## CLI

The `rgb` CLI client handles SSH request signing automatically. Install via the Nix flake:

```bash
nix run github:gui-wf/railway-gitea-bridge -- GET /api/status
```

See [docs/api-reference.md](docs/api-reference.md#rgb-cli-client) for installation options and usage.

## License

MIT
