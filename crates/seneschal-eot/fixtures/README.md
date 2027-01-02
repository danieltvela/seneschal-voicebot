# Synthetic EOT fixtures

`minimal/` is a tiny, versioned corpus bundle used only to pin the on-disk
schema and prove it is replayable. It contains no human audio: the WAV is a
220 Hz synthetic tone, consent provenance says so explicitly, and the labels
are synthetic.

It is **not** evaluation evidence. Real recordings must live in the private
immutable store selected by the humans (never committed).

`golden/` is the committed synthetic golden corpus (tones only, marked
`synthetic: true`). `golden-public/` is a metadata snapshot of 8 real Google
FLEURS ES/EN test recordings under CC BY 4.0: transcripts, attribution and
canonical PCM16 WAV SHA-256 hashes, with audio fetched outside git by
`scripts/fetch-public-golden.py`. It has no fabricated ASR hypotheses or EOT/
barge-in labels, so its report is explicitly `INSUFFICIENT EVIDENCE`. See
[`doc/third-party-corpus-attribution.md`](../../../doc/third-party-corpus-attribution.md).

Validate them with:

```bash
cargo run -p seneschal-eot --bin eot -- validate-corpus \
  --corpus crates/seneschal-eot/fixtures/minimal
cargo run -p seneschal-eot --bin eot -- validate-golden \
  --golden crates/seneschal-eot/fixtures/golden --require-complete
cargo run -p seneschal-eot --bin eot -- validate-golden \
  --golden crates/seneschal-eot/fixtures/golden-public
```

`--require-complete` must fail for this fixture and for the public snapshot:
one session cannot cover the agreed language/profile/microphone/pause-kind
matrix, and FLEURS lacks command/EOT/barge-in evidence.
