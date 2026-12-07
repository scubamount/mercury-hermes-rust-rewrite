# Implementation coverage and behavioral contracts

[Mercury documentation](INDEX.md)

## Purpose

Find the current documentation and the check protecting a change's intended behavior.

## Overview

The [maintainer map](maintainer-map.md) routes everyday changes. This map records where to update a durable contract or the evidence that protects it.

## Implementation coverage

| Surface | Current owner | Verification |
| --- | --- | --- |
| Desktop windows, profile client, and settings | [Architecture](architecture.md) and [first chat](first-chat.md) | [Desktop interaction tests](../crates/desktop/src/interaction_tests.rs) and packaged startup checks in [Build](../.github/workflows/build.yml) |
| Engine turns, tool approvals and model adapters | [Turn ownership](architecture.md#send-run-and-save) and [engine](../crates/engine/src/lib.rs) | [Turn fixtures](../crates/engine/tests/turn.rs) |
| Native gateway RPC, profile access and availability | [Gateway reference](../crates/gateway/README.md) and [operational recovery](local-runtime.md) | [WebSocket](../crates/gateway/tests/websocket.rs) and [owner tests](../crates/gateway/tests/owner.rs) |
| Stock messaging and shared transport rules | [Adapter contract](../crates/gateway/ADAPTER_CONTRACT.md) | [Core conformance](../crates/gateway/src/messaging/conformance.rs) and per-adapter fixtures |
| Catalog, profile data, migrations and backups | [Storage guide](../crates/library/README.md) and [backup route](local-runtime.md#configuration-and-data) | [Library tests](../crates/library/src/tests.rs), [backup tests](../crates/library/src/native_backup.rs) and [writer tests](../crates/engine/src/history.rs) |
| Embedded plugins and memory integration | [Python host protocol](../crates/python-host/README.md) and [profile memory](../crates/gateway/README.md#profile-memory-provider) | [Host tests](../crates/python-host/tests/plugin.rs) and [memory verification commands](../crates/gateway/README.md#verification) |
| Build, release, and standards | [Development](development.md) and [Pitlord operations](../tools/pitlord/README.md) | [Build workflow](../.github/workflows/build.yml) and [Standards workflow](../.github/workflows/standards.yml) |

## Durable behavior

| Contract | Focused evidence |
| --- | --- |
| Reconnecting after a transport gap restores saved messages. Retrying a completed native submission after restart returns the original admission. A conflicting input is rejected. | `native_turn_survives_reconnect_approval_and_restart_with_rust_history` in [websocket.rs](../crates/gateway/tests/websocket.rs) |
| Native clients can queue behind an active turn. Crash recovery holds the queue at an unknown receipt until a client supplies the current generation. | `legacy_stream_offsets_busy_and_native_interrupt_are_real_transport_operations` and `crash_checkpoint_holds_follower_until_fenced_resolution_and_preserves_attachments` in [websocket.rs](../crates/gateway/tests/websocket.rs) |
| The desktop-managed gateway reports the failed startup stage through the child status. | [Startup command and diagnostic](local-runtime.md#diagnose-a-gateway-startup-failure) and the [owner process tests](../crates/gateway/tests/owner.rs) |
| The Python host advertises its supported MCP version and rejects malformed version values. | [Python host protocol](../crates/python-host/README.md#process-protocol) and the [host process tests](../crates/python-host/tests/plugin.rs) |
| The desktop applies a terminal frame to its execution generation. An older completion cannot settle the current turn, and a successful reply keeps its declared status when its text resembles an error. A background notification announces only the current turn, and a terminal frame without a generation still announces. | `a_late_completion_cannot_settle_the_next_turn` in [chat_view.rs](../crates/desktop/src/chat_view.rs) and `a_background_window_announces_only_this_connections_current_turn` in [notifications.rs](../crates/desktop/src/notifications.rs) |
| Tool approval, cancellation, and transcripts follow the admitted turn. | [Engine turn tests](../crates/engine/tests/turn.rs) including `cancelling_at_approval_never_executes_or_resends_tool` |
| A session keeps its system instructions and tool definitions through restart. Idle refresh and explicit compression start a fresh snapshot while tool execution checks current authority. | [Gateway prompt snapshot test](../crates/gateway/tests/prompt_snapshots.rs) and [engine writer tests](../crates/engine/src/history.rs) |
| Native and typed inference preserve the selected route and group. Classified recovery keeps partial replies and committed tool effects attached to their turn. A fallback fits its model context before sending. | [Route fixtures](../crates/engine/src/inference/tests.rs), [transport recovery fixtures](../crates/engine/src/provider/tests.rs), and [engine turn tests](../crates/engine/tests/turn.rs) |
| SQLite commits changed turn and receipt data under the conversation writer. Earlier data upgrades into native storage. | [Writer tests](../crates/engine/src/history.rs), [library storage tests](../crates/library/src/tests.rs) |
| A manual title survives later catalog refresh. | `title_comes_from_first_prompt_and_user_rename_is_retained` in [library tests](../crates/library/src/tests.rs) |
| Allowed crate splits pass. Foundational reach-through and coupling stock adapters are rejected. | [Standards tests](../scripts/test_standards.py) and the [architecture rules](../tools/pitlord/README.md) |
| Stock adapters stay within the messaging boundary. Imports and resolved calls into profile ownership and assembly fail the source gate. | [Pitlord's source rules](../tools/pitlord/semantic.json) |

## Related docs

- [Architecture](architecture.md)
- [Update docs and checks with your change](documentation-procedure.md)

## Notes

Check the applicable scope when interpreting results. A focused in-process test and a fresh gateway restart exercise different stages of the same workflow.
