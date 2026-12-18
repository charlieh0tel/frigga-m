# Releasing

A release is cut by pushing a `v*` tag.  The `build` workflow
(`.github/workflows/build.yml`, using the shared
`charlieh0tel/deb-workflows` `rust-build-exes.yml`) then:

1. Audits `Cargo.lock` against the RustSec advisory database.
2. Builds the `frigga` binary for x86_64 and aarch64 Linux, aarch64
   macOS and x86_64 Windows.
3. Creates a GitHub release with those binaries attached.

The release is only created if the builds pass and the audit does not
fail.  A tag with a hyphen (e.g. `v1.1.0-rc1`) makes a pre-release.

The web page in `docs/` is not part of a release: GitHub Pages
redeploys it on every push to `main`.

## Steps

1. Start from an up-to-date, clean `main`:

   ```sh
   git switch main
   git pull --ff-only
   git status
   ```

2. Pick the version following [SemVer](https://semver.org/).

3. Bump `version` in `Cargo.toml`, then rebuild so `Cargo.lock` picks
   it up:

   ```sh
   cargo build
   ```

4. Verify:

   ```sh
   cargo +nightly fmt --check
   cargo clippy --all-targets
   cargo test
   cargo audit
   ```

5. Commit, tag and push:

   ```sh
   git commit -m "Release X.Y.Z" Cargo.toml Cargo.lock
   git tag -a vX.Y.Z -m "frigga-m X.Y.Z"
   git push origin main
   git push origin vX.Y.Z
   ```

6. Watch the tag's run and confirm the release:

   ```sh
   gh run watch $(gh run list --branch vX.Y.Z --limit 1 --json databaseId -q '.[0].databaseId')
   gh release view vX.Y.Z
   ```

## Notes

- Never move or re-push a published tag.  If a release fails after the
  tag is pushed, fix the problem and release the next patch version.
