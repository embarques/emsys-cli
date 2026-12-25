use super::{
    administration::AdministrationFailure,
    migration::{NativeMigration, json_value, number, snapshot, string},
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::TryStreamExt;
use mongodb::{
    ClientSession, Database,
    bson::{Bson, DateTime, Document, doc},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::Write,
};
fn date(value: &str) -> Result<DateTime> {
    if let Ok(value) = chrono::DateTime::parse_from_rfc3339(value) {
        return Ok(DateTime::from_millis(value.timestamp_millis()));
    }
    let value =
        chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").context("invalid migration date")?;
    Ok(DateTime::from_millis(
        value
            .and_hms_opt(0, 0, 0)
            .context("invalid date")?
            .and_utc()
            .timestamp_millis(),
    ))
}

fn activity_creator(row: &Value) -> Result<i64> {
    if row["created_by_id"].is_null() {
        return Ok(0);
    }
    row["created_by_id"]
        .as_i64()
        .filter(|id| *id >= 0)
        .context("activity created_by_id must be a nonnegative integer")
}

fn activity_actor_name(row: &Value) -> &str {
    ["user", "created_by", "source_username"]
        .into_iter()
        .filter_map(|key| row[key].as_str())
        .find(|name| !name.trim().is_empty())
        .unwrap_or_default()
        .trim()
}

fn activity_source(row: &Value) -> Result<Document> {
    let text = |key: &str| -> Result<&str> {
        if row[key].is_null() {
            Ok("")
        } else {
            row[key]
                .as_str()
                .context("activity source text must be a string")
        }
    };
    let amount = match &row["amount"] {
        Value::Null => String::new(),
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        _ => bail!("activity source amount must be numeric or text"),
    };
    Ok(doc! {
        "description":text("description")?, "descriptionForUser":text("description_for_user")?,
        "origin":text("origin")?, "amount":amount, "timeCreated":text("time_created")?,
        "user":text("user")?, "createdBy":text("created_by")?, "createdById":activity_creator(row)?
    })
}

fn activity_actor(row: &Value, actors: &HashMap<i64, Document>) -> Result<(Document, bool)> {
    let creator = activity_creator(row)?;
    let name = activity_actor_name(row);
    let historical = || doc! {"name":name,"userName":name};
    if creator > 0 {
        return Ok(match actors.get(&creator) {
            Some(actor) => (actor.clone(), false),
            None => (historical(), true),
        });
    }
    if name.is_empty() {
        // Source-owned/system events have no actor ID to resolve or invent.
        return Ok((historical(), false));
    }
    // Display names are not identities; preserve named, unlinked history for review.
    Ok((historical(), true))
}
fn migration_progress(
    body: &Value,
    resource: &str,
    phase: &str,
    current: usize,
    total: usize,
) -> Result<()> {
    if body["reportProgress"].as_bool().unwrap_or(false) {
        writeln!(
            std::io::stderr().lock(),
            "EMSYS_PROGRESS {resource} {phase} {current} {total}"
        )
        .context("could not write employee progress")?;
    }
    Ok(())
}

type EmployeeCatalog = HashMap<String, (String, bool)>;

fn employee_catalog_label(catalog: &mut EmployeeCatalog, value: &str) -> Result<String> {
    let value = value.trim();
    ensure!(!value.is_empty(), "employee catalog name required");
    let key = value.to_lowercase();
    if let Some((name, active)) = catalog.get(&key) {
        ensure!(*active, "employee catalog entry {name} is inactive");
        return Ok(name.clone());
    }
    // Preserve previously unknown source labels instead of guessing equivalents.
    catalog.insert(key, (value.to_string(), true));
    Ok(value.to_string())
}

impl NativeMigration {
    async fn employee_catalog(&self, db: &Database, collection: &str) -> Result<EmployeeCatalog> {
        let mut cursor = db
            .collection::<Document>(collection)
            .find(doc! {})
            .projection(doc! {"name":1,"active":1})
            .limit(65536)
            .batch_size(200)
            .await?;
        let mut catalog = EmployeeCatalog::new();
        while let Some(item) = cursor.try_next().await? {
            let name = string(&item, "name");
            ensure!(
                !name.is_empty(),
                "blank employee catalog entry in {collection}"
            );
            ensure!(
                catalog
                    .insert(
                        name.to_lowercase(),
                        (name, item.get_bool("active").unwrap_or(false))
                    )
                    .is_none(),
                "ambiguous employee catalog names in {collection}"
            );
        }
        ensure!(
            catalog.len() <= 65535,
            "employee catalog exceeds uint16 capacity"
        );
        Ok(catalog)
    }

    async fn ensure_employee_catalog(
        &self,
        db: &Database,
        collection: &str,
        name: &str,
        actor: &Document,
        session: &mut ClientSession,
    ) -> Result<()> {
        let mut cursor = db
            .collection::<Document>(collection)
            .find(doc! {"name":name})
            .collation(
                mongodb::options::Collation::builder()
                    .locale("en".to_string())
                    .strength(mongodb::options::CollationStrength::Secondary)
                    .build(),
            )
            .limit(2)
            .session(&mut *session)
            .await?;
        let mut matches = Vec::new();
        while let Some(item) = cursor.next(&mut *session).await.transpose()? {
            matches.push(item);
        }
        drop(cursor);
        ensure!(
            matches.len() <= 1,
            "ambiguous employee catalog entry {name}"
        );
        if let Some(item) = matches.first() {
            ensure!(
                item.get_bool("active").unwrap_or(false) && string(item, "name") == name,
                "employee catalog changed or is inactive; preview again"
            );
            return Ok(());
        }
        let id = self.next_id(db, collection, 65535, session).await?;
        let now = DateTime::now();
        db.collection::<Document>(collection)
            .insert_one(doc! {
                "_id":id as i32,"name":name,"active":true,"translations":{"en":name},
                "createdAt":now,"updatedAt":now
            })
            .session(&mut *session)
            .await?;
        self.audit(
            db,
            session,
            actor,
            (collection, Bson::Int32(id as i32)),
            "CREATE",
            "Preserved legacy employee catalog label",
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn import_employees(
        &self,
        db: &Database,
        company: &str,
        body: &Value,
    ) -> Result<Value> {
        let source = &body["employeeExtract"];
        let rows = source["data"]
            .as_array()
            .context("complete employee extract required")?;
        ensure!(
            source["success"] == true
                && !rows.is_empty()
                && source["totalCount"].as_u64() == Some(rows.len() as u64),
            "employee extract must include every totalCount row"
        );
        let apply = body["apply"].as_bool().unwrap_or(false);
        let mut titles = self.employee_catalog(db, "employee_titles").await?;
        let mut departments = self.employee_catalog(db, "employee_departments").await?;
        let mut seen = HashSet::new();
        let mut work = Vec::new();
        migration_progress(body, "employees", "validation", 0, rows.len())?;
        for (index, row) in rows.iter().enumerate() {
            let id = row["id"]
                .as_i64()
                .filter(|v| *v > 0)
                .context("positive employee source ID required")?;
            ensure!(seen.insert(id), "duplicate legacy employee ID");
            let key = doc! {"companyId":company,"sourceSystem":"tenares","legacyEmployeeId":id};
            if let Some(mapped) = db
                .collection::<Document>("legacy_employee_id_mappings")
                .find_one(doc! {"_id":key.clone()})
                .await?
            {
                let employee =
                    number(mapped.get("emsysEmployeeId")).context("invalid employee mapping")?;
                ensure!(
                    db.collection::<Document>("employees")
                        .count_documents(doc! {"_id":employee})
                        .limit(1)
                        .await?
                        == 1,
                    "employee mapping refers to missing target"
                );
                work.push((id, key, None, Some(employee)));
                migration_progress(body, "employees", "validation", index + 1, rows.len())?;
                continue;
            }
            let name = row["name"].as_str().unwrap_or_default().trim();
            let title = row["title"].as_str().unwrap_or_default().trim();
            let department = row["department"].as_str().unwrap_or_default().trim();
            ensure!(
                !name.is_empty() && !title.is_empty() && !department.is_empty(),
                "employee name/title/department required"
            );
            let branch_id = row["branch_id"]
                .as_i64()
                .filter(|v| *v > 0 && *v <= 65535)
                .context("valid employee branch required")?;
            let branch = db
                .collection::<Document>("branches")
                .find_one(doc! {"_id":branch_id})
                .await?
                .context("employee branch is absent from tenant")?;
            ensure!(
                !string(&branch, "name").is_empty() && !string(&branch, "code").is_empty(),
                "branch name and code required"
            );
            let title = employee_catalog_label(&mut titles, title)?;
            let department = employee_catalog_label(&mut departments, department)?;
            let mut employee = doc! {"name":name,"title":title,"department":department,"email":row["email"].as_str().unwrap_or_default().trim(),"active":row["active"].as_bool().unwrap_or(true),"branch":{"_id":branch_id as i32,"name":string(&branch,"name"),"code":string(&branch,"code")}};
            if let Some(value) = row["date_hire"].as_str().filter(|s| !s.trim().is_empty()) {
                employee.insert("startDate", date(value)?);
            }
            let mut address = Document::new();
            for (source, target) in [
                ("address", "address1"),
                ("city", "city"),
                ("country", "country"),
                ("region", "state"),
                ("zipcode", "zipcode"),
            ] {
                address.insert(target, row[source].as_str().unwrap_or_default().trim());
            }
            employee.insert("address", address);
            if let Some(phone) = row["phone"].as_str().filter(|s| !s.trim().is_empty()) {
                let clean = phone
                    .chars()
                    .filter(|c| c.is_ascii_digit())
                    .collect::<String>();
                ensure!(!clean.is_empty(), "invalid employee phone");
                employee.insert("phones",vec![doc!{"type":"other","number":if phone.trim().starts_with('+'){format!("+{clean}")}else{clean},"isPrimary":true}]);
            }
            work.push((id, key, Some(employee), None));
            migration_progress(body, "employees", "validation", index + 1, rows.len())?;
        }
        let mut report = json!({"companyId":company,"sourceSystem":"tenares","rows":[]});
        if apply {
            migration_progress(body, "employees", "import", 0, rows.len())?;
        }
        for (index, (legacy, key, employee, existing)) in work.into_iter().enumerate() {
            let result: Result<Value> = if let Some(existing) = existing {
                Ok(
                    json!({"legacyEmployeeId":legacy,"emsysEmployeeId":existing,"status":"existing"}),
                )
            } else if !apply {
                Ok(json!({"legacyEmployeeId":legacy,"status":"wouldCreate"}))
            } else {
                self.transaction(async |session|{
     let actor=self.actor(db,session).await?;let mappings=db.collection::<Document>("legacy_employee_id_mappings");
     if let Some(current)=mappings.find_one(doc!{"_id":key.clone()}).session(&mut *session).await?{return Ok(json!({"legacyEmployeeId":legacy,"emsysEmployeeId":number(current.get("emsysEmployeeId")).context("invalid mapping")?,"status":"existing"}))}
     let mut item=employee.clone().context("missing prepared employee")?;
     for (collection,field) in [("employee_titles","title"),("employee_departments","department")] {
         self.ensure_employee_catalog(db,collection,item.get_str(field).context("employee catalog name missing")?,&actor,session).await?;
     }
     let id=self.next_id(db,"employees",65535,session).await?;item.insert("_id",id as i32);let now=DateTime::now();item.insert("createdAt",now);item.insert("updatedAt",now);item.insert("createdBy",actor.clone());item.insert("updatedBy",actor.clone());
     db.collection::<Document>("employees").insert_one(item).session(&mut *session).await?;mappings.insert_one(doc!{"_id":key.clone(),"emsysEmployeeId":id as i32,"createdAt":now}).session(&mut *session).await?;self.audit(db,session,&actor,("employees",Bson::Int32(id as i32)),"CREATE","Imported legacy employee").await?;Ok(json!({"legacyEmployeeId":legacy,"emsysEmployeeId":id,"status":"created"}))
    }).await
            };
            match result {
                Ok(value) => {
                    report["rows"]
                        .as_array_mut()
                        .context("report invalid")?
                        .push(value);
                    if apply {
                        migration_progress(body, "employees", "import", index + 1, rows.len())?;
                    }
                }
                Err(error) => {
                    return Err(AdministrationFailure {
                        message: error.to_string(),
                        data: report,
                    }
                    .into());
                }
            }
        }
        Ok(report)
    }
    pub(crate) async fn import_activities(
        &self,
        db: &Database,
        company: &str,
        body: &Value,
    ) -> Result<Value> {
        let rows = body["activityBatch"]
            .as_array()
            .context("activity array required")?;
        ensure!(
            !rows.is_empty() && rows.len() <= 1000,
            "activity batches require 1 to 1000 rows"
        );
        let apply = body["apply"].as_bool().unwrap_or(false);
        let mut creator_ids = HashSet::new();
        for row in rows {
            let creator = activity_creator(row)?;
            if creator > 0 {
                creator_ids.insert(creator);
            }
        }
        let mut actors = HashMap::new();
        if !creator_ids.is_empty() {
            let mut users = db
                .collection::<Document>("users")
                .find(doc! {"_id":{"$in":creator_ids.into_iter().collect::<Vec<_>>()}})
                .projection(doc! {"_id":1,"uid":1,"name":1,"email":1,"userName":1,"fullName":1})
                .await?;
            while let Some(user) = users.try_next().await? {
                let id = number(user.get("_id")).context("invalid activity user identity")?;
                actors.insert(id, snapshot(&user));
            }
        }
        let mut previous = 0;
        let mut logs = Vec::new();
        let (mut missing_description, mut missing_entity, mut unresolved) = (0, 0, 0);
        migration_progress(body, "activities", "validation", 0, rows.len())?;
        for (index, row) in rows.iter().enumerate() {
            let id = row["id"].as_i64().context("activity ID required")?;
            ensure!(
                id > previous,
                "activity IDs must be positive and strictly ascending"
            );
            previous = id;
            let description = row["description_for_user"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| row["description"].as_str())
                .unwrap_or_default()
                .trim();
            if description.is_empty() {
                missing_description += 1
            }
            let raw = row["origin"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            let origin = match raw.as_str() {
                "pickup" | "pickups" | "appointment" | "appointments" | "order" | "orders" => {
                    "pickups"
                }
                "customer" | "customers" | "client" | "clients" => "customers",
                "invoice" | "invoices" | "factura" | "facturas" => "invoices",
                "journal" | "journals" | "generaljournal" => "journals",
                "barcode" | "barcodes" | "label" | "labels" | "barcode_status" => "barcodes",
                "container" | "containers" => "containers",
                "route" | "routes" => "routes",
                "employee" | "employees" => "employees",
                "user" | "users" | "user login" => "users",
                "branch" | "branches" => "branches",
                "complaint" | "complaints" => "complaints",
                "" => "legacy",
                _ => &raw,
            };
            let text = description.to_lowercase();
            let contains = |parts: &[&str]| parts.iter().any(|p| text.contains(p));
            let (action, event, severity) = if raw == "user login" {
                ("login", "LOGIN", "INFO")
            } else if contains(&["borrad", "eliminad", "void", "anulad", "deleted"]) {
                ("delete", "DELETED", "CRITICAL")
            } else if contains(&["marcada completa", "marcado completa", "completad"]) {
                (
                    "update",
                    if origin == "pickups" {
                        "COMPLETED"
                    } else {
                        "UPDATED"
                    },
                    "WARNING",
                )
            } else if contains(&["editad", "actualizad", "modificad", "updated", "edited"]) {
                ("update", "UPDATED", "WARNING")
            } else if contains(&["cread", "nuevo", "nueva", "created"]) {
                ("create", "CREATED", "INFO")
            } else {
                ("import", "", "INFO")
            };
            let (actor, unresolved_actor) = activity_actor(row, &actors)?;
            if unresolved_actor {
                unresolved += 1;
            }
            let entity = description
                .split_once('#')
                .map(|(_, tail)| {
                    tail.trim_start()
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                })
                .unwrap_or_default();
            if entity.is_empty() {
                missing_entity += 1
            }
            let source = activity_source(row)?;
            let amount = source
                .get_str("amount")
                .context("activity source amount missing")?;
            let mut log = doc! {"legacyActivityId":id,"collection":origin,"action":action,"severity":severity,"description":description,"createdAt":date(row["time_created"].as_str().context("activity time required")?)?,"user":actor,"legacySource":source.clone()};
            if !event.is_empty() {
                log.insert(
                    "eventType",
                    format!("{}_{}", origin.trim_end_matches('s').to_uppercase(), event),
                );
            }
            if !entity.is_empty() {
                log.insert("documentId", entity);
            }
            if !amount.trim().is_empty() {
                let value = if let Some(value) = row["amount"].as_str() {
                    serde_json::from_str::<Value>(value).context("invalid activity amount")?
                } else {
                    row["amount"].clone()
                };
                ensure!(value.is_number(), "activity amount must be numeric");
                log.insert("quantity", Bson::try_from(value)?);
            }
            logs.push((id, log));
            migration_progress(body, "activities", "validation", index + 1, rows.len())?;
        }
        let col = db.collection::<Document>("activity_log");
        let ids = logs.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let mut existing = col
            .count_documents(doc! {"legacyActivityId":{"$in":ids}})
            .await?;
        let mut inserted = 0;
        if apply {
            col.create_index(
                mongodb::IndexModel::builder()
                    .keys(doc! {"legacyActivityId":1})
                    .options(
                        mongodb::options::IndexOptions::builder()
                            .name("idx_activity_log_legacy_id".to_string())
                            .unique(true)
                            .sparse(true)
                            .build(),
                    )
                    .build(),
            )
            .await?;
            existing = 0;
            migration_progress(body, "activities", "import", 0, rows.len())?;
            for (index, (id, log)) in logs.into_iter().enumerate() {
                let result = col
                    .update_one(doc! {"legacyActivityId":id}, doc! {"$setOnInsert":log})
                    .upsert(true)
                    .await?;
                if result.upserted_id.is_some() {
                    inserted += 1
                } else {
                    existing += 1
                }
                migration_progress(body, "activities", "import", index + 1, rows.len())?;
            }
        }
        Ok(
            json!({"companyId":company,"apply":apply,"rows":rows.len(),"existing":existing,"inserted":inserted,"missingDescription":missing_description,"missingEntityId":missing_entity,"unresolvedActor":unresolved}),
        )
    }
    pub(crate) async fn catalog(&self, db: &Database, body: &Value) -> Result<Value> {
        let resource = body["resource"]
            .as_str()
            .context("catalog resource required")?;
        let collection = match resource {
            "predefined-routes" => "predefined_routes",
            "invoice-descriptions" => "invoice_descriptions",
            _ => bail!("unsupported catalog"),
        };
        let id = body["id"]
            .as_i64()
            .filter(|v| *v > 0 && *v <= u32::MAX as i64)
            .context("positive catalog ID required")?;
        let col = db.collection::<Document>(collection);
        let method = body["method"].as_str().unwrap_or_default();
        if method == "GET" {
            return Ok(match col.find_one(doc! {"_id":id}).await? {
                Some(item) => {
                    json!({"status":200,"payload":{"success":true,"data":json_value(Bson::Document(item))}})
                }
                None => json!({"status":404,"payload":null}),
            });
        }
        ensure!(
            method == "POST" || (method == "PUT" && resource == "predefined-routes"),
            "unsupported catalog mutation"
        );
        self.transaction(async |session|{
   let actor=self.actor(db,session).await?;let current=col.find_one(doc!{"_id":id}).session(&mut *session).await?;let name=body["payload"]["name"].as_str().unwrap_or_default().trim();ensure!(!name.is_empty()&&name.len()<=200,"catalog name required");let now=DateTime::now();let mut fields=doc!{"name":name,"updatedAt":now};
   if resource=="invoice-descriptions"{ensure!(id<=65535,"invoice description ID out of range");let price=&body["payload"]["price"];ensure!(price.is_number()&&!price.to_string().starts_with('-'),"nonnegative catalog price required");fields.insert("price",Bson::try_from(price.clone())?);if let Some(current)=&current{ensure!(string(current,"name")==name,"catalog ID belongs to a different name");}}
   else{let content=body["payload"]["content"].as_str().context("coverage content required")?;ensure!(content.len()<=65536,"coverage too large");let mut seen=HashSet::new();let cities=content.split(',').map(|s|s.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|s|!s.is_empty()).filter(|s|seen.insert(s.to_lowercase())).collect::<Vec<_>>();ensure!(!cities.is_empty()&&cities.len()<=1000,"invalid coverage");ensure!(cities.iter().all(|s|s.chars().any(|c|c.is_alphabetic())),"migration coverage must contain cities only");fields.insert("content",cities.join(", "));fields.insert("cities",cities);fields.insert("zipcodes",Vec::<Bson>::new());fields.insert("zipcodeRanges",Vec::<Bson>::new());if let Some(current)=&current{ensure!(method=="PUT","route ID already exists");ensure!(json_value(Bson::Document(current.clone()))==body["expected"],"route changed after preview");ensure!(current.get_array("zipcodes").map_or(true,|v|v.is_empty())&&current.get_array("zipcodeRanges").map_or(true,|v|v.is_empty()),"cannot replace operator ZIP coverage");}}
   let created=current.is_none();if created{let mut item=fields.clone();item.insert("_id",id);item.insert("createdAt",now);col.insert_one(item).session(&mut *session).await?;}else{col.update_one(doc!{"_id":id},doc!{"$set":fields}).session(&mut *session).await?;}
   self.audit(db,session,&actor,(collection,Bson::Int64(id)),"UPDATE","Imported reviewed legacy catalog entry").await?;
   let item=col.find_one(doc!{"_id":id}).session(session).await?.context("catalog readback missing")?;Ok(json!({"status":if created{201}else{200},"payload":{"success":true,"data":json_value(Bson::Document(item))}}))
  }).await
    }
}

#[cfg(test)]
mod employee_catalog_tests {
    use super::*;

    #[test]
    fn preserves_meaning_and_reuses_existing_casing() {
        let mut catalog = EmployeeCatalog::from([
            ("employee".into(), ("Employee".into(), true)),
            ("administrator".into(), ("Administrator".into(), true)),
        ]);
        assert_eq!(
            employee_catalog_label(&mut catalog, " employee ").unwrap(),
            "Employee"
        );
        assert_eq!(
            employee_catalog_label(&mut catalog, "manager").unwrap(),
            "manager"
        );
        assert_eq!(
            employee_catalog_label(&mut catalog, "MANAGER").unwrap(),
            "manager"
        );
        assert_eq!(
            employee_catalog_label(&mut EmployeeCatalog::new(), "driver").unwrap(),
            "driver"
        );
    }

    #[test]
    fn inactive_labels_remain_blocked() {
        let mut catalog = EmployeeCatalog::from([("manager".into(), ("Manager".into(), false))]);
        assert!(employee_catalog_label(&mut catalog, "manager").is_err());
        assert!(employee_catalog_label(&mut catalog, " ").is_err());
    }
}

#[cfg(test)]
mod activity_migration_tests {
    use super::*;

    #[test]
    fn creator_id_resolves_current_users_without_obsolete_username() {
        let expected = doc! {"_id":71,"name":"Operator"};
        let actors = HashMap::from([(71, expected.clone())]);
        let (actor, unresolved) = activity_actor(
            &json!({"created_by_id":71,"source_username":"legacy-login"}),
            &actors,
        )
        .unwrap();
        assert_eq!(actor, expected);
        assert!(!unresolved);
    }

    #[test]
    fn missing_creator_id_is_not_rebound_to_another_users_name() {
        let actors = HashMap::from([(2, doc! {"_id":2,"name":"Operator"})]);
        let (actor, unresolved) =
            activity_actor(&json!({"created_by_id":71,"user":"Operator"}), &actors).unwrap();
        assert!(unresolved);
        assert!(!actor.contains_key("_id"));
    }

    #[test]
    fn anonymous_source_events_do_not_invent_an_administrator() {
        let (actor, unresolved) =
            activity_actor(&json!({"created_by_id":0}), &HashMap::new()).unwrap();
        assert!(!unresolved);
        assert!(!actor.contains_key("_id"));
    }

    #[test]
    fn display_name_without_creator_identity_stays_unresolved() {
        let actors = HashMap::from([(1, doc! {"_id":1,"name":"Same"})]);
        let (actor, unresolved) = activity_actor(&json!({"user":"Same"}), &actors).unwrap();
        assert!(unresolved);
        assert!(!actor.contains_key("_id"));
    }

    #[test]
    fn source_metadata_matches_the_verifier_and_preserves_decimal_text() {
        let row = json!({"id":9,"created_by_id":71,"description":"raw","description_for_user":"shown",
            "amount":"123456789.123450","origin":"Invoice","time_created":"2026-11-01T00:00:00+00:00",
            "user":"","created_by":"","source_username":"joined-only"});
        assert_eq!(
            activity_source(&row).unwrap(),
            doc! {"description":"raw","descriptionForUser":"shown",
            "amount":"123456789.123450","origin":"Invoice","timeCreated":"2026-11-01T00:00:00+00:00",
            "user":"","createdBy":"","createdById":71_i64}
        );
        assert!(activity_creator(&json!({"created_by_id":-1})).is_err());
    }
}
