# Release Signing & Provenance

Status of artifact signing/provenance for releases cut from this fork
(`tmartin2113/ironclaw`, cargo-dist 0.31.0, tags `ironclaw-v*`).

## What releases have today

- **SHA-256 checksums** — cargo-dist emits a `.sha256` file per artifact plus
  the aggregate `sha256.sum` in each GitHub Release.

## Configured but not yet wired

- **GitHub build provenance attestations** — `github-attestations = true` is
  set in `[workspace.metadata.dist]`, but the checked-in `release.yml` is
  hand-customized (`allow-dirty = ["ci"]`) and predates the flag: it has no
  `attest-build-provenance` step and no `id-token`/`attestations` permissions,
  so releases do **not** ship attestations yet. To wire it, either hand-add the
  attestation permissions + step to `release.yml` (a plain `dist generate`
  would clobber the custom `build-wasm-extensions`/registry jobs — diff and
  re-graft them if you regenerate), after which artifacts verify with
  `gh attestation verify <artifact> --repo tmartin2113/ironclaw` (gh ≥ 2.49).

## Deliberately NOT done yet

| Mechanism | Why deferred | What enabling would take |
|---|---|---|
| Windows Authenticode (MSI/EXE signing) | No code-signing certificate; SmartScreen warnings are tolerable for now | Buy an OV/EV code-signing cert (~$100–400/yr, EV needs hardware token or a cloud signer like Azure Trusted Signing), add the cert + password as repo secrets, add a signing step to the Windows build job |
| macOS notarization | No Apple Developer account; users can `xattr -d com.apple.quarantine` | Apple Developer Program ($99/yr), a Developer ID Application cert, `APPLE_ID`/app-specific password/team ID as repo secrets, `codesign` + `notarytool` steps (cargo-dist has hooks for this) |
| minisign / signify signatures | Attestations already give provenance; a repo-held private key adds a secret to protect for marginal gain | Generate a minisign keypair, commit the public key, store the private key as a repo secret, sign `sha256.sum` in a post-build step, document key rotation |

## Enabling Homebrew tap publishing later

The `homebrew` installer is configured (`tap = "tmartin2113/homebrew-ironclaw"`)
so the formula is *generated* as a release artifact, but `publish-jobs = []`
keeps CI from pushing it — that push needs a token the workflow doesn't have.
To turn it on:

1. Create the tap repo: `gh repo create tmartin2113/homebrew-ironclaw --public`
   (name must start with `homebrew-`; an empty repo is fine).
2. Create a fine-grained PAT with **Contents: read/write** on that one repo
   (classic PAT with `repo` scope also works).
3. Add it as an Actions secret on this repo:
   `gh secret set HOMEBREW_TAP_TOKEN --repo tmartin2113/ironclaw`.
4. Set `publish-jobs = ["homebrew"]` in `[workspace.metadata.dist]`, run
   `dist generate`, and commit both changes.

After the next `ironclaw-v*` tag, users can
`brew install tmartin2113/ironclaw/ironclaw`.
