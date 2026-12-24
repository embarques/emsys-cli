use std::{collections::HashMap, env, path::Path};

use thiserror::Error;

const EMSYS_API_URL: &str = "EMSYS_API_URL";
const EMSYS_API_TOKEN: &str = "EMSYS_API_TOKEN";
const FIREBASE_WEB_API_KEY: &str = "FIREBASE_WEB_API_KEY";
const FIREBASE_PROJECT_ID: &str = "FIREBASE_PROJECT_ID";

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub api_url: String,
    pub firebase: FirebaseConfig,
    pub administration_token: Option<ApiToken>,
    pub migration: Option<crate::infrastructure::migration_config::MigrationConfig>,
}

/// Configured bearer credentials are kept in memory and never included in Debug.
#[derive(Clone)]
pub struct ApiToken(String);

impl std::fmt::Debug for ApiToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[redacted]")
    }
}

impl ApiToken {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone)]
pub struct FirebaseConfig {
    pub web_api_key: String,
    pub project_id: String,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("could not read or parse the specified environment file")]
    EnvFile,

    #[error("missing required environment variable: {0}")]
    Missing(&'static str),

    #[error("invalid configuration value: {0}")]
    Invalid(&'static str),
}

impl AppConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_env_file(None)
    }

    pub fn from_env_file(path: Option<&Path>) -> Result<Self, ConfigError> {
        Self::load(path, false)
    }

    /// Migration commands use configured credentials without a saved login session.
    pub fn administration_from_env_file(path: Option<&Path>) -> Result<Self, ConfigError> {
        Self::load(path, true)
    }

    fn load(path: Option<&Path>, administration: bool) -> Result<Self, ConfigError> {
        let mut values = HashMap::new();
        if let Some(path) = path {
            for entry in dotenvy::from_path_iter(path).map_err(|_| ConfigError::EnvFile)? {
                let (key, value) = entry.map_err(|_| ConfigError::EnvFile)?;
                values.entry(key).or_insert(value);
            }
        } else {
            dotenvy::dotenv().ok();
        }
        let value = |name| {
            env::var(name)
                .ok()
                .or_else(|| values.get(name).cloned())
                .ok_or(ConfigError::Missing(name))
        };
        if administration {
            return Self::from_administration_values(
                value(EMSYS_API_URL)?,
                value(EMSYS_API_TOKEN)?,
            );
        }
        Self::from_values(
            value(EMSYS_API_URL)?,
            value(FIREBASE_WEB_API_KEY)?,
            value(FIREBASE_PROJECT_ID)?,
        )
    }

    fn from_administration_values(api_url: String, token: String) -> Result<Self, ConfigError> {
        let url = reqwest::Url::parse(&api_url).map_err(|_| ConfigError::Invalid(EMSYS_API_URL))?;
        let local_http = url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if url.host_str().is_none()
            || (url.scheme() != "https" && !local_http)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ConfigError::Invalid(EMSYS_API_URL));
        }
        let token = token.trim();
        if token.is_empty() {
            return Err(ConfigError::Missing(EMSYS_API_TOKEN));
        }
        if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(ConfigError::Invalid(EMSYS_API_TOKEN));
        }
        let base = api_url.trim_end_matches('/');
        Ok(Self {
            api_url: base.strip_suffix("/v1").unwrap_or(base).to_string(),
            firebase: FirebaseConfig {
                web_api_key: String::new(),
                project_id: String::new(),
            },
            administration_token: Some(ApiToken(token.to_string())),
            migration: None,
        })
    }

    fn from_values(
        api_url: String,
        firebase_web_api_key: String,
        firebase_project_id: String,
    ) -> Result<Self, ConfigError> {
        let config = Self {
            api_url,
            administration_token: None,
            migration: None,
            firebase: FirebaseConfig {
                web_api_key: firebase_web_api_key,
                project_id: firebase_project_id,
            },
        };

        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.api_url.trim().is_empty()
            || !(self.api_url.starts_with("http://") || self.api_url.starts_with("https://"))
        {
            return Err(ConfigError::Invalid(EMSYS_API_URL));
        }

        if self.firebase.web_api_key.trim().is_empty() {
            return Err(ConfigError::Invalid(FIREBASE_WEB_API_KEY));
        }

        if self.firebase.project_id.trim().is_empty() {
            return Err(ConfigError::Invalid(FIREBASE_PROJECT_ID));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_configuration() {
        let config = AppConfig::from_values(
            "http://localhost:8080".into(),
            "firebase-key".into(),
            "emsys-project".into(),
        )
        .expect("valid config should pass");

        assert_eq!(config.api_url, "http://localhost:8080");
        assert_eq!(config.firebase.project_id, "emsys-project");
    }

    #[test]
    fn rejects_invalid_api_url() {
        let error = AppConfig::from_values(
            "localhost:8080".into(),
            "firebase-key".into(),
            "emsys-project".into(),
        )
        .expect_err("invalid URL should fail");

        assert_eq!(error, ConfigError::Invalid(EMSYS_API_URL));
    }

    #[test]
    fn rejects_empty_firebase_key() {
        let error = AppConfig::from_values(
            "https://api.embarqueros.com".into(),
            "   ".into(),
            "emsys-project".into(),
        )
        .expect_err("empty Firebase key should fail");

        assert_eq!(error, ConfigError::Invalid(FIREBASE_WEB_API_KEY));
    }

    #[test]
    fn rejects_empty_project_id() {
        let error = AppConfig::from_values(
            "https://api.embarqueros.com".into(),
            "firebase-key".into(),
            "".into(),
        )
        .expect_err("empty project ID should fail");

        assert_eq!(error, ConfigError::Invalid(FIREBASE_PROJECT_ID));
    }
}

#[cfg(test)]
mod administration_tests {
    use super::*;

    #[test]
    fn accepts_token_without_firebase_signin_configuration_and_redacts_debug() {
        let config = AppConfig::from_administration_values(
            "https://example.test/v1/".into(),
            "fixture-secret-token".into(),
        )
        .expect("migration config");
        assert_eq!(config.api_url, "https://example.test");
        assert!(config.firebase.web_api_key.is_empty());
        assert!(config.firebase.project_id.is_empty());
        assert!(!format!("{config:?}").contains("fixture-secret-token"));
        let client = crate::infrastructure::api::EmsysApiClient::new(&config);
        assert!(!format!("{client:?}").contains("fixture-secret-token"));
    }

    #[test]
    fn rejects_missing_and_malformed_tokens_without_echoing_them() {
        for token in [
            "",
            "  ",
            "private\nheader",
            "private token",
            "private\u{7f}token",
        ] {
            let error =
                AppConfig::from_administration_values("https://example.test".into(), token.into())
                    .expect_err("reject token");
            assert!(matches!(
                error,
                ConfigError::Missing(EMSYS_API_TOKEN) | ConfigError::Invalid(EMSYS_API_TOKEN)
            ));
            assert!(!error.to_string().contains("private"));
        }
    }

    #[test]
    fn rejects_unsafe_token_destinations_without_echoing_url_credentials() {
        for url in [
            "http://example.test",
            "https://user:private@example.test",
            "https://example.test?token=private",
            "https://example.test#private",
            "file:///private",
        ] {
            let error = AppConfig::from_administration_values(url.into(), "fixture-token".into())
                .expect_err("reject URL");
            assert_eq!(error, ConfigError::Invalid(EMSYS_API_URL));
            assert!(!error.to_string().contains("private"));
        }
    }
}
