#!/usr/bin/env bash
# Provision exactly the same model triplet as the runtime installer before the
# offline synthetic speech tests. Keep this in sync with engine/src/transcribe.rs.
set -euo pipefail
dir=${1:?destination directory required}
mkdir -p -- "$dir"
whisper=https://huggingface.co/openai/whisper-base/resolve/e37978b90ca9030d5170a5c07aadb050351a65bb
verify_and_get() {
  local name=$1 checksum=$2 url=$3
  if ! (cd -- "$dir" && printf '%s  %s\n' "$checksum" "$name" | sha256sum --check --status); then
    curl --fail --silent --show-error --location --retry 3 --max-time 180 -o "$dir/$name.part" "$url"
    (cd -- "$dir" && printf '%s  %s.part\n' "$checksum" "$name" | sha256sum --check)
    mv -- "$dir/$name.part" "$dir/$name"
  fi
}
verify_and_get config.json a153c53883a6799b6f056b4a8d1a515c9926d03994682ba88a7616618d7da0c1 "$whisper/config.json"
verify_and_get tokenizer.json 27fc476bfe7f17299480be2273fc0608e4d5a99aba2ab5dec5374b4482d1a566 "$whisper/tokenizer.json"
verify_and_get model.gguf 7073e51db7ab02b38cc4fceeac39adc2d7a19beb98badf66aa708f4f0ac71aa9 https://huggingface.co/oxide-lab/whisper-base-GGUF/resolve/f4721d8552658ff921f4a572eb19f7fa5739e4cc/whisper-base-q8_0.gguf
