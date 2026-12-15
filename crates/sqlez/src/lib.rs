pub mod bindable;
pub mod connection;
pub mod domain;
pub mod migrations;
pub mod savepoint;
pub mod statement;
pub mod thread_safe_connection;
pub mod typed_statements;
mod util;
#[cfg(target_family = "wasm")]
mod web_sqlite;

/// SQLite's C API: natively SQLite itself, in a browser a stand-in in which no database opens.
#[cfg(not(target_family = "wasm"))]
use libsqlite3_sys as sqlite;
#[cfg(target_family = "wasm")]
use web_sqlite as sqlite;

pub use anyhow;
