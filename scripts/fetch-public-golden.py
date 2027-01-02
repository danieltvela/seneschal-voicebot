#!/usr/bin/env python3
"""Fetch and materialize a small public ES/EN golden corpus from Google FLEURS.

Source: https://huggingface.co/datasets/google/fleurs (CC BY 4.0)
Pinned revision: 70bb2e84b976b7e960aa89f1c648e09c59f894dd

The script streams the pinned test archives only until the first four WAV
members per language are read, verifies dataset license/attribution metadata,
checks the source TSV and README SHA-256 values, converts each recording to
canonical 16 kHz mono PCM16 WAV, computes the canonical SHA-256 and writes a
golden corpus directory with `golden.json`, `attribution.json` and
`ATTRIBUTION.md`.

Canonical audio is materialized under the output directory (default:
`target/public-golden/fleurs`) and is never intended to be committed. The
committed snapshot under `crates/seneschal-eot/fixtures/golden-public` pins the
transcripts, metadata and canonical audio hashes; when present, this script
checks the newly fetched recordings against that snapshot.

No ASR hypotheses are generated: WER/CER require real pinned model outputs and
must never be fabricated. See `doc/third-party-corpus-attribution.md`.
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import re
import struct
import sys
import tarfile
import urllib.request
from array import array
from pathlib import Path

DATASET = "google/fleurs"
REVISION = "70bb2e84b976b7e960aa89f1c648e09c59f894dd"
LICENSE_ID = "cc-by-4.0"
LICENSE_LABEL = "CC BY 4.0"
LICENSE_URL = "https://creativecommons.org/licenses/by/4.0/"
HOMEPAGE = f"https://huggingface.co/datasets/{DATASET}"
PAPER_URL = "https://arxiv.org/abs/2205.12446"
CITATION = (
    "Conneau, Alexis; Ma, Min; Khanuja, Simran; Zhang, Yu; Axelrod, Vera; "
    "Dalmia, Siddharth; Riesa, Jason; Rivera, Clara; Bapna, Ankur. "
    "FLEURS: Few-shot Learning Evaluation of Universal Representations of "
    "Speech. arXiv:2205.12446, 2022."
)
RECORDINGS_PER_LANGUAGE = 4
TARGET_RATE = 16_000

# (golden language, FLEURS config, source TSV SHA-256, source audio archive)
CONFIGS = [
    (
        "es",
        "es_419",
        "d107a93a4f54a18ac25cd470bb4cdadce14fb075b0c1d1542258e274d209ec09",
        "data/es_419/audio/test.tar.gz",
    ),
    (
        "en",
        "en_us",
        "74c046239374deeb60fa63f258f907388093a32bcaa3140965f70ef05c79f7ca",
        "data/en_us/audio/test.tar.gz",
    ),
]
README_SHA256 = "688f79f2a5c731af3796e9f683eb02f9b3f09d040decd8c5625d0f37098e71c6"

OUTPUT_STORAGE_POLICY = (
    "Public FLEURS subset materialized under this directory by "
    "scripts/fetch-public-golden.py; canonical PCM16 audio is not committed to git."
)
SNAPSHOT_STORAGE_POLICY = (
    "Public FLEURS canonical audio is not committed; run "
    "scripts/fetch-public-golden.py to materialize it. Canonical audio SHA-256 "
    "hashes, transcripts and attribution are pinned here."
)
SPLIT_POLICY = (
    "Source FLEURS test split; deterministic first-four-WAV selection per "
    "configured language from the pinned revision; no speaker-group split claims."
)


class FetchError(RuntimeError):
    pass


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def fetch_bytes(url: str, expected_sha256: str | None, label: str) -> bytes:
    request = urllib.request.Request(
        url, headers={"User-Agent": "seneschal-public-golden/1"}
    )
    with urllib.request.urlopen(request, timeout=120) as response:
        if response.status != 200:
            raise FetchError(f"{label}: HTTP {response.status} from {url}")
        data = response.read()
    if expected_sha256 is not None:
        actual = sha256_hex(data)
        if actual != expected_sha256:
            raise FetchError(
                f"{label}: SHA-256 mismatch (expected {expected_sha256}, got {actual})"
            )
    return data


def verify_license_and_revision() -> tuple[dict, str]:
    api_url = f"https://huggingface.co/api/datasets/{DATASET}/revision/{REVISION}"
    metadata = json.loads(fetch_bytes(api_url, None, "dataset API metadata"))
    if metadata.get("id") != DATASET:
        raise FetchError(f"unexpected dataset id: {metadata.get('id')!r}")
    if metadata.get("sha") != REVISION:
        raise FetchError(
            f"dataset revision mismatch: expected {REVISION}, got {metadata.get('sha')!r}"
        )
    if metadata.get("private") or metadata.get("gated"):
        raise FetchError("dataset is unexpectedly private or gated")
    licenses = metadata.get("cardData", {}).get("license")
    if not isinstance(licenses, list) or LICENSE_ID not in licenses:
        raise FetchError(f"dataset license metadata is not {LICENSE_ID}: {licenses!r}")
    if not any(tag == f"license:{LICENSE_ID}" for tag in metadata.get("tags", [])):
        raise FetchError(f"dataset license tag missing license:{LICENSE_ID}")

    readme_url = f"{HOMEPAGE}/resolve/{REVISION}/README.md"
    readme = fetch_bytes(readme_url, README_SHA256, "README.md").decode("utf-8")
    if not re.search(r"(?m)^license:\n- cc-by-4\.0\s*$", readme):
        raise FetchError("README.md license front matter does not declare cc-by-4.0")
    if "Creative Commons license (CC-BY)" not in readme:
        raise FetchError("README.md attribution section does not declare CC-BY")
    if "arxiv.org/abs/2205.12446" not in readme:
        raise FetchError("README.md citation/paper URL is missing")
    return metadata, readme_url


def parse_wav(data: bytes):
    if len(data) < 12 or data[:4] != b"RIFF" or data[8:12] != b"WAVE":
        raise FetchError("not a RIFF/WAVE file")
    position = 12
    fmt = None
    audio = None
    while position + 8 <= len(data):
        chunk_id = data[position : position + 4]
        chunk_size = struct.unpack_from("<I", data, position + 4)[0]
        body_start = position + 8
        body_end = body_start + chunk_size
        if body_end > len(data):
            raise FetchError(f"truncated WAV chunk {chunk_id!r}")
        if chunk_id == b"fmt ":
            fmt = data[body_start:body_end]
        elif chunk_id == b"data":
            audio = data[body_start:body_end]
        position = body_end + (chunk_size & 1)
    if fmt is None or audio is None or len(fmt) < 16:
        raise FetchError("WAV is missing fmt or data chunk")
    format_tag, channels, rate, _, block_align, bits = struct.unpack_from(
        "<HHIIHH", fmt, 0
    )
    if format_tag == 0xFFFE and len(fmt) >= 26:
        format_tag = struct.unpack_from("<H", fmt, 24)[0]
    if channels == 0 or rate == 0 or bits == 0:
        raise FetchError("WAV has invalid fmt values")
    return format_tag, channels, rate, block_align, bits, audio


def decode_to_pcm16_mono_16k(data: bytes) -> bytes:
    format_tag, channels, rate, block_align, bits, audio = parse_wav(data)
    frames = len(audio) // block_align
    if frames == 0:
        raise FetchError("WAV contains no audio frames")

    if format_tag == 3:
        bytes_per_sample = bits // 8
        if bytes_per_sample == 4:
            samples = array("f")
        elif bytes_per_sample == 8:
            samples = array("d")
        else:
            raise FetchError(f"unsupported float WAV bit depth: {bits}")
        samples.frombytes(audio[: frames * channels * bytes_per_sample])
        if sys.byteorder != "little":
            samples.byteswap()
        float_samples = [float(sample) for sample in samples]
    elif format_tag == 1 and bits == 16:
        pcm = array("h")
        pcm.frombytes(audio[: frames * channels * 2])
        if sys.byteorder != "little":
            pcm.byteswap()
        float_samples = [sample / 32767.0 for sample in pcm]
    else:
        raise FetchError(
            f"unsupported WAV encoding: format_tag={format_tag}, bits={bits}"
        )

    if channels > 1:
        mono = []
        for index in range(frames):
            start = index * channels
            mono.append(sum(float_samples[start : start + channels]) / channels)
        float_samples = mono

    if rate != TARGET_RATE:
        ratio = rate / TARGET_RATE
        out_frames = max(1, round(len(float_samples) / ratio))
        resampled = []
        last = len(float_samples) - 1
        for index in range(out_frames):
            position = index * ratio
            left = int(position)
            fraction = position - left
            if left >= last:
                resampled.append(float_samples[last])
            else:
                first = float_samples[left]
                second = float_samples[left + 1]
                resampled.append(first + (second - first) * fraction)
        float_samples = resampled

    pcm16 = array("h")
    for sample in float_samples:
        clamped = max(-1.0, min(1.0, sample))
        pcm16.append(max(-32768, min(32767, int(round(clamped * 32767.0)))))
    if sys.byteorder != "little":
        pcm16.byteswap()
    pcm_bytes = pcm16.tobytes()

    header = (
        b"RIFF"
        + struct.pack("<I", 36 + len(pcm_bytes))
        + b"WAVE"
        + b"fmt "
        + struct.pack("<IHHIIHH", 16, 1, 1, TARGET_RATE, TARGET_RATE * 2, 2, 16)
        + b"data"
        + struct.pack("<I", len(pcm_bytes))
    )
    return header + pcm_bytes


def load_tsv(config: str, expected_sha256: str) -> dict[str, dict]:
    url = f"{HOMEPAGE}/resolve/{REVISION}/data/{config}/test.tsv"
    text = fetch_bytes(url, expected_sha256, f"data/{config}/test.tsv").decode("utf-8")
    rows: dict[str, dict] = {}
    for line in text.splitlines():
        if not line.strip():
            continue
        parts = line.split("\t")
        if len(parts) < 7:
            continue
        rows[parts[1]] = {
            "id": parts[0],
            "filename": parts[1],
            "raw_transcription": parts[2],
            "normalized_transcription": parts[3],
            "num_samples": int(parts[5]),
            "gender": parts[6],
        }
    if not rows:
        raise FetchError(f"data/{config}/test.tsv has no rows")
    return rows


def stream_selected_recordings(language: str, config: str, tsv: dict[str, dict], count: int):
    archive_path = next(item[3] for item in CONFIGS if item[1] == config)
    url = f"{HOMEPAGE}/resolve/{REVISION}/{archive_path}"
    request = urllib.request.Request(
        url, headers={"User-Agent": "seneschal-public-golden/1"}
    )
    response = urllib.request.urlopen(request, timeout=120)
    if response.status != 200:
        raise FetchError(f"audio archive: HTTP {response.status} from {url}")
    selected: list[dict] = []
    fileobj = response
    try:
        with tarfile.open(fileobj=fileobj, mode="r|gz") as archive:
            for member in archive:
                if not member.isfile() or not member.name.endswith(".wav"):
                    continue
                basename = member.name.rsplit("/", 1)[-1]
                row = tsv.get(basename)
                if row is None:
                    continue
                extracted = archive.extractfile(member)
                if extracted is None:
                    raise FetchError(f"cannot read archive member {member.name}")
                original = extracted.read()
                canonical = decode_to_pcm16_mono_16k(original)
                frames = (len(canonical) - 44) // 2
                if frames != row["num_samples"]:
                    raise FetchError(
                        f"{basename}: sample count {frames} != TSV {row['num_samples']}"
                    )
                index = len(selected) + 1
                recording_id = f"fleurs-{config.replace('_', '-')}-{index:04d}"
                selected.append(
                    {
                        "recording_id": recording_id,
                        "language": language,
                        "config": config,
                        "source_file": basename,
                        "source_member": member.name,
                        "source_audio_sha256": sha256_hex(original),
                        "canonical_wav": canonical,
                        "audio_sha256": sha256_hex(canonical),
                        "duration_ms": max(1, frames // 16),
                        "transcript": row["raw_transcription"],
                        "gender": row["gender"],
                    }
                )
                if len(selected) == count:
                    break
    finally:
        try:
            response.close()
        except Exception:
            pass
    if len(selected) != count:
        raise FetchError(
            f"{language}/{config}: expected {count} recordings, found {len(selected)}"
        )
    return selected


def build_manifest(recordings: list[dict], storage_policy: str, include_audio_path: bool):
    entries = []
    for item in recordings:
        entry = {
            "recording_id": item["recording_id"],
            "split": "test",
            "language": item["language"],
            "profile": "conversation",
            "microphone_condition": "fleurs_public_read_speech",
            "audio_sha256": item["audio_sha256"],
            "duration_ms": item["duration_ms"],
            "consent": {
                "granted": True,
                "participant_id": f"public-fleurs-{item['config']}",
                "basis": (
                    f"CC BY 4.0 public dataset license ({DATASET} revision {REVISION}); "
                    "read speech, no private participant identifiers"
                ),
            },
            "transcript": item["transcript"],
            "hypotheses": [],
            "barge_in": [],
        }
        if include_audio_path:
            entry["audio_path"] = f"sessions/{item['recording_id']}.wav"
        entries.append(entry)
    return {
        "schema_version": 1,
        "corpus_version": "fleurs-public-v1",
        "created_revision": "issue-59",
        "split_policy": SPLIT_POLICY,
        "storage_policy": storage_policy,
        "synthetic": False,
        "recordings": entries,
    }


def check_pinned_manifest(manifest: dict, pinned_path: Path):
    pinned = json.loads(pinned_path.read_text(encoding="utf-8"))
    pinned_entries = pinned.get("recordings", [])
    actual_entries = manifest["recordings"]
    problems = []
    if len(pinned_entries) != len(actual_entries):
        problems.append(
            f"recording count: snapshot {len(pinned_entries)} != fetched {len(actual_entries)}"
        )
    fields = (
        "recording_id",
        "split",
        "language",
        "profile",
        "microphone_condition",
        "audio_sha256",
        "duration_ms",
        "transcript",
    )
    for index, (expected, actual) in enumerate(zip(pinned_entries, actual_entries)):
        for field in fields:
            if expected.get(field) != actual.get(field):
                problems.append(
                    f"recording {index} field {field}: snapshot {expected.get(field)!r} "
                    f"!= fetched {actual.get(field)!r}"
                )
    if problems:
        raise FetchError(
            "fetched corpus does not match pinned snapshot "
            f"{pinned_path}: " + "; ".join(problems[:8])
        )


def write_attribution(out_dir: Path, metadata: dict, source_files: dict, recordings: list[dict]):
    dataset_entry = {
        "id": DATASET,
        "revision": REVISION,
        "homepage": HOMEPAGE,
        "paper_url": PAPER_URL,
        "license": LICENSE_LABEL,
        "license_id": LICENSE_ID,
        "license_url": LICENSE_URL,
        "citation": CITATION,
        "private": metadata.get("private"),
        "gated": metadata.get("gated"),
    }
    attribution = {
        "schema_version": 1,
        "dataset": dataset_entry,
        "source_files": source_files,
        "recordings": [
            {
                "recording_id": item["recording_id"],
                "language": item["language"],
                "source_file": item["source_file"],
                "source_member": item["source_member"],
                "source_audio_sha256": item["source_audio_sha256"],
                "canonical_audio_path": f"sessions/{item['recording_id']}.wav",
                "canonical_audio_sha256": item["audio_sha256"],
                "duration_ms": item["duration_ms"],
                "transcript": item["transcript"],
                "gender": item["gender"],
            }
            for item in recordings
        ],
    }
    (out_dir / "attribution.json").write_text(
        json.dumps(attribution, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )

    lines = [
        "# Public golden corpus attribution — Google FLEURS",
        "",
        "This directory or snapshot pins a small deterministic subset of the",
        "[Google FLEURS](https://huggingface.co/datasets/google/fleurs) public",
        "speech corpus, distributed under **CC BY 4.0**.",
        "",
        f"- Source: {HOMEPAGE}",
        f"- Pinned revision: `{REVISION}`",
        f"- License: {LICENSE_LABEL} ({LICENSE_URL})",
        f"- Paper: {PAPER_URL}",
        f"- Citation: {CITATION}",
        "",
        "FLEURS is read speech recorded by Google; it is not human-consented",
        "assistant conversation or Smart Turn EOT/barge-in evidence. Audio files",
        "are materialized by `scripts/fetch-public-golden.py` and are not",
        "committed to this repository.",
        "",
        "## Source files",
        "",
    ]
    for path, info in source_files.items():
        if info.get("sha256"):
            detail = f"SHA-256 `{info['sha256']}`"
        else:
            detail = info.get("note", "streamed subset")
        lines.append(f"- `{path}` — `{info['url']}` — {detail}")
    lines.extend(
        [
            "",
            "## Recordings",
            "",
            "| Recording | Language | Source audio | Duration (ms) | Canonical SHA-256 | Transcript |",
            "|---|---|---|---|---|---|",
        ]
    )
    for item in recordings:
        transcript = item["transcript"].replace("|", "\\|").replace("\n", " ")
        lines.append(
            f"| `{item['recording_id']}` | {item['language']} | "
            f"`{item['source_file']}` | {item['duration_ms']} | "
            f"`{item['audio_sha256']}` | {transcript} |"
        )
    lines.append("")
    (out_dir / "ATTRIBUTION.md").write_text("\n".join(lines), encoding="utf-8")


def main() -> int:
    project_root = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--out",
        default=str(project_root / "target" / "public-golden" / "fleurs"),
        help="materialized golden corpus directory (default: target/public-golden/fleurs)",
    )
    parser.add_argument(
        "--snapshot-dir",
        default=None,
        help="also write a committed metadata snapshot without audio to this directory",
    )
    parser.add_argument(
        "--pinned-manifest",
        default=str(
            project_root
            / "crates"
            / "seneschal-eot"
            / "fixtures"
            / "golden-public"
            / "golden.json"
        ),
        help="committed manifest whose hashes/transcripts are checked when it exists",
    )
    parser.add_argument(
        "--skip-pinned-check",
        action="store_true",
        help="do not compare fetched recordings against --pinned-manifest",
    )
    args = parser.parse_args()

    out_dir = Path(args.out)
    metadata, readme_url = verify_license_and_revision()
    source_files = {
        "README.md": {
            "url": readme_url,
            "sha256": README_SHA256,
        }
    }
    recordings: list[dict] = []
    for language, config, tsv_sha, archive_path in CONFIGS:
        tsv_url = f"{HOMEPAGE}/resolve/{REVISION}/data/{config}/test.tsv"
        source_files[f"data/{config}/test.tsv"] = {
            "url": tsv_url,
            "sha256": tsv_sha,
        }
        source_files[archive_path] = {
            "url": f"{HOMEPAGE}/resolve/{REVISION}/{archive_path}",
            "sha256": None,
            "note": "streamed subset; individual source WAV SHA-256 hashes in recordings",
        }
        tsv = load_tsv(config, tsv_sha)
        recordings.extend(
            stream_selected_recordings(
                language, config, tsv, RECORDINGS_PER_LANGUAGE
            )
        )

    manifest = build_manifest(recordings, OUTPUT_STORAGE_POLICY, include_audio_path=True)
    pinned_path = Path(args.pinned_manifest)
    if not args.skip_pinned_check and pinned_path.exists():
        check_pinned_manifest(manifest, pinned_path)
        # Carry pinned real model hypotheses from the committed metadata snapshot
        # into the materialized manifest so reports score real outputs without
        # regenerating them from the network/private artifacts.
        pinned = json.loads(pinned_path.read_text(encoding="utf-8"))
        by_id = {r["recording_id"]: r for r in pinned.get("recordings", [])}
        for recording in manifest["recordings"]:
            pinned_recording = by_id.get(recording["recording_id"], {})
            if pinned_recording.get("hypotheses"):
                recording["hypotheses"] = pinned_recording["hypotheses"]
        print(f"Pinned snapshot verified: {pinned_path}")

    (out_dir / "sessions").mkdir(parents=True, exist_ok=True)
    for item in recordings:
        (out_dir / "sessions" / f"{item['recording_id']}.wav").write_bytes(
            item["canonical_wav"]
        )
    (out_dir / "golden.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    write_attribution(out_dir, metadata, source_files, recordings)
    print(
        f"Materialized {len(recordings)} recordings in {out_dir} "
        f"({sum(len(item['canonical_wav']) for item in recordings)} canonical bytes)"
    )
    for item in recordings:
        print(
            f"  {item['recording_id']}: {item['duration_ms']} ms "
            f"sha256={item['audio_sha256']} source={item['source_file']}"
        )

    if args.snapshot_dir:
        snapshot_dir = Path(args.snapshot_dir)
        snapshot_dir.mkdir(parents=True, exist_ok=True)
        snapshot_manifest = build_manifest(
            recordings, SNAPSHOT_STORAGE_POLICY, include_audio_path=False
        )
        (snapshot_dir / "golden.json").write_text(
            json.dumps(snapshot_manifest, ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8",
        )
        write_attribution(snapshot_dir, metadata, source_files, recordings)
        print(f"Wrote metadata snapshot to {snapshot_dir}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except FetchError as error:
        print(f"fetch-public-golden: {error}", file=sys.stderr)
        raise SystemExit(1)
