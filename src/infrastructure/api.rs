use reqwest::{Client, Method, RequestBuilder};
use thiserror::Error;

use crate::infrastructure::{
    auth::AuthSession,
    config::{ApiToken, AppConfig},
    session::{SessionError, SessionManager},
};

const COMPANY_HEADER: &str = "x-company-id";

#[derive(Debug, Clone)]
pub struct EmsysApiClient {
    http: Client,
    base_url: String,
    session: SessionManager,
    administration_token: Option<ApiToken>,
}

#[derive(Debug, Error)]
pub enum ApiError {
    #[error("EMSYS API request failed: {0}")]
    Request(#[from] reqwest::Error),

    #[error(transparent)]
    Session(#[from] SessionError),

    #[error("authenticated Firebase user has no companyId claim")]
    MissingCompany,

    #[error(
        "configure EMSYS_API_TOKEN in the environment or .env (tools also accepts api.access_token in db.toml); migration commands do not use auth login"
    )]
    MissingAdministrationToken,

    #[error("EMSYS API authentication verification failed with status {0}")]
    Verification(u16),
}

impl EmsysApiClient {
    pub fn new(config: &AppConfig) -> Self {
        Self {
            http: Client::new(),
            base_url: config.api_url.trim_end_matches('/').to_string(),
            session: SessionManager::new(&config.firebase),
            administration_token: config.administration_token.clone(),
        }
    }

    pub async fn verify_auth(&self) -> Result<AuthSession, ApiError> {
        let session = self.session.refresh().await?;
        let response = self
            .authenticated_request(Method::GET, "/users/me", &session.id_token)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            return Err(ApiError::Verification(status.as_u16()));
        }

        Ok(session)
    }

    pub async fn tenant_request(
        &self,
        method: Method,
        path: &str,
    ) -> Result<RequestBuilder, ApiError> {
        let session = self.session.refresh().await?;
        let company_id = session
            .company_id
            .as_deref()
            .ok_or(ApiError::MissingCompany)?;

        Ok(self.tenant_authenticated_request(method, path, &session.id_token, company_id))
    }

    /// Platform requests use the configured operator Firebase token and an explicit
    /// company selection; tenant membership claims do not grant these operations.
    pub async fn administration_request(
        &self,
        path: &str,
        company: Option<&str>,
    ) -> Result<RequestBuilder, ApiError> {
        let token = self
            .administration_token
            .as_ref()
            .ok_or(ApiError::MissingAdministrationToken)?;
        Ok(self.administration_authenticated_request(path, company, token.as_str()))
    }

    fn administration_authenticated_request(
        &self,
        path: &str,
        company: Option<&str>,
        token: &str,
    ) -> RequestBuilder {
        let request = self
            .authenticated_request(Method::POST, &format!("/platform/{path}"), token)
            .timeout(std::time::Duration::from_secs(310));
        match company {
            Some(company) => request.header(COMPANY_HEADER, company),
            None => request,
        }
    }

    fn tenant_authenticated_request(
        &self,
        method: Method,
        path: &str,
        id_token: &str,
        company_id: &str,
    ) -> RequestBuilder {
        self.authenticated_request(method, path, id_token)
            .header(COMPANY_HEADER, company_id)
    }

    fn authenticated_request(&self, method: Method, path: &str, id_token: &str) -> RequestBuilder {
        self.request(method, path).bearer_auth(id_token)
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let path = path.trim_start_matches('/');
        self.http
            .request(method, format!("{}/v1/{path}", self.base_url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::config::FirebaseConfig;

    fn client() -> EmsysApiClient {
        EmsysApiClient::new(&AppConfig {
            api_url: "https://api.embarqueros.com".into(),
            administration_token: None,
            migration: None,
            firebase: FirebaseConfig {
                web_api_key: "firebase-key".into(),
                project_id: "emsys-project".into(),
            },
        })
    }

    #[test]
    fn builds_v1_request_url() {
        let request = client()
            .request(Method::GET, "/users/me")
            .build()
            .expect("request should build");

        assert_eq!(
            request.url().as_str(),
            "https://api.embarqueros.com/v1/users/me"
        );
    }

    #[test]
    fn authenticated_request_adds_bearer_token_only() {
        let request = client()
            .authenticated_request(Method::GET, "/users/me", "test-token")
            .build()
            .expect("request should build");

        assert_eq!(
            request.headers().get("authorization").unwrap(),
            "Bearer test-token"
        );
        assert!(request.headers().get(COMPANY_HEADER).is_none());
    }

    #[test]
    fn tenant_authenticated_request_adds_auth_and_company_headers() {
        let request = client()
            .tenant_authenticated_request(
                Method::GET,
                "/income-statements",
                "test-token",
                "64d5c0b0d1eab2aaf30b1818",
            )
            .build()
            .expect("request should build");

        assert_eq!(
            request.headers().get("authorization").unwrap(),
            "Bearer test-token"
        );
        assert_eq!(
            request.headers().get(COMPANY_HEADER).unwrap(),
            "64d5c0b0d1eab2aaf30b1818"
        );
    }
    #[test]
    fn platform_request_uses_explicit_company_and_never_a_body_scope() {
        let request = client()
            .administration_authenticated_request(
                "db/migrate",
                Some("0123456789abcdef01234567"),
                "fixture-token",
            )
            .json(&serde_json::json!({}))
            .build()
            .expect("request");
        assert_eq!(
            request.url().as_str(),
            "https://api.embarqueros.com/v1/platform/db/migrate"
        );
        assert_eq!(
            request.headers().get("x-company-id").expect("company"),
            "0123456789abcdef01234567"
        );
        assert_eq!(
            request.headers().get("authorization").expect("auth"),
            "Bearer fixture-token"
        );
        let create = client()
            .administration_authenticated_request("tenant/create", None, "fixture-token")
            .build()
            .expect("create request");
        assert!(create.headers().get("x-company-id").is_none());
    }
}

#[cfg(test)]
mod configured_auth_tests {
    use super::*;
    use crate::infrastructure::config::FirebaseConfig;

    #[tokio::test]
    async fn platform_auth_never_falls_back_to_saved_sessions() {
        let config = AppConfig {
            api_url: "https://example.test".into(),
            firebase: FirebaseConfig {
                web_api_key: String::new(),
                project_id: String::new(),
            },
            administration_token: None,
            migration: None,
        };
        let result = EmsysApiClient::new(&config)
            .administration_request("db/ping", None)
            .await;
        assert!(matches!(result, Err(ApiError::MissingAdministrationToken)));
    }
}
