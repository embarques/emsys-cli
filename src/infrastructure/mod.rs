//! External integrations such as configuration, authentication, and HTTP APIs.

pub mod api;
pub mod auth;
pub mod chart_account;
pub mod config;
pub mod employee;
pub mod income_statement;
pub mod invoice;
pub mod journal;
pub mod query;
pub mod session;
pub mod session_store;

pub mod administration;

pub mod migration_config;

pub mod migration;
pub mod migration_firebase;
pub mod migration_import;
pub mod migration_schema;

pub mod migration_loan_ids;
