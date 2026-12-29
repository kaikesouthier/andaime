//! Small helpers for the store's repeated prepare/query patterns.
//!
//! Each runs its statement through the connection's prepared-statement cache, since the store
//! runs the same statements over and over, and keeps the error context the callers give.

use crate::{Sql, StoreError};
use rusqlite::{Connection, OptionalExtension, Params};

/// Runs `sql` on the connection's statement cache and collects every row `map` produces.
/// `what` is the context for preparing the statement and for reading its rows.
pub(crate) fn query_all<T, P, F>(
    c: &Connection,
    sql: &str,
    params: P,
    map: F,
    what: (&'static str, &'static str),
) -> Result<Vec<T>, StoreError>
where
    P: Params,
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    let mut st = c.prepare_cached(sql).ctx(what.0)?;
    st.query_map(params, map).and_then(Iterator::collect).ctx(what.1)
}

/// One row of `sql`, or `None` when it returns no row.
pub(crate) fn query_one<T, P, F>(
    c: &Connection,
    sql: &str,
    params: P,
    map: F,
    what: &'static str,
) -> Result<Option<T>, StoreError>
where
    P: Params,
    F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    let mut st = c.prepare_cached(sql).ctx(what)?;
    st.query_row(params, map).optional().ctx(what)
}

/// The single row of `sql`; an error when there is none.
pub(crate) fn query_value<T, P, F>(
    c: &Connection,
    sql: &str,
    params: P,
    map: F,
    what: &'static str,
) -> Result<T, StoreError>
where
    P: Params,
    F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    let mut st = c.prepare_cached(sql).ctx(what)?;
    st.query_row(params, map).ctx(what)
}

/// Refuses with `why`, which takes the whole write back, unless a conditional update `changed` its one row.
pub(crate) fn one_row(changed: usize, why: &'static str) -> Result<(), StoreError> {
    if changed == 1 { Ok(()) } else { Err(StoreError::Refused(why)) }
}
