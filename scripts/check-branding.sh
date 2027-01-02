#!/usr/bin/env bash
# Guard public product surfaces against residual third-party brand/persona names
# and legacy `voicebot` artifact names.
#
# Explicitly excluded (kept intentionally):
#   - LICENSE-SENESCHAL.md and AGENTS.md: legal/trademark notices.
#   - CHANGELOG.md and task/QA archives: historical records.
#   - clients/*/.agents/** and .qwen/**: vendored/internal assistant artifacts.
set -euo pipefail
cd "$(dirname "$0")/.."

python3 - <<'PY'
import re
import subprocess
import sys

files = subprocess.check_output(["git", "ls-files", "-z"]).decode().split("\0")
files = [f for f in files if f]

excluded_prefixes = (
    ".opencode/tasks/",
    ".qwen/",
    "clients/seneschal-ios-companion/.agents/",
)
excluded_exact = {
    "LICENSE-SENESCHAL.md",
    "AGENTS.md",
    "CHANGELOG.md",
    "tasks/stt-audit-report-2026-08-25.md",
}

forbidden = re.compile(
    r"\b(jarvis|alfred|batman|bruce|wayne|tolkien|gondor|ithilien|cormallen|"
    r"mithril|narya|marvel|disney|hive)\b|"
    r"\b(tony\s+stark|iron\s+man)\b|"
    r"\b(jardis|yardis)\b",
    re.I,
)
legacy_voicebot = re.compile(r"voicebot", re.I)
repo_slug = re.compile(r"seneschal-voicebot", re.I)

violations = []
for f in files:
    if f in excluded_exact or f.startswith(excluded_prefixes):
        continue
    if f == "scripts/check-branding.sh":
        continue
    try:
        with open(f, "r", encoding="utf-8", errors="ignore") as fh:
            for lineno, line in enumerate(fh, 1):
                if forbidden.search(line):
                    violations.append((f, lineno, "forbidden brand/persona term", line.strip()))
                # Allow the canonical repository slug, but not raw `voicebot`.
                if legacy_voicebot.search(repo_slug.sub("", line)):
                    violations.append((f, lineno, "legacy voicebot reference", line.strip()))
    except (IsADirectoryError, FileNotFoundError, PermissionError):
        continue

if violations:
    for f, lineno, why, line in violations:
        print(f"{f}:{lineno}: {why}: {line}")
    print(f"\n{len(violations)} branding guard violation(s)", file=sys.stderr)
    sys.exit(1)

print("Branding guard passed: no residual third-party brand/persona or legacy artifact names.")
PY
