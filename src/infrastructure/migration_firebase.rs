use super::migration_config::MigrationConnection;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) struct FirebaseAdmin {
    http: reqwest::Client,
    token: String,
    project: String,
    #[cfg(test)]
    test_origin: Option<String>,
}
#[derive(Deserialize)]
struct ServiceAccount {
    project_id: String,
    client_email: String,
    private_key: String,
}
#[derive(Serialize)]
struct Assertion<'a> {
    iss: &'a str,
    scope: &'a str,
    aud: &'a str,
    iat: u64,
    exp: u64,
}
impl FirebaseAdmin {
    #[cfg(test)]
    pub(crate) fn for_test(origin: String) -> Self {
        Self {
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .expect("local Firebase fixture client"),
            token: "test-credential".into(),
            project: "test-project".into(),
            test_origin: Some(origin),
        }
    }
    fn endpoint(&self, url: String) -> String {
        #[cfg(test)]
        if let Some(origin) = &self.test_origin {
            let path = url
                .split_once(".googleapis.com")
                .expect("Google endpoint")
                .1;
            return format!("{origin}{path}");
        }
        url
    }
    pub async fn load(config: &MigrationConnection) -> Result<Self> {
        let path = if !config.service_account.is_empty() {
            std::path::PathBuf::from(&config.service_account)
        } else {
            let directory = if config.firebase_config_dir.is_empty() {
                "configs"
            } else {
                &config.firebase_config_dir
            };
            let mut files=std::fs::read_dir(directory).context("configure admin.service_account in db.toml or FIREBASE_SERVICE_ACCOUNT_JSON in .env")?
                .filter_map(|e|e.ok()).map(|e|e.path()).filter(|p|p.file_name().and_then(|n|n.to_str()).is_some_and(|s|s.contains("-firebase-adminsdk-")&&s.ends_with(".json"))).collect::<Vec<_>>();
            ensure!(
                files.len() == 1,
                "select one authorized Firebase Admin SDK JSON using admin.service_account or FIREBASE_SERVICE_ACCOUNT_JSON"
            );
            files.remove(0)
        };
        let raw = std::fs::read(&path)
            .map_err(|_| anyhow::anyhow!("cannot read Firebase Admin SDK credential file"))?;
        let account: ServiceAccount = serde_json::from_slice(&raw)
            .map_err(|_| anyhow::anyhow!("invalid Firebase Admin SDK JSON"))?;
        ensure!(
            !account.project_id.is_empty() && !account.client_email.is_empty(),
            "Firebase credential project and client email required"
        );
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(account.private_key.as_bytes())
            .map_err(|_| anyhow::anyhow!("invalid Firebase service-account signing key"))?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let assertion=jsonwebtoken::encode(&jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),&Assertion{iss:&account.client_email,scope:"https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/firebase",aud:"https://oauth2.googleapis.com/token",iat:now,exp:now+3600},&key).map_err(|_|anyhow::anyhow!("could not authorize Firebase service account"))?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let response = http
            .post("https://oauth2.googleapis.com/token")
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await
            .map_err(|_| {
                anyhow::anyhow!("Firebase service-account authorization request failed")
            })?;
        ensure!(
            response.status().is_success(),
            "Firebase service-account authorization failed; check IAM credentials"
        );
        let value: Value = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("invalid Firebase authorization response"))?;
        let token = value["access_token"]
            .as_str()
            .context("Firebase authorization response has no credential")?
            .to_string();
        Ok(Self {
            http,
            token,
            project: account.project_id,
            #[cfg(test)]
            test_origin: None,
        })
    }
    async fn lookup(&self, uid: &str) -> Result<Value> {
        let url = self.endpoint(format!(
            "https://identitytoolkit.googleapis.com/v1/projects/{}/accounts:lookup",
            self.project
        ));
        let response = self
            .http
            .post(url)
            .bearer_auth(&self.token)
            .json(&json!({"localId":[uid]}))
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Firebase identity lookup failed"))?;
        ensure!(
            response.status().is_success(),
            "Firebase identity lookup was denied"
        );
        let body: Value = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("invalid Firebase identity response"))?;
        let users = body["users"]
            .as_array()
            .context("Firebase identity not found")?;
        ensure!(
            users.len() == 1,
            "one existing Firebase identity is required"
        );
        Ok(users[0].clone())
    }
    fn company(existing: &Value, expected: &str) -> Result<()> {
        if let Some(value) = existing.get("companyId").filter(|v| !v.is_null()) {
            let current = value
                .as_str()
                .context("existing Firebase company association is not a string")?;
            ensure!(
                current.is_empty() || current == expected,
                "Firebase identity is linked to another company; reconcile explicitly"
            );
        }
        Ok(())
    }
    fn profile_url(&self, uid: &str) -> Result<reqwest::Url> {
        let mut url = reqwest::Url::parse(&self.endpoint(format!(
            "https://firestore.googleapis.com/v1/projects/{}/databases/(default)/documents/users/",
            self.project
        )))?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid Firebase project URL"))?
            .pop_if_empty()
            .push(uid);
        Ok(url)
    }
    async fn profile(&self, uid: &str) -> Result<Value> {
        let response = self
            .http
            .get(self.profile_url(uid)?)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Firebase profile lookup failed"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(json!({}));
        }
        ensure!(
            response.status().is_success(),
            "Firebase profile lookup was denied"
        );
        response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("invalid Firebase profile response"))
    }
    fn validate_profile(profile: &Value, uid: &str, company: &str) -> Result<()> {
        for (field, expected) in [("uid", uid), ("companyId", company)] {
            if let Some(value) = profile
                .get("fields")
                .and_then(|v| v.get(field))
                .filter(|v| v.get("nullValue").is_none())
            {
                let actual = value["stringValue"]
                    .as_str()
                    .context("existing Firebase profile identity field is not a string")?;
                ensure!(
                    actual.is_empty() || actual == expected,
                    "Firebase profile UID/company conflicts with the requested identity"
                );
            }
        }
        Ok(())
    }
    pub async fn validate(&self, uid: &str, email: &str, company: &str) -> Result<()> {
        let record = self.lookup(uid).await?;
        ensure!(
            record["localId"].as_str() == Some(uid)
                && !record["disabled"].as_bool().unwrap_or(false)
                && record["email"]
                    .as_str()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case(email.trim())),
            "Firebase UID/email must match one enabled identity"
        );
        let claims: Value =
            serde_json::from_str(record["customAttributes"].as_str().unwrap_or("{}"))
                .map_err(|_| anyhow::anyhow!("invalid existing Firebase custom claims"))?;
        Self::company(&claims, company)?;
        Self::validate_profile(&self.profile(uid).await?, uid, company)
    }
    pub async fn link(&self, uid: &str, email: &str, name: &str, company: &str) -> Result<()> {
        self.validate(uid, email, company).await?;
        let profile = self.profile(uid).await?;
        Self::validate_profile(&profile, uid, company)?;
        let mut fields = json!({"uid":{"stringValue":uid},"companyId":{"stringValue":company},"email":{"stringValue":email}});
        if profile["fields"]["name"]["stringValue"]
            .as_str()
            .is_none_or(|v| v.trim().is_empty())
        {
            fields["name"] = json!({"stringValue":if name.is_empty(){email}else{name}});
        }
        let mut url = self.profile_url(uid)?;
        for key in fields.as_object().context("profile fields invalid")?.keys() {
            url.query_pairs_mut()
                .append_pair("updateMask.fieldPaths", key);
        }
        if let Some(updated) = profile["updateTime"].as_str() {
            url.query_pairs_mut()
                .append_pair("currentDocument.updateTime", updated);
        } else {
            url.query_pairs_mut()
                .append_pair("currentDocument.exists", "false");
        }
        let response = self
            .http
            .patch(url)
            .bearer_auth(&self.token)
            .json(&json!({"fields":fields}))
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Firebase profile merge failed"))?;
        ensure!(
            response.status().is_success(),
            "Firebase profile changed or merge was denied; retry the same identity"
        );
        let record = self.lookup(uid).await?;
        let mut claims: Value =
            serde_json::from_str(record["customAttributes"].as_str().unwrap_or("{}"))?;
        Self::company(&claims, company)?;
        claims["companyId"] = json!(company);
        let response = self
            .http
            .post(self.endpoint(format!(
                "https://identitytoolkit.googleapis.com/v1/projects/{}/accounts:update",
                self.project
            )))
            .bearer_auth(&self.token)
            .json(&json!({"localId":uid,"customAttributes":serde_json::to_string(&claims)?}))
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Firebase claims link failed; retry the same identity"))?;
        ensure!(
            response.status().is_success(),
            "Firebase claims link was denied; retry the same identity"
        );
        Ok(())
    }
}
