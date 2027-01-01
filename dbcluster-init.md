# Initialize a brand-new database cluster

Use this guide to prepare EMSYS for first use on an empty MongoDB cluster.
The CLI creates the global company registry (`clientdb.companies`) and your
company's tenant database, seeds the required configuration, and links the first
administrator. Run it before starting the API against the new cluster.

## Install the CLI

From the `emsys-cli` repository:

```sh
make install-cli
emsys-cli --help
```

## 1. Check prerequisites

- A reachable MongoDB replica set (transactions are required), with credentials
  authorized to create/read/write the registry and tenant databases, collections,
  and indexes, including `collMod` authority to install validators. Configure the
  cluster's network access for the operator machine.
- An existing enabled Firebase Auth user with matching administrator UID/email.
- A local Firebase service-account file authorized for Firebase Auth administration
  and the project's default Firestore database, which must already exist.

## 2. Configure cluster and Firebase credentials

Create a private, uncommitted `db.toml`:

```toml
[mongo]
uri = "mongodb+srv://<username>:<password>@<cluster>/"
registry_db = "clientdb"
db = "emsys_companyname"

[admin]
service_account = "/secure/path/firebase-admin.json"
uid = "<existing-firebase-user-uid>"
```

Relative service-account paths resolve beside the TOML file. Separate
`mongo.username`, `password`, `auth_source`, and `replica_set` are supported when
needed. Alternatively use `--env /path/to/private.env` with `MONGO_URI`,
`MONGO_CLIENT_DATABASE`, and `FIREBASE_SERVICE_ACCOUNT_JSON` (plus optional
`MONGO_USERNAME`, `MONGO_PASSWORD`, `MONGO_AUTH_SOURCE`, `MONGO_REPLICA_SET`).

## 3. Run preparation

```sh
emsys-cli --config /path/to/db.toml db ping
emsys-cli --config /path/to/db.toml db prepare \
  --name "My Company" \
  --db-name emsys_companyname \
  --admin-uid "<existing-firebase-user-uid>" \
  --admin-email "admin@example.com" \
  --admin-name "Administrator"
```

### What preparation creates

Neither database needs manual creation. `db prepare` creates `clientdb.companies`
when it inserts the company registration, creates the tenant's collections,
indexes and strict inventory validators, runs migrations and embedded seeds
(permissions, roles, system chart of accounts, barcode statuses, employee catalogs,
and reports), and creates the first Administrador user with a main branch and
linked employee. It merges the Firebase Firestore user profile and company claim while preserving unrelated custom claims.
Omit `--branch-id` on a new tenant; that option selects an existing tenant branch.
The configured `mongo.db`, when set, must match `--db-name`; registry/system or
nonempty unregistered databases cannot be prepared as fresh tenants.

## 4. Connect the API to the prepared cluster

Save the returned `company.id`. Point the API's `MONGO_URI` at the same cluster and
`MONGO_CLIENT_DATABASE` at the same registry; configure its Firebase credentials
and `ALLOWED_FIREBASE_PROJECTS` normally. Start or restart the API after direct CLI
provisioning so its in-memory company registry includes the new company. Sign in
again to obtain a token with the linked company claim, then use the company ID in
`X-Company-ID` for tenant API requests. Business records are created separately.

## Recovery and legacy imports

Preparation has multiple phases, not one cluster-wide transaction. Inspect state
on failure or timeout before retrying; do not drop a partially prepared tenant.
If a company registration exists, repeat the same preparation arguments with
`--resume --company COMPANY_OBJECT_ID` (`--expected-company-id` is an alias).
Name, database and administrator must match. This reuses the identity and branch
instead of creating duplicates, including after Firebase linking fails.
If setup failed before registration and left a nonempty unregistered database,
stop for explicit review; `--resume` requires an existing registration.
Run only one provisioning/migration operation at a time against the target.

For legacy data, create the tenant with `tenant create`, import legacy numeric
identities, then prepare/link the administrator using `--resume --company ID`.
Preparing the administrator before identity imports can cause numeric-ID clashes.

