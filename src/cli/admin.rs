use clap::{Args, Subcommand};
use serde_json::json;
use std::path::PathBuf;

use crate::{
    application::administration::{AdministrationOperation, AdministrationService},
    context::AppContext,
};

#[derive(Debug, Subcommand)]
pub enum TenantCommand {
    /// Create a company and empty database using local MongoDB credentials.
    Create(TenantCreateArgs),
}
#[derive(Debug, Args)]
pub struct TenantCreateArgs {
    #[arg(long)]
    pub name: String,
    #[arg(long)]
    pub db_name: String,
    #[arg(long)]
    pub phone_number: Option<String>,
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub seed_auth: bool,
}
#[derive(Debug, Subcommand)]
pub enum DbCommand {
    /// Internal catalog transport used by pg2mongo; JSON request on stdin.
    #[command(hide = true)]
    CatalogRequest(CompanyArgs),
    /// Check the configured MongoDB connection.
    Ping,
    /// Preview or import a complete frozen legacy employee extract.
    ImportLegacyEmployees(ImportArgs),
    /// Preview or import a frozen batch of 1 to 1000 legacy user activities.
    ImportLegacyUserActivities(ImportArgs),
    /// Run migrations for exactly one company.
    Migrate(CompanyArgs),
    /// Preview legacy loan-ID conversion; --apply commits it atomically.
    MigrateLoanIds(LoanIdArgs),
    /// Seed one company's application catalogs and permissions.
    Seed(SeedArgs),
    /// Prepare a fresh company, first administrator, branch and employee link.
    Prepare(PrepareArgs),
}
#[derive(Debug, Args)]
pub struct ImportArgs {
    #[arg(long, value_parser = company_id)]
    pub company: String,
    #[arg(long)]
    pub input: PathBuf,
    /// Require the authenticated operator to match this UID; never impersonate it.
    #[arg(long)]
    pub expected_actor_uid: Option<String>,
    /// Existing tenant audit user for direct imports (defaults to configured admin).
    #[arg(long)]
    pub actor_uid: Option<String>,
    /// Apply the import. Without this flag the local engine previews it.
    #[arg(long)]
    pub apply: bool,
    /// Emit migration record counts on stderr while keeping stdout JSON-only.
    #[arg(long)]
    pub progress: bool,
}
#[derive(Debug, Args)]
pub struct CompanyArgs {
    #[arg(long, value_parser = company_id)]
    pub company: String,
}
#[derive(Debug, Args)]
pub struct LoanIdArgs {
    #[arg(long, value_parser = company_id)]
    pub company: String,
    #[arg(long)]
    pub apply: bool,
}
#[derive(Debug, Args)]
pub struct SeedArgs {
    #[arg(long, value_parser = company_id)]
    pub company: String,
    #[arg(long, default_value = "all", value_parser = ["all", "permissions", "roles", "chart-accounts", "financial-controls", "barcode-statuses", "employee-catalogs", "reports"])]
    pub target: String,
}
#[derive(Debug, Args)]
pub struct PrepareArgs {
    #[arg(long)]
    pub name: String,
    #[arg(long)]
    pub db_name: String,
    #[arg(long)]
    pub admin_uid: String,
    #[arg(long)]
    pub admin_email: String,
    #[arg(long)]
    pub admin_name: Option<String>,
    #[arg(long)]
    pub branch_id: Option<u16>,
    /// Firebase Admin SDK JSON path override for local preparation.
    #[arg(long)]
    pub service_account: Option<PathBuf>,
    #[arg(long, requires = "company")]
    pub resume: bool,
    #[arg(long, alias = "expected-company-id", value_parser = company_id, requires = "resume")]
    pub company: Option<String>,
}
#[derive(Debug, Subcommand)]
pub enum UserCommand {
    /// Create a tenant user and link their existing Firebase identity.
    Create(UserCreateArgs),
    /// Recover company linking for an existing tenant user without recreating it.
    SyncFirebase(UserSyncArgs),
}
#[derive(Debug, Args)]
pub struct UserCreateArgs {
    #[arg(long, value_parser = company_id)]
    pub company: String,
    #[arg(long)]
    pub uid: String,
    #[arg(long)]
    pub email: String,
    #[arg(long, default_value = "Administrador")]
    pub role_name: String,
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    pub branch_id: u16,
}
#[derive(Debug, Args)]
pub struct UserSyncArgs {
    #[arg(long, value_parser = company_id)]
    pub company: String,
    #[arg(long)]
    pub uid: String,
}
fn company_id(value: &str) -> Result<String, String> {
    if value.len() == 24
        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        && value.bytes().any(|byte| byte != b'0')
    {
        Ok(value.to_ascii_lowercase())
    } else {
        Err("supply one company ObjectID (24 hexadecimal characters); 'all' is not allowed".into())
    }
}
impl TenantCommand {
    pub fn operation(self) -> AdministrationOperation {
        match self {
            Self::Create(args) => AdministrationOperation::new(
                "tenant/create",
                None,
                json!({
                    "name": args.name, "dbName": args.db_name,
                    "phoneNumber": args.phone_number.unwrap_or_default(), "seedAuth": args.seed_auth,
                }),
            ),
        }
    }
}
impl DbCommand {
    pub fn operation(self) -> anyhow::Result<AdministrationOperation> {
        Ok(match self {
            Self::CatalogRequest(args) => catalog_operation(args)?,
            Self::ImportLegacyEmployees(args) => import_operation(args, false)?,
            Self::ImportLegacyUserActivities(args) => import_operation(args, true)?,
            Self::Ping => AdministrationOperation::new("db/ping", None, json!({})),
            Self::Migrate(args) => {
                AdministrationOperation::new("db/migrate", Some(args.company), json!({}))
            }
            Self::MigrateLoanIds(args) => AdministrationOperation::new(
                "db/migrate-loan-ids",
                Some(args.company),
                json!({"apply":args.apply}),
            ),
            Self::Seed(args) => AdministrationOperation::new(
                "db/seed",
                Some(args.company),
                json!({"target": args.target}),
            ),
            Self::Prepare(args) => AdministrationOperation::new(
                "db/prepare",
                args.company,
                json!({
                    "name": args.name, "dbName": args.db_name, "adminUid": args.admin_uid,
                    "adminEmail": args.admin_email, "adminName": args.admin_name.unwrap_or_default(),
                    "branchId": args.branch_id.unwrap_or_default(), "resume":args.resume,
                    "serviceAccountOverride": args.service_account,
                }),
            ),
        })
    }
}
fn import_operation(args: ImportArgs, activities: bool) -> anyhow::Result<AdministrationOperation> {
    let mut operation = crate::application::administration::legacy_import_operation(
        args.company,
        &args.input,
        args.apply,
        activities,
    )?;
    operation.body["reportProgress"] = json!(args.progress);
    if let Some(uid) = args.actor_uid {
        operation.body["expectedActorUid"] = json!(uid);
    }
    if let Some(uid) = args.expected_actor_uid {
        operation.body["expectedActorUid"] = json!(uid);
    }
    Ok(operation)
}
fn catalog_operation(args: CompanyArgs) -> anyhow::Result<AdministrationOperation> {
    use std::io::Read;
    let mut raw = Vec::new();
    std::io::stdin().take((1 << 20) + 1).read_to_end(&mut raw)?;
    anyhow::ensure!(raw.len() <= 1 << 20, "catalog request exceeds 1 MiB");
    let body: serde_json::Value = serde_json::from_slice(&raw)
        .map_err(|_| anyhow::anyhow!("invalid catalog request JSON"))?;
    Ok(AdministrationOperation::new(
        "catalog/request",
        Some(args.company),
        body,
    ))
}
impl UserCommand {
    pub fn operation(self) -> AdministrationOperation {
        match self {
            Self::Create(args) => AdministrationOperation::new(
                "user/create",
                Some(args.company),
                json!({
                    "uid": args.uid, "email": args.email, "roleName": args.role_name, "branchId": args.branch_id,
                }),
            ),
            Self::SyncFirebase(args) => AdministrationOperation::new(
                "user/sync-firebase",
                Some(args.company),
                json!({"uid": args.uid}),
            ),
        }
    }
}
pub async fn run(context: &AppContext, operation: AdministrationOperation) -> anyhow::Result<()> {
    let importing = operation.path.starts_with("db/import-legacy-");
    let result = match AdministrationService::new(&context.config)
        .execute(operation)
        .await
    {
        Ok(result) => result,
        Err(error) => {
            if importing
                && let Some(failure) = error
                    .downcast_ref::<crate::infrastructure::administration::AdministrationFailure>(
                )
                && failure.data.is_object()
            {
                println!("{}", serde_json::to_string(&failure.data)?);
            }
            return Err(error);
        }
    };
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser;

    #[test]
    fn migrate_requires_exact_company_and_keeps_identity_out_of_body() {
        let args = Cli::try_parse_from([
            "emsys-cli",
            "db",
            "migrate",
            "--company",
            "0123456789abcdef01234567",
        ])
        .expect("valid command");
        let Some(Command::Db { command }) = args.command else {
            panic!("db command expected")
        };
        let operation = command.operation().expect("valid operation");
        assert_eq!(operation.path, "db/migrate");
        assert_eq!(
            operation.company.as_deref(),
            Some("0123456789abcdef01234567")
        );
        assert_eq!(operation.body, json!({}));
        for id in ["all", "bad", ""] {
            assert!(Cli::try_parse_from(["emsys-cli", "db", "migrate", "--company", id]).is_err());
        }
    }
    #[test]
    fn tenant_create_has_no_existing_company_selection() {
        let args = Cli::try_parse_from([
            "emsys-cli",
            "tenant",
            "create",
            "--name",
            "Company",
            "--db-name",
            "company_test",
        ])
        .expect("valid command");
        let Some(Command::Tenant { command }) = args.command else {
            panic!("tenant command expected")
        };
        let operation = command.operation();
        assert_eq!(operation.path, "tenant/create");
        assert!(operation.company.is_none());
        assert_eq!(operation.body["seedAuth"], true);
        assert_eq!(operation.body["dbName"], "company_test");
    }
    #[test]
    fn user_create_requires_branch_and_sends_role() {
        let command = [
            "emsys-cli",
            "user",
            "create",
            "--company",
            "0123456789abcdef01234567",
            "--uid",
            "firebase-user",
            "--email",
            "user@example.test",
            "--branch-id",
            "7",
        ];
        let args = Cli::try_parse_from(command).expect("valid user");
        let Some(Command::User { command }) = args.command else {
            panic!("user command expected")
        };
        let operation = command.operation();
        assert_eq!(operation.body["branchId"], 7);
        assert_eq!(operation.body["roleName"], "Administrador");
        assert!(operation.body.get("companyId").is_none());
        assert!(
            Cli::try_parse_from([
                "emsys-cli",
                "user",
                "create",
                "--company",
                "0123456789abcdef01234567",
                "--uid",
                "user",
                "--email",
                "user@example.test"
            ])
            .is_err()
        );
    }
    #[test]
    fn recovery_is_a_separate_command() {
        let args = Cli::try_parse_from([
            "emsys-cli",
            "user",
            "sync-firebase",
            "--company",
            "0123456789abcdef01234567",
            "--uid",
            "user",
        ])
        .expect("valid recovery");
        let Some(Command::User { command }) = args.command else {
            panic!("user command expected")
        };
        assert_eq!(command.operation().path, "user/sync-firebase");
    }
    #[test]
    fn prepare_requires_identity_and_seed_targets_are_bounded() {
        assert!(
            Cli::try_parse_from([
                "emsys-cli",
                "db",
                "prepare",
                "--name",
                "Company",
                "--db-name",
                "company_test"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "emsys-cli",
                "db",
                "seed",
                "--company",
                "0123456789abcdef01234567",
                "--target",
                "invalid"
            ])
            .is_err()
        );
    }
    #[test]
    fn prepare_resume_requires_explicit_company() {
        let args = [
            "emsys-cli",
            "db",
            "prepare",
            "--name",
            "Company",
            "--db-name",
            "company_test",
            "--admin-uid",
            "uid",
            "--admin-email",
            "admin@example.test",
            "--resume",
        ];
        assert!(Cli::try_parse_from(args).is_err());
        let mut valid = args.to_vec();
        valid.extend(["--company", "0123456789abcdef01234567"]);
        let parsed = Cli::try_parse_from(valid).expect("scoped resume");
        let Some(Command::Db { command }) = parsed.command else {
            panic!("db command expected")
        };
        let operation = command.operation().expect("valid operation");
        assert!(operation.company.is_some());
        assert_eq!(operation.body["resume"], true);
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser;

    #[test]
    fn prepare_accepts_migration_registry_guard_without_putting_company_in_body() {
        let parsed = Cli::try_parse_from([
            "emsys-cli",
            "db",
            "prepare",
            "--name",
            "Fixture",
            "--db-name",
            "fixturedb",
            "--admin-uid",
            "admin",
            "--admin-email",
            "admin@example.test",
            "--branch-id",
            "7",
            "--resume",
            "--expected-company-id",
            "0123456789abcdef01234567",
        ])
        .expect("migration command");
        let Some(Command::Db { command }) = parsed.command else {
            panic!("db expected")
        };
        let operation = command.operation().expect("valid prepare");
        assert_eq!(
            operation.company.as_deref(),
            Some("0123456789abcdef01234567")
        );
        assert_eq!(operation.body["branchId"], 7);
        assert_eq!(operation.body["resume"], true);
        assert!(operation.body.get("companyId").is_none());
    }

    #[test]
    fn import_flags_require_a_single_company_and_file_and_accept_explicit_audit_actor() {
        for name in ["import-legacy-employees", "import-legacy-user-activities"] {
            for company in ["all", "bad", "000000000000000000000000"] {
                assert!(
                    Cli::try_parse_from([
                        "emsys-cli",
                        "db",
                        name,
                        "--company",
                        company,
                        "--input",
                        "batch.json"
                    ])
                    .is_err()
                );
            }
            assert!(
                Cli::try_parse_from([
                    "emsys-cli",
                    "db",
                    name,
                    "--company",
                    "0123456789abcdef01234567"
                ])
                .is_err()
            );
            assert!(
                Cli::try_parse_from([
                    "emsys-cli",
                    "db",
                    name,
                    "--company",
                    "0123456789abcdef01234567",
                    "--input",
                    "batch.json",
                    "--actor-uid",
                    "configured-user"
                ])
                .is_ok()
            );
            let args = Cli::try_parse_from([
                "emsys-cli",
                "db",
                name,
                "--company",
                "0123456789abcdef01234567",
                "--input",
                "batch.json",
            ])
            .expect("preview");
            let Some(Command::Db { command }) = args.command else {
                panic!("db expected")
            };
            match command {
                DbCommand::ImportLegacyEmployees(args)
                | DbCommand::ImportLegacyUserActivities(args) => assert!(!args.apply),
                _ => panic!("import expected"),
            }
        }
    }
}
