# Embedded Python plugin host

[Mercury documentation](../../docs/INDEX.md)

## Purpose

Run one Python Hermes plugin in a dedicated process and expose its registered tools, hooks, commands, and memory provider to Mercury.

## Overview

The engine starts the packaged `hermes-python-host` executable. The host owns Python initialization, registration, and callback execution. The gateway controls the profile and authorizes the profile services offered to the plugin. See [the contributor-facing plugin setup](../../README.md#python-plugins) for registration and installation instructions.

## Run the host

| Command | Behavior |
| --- | --- |
| `hermes-python-host serve <plugin dir> [<packages dir>]` | Load the selected directory's `__init__.py` and call `register(ctx)`. The optional packages directory adds the plugin's installed dependencies. |
| `hermes-python-host install <packages dir> <requirement>...` | Install binary Python wheels into the plugin's packages directory with the embedded interpreter. |
| `hermes-python-host run <script>` | Run a script with the embedded interpreter. |
| `hermes-python-host --version` | Print the Python version and interpreter prefix for packaging diagnostics. |

The package supplies the matching CPython runtime. In a debug build the host can use the interpreter selected at build time. Readiness requires a valid `initialize` reply after plugin loading.

## Process protocol

- Stdin and stdout carry newline-delimited JSON-RPC 2.0. The host echoes request IDs on replies and sends plugin prints to stderr. A frame may use up to 2 MiB including its newline. The host ignores invalid JSON and unsupported envelopes. A response above the bound produces an RPC error.
- Send MCP `2025-06-18` in `initialize`. The host reports `2025-06-18` when the request omits `protocolVersion` and echoes the field when the request supplies it. Check the advertised capabilities before calling tools.
- `ping`, `tools/list`, and `tools/call` use the MCP envelope. Mercury-specific methods use the `hermes/` namespace for metadata, plugin commands and hooks, memory operations, history, and unload. `initialize` advertises the registered hooks under `capabilities.experimental.hermes`.
- Notification `notifications/cancelled` uses `params.requestId` to cancel a queued or running tool call. The host can execute tool calls concurrently, while hooks, commands, and memory operations are dispatched in request order. The host's reader queue holds up to 64 pending requests and returns a busy error when full.
- When the gateway enables plugin services, the host calls back through `hermes/service`, preserving the parent request ID. The gateway decides which operations the plugin may run for the profile. The host permits up to 16 in-flight service requests. A service defaults to a 30-second deadline, with requested values bounded to 1–300 seconds and one additional second allowed for the reply.

### Initialize example

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}
```

Read the matching reply's `result.protocolVersion` and `capabilities` before calling tools. The engine allows 30 seconds for initialization. A transport or callback failure is scoped to the host or request. The host runs cleanup on stdin closure or after `hermes/unload`. The gateway and the engine own recovery of any session or profile operations the plugin was allowed to invoke.

## Verify changes

Use the Python runtime setup from [Build from source](../../README.md#build-from-source), then run:

```sh
cargo test --locked -p hermes-python-host --test plugin
```

The [process tests](tests/plugin.rs) launch the real executable with fixtures for initialization, stdout framing, registration, cancellation, and shutdown. The [Rust wire](src/wire.rs) owns framing and transport diagnostics. [The Python dispatcher](src/host.py) handles initialization and callback dispatch.

## Contribution lifecycle

When a Python plugin starts, Hermes publishes its contribution inventory after registration and the host handshake succeed. An activation failure runs the plugin's cleanup and withdraws every contribution registered during startup. Each registration has an owner and an idempotent disposal handle. The memory provider, platform registration, context reference, system prompt section, tool, command, and hook registrations all participate in this lifecycle.

**Capabilities → Plugins** and the gateway's `plugins.list` show the timing of changes. Commands and hooks use the current activation. Provider and platform registrations are created during activation and retired on reload. Tool definitions, prompt sections, and context reference bindings follow the chat's saved prompt snapshot. After a plugin is disabled, revoked, or replaced, a chat can retain frozen text and tool descriptions while live callback dispatch checks the current activation.

Use `register_system_prompt_section(id, content)` to add text at the next native chat's prompt boundary. A callable receives the session ID, source, and workspace in a read-only mapping. Use `register_context_reference(provider)` with a custom `prefix` and `expand(target)` to resolve a user-written `@prefix:value` in a chat that admitted the registration. Hermes saves the expanded text on that turn.

## Related docs

- [Python plugin process decision](../../docs/decisions/0003-python-plugin-host-process.md)
- [Gateway runtime](../gateway/README.md)

## Notes

Plugin code runs with the invoking user's account. Use the profile's normal plugin trust decisions when enabling a package.
