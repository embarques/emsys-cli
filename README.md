# emsys-cli

Rust command-line and terminal user interface for EMSYS.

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

## Company/database onboarding

These are native Rust commands using the EMSYS API, not wrappers around a Go
executable. Deploy the matching API onboarding endpoints before using them.
Configure `EMSYS_API_URL` and `EMSYS_API_TOKEN` in a private `.env` or exported
environment. The token must be a valid Firebase operator ID token. Migration
commands use it directly: no `auth login`, saved session, Firebase web API key or
project ID is needed. `tools/pg2mongo` also accepts `[api] access_token` in db.toml
and passes it to Rust through the child environment, never command arguments:

```sh
emsys-cli db ping
emsys-cli tenant create --name 'Example Shipping' --db-name example_shipping
emsys-cli db migrate --company COMPANY_OBJECTID
emsys-cli db seed --company COMPANY_OBJECTID --target all
emsys-cli user create --company COMPANY_OBJECTID --uid FIREBASE_UID --email admin@example.com --role-name Administrador --branch-id 1
emsys-cli user sync-firebase --company COMPANY_OBJECTID --uid FIREBASE_UID
```

For a fresh company without a legacy import, `db prepare` can create the company,
first administrator, branch and employee link together:

```sh
emsys-cli db prepare --name 'Example Shipping' --db-name example_shipping --admin-uid FIREBASE_UID --admin-email admin@example.com
```

After a partial setup, inspect the company and use the same request with
`--resume --company COMPANY_OBJECTID`. For legacy imports, import legacy numeric
users/branches first, then create the initial administrator to avoid collisions.
User linking failures recover with `user sync-firebase`, without duplicating users.

The API requires a trusted Firebase `emsysOperations` custom claim containing
boolean true for the exact operation (e.g. `tenant.create`, `db.migrate`,
`user.create`). Tenant Administrator roles do not confer platform authority.
A Firebase project administrator assigns operator grants out of band; the CLI
cannot grant itself access. Service-account credentials stay on the API host.
Existing-company commands require one explicit ObjectID; `--company all` is
rejected. Database work runs only on the server, using established provisioning,
seeding and transaction logic. No Go installation or MongoDB driver is required
on the Rust client machine.

## Choose an environment file

Use `--env PATH` with any command or the terminal interface:

```sh
emsys-cli --env "$HOME/.config/emsys/company.env" db ping
emsys-cli --env "$HOME/.config/emsys/company.env"
```

`--env-file` is an alias. Exported environment variables take precedence over file
values. Without the flag, the existing automatic `.env` lookup remains in effect.
An explicit missing, unreadable or malformed file fails before executing a command;
its contents are never included in the error message. For platform migration
commands, the file needs only `EMSYS_API_URL` and `EMSYS_API_TOKEN`. The normal
interactive auth/income/TUI flow still uses `FIREBASE_WEB_API_KEY`,
`FIREBASE_PROJECT_ID` and its existing session mechanism.

## Legacy migration commands

The Go CLI in `emsys-api` is retired. Build/install this Rust repository with
`make install-cli` (or `./scripts/install.sh`); the API image contains only the API.
Replace any old Go executable selected by PATH before running migration tools.

```sh
emsys-cli db import-legacy-employees --company COMPANY_OBJECTID --input employees.json
emsys-cli db import-legacy-employees --company COMPANY_OBJECTID --input employees.json --apply
emsys-cli db import-legacy-user-activities --company COMPANY_OBJECTID --input activities.json
emsys-cli db import-legacy-user-activities --company COMPANY_OBJECTID --input activities.json --apply
```

Preview is the default. Files are bounded to 16 MiB; employee extracts must be
complete (`success`, `totalCount`, `data`) and activity arrays contain 1–1000 rows.
JSON numeric text is preserved. Existing server validation, durable employee-ID
mappings and idempotent activity imports remain authoritative. Employee apply
uses the authenticated operator UID as its tenant audit user; that user must
exist in the selected tenant. `--expected-actor-uid` can assert the expected authenticated UID; it cannot override the audit actor. There is no client-supplied `--actor-uid` override.
Each command requires its exact trusted `emsysOperations` grant:
`db.import-legacy-employees` or `db.import-legacy-user-activities`. Tenant roles
alone cannot authorize imports. Deploy the matching API contract first.

Administrator preparation accepts `--expected-company-id` as an alias for
`--company` with `--resume`, preserving the migration tool's registry identity
guard. It emits one JSON object on stdout, including `firebaseLinked:true` only
after server-side linking succeeds. The API validates existing Firebase company
associations before MongoDB preparation and preserves unrelated profile fields.
Service-account credentials stay on the API server; `--service-account` is not a
Rust CLI flag. Configure the migration caller to use this Rust executable and
its authenticated API environment, rather than passing MongoDB/Admin SDK settings.
Full `db migrate --company COMPANY_OBJECTID` includes loan-ID migration.

## Configured migration authentication

A private `.env` for direct Rust migration commands contains:

```dotenv
EMSYS_API_URL=https://YOUR_TARGET_API_HOST/v1
EMSYS_API_TOKEN=YOUR_FIREBASE_OPERATOR_ID_TOKEN
```

Run `emsys-cli db ping`, `tenant create`, `db prepare`, `db migrate`, `db seed`,
legacy imports and platform user commands directly. An exported token overrides
`.env`; a configured token never falls back to a saved login, and the CLI does not
persist it. API URLs accept HTTPS or loopback HTTP and normalize a trailing `/v1`.
Missing credentials fail before requests. HTTP 401 reports a missing/invalid or
expired configured token; replace that value and retry the same immutable input.
HTTP 403 requires the exact `emsysOperations` grant. Neither error prompts login
or changes identities. The token is redacted from configuration/client Debug.

For tools, use the existing private db.toml:

```toml
[api]
base_url = "https://YOUR_TARGET_API_HOST/v1"
access_token = "YOUR_FIREBASE_OPERATOR_ID_TOKEN"
```

Tools resolves a nonempty exported `EMSYS_API_TOKEN` first, then
`api.access_token`, then the configured `transfer.cli_env_file` (or automatically
found `.env`). Its own HTTP imports and Rust subprocesses share that credential.
The Rust CLI does not parse db.toml; tools passes those resolved settings without
another configuration file or login step. `api.base_url` remains the subprocess
API target. MongoDB and Firebase Admin SDK credentials stay on the API server.
