use emsys_cli::infrastructure::migration_config::MigrationConfig;
use std::{
    fs,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
fn directory() -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "native-emsys-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&path).unwrap();
    path
}
#[test]
fn native_capability_needs_no_credentials_or_go() {
    let result = Command::new(env!("CARGO_BIN_EXE_emsys-cli"))
        .env_clear()
        .arg("migration-info")
        .output()
        .unwrap();
    assert!(result.status.success());
    let value: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(value["transport"], "mongodb");
    assert_eq!(value["requiresApi"], false);
    assert_eq!(value["activitySourceVersion"], 1);
}
#[test]
fn existing_toml_loads_without_api_url_token_or_login() {
    let dir = directory();
    let path = dir.join("db.toml");
    fs::write(&path,"[mongo]\nuri='mongodb://127.0.0.1:27017'\ndb='emsys_codex_test'\nregistry_db='clientdb'\n[admin]\nuid='fixture-admin'\nservice_account='private.json'\n").unwrap();
    let config = MigrationConfig::load(Some(&path), None).unwrap();
    assert_eq!(config.connection.target_database, "emsys_codex_test");
    assert_eq!(config.connection.actor_uid, "fixture-admin");
    assert!(config.connection.service_account.ends_with("private.json"));
    assert!(!format!("{config:?}").contains("mongodb://"));
    fs::remove_dir_all(dir).unwrap();
}
#[test]
fn dotenv_loads_mongo_without_firebase_client_settings() {
    let dir = directory();
    let path = dir.join("migration.env");
    fs::write(
        &path,
        "MONGO_URI=mongodb://127.0.0.1:27017\nMONGO_CLIENT_DATABASE=clientdb\n",
    )
    .unwrap();
    let config = MigrationConfig::load(None, Some(&path)).unwrap();
    assert!(!config.connection.uri.is_empty());
    fs::remove_dir_all(dir).unwrap();
}
#[test]
fn registry_cannot_be_selected_as_tenant() {
    let dir = directory();
    let path = dir.join("db.toml");
    fs::write(
        &path,
        "[mongo]\nuri='mongodb://127.0.0.1:27017'\ndb='clientdb'\nregistry_db='clientdb'\n",
    )
    .unwrap();
    assert!(MigrationConfig::load(Some(&path), None).is_err());
    fs::remove_dir_all(dir).unwrap();
}
