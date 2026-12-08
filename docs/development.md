# Build, test, and ship Mercury

[Mercury documentation](INDEX.md)

## Purpose

Run the smallest useful check for a local change and find the checks a pull request or release will run.

## Overview

The [contributor guide](../CONTRIBUTING.md) starts with a local library test. Use the [maintainer map](maintainer-map.md) to find other focused tests and [Build from source](../README.md#build-from-source) for the platform dependencies and the bundled Python runtime.

## What CI runs

- [Build](../.github/workflows/build.yml) runs locked workspace tests on Linux, Windows and macOS, with a Linux Clippy job. Clippy runs first and the slower jobs wait for it, so a change that does not compile fails in minutes. It builds packages and runs install or startup smoke checks: on Linux for a pull request, on every platform for main and tags. A pull request's Linux package is a dev-profile build that reuses the crates its tests just compiled; main and tags package release builds. The Windows job records the resolved default desktop dependency footprint.

  A pull request skips macOS only when [the macOS check](../scripts/needs-macos.sh) finds changes limited to known documentation and repository metadata. Rust, build inputs, file moves across that boundary, and an unreadable diff all require the macOS build. The macOS leg runs as `macOS build`, and the `build-macos` job alone reports the required `build (macos-15)` check: it passes when that build passed, or when the change did not need it. `Build passed` includes it. Main and tags always build on macOS. Run `scripts/needs-macos.sh origin/main HEAD` to see what your branch gets.

  A pull request's runs reuse its own compiled dependencies, or main's from [Warm cache](../.github/workflows/warm-cache.yml), and cancel when a newer push arrives. Main and tag builds never restore a cache and are never cancelled; Warm cache only saves one and publishes nothing. Tests run with `--no-fail-fast`, so one run reports every failing test. The `Build passed` job requires every applicable Build job and a successful mutation plan for pull requests. Include new Build jobs in its `needs` list.

  On a pull request, `Changed code is tested` runs [cargo-mutants](https://mutants.rs/) on the Rust lines the pull request changes. Lint lists the mutants for the same merge diff and requests one job per 16 mutants, up to eight jobs. Each mutant goes to one job. An empty list needs no mutation runner. The lint summary records both counts. It builds with the `mutants` profile, which keeps incremental compilation on so each mutant rebuilds only what changed. The job installs Bun 1.4.5 for the linked WhatsApp tests. It breaks each changed function in small ways, such as returning a default value or flipping a comparison, and fails if the tests still pass with the code broken. When it fails, the job summary lists each surviving change: add a test that fails on it, or remove the code if nothing needs it. Include the bundled Python host when running this check locally so the engine tests can find it in the isolated build directory. Put the same Bun version on PATH or set the HERMES_BUN environment variable.

  Linux Build and mutation runners also provision the pinned Whisper assets with `scripts/fetch-native-voice-test-model.sh`. The download is checksum-verified before any inference tests start. The tests use checked-in [synthetic neural speech](../crates/native-speech/tests/fixtures/README.md); neither a microphone nor a text-to-speech installation is needed. To run the same speech checks locally on Linux, fetch the assets into an absolute path of your choice, then run `MERCURY_TEST_WHISPER_MODEL=/path/to/model RAYON_NUM_THREADS=2 cargo test --locked --profile mutants -p mercury-native-speech --lib`. For a local mutation run, export the same model variable first.

  ```sh
  git diff "$(git merge-base origin/main HEAD)" -- '*.rs' > pr.diff
  cargo mutants --workspace --in-diff pr.diff --profile mutants --cargo-arg=--locked --cargo-arg=--package=hermes-python-host
  ```

  Desktop tests that need a fresh process-wide profile start with `if !crate::interaction_tests::in_isolated_profile() { return; }` instead of being `#[ignore]`d (sync tests can wrap their body in `isolated_ui_test`). The call reruns that one test in a child process with a new empty profile, so CI runs it with the rest of the suite. Keep `#[ignore]` only for a test that needs a real account or network service, and say which in its reason.

  The [Discord heartbeat recovery fixture](../crates/plugins/discord/src/fixtures.rs) requests a heartbeat after disabling acknowledgements. Each connection uses the regular fixture interval. Run `cargo test --locked -p hermes-discord-plugin --lib discord_missing_heartbeat_ack_resumes_then_invalid_session_reports_gap` to reproduce the scenario.

  Before packaging, the `Fetch Herdr Zig dependencies` step gives `translate-c` a 30-second prefetch from the pinned Codeberg Git commit. It then makes up to five attempts to fetch the non-lazy Zig dependencies, with a 75-second timeout per attempt. Zig verifies the downloads against the pinned hashes and stores them in the Ghostty checkout selected by `Cargo.lock`, where the package build reuses them.

  Packaging requires Bun 1.4 or newer. The workflow installs Bun 1.4.5, and [the WhatsApp bridge staging script](../scripts/stage-whatsapp-bridge.py) runs `bun install --frozen-lockfile` before each package script bundles the bridge. A local package build needs the same Bun version on `PATH`, or `HERMES_BUN` set to its executable.

- The Build workflow's `rust-only` job runs [the Rust-only check](../scripts/check-rust-only.sh). It fails a change that adds source in another language, another ecosystem's package manifest, or a crate from a different UI or runtime stack. A non-Rust file that is genuinely needed goes in [the allowlist](../.github/rust-only-allow) with why. Run `scripts/check-rust-only.sh origin/main HEAD` to reproduce it. The same job runs [the Rust size check](../scripts/check-rust-size.sh): a change that takes a Rust file past 2,000 lines, or adds one over it, fails. A file that was already over the limit gets a warning when it grows; split it into a module folder when you next work in it. Run `scripts/check-rust-size.sh origin/main HEAD` to reproduce it.
- A version tag publishes that release. Every merge to `main` also publishes a `v<version>-main.<run>` pre-release, which the app's update button offers. `Build passed` requires the platform builds, Clippy, Rust-only, and Bot Screen. On `main` and tags, the release job uses this aggregate result and allows the expected skip of pull request mutation jobs.
- [Upstream sync](../.github/workflows/upstream-sync.yml) opens one draft PR a day with the next batch of Hermes Agent commits and a porting brief from [the brief script](../scripts/upstream-brief.sh). The Rust-only check fails that PR until the port is in Rust or its brief starts a line with `Port: none needed` and why.
- The Build workflow's `bot-screen` job installs TigerVNC and the Xfce core on Linux and runs the bot Screen tests against a real screen: it starts one, takes its thumbnail, hides it while a viewer holds control, and stops it. Run `cargo test --locked -p hermes-engine bot_desktop -- --include-ignored` on a Linux host with those packages to reproduce it.
- [Security](../.github/workflows/security.yml) checks dependency sources and licenses, credentials and workflows. See the [security policy](../SECURITY.md) for reporting.
- [CI review](../.github/workflows/ci-review.yml) keeps one comment on a pull request when a Build, Standards or Security job or workflow fails or is cancelled. For each failed job it lists what [the failure reader](../scripts/ci-failures.sh) finds in the log: failed tests and where they panicked, compiler and Clippy errors with their file and line, missed or timed-out mutants, Rust-only findings, and audit or secret findings. The comment updates as jobs finish and says so once everything passes. It runs from `main`, so a change to it takes effect after merging. Run `DRY_RUN=1 scripts/ci-review-comment.sh <owner/repo> <head-sha> <pr>` to print the comment.
- [Main red tracker](../.github/workflows/main-red.yml) keeps one issue labelled `main-red` open while main's Build fails, listing the failed jobs the same way, and closes it when main's Build passes again. Run `DRY_RUN=1 scripts/main-red-tracker.sh <owner/repo> <run-id>` to preview it.
- [Standards](../.github/workflows/standards.yml) checks documentation policy and PR impact, section links and orphan pages with Demon Docs, Cargo dependency direction, and Rust source boundaries. The two jobs can start independently. See [documentation checks](documentation-procedure.md#verify-the-change) and [Pitlord operations](../tools/pitlord/README.md) to run these locally.

Update this page when a workflow change alters what CI runs, when it runs, or how a contributor diagnoses a failure. The PR change-impact check maps workflow files to this development guide. A new analysis tool revision must be available from its upstream repository before hosted CI can check it out.

Configure branch protection on `main` to require `Build passed`, both Standards jobs (`Documentation and crate direction`, `Rust source boundaries`) and the Security checks. Enable the setting that requires branches to be up to date before merging. Wait for these checks to pass on the current pull request before merging. A test that fails without a code change is a bug: fix its cause rather than rerunning it.

The Build workflow passes the repository variable `MERCURY_GOOGLE_DESKTOP_CLIENT_ID` when compiling packages. Set it to the registered Mercury Desktop OAuth client ID for a build that offers Google gateway sign-in. For a local package, set the same environment variable before compiling. See [Teams gateway setup](../crates/gateway/README.md#teams-member-profiles).

## Refresh the desktop guide captures

Run the desktop with a disposable profile and a test provider. Follow [the first-chat guide](first-chat.md) and capture the welcome screen, a chat reply, a pending tool approval, and **Settings → Keyboard Shortcuts**. Use a scratch workspace for the approval example. Replace the matching PNGs in [the documentation assets](../assets/docs) after checking that the captures show no credentials or personal data.

## Publish and verify a package

The [build instructions](../README.md#build-from-source) list the package scripts and version-tag behavior. Run the focused test and the applicable startup smoke before relying on a binary distribution. The workflow records package and smoke artifacts for each runner. Use a clean temporary profile when reproducing first-launch issues.

## Related docs

- [Current limits](limits.md)
- [Implementation coverage and behavioral contracts](verification.md)

## Notes

Use `cargo test --locked --workspace --features hermes-cliproxyapi-launcher/gateway --no-fail-fast` from the repo root after the setup in the README. The CLIProxyAPI launcher feature runs the gateway startup and local environment precedence tests. Live third-party service checks are described with the relevant adapter.
