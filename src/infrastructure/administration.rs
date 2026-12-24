use crate::infrastructure::{config::AppConfig, migration::NativeMigration};
use serde_json::Value;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct AdministrationFailure {
    pub(crate) message: String,
    pub data: Value,
}
pub struct AdministrationClient {
    config: Option<crate::infrastructure::migration_config::MigrationConfig>,
}
impl AdministrationClient {
    pub fn new(config: &AppConfig) -> Self {
        Self {
            config: config.migration.clone(),
        }
    }
    pub async fn execute(
        &self,
        path: &str,
        company: Option<&str>,
        body: &Value,
    ) -> anyhow::Result<Value> {
        let mut config = self.config.clone().ok_or_else(|| {
            anyhow::anyhow!("configure MongoDB/Firebase credentials in db.toml or .env")
        })?;
        let mut body = body.clone();
        if let Some(actor) = body.get("expectedActorUid").and_then(Value::as_str) {
            anyhow::ensure!(
                actor == config.connection.actor_uid,
                "audit actor must match the UID configured in db.toml/.env"
            );
        }
        if let Some(account) = body.get("serviceAccountOverride").and_then(Value::as_str) {
            config.connection.service_account = account.to_string();
        }
        if let Some(object) = body.as_object_mut() {
            object.remove("serviceAccountOverride");
        }
        let result=tokio::time::timeout(Duration::from_secs(300),async {
            NativeMigration::connect(config.connection.clone()).await?.execute(path,company,&body).await
        }).await.map_err(|_|anyhow::anyhow!("migration exceeded five minutes; inspect the target before retrying the same frozen input"))?;
        result.map_err(|error| {
            let mut message = error.to_string();
            for secret in [
                &config.connection.uri,
                &config.connection.username,
                &config.connection.password,
            ] {
                if !secret.is_empty() {
                    message = message.replace(secret, "[redacted]");
                }
            }
            let data = error
                .downcast_ref::<AdministrationFailure>()
                .map(|e| e.data.clone())
                .unwrap_or(Value::Null);
            AdministrationFailure { message, data }.into()
        })
    }
}
