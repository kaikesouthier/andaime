//! The book of the tests, as it is kept in the store.

use super::known::Book;
use super::main_too::KNOWN_MS;
use andaime_store::{StoreError, now_ms};
use tokio::sync::Mutex;

/// Second runs take minutes and end side by side: each changes what the others left.
static WRITES: Mutex<()> = Mutex::const_new(());

fn book_key(ctx: &crate::run::RunCtx) -> String {
    format!("chance.{}", ctx.settings.project)
}

async fn stored_book(ctx: &crate::run::RunCtx) -> Result<Book, StoreError> {
    let text = ctx.store.meta(&book_key(ctx)).await?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default())
}

pub(in crate::run::gate) async fn read_book(ctx: &crate::run::RunCtx) -> Book {
    stored_book(ctx).await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not read which tests fail by chance");
        Book::new()
    })
}

/// Changes the book as it is now, and stores it. One that cannot be read stays as it is.
pub(in crate::run::gate) async fn change<T>(ctx: &crate::run::RunCtx, with: impl FnOnce(&mut Book) -> T) -> T {
    let _one = WRITES.lock().await;
    match stored_book(ctx).await {
        Ok(mut book) => {
            let before = book.clone();
            let out = with(&mut book);
            if book != before {
                write_book(ctx, book).await;
            }
            out
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not read which tests fail by chance");
            with(&mut Book::new())
        }
    }
}

/// Stores the book without what is too old.
async fn write_book(ctx: &crate::run::RunCtx, mut book: Book) {
    let now = now_ms();
    book.retain(|_, known| known.repair.is_some() || now.saturating_sub(known.at) < KNOWN_MS);
    let text = match serde_json::to_string(&book) {
        Ok(text) => text,
        Err(e) => {
            tracing::warn!(error = %e, "could not write down which tests fail by chance");
            return;
        }
    };
    if let Err(e) = ctx.store.set_meta(&book_key(ctx), &text).await {
        tracing::warn!(error = %e, "could not store which tests fail by chance");
    }
}
