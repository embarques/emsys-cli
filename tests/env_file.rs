use std::{fs, process::Command, time::SystemTime};

#[test]
fn explicit_env_file_is_global_and_respects_exported_values() {
    let directory = std::env::temp_dir().join(format!(
        "emsys-env-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&directory).unwrap();
    let file = directory.join("company settings.env");
    fs::write(&file, "EMSYS_API_URL=https://example.test\nFIREBASE_WEB_API_KEY=test-key\nFIREBASE_PROJECT_ID=test-project\n").unwrap();
    let run = |flag: &str, path: &std::path::Path, override_url: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_emsys-cli"));
        command
            .env_clear()
            .current_dir(&directory)
            .args(["version", flag])
            .arg(path);
        if let Some(url) = override_url {
            command.env("EMSYS_API_URL", url);
        }
        command.output().unwrap()
    };
    for flag in ["--env", "--env-file"] {
        let result = run(flag, &file, None);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let overridden = run("--env", &file, Some("invalid-exported-url"));
    assert!(!overridden.status.success());
    assert!(String::from_utf8_lossy(&overridden.stderr).contains("EMSYS_API_URL"));

    // Explicit paths must fail even when an automatic .env could supply settings.
    fs::copy(&file, directory.join(".env")).unwrap();
    let missing = run("--env", &directory.join("missing.env"), None);
    assert!(!missing.status.success());
    fs::write(&file, "SECRET=\"private-do-not-print\n").unwrap();
    let malformed = run("--env", &file, None);
    let error = String::from_utf8_lossy(&malformed.stderr);
    assert!(!malformed.status.success());
    assert!(error.contains("environment file"));
    assert!(!error.contains("private-do-not-print"));
    fs::remove_dir_all(directory).unwrap();
}
