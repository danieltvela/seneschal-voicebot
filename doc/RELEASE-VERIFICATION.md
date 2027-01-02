# Release package and updater verification guide (issue #55)

This guide explains how to create/configure the credentials, runners, and clean
target hardware needed to verify Seneschal release packages and the updater on
supported platforms. It is an operational runbook for the owner; it does not
contain secrets.

## 0. Current repository secret inventory (verified 2027-01-02)

The following GitHub Actions secrets are already configured in
`danieltvela/seneschal-voicebot` (names/timestamps only; values are never
printed by `gh secret list`):

| Secret | Updated |
|---|---|
| `APPLE_CERTIFICATE` | 2026-11-23 |
| `APPLE_CERTIFICATE_PASSWORD` | 2026-11-23 |
| `APPLE_ID` | 2026-11-23 |
| `APPLE_PASSWORD` | 2026-11-23 |
| `APPLE_SIGNING_IDENTITY` | 2026-11-23 |
| `APPLE_TEAM_ID` | 2026-11-23 |
| `KEYCHAIN_PASSWORD` | 2026-11-23 |
| `TAURI_SIGNING_PRIVATE_KEY` | 2026-11-23 |
| `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | 2026-11-23 |

These secrets were successfully used by the 2026-12-29 macOS release run:
the certificate imported into the CI keychain and notarization finished with
status **Accepted** (run 52554077923). Do **not** regenerate/rotate the Tauri
key unless intentionally rotating the updater. The steps below remain useful
for rotation/recovery, but creating these secrets is **not** an open blocker for
#55. Secret inventory does not include APNs keys, App Store Connect API keys,
iOS distribution provisioning profiles, or TestFlight tester/device data; #62
still needs those (and physical devices/testers).

## 1. Accounts and access checklist

| Requirement | Why | How to obtain/configure |
|---|---|---|
| GitHub repository admin | Configure Actions secrets, draft/publish releases, branch protection | Repository Settings → Collaborators/Teams; `gh auth status` must include `repo`/`workflow` |
| Apple Developer Program membership (paid) | Developer ID signing/notarization and TestFlight/App Store | enroll at https://developer.apple.com/programs/ with the legal entity/personal Apple ID; note Team ID |
| App Store Connect access | iOS/TestFlight app record, bundle IDs, metadata (if testing #62) | App Store Connect → Users and Access; use an App Store Connect API key or app-specific password |
| GitHub Actions macOS runner capacity | Build/sign/notarize both desktop targets | GitHub-hosted `macos-15-intel` is configured in `release.yml`; self-hosted macOS arm64 runner optional for faster/real-arm64 builds |
| Linux container/runner hosts | Clean Ubuntu 22.04/24.04, Debian 12 smoke tests | Docker/Podman hosts or GitHub `ubuntu-22.04`/`ubuntu-24.04` runners; rootless Docker is not sufficient for apt `.deb` tests |
| Clean target hardware | Real install/update/start tests | Fresh VMs/snapshots or dedicated machines for Ubuntu 22.04, Ubuntu 24.04, Debian 12, and an Apple Silicon Mac (plus an Intel Mac if Intel desktop packages are supported); do not reuse a dev workstation |
| Optional physical audio devices | Manual onboarding/audio smoke | Any working microphone/speaker or loopback; null audio is sufficient for headless config/Control smoke |

## 2. Tauri updater signing key (generate once, keep private)

The updater public key is committed in `desktop/src-tauri/tauri.conf.json`
(`plugins.updater.pubkey`). Generate a **new** minisign keypair only if you are
rotating the updater key; rotation invalidates updates for existing installs.

```sh
# Install the Tauri CLI matching the project (or use npx)
cargo install tauri-cli --version "^2" --locked
# Generate: writes private key + public key; protect both files
mkdir -p ~/.tauri && chmod 700 ~/.tauri
cargo tauri signer generate -w ~/.tauri/seneschal-updater.key
# Copy the public key into desktop/src-tauri/tauri.conf.json -> plugins.updater.pubkey
cat ~/.tauri/seneschal-updater.key.pub
```

Configure GitHub Actions secrets (never commit the private key):

```sh
# Private key content (or base64 if your workflow/provider expects it; release.yml
# passes TAURI_SIGNING_PRIVATE_KEY directly to tauri-action)
gh secret set TAURI_SIGNING_PRIVATE_KEY --repo danieltvela/seneschal-voicebot \
  < ~/.tauri/seneschal-updater.key
gh secret set TAURI_SIGNING_PRIVATE_KEY_PASSWORD --repo danieltvela/seneschal-voicebot \
  # enter the key password (empty is allowed if the key has none)
```

Local verification before tagging:

```sh
# Build release-shaped updater artifacts locally
cd desktop
export TAURI_SIGNING_PRIVATE_KEY="$HOME/.tauri/seneschal-updater.key"
export TAURI_SIGNING_PRIVATE_KEY_PASSWORD=''
npm run sidecar:build -- x86_64-unknown-linux-gnu
npm run tauri build -- --config src-tauri/tauri.release.conf.json
# Verify the produced manifest/signature against the committed public key and
# downloaded artifact using the Tauri/minisign verifier; corrupt a byte of the
# artifact and confirm verification fails.
```

## 3. Apple Developer ID certificate and notarization credentials

1. Sign in to https://developer.apple.com/account (Account holder/Admin).
2. **Certificates, Identifiers & Profiles → Certificates → +** → create
   **Developer ID Application** (for macOS distribution outside the App Store).
3. Download the `.cer`, import it into Keychain Access, and export the identity
   as a password-protected `.p12` (set an export password).
4. Base64-encode it without line breaks:

   ```sh
   base64 -i DeveloperIDApplication.p12 | tr -d '\n' > /tmp/apple_certificate.b64
   ```

5. For notarization, create an app-specific password at
   https://appleid.apple.com (Sign-In and Security → App-Specific Passwords),
   or use App Store Connect API key credentials if you adapt the workflow.
6. Set these repository secrets:

   ```sh
   gh secret set APPLE_CERTIFICATE --repo danieltvela/seneschal-voicebot \
     < /tmp/apple_certificate.b64
   gh secret set APPLE_CERTIFICATE_PASSWORD --repo danieltvela/seneschal-voicebot
   gh secret set APPLE_SIGNING_IDENTITY --repo danieltvela/seneschal-voicebot
   # e.g. "Developer ID Application: Your Name (TEAMID)" from security find-identity
   gh secret set APPLE_ID --repo danieltvela/seneschal-voicebot
   gh secret set APPLE_PASSWORD --repo danieltvela/seneschal-voicebot
   gh secret set APPLE_TEAM_ID --repo danieltvela/seneschal-voicebot
   gh secret set KEYCHAIN_PASSWORD --repo danieltvela/seneschal-voicebot
   ```

   `KEYCHAIN_PASSWORD` is any strong temporary password generated for the CI
   keychain (for example `openssl rand -base64 32`); it is not an Apple secret.
   Delete `/tmp/apple_certificate.b64` and keep the `.p12` offline/encrypted.

7. Check that signing works locally on a Mac:

   ```sh
   security find-identity -v -p codesigning
   codesign --verify --deep --strict --verbose=2 /Applications/Seneschal.app
   spctl --assess --type execute --verbose=4 /Applications/Seneschal.app
   ```

## 4. Hardware and clean target systems to prepare

Provision clean, reproducible targets (VM snapshots or fresh machines) with a
fresh user profile and no Rust/Node/previous Seneschal install:

| Target | Snapshot/base | What to verify |
|---|---|---|
| Ubuntu 22.04 x86_64 | clean cloud image / VM | `install.sh` CLI install with documented command, `seneschal --doctor`, `--help`, one mock/real turn; `.deb` via `sudo apt install ./Seneschal_*.deb`, launch desktop; AppImage sidecar run |
| Ubuntu 24.04 x86_64 | clean cloud image / VM | same as above; this matches the build host baseline but must not be the only target |
| Debian 12 x86_64 | clean cloud image / VM | `.deb` apt install, AppImage run, library compatibility (`ldd`), FUSE or extract-and-run |
| macOS Apple Silicon | fresh macOS VM/clean user or separate Mac | DMG install, Gatekeeper/notarization, CLI tarball install, onboarding with null/real audio, updater N-1→N |
| macOS Intel (if supported) | fresh Intel Mac/VM | DMG/desktop and updater check; CLI is documented as Apple Silicon-only because `parakeet`/ORT has no Intel macOS binaries |
| Hardware with/without AVX2 | VM CPU flag off or older CPU/VM | Confirm Linux binary behavior against the documented baseline; current release uses `target-cpu=x86-64-v3` and Ubuntu 24.04 GLIBC 2.39, so either enforce/document that baseline or rebuild on an older-compatible base |

For macOS clean-target testing you need a physical/virtual Mac with App Store
or Apple ID login only if you test notarization receipts/updater; no Apple
account is needed for an unsigned local test, but signed/notarized artifacts
must be tested on a machine that has never trusted the certificate.

## 5. Release dry-run and updater test procedure

1. **Static gate before tagging:**

   ```sh
   make qa
   (cd desktop && npm run check && npm test)
   cargo test --manifest-path desktop/src-tauri/Cargo.toml
   cargo test --manifest-path desktop/src-tauri/Cargo.toml --features full
   node scripts/check-release-version.mjs vX.Y.Z-rc.1
   bash scripts/protect-main.sh --check
   ```
2. **Create a prerelease tag from the candidate commit** (never reuse a
   published tag; delete/recreate draft releases only):

   ```sh
   git tag -a vX.Y.Z-rc.1 -m "Release verification candidate"
   git push origin vX.Y.Z-rc.1
   ```
3. **Watch `.github/workflows/release.yml`:** the `qa` job must be green before
   `prepare-release`, `build-cli-*`, `build-desktop`, `voice-quality`, and
   `release` proceed. Inspect the Actions logs for signing/notarization and
   `Verify bundles` failures.
4. **Verify the draft assets and signatures** in the draft GitHub release:

   - CLI tarballs `seneschal-aarch64-apple-darwin.tar.gz`,
     `seneschal-x86_64-unknown-linux-gnu.tar.gz` and `.sha256` present and match;
   - desktop DMG, `.deb`, `.AppImage`, `.app.tar.gz` and each `.sig` present;
   - `latest.json` has the platform keys actually produced by Tauri (including
     `linux-x86_64-deb` if Tauri emits it; remove unsupported keys from
     `scripts/verify-updater-manifest.mjs` only with evidence);
   - cryptographically verify every signature against the committed public key
     and downloaded artifact (`cargo tauri signer verify`/minisign), not merely
     non-empty string checks;
   - test **rejecting** a corrupted artifact and an incorrectly signed artifact
     (verify fails and the updater refuses to replace a working install);
   - record SHA-256/attestation/SBOM artifacts if generated by the workflow.
5. **Publish a candidate or keep draft**, then run clean-target tests above:
   install N-1, run onboarding/one turn, apply N update, verify version and
   data/config persistence, then repeat with corrupt/wrong-signature update and
   confirm the installed N-1 remains intact.
6. **Record evidence in issue #55**: workflow run URL, asset names + SHA-256,
   updater public key fingerprint, each target machine/OS snapshot, command
   outputs, and any known limitation (e.g. AVX2/GLIBC baseline, macOS Intel
   decision).
7. **Only then tag the final release** and repeat the same checks (promote the
   verified candidate or rerun the workflow and attach evidence).

## 6. Current unresolved verification blockers

- Signed macOS jobs need the Apple secrets above and a macOS runner; without
  them the workflow cannot prove notarization/Gatekeeper/updater behavior.
- Clean Ubuntu 22.04/24.04/Debian 12 and macOS target hardware must be
  provisioned and run manually or via CI; local build-host checks are not
  sufficient.
- Tauri's actual updater platform keys/signatures must be observed from a real
  run before deciding whether `linux-x86_64-deb` is guaranteed.
- Linux release currently builds with `x86-64-v3` and Ubuntu 24.04 GLIBC 2.39;
  verify on a non-AVX2/older-glibc host and decide the supported baseline (or
  rebuild on an older base / add runtime dispatch).
