use serde::Serialize;
use std::{
    collections::HashMap,
    env,
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationConnection {
    pub uri: String,
    pub username: String,
    pub password: String,
    pub registry_database: String,
    pub target_database: String,
    pub service_account: String,
    pub firebase_config_dir: String,
    pub auth_source: String,
    pub replica_set: String,
    pub actor_uid: String,
}
impl std::fmt::Debug for MigrationConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MigrationConnection { credentials: [redacted] }")
    }
}
#[derive(Debug, Clone)]
pub struct MigrationConfig {
    pub connection: MigrationConnection,
}

impl MigrationConfig {
    pub fn load(config: Option<&Path>, env_file: Option<&Path>) -> anyhow::Result<Self> {
        let mut file_values = HashMap::new();
        let dotenv = env_file.map(PathBuf::from).or_else(|| {
            let mut dir = env::current_dir().ok()?;
            loop {
                let path = dir.join(".env");
                if path.is_file() {
                    return Some(path);
                }
                if !dir.pop() {
                    return None;
                }
            }
        });
        if let Some(path) = dotenv {
            for entry in dotenvy::from_path_iter(path)
                .map_err(|_| anyhow::anyhow!("cannot read migration environment file"))?
            {
                let (key, value) =
                    entry.map_err(|_| anyhow::anyhow!("invalid migration environment file"))?;
                file_values.entry(key).or_insert(value);
            }
        }
        let value = |names: &[&str]| -> String {
            names
                .iter()
                .find_map(|name| env::var(name).ok().filter(|v| !v.trim().is_empty()))
                .or_else(|| {
                    names.iter().find_map(|name| {
                        file_values
                            .get(*name)
                            .cloned()
                            .filter(|v| !v.trim().is_empty())
                    })
                })
                .unwrap_or_default()
        };
        let automatic = if config.is_none() && env_file.is_none() {
            env::current_dir()
                .ok()
                .map(|p| p.join("db.toml"))
                .filter(|p| p.is_file())
                .or_else(|| {
                    env::var_os("HOME")
                        .map(|p| PathBuf::from(p).join("db.toml"))
                        .filter(|p| p.is_file())
                })
        } else {
            None
        };
        let selected = config.map(PathBuf::from).or(automatic);
        let document = if let Some(path) = selected.as_ref() {
            let text = std::fs::read_to_string(path)
                .map_err(|_| anyhow::anyhow!("cannot read migration db.toml"))?;
            text.parse::<toml::Value>()
                .map_err(|_| anyhow::anyhow!("invalid migration db.toml"))?
        } else {
            toml::Value::Table(Default::default())
        };
        let setting = |section: &str, key: &str, fallback: String| -> anyhow::Result<String> {
            match document.get(section).and_then(|v| v.get(key)) {
                Some(toml::Value::String(v)) => Ok(v.trim().to_string()),
                Some(_) => {
                    anyhow::bail!("migration configuration {section}.{key} must be a string")
                }
                None => Ok(fallback),
            }
        };
        let uri = setting("mongo", "uri", value(&["MONGODB_URI", "MONGO_URI"]))?;
        anyhow::ensure!(
            uri.starts_with("mongodb://") || uri.starts_with("mongodb+srv://"),
            "Set mongo.uri in db.toml or MONGO_URI in .env to the MongoDB connection URI"
        );
        let mut registry = setting(
            "mongo",
            "registry_db",
            value(&["MONGO_CLIENT_DATABASE", "MONGO_DATABASE", "DATABASE_NAME"]),
        )?;
        if registry.is_empty() {
            registry = "clientdb".into();
        }
        anyhow::ensure!(
            !["admin", "local", "config"].contains(&registry.as_str()),
            "registry database cannot be a MongoDB system database"
        );
        let target = setting("mongo", "db", String::new())?;
        anyhow::ensure!(
            target.is_empty()
                || (target != registry && !["admin", "local", "config"].contains(&target.as_str())),
            "mongo.db must identify a tenant database, never the registry/system database"
        );
        let resolve = |path: String| -> String {
            if path.is_empty() {
                return path;
            }
            let expanded = if let Some(tail) = path.strip_prefix("~/") {
                PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(tail)
            } else {
                PathBuf::from(&path)
            };
            if expanded.is_absolute() {
                return expanded.to_string_lossy().into_owned();
            }
            selected
                .as_ref()
                .and_then(|p| p.parent())
                .map(|p| p.join(&expanded))
                .unwrap_or(expanded)
                .to_string_lossy()
                .into_owned()
        };
        Ok(Self {
            connection: MigrationConnection {
                uri,
                username: setting("mongo", "username", value(&["MONGO_USERNAME"]))?,
                password: setting("mongo", "password", value(&["MONGO_PASSWORD"]))?,
                registry_database: registry,
                target_database: target,
                service_account: resolve(setting(
                    "admin",
                    "service_account",
                    value(&[
                        "FIREBASE_SERVICE_ACCOUNT_JSON",
                        "GOOGLE_APPLICATION_CREDENTIALS",
                    ]),
                )?),
                firebase_config_dir: resolve(value(&["FIREBASE_CONFIG_DIR"])),
                auth_source: setting("mongo", "auth_source", value(&["MONGO_AUTH_SOURCE"]))?,
                replica_set: setting("mongo", "replica_set", value(&["MONGO_REPLICA_SET"]))?,
                actor_uid: setting("transfer", "employee_actor_uid", String::new())?
                    .trim()
                    .to_string(),
            },
        }
        .with_actor(setting("admin", "uid", String::new())?))
    }
    fn with_actor(mut self, fallback: String) -> Self {
        if self.connection.actor_uid.is_empty() {
            self.connection.actor_uid = fallback;
        }
        self
    }
}
