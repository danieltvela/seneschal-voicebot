# Branding, distribution naming, and trademark research (issue #61)

**Status:** product-surface cleanup and rename implemented; formal legal review is
still required before commercial/App Store publication.
**Date of public research snapshot:** 2027-01-02.
**See also:** [`BRAND.md`](../BRAND.md), [`LICENSE`](../LICENSE).

> This document is an engineering decision record and a record of public web /
> RDAP research. It is **not** legal advice, a trademark clearance opinion, or
> a claim that the `Seneschal` name is available or registrable.

## 1. Product naming decisions

The canonical product name is **Seneschal**; the repository slug remains
`danieltvela/seneschal-voicebot` (existing clone and release URLs) unless the
maintainer chooses to rename it later with redirects.

| Surface | Decision |
|---------|----------|
| CLI binary | `seneschal` (already renamed in #129) |
| CLI release assets | `seneschal-<target-triple>.tar.gz` and `.sha256` |
| Installer (`install.sh`) | Downloads `seneschal-<arch>-<platform>.tar.gz` |
| Release workflow | Packages, uploads, and publishes `seneschal-*` CLI artifacts |
| Installer smoke test | Fixture is `seneschal-stub.tar.gz`; mock matches `seneschal-*.tar.gz` |
| Desktop app | Product name `Seneschal`, identifier `org.veladan.seneschal` |
| iOS companion directory/targets | `clients/seneschal-ios-companion/`, `seneschal-ios-companion`, `seneschal-ios-companionTests`, `seneschal-ios-companionUITests` |
| watchOS companion target | `seneschal-watchos-companion` (`seneschal-watchos-companion Watch App`) |
| iOS/watchOS bundle IDs | `org.veladan.seneschal-ios-companion` (+ `.Tests`, `.UITests`, `.watchkitapp` as applicable) |
| Xcode project/scheme | `seneschal-ios-companion.xcodeproj`, scheme `seneschal-watchos-companion` |
| Visible iOS/watchOS name | `CFBundleDisplayName = Seneschal` |
| iOS permission strings | “Seneschal discovers assistants on your local network…” and “Seneschal needs microphone access…” |
| App Swift symbols / temp files / log subsystems | `seneschal` namespace |
| User-facing documentation and `seneschal_help` guide | Product name **Seneschal** throughout |

### App Store / iOS release gate

No App Store upload is approved by this issue. Before upload, a human must
verify in App Store Connect that the new bundle identifiers are available, that
the provisioning profiles/capabilities match `org.veladan.seneschal-ios-companion*`,
that privacy nutrition labels and microphone/local-network purpose strings are
accurate, and that the legal/brand sign-off below is complete.

## 2. Third-party brand and persona cleanup

- Removed references to a former entertainment-franchise trademark from the
  README, website pages, installer examples, bundled sample prompts, benchmark
  prompts, tests, docs, and assets. The legal notice remains in
  `LICENSE`; the maintainer agent instruction remains in
  `AGENTS.md`.
- Removed fictional-butler/comic-hero persona descriptions from the generated
  installer prompt, `seneschal.{dev,pro}.toml`, benchmark scripts,
  prompt-evaluator fixtures, docs, and tests. The default persona is now
  described generically as a professional, dry-humoured butler.
- Removed fantasy-literature place/palette names from the brand guide, logo
  SVG metadata, website palette prototype, and attribution notes.
- Replaced former wake-word/persona examples in docs, config examples and tests
  with neutral examples (`Seneschal`, `senescal`, `mayordomo`).
- **Hermes/OpenCode/pi**: kept only as names of external agent harnesses in
  integration code, configuration, tests, and specialist documentation. They
  are interoperability targets, not the Seneschal product persona.
- Legacy artifact name: remaining occurrences are limited to the repository
  slug `seneschal-voicebot` and historical changelog/task archives, which are
  not public product strings or shipped artifacts.

## 3. Logo and license decision

- The existing SVG banner artwork is published under **CC BY 4.0** with
  attribution to the Seneschal project (see `BRAND.md`). CC BY 4.0 permits
  commercial reuse with attribution, so this artwork **cannot be reserved as an
  exclusive commercial brand asset**.
- Decision: keep the existing open artwork under CC BY 4.0 and do **not** claim
  exclusivity in it. The `Seneschal` name/wordmark remains the project
  identity, but the project does not claim registered-trademark rights.
- If a commercial product or App Store listing needs an exclusive icon/logo,
  commission a distinct new mark and clear it legally before launch. Do not use
  the current CC BY 4.0 artwork as the basis of an exclusivity claim.
- The project code remains under the terms in `LICENSE` (MIT with
  the stated commercialization restrictions).

## 4. Trademark availability research (public, non-legal)

Public web searches on 2027-01-02 found multiple uses/filings that make
`Seneschal` a **crowded** name in software/technology contexts:

| Finding | Details |
|---------|---------|
| USPTO application **SENESCHAL: AI HOME MANAGEMENT** (Serial 98884956, CirroSilicon Solutions LLC) | Filed 2024-12-04; International Classes 009 and 042; status listed as a new/active application in public trademark indexes. |
| USPTO application **SENESCHAL** (Serial 50192456, Seneschal HQ LLC) | Filed 2026-10-30; International Class 042 (SaaS for CRM/transaction/real-estate management); new application filed in public indexes. |
| Other public products/services | `seneschal.run` (AI pipeline orchestrator), `seneschal.eshtech.dev` (desktop/Telegram/voice assistant), `seneschal-app/seneschal` on GitHub (macOS Home Assistant voice assistant), `seneschalhq.com` (real-estate software), `seneschal.biz`, `seneschal.ru`. |

Public search results did not establish that any of these filings are
registered, opposed, abandoned, or owned by the same party, and I did not
perform a paid/comprehensive search of USPTO, EUIPO, UKIPO or other registries.
**Assessment: the name is not clear; do not claim trademark availability or
exclusivity.** A formal availability search and registrability/conflict opinion
by a qualified trademark attorney in the intended markets (at minimum US + EU,
classes 9 and 42, plus any commercial distribution countries) is a required
human/legal blocker before paid distribution or App Store submission.

### Remaining human blockers

1. Formal trademark clearance/registrability opinion and filing decision
   (attorney action; not performed here).
2. Legal/brand sign-off on the final name, logo licensing model, and any
   App Store/commercial metadata.
3. App Store Connect bundle-ID reservation, signing/provisioning verification,
   privacy-label review, and explicit approval to upload.
4. Confirmation of whether the maintainer wants to rename the GitHub repository
   slug or keep `seneschal-voicebot` with release-URL continuity.

## 5. Domain strategy

Public RDAP snapshot on 2027-01-02 (availability can change at any time and must
be rechecked at a registrar):

| Domain | RDAP result observed |
|--------|----------------------|
| `seneschal.com` | Registered (registration date 1995-08-10) |
| `seneschal.dev` | Registered (registration date 2025-12-01) |
| `seneschal.ai` | Registered (registration date 2025-09-24) |
| `seneschal.app` | Registered (registration date 2025-07-31) |
| `seneschal.io` | RDAP service not available from the IANA bootstrap lookup; status unverified |
| `seneschal.veladan.org` | Existing project site indexed by search; RDAP lookup returned an HTTP error, not a registration determination |

**Decision:** keep the existing project-owned site (`seneschal.veladan.org`)
and the GitHub repository as canonical web surfaces. Do not make commercial
distribution dependent on acquiring `seneschal.com`/`.ai`/`.dev`/`.app`; if a
dedicated domain is needed later, prefer a project-qualified name (e.g.
`seneschal-voicebot.*` / `seneschal.veladan.org` subpaths) or acquire/transfer
only after legal sign-off. No domain purchase or transfer was performed here.

## 6. Trademark classes and the exact human input needed

The issue text refers to **classes 9 and 42** (not class 8). Trademark offices
use the international **Nice Classification** of goods and services:

| Class | Covers | Relevance to Seneschal |
|---|---|---|
| **8** | Hand tools, cutlery, implements | Not relevant to voice software/SaaS; a search here is generally unnecessary |
| **9** | Computers, software recorded on media, downloadable software, audio/video devices, peripherals | Core class for the Seneschal desktop/CLI binary and downloadable app |
| **42** | Software design and development, SaaS/PaaS, hosting, cloud services, technical consulting | Core class for hosted/API/SaaS Seneschal or managed support offerings |

### What a human/attorney must do

1. **Choose the commercial/legal entity and markets.** The applicant/owner
   (individual vs company) and jurisdictions (at minimum US and EU, plus any
   country where the paid product will be sold or hosted) determine the search
   scope and filing cost.
2. **Commission a professional clearance search** in the chosen registries
   (e.g. USPTO, EUIPO, WIPO/UKIPO as applicable) for `SENESCHAL` and confusingly
   similar marks in classes **9 and 42** (and any additional class actually used,
   e.g. class 35/38 for marketplace/telecom if offered). Automated/public
   web search is not a clearance opinion; it does not reliably reveal pending
   applications, common-law rights, oppositions, or confusing similarity.
3. **Get a registrability/conflict opinion.** An attorney should assess the
   crowded results already documented in section 4 (including the SENESCHAL
   filings in classes 9/42), advise on distinctiveness/descriptive risk, and
   recommend whether to file, amend the goods/services description, license a
   third-party mark, or rename before commercial launch.
4. **Decide the filing strategy and budget.** If filing, the attorney drafts
   the goods/services wording (class 9 downloadable software; class 42 SaaS and
   software development), handles office actions/oppositions, and records
   ownership. The project currently claims no registered trademark.
5. **Sign off branding and licensing.** A human must approve the final product
   name, logo/CC BY 4.0 icon strategy, the commercial license terms, and any
   App Store/website metadata. The logo remains CC BY 4.0 and is not an
   exclusive brand asset; a distinct commissioned icon may be needed.
6. **Reserve and review App Store/TestFlight metadata** (bundle ID
   `org.veladan.seneschal-ios-companion*`, privacy labels, microphone/local
   network purpose strings) before any upload, and confirm whether to rename the
   GitHub repository slug while preserving release/download redirects.
7. **Approve the paid launch.** No paid launch/App Store sale should occur
   before the clearance/opinion and legal/brand sign-off are recorded.

**Why this cannot be closed by an AI agent:** trademark clearance and filing
are legal acts with personal/entity liability, require a qualified attorney in
each relevant jurisdiction, and depend on product/market/budget decisions only
the owner can make. The AI can keep the public surfaces clean and implement the
engineering side; it cannot provide legal clearance, sign as applicant, or
approve commercial distribution on the owner's behalf.
