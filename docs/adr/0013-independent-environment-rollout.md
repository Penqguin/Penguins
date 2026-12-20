---
status: proposed
---

# Qualify Linux and remote access independently

A Linux binary proves platform compatibility only. Remote access introduces a separate trust boundary. Keep ADR 0006's Environment interface and qualify each capability separately.

## Linux local

Exercise socket permissions, clipboard fallback, tmux lifecycle and installation in a Linux runner. Build-only targets stay out of installer selection until a supported local T3 runtime completes the Phase 1 matrix on that architecture. A failed Linux job must not silently produce a supported release asset.

## Remote

Default to local. Resolve credentials outside config using ADR 0006. Authenticate the endpoint before loading data. Start with an allowlist of read operations enforced at dispatch, including for direct Hub callers. Reject unsupported writes without local fallback. Scope caches, subscriptions, selections and Drafts by Environment and resource ID. Close subscriptions when credentials expire.

## Acceptance

Use two fixtures with identical Project and Thread IDs and different text. Switch repeatedly, expire one credential and confirm isolation, sanitized diagnostics and uninterrupted local work. Keep remote writes disabled until Phase 3 passes remotely and the destination is visible. Removing one configuration must leave local data intact.
