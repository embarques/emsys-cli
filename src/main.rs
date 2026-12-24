use clap::Parser;
use emsys_cli::{bootstrap, cli, tui};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    bootstrap::init_tracing();

    let args = cli::Cli::parse();
    let context = if matches!(
        args.command,
        Some(cli::Command::Tenant { .. } | cli::Command::Db { .. } | cli::Command::User { .. })
    ) {
        bootstrap::build_administration_context_with_env(args.env_file.as_deref())?
    } else {
        bootstrap::build_context_with_env(args.env_file.as_deref())?
    };

    match args.command {
        Some(command) => cli::run(&context, command).await,
        None => tui::run(context),
    }
}
