# Synthetic speech fixtures

These files are mono signed 16-bit little-endian PCM, 16 kHz. They were generated
offline with [Piper](https://github.com/OHF-Voice/piper1-gpl), using
[en_US-ljspeech-high](https://huggingface.co/rhasspy/piper-voices/blob/217ddc79818708b078d0d14a8fae9608b9d77141/en/en_US/ljspeech/high/MODEL_CARD)
(public-domain dataset), then resampled with FFmpeg and given 250 ms of end padding.
Neither the synthesizer nor its model is required in CI or by Mercury.

| File | Utterance |
| --- | --- |
| `1.pcm` | Hey Jerry, turn down the volume. |
| `2.pcm` | Hey Terry, open my notes. |
| `3.pcm` | I keep saying hey Jerry, but nothing happens. |
