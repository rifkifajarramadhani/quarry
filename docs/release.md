# Release Quarry

The [tagged release workflow](../.github/workflows/release.yml) builds seven
VSIX targets, signs the macOS and Windows sidecars, and runs the packaged
startup checks before publication. The public release and its 30-day observation
period are pending.

## Configure the publishers and signers

- Own the `quarry-dev` publisher on the VS Code Marketplace and the namespace
  on Open VSX, or update the publisher in the extension manifest to the
  registered name. Confirm the project's distribution license before publishing.
- Configure Marketplace Trusted Publishing for `release.yml` in the GitHub
  `release` environment. Open VSX requires its Publisher Agreement and an
  active extension version before setting up Trusted Publishing. For the first
  release, store a PAT as `OVSX_BOOTSTRAP_PAT` in the `release` environment.
  Register Trusted Publishing for the same workflow and environment once the
  first version is active, then remove the bootstrap token.
  [Marketplace publishing](https://code.visualstudio.com/api/working-with-extensions/publishing-extension#publish-with-github-actions-and-trusted-publishing)
  [Open VSX trusted publishing](https://github.com/eclipse-openvsx/openvsx/wiki/Trusted-Publishing)
- Store `APPLE_SIGNING_CERTIFICATE` (base64 P12), `APPLE_CERTIFICATE_PASSWORD`,
  and `APPLE_NOTARY_KEY` (base64 App Store Connect team API key) as Actions
  secrets. Set `APPLE_SIGNING_IDENTITY` to the Developer ID Application
  identity and set `APPLE_NOTARY_KEY_ID` and `APPLE_NOTARY_ISSUER_ID` as
  Actions variables. The sidecar is a standalone Mach-O inside a VSIX.
  Notarization publishes its ticket for Gatekeeper to retrieve.
  [Apple notarization workflow](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow/)
- Configure Azure Artifact Signing with an identity that has the Artifact
  Signing Certificate Profile Signer role. Set `AZURE_CLIENT_ID`,
  `AZURE_TENANT_ID`, `AZURE_SUBSCRIPTION_ID`, `AZURE_SIGNING_ENDPOINT`,
  `AZURE_SIGNING_ACCOUNT`, and `AZURE_SIGNING_PROFILE` as Actions variables.
  Scope the identity's GitHub federation to the repository's release tags.
  The signing job runs on Windows x64. The signed ARM64 package is tested on
  a native Windows ARM64 runner.
  [Microsoft Artifact Signing action](https://github.com/Azure/artifact-signing-action)

Protect release tags and restrict the `release` environment to those tags.
A stable tag such as `v1.2.3` must match the versions in `Cargo.toml` and
`extension/package.json`.

## Verify clean installations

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
  `%USERPROFILE%\.vscode\extensions\quarry-dev.quarry-<version>-win32-<arch>\bin\dbcored.exe`.
  A custom extensions directory changes the prefix.

Record the tested versions, architectures, signature results, and editor
outcomes before closing the clean install gate.

## Recover a partial publication

The publish job stages the seven VSIX files and `SHA256SUMS` in a draft
GitHub Release. Both registries receive those exact files. An existing
registry version fails the first publication attempt. A retry verifies the
staged checksums. If an upload fails, it downloads that exact platform and
version from the registry and proceeds only if the VSIX matches the staged
file byte for byte. A mismatch or failed download leaves the GitHub Release
in draft. If the draft has an incomplete asset set, complete the staged set
from the same successful build before retrying.

After publication, confirm the listing and platform packages in both
registries. Record the publication date. Phase 2 closes after 30 days
without any open data-loss or credential-leak bugs.
