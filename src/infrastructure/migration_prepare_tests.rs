use super::*;
use futures_util::{FutureExt, TryStreamExt};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

// Only a local protocol fixture is used; no Firebase credentials or Google calls.
struct IdentityFixture {
    origin: String,
    state: Arc<Mutex<Value>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl IdentityFixture {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(
            json!({"claims":{"unrelated":true},"profile":{},"failLink":false}),
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_state = state.clone();
        let worker_stop = stop.clone();
        let worker = thread::spawn(move || {
            while !worker_stop.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(v) => v,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("accept fixture request: {e}"),
                };
                // macOS can inherit O_NONBLOCK from the listener on accept.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).unwrap() == 0 {
                    continue;
                }
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse::<usize>().unwrap();
                    }
                }
                let mut raw = vec![0; length];
                reader.read_exact(&mut raw).unwrap();
                let body: Value = if raw.is_empty() {
                    json!({})
                } else {
                    serde_json::from_slice(&raw).unwrap()
                };
                let mut state = worker_state.lock().unwrap();
                let (status, response) = if first.contains("accounts:lookup") {
                    (
                        200,
                        json!({"users":[{"localId":"initial-admin","email":"admin@example.test","customAttributes":state["claims"].to_string()}]}),
                    )
                } else if first.starts_with("GET ") {
                    if state["profile"] == json!({}) {
                        (404, json!({}))
                    } else {
                        (200, state["profile"].clone())
                    }
                } else if first.starts_with("PATCH ") {
                    state["profile"] = body.clone();
                    (200, body)
                } else if first.contains("accounts:update") {
                    if state["failLink"] == true {
                        (503, json!({}))
                    } else {
                        state["claims"] =
                            serde_json::from_str(body["customAttributes"].as_str().unwrap())
                                .unwrap();
                        (200, json!({}))
                    }
                } else {
                    panic!("unexpected fixture request: {first}");
                };
                let response = response.to_string();
                write!(stream, "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            }
        });
        Self {
            origin,
            state,
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for IdentityFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}

#[tokio::test]
async fn fresh_cluster_prepare_and_recovery() -> Result<()> {
    if std::env::var("RUN_INTEGRATION_TESTS").as_deref() != Ok("true") {
        return Ok(());
    }
    ensure!(
        std::env::var("APP_ENV").as_deref() == Ok("codex"),
        "integration requires APP_ENV=codex"
    );
    // Fixed disposable endpoint, additionally verified before any database writes/drops.
    let connection = MigrationConnection {
        uri: "mongodb://127.0.0.1:27129/?directConnection=true".into(),
        registry_database: "clientdb".into(),
        target_database: "emsys_codex_test".into(),
        username: String::new(),
        password: String::new(),
        service_account: String::new(),
        firebase_config_dir: String::new(),
        auth_source: String::new(),
        replica_set: String::new(),
        actor_uid: String::new(),
    };
    let migration = NativeMigration::connect(connection).await?;
    let hello = migration
        .client
        .database("admin")
        .run_command(doc! {"hello":1})
        .await?;
    ensure!(
        hello.get_str("setName")? == "emsys-cli-test",
        "refusing non-disposable replica set"
    );
    let registry = migration.client.database("clientdb");
    let db = migration.client.database("emsys_codex_test");
    let databases = migration.client.list_database_names().await?;
    ensure!(
        !databases.contains(&"clientdb".into()) && !databases.contains(&"emsys_codex_test".into()),
        "test requires a fresh disposable cluster"
    );
    let fixture = IdentityFixture::start();
    let identity = FirebaseAdmin::for_test(fixture.origin.clone());
    let body = json!({"name":"Fresh Company","dbName":"emsys_codex_test","adminUid":"initial-admin","adminEmail":"admin@example.test","adminName":"Initial Administrator"});
    let outcome = std::panic::AssertUnwindSafe(async {
        // Failed identity validation must not create either database.
        let mut invalid = body.clone();
        invalid["adminEmail"] = json!("wrong@example.test");
        assert!(
            migration
                .prepare_with_identity(None, &invalid, &identity)
                .await
                .is_err()
        );
        assert!(
            !migration
                .client
                .list_database_names()
                .await?
                .contains(&"clientdb".into())
        );
        // A normal first invocation succeeds without a registry or company header.
        let fresh = migration
            .prepare_with_identity(None, &body, &identity)
            .await?;
        assert_eq!(fresh["firebaseLinked"], true);
        assert_eq!(fresh["resumed"], false);
        assert_eq!(fresh["administrator"]["uid"], "initial-admin");
        assert!(
            migration
                .client
                .list_database_names()
                .await?
                .contains(&"clientdb".into())
        );
        assert_inventory_schema(&migration, &db).await?;
        // Reset only this verified disposable cluster to exercise partial setup.
        db.drop().await?;
        registry.drop().await?;
        *fixture.state.lock().unwrap() =
            json!({"claims":{"unrelated":true},"profile":{},"failLink":false});
        // Fail the identity transaction after tenant setup; no user/branch/employee may leak.
        let mut invalid_branch = body.clone();
        invalid_branch["branchId"] = json!(65535);
        assert!(
            migration
                .prepare_with_identity(None, &invalid_branch, &identity)
                .await
                .is_err()
        );
        let tenant = registry
            .collection::<Document>("companies")
            .find_one(doc! {})
            .await?
            .context("registry was not created")?;
        let id = tenant.get_object_id("_id")?.to_hex();
        for collection in ["users", "employees", "branches", "activity_log"] {
            assert_eq!(
                db.collection::<Document>(collection)
                    .count_documents(doc! {})
                    .await?,
                0,
                "rollback {collection}"
            );
        }
        let mut resume = body.clone();
        resume["resume"] = json!(true);
        fixture.state.lock().unwrap()["failLink"] = json!(true);
        assert!(
            migration
                .prepare_with_identity(Some(&id), &resume, &identity)
                .await
                .unwrap_err()
                .to_string()
                .contains("Firebase linking failed")
        );
        fixture.state.lock().unwrap()["failLink"] = json!(false);
        let result = migration
            .prepare_with_identity(Some(&id), &resume, &identity)
            .await?;
        assert_eq!(result["company"]["id"], id);
        assert_eq!(result["firebaseLinked"], true);
        assert_eq!(result["administrator"]["role"]["id"], 1);
        let expected = NativeMigration::resources()?;
        let collections = db.list_collection_names().await?;
        for collection in expected["collections"].as_array().unwrap() {
            assert!(
                collections.contains(&collection.as_str().unwrap().to_string()),
                "missing {collection}"
            );
        }
        for collection in [
            "permissions",
            "roles",
            "accounts",
            "barcode_statuses",
            "employee_departments",
            "employee_titles",
            "reports",
        ] {
            assert!(
                db.collection::<Document>(collection)
                    .count_documents(doc! {})
                    .await?
                    > 0,
                "unseeded {collection}"
            );
        }
        let branch = db
            .collection::<Document>("branches")
            .find_one(doc! {})
            .await?
            .unwrap();
        assert_eq!(branch.get_str("code")?, "MAIN");
        let settings = branch.get_document("settings")?;
        assert_eq!(number(settings.get("roundDecimalPlaces")), Some(2));
        assert_eq!(number(settings.get("defaultLabelStatus")), Some(1));
        let indexes: Vec<_> = db
            .collection::<Document>("users")
            .list_indexes()
            .await?
            .try_collect()
            .await?;
        let uid_index = indexes
            .iter()
            .find(|index| {
                index.options.as_ref().and_then(|o| o.name.as_deref()) == Some("idx_users_uid")
            })
            .context("missing user UID index")?;
        assert_eq!(uid_index.keys, doc! {"uid":1});
        let employee = db
            .collection::<Document>("employees")
            .find_one(doc! {})
            .await?
            .context("missing administrator employee")?;
        assert_eq!(
            number(employee.get_document("user")?.get("_id")),
            result["administrator"]["id"].as_i64()
        );
        assert_eq!(
            number(employee.get_document("branch")?.get("_id")),
            number(branch.get("_id"))
        );
        for _ in 0..2 {
            migration
                .prepare_with_identity(Some(&id), &resume, &identity)
                .await?;
        }
        for collection in ["users", "employees", "branches", "activity_log"] {
            assert_eq!(
                db.collection::<Document>(collection)
                    .count_documents(doc! {})
                    .await?,
                1,
                "duplicate {collection}"
            );
        }
        assert_eq!(
            registry
                .collection::<Document>("companies")
                .count_documents(doc! {})
                .await?,
            1
        );
        {
            let state = fixture.state.lock().unwrap();
            assert_eq!(state["claims"]["companyId"], id);
            assert_eq!(state["claims"]["unrelated"], true);
            assert_eq!(state["profile"]["fields"]["companyId"]["stringValue"], id);
        }
        assert!(
            migration
                .prepare_with_identity(None, &body, &identity)
                .await
                .is_err()
        );
        let wrong = ObjectId::new().to_hex();
        assert!(
            migration
                .prepare_with_identity(Some(&wrong), &resume, &identity)
                .await
                .is_err()
        );
        let mut mismatch = resume.clone();
        mismatch["dbName"] = json!("other_tenant");
        assert!(
            migration
                .prepare_with_identity(Some(&id), &mismatch, &identity)
                .await
                .is_err()
        );
        let mut system = body.clone();
        system["dbName"] = json!("clientdb");
        assert!(
            migration
                .prepare_with_identity(None, &system, &identity)
                .await
                .is_err()
        );
        Ok(())
    })
    .catch_unwind()
    .await;
    db.drop().await?;
    registry.drop().await?;
    match outcome {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

async fn assert_inventory_schema(migration: &NativeMigration, db: &Database) -> Result<()> {
    let collections: Vec<_> = db.list_collections().await?.try_collect().await?;
    let resources = NativeMigration::resources()?;
    for (name, value) in resources["validators"].as_object().unwrap() {
        let spec = collections
            .iter()
            .find(|c| c.name == *name)
            .context("inventory collection missing")?;
        assert_eq!(
            spec.options.validator.as_ref(),
            Some(&bson_doc(value)?),
            "validator {name}"
        );
        assert_eq!(
            spec.options.validation_level,
            Some(mongodb::options::ValidationLevel::Strict)
        );
        assert_eq!(
            spec.options.validation_action,
            Some(mongodb::options::ValidationAction::Error)
        );
    }
    let items = db.collection::<Document>("inventory_items");
    let invalid = doc! {"_id":"incompatible-inventory"};
    let error = items.insert_one(&invalid).await.unwrap_err();
    assert!(
        matches!(error.kind.as_ref(), mongodb::error::ErrorKind::Write(mongodb::error::WriteFailure::WriteError(e)) if e.code == 121)
    );
    // Simulate a preexisting incompatible dataset. Preflight must preserve it
    // and leave a missing schema unmodified instead of hiding invalid history.
    items.drop().await?;
    db.create_collection("inventory_items").await?;
    items.insert_one(&invalid).await?;
    assert!(
        migration
            .indexes(db)
            .await
            .unwrap_err()
            .to_string()
            .contains("incompatible inventory records")
    );
    assert_eq!(items.find_one(doc! {}).await?, Some(invalid));
    let specs: Vec<_> = db
        .list_collections()
        .filter(doc! {"name":"inventory_items"})
        .await?
        .try_collect()
        .await?;
    assert!(specs[0].options.validator.is_none());
    Ok(())
}
