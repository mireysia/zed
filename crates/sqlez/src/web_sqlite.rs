//! The part of SQLite's C API that `sqlez` calls, for a browser, where SQLite isn't built:
//! `libsqlite3-sys` compiles SQLite against a C library that `wasm32-unknown-unknown` doesn't
//! have.
//!
//! It is a database that holds nothing: every database opens, every statement prepares and runs
//! to completion without a row, every binding succeeds, and nothing is kept. Zed's code that
//! reads and writes its state (the workspace's, the editors') runs unchanged in a browser, and
//! finds what a new profile would: nothing. The workspace's state will live on the server; until
//! then, the web client keeps what must outlive a write within a page (its key-value store) in
//! memory, see the `db` crate.

#![allow(non_camel_case_types, clippy::missing_safety_doc)]

use std::ffi::{c_char, c_int, c_uchar, c_void};

pub enum sqlite3 {}
pub enum sqlite3_stmt {}
pub enum sqlite3_backup {}

pub type sqlite3_int64 = i64;
pub type sqlite3_destructor_type = Option<unsafe extern "C" fn(*mut c_void)>;
pub type sqlite3_callback =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>;

pub const SQLITE_OK: c_int = 0;
pub const SQLITE_MISUSE: c_int = 21;
pub const SQLITE_ROW: c_int = 100;
pub const SQLITE_DONE: c_int = 101;

pub const SQLITE_INTEGER: c_int = 1;
pub const SQLITE_FLOAT: c_int = 2;
pub const SQLITE_TEXT: c_int = 3;
pub const SQLITE_BLOB: c_int = 4;
pub const SQLITE_NULL: c_int = 5;

pub const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
pub const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
pub const SQLITE_OPEN_URI: c_int = 0x0000_0040;
pub const SQLITE_OPEN_NOMUTEX: c_int = 0x0000_8000;

const NOT_AN_ERROR: &std::ffi::CStr = c"not an error";
/// What `sqlite3_sql` reports, for error messages: the statement's text isn't kept.
const NO_TEXT: &std::ffi::CStr = c"(a statement of the browser's database, which holds nothing)";

#[allow(non_snake_case)]
pub fn SQLITE_TRANSIENT() -> sqlite3_destructor_type {
    None
}

pub unsafe fn sqlite3_open_v2(
    _filename: *const c_char,
    database: *mut *mut sqlite3,
    _flags: c_int,
    _vfs: *const c_char,
) -> c_int {
    // A handle that is never dereferenced: no function here reads through it.
    // SAFETY: the caller passes a valid pointer, as SQLite requires.
    unsafe { *database = std::ptr::NonNull::dangling().as_ptr() };
    SQLITE_OK
}

pub unsafe fn sqlite3_errcode(_database: *mut sqlite3) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_errmsg(_database: *mut sqlite3) -> *const c_char {
    NOT_AN_ERROR.as_ptr()
}

pub unsafe fn sqlite3_error_offset(_database: *mut sqlite3) -> c_int {
    -1
}

pub unsafe fn sqlite3_extended_result_codes(_database: *mut sqlite3, _on: c_int) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_busy_timeout(_database: *mut sqlite3, _milliseconds: c_int) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_close(_database: *mut sqlite3) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_exec(
    _database: *mut sqlite3,
    _sql: *const c_char,
    _callback: sqlite3_callback,
    _argument: *mut c_void,
    error_message: *mut *mut c_char,
) -> c_int {
    if !error_message.is_null() {
        // SAFETY: checked for null; SQLite's callers pass a valid pointer or null.
        unsafe { *error_message = std::ptr::null_mut() };
    }
    SQLITE_OK
}

/// Prepares the whole text as one statement, which `sqlite3_step` then runs to completion.
pub unsafe fn sqlite3_prepare_v2(
    _database: *mut sqlite3,
    sql: *const c_char,
    _length: c_int,
    statement: *mut *mut sqlite3_stmt,
    tail: *mut *const c_char,
) -> c_int {
    // SAFETY: the caller passes a NUL-terminated text (`sqlez` passes no length) and valid
    // pointers or null, as SQLite requires.
    unsafe {
        if !statement.is_null() {
            *statement = std::ptr::NonNull::dangling().as_ptr();
        }
        if !tail.is_null() {
            *tail = sql.add(std::ffi::CStr::from_ptr(sql).count_bytes());
        }
    }
    SQLITE_OK
}

pub unsafe fn sqlite3_finalize(_statement: *mut sqlite3_stmt) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_reset(_statement: *mut sqlite3_stmt) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_step(_statement: *mut sqlite3_stmt) -> c_int {
    SQLITE_DONE
}

pub unsafe fn sqlite3_sql(_statement: *mut sqlite3_stmt) -> *const c_char {
    NO_TEXT.as_ptr()
}

/// Every statement counts as reading, so that a connection that may not write runs it too: it
/// changes nothing either way.
pub unsafe fn sqlite3_stmt_readonly(_statement: *mut sqlite3_stmt) -> c_int {
    1
}

/// As many as the caller binds: the text, and so its parameters, aren't kept.
pub unsafe fn sqlite3_bind_parameter_count(_statement: *mut sqlite3_stmt) -> c_int {
    c_int::MAX
}

pub unsafe fn sqlite3_bind_null(_statement: *mut sqlite3_stmt, _index: c_int) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_bind_int(
    _statement: *mut sqlite3_stmt,
    _index: c_int,
    _value: c_int,
) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_bind_int64(
    _statement: *mut sqlite3_stmt,
    _index: c_int,
    _value: sqlite3_int64,
) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_bind_double(
    _statement: *mut sqlite3_stmt,
    _index: c_int,
    _value: f64,
) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_bind_text(
    _statement: *mut sqlite3_stmt,
    _index: c_int,
    _text: *const c_char,
    _length: c_int,
    _destructor: sqlite3_destructor_type,
) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_bind_blob(
    _statement: *mut sqlite3_stmt,
    _index: c_int,
    _blob: *const c_void,
    _length: c_int,
    _destructor: sqlite3_destructor_type,
) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_column_type(_statement: *mut sqlite3_stmt, _column: c_int) -> c_int {
    SQLITE_NULL
}

pub unsafe fn sqlite3_column_int(_statement: *mut sqlite3_stmt, _column: c_int) -> c_int {
    0
}

pub unsafe fn sqlite3_column_int64(_statement: *mut sqlite3_stmt, _column: c_int) -> sqlite3_int64 {
    0
}

pub unsafe fn sqlite3_column_double(_statement: *mut sqlite3_stmt, _column: c_int) -> f64 {
    0.0
}

pub unsafe fn sqlite3_column_text(_statement: *mut sqlite3_stmt, _column: c_int) -> *const c_uchar {
    std::ptr::null()
}

pub unsafe fn sqlite3_column_blob(_statement: *mut sqlite3_stmt, _column: c_int) -> *const c_void {
    std::ptr::null()
}

pub unsafe fn sqlite3_column_bytes(_statement: *mut sqlite3_stmt, _column: c_int) -> c_int {
    0
}

pub unsafe fn sqlite3_backup_init(
    _destination: *mut sqlite3,
    _destination_name: *const c_char,
    _source: *mut sqlite3,
    _source_name: *const c_char,
) -> *mut sqlite3_backup {
    std::ptr::null_mut()
}

pub unsafe fn sqlite3_backup_step(_backup: *mut sqlite3_backup, _pages: c_int) -> c_int {
    SQLITE_MISUSE
}

pub unsafe fn sqlite3_backup_finish(_backup: *mut sqlite3_backup) -> c_int {
    SQLITE_OK
}
