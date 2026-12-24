use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "emsys-config-auth-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir(&path).expect("fixture directory");
        Self(path)
    }
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_emsys-cli"));
        command
            .env_clear()
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env(
                "EMSYS_SESSION_FILE",
                self.0.join("must-not-use-session.json"),
            );
        command
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("cleanup fixture");
    }
}

fn run(mut command: Command) -> Output {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start CLI");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if child.try_wait().expect("poll CLI").is_some() {
            return child.wait_with_output().expect("CLI output");
        }
        if Instant::now() >= deadline {
            child.kill().expect("kill timed-out CLI");
            let _ = child.wait();
            panic!("migration CLI exceeded fixture deadline");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn server(status: u16) -> (String, mpsc::Receiver<String>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("local fixture");
    listener.set_nonblocking(true).expect("nonblocking fixture");
    let address = listener.local_addr().expect("address");
    let (sender, receiver) = mpsc::channel();
    let worker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "CLI did not contact local API");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept fixture: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("read timeout");
        let mut request = Vec::new();
        loop {
            let mut bytes = [0; 4096];
            let count = stream.read(&mut bytes).expect("request");
            assert!(count > 0);
            request.extend_from_slice(&bytes[..count]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
            assert!(request.len() < 65536);
        }
        sender
            .send(String::from_utf8(request).expect("headers"))
            .expect("send request");
        let body = if status == 200 {
            r#"{"success":true,"message":"complete","data":{"connected":true}}"#
        } else {
            r#"{"success":false,"message":"untrusted-body-fixture-token","error":"untrusted-body-fixture-token"}"#
        };
        write!(stream, "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).expect("response");
    });
    (format!("http://{address}/v1"), receiver, worker)
}

fn assert_no_session(path: &Path) {
    assert!(!path.join("must-not-use-session.json").exists());
    assert!(!path.join(".emsys").exists());
}

#[test]
fn dotenv_migration_works_without_login_or_firebase_client_keys() {
    for explicit in [false, true] {
        let fixture = Fixture::new();
        let (url, requests, worker) = server(200);
        let file = fixture
            .0
            .join(if explicit { "company.env" } else { ".env" });
        fs::write(
            &file,
            format!("EMSYS_API_URL={url}\nEMSYS_API_TOKEN=file-fixture-token\n"),
        )
        .expect("config");
        let mut command = fixture.command();
        if explicit {
            command.arg("--env").arg(&file);
        }
        let output = run({
            command.args(["db", "ping"]);
            command
        });
        worker.join().expect("server");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("single JSON"),
            serde_json::json!({"connected":true})
        );
        let request = requests
            .recv()
            .expect("captured request")
            .to_ascii_lowercase();
        assert!(request.starts_with("post /v1/platform/db/ping "));
        assert!(request.contains("authorization: bearer file-fixture-token"));
        assert!(!request.contains("x-company-id:"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("file-fixture-token"));
        assert_no_session(&fixture.0);
    }
}

#[test]
fn exported_token_overrides_dotenv_and_company_is_explicit() {
    let fixture = Fixture::new();
    let (url, requests, worker) = server(200);
    let file = fixture.0.join("company.env");
    fs::write(
        &file,
        format!("EMSYS_API_URL={url}\nEMSYS_API_TOKEN=file-fixture-token\n"),
    )
    .expect("config");
    let mut command = fixture.command();
    command
        .env("EMSYS_API_TOKEN", "exported-fixture-token")
        .arg("--env")
        .arg(file)
        .args(["db", "migrate", "--company", "0123456789abcdef01234567"]);
    let output = run(command);
    worker.join().expect("server");
    assert!(output.status.success());
    let request = requests.recv().expect("request").to_ascii_lowercase();
    assert!(request.starts_with("post /v1/platform/db/migrate "));
    assert!(request.contains("authorization: bearer exported-fixture-token"));
    assert!(!request.contains("file-fixture-token"));
    assert!(request.contains("x-company-id: 0123456789abcdef01234567"));
    assert_no_session(&fixture.0);
}

#[test]
fn expired_or_unprivileged_token_fails_without_login_or_secret_output() {
    for status in [401, 403] {
        let fixture = Fixture::new();
        let (url, requests, worker) = server(status);
        let mut command = fixture.command();
        command
            .env("EMSYS_API_URL", url)
            .env("EMSYS_API_TOKEN", "configured-fixture-token")
            .args(["db", "ping"]);
        let output = run(command);
        worker.join().expect("server");
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(&format!("HTTP {status}")));
        assert!(!error.contains("configured-fixture-token"));
        assert!(!error.contains("untrusted-body-fixture-token"));
        assert!(!error.contains("run `emsys-cli auth login`"));
        assert!(
            requests
                .recv()
                .expect("request")
                .contains("Bearer configured-fixture-token")
        );
        assert_no_session(&fixture.0);
    }
}

#[test]
fn missing_token_fails_before_network_even_when_a_session_file_exists() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("must-not-use-session.json"),
        "saved-session-must-not-be-used",
    )
    .expect("saved fixture");
    let mut command = fixture.command();
    command
        .env("EMSYS_API_URL", "http://127.0.0.1:1")
        .args(["db", "ping"]);
    let output = run(command);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("EMSYS_API_TOKEN"));
    assert!(!error.contains("saved-session-must-not-be-used"));
    assert!(!error.contains("auth login"));
    assert_eq!(
        fs::read_to_string(fixture.0.join("must-not-use-session.json")).expect("session unchanged"),
        "saved-session-must-not-be-used"
    );
}
