use super::{
    administration::AdministrationFailure,
    migration::{NativeMigration, bson_doc, json_value, number, snapshot, string},
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::TryStreamExt;
use mongodb::{
    Database,
    bson::{Bson, DateTime, Document, doc},
};
use serde_json::{Value, json};
use std::collections::HashSet;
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
impl NativeMigration {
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
        let mut seen = HashSet::new();
        let mut work = Vec::new();
        for row in rows {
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
            for (collection, name) in [
                ("employee_titles", title),
                ("employee_departments", department),
            ] {
                ensure!(
                    db.collection::<Document>(collection)
                        .count_documents(doc! {"name":name,"active":true})
                        .limit(1)
                        .await?
                        == 1,
                    "employee title/department must match an active tenant catalog"
                );
            }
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
        }
        let mut report = json!({"companyId":company,"sourceSystem":"tenares","rows":[]});
        for (legacy, key, employee, existing) in work {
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
     let id=self.next_id(db,"employees",65535,session).await?;let mut item=employee.clone().context("missing prepared employee")?;item.insert("_id",id as i32);let now=DateTime::now();item.insert("createdAt",now);item.insert("updatedAt",now);item.insert("createdBy",actor.clone());item.insert("updatedBy",actor.clone());
     db.collection::<Document>("employees").insert_one(item).session(&mut *session).await?;mappings.insert_one(doc!{"_id":key.clone(),"emsysEmployeeId":id as i32,"createdAt":now}).session(&mut *session).await?;self.audit(db,session,&actor,"employees",Bson::Int32(id as i32),"CREATE","Imported legacy employee").await?;Ok(json!({"legacyEmployeeId":legacy,"emsysEmployeeId":id,"status":"created"}))
    }).await
            };
            match result {
                Ok(value) => report["rows"]
                    .as_array_mut()
                    .context("report invalid")?
                    .push(value),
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
        let mut previous = 0;
        let mut logs = Vec::new();
        let (mut missing_description, mut missing_entity, mut unresolved) = (0, 0, 0);
        for row in rows {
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
                "journal" | "journals" => "journals",
                "barcode" | "barcodes" | "label" | "labels" => "barcodes",
                "container" | "containers" => "containers",
                "route" | "routes" => "routes",
                "employee" | "employees" => "employees",
                "user" | "users" => "users",
                "branch" | "branches" => "branches",
                "complaint" | "complaints" => "complaints",
                "" => "legacy",
                _ => &raw,
            };
            let text = description.to_lowercase();
            let contains = |parts: &[&str]| parts.iter().any(|p| text.contains(p));
            let (action, event, severity) =
                if contains(&["borrad", "eliminad", "void", "anulad", "deleted"]) {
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
            let name = row["user"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| row["created_by"].as_str())
                .unwrap_or_default()
                .trim();
            let mut actor = doc! {"name":name,"userName":name};
            let mut users = db
                .collection::<Document>("users")
                .find(doc! {"userName":name})
                .limit(2)
                .await?;
            let mut matches = Vec::new();
            while let Some(user) = users.try_next().await? {
                matches.push(user)
            }
            if !name.is_empty() && matches.len() == 1 {
                actor = snapshot(&matches[0]);
            } else {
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
            let mut log = doc! {"legacyActivityId":id,"collection":origin,"action":action,"severity":severity,"description":description,"createdAt":date(row["time_created"].as_str().context("activity time required")?)?,"user":actor,"legacySource":bson_doc(row)?};
            if !event.is_empty() {
                log.insert(
                    "eventType",
                    format!("{}_{}", origin.trim_end_matches('s').to_uppercase(), event),
                );
            }
            if !entity.is_empty() {
                log.insert("documentId", entity);
            }
            if !row["amount"].is_null() {
                let value = if let Some(value) = row["amount"].as_str() {
                    serde_json::from_str::<Value>(value).context("invalid activity amount")?
                } else {
                    row["amount"].clone()
                };
                ensure!(value.is_number(), "activity amount must be numeric");
                log.insert("quantity", Bson::try_from(value)?);
            }
            logs.push((id, log));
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
            for (id, log) in logs {
                let result = col
                    .update_one(doc! {"legacyActivityId":id}, doc! {"$setOnInsert":log})
                    .upsert(true)
                    .await?;
                if result.upserted_id.is_some() {
                    inserted += 1
                } else {
                    existing += 1
                }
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
   self.audit(db,session,&actor,collection,Bson::Int64(id),"UPDATE","Imported reviewed legacy catalog entry").await?;
   let item=col.find_one(doc!{"_id":id}).session(session).await?.context("catalog readback missing")?;Ok(json!({"status":if created{201}else{200},"payload":{"success":true,"data":json_value(Bson::Document(item))}}))
  }).await
    }
}
