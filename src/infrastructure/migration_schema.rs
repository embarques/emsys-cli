use super::migration::{NativeMigration, bson_doc, number, sequence, string};
use anyhow::{Context, Result, ensure};
use futures_util::TryStreamExt;
use mongodb::{
    Database, IndexModel,
    bson::{Bson, Document, doc},
    options::IndexOptions,
};
impl NativeMigration {
    pub(crate) async fn indexes(&self, db: &Database) -> Result<()> {
        self.inventory_schema(db).await?;
        let resources = Self::resources()?;
        for entry in resources["indexes"]
            .as_array()
            .context("index catalog missing")?
        {
            let collection = entry["collection"].as_str().context("invalid collection")?;
            let mut keys = Document::new();
            for pair in entry["keys"].as_array().context("invalid keys")? {
                keys.insert(
                    pair[0].as_str().context("invalid key")?,
                    pair[1].as_i64().context("invalid direction")? as i32,
                );
            }
            let raw = &entry["options"];
            if collection == "complaints" && raw["name"] == "idx_complaints_number" {
                self.complaint_number_index(db).await?;
                continue;
            }
            let mut options = IndexOptions::default();
            options.name = raw["name"].as_str().map(str::to_string);
            options.unique = raw["unique"].as_bool();
            options.sparse = raw["sparse"].as_bool();
            if let Some(value) = raw.get("partialfilterexpression").filter(|v| !v.is_null()) {
                options.partial_filter_expression = Some(bson_doc(value)?);
            }
            if let Some(value) = raw.get("collation").filter(|v| !v.is_null()) {
                let mut value = value.clone();
                if let Some(map) = value.as_object_mut() {
                    map.retain(|_, v| !v.is_null());
                }
                options.collation = Some(mongodb::bson::from_document(bson_doc(&value)?)?);
            }
            db.collection::<Document>(collection).create_index(IndexModel::builder().keys(keys).options(options).build()).await.with_context(||format!("index migration for {collection} failed; reconcile existing index options before retrying"))?;
        }
        Ok(())
    }
    // Match API provisioning: preflight every existing inventory collection before
    // installing strict validators or changing indexes. Never rewrite bad records.
    async fn inventory_schema(&self, db: &Database) -> Result<()> {
        let resources = Self::resources()?;
        let validators = resources["validators"]
            .as_object()
            .context("inventory validator catalog missing")?;
        let existing = db.list_collection_names().await?;
        for (name, value) in validators {
            if existing.contains(name) {
                let validator = bson_doc(value)?;
                ensure!(
                    db.collection::<Document>(name)
                        .count_documents(doc! {"$nor":[validator]})
                        .limit(1)
                        .await?
                        == 0,
                    "{name} contains incompatible inventory records; use a new inventory dataset or an explicitly reviewed migration; no schema or indexes were changed"
                );
            }
        }
        for (name, value) in validators {
            let command = if existing.contains(name) {
                "collMod"
            } else {
                "create"
            };
            let mut request = doc! {command:name};
            request.insert("validator", bson_doc(value)?);
            request.insert("validationLevel", "strict");
            request.insert("validationAction", "error");
            db.run_command(request)
                .await
                .with_context(|| format!("inventory schema migration for {name} failed"))?;
        }
        Ok(())
    }
    // Preserve the API's upgrade order: establish sparse uniqueness before
    // retiring the historical full unique index, with no uniqueness gap.
    async fn complaint_number_index(&self, db: &Database) -> Result<()> {
        const LEGACY: &str = "idx_complaints_number";
        const REPLACEMENT: &str = "idx_complaints_legacy_number_sparse";
        let collection = db.collection::<Document>("complaints");
        let command_code = |error: &mongodb::error::Error, code| matches!(error.kind.as_ref(), mongodb::error::ErrorKind::Command(command) if command.code == code);
        let mut legacy_sparse = None;
        let mut replacement_present = false;
        match collection.list_indexes().await {
            Ok(mut cursor) => {
                while let Some(index) = cursor.try_next().await? {
                    let options = index
                        .options
                        .as_ref()
                        .context("complaint index options missing")?;
                    let name = options.name.as_deref().unwrap_or_default();
                    if name != LEGACY && name != REPLACEMENT {
                        continue;
                    }
                    ensure!(
                        index.keys.len() == 1
                            && number(index.keys.get("complaintNumber")) == Some(1)
                            && options.unique == Some(true)
                            && options
                                .partial_filter_expression
                                .as_ref()
                                .is_none_or(Document::is_empty)
                            && options.collation.is_none()
                            && options.expire_after.is_none()
                            && options.hidden != Some(true),
                        "complaint number index {name} has incompatible options"
                    );
                    let sparse = options.sparse == Some(true);
                    if name == LEGACY {
                        legacy_sparse = Some(sparse);
                    } else {
                        ensure!(sparse, "complaint number replacement index must be sparse");
                        replacement_present = true;
                    }
                }
            }
            Err(error) if command_code(&error, 26) => {}
            Err(error) => return Err(error).context("list complaint number indexes"),
        }
        if legacy_sparse == Some(true) {
            return Ok(());
        }
        if !replacement_present {
            collection
                .create_index(
                    IndexModel::builder()
                        .keys(doc! {"complaintNumber": 1})
                        .options(
                            IndexOptions::builder()
                                .name(REPLACEMENT.to_string())
                                .unique(true)
                                .sparse(true)
                                .build(),
                        )
                        .build(),
                )
                .await
                .context("create sparse complaint number index")?;
        }
        if legacy_sparse == Some(false)
            && let Err(error) = collection.drop_index(LEGACY).await
            && !command_code(&error, 27)
        {
            return Err(error).context("retire non-sparse complaint number index");
        }
        Ok(())
    }
    pub(crate) async fn seed(&self, db: &Database, target: &str) -> Result<()> {
        ensure!(
            [
                "all",
                "catalogs",
                "permissions",
                "roles",
                "chart-accounts",
                "barcode-statuses",
                "employee-catalogs",
                "reports",
                "financial-controls"
            ]
            .contains(&target),
            "unknown seed target"
        );
        if target == "financial-controls" {
            return self.financial_controls(db).await;
        }
        let groups = [
            ("permissions", "permissions", "permissions"),
            ("roles", "roles", "roles"),
            ("accounts", "accounts", "chart-accounts"),
            ("departments", "employee_departments", "employee-catalogs"),
            ("titles", "employee_titles", "employee-catalogs"),
            ("reports", "reports", "reports"),
            ("barcodeStatuses", "barcode_statuses", "barcode-statuses"),
        ];
        for (key, collection, kind) in groups {
            if target != "all"
                && target != kind
                && !(target == "catalogs" && !["permissions", "roles"].contains(&kind))
            {
                continue;
            }
            for mut item in Self::resource_documents(key)? {
                let id = if key == "reports" {
                    item.get("key").cloned()
                } else {
                    item.get("_id").cloned()
                }
                .context("seed identity missing")?;
                let field = if key == "reports" { "key" } else { "_id" };
                if key == "accounts"
                    && let Some(existing) = db
                        .collection::<Document>(collection)
                        .find_one(doc! {field:id.clone()})
                        .await?
                {
                    ensure!(
                        string(&existing, "name") == string(&item, "name"),
                        "system account identity collision; reconcile before seeding"
                    );
                }
                if key == "roles" && number(item.get("_id")) == Some(1) {
                    let mut cursor = db
                        .collection::<Document>("permissions")
                        .find(doc! {})
                        .projection(doc! {"_id":1})
                        .batch_size(200)
                        .await?;
                    let mut grants = Vec::new();
                    while let Some(grant) = cursor.try_next().await? {
                        grants.push(Bson::Document(
                            doc! {"_id":grant.get("_id").context("permission ID missing")?.clone()},
                        ));
                    }
                    item.insert("permissions", grants);
                    item.insert("systemRole", true);
                }
                if key == "accounts" {
                    item = item
                        .into_iter()
                        .filter(|(key, _)| {
                            [
                                "_id",
                                "name",
                                "type",
                                "displayName",
                                "description",
                                "default",
                                "systemAccount",
                                "branchAccount",
                                "parentAccount",
                                "templateLayer",
                                "templateVersion",
                                "classification",
                                "subType",
                                "codeRange",
                                "customizationPolicy",
                                "nonPosting",
                            ]
                            .contains(&key.as_str())
                        })
                        .collect();
                    item.insert("branchAccount", false);
                }
                item.remove("_id");
                let update = doc! {"$set":item};
                db.collection::<Document>(collection)
                    .update_one(doc! {field:id}, update)
                    .upsert(true)
                    .await?;
            }
        }
        Ok(())
    }
    pub(crate) async fn financial_controls(&self, db: &Database) -> Result<()> {
        let banks = vec![
            "CHECK",
            "CHEQUE",
            "ZELLE",
            "DEPOSIT",
            "CREDIT-CARD",
            "DEBIT-CARD",
            "WIRE",
        ];
        ensure!(db.collection::<Document>("journals").count_documents(doc!{"paymentMethod.name":{"$in":banks.clone()},"transactionType":{"$in":["PAYMENT","INITIAL-PAYMENT"]},"invoicePaymentApplied":{"$exists":false}}).limit(1).await?==0,"historical bank receipts lack application evidence; review before migration");
        let present = |field: &str| doc! {"$ne":[{"$ifNull":[field,Bson::Null]},Bson::Null]};
        let original = doc! {"$or":[present("$voidedAt"),present("$reversedAt"),doc!{"$in":["$transactionStatus",["VOIDED","REVERSED"]]}]};
        let inactive = doc! {"$or":[original.clone(),present("$reversalOf")]};
        let verified = doc! {"$or":[doc!{"$eq":["$reconciliationStatus","RECONCILED"]},present("$reconciledAt")]};
        let reconciliation = doc! {"$cond":[verified,"RECONCILED",{"$cond":[original,"NOT_REQUIRED","OUTSTANDING"]}]};
        let status = doc! {"$cond":[present("$voidedAt"),"VOIDED",{"$cond":[present("$reversedAt"),"REVERSED","ACTIVE"]}]};
        let clearance = doc! {"$cond":[inactive,"NOT_REQUIRED",{"$cond":[{"$in":["$paymentMethod.name",banks.clone()]},"OUTSTANDING","NOT_REQUIRED"]}]};
        db.collection::<Document>("journals").update_many(doc!{},vec![doc!{"$set":{
            "version":{"$ifNull":["$version",1]},"transactionStatus":{"$ifNull":["$transactionStatus",status]},
            "reconciliationStatus":{"$ifNull":["$reconciliationStatus",reconciliation.clone()]},"clearanceStatus":{"$ifNull":["$clearanceStatus",clearance]}
        }}]).await?;
        db.collection::<Document>("journals").update_many(doc!{"$or":[
            {"transactionStatus":{"$in":["VOIDED","REVERSED"]}},{"voidedAt":{"$type":"date"}},
            {"reversedAt":{"$type":"date"}},{"reversalOf":{"$exists":true,"$ne":Bson::Null}},
            {"paymentMethod.name":{"$nin":banks}},{"transactionType":{"$in":["DISCOUNT","SURCHARGE","VOID","REVERSAL"]}}
        ]},vec![doc!{"$set":{"clearanceStatus":"NOT_REQUIRED","reconciliationStatus":reconciliation}}]).await?;
        Ok(())
    }
    pub(crate) async fn migrate(&self, db: &Database, tenant: &Document) -> Result<()> {
        // Fail before writes rather than silently applying an incomplete historical conversion.
        for collection in ["routes", "vehicle_routes"] {
            ensure!(
                db.collection::<Document>(collection)
                    .count_documents(doc! {"route":{"$exists":true}})
                    .limit(1)
                    .await?
                    == 0,
                "legacy route/crew references require reconciliation before migration"
            );
        }
        self.migrate_loan_ids(db, true).await?;
        self.indexes(db).await?;
        self.seed(db, "all").await?;
        self.client.database(&self.config.registry_database).collection::<Document>("companies").update_one(doc!{"_id":tenant.get("_id").context("company ID missing")?.clone(),"invoice_sequence":Bson::Null},doc!{"$set":{"invoice_sequence":sequence()}}).await?;
        db.collection::<Document>("user_preferences")
            .update_many(
                doc! {"user._id":{"$exists":false}},
                vec![doc! {"$set":{"user":{"_id":"$_id"}}}],
            )
            .await?;
        db.collection::<Document>("invoices").update_many(doc!{"reservedAt":{"$exists":true,"$ne":Bson::Null},"$or":[{"numberSource":{"$exists":false}},{"numberSource":Bson::Null},{"numberSource":""}]},doc!{"$set":{"numberSource":"SYSTEM"}}).await?;
        for collection in [
            "users",
            "employees",
            "branches",
            "roles",
            "containers",
            "deliveries",
        ] {
            let maximum = db
                .collection::<Document>(collection)
                .find_one(doc! {"_id":{"$type":["int","long"]}})
                .sort(doc! {"_id":-1})
                .projection(doc! {"_id":1})
                .await?
                .and_then(|d| number(d.get("_id")))
                .unwrap_or(0);
            db.collection::<Document>("counters")
                .update_one(
                    doc! {"_id":format!("{collection}_id")},
                    doc! {"$max":{"sequenceValue":maximum}},
                )
                .upsert(true)
                .await?;
        }
        Ok(())
    }
}
