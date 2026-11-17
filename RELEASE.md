# Releasing Chronon

GitHub releases use tags in the exact form `vX.Y.Z`. The project version is
defined in the root `Cargo.toml`; the Python distribution inherits it through
`crates/chronon-py/Cargo.toml`.

## Prepare the release

After dependency changes, review the licenses with [cargo-about](https://embarkstudios.github.io/cargo-about/):

```bash
cargo install cargo-about --version 0.9.3 --locked
make licenses
```

Install `cargo-about` once. The target fetches locked dependencies and writes
the review report to `target/licenses.json`.
`about.toml` selects the release targets and accepted licenses.
Use the report to update `LICENSES/dependencies.txt` and its Cargo.lock SHA-256.

Review any warnings. A license with no `source_path` can lack the upstream copyright notice.
Keep the full upstream notices and exact source links in the committed file.
Combine identical full texts, but retain each copyright notice and source reference.
The file also contains native-code notices for ring, Zstandard, and mimalloc.
Do not replace it with the raw report.

Keep the source versions in `THIRD_PARTY_NOTICES.txt` current.
Include source-access instructions for any new CDDL or MPL dependency.
After a release toolchain change, copy its `share/doc/rust/COPYRIGHT-library.html`
to `LICENSES/Rust-stdlib.html` from the sysroot that `rustc --print sysroot` reports.
Install the toolchain's `rust-docs` component if that file is absent.
Update the toolchain version in `THIRD_PARTY_NOTICES.txt`.
Review `LICENSES/musl.txt` when the static Linux toolchain changes.

For Python releases, inspect the final wheel after any auditwheel or delocate repair.
Check its `.dist-info/licenses/` files and `License-File` metadata against the committed notices.
Include notices for any shared library that the repair tool adds.
Build a wheel from the source archive to check that its license files remain available.
Use notices from the wheel's Rust toolchain if it differs from the CLI release toolchain.

1. Set `workspace.package.version` in `Cargo.toml` to `X.Y.Z` and update
   `Cargo.lock` if Cargo changes it.
2. Move the release notes out of `Unreleased` into a section named:

   ```text
   ## X.Y.Z - YYYY-MM-DD
   ```

   Write every changelog entry for users. Describe changes to capabilities,
   behavior, compatibility, or performance. Include relevant commands and
   platform limits. Omit internal refactors and development work without a
   direct user effect.

3. Run the local checks:

   ```bash
   python3 scripts/release_contract.py --tag dry-run
   cargo build --release --locked --bin chronon
   CHRONON_TEST_PYTHON="$(command -v python3)" cargo test --workspace --locked
   dist generate --check
   dist plan --tag=vX.Y.Z --output-format=json --no-local-paths \
     >/tmp/chronon-dist-plan.json
   ```

## Rehearse on GitHub

Push the candidate commit to a branch beginning with `release-ci-test/`. The
release workflow will build and verify every platform without creating a tag or
GitHub release.

Rehearsals also build a non-PGO baseline with the same release toolchain and
cargo-dist settings. The performance comparison extracts both binaries from
their archives. It uses five alternating pairs on workloads outside the PGO
training set. It measures maximum sample rates, profiler CPU cost at a requested
1,000 Hz, achieved capture rates, and replay CPU time. The Python workload's CPU
time is excluded. Replay reads the same input for both builds and requires
identical output bytes.

Read the job summaries and the `release-performance-<target>` artifacts.
They include the archive and binary hashes, raw measurements, paired changes,
and the range across pairs. Review timing changes for noise before treating
small differences as regressions. Failed commands, empty captures, and unequal
replay outputs fail the rehearsal. Production release runs skip the baseline
build and performance comparison.

Inspect the `release-assets` workflow artifact before merging. The rehearsal
must succeed for all five targets:

- `aarch64-apple-darwin`
- `aarch64-unknown-linux-gnu`
- `aarch64-unknown-linux-musl`
- `x86_64-unknown-linux-gnu`
- `x86_64-unknown-linux-musl`

## Profile-guided optimization

Each target builds an instrumented binary, trains it on its native runner, then
rebuilds the release archive with the resulting PGO profile. Both passes use
cargo-dist, the `dist` Cargo profile, and cargo-auditable. The profile is generated
from the release source with the pinned Rust toolchain and its `llvm-profdata`.
Training uses Python 3.15 and requires observed frame-cache reuse.

Training covers shallow, deep, and changing Python stacks; multiple threads;
cached and uncached sampling; blocking, CPU, GIL, and wall modes; hybrid and
native-only stacks; fixed and maximum rates; and all local output formats.
Compressed and uncompressed binary captures are replayed into every local
format and merged. Pyroscope uploads go to a temporary local HTTP receiver.
A failed capture, empty sample set, failed replay, or invalid PGO profile stops
the build. Training summaries and logs are saved in the
`release-pgo-<target>` workflow artifacts.

To run the same build locally, install the release tools, the target's build
dependencies, Python 3.15 or newer, and `llvm-tools-preview` for the active Rust
toolchain. Then run, for example:

```bash
scripts/build_release_pgo.sh x86_64-unknown-linux-gnu --output-format=json \
  >local-manifest.json
```

Set `PGO_PYTHON` to select a Python executable. On macOS, first run
`scripts/codesign_macos_python.sh` for that Python with `RUNNER_TEMP` set to a
temporary directory. Training uses passwordless sudo there, as the test jobs do.
Profiles, logs, and instrumented Cargo builds stay under `target/release-pgo/`.
Cargo-dist replaces the archives in `target/distrib/` during the final pass.
Use them only after the script succeeds. Ordinary `cargo build --release`
builds do not use PGO.

## Publish

1. Merge the release commit into `main` and wait for normal CI to pass.
2. Open **Actions**, select **Release**, and click **Run workflow**.
3. Select the `main` branch and enter the exact tag `vX.Y.Z`.
4. Run the workflow and wait for every build and validation job to succeed.

The final job creates the tag and publishes the immutable GitHub release only
after all assets have been assembled and revalidated.

## Verify

```bash
gh release view vX.Y.Z --repo hudson-trading/chronon \
  --json tagName,targetCommitish,isDraft,isImmutable,url
gh release verify vX.Y.Z --repo hudson-trading/chronon
```

Confirm that:

- the tag points to the intended commit on `main`;
- `isDraft` is `false` and `isImmutable` is `true`;
- the release attestation verifies;
- all five platform archives and their `.sha256` files are present;
- `sha256.sum`, `source.tar.gz`, `source.tar.gz.sha256`,
  `dist-manifest.json`, and `chronon.cdx.xml` are present.

## Publication scope

The GitHub workflow publishes downloadable release assets only. It does not
publish to PyPI or crates.io.

If a build or validation job fails, fix the cause and rerun before publication.
Published immutable releases and their tags or assets cannot be replaced; use a
new version for any correction after publication.
