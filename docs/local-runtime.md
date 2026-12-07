# Local runtime and recovery

[Mercury documentation](INDEX.md)

## Purpose

Identify the process, account settings and profile files relevant to a local chat, and recover without repeating a possibly completed action.

## Overview

Run the app using [the platform instructions](../README.md#build-from-source). The desktop selects a profile and discovers or starts its local gateway. Use [the gateway guide](../crates/gateway/README.md#run) for a headless owner and [connection instructions](../crates/gateway/README.md#connect) for client authentication. Start a test owner with a disposable data directory when trying changes.

## Configuration and data

| Surface | How to find it |
| --- | --- |
| Active account and model | Choose an account in **Settings → Providers → Accounts** and the model in the chat picker. For a headless owner, the [gateway startup reference](../crates/gateway/README.md#run) documents `HERMES_RUST_BASE_URL`, `HERMES_RUST_MODEL`, `HERMES_RUST_API_KEY`, and `--token-file`. |
| Profile root | Gateway `--data-dir` selects a catalog. `HERMES_RUST_DATA_DIR` overrides [the default data directory](../crates/engine/src/history.rs) for a test process. Share neither the gateway token nor account keys in a bug report. |
| Local chat data | [Storage and concurrency](../crates/library/README.md#storage-and-concurrency) shows `mercury.db`, session attachments and draft files, and how older JSON files migrate. |
| Backups | The desktop [backup screen](../crates/desktop/src/backup.rs) previews native backups before restoring them through [the library](../crates/library/src/native_backup.rs). A restored chat keeps each message's original send time, including across a later backup and restore. |

## Diagnose a gateway startup failure

Open **Settings → Gateways** and select the **Local** connection. If **Start** fails, check whether the profile directory and owner lock are accessible. The launcher waits up to 15 seconds for the control endpoint. Check for an existing owner of the same profile before retrying.

Run the [gateway command](../crates/gateway/README.md#run) against a disposable profile in a terminal to read startup errors directly.

## Recover a chat without resending

Reconnect to the same profile and open the existing chat. If replay reports a gap, fetch the saved history again. Native clients can look up an accepted request with `prompt.receipt` using the original admission ID. If the outcome is `unknown`, reconcile possible external effects before settling the receipt. Use the current execution generation with `prompt.resolve_unknown` to settle the admission and let queued work proceed. [Gateway recovery contract](../crates/gateway/README.md#persistence-and-limits)

A moved profile can reopen a chat whose private workspace path no longer exists. An existing external working directory remains attached. Once a remote session reports its model, the composer and context meter use that model's capabilities. Edits to reasoning and generation options apply to the gateway session while preserving its model, provider group, and unrelated options.

If the gateway reports `session_busy`, identify the process still holding the conversation, then close it gracefully. Protect the existing profile and try a disposable profile to distinguish setup problems from corrupt or unreadable saved state.

## Related docs

- [How a chat runs](architecture.md)
- [First chat](first-chat.md)
- [Local gateway protocol and limits](../crates/gateway/README.md#persistence-and-limits)

## Notes

A normal window close leaves the profile owner available. An explicit Stop or a gateway shutdown changes the work that can still run. Follow the stored receipt when diagnosing a restart.
