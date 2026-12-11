use crate::infrastructure::{administration::AdministrationClient, config::AppConfig};
use serde_json::Value;

#[derive(Debug)]
pub struct AdministrationOperation {
    pub(crate) path: &'static str,
    pub(crate) company: Option<String>,
    pub(crate) body: Value,
}
impl AdministrationOperation {
    pub(crate) fn new(path: &'static str, company: Option<String>, body: Value) -> Self {
        Self {
            path,
            company,
            body,
        }
    }
}
pub struct AdministrationService {
    client: AdministrationClient,
}
impl AdministrationService {
    pub fn new(config: &AppConfig) -> Self {
        Self {
            client: AdministrationClient::new(config),
        }
    }
    pub async fn execute(&self, operation: AdministrationOperation) -> anyhow::Result<Value> {
        self.client
            .execute(
                operation.path,
                operation.company.as_deref(),
                &operation.body,
            )
            .await
    }
}
