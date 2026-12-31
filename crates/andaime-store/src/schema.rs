//! The schema and its migrations.

mod early;
mod later;

use crate::{Sql, StoreError};
use early::{V1, V2, V3, V4, V5, V6, V7, V8, V9, V10};
use later::{V11, V12, V13, V14, V15, V16, V17, V18, V19, V20, V21, V22, V23, V24, V25};
use rusqlite::{Connection, TransactionBehavior};

/// The schema version this build writes: `PRAGMA user_version` after migrating.
pub const SCHEMA_VERSION: u32 = 25;

/// Entry `i` migrates from version `i` to `i + 1`. Never edit a shipped entry; append one.
const MIGRATIONS: [&str; SCHEMA_VERSION as usize] = [
    V1, V2, V3, V4, V5, V6, V7, V8, V9, V10, V11, V12, V13, V14, V15, V16, V17, V18, V19, V20, V21, V22, V23, V24, V25,
];

/// Brings the schema to [`SCHEMA_VERSION`] in one transaction.
pub(crate) fn migrate(conn: &mut Connection) -> Result<(), StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).ctx("begin the migration")?;
    let found: u32 = tx.pragma_query_value(None, "user_version", |r| r.get(0)).ctx("read user_version")?;
    if found > SCHEMA_VERSION {
        return Err(StoreError::NewerSchema { found, supported: SCHEMA_VERSION });
    }
    for (to, step) in (1..).zip(MIGRATIONS.iter()).skip(found as usize) {
        tx.execute_batch(step).map_err(|source| StoreError::Migrate { to, source })?;
        tx.pragma_update(None, "user_version", to).ctx("set user_version")?;
        tracing::info!(to, "migrated the store schema");
    }
    tx.commit().ctx("commit the migration")
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod index_tests;
