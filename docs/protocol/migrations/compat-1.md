# Compatibility baseline 1

## Decision

Keep configuration version 1 and authenticated session protocol v1. A v1 listener may omit the capability list. The session lookup and holder revision extensions are optional. Older clients may ignore them. Keep the public SDK's policy inputs in bytes with explicit unknown values.

## Migration

Existing TOML stays valid. Omitting `[validation]` selects strict mode. To opt in to finite job scheduling set `mode = "adaptive"` in the user validation table. The community implementation uses one worker and one concurrent job. To request fixed limits use `mode = "explicit"` and provide both `workers` and `max_concurrent`. Keep `session.max_concurrent` for interactive sessions. See the [schema](../../configuration/schema.md) and [rollout](../local.md#unix-authentication).

## Rollback

Finish sessions before returning to a build with incompatible listener credentials. Restore the earlier binary and matching config. Remove the validation table before using a client that predates it. Reconnect for a new capability negotiation.
