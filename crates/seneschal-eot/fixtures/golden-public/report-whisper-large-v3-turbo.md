# Voice quality golden report

Corpus version: `fleurs-public-v1` (schema v1)
Evidence status: `InsufficientEvidence`

## Coverage

- Recordings: 8
- Languages: {"en": 4, "es": 4}
- Profiles: {"conversation": 8}
- Microphone/noise conditions: 1
- Barge-in cases: 0
- Model hypotheses: 8
- Coverage gaps (not zero error):
  - missing golden coverage cell 'es/command'
  - missing golden coverage cell 'en/command'
  - missing profile 'command'
  - need at least two microphone/noise conditions
  - missing barge-in kind 'genuine_interruption'
  - missing barge-in kind 'backchannel'
  - missing barge-in kind 'filler'
  - missing barge-in kind 'noise'

## ASR WER/CER

| Model | n | WER (Wilson 95%) | CER (Wilson 95%) | Exact match (Wilson 95%) |
|---|---|---|---|---|
| whisper-large-v3-turbo | 8 | 0.029 [0.013, 0.062] | 0.011 [0.006, 0.019] | 0.375 [0.137, 0.694] (3 / 8) |

## Barge-in / backchannel

- Cases: 0
- Genuine interruption cancelled: 0/0 = 0.000 [0.000, 1.000]
- Genuine suppressed/delayed (>600 ms): 0/0 = 0.000 [0.000, 1.000]
- Non-genuine false cancel: 0/0 = 0.000 [0.000, 1.000]
- Onset to stop latency: p50=None p95=None (n=0)

## EOT / false cut

No EOT corpus supplied for this report.

## Result

**INSUFFICIENT EVIDENCE.** Coverage or provenance gaps prevent a release claim.
