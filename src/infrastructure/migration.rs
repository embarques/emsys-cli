use super::{migration_config::MigrationConnection, migration_firebase::FirebaseAdmin};
use anyhow::{Context, Result, bail, ensure};
use mongodb::{
    Client, ClientSession, Database,
    bson::{Bson, DateTime, Document, doc, oid::ObjectId},
    options::{ClientOptions, ReturnDocument},
};
use serde_json::{Value, json};
use std::{collections::HashSet, ops::AsyncFnMut, time::Duration};

pub struct NativeMigration {
    pub(crate) client: Client,
    pub(crate) config: MigrationConnection,
}
pub(crate) fn number(value: Option<&Bson>) -> Option<i64> {
    match value? {
        Bson::Int32(v) => Some(i64::from(*v)),
        Bson::Int64(v) => Some(*v),
        _ => None,
    }
}
pub(crate) fn string(doc: &Document, key: &str) -> String {
    doc.get_str(key).unwrap_or_default().trim().to_string()
}
pub(crate) fn bson_doc(value: &Value) -> Result<Document> {
    match Bson::try_from(value.clone())
        .map_err(|_| anyhow::anyhow!("invalid migration JSON document"))?
    {
        Bson::Document(v) => Ok(v),
        _ => bail!("migration payload must be an object"),
    }
}
pub(crate) fn json_value(value: Bson) -> Value {
    match value {
        Bson::ObjectId(id) => json!(id.to_hex()),
        Bson::DateTime(date) => json!(date.try_to_rfc3339_string().unwrap_or_default()),
        Bson::Document(document) => Value::Object(
            document
                .into_iter()
                .map(|(key, value)| {
                    (
                        if key == "_id" { "id".into() } else { key },
                        json_value(value),
                    )
                })
                .collect(),
        ),
        Bson::Array(items) => Value::Array(items.into_iter().map(json_value).collect()),
        other => other.into_relaxed_extjson(),
    }
}
pub(crate) fn snapshot(user: &Document) -> Document {
    let mut actor = Document::new();
    for key in ["_id", "uid", "name", "email", "userName", "fullName"] {
        if let Some(value) = user.get(key) {
            actor.insert(key, value.clone());
        }
    }
    if string(&actor, "name").is_empty() {
        for key in ["fullName", "userName", "email"] {
            let name = string(user, key);
            if !name.is_empty() {
                actor.insert("name", name);
                break;
            }
        }
    }
    actor
}
pub(crate) fn sequence() -> Document {
    doc! {"prefix":"","suffix":"","start_value":1000_i64,"last_used_value":999_i64,"max_value":9999_i64,"padding_length":4,"is_active":false}
}

impl NativeMigration {
    pub async fn connect(config: MigrationConnection) -> Result<Self> {
        // SCRAM options are validated during parsing, so separate credentials
        // must be present in the URI before asking the driver to parse it.
        let (scheme, remainder) = config
            .uri
            .split_once("://")
            .context("MongoDB URI must include its scheme")?;
        let authority = remainder.split(['/', '?', '#']).next().unwrap_or_default();
        let uri = if !config.username.is_empty() && !authority.contains('@') {
            let encode = |value: &str| -> String {
                value
                    .bytes()
                    .map(|byte| {
                        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                            char::from(byte).to_string()
                        } else {
                            format!("%{byte:02X}")
                        }
                    })
                    .collect()
            };
            format!(
                "{scheme}://{}:{}@{remainder}",
                encode(&config.username),
                encode(&config.password)
            )
        } else {
            config.uri.clone()
        };
        // Match pg2mongo's URI sanitizer: Studio 3T metadata is not a
        // MongoDB driver option. Preserve every actual connection option.
        let uri = if let Some((base, query)) = uri.split_once('?') {
            let query = query
                .split('&')
                .filter(|pair| {
                    let key = pair.split('=').next().unwrap_or_default();
                    !key.to_ascii_lowercase().starts_with("3t.")
                })
                .collect::<Vec<_>>()
                .join("&");
            if query.is_empty() {
                base.to_string()
            } else {
                format!("{base}?{query}")
            }
        } else {
            uri
        };
        let mut options = ClientOptions::parse(&uri).await.map_err(|_| {
            anyhow::anyhow!("invalid MongoDB connection settings (check URI options and DNS)")
        })?;
        options.connect_timeout = Some(Duration::from_secs(10));
        options.server_selection_timeout = Some(Duration::from_secs(10));
        options.max_pool_size = Some(10);
        if let Some(credential) = options.credential.as_mut()
            && !config.auth_source.is_empty()
        {
            credential.source = Some(config.auth_source.clone());
        }
        if !config.replica_set.is_empty() {
            options.repl_set_name = Some(config.replica_set.clone());
        }
        let client =
            Client::with_options(options).context("could not initialize MongoDB client")?;
        client
            .database(&config.registry_database)
            .run_command(doc! {"ping":1})
            .await
            .context("MongoDB connection failed")?;
        Ok(Self { client, config })
    }
    pub(crate) async fn company(&self, id: &str) -> Result<(Document, Database)> {
        let id = ObjectId::parse_str(id).context("select one company ObjectID, never all")?;
        ensure!(
            id != ObjectId::from_bytes([0; 12]),
            "zero company ID is invalid"
        );
        let registry = self
            .client
            .database(&self.config.registry_database)
            .collection::<Document>("companies");
        let company = registry
            .find_one(doc! {"_id":id})
            .await?
            .context("registered company not found")?;
        let name = string(&company, "dbName");
        ensure!(
            !name.is_empty()
                && name != self.config.registry_database
                && !["admin", "local", "config"].contains(&name.as_str()),
            "company must resolve to a tenant database"
        );
        ensure!(
            self.config.target_database.is_empty() || name == self.config.target_database,
            "registered company differs from configured mongo.db"
        );
        ensure!(
            registry
                .count_documents(doc! {"dbName":&name})
                .limit(2)
                .await?
                == 1,
            "database must have exactly one registered company"
        );
        Ok((company, self.client.database(&name)))
    }
    pub(crate) async fn transaction<T, F>(&self, mut work: F) -> Result<T>
    where
        F: for<'a> AsyncFnMut(&'a mut ClientSession) -> Result<T>,
    {
        for attempt in 0..3 {
            let mut session = self.client.start_session().await?;
            session.start_transaction().await?;
            match work(&mut session).await {
                Ok(value) => {
                    for commit_attempt in 0..3 {
                        match session.commit_transaction().await {
                            Ok(()) => return Ok(value),
                            Err(error)
                                if error.contains_label("UnknownTransactionCommitResult")
                                    && commit_attempt < 2 =>
                            {
                                continue;
                            }
                            Err(error) => return Err(error.into()),
                        }
                    }
                }
                Err(error) => {
                    let retry = error
                        .downcast_ref::<mongodb::error::Error>()
                        .is_some_and(|e| e.contains_label("TransientTransactionError"));
                    let _ = session.abort_transaction().await;
                    if !retry || attempt == 2 {
                        return Err(error);
                    }
                }
            }
        }
        bail!("migration transaction could not commit; retry the same input")
    }
    pub(crate) async fn next_id(
        &self,
        db: &Database,
        name: &str,
        max: i64,
        session: &mut ClientSession,
    ) -> Result<i64> {
        let highest = db
            .collection::<Document>(name)
            .find_one(doc! {"_id":{"$type":["int","long"]}})
            .sort(doc! {"_id":-1})
            .projection(doc! {"_id":1})
            .session(&mut *session)
            .await?
            .and_then(|d| number(d.get("_id")))
            .unwrap_or(0);
        ensure!(highest < max, "numeric ID sequence is exhausted");
        let counters = db.collection::<Document>("counters");
        let sequence = format!("{name}_id");
        counters
            .update_one(
                doc! {"_id":&sequence},
                doc! {"$max":{"sequenceValue":highest}},
            )
            .upsert(true)
            .session(&mut *session)
            .await?;
        let result = counters
            .find_one_and_update(
                doc! {"_id":&sequence},
                doc! {"$inc":{"sequenceValue":1_i64}},
            )
            .return_document(ReturnDocument::After)
            .session(session)
            .await?
            .context("counter allocation failed")?;
        let id = number(result.get("sequenceValue")).context("counter is not an integer")?;
        ensure!(id > 0 && id <= max, "numeric ID sequence exhausted");
        Ok(id)
    }
    pub(crate) async fn actor(
        &self,
        db: &Database,
        session: &mut ClientSession,
    ) -> Result<Document> {
        ensure!(
            !self.config.actor_uid.is_empty(),
            "set admin.uid or transfer.employee_actor_uid in db.toml for audit writes"
        );
        let user = db
            .collection::<Document>("users")
            .find_one(doc! {"uid":&self.config.actor_uid,"active":true})
            .session(session)
            .await?
            .context("configured audit user must be active in the selected tenant")?;
        Ok(snapshot(&user))
    }
    pub(crate) async fn audit(
        &self,
        db: &Database,
        session: &mut ClientSession,
        actor: &Document,
        subject: (&str, Bson),
        action: &str,
        message: &str,
    ) -> Result<()> {
        let (collection, id) = subject;
        db.collection::<Document>("activity_log").insert_one(doc!{"action":action,"collection":collection,"documentId":id,"description":message,"createdAt":DateTime::now(),"userId":string(actor,"uid"),"user":actor.clone()}).session(session).await?;
        Ok(())
    }
    pub async fn execute(&self, path: &str, company: Option<&str>, body: &Value) -> Result<Value> {
        if path == "db/ping" {
            return Ok(json!({"connected":true}));
        }
        if path == "tenant/create" {
            return self.create_tenant(body).await;
        }
        if path == "db/prepare" {
            return self.prepare(company, body).await;
        }
        let id = company.context("one company ObjectID is required")?;
        let (tenant, db) = self.company(id).await?;
        match path {
            "db/migrate" => {
                self.migrate(&db, &tenant).await?;
                Ok(json!({"company":id,"migrated":true}))
            }
            "db/migrate-loan-ids" => {
                let mut result = self
                    .migrate_loan_ids(&db, body["apply"].as_bool().unwrap_or(false))
                    .await?;
                result["companyId"] = json!(id);
                Ok(result)
            }
            "db/seed" => {
                self.seed(
                    &db,
                    body.get("target").and_then(Value::as_str).unwrap_or("all"),
                )
                .await?;
                Ok(json!({"company":id,"seeded":true}))
            }
            "db/import-legacy-employees" => self.import_employees(&db, id, body).await,
            "db/import-legacy-user-activities" => self.import_activities(&db, id, body).await,
            "catalog/request" => self.catalog(&db, body).await,
            "user/create" | "user/sync-firebase" => {
                self.provision_user(&db, id, body, path == "user/create")
                    .await
            }
            _ => bail!("unsupported direct migration operation"),
        }
    }
    pub(crate) fn resources() -> Result<Value> {
        Ok(serde_json::from_str(include_str!(
            "migration_catalog.json"
        ))?)
    }
    pub(crate) fn resource_documents(key: &str) -> Result<Vec<Document>> {
        Self::resources()?[key]
            .as_array()
            .context("missing embedded migration catalog")?
            .iter()
            .map(bson_doc)
            .collect()
    }
    pub(crate) async fn require_empty(&self, name: &str) -> Result<()> {
        ensure!(
            !name.is_empty()
                && name.len() <= 63
                && name.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "invalid tenant database name"
        );
        ensure!(
            name != self.config.registry_database && !["admin", "local", "config"].contains(&name),
            "tenant database cannot be the registry/system database"
        );
        ensure!(
            self.config.target_database.is_empty() || name == self.config.target_database,
            "requested database differs from mongo.db"
        );
        let db = self.client.database(name);
        for collection in db.list_collection_names().await? {
            ensure!(
                db.collection::<Document>(&collection)
                    .count_documents(doc! {})
                    .limit(1)
                    .await?
                    == 0,
                "target database is not empty; use an explicit reviewed resume"
            )
        }
        Ok(())
    }
    pub(crate) async fn create_tenant(&self, body: &Value) -> Result<Value> {
        let name = body["name"].as_str().unwrap_or_default().trim();
        let database = body["dbName"].as_str().unwrap_or_default().trim();
        ensure!(
            !name.is_empty() && name.len() <= 200,
            "company name required"
        );
        let registry = self
            .client
            .database(&self.config.registry_database)
            .collection::<Document>("companies");
        ensure!(
            registry
                .count_documents(doc! {"dbName":database})
                .limit(1)
                .await?
                == 0,
            "tenant database is already registered"
        );
        self.require_empty(database).await?;
        let db = self.client.database(database);
        let mut existing: HashSet<String> = db.list_collection_names().await?.into_iter().collect();
        for item in Self::resources()?["collections"]
            .as_array()
            .context("collection catalog missing")?
        {
            let collection = item.as_str().context("invalid collection catalog")?;
            if existing.insert(collection.into()) {
                db.create_collection(collection).await?;
            }
        }
        self.indexes(&db).await?;
        self.seed(
            &db,
            if body
                .get("seedAuth")
                .and_then(Value::as_bool)
                .unwrap_or(true)
            {
                "all"
            } else {
                "catalogs"
            },
        )
        .await?;
        let mut company = doc! {"_id":ObjectId::new(),"name":name,"dbName":database,"createdAt":DateTime::now(),"invoice_sequence":sequence()};
        if let Some(phone) = body
            .get("phoneNumber")
            .and_then(Value::as_str)
            .filter(|p| !p.trim().is_empty())
        {
            company.insert(
                "phones",
                vec![doc! {"type":"business","number":phone.trim(),"isPrimary":true}],
            );
        }
        registry.insert_one(&company).await?;
        Ok(json!({"company":json_value(Bson::Document(company)),"database":database}))
    }
    fn validate_prepare(body: &Value) -> Result<()> {
        let uid = body["adminUid"].as_str().unwrap_or_default().trim();
        let email = body["adminEmail"].as_str().unwrap_or_default().trim();
        let name = body["name"].as_str().unwrap_or_default().trim();
        ensure!(
            !uid.is_empty() && uid.len() <= 128 && email.contains('@') && !name.is_empty(),
            "valid administrator UID/email and company name are required"
        );
        Ok(())
    }
    async fn prepare(&self, company: Option<&str>, body: &Value) -> Result<Value> {
        Self::validate_prepare(body)?;
        let identity = FirebaseAdmin::load(&self.config).await?;
        self.prepare_with_identity(company, body, &identity).await
    }
    async fn prepare_with_identity(
        &self,
        company: Option<&str>,
        body: &Value,
        identity: &FirebaseAdmin,
    ) -> Result<Value> {
        Self::validate_prepare(body)?;
        let uid = body["adminUid"].as_str().unwrap_or_default().trim();
        let email = body["adminEmail"].as_str().unwrap_or_default().trim();
        let name = body["name"].as_str().unwrap_or_default().trim();
        let database = body["dbName"].as_str().unwrap_or_default().trim();
        let resume = body["resume"].as_bool().unwrap_or(false);
        let mut tenant = if resume {
            let (tenant, _) = self
                .company(company.context("resume requires an expected company ID")?)
                .await?;
            ensure!(
                string(&tenant, "name") == name && string(&tenant, "dbName") == database,
                "resume company name/database mismatch"
            );
            tenant
        } else {
            self.require_empty(database).await?;
            doc! {}
        };
        let expected = tenant
            .get_object_id("_id")
            .ok()
            .map(|id| id.to_hex())
            .unwrap_or_default();
        identity.validate(uid, email, &expected).await?;
        let db = self.client.database(database);
        self.preflight_admin(&db, body).await?;
        if tenant.is_empty() {
            let result = self
                .create_tenant(&json!({"name":name,"dbName":database,"seedAuth":true}))
                .await?;
            let id = result["company"]["id"]
                .as_str()
                .context("created company ID missing")?;
            tenant = self.company(id).await?.0;
        }
        self.migrate(&db, &tenant).await?;
        self.seed(&db, "chart-accounts").await?;
        self.financial_controls(&db).await?;
        let (administrator, employee) = self
            .transaction(async |session| self.prepare_identity(&db, body, session).await)
            .await?;
        let id = tenant.get_object_id("_id")?.to_hex();
        identity.link(uid,email,&string(&administrator,"name"),&id).await.map_err(|_|anyhow::anyhow!("company {id} is prepared but Firebase linking failed; retry the same db prepare with --resume --company {id}"))?;
        Ok(
            json!({"company":json_value(Bson::Document(tenant)),"database":database,"administrator":json_value(Bson::Document(administrator)),"employeeId":employee,"resumed":resume,"firebaseLinked":true}),
        )
    }
    async fn preflight_admin(&self, db: &Database, body: &Value) -> Result<()> {
        let uid = body["adminUid"].as_str().unwrap_or_default();
        let email = body["adminEmail"].as_str().unwrap_or_default();
        if let Some(user) = db
            .collection::<Document>("users")
            .find_one(doc! {"uid":uid})
            .await?
        {
            ensure!(
                user.get_bool("active").unwrap_or(false)
                    && string(&user, "email").eq_ignore_ascii_case(email)
                    && user
                        .get_document("role")
                        .ok()
                        .and_then(|r| number(r.get("_id")))
                        == Some(1),
                "existing administrator identity/role does not match"
            );
            if let Some(branch) = body
                .get("branchId")
                .and_then(Value::as_i64)
                .filter(|v| *v != 0)
            {
                ensure!(
                    user.get_document("branch")
                        .ok()
                        .and_then(|r| number(r.get("_id")))
                        == Some(branch),
                    "administrator branch differs from request"
                );
            }
        }
        ensure!(
            db.collection::<Document>("users")
                .count_documents(doc! {"role._id":1,"uid":{"$exists":true,"$nin":["",uid]}})
                .limit(1)
                .await?
                == 0,
            "tenant already has a different Firebase-linked Administrator"
        );
        Ok(())
    }
    async fn prepare_identity(
        &self,
        db: &Database,
        body: &Value,
        session: &mut ClientSession,
    ) -> Result<(Document, i64)> {
        let uid = body["adminUid"].as_str().context("admin UID required")?;
        let email = body["adminEmail"]
            .as_str()
            .context("admin email required")?;
        let display = body["adminName"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(email);
        let role = db
            .collection::<Document>("roles")
            .find_one(doc! {"_id":1,"name":"Administrador","active":true,"systemRole":true})
            .session(&mut *session)
            .await?
            .context("protected Administrator role required")?;
        let permissions = role
            .get_array("permissions")?
            .iter()
            .filter_map(|v| v.as_document())
            .filter_map(|d| d.get("_id").cloned())
            .collect::<Vec<_>>();
        ensure!(
            !permissions.is_empty()
                && db
                    .collection::<Document>("permissions")
                    .count_documents(doc! {"_id":{"$nin":permissions}})
                    .session(&mut *session)
                    .await?
                    == 0,
            "Administrator lacks required seeded permissions"
        );
        let users = db.collection::<Document>("users");
        if let Some(existing) = users
            .find_one(doc! {"uid":uid})
            .session(&mut *session)
            .await?
        {
            ensure!(
                existing.get_bool("active").unwrap_or(false)
                    && string(&existing, "email").eq_ignore_ascii_case(email),
                "existing administrator identity mismatch"
            );
            let id = number(existing.get("_id")).context("numeric administrator ID required")?;
            let mut cursor = db
                .collection::<Document>("employees")
                .find(doc! {"user._id":id,"active":true})
                .limit(2)
                .session(&mut *session)
                .await?;
            let mut employees = Vec::new();
            while let Some(employee) = cursor.next(&mut *session).await.transpose()? {
                employees.push(employee)
            }
            ensure!(
                employees.len() == 1,
                "administrator must have exactly one active linked employee"
            );
            return Ok((
                existing,
                number(employees[0].get("_id")).context("employee ID invalid")?,
            ));
        }
        ensure!(
            users
                .count_documents(doc! {"email":email})
                .limit(1)
                .session(&mut *session)
                .await?
                == 0,
            "administrator email belongs to another user; reconcile explicitly"
        );
        let id = self.next_id(db, "users", 65535, session).await?;
        let now = DateTime::now();
        let actor = doc! {"_id":id as i32,"uid":uid,"name":display,"email":email};
        let branch_id = body["branchId"].as_i64().unwrap_or(0);
        let branch = if branch_id > 0 {
            db.collection::<Document>("branches")
                .find_one(doc! {"_id":branch_id})
                .session(&mut *session)
                .await?
                .context("selected branch is absent from tenant")?
        } else {
            let id = self.next_id(db, "branches", 65535, session).await?;
            let branch = doc! {"_id":id as i32,"name":body["name"].as_str().unwrap_or("Office"),"type":"office","code":"MAIN","settings":{"roundDecimalPlaces":2,"defaultLabelStatus":1},"active":true,"createdAt":now,"updatedAt":now,"createdBy":actor.clone(),"updatedBy":actor.clone()};
            db.collection::<Document>("branches")
                .insert_one(&branch)
                .session(&mut *session)
                .await?;
            branch
        };
        let branch_ref = doc! {"_id":branch.get("_id").context("branch ID absent")?.clone(),"name":string(&branch,"name")};
        let user = doc! {"_id":id as i32,"uid":uid,"name":display,"email":email,"active":true,"branch":branch_ref.clone(),"role":{"_id":1,"name":"Administrador"},"createdAt":now,"updatedAt":now,"createdBy":actor.clone(),"updatedBy":actor.clone()};
        users.insert_one(&user).session(&mut *session).await?;
        let employee = self.next_id(db, "employees", 65535, session).await?;
        let mut employee_branch = branch_ref;
        employee_branch.insert("code", string(&branch, "code"));
        db.collection::<Document>("employees").insert_one(doc!{"_id":employee as i32,"name":display,"email":email,"active":true,"startDate":now,"user":{"_id":id as i32,"name":display},"branch":employee_branch,"createdAt":now,"updatedAt":now,"createdBy":actor.clone(),"updatedBy":actor.clone()}).session(&mut *session).await?;
        self.audit(
            db,
            session,
            &actor,
            ("users", Bson::Int32(id as i32)),
            "CREATE",
            "Prepared initial tenant administrator and linked employee",
        )
        .await?;
        Ok((user, employee))
    }
    async fn provision_user(
        &self,
        db: &Database,
        company: &str,
        body: &Value,
        create: bool,
    ) -> Result<Value> {
        let uid = body["uid"].as_str().context("Firebase UID is required")?;
        let identity = FirebaseAdmin::load(&self.config).await?;
        let user = if create {
            let email = body["email"].as_str().context("email is required")?;
            identity.validate(uid, email, company).await?;
            self.transaction(async |session|{
                let users=db.collection::<Document>("users");ensure!(users.count_documents(doc!{"uid":uid}).limit(1).session(&mut *session).await?==0,"user exists; use user sync-firebase");
                let branch_id=body["branchId"].as_i64().context("branch ID required")?;let branch=db.collection::<Document>("branches").find_one(doc!{"_id":branch_id}).session(&mut *session).await?.context("branch is absent from tenant")?;
                let role=db.collection::<Document>("roles").find_one(doc!{"name":body["roleName"].as_str().unwrap_or("Administrador"),"active":true}).session(&mut *session).await?.context("active role required")?;
                let id=self.next_id(db,"users",65535,session).await?;let now=DateTime::now();let user=doc!{"_id":id as i32,"uid":uid,"email":email,"name":email,"active":true,"branch":{"_id":branch.get("_id").unwrap().clone(),"name":string(&branch,"name")},"role":{"_id":role.get("_id").unwrap().clone(),"name":string(&role,"name")},"createdAt":now,"updatedAt":now};users.insert_one(&user).session(session).await?;Ok(user)
            }).await?
        } else {
            db.collection::<Document>("users")
                .find_one(doc! {"uid":uid,"active":true})
                .await?
                .context("active user not found in tenant")?
        };
        identity
            .validate(uid, &string(&user, "email"), company)
            .await?;
        identity
            .link(
                uid,
                &string(&user, "email"),
                &string(&user, "name"),
                company,
            )
            .await?;
        Ok(json_value(Bson::Document(user)))
    }
}

#[cfg(test)]
#[path = "migration_prepare_tests.rs"]
mod prepare_tests;
