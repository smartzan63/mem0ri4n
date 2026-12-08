# Security policy

Only the latest public release receives security fixes.

## Reporting a vulnerability

Use **Security → Report a vulnerability** on the repository to send a
private report to the maintainers. Keep vulnerability details in the
private advisory while the report is being investigated.
[Open a private report](https://github.com/smartzan63/mem0ri4n/security/advisories/new)

Include the release or commit, affected component, configuration needed to
observe the issue, expected access boundary, actual behavior and impact.
Use a disposable key and synthetic records. Redact tokens, cookies,
webhook secrets and private text from logs or screenshots. If a live
credential was exposed, rotate it.

## Scope

- **API keys and scopes.** Report key disclosure, unauthorized reads or
  writes, and sharing or repo indexing outside the grants of a key. The
  server config uses SHA-256 digests. Clients send the raw key, so use
  HTTPS across untrusted networks.
- **Web console.** Report scope leaks, stored script execution, and cookie
  or cross-origin handling that exposes credentials or data. The personal
  console uses a sign-in cookie. A configured team key is kept in browser
  storage and sent directly to the team server.
- **Push webhook (`POST /hooks/push`).** Off unless
  `MEM0RI4N_WEBHOOK_SECRET` is set. A request authenticates with a GitHub
  `X-Hub-Signature-256` HMAC of the body or a GitLab `X-Gitlab-Token`
  equal to the secret. It can only start an index run of entries in the
  server's repos config, at each entry's configured remote ref.
  `GET /hooks/push` with the same authentication returns the run state and
  the last index report. Report runs or state reads without the secret,
  signature checks that can be bypassed, and requests that index a
  repository, ref or path outside that config.
  Include the event type and a sanitized description of the configured
  repository and branch.
- **Remote indexing API (`/repo-index/*`).** `index-repo --remote` uploads
  sections with an API key (`x-api-key`). Reads need the scope in the
  key's read grants, writes need it to be the key's write scope, and every
  write needs the per-repo lease. Report reads or writes outside those
  grants, and lease bypasses that let one writer overwrite another's rows.
