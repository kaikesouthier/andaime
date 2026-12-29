//! The `meta` table: single values the controller keeps by name.

use crate::{Sql, Store, StoreError};

impl Store {
    /// A value from the `meta` table.
    ///
    /// # Errors
    /// The read failed.
    pub async fn meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        let key = key.to_owned();
        self.db
            .read(move |c| {
                crate::query::query_one(c, "SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0), "read meta")
            })
            .await
    }

    /// Sets a value in the `meta` table.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_meta(&self, key: &str, value: &str) -> Result<(), StoreError> {
        let (key, value) = (key.to_owned(), value.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    [key, value],
                )
                .ctx("write meta")
                .map(drop)
            })
            .await
    }

    /// Sets `key` in the `meta` table only when it is absent; returns whether it wrote. A
    /// one-shot marker: concurrent callers get `true` for exactly one of them.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_meta_once(&self, key: &str, value: &str) -> Result<bool, StoreError> {
        let (key, value) = (key.to_owned(), value.to_owned());
        self.db
            .write(move |c| {
                let n = c
                    .execute("INSERT OR IGNORE INTO meta (key, value) VALUES (?1, ?2)", [key, value])
                    .ctx("mark meta once")?;
                Ok(n == 1)
            })
            .await
    }

    /// Replaces a value in the `meta` table with what `edit` makes of it, in one step: of two
    /// writers, neither loses what the other wrote. An `edit` that returns `None` changes nothing.
    ///
    /// # Errors
    /// The write failed.
    pub async fn edit_meta(
        &self,
        key: &str,
        edit: impl FnOnce(Option<String>) -> Option<String> + Send + 'static,
    ) -> Result<(), StoreError> {
        let key = key.to_owned();
        self.db
            .write(move |c| {
                let old = crate::query::query_one(
                    c,
                    "SELECT value FROM meta WHERE key = ?1",
                    [&key],
                    |r| r.get(0),
                    "read meta",
                )?;
                let Some(new) = edit(old) else { return Ok(()) };
                c.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    [key, new],
                )
                .ctx("write meta")
                .map(drop)
            })
            .await
    }

    /// Takes a value out of the `meta` table: it is gone afterwards, and no other caller gets it.
    ///
    /// # Errors
    /// The write failed.
    pub async fn take_meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        let key = key.to_owned();
        self.db
            .write(move |c| {
                crate::query::query_one(
                    c,
                    "DELETE FROM meta WHERE key = ?1 RETURNING value",
                    [key],
                    |r| r.get(0),
                    "take meta",
                )
            })
            .await
    }

    /// Every `(key, value)` in `meta` whose key starts with `prefix`, in key order.
    ///
    /// # Errors
    /// The read failed.
    pub async fn meta_with_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>, StoreError> {
        let prefix = prefix.to_owned();
        self.db
            .read(move |c| {
                crate::query::query_all(
                    c,
                    "SELECT key, value FROM meta WHERE substr(key, 1, length(?1)) = ?1 ORDER BY key",
                    [prefix],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare meta prefix", "list meta by prefix"),
                )
            })
            .await
    }
}
