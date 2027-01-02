# Commercial licensing and contributor-rights record (issue #56)

**Decision:** Seneschal is free for personal, educational, research, and other
non-commercial use under the O'Saasy-inspired license in [`LICENSE`](../LICENSE).
Commercial use requires a separate written commercial agreement negotiated with
the copyright holder; see [`COMMERCIAL-LICENSE.md`](../COMMERCIAL-LICENSE.md).

**Owner direction recorded 2027-01-02:** free for personal purpose, requires
negotiation for commercial use, similar to the O'Saasy License
(https://osaasy.dev/).

## Model chosen

| Use | License grant |
|-----|---------------|
| Personal, educational, research, non-commercial use | Free under `LICENSE` |
| Modifications / forks for non-commercial use | Allowed with attribution and change notice |
| Commercial product, paid service, SaaS/cloud hosting, production business use | Separate negotiated written commercial license |
| Competing model training/distillation | Not granted without written permission |
| Seneschal name, wordmark, logos | No trademark rights licensed; truthful attribution only |

O'Saasy itself is an MIT-like license that reserves competing SaaS
hosting. Seneschal uses the same permissive spirit but follows the owner's
explicit direction that **any** commercial use requires negotiation, making the
grant narrower than O'Saasy for commercial use while keeping personal use free.

## Consistency changes

- `LICENSE` is the single license text for the project; the legacy
  `LICENSE-SENESCHAL.md` was removed to eliminate contradictory MIT/open-source
  claims.
- `COMMERCIAL-LICENSE.md` is the commercial-license summary/EULA term sheet.
- `CLA.md` documents the DCO 1.1 sign-off and the contributor license grant
  needed for commercial sublicensing.
- `README.md`, website pages, `BRAND.md`, `CONSTITUTION.md`, and user docs no
  longer describe the code as MIT open-source.
- All workspace, desktop, and crate Cargo manifests declare
  `license = "LicenseRef-Seneschal-1.0"`; no crate declares `MIT`.
- Third-party model/dependency compatibility is tracked in
  [`licenses/third-party.json`](../licenses/third-party.json) and enforced by
  `scripts/check-licenses.py` / `make license-check`.

## Contributor rights

- Contributions require DCO sign-off (`git commit -s`) and the contribution
  license grant in [`CLA.md`](../CLA.md).
- Maintainer retains the right to distribute accepted contributions under the
  current license and under negotiated commercial licenses.
- Trademark/logo ownership remains with the project owner; no contributor or
  licensee receives trademark rights by contributing or using the code.
- External contributions that cannot grant compatible rights must be rejected
  before merge.

## Legal sign-off and status

- **Product/license decision:** approved by the repository owner through the
  issue #56 instruction on 2027-01-02.
- **Documentation/consistency:** implemented in the repository and covered by
  `scripts/check-branding.sh` and `scripts/check-licenses.py`.
- **Caveat:** this record is not legal advice. A qualified attorney should
  review the final `COMMERCIAL-LICENSE.md` before signing a large commercial
  agreement or enforcing the license in a dispute; that review is recommended
  operational diligence, not an open product blocker for the owner-approved
  model.

## No paid launch before blockers

As stated in the roadmap, no paid launch occurs before the commercial-license
model and third-party license audit are closed. The audit status and any
excluded non-commercial assets are tracked in
[`licenses/third-party.json`](../licenses/third-party.json).
