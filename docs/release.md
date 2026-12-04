# Release Quarry

The [tagged release workflow](../.github/workflows/release.yml) builds and
verifies platform-specific VSIX packages before publishing them.

## First Linux release

[v0.1.1](https://github.com/rifkifajarramadhani/quarry/releases/tag/v0.1.1)
published `linux-x64`, `linux-arm64`, and `alpine-x64` on 2026-12-03 to the
[VS Code Marketplace](https://marketplace.visualstudio.com/items?itemName=quarry-dev.quarry-db)
and GitHub. For a Linux-only release, set the repository Actions variable
`QUARRY_LINUX_RELEASE_TAG` before pushing the tag. Keep the same value until
publication finishes, including any retries. The `quarry-dev` publisher uses
[Marketplace Trusted Publishing](https://code.visualstudio.com/api/working-with-extensions/publishing-extension#publish-with-github-actions-and-trusted-publishing)
for `release.yml` in the GitHub `release` environment. The VSIX includes Quarry's
[Apache-2.0 license](../LICENSE).

## Configure the full release

A new version with a different tag uses all seven targets, signs the macOS and
Windows sidecars, and publishes to both registries. The extension and workspace
versions must match the new tag.

- Own the matching namespace on Open VSX and sign its Publisher Agreement.
  Store an access token as `OVSX_BOOTSTRAP_PAT` in the `release` environment
  for the first Open VSX publication. Register Trusted Publishing for the
  same workflow and environment once the first version is active, then remove
  the bootstrap token.
  [Open VSX trusted publishing](https://github.com/eclipse-openvsx/openvsx/wiki/Trusted-Publishing)
- Store `APPLE_SIGNING_CERTIFICATE` (base64 P12), `APPLE_CERTIFICATE_PASSWORD`,
  and `APPLE_NOTARY_KEY` (base64 App Store Connect team API key) as repository
  Actions secrets so `release.yml` can pass them to the reusable build workflow.
  Set `APPLE_SIGNING_IDENTITY` to the Developer ID Application identity and
  set `APPLE_NOTARY_KEY_ID` and `APPLE_NOTARY_ISSUER_ID` as repository Actions
  variables. The sidecar is a standalone Mach-O inside a VSIX.
  Notarization publishes its ticket for Gatekeeper to retrieve.
  [Apple notarization workflow](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow/)
- Configure Azure Artifact Signing with an identity that has the Artifact
  Signing Certificate Profile Signer role. Set `AZURE_CLIENT_ID`,
  `AZURE_TENANT_ID`, `AZURE_SUBSCRIPTION_ID`, `AZURE_SIGNING_ENDPOINT`,
  `AZURE_SIGNING_ACCOUNT`, and `AZURE_SIGNING_PROFILE` as repository Actions
  variables. Scope the identity's GitHub federation to the repository's release tags.
  The signing job runs on Windows x64. The signed ARM64 package is tested on
  a native Windows ARM64 runner.
  [Microsoft Artifact Signing action](https://github.com/Azure/artifact-signing-action)

Protect release tags and restrict the `release` environment to those tags.
A stable tag such as `v1.2.3` must match the versions in `Cargo.toml` and
`extension/package.json`.

## Verify clean installations

The `release` environment requires reviewer approval. While the publish job is
waiting for approval, download the VSIX artifacts from the tagged build and
test those packages. Approve the job after the clean installs pass.

Use disposable machines or Windows and macOS VM snapshots that have never
run Quarry. Install a downloaded VSIX for the machine's architecture, connect
to a disposable SQLite database, and run a query through the editor.

- On Linux, confirm the extracted sidecar starts on the target distribution.
- On macOS, keep Gatekeeper enabled and use a download that retains quarantine
  metadata. Confirm that launching the sidecar through VS Code produces no
  Gatekeeper block. Verify the installed binary with `codesign --verify --strict`.
- On Windows, keep Defender and SmartScreen enabled. Verify the installed
  `dbcored.exe` with `Get-AuthenticodeSignature` and check that VS Code can
  start it. The default desktop allow-list path is
  `%USERPROFILE%\.vscode\extensions\quarry-dev.quarry-db-<version>-win32-<arch>\bin\dbcored.exe`.
  A custom extensions directory changes the prefix.

Record the tested versions, architectures, signature results, and editor
outcomes before closing the clean install gate.

## Recover a partial publication

The publish job stages the selected VSIX files and `SHA256SUMS` in a draft
GitHub Release. The configured registries receive those exact files. Each
Marketplace package gets up to three publish attempts when its OIDC token
exchange returns HTTP 429 or 5xx. An existing registry version fails the first
publication attempt.

After a publish job fails, rerun only the failed jobs with
`gh run rerun RUN_ID --failed`. GitHub uses the commit from the original run.
A retry verifies the staged checksums. If an upload fails, the job downloads
that exact platform and version from the registry and proceeds only if the
VSIX matches the staged file byte for byte. A mismatch or failed download
leaves the GitHub Release in draft. If the draft has an incomplete asset set,
complete the staged set from the same successful build before retrying.

After publication, confirm the version and all selected platform packages in
the configured registries and GitHub. Start the 30-day observation window when
the full version is available in both registries. Record the publication date,
release run, clean-machine results, and any data-loss or credential-leak
reports with the [Phase 2 exit gate](development-plan.md#phase-2-exit-gate).
