use crate::infrastructure::{api::EmsysApiClient, config::AppConfig};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct AdministrationFailure {
    message: String,
    pub data: Value,
}

pub struct AdministrationClient {
    api: EmsysApiClient,
}
#[derive(Deserialize)]
struct AdministrationResponse {
    success: bool,
    message: String,
    #[serde(default)]
    data: Value,
}
impl AdministrationClient {
    pub fn new(config: &AppConfig) -> Self {
        Self {
            api: EmsysApiClient::new(config),
        }
    }
    pub async fn execute(
        &self,
        path: &str,
        company: Option<&str>,
        body: &Value,
    ) -> anyhow::Result<Value> {
        let response = self
            .api
            .administration_request(path, company)
            .await?
            .json(body)
            .send()
            .await?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            anyhow::bail!(
                "Administration authentication failed (HTTP 401): replace api.access_token in db.toml or EMSYS_API_TOKEN with a valid Firebase operator token; no saved login session is used"
            );
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            anyhow::bail!(
                "Administration not authorized (HTTP 403): the configured Firebase token needs the exact emsysOperations grant for this command"
            );
        }
        // Do not echo untrusted proxy responses, request headers or credential material.
        let envelope: AdministrationResponse = response.json().await
            .map_err(|_| anyhow::anyhow!("Administration API returned HTTP {} without a valid response; verify the matching API version is deployed", status.as_u16()))?;
        administration_result(status, envelope)
    }
}

fn administration_result(
    status: reqwest::StatusCode,
    envelope: AdministrationResponse,
) -> anyhow::Result<Value> {
    if !status.is_success() || !envelope.success {
        let company = envelope.data.get("company").and_then(|value| {
            value
                .as_str()
                .or_else(|| value.get("id").and_then(Value::as_str))
        });
        let recovery = company
            .filter(|id| id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|id| format!(" (company: {id})"))
            .unwrap_or_default();
        return Err(AdministrationFailure {
            message: format!(
                "Administration failed (HTTP {}): {}{}",
                status.as_u16(),
                envelope.message,
                recovery
            ),
            data: envelope.data,
        }
        .into());
    }
    Ok(envelope.data)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_link_returns_recovery_identity_without_dumping_response_data() {
        let error=administration_result(reqwest::StatusCode::CONFLICT,AdministrationResponse{success:false,message:"initial setup incomplete".into(),data:serde_json::json!({"company":{"id":"0123456789abcdef01234567"},"unrelated":"must-not-print"})}).expect_err("failure").to_string();
        assert!(error.contains("0123456789abcdef01234567"));
        assert!(!error.contains("must-not-print"));
    }
    #[test]
    fn unsuccessful_envelope_is_not_treated_as_success() {
        assert!(
            administration_result(
                reqwest::StatusCode::OK,
                AdministrationResponse {
                    success: false,
                    message: "failed".into(),
                    data: Value::Null
                }
            )
            .is_err()
        );
        assert_eq!(
            administration_result(
                reqwest::StatusCode::OK,
                AdministrationResponse {
                    success: true,
                    message: "done".into(),
                    data: serde_json::json!({"connected":true})
                }
            )
            .expect("success")["connected"],
            true
        );
    }
}
