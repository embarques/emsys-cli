//! Identity-only port of the Go loan migration, committed as one tenant transaction.
use super::migration::{NativeMigration, number, string};
use anyhow::{Context, Result, ensure};
use mongodb::{
    ClientSession, Database,
    bson::{Bson, DateTime, Document, doc, oid::ObjectId},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

const MAX_RECORDS: usize = 20_000;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const BATCH_SIZE: usize = 250;
const MAX_ID: i64 = u32::MAX as i64;

#[derive(Default)]
struct ReadBudget {
    records: usize,
    bytes: usize,
}
impl ReadBudget {
    fn include(&mut self, item: &Document) -> Result<()> {
        self.records += 1;
        self.bytes += mongodb::bson::to_vec(item)?.len();
        ensure!(
            self.records <= MAX_RECORDS && self.bytes <= MAX_BYTES,
            "loan migration exceeds the atomic safety limit (20000 records / 32 MiB); no changes committed"
        );
        Ok(())
    }
}

struct IdMap {
    numeric: HashSet<i64>,
    object: HashMap<ObjectId, i64>,
    ordered: Vec<(ObjectId, i64)>,
    maximum: i64,
}
fn positive_id(value: &Bson) -> Result<i64> {
    let id = number(Some(value)).context("loan identity must be an integer or mapped ObjectID")?;
    ensure!(
        id > 0 && id <= MAX_ID,
        "loan identity is outside the uint32 range"
    );
    Ok(id)
}
fn bson_id(id: i64) -> Bson {
    if id <= i32::MAX as i64 {
        Bson::Int32(id as i32)
    } else {
        Bson::Int64(id)
    }
}
impl IdMap {
    // Input order is the Go migration's createdAt, _id order. Reserved counter
    // values also remain reserved, even when the corresponding record was removed.
    fn build(rows: &[Document], floor: i64) -> Result<Self> {
        ensure!(
            (0..=MAX_ID).contains(&floor),
            "invalid loan counter high-water mark"
        );
        let mut result = Self {
            numeric: HashSet::new(),
            object: HashMap::new(),
            ordered: Vec::new(),
            maximum: floor,
        };
        for row in rows {
            let id = row.get("_id").context("loan source identity missing")?;
            if let Bson::ObjectId(id) = id {
                ensure!(
                    *id != ObjectId::from_bytes([0; 12]),
                    "zero loan ObjectID is invalid"
                );
            } else {
                let id = positive_id(id)?;
                ensure!(result.numeric.insert(id), "duplicate numeric loan identity");
                result.maximum = result.maximum.max(id);
            }
        }
        for row in rows {
            if let Some(Bson::ObjectId(old)) = row.get("_id") {
                result.maximum = result
                    .maximum
                    .checked_add(1)
                    .filter(|id| *id <= MAX_ID)
                    .context("loan numeric ID sequence is exhausted")?;
                ensure!(
                    result.object.insert(*old, result.maximum).is_none(),
                    "duplicate legacy loan ObjectID"
                );
                result.ordered.push((*old, result.maximum));
            }
        }
        Ok(result)
    }
    fn resolve(&self, value: &Bson) -> Result<i64> {
        if let Bson::ObjectId(id) = value {
            return self
                .object
                .get(id)
                .copied()
                .context("dangling ObjectID loan reference; reconcile before conversion");
        }
        let id = positive_id(value)?;
        ensure!(
            self.numeric.contains(&id),
            "dangling numeric loan reference; reconcile before conversion"
        );
        Ok(id)
    }
    fn report(&self) -> Vec<Value> {
        self.ordered
            .iter()
            .map(|(old, new)| json!({"oldId":old.to_hex(),"newId":new}))
            .collect()
    }
}
struct PendingUpdate {
    filter: Document,
    changes: Document,
}
struct LoanPlan {
    loan_ids: IdMap,
    transaction_ids: IdMap,
    loans: Vec<Document>,
    transactions: Vec<Document>,
    transaction_updates: Vec<PendingUpdate>,
    journals: Vec<PendingUpdate>,
}
impl LoanPlan {
    fn build(
        loans: &[Document],
        transactions: &[Document],
        journals: &[Document],
        loan_floor: i64,
        transaction_floor: i64,
    ) -> Result<Self> {
        let loan_ids = IdMap::build(loans, loan_floor)?;
        let transaction_ids = IdMap::build(transactions, transaction_floor)?;
        let mut result = Self {
            loan_ids,
            transaction_ids,
            loans: Vec::new(),
            transactions: Vec::new(),
            transaction_updates: Vec::new(),
            journals: Vec::new(),
        };
        for row in loans {
            if let Some(Bson::ObjectId(old)) = row.get("_id") {
                let mut rewritten = row.clone();
                rewritten.insert("_id", bson_id(result.loan_ids.object[old]));
                result.loans.push(rewritten);
            }
        }
        let mut transaction_loans = HashMap::new();
        for row in transactions {
            let original_id = row.get("_id").context("transaction identity missing")?;
            let loan = row
                .get("loanId")
                .context("loan transaction loanId missing")?;
            let resolved_loan = result.loan_ids.resolve(loan)?;
            let resolved_transaction = result.transaction_ids.resolve(original_id)?;
            transaction_loans.insert(resolved_transaction, resolved_loan);
            if let Bson::ObjectId(old) = original_id {
                let mut rewritten = row.clone();
                rewritten.insert("_id", bson_id(result.transaction_ids.object[old]));
                if matches!(loan, Bson::ObjectId(_)) {
                    rewritten.insert("loanId", bson_id(resolved_loan));
                }
                result.transactions.push(rewritten);
            } else if matches!(loan, Bson::ObjectId(_)) {
                result.transaction_updates.push(PendingUpdate {
                    filter: doc! {"_id":original_id.clone(),"loanId":loan.clone()},
                    changes: doc! {"loanId":bson_id(resolved_loan)},
                });
            }
        }
        for row in journals {
            let mut update = PendingUpdate {
                filter: doc! {"_id":row.get("_id").context("journal identity missing")?.clone()},
                changes: Document::new(),
            };
            let mut loan = None;
            let mut transaction = None;
            for (field, map) in [
                ("loan", &result.loan_ids),
                ("loanTransaction", &result.transaction_ids),
            ] {
                match row.get(field) {
                    None | Some(Bson::Null) => continue,
                    Some(Bson::Document(snapshot)) => {
                        let original = snapshot
                            .get("_id")
                            .context("journal loan snapshot identity missing")?;
                        let resolved = map.resolve(original)?;
                        if field == "loan" {
                            loan = Some(resolved);
                        } else {
                            transaction = Some(resolved);
                        }
                        if matches!(original, Bson::ObjectId(_)) {
                            let path = format!("{field}._id");
                            update.filter.insert(&path, original.clone());
                            update.changes.insert(path, bson_id(resolved));
                        }
                    }
                    Some(_) => anyhow::bail!("journal loan snapshot must be a document"),
                }
            }
            if let (Some(loan), Some(transaction)) = (loan, transaction) {
                ensure!(
                    transaction_loans.get(&transaction) == Some(&loan),
                    "journal loan and transaction refer to different loans"
                );
            }
            if !update.changes.is_empty() {
                result.journals.push(update);
            }
        }
        Ok(result)
    }
    fn changed(&self) -> bool {
        !self.loans.is_empty()
            || !self.transactions.is_empty()
            || !self.transaction_updates.is_empty()
            || !self.journals.is_empty()
    }
    fn report(&self, apply: bool) -> Value {
        json!({"applied":apply,"loansRewritten":self.loans.len(),
            "transactionsRewritten":self.transactions.len()+self.transaction_updates.len(),"journalsUpdated":self.journals.len(),
            "loanCounterValue":self.loan_ids.maximum,"loanTransactionCounterValue":self.transaction_ids.maximum,
            "loanIdMap":self.loan_ids.report(),"transactionIdMap":self.transaction_ids.report()})
    }
}

impl NativeMigration {
    async fn loan_counter(
        &self,
        db: &Database,
        sequence: &str,
        session: &mut ClientSession,
    ) -> Result<i64> {
        match db
            .collection::<Document>("counters")
            .find_one(doc! {"_id":sequence})
            .session(session)
            .await?
        {
            Some(row) => number(row.get("sequenceValue"))
                .context("loan counter must contain an integer sequenceValue"),
            None => Ok(0),
        }
    }
    async fn read_loan_rows(
        &self,
        db: &Database,
        collection: &str,
        journals: bool,
        session: &mut ClientSession,
        budget: &mut ReadBudget,
    ) -> Result<Vec<Document>> {
        let filter = if journals {
            doc! {"$or":[{"loan":{"$exists":true,"$ne":Bson::Null}},{"loanTransaction":{"$exists":true,"$ne":Bson::Null}}]}
        } else {
            doc! {}
        };
        let col = db.collection::<Document>(collection);
        let mut query = col
            .find(filter)
            .sort(doc! {"createdAt":1,"_id":1})
            .limit((MAX_RECORDS + 1) as i64)
            .batch_size(BATCH_SIZE as u32);
        if journals {
            query = query.projection(doc! {"_id":1,"loan._id":1,"loanTransaction._id":1});
        }
        let mut cursor = query.session(&mut *session).await?;
        let mut rows = Vec::new();
        while let Some(row) = cursor.next(&mut *session).await.transpose()? {
            budget.include(&row)?;
            rows.push(row);
        }
        Ok(rows)
    }
    async fn replace_loan_ids(
        &self,
        db: &Database,
        collection: &str,
        ids: &IdMap,
        replacements: &[Document],
        session: &mut ClientSession,
    ) -> Result<()> {
        let col = db.collection::<Document>(collection);
        for (old, rewritten) in ids
            .ordered
            .chunks(BATCH_SIZE)
            .zip(replacements.chunks(BATCH_SIZE))
        {
            let old_ids = old
                .iter()
                .map(|(id, _)| Bson::ObjectId(*id))
                .collect::<Vec<_>>();
            let deleted = col
                .delete_many(doc! {"_id":{"$in":old_ids}})
                .session(&mut *session)
                .await?;
            ensure!(
                deleted.deleted_count == old.len() as u64,
                "loan identities changed during conversion"
            );
            col.insert_many(rewritten.to_vec())
                .session(&mut *session)
                .await?;
        }
        Ok(())
    }
    async fn update_loan_references(
        &self,
        db: &Database,
        collection: &str,
        updates: &[PendingUpdate],
        session: &mut ClientSession,
    ) -> Result<()> {
        for batch in updates.chunks(BATCH_SIZE) {
            let commands = batch.iter().map(|update| doc! {"q":update.filter.clone(),"u":{"$set":update.changes.clone()},"multi":false,"upsert":false}).collect::<Vec<_>>();
            let result = db
                .run_command(doc! {"update":collection,"updates":commands,"ordered":true})
                .session(&mut *session)
                .await?;
            ensure!(
                result
                    .get_array("writeErrors")
                    .map_or(!result.contains_key("writeErrors"), |errors| errors
                        .is_empty())
                    && !result.contains_key("writeConcernError")
                    && number(result.get("n")) == Some(batch.len() as i64),
                "loan reference update failed; transaction will be rolled back"
            );
        }
        Ok(())
    }
    async fn loan_id_plan(&self, db: &Database, session: &mut ClientSession) -> Result<LoanPlan> {
        let loan_floor = self.loan_counter(db, "loans_id", session).await?;
        let transaction_floor = self
            .loan_counter(db, "loan_transactions_id", session)
            .await?;
        let mut legacy = false;
        let mut highest = Vec::new();
        for collection in ["loans", "loan_transactions"] {
            let col = db.collection::<Document>(collection);
            let invalid = doc! {"$or":[
                {"_id":{"$not":{"$type":["int","long","objectId"]}}},
                {"_id":{"$type":["int","long"],"$lte":0_i64}},
                {"_id":{"$type":["int","long"],"$gt":MAX_ID}}
            ]};
            ensure!(
                col.count_documents(invalid)
                    .limit(1)
                    .session(&mut *session)
                    .await?
                    == 0,
                "invalid loan identity type or range in {collection}"
            );
            legacy |= col
                .count_documents(doc! {"_id":{"$type":"objectId"}})
                .limit(1)
                .session(&mut *session)
                .await?
                > 0;
            highest.push(
                col.find_one(doc! {"_id":{"$type":["int","long"]}})
                    .sort(doc! {"_id":-1})
                    .projection(doc! {"_id":1})
                    .session(&mut *session)
                    .await?,
            );
        }
        legacy |= db
            .collection::<Document>("loan_transactions")
            .count_documents(doc! {"loanId":{"$type":"objectId"}})
            .limit(1)
            .session(&mut *session)
            .await?
            > 0;
        legacy |= db
            .collection::<Document>("journals")
            .count_documents(doc! {"$or":[
                {"loan._id":{"$type":"objectId"}},{"loanTransaction._id":{"$type":"objectId"}}
            ]})
            .limit(1)
            .session(&mut *session)
            .await?
            > 0;
        if !legacy {
            // Already numeric tenants need only counter reconciliation, not a
            // bounded in-memory rewrite of their entire historical ledger.
            return Ok(LoanPlan {
                loan_ids: IdMap::build(
                    &highest[0].clone().into_iter().collect::<Vec<_>>(),
                    loan_floor,
                )?,
                transaction_ids: IdMap::build(
                    &highest[1].clone().into_iter().collect::<Vec<_>>(),
                    transaction_floor,
                )?,
                loans: Vec::new(),
                transactions: Vec::new(),
                transaction_updates: Vec::new(),
                journals: Vec::new(),
            });
        }
        let mut budget = ReadBudget::default();
        let loans = self
            .read_loan_rows(db, "loans", false, session, &mut budget)
            .await?;
        let transactions = self
            .read_loan_rows(db, "loan_transactions", false, session, &mut budget)
            .await?;
        let journals = self
            .read_loan_rows(db, "journals", true, session, &mut budget)
            .await?;
        LoanPlan::build(
            &loans,
            &transactions,
            &journals,
            loan_floor,
            transaction_floor,
        )
    }

    async fn loan_id_attempt(
        &self,
        db: &Database,
        apply: bool,
        session: &mut ClientSession,
    ) -> Result<Value> {
        let plan = self.loan_id_plan(db, session).await?;
        if !apply {
            return Ok(plan.report(false));
        }
        if plan.changed() {
            let actor = self.actor(db, session).await?;
            self.replace_loan_ids(db, "loans", &plan.loan_ids, &plan.loans, session)
                .await?;
            self.replace_loan_ids(
                db,
                "loan_transactions",
                &plan.transaction_ids,
                &plan.transactions,
                session,
            )
            .await?;
            self.update_loan_references(
                db,
                "loan_transactions",
                &plan.transaction_updates,
                session,
            )
            .await?;
            self.update_loan_references(db, "journals", &plan.journals, session)
                .await?;
            let now = DateTime::now();
            let mut audit = Vec::new();
            for (collection, ids) in [
                ("loans", &plan.loan_ids),
                ("loan_transactions", &plan.transaction_ids),
            ] {
                for (old, new) in &ids.ordered {
                    audit.push(doc! {"action":"UPDATE","collection":collection,"documentId":bson_id(*new),
                        "description":format!("Converted legacy ObjectID {} to numeric ID {new}; financial fields preserved",old.to_hex()),
                        "createdAt":now,"userId":string(&actor,"uid"),"user":actor.clone()});
                }
            }
            for (collection, updates) in [
                ("loan_transactions", &plan.transaction_updates),
                ("journals", &plan.journals),
            ] {
                for update in updates {
                    audit.push(doc! {"action":"UPDATE","collection":collection,"documentId":update.filter.get("_id").context("audit identity missing")?.clone(),
                        "description":format!("Converted loan identity references from {:?} to {:?}; financial fields preserved",update.filter,update.changes),
                        "createdAt":now,"userId":string(&actor,"uid"),"user":actor.clone()});
                }
            }
            for batch in audit.chunks(BATCH_SIZE) {
                db.collection::<Document>("activity_log")
                    .insert_many(batch.to_vec())
                    .session(&mut *session)
                    .await?;
            }
        }
        for (sequence, maximum) in [
            ("loans_id", plan.loan_ids.maximum),
            ("loan_transactions_id", plan.transaction_ids.maximum),
        ] {
            db.collection::<Document>("counters")
                .update_one(
                    doc! {"_id":sequence},
                    doc! {"$max":{"sequenceValue":maximum}},
                )
                .upsert(true)
                .session(&mut *session)
                .await?;
        }
        Ok(plan.report(true))
    }
    pub(crate) async fn migrate_loan_ids(&self, db: &Database, apply: bool) -> Result<Value> {
        self.transaction(async |session| {
            tokio::time::timeout(
                Duration::from_secs(45),
                self.loan_id_attempt(db, apply, session),
            )
            .await
            .context(
                "loan conversion exceeded its atomic time budget; transaction will be rolled back",
            )?
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::Decimal128;
    use std::str::FromStr;

    #[test]
    fn reserves_existing_numeric_ids_and_counter_high_water() {
        let old = ObjectId::from_bytes([1; 12]);
        let map = IdMap::build(&[doc! {"_id":old}, doc! {"_id":7_i32}], 20).unwrap();
        assert_eq!(map.object[&old], 21);
        assert_eq!(map.resolve(&Bson::Int32(7)).unwrap(), 7);
        assert!(map.resolve(&Bson::Int32(21)).is_err());
        assert_eq!(bson_id(MAX_ID), Bson::Int64(MAX_ID));
    }

    #[test]
    fn preserves_raw_financial_history_while_changing_only_identifiers() {
        let loan = ObjectId::from_bytes([1; 12]);
        let transaction = ObjectId::from_bytes([2; 12]);
        let journal = ObjectId::from_bytes([3; 12]);
        let money = Decimal128::from_str("12345678901234567890.01").unwrap();
        let loans = vec![
            doc! {"_id":loan,"principalAmount":money,"paidAmount":12.34,"balance":-4.5,"status":"PAID","createdAt":DateTime::from_millis(123),"employee":{"_id":7},"extra":{"untouched":true}},
        ];
        let transactions = vec![
            doc! {"_id":transaction,"loanId":loan,"amount":money,"type":"PAYMENT","journalEntryId":journal,"increaseRequestId":"preserved","createdBy":{"_id":8}},
        ];
        let journals =
            vec![doc! {"_id":journal,"loan":{"_id":loan},"loanTransaction":{"_id":transaction}}];
        let plan = LoanPlan::build(&loans, &transactions, &journals, 0, 0).unwrap();
        let mut expected_loan = loans[0].clone();
        expected_loan.insert("_id", 1_i32);
        let mut expected_transaction = transactions[0].clone();
        expected_transaction.insert("_id", 1_i32);
        expected_transaction.insert("loanId", 1_i32);
        assert_eq!(plan.loans, vec![expected_loan]);
        assert_eq!(plan.transactions, vec![expected_transaction]);
        assert_eq!(
            plan.journals[0].changes,
            doc! {"loan._id":1,"loanTransaction._id":1}
        );
        assert_eq!(
            plan.journals[0].filter,
            doc! {"_id":journal,"loan._id":loan,"loanTransaction._id":transaction}
        );
    }

    #[test]
    fn repairs_numeric_transactions_referencing_object_id_loans() {
        let loan = ObjectId::from_bytes([1; 12]);
        let plan = LoanPlan::build(
            &[doc! {"_id":loan}],
            &[doc! {"_id":5_i64,"loanId":loan}],
            &[],
            0,
            0,
        )
        .unwrap();
        assert!(plan.transactions.is_empty());
        assert_eq!(plan.transaction_updates[0].changes, doc! {"loanId":1});
        assert_eq!(
            plan.transaction_updates[0].filter,
            doc! {"_id":5_i64,"loanId":loan}
        );
    }

    #[test]
    fn rejects_dangling_and_cross_loan_references_before_writes() {
        let old = ObjectId::from_bytes([1; 12]);
        assert!(LoanPlan::build(&[], &[doc! {"_id":1,"loanId":old}], &[], 0, 0).is_err());
        assert!(
            LoanPlan::build(
                &[doc! {"_id":1}, doc! {"_id":2}],
                &[doc! {"_id":1,"loanId":1}],
                &[doc! {"_id":old,"loan":{"_id":2},"loanTransaction":{"_id":1}}],
                0,
                0
            )
            .is_err()
        );
        assert!(
            LoanPlan::build(
                &[doc! {"_id":1}],
                &[],
                &[doc! {"_id":old,"loan":{"_id":2}}],
                0,
                0
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_invalid_id_types_and_uint32_exhaustion() {
        let old = ObjectId::from_bytes([1; 12]);
        assert!(IdMap::build(&[doc! {"_id":0}], 0).is_err());
        assert!(IdMap::build(&[doc! {"_id":ObjectId::from_bytes([0;12])}], 0).is_err());
        assert!(IdMap::build(&[doc! {"_id":1.5}], 0).is_err());
        assert!(IdMap::build(&[doc! {"_id":old}], MAX_ID).is_err());
        assert!(IdMap::build(&[doc! {"_id":MAX_ID+1}], 0).is_err());
    }

    #[test]
    fn numeric_reruns_are_identity_noops_and_preserve_counter_floor() {
        let plan = LoanPlan::build(&[doc! {"_id":1}],&[doc! {"_id":2,"loanId":1}],
            &[doc! {"_id":ObjectId::from_bytes([3;12]),"loan":{"_id":1},"loanTransaction":{"_id":2}}],10,20).unwrap();
        assert!(!plan.changed());
        assert_eq!(plan.loan_ids.maximum, 10);
        assert_eq!(plan.transaction_ids.maximum, 20);
        assert_eq!(plan.report(false)["applied"], false);
    }
}
