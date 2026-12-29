//! The Rust ↔ TypeScript contract fixtures (`contracts/*.json`): each small golden file is the
//! exact JSON the controller's serializable DTOs produce, and the panel's `schema.ts` parses the
//! same file in `panel/src/test/contract.test.ts`. A rename, added required field or changed enum
//! on either side fails one of the two tests.
//!
//! Run `UPDATE_CONTRACTS=1 cargo test -p andaime-controller --test contract` to rewrite the
//! fixtures after an intentional contract change, then review the diff and commit it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod agents;
mod fleet;
mod golden;
mod overview;
mod pages;
mod tasks;
