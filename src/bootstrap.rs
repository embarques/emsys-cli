use tracing_subscriber::EnvFilter;

use crate::{context::AppContext, infrastructure::config::AppConfig};

pub fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

pub fn build_context() -> anyhow::Result<AppContext> {
    build_context_with_env(None)
}

pub fn build_context_with_env(path: Option<&std::path::Path>) -> anyhow::Result<AppContext> {
    let config = AppConfig::from_env_file(path)?;
    Ok(AppContext::new(config))
}

pub fn build_administration_context_with_env(
    path: Option<&std::path::Path>,
) -> anyhow::Result<AppContext> {
    Ok(AppContext::new(AppConfig::administration_from_env_file(
        path,
    )?))
}

pub fn build_local_migration_context(
    config: Option<&std::path::Path>,
    env_file: Option<&std::path::Path>,
) -> anyhow::Result<AppContext> {
    let migration =
        crate::infrastructure::migration_config::MigrationConfig::load(config, env_file)?;
    Ok(AppContext::new(AppConfig {
        api_url: String::new(),
        firebase: crate::infrastructure::config::FirebaseConfig {
            web_api_key: String::new(),
            project_id: String::new(),
        },
        administration_token: None,
        migration: Some(migration),
    }))
}
