# Release Process

`.github/workflows/release.yml` runs on a `v*` tag. Its head comment says what it builds: `gardend` archives for Linux
and macOS, with the self-host UI and the local services packed in, `SHA256SUMS`, and the container image. Sophia.app is
built with `scripts/buildbox app` ([`shell/README.md`](../shell/README.md)).

### Cutting a release

1. Bump version in two places, all to the same value:
   - `package.json` → `version`
   - `src-tauri/Cargo.toml` → `[workspace.package]` `version` (the root package and every member crate that
     adopts it say `version.workspace = true`; the release workflow reads it with `cargo metadata`)
2. Update `CHANGELOG.md`: move `[Unreleased]` entries under a new
   `## [vX.Y.Z] — YYYY-MM-DD` heading.
3. Commit, tag, push:
   ```bash
   git commit -am "release: vX.Y.Z"
   git tag vX.Y.Z
   git push origin main --tags
   ```
4. Watch the release workflow in the Actions tab.
5. Download an archive, unpack it, run `gardend serve` on a fresh profile and open the page.

### Frontend source

`shrubbery-ui.lock.json` names the exact public Shrubbery revision a release packages; `scripts/resolve-shrubbery-lock.mjs`
reads it in the release workflow. Shrubbery is public, so no credential is involved. Move the lock on purpose whenever a
release should carry a newer UI.

## Open Items Before "v1"

- `package.json` is `private: true` and the Cargo crate has `publish = false`.
  Intentional for now; revisit when we want package-registry distribution.
- macOS Developer ID signing + Apple notarization.
- SBOM generation and reproducible-build notes.
- A smoke test that creates a graph, writes a document, restarts the app,
  and verifies document, workspace, RDF, search, and job state. Currently
  the only CI gate is `cargo test --lib`.
- Documented model-download behavior, cache locations, and offline
  packaging expectations.
- Local profile migration story (currently "reset/rebuild/import").

## Local Validation Gate

Before tagging, run the same checks CI runs (plus the parity inventory):

```bash
cargo fmt --all --check --manifest-path src-tauri/Cargo.toml
scripts/buildbox gate
pnpm parity:inventory
```

Live parity checks require a running gardend:

```bash
pnpm parity:loopback
pnpm parity:compare --include-mutations --include-mcp-fidelity --markdown
```
