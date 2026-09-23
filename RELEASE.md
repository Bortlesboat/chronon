# Releasing Chronon

GitHub releases use tags in the exact form `vX.Y.Z`. The project version is
defined in the root `Cargo.toml`; the Python distribution inherits it through
`crates/chronon-py/Cargo.toml`.

## Prepare the release

1. Set `workspace.package.version` in `Cargo.toml` to `X.Y.Z` and update
   `Cargo.lock` if Cargo changes it.
2. Move the release notes out of `Unreleased` into a section named:

   ```text
   ## X.Y.Z - YYYY-MM-DD
   ```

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

Inspect the `release-assets` workflow artifact before merging. The rehearsal
must succeed for all five targets:

- `aarch64-apple-darwin`
- `aarch64-unknown-linux-gnu`
- `aarch64-unknown-linux-musl`
- `x86_64-unknown-linux-gnu`
- `x86_64-unknown-linux-musl`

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
