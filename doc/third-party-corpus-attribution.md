# Third-party public golden corpus attribution

## Google FLEURS — ES/EN public golden subset

Seneschal pins a deterministic subset of **Google FLEURS** for public ES/EN
golden reference transcripts and audio-hash validation, introduced for issue
#59. FLEURS is a public read-speech corpus, not private human-consented
assistant recordings.

| Field | Value |
|---|---|
| Dataset | [`google/fleurs`](https://huggingface.co/datasets/google/fleurs) |
| Pinned Hugging Face revision | `70bb2e84b976b7e960aa89f1c648e09c59f894dd` |
| License | **CC BY 4.0** — <https://creativecommons.org/licenses/by/4.0/> |
| Paper | [FLEURS: Few-shot Learning Evaluation of Universal Representations of Speech](https://arxiv.org/abs/2205.12446) |
| Configs used | `es_419` (Spanish, 4 test recordings) and `en_us` (English, 4 test recordings) |
| Selection | First four `.wav` members in the pinned `test.tar.gz` archive per language, matched to `test.tsv` by filename |

Citation:

> Conneau, Alexis; Ma, Min; Khanuja, Simran; Zhang, Yu; Axelrod, Vera;
> Dalmia, Siddharth; Riesa, Jason; Rivera, Clara; Bapna, Ankur. *FLEURS:
> Few-shot Learning Evaluation of Universal Representations of Speech.*
> arXiv:2205.12446, 2022.

### License compatibility and attribution

CC BY 4.0 permits use, redistribution and adaptation, including commercially,
provided attribution is preserved and the license/adaptation is indicated. It
does not impose non-commercial or share-alike restrictions on the source
recordings. The FLEURS subset remains under CC BY 4.0; it is not relicensed
under Seneschal's own license. Attribution is recorded here, in
[`crates/seneschal-eot/fixtures/golden-public/ATTRIBUTION.md`](../crates/seneschal-eot/fixtures/golden-public/ATTRIBUTION.md),
and in the generated `ATTRIBUTION.md`/`attribution.json` of any materialized
corpus directory. `LICENSE-SENESCHAL.md` is intentionally not modified by this
integration.

### What is committed vs fetched

Committed under `crates/seneschal-eot/fixtures/golden-public/`:

- `golden.json` — versioned golden manifest with the real FLEURS reference
  transcripts, source test split, language/profile parity metadata, CC BY 4.0
  consent/license basis, canonical PCM16 16 kHz mono WAV SHA-256 hashes and
  durations. `audio_path` is omitted because audio is not committed.
- `attribution.json` — machine-readable dataset revision/license/citation,
  source TSV and README SHA-256 pins, per-recording source filename and original
  audio SHA-256 plus canonical audio SHA-256.
- `ATTRIBUTION.md` — human-readable attribution and recording table.

Fetched, never committed (default output `target/public-golden/fleurs/`):

- `sessions/<recording_id>.wav` — canonical 16 kHz mono PCM16 WAV converted
  from the FLEURS float32 WAV members.
- `golden.json`, `attribution.json`, `ATTRIBUTION.md` for the materialized
  directory, with `audio_path` present so hash verification covers the files.

`scripts/fetch-public-golden.py` (`make fetch-public-golden`) performs the
download and conversion using only the Python standard library:

1. verifies the pinned dataset revision, non-private/non-gated status,
   `license:cc-by-4.0` metadata, and README SHA-256/license/citation text;
2. verifies the pinned `data/es_419/test.tsv` and `data/en_us/test.tsv`
   SHA-256 values;
3. streams only the start of each pinned `test.tar.gz` archive until the first
   four WAV members are read;
4. checks each archived WAV's frame count against the TSV `num_samples`, uses
   the actual `raw_transcription` as the reference transcript, converts WAV to
   canonical PCM16 mono 16 kHz, hashes it with SHA-256, and compares the result
   with the committed snapshot when present.

`make test-public-golden` runs the fetch plus `validate-golden`,
`golden-report` against `scripts/voice-quality-budgets.json`, and the offline
snapshot tests. It is an explicit network target and is **not** part of
`make qa`; `make qa` remains network-free. `scripts/eval-voice-quality.sh`
accepts an optional `PUBLIC_GOLDEN_DIR` to validate/report a materialized or
snapshot corpus without using `--require-real` or `--require-complete`.

### Honest evaluation limits

The public FLEURS subset supplies real ES/EN audio and reference transcripts,
but it does **not** close the human-evidence blockers for issue #59:

- **No ASR hypotheses are fabricated.** This environment has no pinned local
  ASR model, so every recording has `"hypotheses": []`. The golden report
  therefore shows `Model hypotheses: 0`, no WER/CER rows, and
  `INSUFFICIENT EVIDENCE`. With real pinned ASR outputs added as `hypotheses`
  entries (`model_id`, optional `model_sha256`, transcript), the existing report
  computes WER/CER/exact-match with Wilson intervals and applies budgets.
  Without them, only corpus validation, hashes, transcript/reference inventory,
  coverage gaps and report plumbing can be verified.
- **Read speech is not assistant conversation.** All FLEURS rows are labelled
  `profile: conversation` because they are read-sentence speech; no row is
  falsely labelled `command`. The report lists the missing `es/command` and
  `en/command` cells.
- **No EOT/barge-in labels, traces, or human adjudication.** `barge_in` and
  optional EOT labels/traces are empty, and only one microphone condition is
  present. The report does not claim complete coverage, zero error, false-cut,
  barge-in, or acoustic-hardware evidence.
- **No private-speaker split or consent claims.** FLEURS is public read speech
  under CC BY 4.0; the manifest's consent basis records the license and revision
  and uses a public group identifier, not private participant identifiers.

## Pinned ASR baseline hypotheses

The committed `fixtures/golden-public/golden.json` pins real hypotheses produced by `whisper-large-v3-turbo` (`models/ggml-large-v3-turbo.bin`, SHA-256 `1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69`). The generated report is committed at `crates/seneschal-eot/fixtures/golden-public/report-whisper-large-v3-turbo.md`: WER 0.029, CER 0.011, exact match 0.375 on the 8 FLEURS test clips (coverage still reports InsufficientEvidence because the public read-speech subset has no command profile, barge-in labels, second microphone condition, or EOT traces). The budget entry is in `scripts/voice-quality-budgets.json`.
