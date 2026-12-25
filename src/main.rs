use clap::Parser;
use emsys_cli::{bootstrap, cli, tui};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    bootstrap::init_tracing();

    let args = cli::Cli::parse();
    if matches!(args.command, Some(cli::Command::MigrationInfo)) {
        println!(
            "{}",
            serde_json::json!({"protocolVersion":1,"transport":"mongodb","requiresApi":false,"activitySourceVersion":1})
        );
        return Ok(());
    }
    let context = if matches!(
        args.command,
        Some(cli::Command::Tenant { .. } | cli::Command::Db { .. } | cli::Command::User { .. })
    ) {
        bootstrap::build_local_migration_context(
            args.config_file.as_deref(),
            args.env_file.as_deref(),
        )?
    } else {
        bootstrap::build_context_with_env(args.env_file.as_deref())?
    };

    match args.command {
        Some(command) => cli::run(&context, command).await,
        None => tui::run(context),
    }
}
