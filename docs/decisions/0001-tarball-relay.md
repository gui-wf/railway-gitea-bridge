# 0001: Tarball Relay for Source Upload

**Status**: accepted

## Context

Railway has no public API for uploading source code. The `serviceInstanceDeploy` GraphQL mutation only restarts containers with the existing image. The `railway up` CLI command is the only way to get new source to Railway without GitHub/GitLab.

We need a mechanism to take source from Gitea and get it to Railway for building.

## Options considered

1. **Modify project Dockerfiles to download from Gitea at build time** - each project's Dockerfile replaces `COPY` with `curl` from Gitea's archive API. Worker sets `COMMIT_SHA` build arg before triggering redeploy.
   - Pro: simple per-project
   - Con: every project needs Dockerfile changes, build args, Gitea tokens as build secrets

2. **Forgejo runner on a server running `railway up`** - a CI runner on light-bulb that executes `railway up` after each push.
   - Pro: uses official CLI
   - Con: requires maintaining a runner, server dependency

3. **Tarball relay via HTTP** - bridge service downloads tarball from Gitea, uploads to Railway's internal upload endpoint (the same one `railway up` uses).
   - Pro: single service handles all repos, projects keep normal Dockerfiles
   - Con: relies on undocumented Railway endpoint

## Decision

Option 3: tarball relay. The bridge downloads from Gitea's archive API (`GET /api/v1/repos/{owner}/{repo}/archive/{sha}.tar.gz`) and uploads to Railway's backboard endpoint (`POST backboard.railway.com/project/{id}/environment/{id}/up?serviceId={id}`).

The upload endpoint was reverse-engineered from the Railway CLI source. Auth is via `project-access-token` header with a Railway project token.

## Consequences

- Projects keep their normal Dockerfiles with `COPY` - source comes from Railway's build context as usual
- Single bridge service handles all repos - no per-project configuration needed
- If Railway changes the upload endpoint, we need to update the bridge. Fallback: bundle the railway CLI binary and shell out to `railway up`.
