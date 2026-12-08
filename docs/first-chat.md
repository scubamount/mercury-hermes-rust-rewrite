# Run your first chat

[Mercury documentation](INDEX.md)

## Connect a provider and send a message

1. Download the package for your platform from [the README](../README.md#download), or follow [Build from source](../README.md#build-from-source). Open Hermes. On the welcome screen choose **Make it yours** to continue.
2. Use the settings gear to open **Providers**. Choose **Accounts** to connect a supported account, **API keys** to save a key for a provider, or **Custom Endpoints** to supply an endpoint URL, model, and its key. Save changes before sending a chat.
3. Choose **New session** in the sidebar, select the connected model from the model picker, and send a simple prompt such as **Say hello in one sentence**. A successful send shows your message followed by a streamed reply.
4. Open the chat again from the sidebar. The saved transcript should still be there.

![Hermes Desktop welcome screen on Windows](../assets/docs/first-launch.png)

![An example prompt and reply above the desktop composer](../assets/docs/first-chat.png)

If there is no usable model, check the connected provider under **Settings → Providers** and select one of its models in the chat picker. If the UI cannot attach to a local profile or a reply was interrupted, see [local runtime and recovery](local-runtime.md#recover-a-chat-without-resending). For an isolated test of a code change, the [contributor guide](../CONTRIBUTING.md#run-your-first-test) has a local test that uses a temporary catalog.

A link to `mercury://launch` opens Mercury or brings its main window forward. It preserves the current chat and draft and ignores any path or query on the link. When another window changes the usage-sharing choice for this profile, returning to this window refreshes the consent prompt and Settings.

## Open a Hermes Cloud chat

Open **Settings → Gateways → Hermes Cloud**. Choose **Account**, sign in, select a cloud agent, and choose **Connect**. If Hermes prompts for certificate trust, check the gateway and certificate before accepting.

The **Agents** section of the chat sidebar lists profiles on the connected cloud gateway. Select a profile to see its chats. Every profile on that gateway uses the same dashboard sign-in, and a chat opens with the history saved under its selected profile.

## Use OpenCode Go

**Settings → Providers → Accounts → OpenCode Go** (or **API keys → OpenCode Go**) opens the OpenCode Go key form; saving a key for `https://opencode.ai/inference/go`, then **Discover models** lists the models that key can use. Mercury also accepts the older `https://opencode.ai/zen/go/v1` URL, but the documented `/inference/go` base is the preferred and verified route.

OpenCode Go requires a stable `x-opencode-session` on every inference request; Mercury derives one from the conversation and sends it with Bearer auth and a `Mercury/<version>` user agent. The catalog also lists decision and embedding models; Mercury's chat picker shows only `chat` models. Each model names a native protocol (`chat-completions`, `responses`, or `messages`) and Mercury routes to that protocol, falling back to Chat Completions when the catalog names an unsupported one such as `interactions`. Picker rows show the native protocol. The Model page also shows the rolling, weekly, and monthly Go usage meters from `/v1/usage`.

When a model whose native API is Responses or Messages has to use the Chat Completions fallback, OpenCode translates the request and response. Tool calls keep the same Mercury contract, but protocol-specific features from the native wire may not be available on the fallback route. Mercury saves the selected native route — protocol, catalog base URL, reasoning field, and supported efforts — with the saved endpoint and the remote gateway's provider record. Sessions created without desktop options, conversation compaction, one-shot requests, and plugin structured inference all use that route, so they do not silently switch to Chat Completions. Remote gateway sessions keep the same route after a restart.

OpenCode Go entitlement failures are reported as-is: a rejected key, a workspace without Go, or a model outside the plan stops the turn instead of retrying another provider.

## Respond to a tool approval

Choose **Manual**, **Smart**, or **Off** in **Settings → Safety → Approval mode** to set the local profile’s tool approval policy.

When a turn reaches a tool requiring approval, Hermes shows **Approval required** in the transcript. Read the tool name and arguments, then choose **Allow once** or **Deny**. If the connection drops while the card is open, reopen the same chat to recover its pending request. Use [the recovery guide](local-runtime.md#recover-a-chat-without-resending) if the active outcome is uncertain after a restart.

![The pending approval card showing tool details with Deny and Allow once buttons](../assets/docs/tool-approval.png)

## Use the keyboard

| Task | Windows and Linux | macOS |
| --- | --- | --- |
| Send from the focused composer | Enter | Return |
| Insert a newline | Shift+Enter | Shift+Return |
| Queue a message while a turn runs | Ctrl+Enter | Command+Return |
| Open a new session | Ctrl+N | Command+N |
| Open the model picker | Ctrl+Shift+M | Command+Shift+M |

Open **Settings → Keyboard Shortcuts** to view or customize the available bindings. A keyboard layout or an existing custom binding can change what the app displays.

![The Keyboard Shortcuts settings page with bindings grouped by task](../assets/docs/keyboard-shortcuts.png)

## Voice

On Windows and Linux, Mercury provides [local Rust dictation and a personalized wake phrase](native-voice.md).

## KDE Plasma on Wayland

Right-click the composer to paste, or select text and right-click to copy or cut. Opening the menu keeps the composer’s selection.

On Plasma Wayland the composer uses direct keyboard input when no input method is configured. Set `HERMES_WAYLAND_IME=1` before launching Mercury to enable native composition, or `HERMES_WAYLAND_IME=0` to use direct input if Backspace or symbols stop working.

Mercury draws with the GPU and uses its software renderer only when no GPU renderer starts. If the window flickers or fails to draw, set `ICED_BACKEND=tiny-skia` before launch to select the software renderer.
