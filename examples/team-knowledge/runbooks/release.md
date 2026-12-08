---
description: How to cut a release of the example service, step by step.
tags: [release, example-service]
type: runbook
updated: 2026-12-07
---

# Release the example service

1. Check that the main branch is green in CI.
2. Update the changelog and bump the version.
3. Tag the commit: `git tag v1.2.3`.
4. Push the tag. CI builds and publishes the release.
5. Check that the new version answers on its health endpoint.

## If the release fails

Delete the tag on the code host, fix the cause on main, and start again
at step 1.
