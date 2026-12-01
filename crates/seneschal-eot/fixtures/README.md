# Synthetic EOT fixtures

`minimal/` is a tiny, versioned corpus bundle used only to pin the on-disk
schema and prove it is replayable. It contains no human audio: the WAV is a
220 Hz synthetic tone, consent provenance says so explicitly, and the labels
are synthetic.

It is **not** evaluation evidence. Real recordings must live in the private
immutable store selected by the humans (never committed).

Validate it with:

```bash
cargo run -p seneschal-eot --bin eot -- validate-corpus \
  --corpus crates/seneschal-eot/fixtures/minimal
```

`--require-complete` must fail for this fixture: one session cannot cover the
agreed language/profile/microphone/pause-kind matrix.
