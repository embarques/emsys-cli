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

/// Read a bounded frozen source file; preserve JSON numeric text for money and IDs.
pub fn legacy_import_operation(
    company: String,
    input: &std::path::Path,
    apply: bool,
    activities: bool,
) -> anyhow::Result<AdministrationOperation> {
    use std::io::Read;
    const MAX_BYTES: u64 = 16 << 20;
    let file = std::fs::File::open(input)
        .map_err(|_| anyhow::anyhow!("cannot open legacy import input file"))?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "legacy import input exceeds 16 MiB"
    );
    let source: Value = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("legacy import input must contain one valid JSON value"))?;
    let (path, body) = if activities {
        let rows = source
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("expected an activity array"))?;
        anyhow::ensure!(
            !rows.is_empty() && rows.len() <= 1000,
            "expected 1 to 1000 activities"
        );
        (
            "db/import-legacy-user-activities",
            serde_json::json!({"activityBatch": source, "apply": apply}),
        )
    } else {
        let rows = source
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("expected a complete employee extract"))?;
        anyhow::ensure!(
            source.get("success").and_then(Value::as_bool) == Some(true)
                && !rows.is_empty()
                && source.get("totalCount").and_then(Value::as_u64) == Some(rows.len() as u64),
            "expected a successful, complete nonempty employee extract"
        );
        (
            "db/import-legacy-employees",
            serde_json::json!({"employeeExtract": source, "apply": apply}),
        )
    };
    Ok(AdministrationOperation::new(path, Some(company), body))
}

#[cfg(test)]
mod migration_tests {
    use super::*;
    use std::io::Write;

    fn source_file(contents: &[u8]) -> (std::path::PathBuf, std::fs::File) {
        let path = std::env::temp_dir().join(format!(
            "emsys-migration-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("fixture");
        file.write_all(contents).expect("write fixture");
        (path, file)
    }
    #[test]
    fn imports_preserve_source_numbers_and_explicit_apply() {
        let raw = br#"[{"id":9007199254740993,"amount":123456789012345.12345678}]"#;
        let (path, file) = source_file(raw);
        drop(file);
        let operation =
            legacy_import_operation("0123456789abcdef01234567".into(), &path, true, true)
                .expect("import");
        std::fs::remove_file(path).expect("cleanup");
        assert_eq!(operation.path, "db/import-legacy-user-activities");
        assert_eq!(
            operation.body["activityBatch"],
            serde_json::from_slice::<Value>(raw).expect("source JSON")
        );
        assert_eq!(
            operation.body["activityBatch"][0]["id"].as_u64(),
            Some(9_007_199_254_740_993)
        );
        assert_eq!(
            operation.body["activityBatch"][0]["amount"].to_string(),
            "123456789012345.12345678"
        );
        assert_eq!(operation.body["apply"], true);
        assert!(operation.body.get("actorUid").is_none());
    }
    #[test]
    fn rejects_invalid_or_incomplete_source_before_network_work() {
        for (raw, activities) in [
            ("[]", true),
            ("{}", true),
            ("[1] {}", true),
            (
                r#"{"success":true,"totalCount":2,"data":[{"id":1}]}"#,
                false,
            ),
            (
                r#"{"success":false,"totalCount":1,"data":[{"id":1}]}"#,
                false,
            ),
        ] {
            let (path, file) = source_file(raw.as_bytes());
            drop(file);
            assert!(
                legacy_import_operation(
                    "0123456789abcdef01234567".into(),
                    &path,
                    false,
                    activities
                )
                .is_err()
            );
            std::fs::remove_file(path).expect("cleanup");
        }
    }
    #[test]
    fn employee_preview_keeps_complete_extract() {
        let raw = br#"{"success":true,"totalCount":1,"data":[{"id":37,"name":"Fixture"}]}"#;
        let (path, file) = source_file(raw);
        drop(file);
        let operation =
            legacy_import_operation("0123456789abcdef01234567".into(), &path, false, false)
                .expect("preview");
        std::fs::remove_file(path).expect("cleanup");
        assert_eq!(operation.path, "db/import-legacy-employees");
        assert_eq!(operation.body["employeeExtract"]["data"][0]["id"], 37);
        assert_eq!(operation.body["apply"], false);
    }
    #[test]
    fn bounds_source_size_and_activity_count() {
        let (path, file) = source_file(b"[]");
        file.set_len((16 << 20) + 1).expect("oversize fixture");
        drop(file);
        assert!(legacy_import_operation("company".into(), &path, false, true).is_err());
        std::fs::remove_file(path).expect("cleanup");
        let (path, file) = source_file(
            serde_json::to_string(&vec![serde_json::json!({"id":1}); 1001])
                .expect("rows")
                .as_bytes(),
        );
        drop(file);
        assert!(legacy_import_operation("company".into(), &path, false, true).is_err());
        std::fs::remove_file(path).expect("cleanup");
    }
}
