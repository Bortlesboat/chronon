# Releasing Chronon

One release publishes `chronon-profiler` to PyPI and crates.io, plus the
standalone archives on GitHub. The command and Python import are `chronon`.
The wheel contains the native CLI, Python API, and Jupyter support.

## Account setup

Create GitHub environments named `pypi` and `crates-io` with deployment access
restricted to `main`. Keep the `release` environment for GitHub assets.

On PyPI, add a pending Trusted Publisher with these values:

| Field | Value |
| --- | --- |
| Project | `chronon-profiler` |
| Owner | `hudson-trading` |
| Repository | `chronon` |
| Workflow | `release.yml` |
| Environment | `pypi` |

The first crates.io release needs a token that permits new crate publication.
Set it as the repository secret `CARGO_REGISTRY_TOKEN`.
You can also use a secret in the `crates-io` environment.
After the first release, configure Trusted Publishing for every public crate.
Use owner `hudson-trading`, repository `chronon`, workflow `release.yml`, and
environment `crates-io`. Then remove the token secret.
The workflow uses OIDC when that secret is absent.

The public crates are `chronon-profiler`, `chronon-process`,
`chronon-native-engine`, `chronon-python-engine`, `chronon-suspend`,
`chronon-unwind`, `chronon-formats`, `chronon-model`, and `chronon-perf`.
`chronon-py`, `chronon-test-support`, and the query prototype remain private.

## License inventory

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

## Prepare and rehearse

1. Set `workspace.package.version` and the internal dependency versions in the Cargo manifests to `X.Y.Z`.
2. Update `Cargo.lock` with Cargo.
3. Move the release notes to a `## X.Y.Z - YYYY-MM-DD` section in `CHANGELOG.md`.

   Write every changelog entry for users. Describe changes to capabilities,
   behavior, compatibility, or performance. Include relevant commands and
   platform limits. Omit internal refactors and development work without a
   direct user effect.

4. Run the local checks:

   ```sh
   python3 scripts/release_contract.py --tag dry-run
   cargo publish --workspace --dry-run --locked
   CHRONON_TEST_PYTHON="$(command -v python3)" cargo test --workspace --locked
   uv build
   dist generate --check
   dist plan --output-format=json --no-local-paths
   ```

`uv build` creates an sdist and builds the complete wheel from that archive.
For a faster local wheel build, use `uv build --wheel -C 'build-args=--profile dev'`.
Editable installation also includes the CLI.
Direct `maturin build` bypasses the combined backend. Use `uv build` or `pip wheel` instead.

Push a candidate branch with the prefix `release-ci-test/`, or manually run
**Release** with tag `dry-run`. Neither path publishes packages.
The workflow checks Cargo packages, a wheel from the sdist, and wheels for
Linux x86-64, Linux Arm64, and Apple Silicon macOS.
It also checks all five standalone archive targets.
Pull requests check the package builds and wheels before merge.

The wheel matrix includes CPython 3.12 through 3.15, plus free-threaded 3.14
and 3.15. Live capture on 3.12 needs a Chronon-patched interpreter.
The standalone musl archives remain available. There are no musllinux wheels.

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

1. Merge the release commit into `main` after CI succeeds.
2. Open **Actions**, select **Release**, and select **Run workflow**.
3. Select `main` and enter the exact tag `vX.Y.Z`.

The registry jobs run only after all builds and artifact checks succeed.
The final job creates the tag and immutable GitHub release after both registry jobs succeed.
No tag push or GitHub release event triggers registry publication.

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
  `dist-manifest.json`, and `chronon-profiler.cdx.xml` are present.

## Recover a partial release

PyPI, crates.io, and GitHub do not share an atomic publication operation.
Keep the workflow artifacts and use **Re-run failed jobs** for a failed registry job.
Do not rerun a successful publication job.

The retry checks registry checksums against the original release artifacts.
It skips identical uploads and stops if published content differs.
The Cargo job waits for crates.io rate limits and resumes the absent packages.
Its two-hour timeout permits the initial nine-crate release under the default limit.
The first release uses the bootstrap token during these waits.

A version with different published content needs a new release version.

GitHub archives use the prefix `chronon-profiler-`.
Inspect the `release-assets`, `python-sdist`, and `python-wheels-*` artifacts
before publication. Published immutable GitHub assets cannot change.
