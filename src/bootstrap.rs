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
