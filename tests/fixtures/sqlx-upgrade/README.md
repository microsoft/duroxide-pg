# PostgreSQL SQLx upgrade fixture

This tests the planned, unreleased 0.3.0 upgrade using separate executables,
Cargo workspaces and target directories. It does not ship a dual-runtime
migration bridge.

| Executable | Core | Provider | SQLx |
|---|---|---|---|
| `legacy` | Registry `=0.2.1` | Registry `=0.2.0` | `=0.8.6` |
| `candidate` | `=0.3.0` | This checkout, `0.3.0` | `=0.9.1` |

Use the repository's Rust toolchain and Bash, from the repository root.
Set `DATABASE_URL` to an **owned disposable PostgreSQL database** with permission
to create schemas and functions. Use synthetic data only; the legacy executable
intentionally retains the old graph. Never target a production database.

## Run

The default commands require core 0.3.0 in the registry. While it is unpublished,
set `CORE_CHECKOUT` to the absolute path of the matching 0.3.0 core checkout.
The optional patch below applies **only to candidate commands**, not legacy
dependencies, and is never written to Cargo configuration.

The first builds generate ignored fixture locks; the phases then use those
locks. Do not commit the locks or a local core override. To qualify registry-only
consumption after core publication, unset `CORE_CHECKOUT` and rerun the entire
block, including the first unlocked builds, with fresh state.

```bash
set -euo pipefail
: "${DATABASE_URL:?Set DATABASE_URL to an owned disposable database}"
fixture=tests/fixtures/sqlx-upgrade
legacy="$fixture/legacy/Cargo.toml"
candidate="$fixture/candidate/Cargo.toml"
candidate_config=()
if [[ -n "${CORE_CHECKOUT:-}" ]]; then
  candidate_config=(--config "patch.crates-io.duroxide.path='$CORE_CHECKOUT'")
fi
state="$(mktemp -d)"
schema="sqlx_upgrade_$(date +%s)_$$"
mkdir "$state/evidence"
printf 'Fixture state: %s\nFixture schema: %s\n' "$state" "$schema"

cargo build --manifest-path "$legacy" --target-dir "$state/legacy-target"
cargo build --manifest-path "$candidate" --target-dir "$state/candidate-target" \
  "${candidate_config[@]}"
cargo run --locked --manifest-path "$legacy" --target-dir "$state/legacy-target" \
  -- seed "$schema" "$state/evidence"
cargo run --locked --manifest-path "$candidate" --target-dir "$state/candidate-target" \
  "${candidate_config[@]}" -- resume "$schema" "$state/evidence"
cargo run --locked --manifest-path "$legacy" --target-dir "$state/legacy-target" \
  -- reject-new "$schema" "$state/evidence"
cargo run --locked --manifest-path "$candidate" --target-dir "$state/candidate-target" \
  "${candidate_config[@]}" -- finish "$schema" "$state/evidence"
```

The schema must be fresh, start with `sqlx_upgrade_`, and contain only lowercase
ASCII letters, digits and underscores (at most 63 characters). `seed` creates
completed history and a suspended orchestration with KV, custom status and a
queued event. `resume` recovers it and creates a new-version-pinned execution.
`reject-new` checks that a default old worker cannot claim it while a positive
old-worker control still runs. `finish` completes it with the candidate.

Each phase requires drained shutdown and unchanged prior state. Successful runs
have activity-call counts **1 / 0 / 0 / 0**. `seed` and `resume` use `ApplyAll`;
the final two phases use `VerifyOnly`. Catalog checkpoints verify unchanged
migration rows, stored function definitions and the prior KV write's metadata.

## Evidence and limits

Keep the JSON checkpoints and phase results under `$state/evidence`, both
resolved lockfiles, and the candidate core revision. The qualified baseline had
28 migration ledger rows, 38 stored function definitions and one controlled KV
write. The KV comparison includes both base and delta rows because terminal
acknowledgment can move that write between the two without changing it.

The fixture does not delete its schema. Preserve success or failure evidence
before removing only the generated schema from the owned database and that
run's local state directory. Do not reuse a schema or mix evidence directories.

This is bounded stopped-process recovery, not live Entra authentication,
backup/restore testing, rolling-upgrade or downgrade support, or exactly-once
external effects. A local core patch is not registry-only qualification.
Follow the [operational cutover guide](../../../migrations/README.md#planned-030-upgrade-unreleased)
for a real deployment.
