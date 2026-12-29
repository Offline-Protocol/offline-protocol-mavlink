# Release checklist (internal)

op-mavlink is public: tags and GitHub Releases in this repository, and the
crate `offline-protocol-mavlink` on crates.io. The legal review (export
control notifications, licensing, trademark use), founder approval and the
first public release were completed in December 2026. This file is not
shipped in the release archives or Debian packages.

## Every release

1. `main` is green in the `ci` workflow, on the commit to be tagged.
2. `CHANGELOG.md` has a section for the version, and `Cargo.toml` and
   `Cargo.lock` carry the same version.
3. Check the README release badge, download links, `cargo install` line and
   package examples against this release. Confirm that "What is tested" and
   "Not yet tested" match what CI runs today.
4. Tag `vX.Y.Z` on `main` and push the tag. The `release` workflow builds
   the x86_64, arm64 and armv7 tarballs and Debian packages, checks that
   this checklist is not in them, installs the amd64 package and starts the
   service, installs the arm64 and armhf packages in emulated Debian
   containers, then creates the GitHub Release with notes from the
   changelog and a `SHA256SUMS` file.
5. Download one artifact from the release, without signing in, and check
   its checksum.
6. Publish to crates.io: run the `publish-crates` workflow with the tag
   (`gh workflow run publish-crates.yml -f tag=vX.Y.Z`). It needs
   `CARGO_REGISTRY_TOKEN` in the `crates-io` environment; the token
   expires, so check it before the release. Then check
   `cargo install offline-protocol-mavlink --version X.Y.Z --locked`.
7. Update the version wherever it is published: the Offline Protocol CLI
   registry (`crates/offline-registry/registry/packages/offline-protocol-mavlink.json`
   and its tests), the docs page `integrations/mavlink`, and the website
   (`public/llms.txt`, the developers page and the Learning Center).
8. Announce only what the README lists under "What is tested".

## Not yet set up

- An apt repository for the Debian packages (they are attached to each
  GitHub Release).
- A container image.
