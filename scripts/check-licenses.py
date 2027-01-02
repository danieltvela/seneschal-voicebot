#!/usr/bin/env python3
"""Deterministic third-party license audit gate (issue #57).

Checks:
1. `licenses/third-party.json` is complete and explicitly marks every
   non-commercial entry as excluded from commercial release artifacts.
2. Non-commercial models are not enabled in `Cargo.toml` full/release/installer
   defaults.
3. Static GPL/LGPL native dependencies (espeak-rs, mp3lame) are absent from the
   workspace dependency graph; eSpeak NG is invoked as a separate process.
4. Transitive Rust crate licenses in `cargo metadata` are all in the approved
   permissive/weak-copyleft allowlist (excluding the project's own LicenseRef).
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "licenses" / "third-party.json"

ALLOWED_LICENSES = {
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "BSL-1.0",
    "CC0-1.0",
    "CDLA-Permissive-2.0",
    "ISC",
    "LGPL-2.1-or-later",
    "MIT",
    "MPL-2.0",
    "Unlicense",
    "Unicode-3.0",
    "Unicode-DFS-2016",
    "WTFPL",
    "Zlib",
}
FORBIDDEN_LICENSES = {
    "AGPL-3.0-only",
    "AGPL-3.0-or-later",
    "GPL-2.0-only",
    "GPL-2.0-or-later",
    "GPL-3.0-only",
    "GPL-3.0-or-later",
    "CC-BY-NC-4.0",
    "CC-BY-NC-SA-4.0",
    "LicenseRef-Proprietary",
}


def fail(message: str) -> None:
    print(f"[FAIL] {message}", file=sys.stderr)
    sys.exit(1)


def parse_expression(expr: str) -> list[list[str]]:
    """Return DNF-ish alternatives: outer list of OR branches, inner AND terms."""
    expr = expr.strip()
    if not expr:
        return [["NONE"]]
    expr = expr.replace("(", " ").replace(")", " ")
    # SPDX legacy slash syntax in older crates means OR.
    expr = expr.replace("/", " OR ")
    branches = re.split(r"\s+OR\s+", expr)
    result: list[list[str]] = []
    for branch in branches:
        terms = [t.strip() for t in re.split(r"\s+AND\s+", branch) if t.strip()]
        result.append(terms)
    return result


def license_allowed(expr: str) -> bool:
    if expr in ("LicenseRef-Seneschal-1.0", "permissive-only (checked by scripts/check-licenses.py)"):
        return True
    for branch in parse_expression(expr):
        if all(term in ALLOWED_LICENSES for term in branch):
            return True
        if any(term in FORBIDDEN_LICENSES for term in branch):
            continue
    return False


def main() -> int:
    manifest = json.loads(MANIFEST.read_text())
    if manifest.get("schema_version") != 1:
        fail("third-party manifest schema_version must be 1")
    required = {
        "id",
        "kind",
        "url",
        "spdx",
        "commercial_use",
        "hosting",
        "redistribution",
        "attribution",
        "excluded_from_commercial_release",
        "status",
    }
    ids = set()
    for entry in manifest.get("entries", []):
        missing = sorted(required - set(entry))
        if missing:
            fail(f"manifest entry missing fields {missing}: {entry.get('id')}")
        if entry["id"] in ids:
            fail(f"duplicate manifest id: {entry['id']}")
        ids.add(entry["id"])
        if entry["commercial_use"] is False and not entry["excluded_from_commercial_release"]:
            fail(f"non-commercial entry must be excluded from commercial release: {entry['id']}")
        if (
            entry["spdx"] in FORBIDDEN_LICENSES
            and not entry["excluded_from_commercial_release"]
            and entry.get("status") != "allowed_as_separate_process"
        ):
            fail(f"forbidden license not excluded: {entry['id']} ({entry['spdx']})")

    # Non-commercial Phonon must not be in full/release/installer defaults.
    cargo_toml = (ROOT / "Cargo.toml").read_text()
    full_line = next((l for l in cargo_toml.splitlines() if l.startswith("full = [")), "")
    if '"phonon"' in full_line:
        fail("phonon (CC BY-NC 4.0) must not be part of Cargo `full` feature")
    release = (ROOT / ".github" / "workflows" / "release.yml").read_text()
    if re.search(r"features\s+kokoro,phonon", release):
        fail("release.yml must not build Linux artifacts with phonon")
    installer = (ROOT / "install.sh").read_text()
    if '_PLATFORM_TTS_PROVIDERS="phonon' in installer:
        fail("installer default TTS providers must not include phonon")
    default_toml = (ROOT / "seneschal.default.toml").read_text()
    if "brave_public_search_enabled = true" in default_toml:
        fail("embedded default must not enable Brave HTML scraping")

    # Native static GPL/LGPL dependencies must be gone from patch and lockfile.
    patch_cargo = (ROOT / "patches" / "kokorox" / "Cargo.toml").read_text()
    for removed in ("espeak-rs", "mp3lame-encoder", "mp3lame-sys", "espeak-rs-sys"):
        if removed in patch_cargo:
            fail(f"kokorox still depends on incompatible native crate: {removed}")
    lock = (ROOT / "Cargo.lock").read_text()
    for removed in ('name = "espeak-rs"', 'name = "espeak-rs-sys"', 'name = "mp3lame-encoder"', 'name = "mp3lame-sys"'):
        if removed in lock:
            fail(f"Cargo.lock still contains incompatible native crate: {removed}")
    if "espeak_rs::" in (ROOT / "patches" / "kokorox" / "src" / "tts" / "phonemizer.rs").read_text():
        fail("kokorox still links espeak_rs")

    # Audit transitive crates from cargo metadata.
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1"],
        cwd=ROOT,
        text=True,
    )
    packages = json.loads(metadata)["packages"]
    bad = []
    for pkg in packages:
        license_expr = pkg.get("license") or "NONE"
        if license_expr == "LicenseRef-Seneschal-1.0":
            continue
        if not license_allowed(license_expr):
            bad.append(f"{pkg['name']} {pkg['version']}: {license_expr}")
    if bad:
        fail("unapproved crate licenses:\n  " + "\n  ".join(sorted(set(bad))))

    print(
        f"License audit passed: {len(packages)} crates checked, "
        f"{len(manifest['entries'])} third-party assets listed."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
