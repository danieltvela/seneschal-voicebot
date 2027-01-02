# Third-party licenses and commercial compatibility (issue #57)

The machine-readable audit lives in [`licenses/third-party.json`](../licenses/third-party.json).
`make license-check` / `python3 scripts/check-licenses.py` validates the manifest,
the Rust dependency graph (`cargo metadata`), and the non-commercial exclusions
in CI.

## Policy

Seneschal uses the personal-free / commercial-negotiation license in
[`LICENSE`](../LICENSE). Third-party software and model assets included in
commercial distributions must be compatible with that model:

| License family | Status |
|---|---|
| MIT, Apache-2.0, BSD-2/3-Clause, ISC, Zlib, 0BSD, CC0-1.0, MPL-2.0, BSL-1.0, Unlicense, WTFPL, CDLA-Permissive-2.0, Unicode-3.0/DFS | Approved |
| LGPL-2.1-or-later only when offered as an `OR` alternative alongside a permissive option | Approved via permissive option |
| GPL / AGPL / CC BY-NC / no-derivatives / proprietary service terms | Excluded unless isolated as a separate process or removed |
| Project license | `LicenseRef-Seneschal-1.0` (not an OSI license) |

## Resolved findings

- **Phonon 40m (CC BY-NC 4.0):** excluded from `Cargo.toml` `full`, the Linux CLI
  release feature set, and installer defaults. The optional `phonon` feature
  remains available only for personal/non-commercial source builds.
- **eSpeak NG (GPL-3.0):** `kokorox` no longer statically links `espeak-rs`.
  The local patch invokes the system `espeak-ng` binary as a separate process.
- **LAME (LGPL-2.0):** unused `mp3lame-encoder`/`mp3lame-sys` dependency and
  MP3 module removed from the local `kokorox` patch.
- **Brave HTML scraping:** disabled in embedded defaults. Commercial deployments
  must configure an official Tavily/Exa API or self-hosted SearXNG; the public
  scraper is a personal-mode fallback only.
- **Models:** Kokoro-82M/kokoro-onnx, Whisper, Silero VAD, Parakeet/ONNX
  conversions, and Smart Turn v3.2 are recorded with their SPDX licenses and
  attribution in the manifest; FLEURS is used only for opt-in evaluation data
  (CC BY 4.0, not shipped in release artifacts).

## Attribution and operational notes

- Distribute the notices/attribution above with commercial builds, along with
  the licenses of the Rust crates listed in `Cargo.lock`.
- If shipping a system `espeak-ng` package alongside Seneschal, comply with its
  GPL-3.0 distribution obligations (source offer/license text) or use a
  BYO/openai-tts backend.
- Re-run `make license-check` before adding a dependency, model, or native
  library. The check is part of the CI QA gate.
