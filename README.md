# emsys-cli

Rust command-line and terminal user interface for EMSYS.

## Install the executable

```sh
make install-cli
emsys-cli --help
```

The installer builds the Rust executable as your normal user and installs it in
`/usr/local/bin/emsys-cli`, matching the former Go Make target. Only installation
uses sudo when the destination needs it. The Makefile preserves `PREFIX`, `BINDIR`
and `SUDO` overrides, for example `make install-cli BINDIR="$HOME/.local/bin" SUDO=`.
Override the destination with `./scripts/install.sh --bin-dir /your/bin` and put
that directory in PATH. macOS/Ubuntu use the same commands; Git Bash on Windows
can use a writable `--bin-dir` and the installer handles the `.exe` suffix.

## Initialize a brand-new cluster

Use [`dbcluster-init.md`](dbcluster-init.md) to prepare EMSYS for first use on an
empty MongoDB cluster. The guide explains how to create `clientdb.companies` and
your company's tenant database, seed the required configuration, link the first
administrator, recover interrupted preparation, and connect the API afterward.

## Development

```bash
cargo run
```

Running without a subcommand starts the Ratatui interface.

```bash
cargo run -- version
```

Running with a subcommand executes the CLI action and exits.

```bash
cargo run -- income search --field status --value open
cargo run -- income show 32661
cargo run -- income close 32661
cargo run -- income open 32661
cargo run -- income add-transaction \
  --statement-id 32661 \
  --transaction-type expense \
  --amount 42.50 \
  --employee-id 7 \
  --account-id 30 \
  --source-account-id 10 \
  --description "Fuel"
```

## Quality checks

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

## Direct MongoDB/Firebase migration

Install the native Rust executable from this repository:

```sh
make install-cli
```

It installs `/usr/local/bin/emsys-cli`. `PREFIX`, `BINDIR` and `SUDO` overrides
remain supported. There is no Go helper, Go compiler, API checkout or HTTP API
required by this build or by migration operations.

From the directory holding your existing private db.toml:

```sh
emsys-cli --config ./db.toml db ping
pg2mongo prepare-admin
pg2mongo transfer all --start-date 2026-11-01 --end-date 2026-11-30
```

Rust reads `[mongo] uri`, username/password, registry_db and db, plus
`[admin] service_account` and uid. The configured tenant database must match the
selected registered company. Relative service-account paths resolve beside the
TOML file. Normal source PostgreSQL/legacy extraction stays in tools.
For .env-only operations use `--env PATH` or automatic .env discovery:
`MONGO_URI`, `MONGO_CLIENT_DATABASE`, optional MONGO_USERNAME/MONGO_PASSWORD,
MONGO_AUTH_SOURCE/MONGO_REPLICA_SET, and FIREBASE_SERVICE_ACCOUNT_JSON.
No EMSYS API URL, bearer token, emsysOperations claim or auth login is used.
Firebase uses the authorized local service-account file and IAM permissions.

`migration-info` advertises `activitySourceVersion: 1`. Updated tools requires
this capability before migration writes, so reinstall with `make install-cli`
after updating this repository. Activity imports resolve the exported numeric
creator ID through tenant users in bounded batches, preserve source metadata and
decimal text for exact readback, and retain anonymous events without inventing
an actor. Legacy events without document IDs remain unlinked history.

Migration commands use the official Rust MongoDB driver and standard service-account
JWT/OAuth authentication directly with Google. Credentials are redacted and never
sent on argv. Existing interactive login/TUI API behavior remains separate.
The additional TOML parser (MIT/Apache-2.0), MongoDB driver (Apache-2.0), JWT
library (MIT), chrono and futures-util support parsing, direct persistence,
standard service-account authentication, dates and bounded async cursors.

Legacy ObjectID loan history now converts through the native Rust migration.
Preview it with `emsys-cli --config ./db.toml db migrate-loan-ids --company COMPANY_ID`;
add `--apply` to commit. Normal `db migrate` also performs this conversion.
IDs and references change atomically with counters and audit records; stored
financial fields, dates and lifecycle state remain unchanged. IDs already numeric
are preserved. Run with staff/legacy writes stopped and a backup available.
The rewrite is bounded to 20,000 source/reference records, 32 MiB and 45 seconds
per atomic attempt; exceeding a limit or invalid/dangling references stops it.
Already numeric tenants use a counter-only fast path. Preview mappings are advisory:
apply rebuilds them from its own transaction snapshot, so keep the target frozen.

Legacy route/crew references remain rejected before general migration writes.
This port is not yet a claim of complete historical Go migration parity.
Do not use it for cutover without your manual disposable-tenant rehearsal.
The migration workflow is exercised with unit, BSON compatibility, and disposable
local transaction/import tests; these do not replace final source reconciliation
and Portal login verification for your tenant.
Seed/index catalog data is embedded from the API's public source revision
5b2feef3; future catalog changes require a reviewed snapshot update.

Migration imports accept `--progress` to emit live `EMSYS_PROGRESS` record counts
on stderr. Validation and committed import counts are separate; stdout remains
the final JSON report. `pg2mongo` uses this for its employee progress bars.

## Fresh-cluster regression

The preparation integration regression uses only a disposable MongoDB replica set
named `emsys-cli-test` at `127.0.0.1:27129`. Both `clientdb` and
`emsys_codex_test` must be absent before the test. It refuses any other replica
set and drops only those databases afterward. Firebase Auth/Firestore requests
use an in-process localhost protocol fixture; no real Firebase credentials or
external Firebase requests are used.

```sh
docker run --detach --rm --name emsys-cli-fresh-cluster-test \
  -p 127.0.0.1:27129:27129 mongo:7.0 \
  mongod --replSet emsys-cli-test --bind_ip_all --port 27129
docker exec emsys-cli-fresh-cluster-test mongosh --port 27129 --quiet --eval \
  'rs.initiate({_id:"emsys-cli-test",members:[{_id:0,host:"127.0.0.1:27129"}]})'
APP_ENV=codex RUN_INTEGRATION_TESTS=true cargo test fresh_cluster_prepare_and_recovery -- --nocapture
docker stop emsys-cli-fresh-cluster-test
```

The test covers a fresh run, seeded catalogs, strict inventory validators and
fail-closed schema preflight, branch defaults, administrator/
employee creation, transaction rollback, Firebase-link recovery, duplicate-safe
resume, and mismatched tenant/identity rejection. Real IAM permissions and Portal
login still require an authorized manual deployment check.
