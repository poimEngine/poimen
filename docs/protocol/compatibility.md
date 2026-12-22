# Public beta compatibility

Each pull request into `main` or `staging` runs `Public compatibility` against the PR head commit. The ordinary workspace checks still cover the merge result. The aggregate `CI / required` needs both jobs. The checkout uses read-only contents permission with credentials removed, including for forks. All tests use community code and public dependencies.

Run `scripts/check/compat` for a local development check. To reproduce a result from a clean PR checkout, use the base and head commit IDs recorded on the PR.

```sh
scripts/check/compat --base "$BASE_SHA" --head "$HEAD_SHA"
python3 -B -m unittest discover -s tests -p test_compat.py
```

The script checks schema v1, strict defaults for older files, validation limits, daemon and holder v1 fixtures, capabilities, 64-bit cursors, end-to-end wait budgets and a separate Rust SDK consumer. A negative fixture must fail compilation with the type error for an incompatible policy. Dependency failures do not count as type errors.

## Maintaining the baseline

[Baseline 1](migrations/compat-1.md) preserves the supported beta. Add fixtures for compatible extensions. Existing config, wire and compatibility examples and the external consumer's source and manifest are compared to the merge base. For a change or deletion, increment `tests/fixtures/compat/version` by one and add `docs/protocol/migrations/compat-N.md` with sections `Decision`, `Migration` and `Rollback`. Explain which protocol or schema versions remain supported. The number tracks the set of supported contracts independently of the negotiated wire version. The tests must still pass.

## Consuming a result

Read the result of the `Public compatibility` job from the core repository's `.github/workflows/ci.yml` run for the **full candidate commit**. Verify the repository, workflow, event, successful job conclusion and exact PR head SHA against the approved revision. The summary records the revision, compatibility version, community policy and whether the checkout was checked for an exact match. A local development result has `exact=false`. When the SHA differs, run the checks on the intended revision from a clean trusted checkout before selecting it.

The public result only covers the community contracts. The trusted distributor must independently validate the full candidate with the approved core, policy and application revisions. Keep private credentials and builds out of pull requests. A job name, a text summary or an artifact supplied by a contributor cannot authorize a product release.
