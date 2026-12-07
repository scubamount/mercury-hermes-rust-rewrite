#!/usr/bin/env bash
set -euo pipefail

curl -fsSL --retry 3 -o "$RUNNER_TEMP/mutants.tgz" https://github.com/sourcefrog/cargo-mutants/releases/download/v27.1.0/cargo-mutants-x86_64-unknown-linux-gnu.tar.gz
echo "dfe6dc37d0342c891d2829b5a695aa57c2d0edecef7e7d0399a30cc6e206411e  $RUNNER_TEMP/mutants.tgz" | sha256sum -c -
tar -xzf "$RUNNER_TEMP/mutants.tgz" -C ~/.cargo/bin cargo-mutants
