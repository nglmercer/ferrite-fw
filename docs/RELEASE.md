# Release packaging

Ferrite release artifacts are single-executable packages built by
`.github/workflows/release.yml` for:

- `x86_64-unknown-linux-musl` (statically linked tar.gz)
- `x86_64-pc-windows-msvc` (zip)
- `aarch64-apple-darwin` (tar.gz)

Each matrix job builds `ferrite-cli` in release mode with the `rquickjs` feature,
copies only the executable into the archive, strips the copy when a platform
`strip` tool is available, and smoke-tests the exact staged executable with an
empty `PATH`, including vanilla TypeScript build verification in CI, before archiving it. The output beside every archive is:

- `<name>.SHA256SUMS` for the archive
- `<name>.metadata.json` with target, size, feature, source-revision, host and
  digest provenance
- a GitHub build-provenance attestation produced by the workflow

Tag pushes matching `v*` publish the collected files to a GitHub release. Tag
versions are passed to the packager, so a tag whose version does not match the
`ferrite --version` smoke output fails before publication.

## Local packaging

```bash
cargo build --locked --release --package ferrite-cli --features rquickjs
python scripts/package_release.py \
  --binary target/release/ferrite \
  --target "$(rustc -vV | sed -n 's/^host: //p')" \
  --source-revision "$(git rev-parse HEAD)" \
  --features rquickjs \
  --output dist-release \
  --strip
```

The archive is deterministic for unchanged input bytes, so rebuilds can compare
artifact digests directly. The Linux x86_64 artifact is a statically linked musl
executable. Package platform selection detects the host libc from system executable
interpreters rather than the Ferrite binary's own compile-time libc, so the musl
CLI can install glibc-compatible packages when running on a glibc host. Additional
architecture matrices are separate certification work, not implied by this path.
