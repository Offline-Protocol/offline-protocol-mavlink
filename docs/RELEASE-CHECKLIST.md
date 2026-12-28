# Release checklist (internal)

op-mavlink is released only as tags and GitHub Releases inside this private
repository. Public distribution waits for the steps below. Do not publish to
crates.io, a package repository, a container registry or the Offline
Protocol website, CLI registry or docs until every item in "Before public
distribution" is done.

## Every release (private)

1. `main` is green in the `ci` workflow, on the commit to be tagged.
2. `CHANGELOG.md` has a section for the version, and `Cargo.toml` carries
   the same version.
3. Check the README release and SDK badges, download links and package
   examples against this release. Confirm that "What is tested" and
   "Not yet tested" match what CI runs today.
4. Tag `vX.Y.Z` on `main` and push the tag. The `release` workflow builds
   the x86_64, arm64 and armv7 tarballs and Debian packages, checks that
   this checklist is not in them, installs the amd64 package and starts the
   service, installs the arm64 and armhf packages in emulated Debian
   containers, then creates the GitHub Release with notes from the
   changelog and a `SHA256SUMS` file.
5. Download one artifact from the release and check its checksum.

## Before public distribution

1. **Legal review**, including:
   - Export control. MAVLink bridging for unmanned aircraft, combined with
     end-to-end encryption, may fall under export control regimes (for
     example the US EAR, including encryption items and items for unmanned
     aircraft, and EU dual-use rules). Counsel decides the classification,
     whether a notification or license is needed, and any destinations or
     parties that must be excluded, before anything is downloadable by the
     public. See also the SDK's `EXPORT.md`.
   - Licensing: AGPL-3.0-only notices, third-party notices for every bundled
     crate (generate with `cargo about` or `cargo deny`), and the
     commercial-license wording.
   - Trademark use of "MAVLink", "ArduPilot", "PX4", "QGroundControl" and
     "Mission Planner" in the docs.
2. **Founder approval** of the release, the README and the integration
   guide wording.
3. **Security review** of the allow-list defaults, the systemd hardening and
   the network exposure described in the README.
4. **Registry publishing steps** (only after 1 to 3):
   - Make the repository public, or mirror it to a public repository.
   - crates.io: set `publish = true` in `Cargo.toml`, check the package with
     `cargo package --list`, and publish with `cargo publish` from a clean
     checkout of the tag.
   - Debian packages: publish to the chosen apt repository, signed with the
     release key.
   - Container image, if wanted: build from the release binary and push to
     the chosen registry with provenance.
   - Add the bridge to the Offline Protocol CLI registry and docs.
5. Announce only what the README lists under "What is tested".
