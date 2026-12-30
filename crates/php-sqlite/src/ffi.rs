// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
// The result-code texts of `errstr` and the quoting of `escape_q` follow
// SQLite 3.45.1 (`src/main.c` `sqlite3ErrStr`, `src/printf.c` `%q`), which
// its authors dedicated to the public domain.
//! The database engine under `SQLite3` and the PDO `SQLite` driver: Turso
//! (`turso_core`), an in-process reimplementation of `SQLite` in Rust, behind
//! the handles and result codes of the `SQLite` C API that `ext/sqlite3` and
//! `ext/pdo_sqlite` are written against.
//!
//! * [`Connection`] — a database connection (`sqlite3*`);
//! * [`RawStatement`] — a prepared statement (`sqlite3_stmt*`) that keeps its
//!   connection alive;
//! * [`RawBlob`] — an incremental BLOB handle (`sqlite3_blob*`).
//!
//! Every call keeps the `SQLite` contract the extensions rely on: result codes,
//! the last error of the connection (`sqlite3_errcode()` /
//! `sqlite3_errmsg()`), `SQLITE_MISUSE` for calls on finalized or busy
//! objects, a NULL statement for SQL without any statement.
//!
//! User-defined functions, aggregates and collations are Rust trait objects
//! ([`ScalarFunction`], [`AggregateFunction`], [`CollationFunction`])
//! registered as Turso native functions and collations. They need the PHP
//! host (to call user callables). Turso only invokes them synchronously from
//! inside `prepare`/`step`, so every such call is wrapped in [`enter`], which
//! publishes the current call context ([`Cx`]) in a thread-local stack for
//! the duration of the call; handlers fetch it back with [`with_scope`].

use crate::authorize::{self, Stop};
use crate::beside::{apart, Joined};
use crate::compat::{self, Instead};
use crate::dialect::Opens;
use crate::disk::{self, Attached, Blind, DiskIo, FileState, Refusal, Together, Writer};
use crate::host::Cx;
use crate::journal::{Keep, Safety};
use crate::locks::{of_open_files, wait, Hold, LockError};
use crate::look::Look;
use crate::panics;
use crate::programs::{self, Programs};
use crate::reading::Reading;
use crate::rtree::Running;
use crate::rtree_sql::Step;
use crate::savepoints::Savepoints;
use crate::wal::{Mode, LONG};
use crate::{
    collations, dialect, explain, joins, messages, nothing, pragmas, rewrite, sorter, texts, views,
};
use php_runtime::fiber_local::FiberLocal;
use php_runtime::{Value, ZStr};
use std::cell::{Cell, Ref, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::c_int;
use std::fmt::Write as _;
use std::io::Read as _;
use std::num::NonZero;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use turso_core as tc;
use turso_core::types::IOResultOr;
use turso_core::{IOResult, Insn, LimboError, Numeric};

/// `SQLITE_OK`.
pub(crate) const SQLITE_OK: i32 = 0;
/// `SQLITE_ERROR`.
pub(crate) const SQLITE_ERROR: i32 = 1;
/// `SQLITE_PERM`.
const SQLITE_PERM: i32 = 3;
/// `SQLITE_ABORT`.
const SQLITE_ABORT: i32 = 4;
/// `SQLITE_BUSY`.
pub(crate) const SQLITE_BUSY: i32 = 5;
/// `SQLITE_LOCKED`.
pub(crate) const SQLITE_LOCKED: i32 = 6;
/// `SQLITE_NOMEM`.
pub(crate) const SQLITE_NOMEM: i32 = 7;
/// `SQLITE_READONLY`.
const SQLITE_READONLY: i32 = 8;
/// `SQLITE_INTERRUPT`.
pub(crate) const SQLITE_INTERRUPT: i32 = 9;
/// `SQLITE_IOERR`.
const SQLITE_IOERR: i32 = 10;
/// `SQLITE_INTERNAL`.
const SQLITE_INTERNAL: i32 = 2;
/// `SQLITE_CORRUPT`.
const SQLITE_CORRUPT: i32 = 11;
/// `SQLITE_CORRUPT_INDEX`: an index lacks a row of its table.
const SQLITE_CORRUPT_INDEX: i32 = SQLITE_CORRUPT | (3 << 8);
/// `SQLITE_FULL`.
const SQLITE_FULL: i32 = 13;
/// `SQLITE_NOTFOUND`.
pub(crate) const SQLITE_NOTFOUND: i32 = 12;
/// `SQLITE_CANTOPEN`.
const SQLITE_CANTOPEN: i32 = 14;
/// `SQLITE_SCHEMA`: "database schema has changed".
const SQLITE_SCHEMA: i32 = 17;
/// `SQLITE_TOOBIG`.
pub(crate) const SQLITE_TOOBIG: i32 = 18;
/// `SQLITE_CONSTRAINT`.
pub(crate) const SQLITE_CONSTRAINT: i32 = 19;
/// `SQLITE_MISUSE`.
pub(crate) const SQLITE_MISUSE: i32 = 21;
/// `SQLITE_NOLFS`.
pub(crate) const SQLITE_NOLFS: i32 = 22;
/// `SQLITE_AUTH`.
const SQLITE_AUTH: i32 = 23;
/// `SQLITE_RANGE`.
const SQLITE_RANGE: i32 = 25;
/// `SQLITE_NOTADB`.
const SQLITE_NOTADB: i32 = 26;
/// `SQLITE_ROW`.
pub(crate) const SQLITE_ROW: i32 = 100;
/// `SQLITE_DONE`.
pub(crate) const SQLITE_DONE: i32 = 101;
/// `SQLITE_ABORT_ROLLBACK` (`SQLITE_ABORT | (2<<8)`).
const SQLITE_ABORT_ROLLBACK: i32 = SQLITE_ABORT | (2 << 8);

/// `SQLITE_INTEGER`.
pub(crate) const SQLITE_INTEGER: i32 = 1;
/// `SQLITE_FLOAT`.
pub(crate) const SQLITE_FLOAT: i32 = 2;
/// `SQLITE_TEXT`.
pub(crate) const SQLITE_TEXT: i32 = 3;
/// `SQLITE_BLOB`.
pub(crate) const SQLITE_BLOB: i32 = 4;
/// `SQLITE_NULL`.
pub(crate) const SQLITE_NULL: i32 = 5;
/// `SQLITE_UTF8`.
pub(crate) const SQLITE_UTF8: i32 = 1;
/// `SQLITE_DETERMINISTIC` (a function flag).
const SQLITE_DETERMINISTIC: i64 = 0x800;

/// `SQLITE_OPEN_READONLY`.
const SQLITE_OPEN_READONLY: i32 = 0x1;
/// `SQLITE_OPEN_CREATE`.
const SQLITE_OPEN_CREATE: i32 = 0x4;
/// `SQLITE_OPEN_URI`.
pub(crate) const SQLITE_OPEN_URI: i32 = 0x40;
/// `SQLITE_OPEN_MEMORY`.
const SQLITE_OPEN_MEMORY: i32 = 0x80;

/// `SQLITE_ATTACH` authorizer action code.
pub(crate) const SQLITE_ATTACH: i32 = 24;
/// `SQLITE_DENY` authorizer result.
pub(crate) const SQLITE_DENY: i32 = 1;
/// `SQLITE_IGNORE` authorizer result.
pub(crate) const SQLITE_IGNORE: i32 = 2;

/// `SQLITE_MAX_LENGTH`, the largest string `sqlite3_mprintf()` builds.
const SQLITE_MAX_LENGTH: usize = 1_000_000_000;

thread_local! {
    /// The active call contexts of each fiber (innermost last): a callback
    /// that suspends its fiber leaves the call it belongs to unfinished
    /// while others begin and end.
    static SCOPES: FiberLocal<Vec<*mut Cx<'static>>> = const { FiberLocal::new(Vec::new()) };
    /// Alive until thread-local teardown reaches it; see [`engine_tls_alive`].
    static ENGINE_TLS_MARK: TlsMark = const { TlsMark };
    /// This thread's connections to file databases ([`checkpoint_open_files`]).
    static LIVE_FILES: RefCell<Vec<std::rc::Weak<Connection>>> = const { RefCell::new(Vec::new()) };
}

/// The value of [`ENGINE_TLS_MARK`]: it only needs a destructor, so that
/// teardown destroys it.
struct TlsMark;

impl Drop for TlsMark {
    fn drop(&mut self) {}
}

/// Registers the thread-locals the engine uses when a connection closes: its
/// buffer cache (an engine buffer returns itself to it when dropped) and its
/// random numbers (each new log starts with some), then [`ENGINE_TLS_MARK`].
/// Thread-local teardown runs in the reverse order of registration, so it
/// destroys the mark before them.
fn prime_engine_tls() {
    drop(tc::Buffer::new_temporary(1));
    let _ = tc::IO::generate_random_number(&tc::MemoryIO::new());
    let _ = ENGINE_TLS_MARK.try_with(|_| ());
}

/// Whether engine objects can still be dropped. Persistent PDO handles live
/// in a thread-local and are dropped by thread-local teardown at process
/// exit, possibly after the engine's buffer cache is gone, when dropping an
/// engine object would panic. Once teardown has passed the mark, engine
/// objects are leaked instead; the process is ending.
fn engine_tls_alive() -> bool {
    ENGINE_TLS_MARK.try_with(|_| ()).is_ok()
}

/// Runs `f` (which performs database calls that may invoke user callbacks)
/// with `cx` published as the current call context.
pub(crate) fn enter<R>(cx: &mut Cx<'_>, f: impl FnOnce() -> R) -> R {
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            SCOPES.with(|s| {
                s.get().borrow_mut().pop();
            });
        }
    }
    let raw: *mut Cx<'_> = cx;
    // Only the lifetime parameter is erased; the pointer is removed from the
    // stack (by `Pop`) before `cx`'s borrow ends.
    let raw = raw.cast::<Cx<'static>>();
    SCOPES.with(|s| s.get().borrow_mut().push(raw));
    let _pop = Pop;
    f()
}

/// Gives a callback handler access to the innermost call context (`None` when
/// a callback runs outside any [`enter`], e.g. from a destructor).
pub(crate) fn with_scope<R>(f: impl for<'s, 'h> FnOnce(Option<&'s mut Cx<'h>>) -> R) -> R {
    let top = SCOPES.with(|s| s.get().borrow().last().copied());
    match top {
        // SAFETY: the pointer was pushed by `enter` from a live `&mut Cx`
        // whose borrow outlives the `enter` call, and it is popped before
        // `enter` returns. `enter`'s closure never touches that `Cx` itself
        // (it is mutably borrowed by `enter`), so this is the only live
        // access path while the engine runs the callback. Nested `enter`
        // calls push reborrows derived from this reference and pop them
        // before control returns here; those of other fibers are on stacks
        // of their own (`FiberLocal`).
        Some(raw) => f(Some(unsafe { &mut *raw })),
        None => f(None),
    }
}

/// The bytes of PHP text up to the first NUL byte, as C code receiving a
/// `char *` sees them.
fn until_nul(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    &bytes[..end]
}

/// PHP bytes as engine text. The engine keeps text as UTF-8, so invalid
/// sequences become U+FFFD.
fn text_of(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `sqlite3_libversion()`: the `SQLite` version the engine is compatible with.
pub(crate) fn libversion() -> String {
    turso_sqlite::SQLITE_VERSION.to_string()
}

/// `sqlite3_libversion_number()`.
pub(crate) fn libversion_number() -> i32 {
    turso_sqlite::SQLITE_VERSION_NUMBER
}

/// `sqlite3_errstr(rc)` (`sqlite3ErrStr()`).
pub(crate) fn errstr(rc: i32) -> Vec<u8> {
    const MESSAGES: [Option<&str>; 29] = [
        Some("not an error"),
        Some("SQL logic error"),
        None,
        Some("access permission denied"),
        Some("query aborted"),
        Some("database is locked"),
        Some("database table is locked"),
        Some("out of memory"),
        Some("attempt to write a readonly database"),
        Some("interrupted"),
        Some("disk I/O error"),
        Some("database disk image is malformed"),
        Some("unknown operation"),
        Some("database or disk is full"),
        Some("unable to open database file"),
        Some("locking protocol"),
        None,
        Some("database schema has changed"),
        Some("string or blob too big"),
        Some("constraint failed"),
        Some("datatype mismatch"),
        Some("bad parameter or other API misuse"),
        None,
        Some("authorization denied"),
        None,
        Some("column index out of range"),
        Some("file is not a database"),
        Some("notification message"),
        Some("warning message"),
    ];
    let text = match rc {
        SQLITE_ABORT_ROLLBACK => "abort due to ROLLBACK",
        SQLITE_ROW => "another row available",
        SQLITE_DONE => "no more rows available",
        _ => usize::try_from(rc & 0xff)
            .ok()
            .and_then(|i| MESSAGES.get(i).copied().flatten())
            .unwrap_or("unknown error"),
    };
    text.as_bytes().to_vec()
}

/// `sqlite3_errmsg(NULL)` ("out of memory").
pub(crate) fn errmsg_null() -> Vec<u8> {
    errstr(SQLITE_NOMEM)
}

/// `sqlite3_errcode(NULL)` (`SQLITE_NOMEM`).
pub(crate) fn errcode_null() -> i32 {
    SQLITE_NOMEM
}

/// The single quotes in `s`.
fn bytecount_quotes(s: &[u8]) -> usize {
    s.split(|&b| b == b'\'').count() - 1
}

/// `sqlite3_mprintf("%q", s)`: doubles single quotes (stops at NUL). `None`
/// when the result would exceed `SQLITE_MAX_LENGTH`, where `SQLite` gives a
/// NULL pointer.
pub(crate) fn escape_q(s: &[u8]) -> Option<Vec<u8>> {
    let s = until_nul(s);
    let quotes = bytecount_quotes(s);
    // printf.c sizes its buffer as length + quotes + 3 and refuses one
    // larger than the accumulator's limit.
    if s.len() + quotes + 3 > SQLITE_MAX_LENGTH {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() + quotes);
    for &b in s {
        out.push(b);
        if b == b'\'' {
            out.push(b'\'');
        }
    }
    Some(out)
}

/// The engine's refusal of a write on a `query_only` connection, which is
/// how a connection opened read-only on a database that is open read-write
/// elsewhere in the process refuses writes.
const QUERY_ONLY_REFUSALS: [&str; 2] = [
    "Cannot execute write statement in query_only mode",
    "Cannot execute VACUUM in query_only mode",
];

/// The extended code of `unixWrite()` and the like for a file that can't be
/// read or written. One that can't be opened has the engine's code.
fn io_error_code(err: &LimboError) -> Option<i32> {
    use std::io::ErrorKind;
    let LimboError::CompletionError(err) = err else {
        return None;
    };
    let (kind, what) = match err {
        tc::CompletionError::IOError(_, "open") => return None,
        tc::CompletionError::IOError(kind, what) => (*kind, *what),
        #[cfg(unix)]
        tc::CompletionError::RustixIOError(err) => (err.kind(), ""),
        tc::CompletionError::ShortWrite => (ErrorKind::StorageFull, ""),
        _ => return None,
    };
    if kind == ErrorKind::StorageFull {
        return Some(SQLITE_FULL);
    }
    let of = match what {
        "read" | "pread" => 1,
        "pwrite" | "pwritev" => 3,
        "sync" => 4,
        "truncate" => 6,
        "metadata" => 7,
        _ => 0,
    };
    Some(SQLITE_IOERR | (of << 8))
}

/// The code and message an engine error leaves on the connection: the
/// extended result code (which `sqlite3_errcode()` masks to the primary
/// one) and `SQLite`'s text. `SQLITE_BUSY`, `SQLITE_INTERRUPT` and
/// `SQLITE_READONLY` carry `SQLite`'s standard texts.
fn error_state(err: LimboError) -> (i32, Option<Vec<u8>>) {
    match &err {
        LimboError::ParseError(m) if QUERY_ONLY_REFUSALS.contains(&m.as_str()) => {
            return (SQLITE_READONLY, None)
        }
        LimboError::Busy
        | LimboError::BusySnapshot
        | LimboError::Interrupt
        | LimboError::ReadOnly => {
            return (err.sqlite_extended_result_code(), None);
        }
        // The engine says what of the page is wrong; SQLite doesn't.
        LimboError::Corrupt(m) if panics::is_missing_in_index(m) => {
            return (SQLITE_CORRUPT_INDEX, None);
        }
        LimboError::Corrupt(m) if panics::is_damage(m) => return (SQLITE_CORRUPT, None),
        LimboError::InternalError(m) if m.starts_with(panics::FAULT) => {
            return (SQLITE_INTERNAL, Some(m.clone().into_bytes()));
        }
        // (Those of `rtree`: the engine's text starts with words of its own.)
        LimboError::Corrupt(m) if m.starts_with("database disk") || m.starts_with("undersize") => {
            return (SQLITE_CORRUPT, Some(m.clone().into_bytes()));
        }
        LimboError::SqlError(m) if m == crate::rtree::LOCKED => return (SQLITE_LOCKED, None),
        _ => {}
    }
    if let Some(code) = io_error_code(&err) {
        return (code, None);
    }
    let code = err.sqlite_extended_result_code();
    let msg = err.into_sqlite_error().to_string();
    if msg.starts_with("I/O error: short read on page ") {
        return (SQLITE_CORRUPT, None);
    }
    (code, Some(msg.into_bytes()))
}

/// Runs `stmt` to its next row (`true`) or its end (`false`), driving the
/// engine's I/O. Constraint violations keep their kind, for the extended
/// result code.
pub(crate) fn step_blocking(stmt: &mut tc::Statement) -> Result<bool, LimboError> {
    let done = panics::caught(|| step_to_row(stmt)).unwrap_or_else(|fault| {
        // The engine didn't end this run: the reset undoes what it wrote and
        // gives its locks back.
        let _ = panics::caught(|| stmt.reset_best_effort());
        Err(fault)
    });
    if let Err(e) = &done {
        crate::reading::failed(stmt, e);
    }
    done
}

fn step_to_row(stmt: &mut tc::Statement) -> Result<bool, LimboError> {
    loop {
        match stmt.step_with_structured_errors()? {
            tc::StepResult::Row => return Ok(true),
            tc::StepResult::Done => return Ok(false),
            tc::StepResult::Interrupt => return Err(LimboError::Interrupt),
            tc::StepResult::Busy => return Err(LimboError::Busy),
            tc::StepResult::Sleep { duration } => {
                if !duration.is_zero() {
                    std::thread::sleep(duration);
                }
            }
            tc::StepResult::IO | tc::StepResult::Yield => {
                stmt._io().step()?;
            }
        }
    }
}

/// Ends the read transaction in which queries have joined others.
fn end_reading(conn: &Arc<tc::Connection>) {
    let _preparing = dialect::preparing(conn);
    for sql in ["BEGIN", "COMMIT"] {
        let _ = conn.execute(sql);
    }
}

/// The databases `stmt` opens, with the version of the schema it was compiled
/// for.
fn databases(stmt: &tc::Statement) -> impl Iterator<Item = (usize, u32)> + '_ {
    let program = stmt.get_program();
    program.insns.iter().filter_map(|insn| match insn {
        Insn::Transaction {
            db, schema_cookie, ..
        } => Some((*db, *schema_cookie)),
        _ => None,
    })
}

/// Goes on with the pages the connection has, after a commit of its own. When
/// the log has more than 1,000 pages, the engine then moves them into the
/// database, and would take that for a change by somebody else: it would drop
/// its pages, and the queries that are open would end there, without an error.
/// `false` when somebody else has written since.
fn keep_pages(conn: &tc::Connection) -> bool {
    let pager = conn.get_pager();
    let Some(wal) = pager.wal() else {
        return true;
    };
    let ours = pager.wal_pos();
    let kept = !wal.mvcc_refresh_if_db_changed() || pager.wal_pos() == ours;
    if !kept {
        pager.clear_page_cache(false);
        pager.set_schema_cookie(None);
    }
    kept
}

/// `sql` from its first statement on: without the whitespace, the comments and
/// the empty statements before it. The engine skips a leading `;` too, so
/// what is asked about a statement must not stop there.
fn skip_space(sql: &[u8]) -> &[u8] {
    if sql.first().is_some_and(u8::is_ascii_alphabetic) {
        // Nearly always, and each statement is asked for its keyword many times.
        return sql;
    }
    let mut i = 0;
    loop {
        while sql
            .get(i)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b';')
        {
            i += 1;
        }
        if sql[i..].starts_with(b"--") {
            i += sql[i..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(sql.len() - i, |n| n + 1);
        } else if sql[i..].starts_with(b"/*") {
            i += sql[i + 2..]
                .windows(2)
                .position(|w| w == b"*/")
                .map_or(sql.len() - i, |n| n + 4);
        } else {
            break;
        }
    }
    &sql[i..]
}

/// `sql` past the keyword `kw` (lowercase) it starts with, after whitespace
/// and comments.
#[inline]
pub(crate) fn after_keyword<'a>(sql: &'a [u8], kw: &[u8]) -> Option<&'a [u8]> {
    // Each step asks a statement for a dozen keywords, and most begin with
    // another letter.
    match (sql.first(), kw.first()) {
        (Some(first), Some(wanted))
            if first.is_ascii_alphabetic() && !first.eq_ignore_ascii_case(wanted) =>
        {
            None
        }
        _ => keyword_of(sql, kw),
    }
}

fn keyword_of<'a>(sql: &'a [u8], kw: &[u8]) -> Option<&'a [u8]> {
    let rest = skip_space(sql);
    (rest.len() >= kw.len()
        && rest[..kw.len()].eq_ignore_ascii_case(kw)
        && !rest
            .get(kw.len())
            .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80))
    .then(|| &rest[kw.len()..])
}

/// Whether `sql` starts with the keyword `kw` (lowercase), after whitespace
/// and comments.
pub(crate) fn starts_with_keyword(sql: &[u8], kw: &[u8]) -> bool {
    after_keyword(sql, kw).is_some()
}

/// The word after OR in an INSERT or UPDATE.
fn conflict_of(sql: &[u8]) -> Option<&[u8]> {
    if starts_with_keyword(sql, b"replace") {
        return Some(b"replace");
    }
    let rest = after_keyword(sql, b"insert").or_else(|| after_keyword(sql, b"update"))?;
    let rest = skip_space(after_keyword(rest, b"or")?);
    let end = rest.iter().position(|b| !b.is_ascii_alphabetic());
    Some(&rest[..end.unwrap_or(rest.len())])
}

/// The first statement of `sql` if it is of a kind [`Conn::exec_vtab_ddl`]
/// runs for some tables, and where it ends.
fn vtab_ddl(sql: &[u8]) -> Option<(tc::ast::Stmt, usize)> {
    use turso_core::ast::{Cmd, Stmt};
    let kinds: [&[u8]; 3] = [b"drop", b"create", b"alter"];
    if !kinds.iter().any(|kind| starts_with_keyword(sql, kind)) {
        return None;
    }
    let mut parser = turso_parser::parser::Parser::new(sql);
    match parser.next_cmd() {
        Ok(Some(Cmd::Stmt(
            stmt @ (Stmt::DropTable { .. } | Stmt::CreateVirtualTable(_) | Stmt::AlterTable(_)),
        ))) => Some((stmt, parser.offset())),
        _ => None,
    }
}

/// Whether `sql` starts with `BEGIN EXCLUSIVE`.
fn is_begin_exclusive(sql: &[u8]) -> bool {
    after_keyword(sql, b"begin").is_some_and(|rest| starts_with_keyword(rest, b"exclusive"))
}

/// Whether `sql` ends a transaction (`COMMIT`, `END`, `ROLLBACK [TRANSACTION]`,
/// excluding `ROLLBACK [TRANSACTION] TO <savepoint>`).
fn is_end_tx(sql: &[u8]) -> bool {
    if starts_with_keyword(sql, b"commit") || starts_with_keyword(sql, b"end") {
        return true;
    }
    let Some(rest) = after_keyword(sql, b"rollback") else {
        return false;
    };
    let rest = after_keyword(rest, b"transaction").unwrap_or(rest);
    after_keyword(rest, b"to").is_none()
}

/// Whether `sql` is `PRAGMA [schema.]integrity_check` or `quick_check`.
fn is_integrity_pragma(sql: &[u8]) -> bool {
    let Some(rest) = after_keyword(sql, b"pragma") else {
        return false;
    };
    let toks = compat::tokens(rest);
    let name = match toks.as_slice() {
        [_, dot, n, ..] if dot.is(rest, ".") => n.name(rest),
        [n, ..] => n.name(rest),
        _ => return false,
    };
    name.eq_ignore_ascii_case("integrity_check") || name.eq_ignore_ascii_case("quick_check")
}

/// Whether `sql` is a `SELECT ... FROM ...` without a top-level `ORDER BY`,
/// whose row order `PRAGMA reverse_unordered_selects = 1` reverses.
fn is_unordered_select(sql: &[u8]) -> bool {
    use turso_core::ast::{Cmd, OneSelect, Stmt};
    if !starts_with_keyword(sql, b"select") && !starts_with_keyword(sql, b"with") {
        return false;
    }
    let Some(Ok(Cmd::Stmt(Stmt::Select(select)))) = turso_parser::parser::Parser::new(sql).next()
    else {
        return false;
    };
    if !select.order_by.is_empty() {
        return false;
    }
    matches!(select.body.select, OneSelect::Select { from: Some(_), .. })
}

/// Formats a `tc::Value` as an inline SQL literal for recursive trigger substitution.
fn sql_literal(val: &tc::Value) -> String {
    match val {
        tc::Value::Null => "NULL".to_string(),
        tc::Value::Numeric(Numeric::Integer(i)) => i.to_string(),
        tc::Value::Numeric(Numeric::Float(f)) => {
            let f = f64::from(*f);
            if f.is_finite() {
                format!("{f:?}")
            } else {
                "NULL".to_string()
            }
        }
        tc::Value::Text(t) => format!("'{}'", t.as_str().replace('\'', "''")),
        tc::Value::Blob(b) => {
            let mut s = String::with_capacity(b.len() * 2 + 3);
            s.push_str("X'");
            for byte in b {
                let _ = write!(s, "{byte:02X}");
            }
            s.push('\'');
            s
        }
    }
}

/// Substitutes `NEW.<col>` or `OLD.<col>` references in an expression with SQL
/// literal AST nodes for `values` (`(col_name, value)` pairs + optional `rowid`).
fn substitute_trigger_expr(
    expr: &mut tc::ast::Expr,
    qualifier: &str,
    rowid: i64,
    cols: &[(String, tc::Value)],
) {
    use tc::ast::{Expr, Literal};
    let to_expr = |v: &tc::Value| -> Expr {
        match v {
            tc::Value::Null => Expr::Literal(Literal::Null),
            tc::Value::Numeric(Numeric::Integer(i)) => {
                Expr::Literal(Literal::Numeric(i.to_string()))
            }
            tc::Value::Numeric(Numeric::Float(f)) => {
                Expr::Literal(Literal::Numeric(format!("{:?}", f64::from(*f))))
            }
            tc::Value::Text(t) => Expr::Literal(Literal::String(format!(
                "'{}'",
                t.as_str().replace('\'', "''")
            ))),
            tc::Value::Blob(b) => {
                let mut hex = String::with_capacity(b.len() * 2);
                for byte in b {
                    let _ = write!(hex, "{byte:02X}");
                }
                Expr::Literal(Literal::Blob(hex))
            }
        }
    };
    let _ = tc::walk_expr_mut(expr, &mut |e: &mut Expr| {
        if let Expr::Qualified(q, c) = e {
            if q.as_str().eq_ignore_ascii_case(qualifier) {
                let cname = c.as_str();
                if let Some((_, v)) = cols.iter().find(|(n, _)| n.eq_ignore_ascii_case(cname)) {
                    *e = to_expr(v);
                } else if cname.eq_ignore_ascii_case("rowid")
                    || cname.eq_ignore_ascii_case("_rowid_")
                    || cname.eq_ignore_ascii_case("oid")
                {
                    *e = Expr::Literal(Literal::Numeric(rowid.to_string()));
                }
            }
        }
        Ok(tc::WalkControl::Continue)
    });
}

fn substitute_trigger_cmd(
    cmd: &mut tc::ast::TriggerCmd,
    qualifier: &str,
    rowid: i64,
    cols: &[(String, tc::Value)],
) {
    use tc::ast::{OneSelect, ResultColumn, TriggerCmd};
    match cmd {
        TriggerCmd::Insert { select, .. } => match &mut select.body.select {
            OneSelect::Values(rows) => {
                for row in rows {
                    for e in row {
                        substitute_trigger_expr(e, qualifier, rowid, cols);
                    }
                }
            }
            OneSelect::Select {
                columns,
                where_clause,
                ..
            } => {
                for c in columns {
                    if let ResultColumn::Expr(e, _) = c {
                        substitute_trigger_expr(e, qualifier, rowid, cols);
                    }
                }
                if let Some(w) = where_clause {
                    substitute_trigger_expr(w, qualifier, rowid, cols);
                }
            }
        },
        TriggerCmd::Delete { where_clause, .. } => {
            if let Some(w) = where_clause {
                substitute_trigger_expr(w, qualifier, rowid, cols);
            }
        }
        TriggerCmd::Update {
            sets, where_clause, ..
        } => {
            for s in sets {
                substitute_trigger_expr(&mut s.expr, qualifier, rowid, cols);
            }
            if let Some(w) = where_clause {
                substitute_trigger_expr(w, qualifier, rowid, cols);
            }
        }
        TriggerCmd::Select(_) => {}
    }
}

/// Snapshot captured before a DML statement when `PRAGMA recursive_triggers = ON`.
struct RecursiveDml {
    auto_guard: Option<bool>,
    kind: RecursiveDmlKind,
}

enum RecursiveDmlKind {
    ReplaceOnly,
    Insert {
        table: String,
        col_names: Vec<String>,
        prev_rowids: HashSet<i64>,
        direct_count: usize,
    },
    Delete {
        table: String,
        col_names: Vec<String>,
        before_rows: HashMap<i64, Vec<tc::Value>>,
        direct_ids: HashSet<i64>,
    },
}

/// Tracks which connection currently holds a `BEGIN EXCLUSIVE` transaction on
/// each shared in-memory database (`cache=shared`), so another connection
/// contending with it receives `SQLite`'s `"database schema is locked: main"`.
static SHARED_EXCLUSIVE: LazyLock<Mutex<HashMap<String, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn set_shared_exclusive(name: &str, owner: usize) {
    SHARED_EXCLUSIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(name.to_string(), owner);
}

fn clear_shared_exclusive(name: &str, owner: usize) {
    let mut map = SHARED_EXCLUSIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if map.get(name) == Some(&owner) {
        map.remove(name);
    }
}

fn shared_exclusive_held_by_other(name: &str, me: usize) -> bool {
    SHARED_EXCLUSIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(name)
        .is_some_and(|&owner| owner != me)
}

/// `sql` without the `EXPLAIN` or `EXPLAIN QUERY PLAN` it starts with.
pub(crate) fn without_explain(sql: &[u8]) -> &[u8] {
    let Some(rest) = after_keyword(sql, b"explain") else {
        return sql;
    };
    after_keyword(rest, b"query")
        .and_then(|r| after_keyword(r, b"plan"))
        .unwrap_or(rest)
}

/// The text of a quoted SQL string literal.
fn dequote(s: &str) -> String {
    s.strip_prefix('\'')
        .and_then(|t| t.strip_suffix('\''))
        .map_or_else(|| s.to_string(), |t| t.replace("''", "'"))
}

/// PHP's directory, which isn't always the process's.
fn current_dir() -> PathBuf {
    php_support::vcwd::current_dir().unwrap_or_default()
}

/// Whether `stmt` is an `ATTACH` or a `VACUUM INTO`.
fn opens_file(stmt: &turso_core::ast::Stmt) -> bool {
    use turso_core::ast::Stmt;
    matches!(
        stmt,
        Stmt::Attach { .. } | Stmt::Vacuum { into: Some(_), .. }
    )
}

/// What of `text` is a C string.
fn c_string(mut text: String) -> String {
    if let Some(end) = text.find('\0') {
        text.truncate(end);
    }
    text
}

/// How a statement opens a file.
#[derive(Debug)]
struct Opening {
    with: Opens,
    /// The directory in which the authorizer was asked about the file of an
    /// `ATTACH`.
    asked_in: Option<PathBuf>,
}

/// One authorizer call: the action code and its four arguments.
type AuthCall = (i32, [Option<String>; 4]);

/// The text of a file-name or name expression (`codeAttach`: a string
/// literal or a bare name; `NULL` otherwise).
fn name_argument(expr: &turso_core::ast::Expr) -> Option<String> {
    use turso_core::ast::{Expr, Literal};
    match expr {
        Expr::Literal(Literal::String(s)) => Some(dequote(s)),
        Expr::Id(n) | Expr::Name(n) => Some(n.as_str().to_string()),
        _ => None,
    }
}

/// The schema database name of a qualified name (`main` by default) and
/// whether it is `temp`.
fn schema_db(q: &turso_core::ast::QualifiedName) -> (String, bool) {
    let db = q
        .namespace
        .as_ref()
        .map_or_else(|| "main".to_string(), |n| n.as_str().to_string());
    let temp = db.eq_ignore_ascii_case("temp");
    (db, temp)
}

/// The authorizer calls of `DROP TABLE` / `DROP VIEW` (`sqlite3DropTable`).
fn drop_calls(q: &turso_core::ast::QualifiedName, view: bool) -> Vec<AuthCall> {
    const DELETE: i32 = 9;
    const DROP_TABLE: i32 = 11;
    const DROP_TEMP_TABLE: i32 = 13;
    const DROP_TEMP_VIEW: i32 = 15;
    const DROP_VIEW: i32 = 17;
    const READ: i32 = 20;
    const UPDATE: i32 = 23;
    let (db, temp) = schema_db(q);
    let code = match (view, temp) {
        (false, false) => DROP_TABLE,
        (false, true) => DROP_TEMP_TABLE,
        (true, false) => DROP_VIEW,
        (true, true) => DROP_TEMP_VIEW,
    };
    let name = Some(q.name.as_str().to_string());
    let schema = Some(
        if temp {
            "sqlite_temp_master"
        } else {
            "sqlite_master"
        }
        .to_string(),
    );
    let mut calls = vec![
        (DELETE, [schema.clone(), None, Some(db.clone()), None]),
        (code, [name.clone(), None, Some(db.clone()), None]),
        (DELETE, [name, None, Some(db.clone()), None]),
    ];
    if view {
        calls.extend(gone_calls(schema.as_ref(), &db, ["tbl_name", "type"]));
    } else {
        calls.extend([
            (DELETE, [schema.clone(), None, Some(db.clone()), None]),
            (
                READ,
                [
                    schema.clone(),
                    Some("tbl_name".to_string()),
                    Some(db.clone()),
                    None,
                ],
            ),
            (
                READ,
                [
                    schema.clone(),
                    Some("type".to_string()),
                    Some(db.clone()),
                    None,
                ],
            ),
            (
                UPDATE,
                [
                    schema.clone(),
                    Some("rootpage".to_string()),
                    Some(db.clone()),
                    None,
                ],
            ),
            (READ, [schema, Some("rootpage".to_string()), Some(db), None]),
        ]);
    }
    calls
}

/// The calls about the row of `sqlite_schema` a `CREATE TABLE` or `VIEW` fills
/// in (`sqlite3EndTable()`), for the schema table `schema` of `db`.
fn row_calls(schema: Option<&String>, db: &str) -> Vec<AuthCall> {
    const READ: i32 = 20;
    const UPDATE: i32 = 23;
    let call = |code: i32, column: &str| {
        let column = Some(column.to_string());
        (code, [schema.cloned(), column, Some(db.to_string()), None])
    };
    let mut calls: Vec<AuthCall> = ["type", "name", "tbl_name", "rootpage", "sql"]
        .iter()
        .map(|c| call(UPDATE, c))
        .collect();
    calls.push(call(READ, "ROWID"));
    calls
}

/// The calls about the row of `sqlite_schema` a `DROP` deletes, found by the
/// columns `by`.
fn gone_calls(schema: Option<&String>, db: &str, by: [&str; 2]) -> Vec<AuthCall> {
    const DELETE: i32 = 9;
    const READ: i32 = 20;
    let call = |code: i32, column: Option<&str>| {
        let column = column.map(str::to_string);
        (code, [schema.cloned(), column, Some(db.to_string()), None])
    };
    vec![
        call(DELETE, None),
        call(READ, Some(by[0])),
        call(READ, Some(by[1])),
    ]
}

/// Whether `stmt` drops an object the databases don't have, or not in the
/// one it names.
fn drops_nothing(conn: &Arc<tc::Connection>, stmt: &turso_core::ast::Stmt) -> bool {
    use turso_core::ast::Stmt;
    let (Stmt::DropTable { tbl_name: q, .. }
    | Stmt::DropView { view_name: q, .. }
    | Stmt::DropIndex { idx_name: q, .. }
    | Stmt::DropTrigger {
        trigger_name: q, ..
    }) = stmt
    else {
        return false;
    };
    let name = q.name.as_str();
    let given = q.namespace.as_ref().map(|n| n.as_str().to_string());
    let plain = given.as_ref().and_then(|given| {
        let rules = dialect::rules(conn)?;
        rules.attached_as(given)
    });
    let database = plain.or(given);
    let found = dialect::find_all(conn, database.as_deref(), |id, _| {
        conn.with_schema(id, |schema| match stmt {
            Stmt::DropIndex { .. } => schema
                .get_index_by_name(tc::NamespaceId::ROOT, name)
                .map(|_| ()),
            Stmt::DropTrigger { .. } => schema.get_trigger(tc::NamespaceId::ROOT, name).map(|_| ()),
            _ => None,
        })
    });
    found.is_none() && dialect::find(conn, database.as_deref(), name).is_none()
}

/// The authorizer calls `SQLite` makes while compiling the statement
/// at the start of `sql`: the statement's own action, column `SQLITE_READ`
/// calls, and for schema changes, the write to the schema table. With `all`
/// false, only an `ATTACH` is reported.
#[allow(clippy::too_many_lines)] // one arm per statement kind
fn authorizer_calls(
    sql: &[u8],
    all: bool,
    conn: Option<&std::sync::Arc<tc::Connection>>,
) -> Vec<AuthCall> {
    use turso_core::ast::{Cmd, PragmaBody, Stmt};
    const CREATE_INDEX: i32 = 1;
    const CREATE_TABLE: i32 = 2;
    const CREATE_TEMP_INDEX: i32 = 3;
    const CREATE_TEMP_TABLE: i32 = 4;
    const CREATE_TEMP_VIEW: i32 = 6;
    const CREATE_VIEW: i32 = 8;
    const DELETE: i32 = 9;
    const INSERT: i32 = 18;
    const PRAGMA: i32 = 19;
    const READ: i32 = 20;
    const TRANSACTION: i32 = 22;
    const UPDATE: i32 = 23;
    const DETACH: i32 = 25;
    const REINDEX: i32 = 27;
    const SAVEPOINT: i32 = 32;
    if !all && !starts_with_keyword(sql, b"attach") {
        return Vec::new();
    }
    let cmd = match turso_parser::parser::Parser::new(sql).next() {
        Some(Ok(cmd)) => cmd,
        // What the engine's parser refuses may still run in another form.
        Some(Err(_)) => {
            let parse = |blobs| rewrite::parse(&engine_sql(sql, blobs).0, None).ok();
            match parse(true).or_else(|| parse(false)) {
                Some((Some(cmd), _)) => cmd,
                _ => return Vec::new(),
            }
        }
        None => return Vec::new(),
    };
    let (Cmd::Stmt(stmt) | Cmd::Explain(stmt) | Cmd::ExplainQueryPlan { stmt, .. }) = cmd;
    let s = |t: &str| Some(t.to_string());
    let schema_table = |temp: bool| {
        s(if temp {
            "sqlite_temp_master"
        } else {
            "sqlite_master"
        })
    };
    let call = |code: i32, a: Option<String>, b: Option<String>, db: Option<String>| {
        (code, [a, b, db, None])
    };
    let there =
        |db: &str, name: &str| conn.is_some_and(|c| dialect::find(c, Some(db), name).is_some());
    // `SQLite` asks nothing about the drop of what isn't there.
    if conn.is_some_and(|c| drops_nothing(c, &stmt)) {
        return Vec::new();
    }
    match stmt {
        Stmt::Attach { expr, .. } => vec![call(SQLITE_ATTACH, name_argument(&expr), None, None)],
        _ if !all => Vec::new(),
        Stmt::CreateTable {
            temporary,
            tbl_name,
            ..
        } => {
            let (db, temp) = schema_db(&tbl_name);
            let temp = temp || temporary;
            let db = if temporary { "temp".to_string() } else { db };
            let mut calls = vec![
                call(INSERT, schema_table(temp), None, Some(db.clone())),
                call(
                    if temp {
                        CREATE_TEMP_TABLE
                    } else {
                        CREATE_TABLE
                    },
                    s(tbl_name.name.as_str()),
                    None,
                    Some(db.clone()),
                ),
            ];
            if !there(&db, tbl_name.name.as_str()) {
                calls.extend(row_calls(schema_table(temp).as_ref(), &db));
            }
            calls
        }
        Stmt::CreateView {
            temporary,
            view_name,
            ..
        } => {
            let (db, temp) = schema_db(&view_name);
            let temp = temp || temporary;
            let db = if temporary { "temp".to_string() } else { db };
            let mut calls = vec![
                call(INSERT, schema_table(temp), None, Some(db.clone())),
                call(
                    if temp { CREATE_TEMP_VIEW } else { CREATE_VIEW },
                    s(view_name.name.as_str()),
                    None,
                    Some(db.clone()),
                ),
            ];
            if !there(&db, view_name.name.as_str()) {
                calls.extend(row_calls(schema_table(temp).as_ref(), &db));
            }
            calls
        }
        Stmt::CreateIndex {
            idx_name,
            tbl_name,
            columns,
            if_not_exists,
            ..
        } => {
            let (db, temp) = schema_db(&idx_name);
            let known = conn.is_some_and(|c| {
                dialect::find_all(c, Some(&db), |id, _| {
                    c.with_schema(id, |s| {
                        s.get_index_by_name(tc::NamespaceId::ROOT, idx_name.name.as_str())
                            .map(|_| ())
                    })
                })
                .is_some()
            });
            if if_not_exists && known {
                return Vec::new();
            }
            let mut calls = vec![
                call(INSERT, schema_table(temp), None, Some(db.clone())),
                call(
                    if temp {
                        CREATE_TEMP_INDEX
                    } else {
                        CREATE_INDEX
                    },
                    s(idx_name.name.as_str()),
                    s(tbl_name.as_str()),
                    Some(db.clone()),
                ),
            ];
            calls.extend(columns.iter().filter_map(|c| match &*c.expr {
                tc::ast::Expr::Id(n) | tc::ast::Expr::Name(n) => Some(call(
                    READ,
                    s(tbl_name.as_str()),
                    s(n.as_str()),
                    Some(db.clone()),
                )),
                _ => None,
            }));
            calls.push(call(INSERT, schema_table(temp), None, Some(db.clone())));
            calls.push(call(REINDEX, s(idx_name.name.as_str()), None, Some(db)));
            calls
        }
        Stmt::DropTable { tbl_name: q, .. } => drop_calls(&q, false),
        Stmt::DropView { view_name: q, .. } => drop_calls(&q, true),
        Stmt::Pragma { name, body } => {
            let value = body.map(|b| match b {
                PragmaBody::Equals(v) | PragmaBody::Call(v) => {
                    name_argument(&v).unwrap_or_else(|| v.to_string())
                }
            });
            let db = name.namespace.as_ref().map(|n| n.as_str().to_string());
            vec![call(PRAGMA, s(name.name.as_str()), value, db)]
        }
        Stmt::Begin { .. } => vec![call(TRANSACTION, s("BEGIN"), None, None)],
        Stmt::Commit { .. } => vec![call(TRANSACTION, s("COMMIT"), None, None)],
        Stmt::Rollback {
            savepoint_name: Some(n),
            ..
        } => {
            vec![call(SAVEPOINT, s("ROLLBACK"), s(n.as_str()), None)]
        }
        Stmt::Rollback { .. } => vec![call(TRANSACTION, s("ROLLBACK"), None, None)],
        Stmt::Savepoint { name } => vec![call(SAVEPOINT, s("BEGIN"), s(name.as_str()), None)],
        Stmt::Release { name } => vec![call(SAVEPOINT, s("RELEASE"), s(name.as_str()), None)],
        Stmt::CreateTrigger {
            temporary,
            trigger_name,
            tbl_name,
            ..
        } => {
            let (db, temp) = schema_db(&trigger_name);
            let temp = temp || temporary;
            let db = if temporary { "temp".to_string() } else { db };
            let code = if temp { 5 } else { 7 };
            vec![
                call(
                    code,
                    s(trigger_name.name.as_str()),
                    s(tbl_name.name.as_str()),
                    Some(db.clone()),
                ),
                call(INSERT, schema_table(temp), None, Some(db.clone())),
                call(INSERT, schema_table(temp), None, Some(db)),
            ]
        }
        Stmt::DropTrigger {
            trigger_name: q, ..
        } => {
            let (db, temp) = schema_db(&q);
            let table = conn.and_then(|c| {
                c.current_schema()
                    .get_trigger(tc::NamespaceId::ROOT, q.name.as_str())
                    .map(|t| t.table_name.clone())
            });
            let code = if temp { 14 } else { 16 };
            let mut calls = vec![
                call(code, s(q.name.as_str()), table, Some(db.clone())),
                call(DELETE, schema_table(temp), None, Some(db.clone())),
            ];
            let schema = schema_table(temp);
            calls.extend(gone_calls(schema.as_ref(), &db, ["name", "type"]));
            calls
        }
        Stmt::DropIndex { idx_name: q, .. } => {
            let (db, temp) = schema_db(&q);
            let table = conn.and_then(|c| {
                c.current_schema()
                    .get_index_by_name(tc::NamespaceId::ROOT, q.name.as_str())
                    .map(|i| i.table_name.clone())
            });
            let code = if temp { 12 } else { 10 };
            let mut calls = vec![
                call(DELETE, schema_table(temp), None, Some(db.clone())),
                call(code, s(q.name.as_str()), table, Some(db.clone())),
            ];
            let schema = schema_table(temp);
            calls.extend(gone_calls(schema.as_ref(), &db, ["name", "type"]));
            calls.extend(
                [UPDATE, READ].map(|code| call(code, schema.clone(), s("rootpage"), s(&db))),
            );
            calls
        }
        Stmt::AlterTable(a) => {
            let (db, temp) = schema_db(&a.name);
            let column = match &a.body {
                tc::ast::AlterTableBody::DropColumn(name) => s(name.as_str()),
                _ => None,
            };
            vec![
                call(26, s(&db), s(a.name.name.as_str()), column),
                // Its own functions, which find what to change, aren't asked
                // about.
                call(UPDATE, schema_table(temp), s("sql"), Some(db)),
            ]
        }
        Stmt::Reindex { name } => {
            let db = name.as_ref().map(|q| schema_db(q).0);
            let name = name.map(|q| q.name.as_str().to_string());
            vec![call(REINDEX, name, None, db.or_else(|| s("main")))]
        }
        Stmt::Analyze { name } => {
            let db = name.as_ref().map(|q| schema_db(q).0);
            let name = name.map(|q| q.name.as_str().to_string());
            vec![call(28, name, None, db.or_else(|| s("main")))]
        }
        Stmt::CreateVirtualTable(t) => {
            let (db, temp) = schema_db(&t.tbl_name);
            let table = t.tbl_name.name.as_str();
            let known = there(&db, table);
            let mut calls = vec![call(INSERT, schema_table(temp), None, Some(db.clone()))];
            if !known {
                calls.push(call(29, s(table), s(t.module_name.as_str()), Some(db)));
            }
            calls
        }
        Stmt::Detach { name } => vec![call(DETACH, name_argument(&name), None, None)],
        _ => Vec::new(),
    }
}

/// A value passed to a user-defined function, already converted the way PHP
/// does (`sqlite3_value_text()` for both TEXT and BLOB).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ArgValue {
    /// `SQLITE_INTEGER`.
    Int(i64),
    /// `SQLITE_FLOAT`.
    Float(f64),
    /// `SQLITE_NULL`.
    Null,
    /// `SQLITE_TEXT` / `SQLITE_BLOB`.
    Text(Vec<u8>),
}

/// The result a user-defined function hands back to the engine.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FnResult {
    /// `sqlite3_result_int64`.
    Int(i64),
    /// `sqlite3_result_double`.
    Float(f64),
    /// `sqlite3_result_null`.
    Null,
    /// `sqlite3_result_text` (transient copy).
    Text(Vec<u8>),
    /// `sqlite3_result_error(ctx, msg, len)` with an explicit length.
    Error(Vec<u8>, i32),
    /// Leave the result untouched (the call then yields NULL).
    Unset,
}

/// Per-group state of an aggregate (`php_sqlite3_agg_context` /
/// `aggregate_context`).
#[derive(Debug, Default)]
pub(crate) struct AggregateState {
    /// The PHP context value (`UNDEF` until first used).
    pub context: Option<Value>,
    /// The row counter.
    pub rows: i64,
}

/// A scalar user-defined function.
pub(crate) trait ScalarFunction {
    /// Called for each invocation.
    fn call(&self, args: Vec<ArgValue>) -> FnResult;
}

/// An aggregate user-defined function.
pub(crate) trait AggregateFunction {
    /// `xStep`.
    fn step(&self, state: &mut AggregateState, args: Vec<ArgValue>) -> FnResult;
    /// `xFinal`.
    fn finalize(&self, state: &mut AggregateState) -> FnResult;
}

/// A collation callback.
pub(crate) trait CollationFunction {
    /// Compares two strings.
    fn compare(&self, a: &[u8], b: &[u8]) -> i32;
}

/// The authorizer callback.
pub(crate) trait AuthorizerFunction {
    /// Whether every action is to be authorized (a user callback is set);
    /// otherwise only `SQLITE_ATTACH` is asked about.
    fn wants_all(&self) -> bool;

    /// Returns `SQLITE_OK`, `SQLITE_DENY` or `SQLITE_IGNORE`.
    fn authorize(&self, action: i32, args: [Option<&[u8]>; 4]) -> i32;
}

/// The two kinds of user-defined functions.
pub(crate) enum UserFunction {
    /// `xFunc`.
    Scalar(Box<dyn ScalarFunction>),
    /// `xStep` + `xFinal`.
    Aggregate(Box<dyn AggregateFunction>),
}

/// A value the engine requires to be `Send + Sync`, used on one thread only.
struct OneThread<T>(T);

// SAFETY: a `OneThread` is only created by a `Connection`, which lives in an
// `Rc` and so never leaves the thread that opened it. The engine runs the
// functions and collations registered on a connection synchronously, from
// `prepare` and `step` called on that connection's statements, so on that
// same thread; the wrapped value is never reached from another one.
unsafe impl<T> Send for OneThread<T> {}
// SAFETY: as for `Send`: the value is only ever used from one thread.
unsafe impl<T> Sync for OneThread<T> {}

/// The functions registered under one name, by their number of arguments
/// (-1: any). `SQLite` keeps each as a function of its own, the engine has
/// one per name: it gets one for all, which calls the one that fits.
pub(crate) type Overloads = Rc<[(c_int, Rc<UserFunction>)]>;

/// The function of `all` for a call with `count` arguments: the one made for
/// that number, or the one that takes any.
pub(crate) fn overload(all: &Overloads, count: usize) -> Option<Rc<UserFunction>> {
    let named = |argc: c_int| all.iter().find(|(n, _)| *n == argc);
    c_int::try_from(count)
        .ok()
        .and_then(named)
        .or_else(|| named(-1))
        .map(|(_, f)| Rc::clone(f))
}

/// The numbers of arguments the functions of `all` take, for the engine. It
/// wants a list for good; each one is made once in the process.
fn arity_of(all: &Overloads) -> tc::native_ext::FunctionArity {
    static LISTS: Mutex<Vec<&'static [usize]>> = Mutex::new(Vec::new());
    let mut counts = Vec::with_capacity(all.len());
    for (argc, _) in all.iter() {
        let Ok(argc) = usize::try_from(*argc) else {
            return tc::native_ext::FunctionArity::Variadic;
        };
        counts.push(argc);
    }
    if let [count] = counts[..] {
        return tc::native_ext::FunctionArity::Exact(count);
    }
    counts.sort_unstable();
    let mut lists = LISTS.lock().unwrap_or_else(PoisonError::into_inner);
    let list = lists.iter().find(|l| ***l == *counts).copied();
    tc::native_ext::FunctionArity::OneOf(list.unwrap_or_else(|| {
        let list: &'static [usize] = Box::leak(counts.into_boxed_slice());
        lists.push(list);
        list
    }))
}

/// Calls the function of `all` that fits, in place of a built-in one.
pub(crate) fn call_function<'a>(
    all: &Overloads,
    args: impl Iterator<Item = &'a tc::Value>,
) -> tc::Result<tc::Value> {
    let args: Vec<ArgValue> = args.map(arg_value).collect();
    let func = overload(all, args.len());
    let r = catch_unwind(AssertUnwindSafe(|| match func.as_deref() {
        Some(UserFunction::Scalar(f)) => apart(|| f.call(args)),
        Some(UserFunction::Aggregate(_)) | None => FnResult::Unset,
    }))
    .unwrap_or_else(|_| FnResult::Error(b"failed to invoke callback".to_vec(), 0));
    result_value(r).map_err(|e| *e)
}

/// A PHP scalar function as a Turso native function.
struct NativeScalar(OneThread<Overloads>);

impl std::fmt::Debug for NativeScalar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeScalar")
    }
}

impl tc::native_ext::ScalarFunction for NativeScalar {
    type Call = ScalarCall;

    fn create_call(&self) -> tc::Result<ScalarCall> {
        Ok(ScalarCall(OneThread(Rc::clone(&self.0 .0))))
    }
}

/// One evaluation of a [`NativeScalar`].
struct ScalarCall(OneThread<Overloads>);

impl tc::native_ext::ScalarCall for ScalarCall {
    type Output = tc::Value;

    fn step(
        &mut self,
        _context: &tc::dialect::ScalarFuncContext<'_>,
        args: &[tc::Register],
    ) -> IOResultOr<tc::Value> {
        let func = overload(&self.0 .0, args.len());
        let args = args.iter().map(|r| arg_value(r.get_value())).collect();
        let r = catch_unwind(AssertUnwindSafe(|| match func.as_deref() {
            Some(UserFunction::Scalar(f)) => apart(|| f.call(args)),
            Some(UserFunction::Aggregate(_)) | None => FnResult::Unset,
        }))
        .unwrap_or_else(|_| FnResult::Error(b"failed to invoke callback".to_vec(), 0));
        result_value(r).map(IOResult::Done)
    }
}

/// A PHP aggregate as a Turso native aggregate.
struct NativeAggregate(OneThread<Overloads>);

impl std::fmt::Debug for NativeAggregate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeAggregate")
    }
}

impl tc::native_ext::AggregateFunction for NativeAggregate {
    type Accumulator = Accumulator;

    fn create_accumulator(&self) -> tc::Result<Accumulator> {
        Ok(Accumulator {
            all: OneThread(Rc::clone(&self.0 .0)),
            func: OneThread(self.0 .0.first().map(|(_, f)| Rc::clone(f))),
            state: OneThread(AggregateState::default()),
        })
    }
}

/// The state of one group of a [`NativeAggregate`].
struct Accumulator {
    all: OneThread<Overloads>,
    /// The function that fits the rows so far. Without any it is the first
    /// one: the engine does not tell how many arguments the call has.
    func: OneThread<Option<Rc<UserFunction>>>,
    state: OneThread<AggregateState>,
}

impl std::fmt::Debug for Accumulator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Accumulator")
    }
}

impl tc::native_ext::Aggregate for Accumulator {
    fn step(&mut self, args: &[tc::Value]) -> IOResultOr<()> {
        if self.all.0.len() > 1 {
            self.func.0 = overload(&self.all.0, args.len());
        }
        let args = args.iter().map(arg_value).collect();
        let state = &mut self.state.0;
        let r = catch_unwind(AssertUnwindSafe(|| match self.func.0.as_deref() {
            Some(UserFunction::Aggregate(f)) => apart(|| f.step(state, args)),
            Some(UserFunction::Scalar(_)) | None => FnResult::Unset,
        }))
        .unwrap_or(FnResult::Unset);
        result_value(r).map(|_| IOResult::Done(()))
    }

    fn finalize(&mut self) -> IOResultOr<tc::Value> {
        let state = &mut self.state.0;
        let r = catch_unwind(AssertUnwindSafe(|| match self.func.0.as_deref() {
            Some(UserFunction::Aggregate(f)) => apart(|| f.finalize(state)),
            Some(UserFunction::Scalar(_)) | None => FnResult::Unset,
        }))
        .unwrap_or(FnResult::Unset);
        *state = AggregateState::default();
        result_value(r).map(IOResult::Done)
    }
}

/// Converts an engine value into a function argument.
fn arg_value(v: &tc::Value) -> ArgValue {
    match v {
        tc::Value::Null => ArgValue::Null,
        tc::Value::Numeric(Numeric::Integer(i)) => ArgValue::Int(*i),
        tc::Value::Numeric(Numeric::Float(f)) => ArgValue::Float(f64::from(*f)),
        tc::Value::Text(t) => ArgValue::Text(crate::rawtext::decode_str(t.as_str()).into_owned()),
        tc::Value::Blob(b) => ArgValue::Text(b.clone()),
    }
}

/// `bytes` as an engine `TEXT` value, preserving arbitrary non-UTF-8 bytes
/// losslessly via [`crate::rawtext`].
pub(crate) fn text_value(bytes: &[u8]) -> tc::Value {
    if crate::rawtext::is_ascii(bytes) {
        // SAFETY: ASCII is UTF-8.
        let text = unsafe { std::str::from_utf8_unchecked(bytes) };
        return tc::Value::build_text(text.to_string());
    }
    tc::Value::build_text(crate::rawtext::encode_bytes(bytes).into_owned())
}

fn has_hash_join(stmt: &tc::Statement) -> bool {
    let insns = &stmt.get_program().insns;
    insns
        .iter()
        .any(|i| matches!(i, tc::Insn::HashBuild { .. }))
}

/// `stmt`, prepared from `sql`, with the rows of its joins in `SQLite`'s order
/// ([`joins::in_order`]).
fn in_order(
    conn: &Arc<tc::Connection>,
    rules: &dialect::Rules,
    sql: &str,
    stmt: tc::Statement,
) -> tc::Statement {
    if !has_hash_join(&stmt) {
        return stmt;
    }
    let Ok((Some(tc::ast::Cmd::Stmt(mut tree)), _)) = rewrite::parse(sql, Some(rules)) else {
        return stmt;
    };
    if !changes_order(&stmt, &mut tree, rules) {
        return stmt;
    }
    let sql = sql.trim_end();
    let sql = sql.strip_suffix(';').unwrap_or(sql);
    // In the text, for the engine prepares it again after a change of the
    // schema.
    conn.prepare(format!("{sql}{};", joins::MARK))
        .unwrap_or(stmt)
}

/// Why `stmt` can't be run.
fn refuses(stmt: &tc::Statement, rules: &dialect::Rules) -> Option<LimboError> {
    collations::refuses(stmt, rules)
}

/// `stmt`, prepared from `sql`; without the indexes if one of them is all that
/// needs a collation the connection doesn't have.
fn without_index(
    conn: &Arc<tc::Connection>,
    rules: &dialect::Rules,
    sql: &str,
    stmt: tc::Statement,
) -> tc::Statement {
    if !collations::only_by_index(&stmt, rules) {
        return stmt;
    }
    let sql = sql.trim_end();
    let sql = sql.strip_suffix(';').unwrap_or(sql);
    let sql = format!("{sql}{};", collations::MARK);
    match conn.prepare(&sql) {
        Ok(other) if collations::refuses(&other, rules).is_none() => {
            in_order(conn, rules, &sql, other)
        }
        _ => stmt,
    }
}

/// [`joins::in_order`] for the tree of `stmt`, but where its `ORDER BY` costs
/// nothing.
fn changes_order(stmt: &tc::Statement, tree: &mut tc::ast::Stmt, rules: &dialect::Rules) -> bool {
    let sorts = |i: &tc::Insn| {
        matches!(
            i,
            tc::Insn::SorterOpen { .. } | tc::Insn::OpenEphemeral { .. }
        )
    };
    let sorted = stmt.get_program().insns.iter().any(sorts);
    (sorted || !joins::is_ordered(tree)) && joins::in_order(tree, rules)
}

/// Where the quoted text or comment that starts at `sql[at]` ends, and
/// whether it was closed; `None` where neither starts.
fn quoted_end(sql: &[u8], at: usize) -> Option<(usize, bool)> {
    let rest = &sql[at..];
    let find = |from: usize, end: &[u8]| {
        rest[from..]
            .windows(end.len())
            .position(|w| w == end)
            .map_or((sql.len(), false), |i| (at + from + i + end.len(), true))
    };
    match rest {
        [b'-', b'-', ..] => Some(find(2, b"\n")),
        [b'/', b'*', ..] => Some(find(2, b"*/")),
        [b'[', ..] => Some(find(1, b"]")),
        [quote @ (b'\'' | b'"' | b'`'), ..] => {
            let mut i = 1;
            while i < rest.len() {
                if rest[i] != *quote {
                    i += 1;
                } else if rest.get(i + 1) == Some(quote) {
                    i += 2;
                } else {
                    return Some((at + i + 1, true));
                }
            }
            Some((sql.len(), false))
        }
        _ => None,
    }
}

/// SQL that is not UTF-8 as text the engine takes, and how its positions map
/// to those in `sql`: from each `(text, sql)` pair on they advance alike.
/// With `blobs` a string literal of other bytes becomes a BLOB literal, for
/// [`text_value`]'s reason; elsewhere such bytes are replaced.
fn engine_sql(sql: &[u8], blobs: bool) -> (String, Vec<(usize, usize)>) {
    let mut text = String::with_capacity(sql.len() + 16);
    let mut map = vec![(0, 0)];
    let mut at = 0;
    while at < sql.len() {
        let (end, closed) = quoted_end(sql, at).unwrap_or_else(|| {
            let end = (at + 1..sql.len()).find(|&i| quoted_end(sql, i).is_some());
            (end.unwrap_or(sql.len()), false)
        });
        let part = &sql[at..end];
        // In a literal the characters that stand for bytes are escaped, too.
        let escaped = blobs && part[0] == b'\'' && crate::rawtext::has_sentinel_bytes(part);
        if let Some(part) = std::str::from_utf8(part).ok().filter(|_| !escaped) {
            text.push_str(part);
        } else {
            if blobs && closed && part[0] == b'\'' {
                let mut raw = Vec::with_capacity(part.len() - 2);
                let mut bytes = part[1..part.len() - 1].iter();
                while let Some(&b) = bytes.next() {
                    raw.push(b);
                    if b == b'\'' {
                        bytes.next();
                    }
                }
                let encoded = crate::rawtext::encode_bytes(&raw);
                text.push('\'');
                for ch in encoded.chars() {
                    text.push(ch);
                    if ch == '\'' {
                        text.push('\'');
                    }
                }
                text.push('\'');
            } else {
                text.push_str(&String::from_utf8_lossy(part));
            }
            map.push((text.len(), end));
        }
        at = end;
    }
    (text, map)
}

/// The position in the SQL given that `at` in [`engine_sql`]'s text is.
fn sql_position(map: &[(usize, usize)], at: usize) -> usize {
    let i = map.partition_point(|&(text, _)| text <= at);
    map[..i].last().map_or(at, |&(text, sql)| sql + (at - text))
}

/// Converts a function result into an engine value or error.
fn result_value(r: FnResult) -> Result<tc::Value, Box<LimboError>> {
    Ok(match r {
        FnResult::Int(i) => tc::Value::from_i64(i),
        FnResult::Float(f) => tc::Value::Numeric(Numeric::Float(tc::Double::new(f))),
        FnResult::Null | FnResult::Unset => tc::Value::Null,
        FnResult::Text(t) => text_value(&t),
        FnResult::Error(msg, len) => {
            let len = usize::try_from(len).map_or(msg.len(), |n| n.min(msg.len()));
            return Err(Box::new(LimboError::SqlError(text_of(&msg[..len]))));
        }
    })
}

/// The last error of a connection (`db->errCode` and `db->pErr`).
#[derive(Debug, Default)]
struct LastError {
    code: i32,
    message: Option<Vec<u8>>,
}

/// An open database connection.
pub(crate) struct Connection {
    conn: RefCell<Option<Arc<tc::Connection>>>,
    /// Number of calls in progress that may re-enter PHP; closing is refused
    /// while non-zero (closing from inside a callback would pull the
    /// connection from under the running statement).
    busy: Cell<u32>,
    /// Statements and blobs not yet finalized or closed (`sqlite3_close()`
    /// refuses to close while there are any).
    live: Cell<u32>,
    /// The directory in which the authorizer was asked about the file of an
    /// `ATTACH`, if that was so for the statement prepared last.
    asked_in: RefCell<Option<PathBuf>>,
    /// Whether reading a file without a lock is an error, not only a reason to
    /// take it ([`Self::step_locked`]).
    strict: Cell<bool>,
    last: RefCell<LastError>,
    extended: Cell<bool>,
    /// The private database file of a connection opened with an empty name,
    /// deleted on close.
    temp_path: Option<std::path::PathBuf>,
    authorizer: RefCell<Option<Rc<dyn AuthorizerFunction>>>,
    /// The shared in-memory database name (`cache=shared`), if any:
    /// lock conflicts there are `SQLITE_LOCKED` and never wait.
    shared: Option<String>,
    /// The flags it was opened with, which count for an `ATTACH` too.
    flags: i32,
    /// What the main database is to `PRAGMA journal_mode`.
    kind: DbKind,
    /// The journal mode (`PAGER_JOURNALMODE_*`) of the main database and of
    /// `temp`, as `PRAGMA journal_mode` reports and sets it.
    journal: Cell<u8>,
    temp_journal: Cell<u8>,
    /// `SQLITE_DBCONFIG_DEFENSIVE` (ext/sqlite3's `sqlite3.defensive`).
    defensive: Cell<bool>,
    /// Whether the `temp` database is open (`db->aDb[1].pBt`): a
    /// `journal_mode` pragma naming no schema sets only open databases.
    temp_open: Cell<bool>,
    /// The functions, collations and settings the SQL depends on.
    rules: dialect::Handle,
    /// The programs of the statements prepared last.
    programs: RefCell<Programs>,
    /// Whether nothing happened that others don't compile with ([`Self::is_plain`]).
    plain: Cell<bool>,
    /// Whether the program of the statement prepared last is that of its text
    /// alone ([`Programs`]).
    can_keep: Cell<bool>,
    /// Whether the statement prepared last runs as it was written: the
    /// authorizer has nothing against it.
    as_written: Cell<bool>,
    /// Values of pragmas the engine has no use for.
    kept: RefCell<HashMap<&'static str, i64>>,
    /// The database files: that of `main` is the first, unless it is in
    /// memory, and then those attached.
    files: RefCell<Vec<Opened>>,
    /// Whether a statement came to a file the engine cannot go on with
    /// ([`Refusal::Other`]).
    other: Cell<bool>,
    /// How often the engine's databases were opened again
    /// ([`Self::open_again`]): a statement made before that is prepared again.
    engines: Cell<u32>,
    /// Those the transaction that is open writes.
    writes: Together,
    /// The savepoints the engine was not told of yet.
    savepoints: RefCell<Savepoints>,
    /// The level a `synchronous` pragma set: the engine has no `EXTRA`.
    synchronous: Cell<Option<u8>>,
    /// Configured `PRAGMA auto_vacuum` mode (`0` = none, `1` = full, `2` = incremental).
    auto_vacuum_mode: Cell<Option<u8>>,
    /// Whether `PRAGMA writable_schema` is on.
    writable_schema: Cell<bool>,
    /// `sqlite3_changes()`, when the engine does not have it: after
    /// [`Connection::delete_schema`], and after a write that found the file
    /// locked.
    changed: Cell<Option<i64>>,
    /// Configured `sqlite3_busy_timeout` duration in milliseconds.
    busy_ms: Cell<u64>,
    /// How many of its queries are open.
    open: Cell<u32>,
    /// How many statements give rows that the engine has ended with.
    showing: Rc<Cell<u32>>,
    /// Whether a transaction was open when the last statement began.
    within: Cell<bool>,
    /// Whether a malformed page was met in the open transaction, which can't
    /// write any more nor be committed then (`SQLITE_CorruptRdOnly`).
    met_corrupt: Cell<bool>,
    /// Attached schema aliases opened with `mode=ro` (lowercase).
    readonly_attached: RefCell<HashSet<String>>,
    /// Whether this connection was opened read-only (including read-only directory fallback).
    is_readonly: Cell<bool>,
}

/// What a statement does to the schema beside what the engine does.
enum SchemaChange {
    /// `DELETE FROM sqlite_schema`: the query for the objects.
    Delete(String),
    /// `UPDATE` or `INSERT` on `sqlite_schema`.
    Write(String),
    /// Objects whose text `SQLite` keeps as it was written.
    Texts(Box<texts::Change>),
}

/// The result code and the message of an error.
type Failure = (i32, Option<Vec<u8>>);

/// A [`Failure`] with the text there is for its code, if it has none.
fn with_text((code, message): Failure) -> (i32, Vec<u8>) {
    (code, message.unwrap_or_else(|| errstr(code)))
}

/// What [`Connection::begin_change`] leaves for [`Connection::end_change`].
struct Begun {
    /// The texts of the schema before the statement, if it edits them.
    before: Vec<texts::Object>,
    /// The triggers of views that couldn't run before it, if it edits texts.
    broken: Vec<(String, String)>,
    /// Whether the transaction is one for this statement alone.
    alone: bool,
    /// What [`collations::held`] said before the statement, if it has a
    /// savepoint in the transaction of the caller.
    within: Option<(usize, usize)>,
}

/// The version of the schema of `main`, and those of the other databases by
/// their number.
type Schemas = (u32, Vec<(usize, u32)>);

/// What the engine gets for a `journal_mode` pragma: its one row.
const JOURNAL_ROW: &str = "SELECT NULL AS journal_mode";

/// What the authorizer leaves of a statement.
enum Asked {
    Run,
    /// It can't be parsed, so nothing was asked about.
    Unread,
    /// `SQLITE_IGNORE` for the whole; the length of the statement.
    Nothing(usize),
    /// `SQLITE_IGNORE` for parts.
    Changed(Box<tc::ast::Stmt>, usize),
}

/// A database file of a connection, and what the connection has of the lock on
/// it.
struct Opened {
    /// The number of the database in the engine connection.
    db: usize,
    /// The name of the database.
    name: String,
    /// The file ([`OpenFile::id`]), unless it is the connection's alone.
    id: Option<FileId>,
    state: Arc<FileState>,
    hold: Cell<Hold>,
    /// The state of the file the engine connection knows
    /// ([`FileState::generation`]), unless it was not shown the file yet.
    seen: Cell<Option<u64>>,
    /// Whether no statement has read the file yet: the first one that does
    /// reads the schema, and cannot be prepared while the file is locked.
    fresh: Cell<bool>,
    /// Whether it was opened to read only.
    readonly: bool,
    /// How many of [`FileState::changes`] are this connection's own.
    own: Arc<AtomicU64>,
    /// Whether it counts among [`FileState::in_wal`].
    in_wal: Cell<bool>,
    /// Whether it counts among those that read without a transaction of the
    /// engine ([`FileState::count_loose`]).
    loose: Cell<bool>,
    /// Whether a statement has used the file since it was locked. The engine
    /// also begins to read `main` for statements on other databases, and this
    /// crate looks at all files before a statement: neither keeps the lock.
    used: Cell<bool>,
    /// The journal mode of an attached database (see [`Connection::journal`]).
    journal: Cell<u8>,
    /// For an attached database, an engine connection of which it is the main
    /// one: that way the engine finds it when the file is attached, and
    /// checkpoints it and reads its schema again.
    helper: Option<Arc<tc::Connection>>,
}

impl Opened {
    /// Whether the transaction that is open in `conn` reads the file, and
    /// writes to it.
    fn in_use(&self, conn: &Arc<tc::Connection>) -> (bool, bool) {
        use tc::connection::TransactionState as Tx;
        if self.db == tc::MAIN_DB_ID {
            return match conn.get_tx_state() {
                // After a mere BEGIN too.
                Tx::None | Tx::Pending { .. } => (false, false),
                Tx::Read => (true, false),
                _ => (true, true),
            };
        }
        conn.get_pager_from_database_index(&self.db)
            .map_or((false, false), |p| {
                (p.holds_read_lock(), p.holds_write_lock())
            })
    }

    /// The same file once more, in an engine connection of its own.
    fn again(&self) -> Option<(Arc<tc::Connection>, Opened)> {
        let id = self.id?;
        let path = self.state.path().to_str()?.to_string();
        if file_id(&path) != Some(id) {
            return None;
        }
        let target = Target {
            path,
            memory: false,
            shared: None,
            readonly: self.readonly,
            create: false,
        };
        let (conn, state, _) = open_database(&target, Some(id), false, Some(&self.state)).ok()?;
        let state = state?;
        self.state.told(&state);
        // The next `PRAGMA data_version` says that it is another file, even if
        // this connection made it.
        let own = self.own.load(Ordering::Relaxed).saturating_sub(1);
        let opened = Opened {
            db: self.db,
            name: self.name.clone(),
            id: self.id,
            own: Arc::new(AtomicU64::new(own)),
            in_wal: Cell::new(false),
            state,
            hold: Cell::new(Hold::default()),
            seen: Cell::new(None),
            fresh: Cell::new(false),
            loose: Cell::new(false),
            used: Cell::new(false),
            readonly: self.readonly,
            journal: self.journal.clone(),
            helper: None,
        };
        Some((conn, opened))
    }

    /// Whether the connection has the lock to write.
    fn writes(&self) -> bool {
        self.state.holds(self.hold.get()).1
    }

    /// Gives up what no transaction of `conn` needs any more of the lock, nor
    /// a statement that still `runs`: the engine's transaction ends with a
    /// statement that writes, although another one has not come to its end
    /// (`btreeEndTransaction()` looks at `nVdbeRead`). Before, the engine's log
    /// is emptied when it is long: the file has what is in it. Else it stays,
    /// and with it the pages the engine has in memory: when somebody else
    /// changes the file, it is emptied before the file is read again
    /// ([`Connection::read_again`]).
    fn settle(&self, conn: &Arc<tc::Connection>, runs: bool) {
        let mut hold = self.hold.get();
        if self.id.is_some() && !self.state.holds(hold).0 {
            self.used.set(false);
            return;
        }
        let (reads, writes) = self.in_use(conn);
        if writes {
            return;
        }
        let runs = runs && self.used.get();
        self.note_loose(runs && !reads);
        let reads = reads || runs;
        // The last one that reads does that: the engine would wait for others.
        if !reads && self.state.log_is_long() && self.state.readers() <= 1 {
            checkpoint_truncate(self.helper.as_ref().unwrap_or(conn));
        }
        let _ = self.state.release(&mut hold, reads);
        self.hold.set(hold);
        self.used.set(reads && self.used.get());
    }

    /// Notes whether the connection uses the database in WAL mode.
    fn note_wal(&self, wal: bool) {
        if self.in_wal.replace(wal) != wal {
            self.state.count_in_wal(wal);
        }
    }

    /// Notes whether the connection reads without a transaction of the engine.
    fn note_loose(&self, loose: bool) {
        if self.loose.replace(loose) != loose {
            self.state.count_loose(loose);
        }
    }

    /// Gives up the lock and the helper; `alive` says whether the engine's
    /// thread-locals are still there.
    fn let_go(&mut self, alive: bool) {
        if let Some(helper) = self.helper.take() {
            if alive {
                close_engine(&helper);
            } else {
                std::mem::forget(helper);
            }
        }
        self.note_wal(false);
        self.note_loose(false);
        let mut hold = self.hold.take();
        let _ = self.state.release(&mut hold, false);
    }

    /// Notes among the `open` files that the connection has it no more.
    fn leave(&self, open: &mut Vec<OpenFile>) {
        if self.id.is_some() && !self.state.is_shared() {
            self.state.leave();
            return;
        }
        let Some(i) = open.iter().position(|o| Some(o.id) == self.id) else {
            return;
        };
        open[i].conns = open[i].conns.saturating_sub(1);
        if open[i].conns == 0 {
            let state = Arc::clone(&open[i].state);
            if open[i].db.strong_count() == 0 {
                open.swap_remove(i);
            }
            state.leave();
        }
    }
}

impl compat::Settings for Connection {
    fn auto_vacuum(&self) -> u8 {
        let of_file = || self.main_file().map_or(0, |f| f.state.auto_vacuum());
        self.auto_vacuum_mode.get().unwrap_or_else(of_file)
    }

    fn set_auto_vacuum(&self, mode: u8) {
        if !self.has_pages() || (compat::Settings::auto_vacuum(self) > 0 && mode > 0) {
            self.auto_vacuum_mode.set(Some(mode));
        }
    }

    fn synchronous(&self, schema: Option<&str>) -> Option<u8> {
        let Some(name) = schema else {
            return self.synchronous.get();
        };
        let files = self.files.borrow();
        let mut files = files.iter();
        let file = files.find(|f| f.name.eq_ignore_ascii_case(name))?;
        Some(file.state.sync_level())
    }

    fn set_synchronous(&self, schema: Option<&str>, level: u8) {
        if schema.is_none() {
            self.synchronous.set(Some(level));
        }
        let asked = |f: &&Opened| match schema {
            Some(name) => f.name.eq_ignore_ascii_case(name),
            None => f.db == tc::MAIN_DB_ID,
        };
        for file in self.files.borrow().iter().filter(asked) {
            file.state.set_sync(level);
        }
    }

    fn in_transaction(&self) -> bool {
        self.engine().is_some_and(|c| !c.get_auto_commit())
    }

    fn set_writable_schema(&self, on: bool) {
        self.writable_schema.set(on);
    }

    fn writable_schema(&self) -> bool {
        self.writable_schema.get() && !self.defensive.get()
    }

    fn idle_in_memory(&self) -> bool {
        self.kind == DbKind::Memory && self.engine().is_some_and(|c| c.get_auto_commit())
    }

    fn has_pages(&self) -> bool {
        self.pragma_value("main", "page_count").is_ok_and(|n| n > 0)
    }

    fn encoding(&self) -> crate::rawtext::DbEncoding {
        self.rules.encoding()
    }

    fn set_encoding(&self, enc: crate::rawtext::DbEncoding) {
        self.rules.set_encoding(enc);
    }

    fn is_attached(&self, name: &str) -> bool {
        self.attached_file(name).is_some()
    }

    fn kept(&self, pragma: &str) -> Option<i64> {
        self.kept.borrow().get(pragma).copied()
    }

    fn keep(&self, pragma: &'static str, value: i64) {
        self.kept.borrow_mut().insert(pragma, value);
        if pragma == "recursive_triggers" {
            self.rules.recursive_triggers.set(value != 0);
        }
    }

    fn wal(&self) -> bool {
        self.main_file().is_some_and(|f| f.state.wal())
    }

    fn in_memory(&self) -> bool {
        self.kind == DbKind::Memory
    }

    fn checks_ignored(&self) -> bool {
        self.engine().is_some_and(|c| {
            c.check_constraints_ignored() || !crate::rtree::all(&c, None).is_empty()
        })
    }

    fn set_case_sensitive_like(&self, on: bool) {
        // `sqlite3RegisterLikeFunctions()` puts its own in the place of others,
        // which isn't done while a statement runs.
        if self.engine().is_some_and(|c| self.is_stepping(&c)) {
            return;
        }
        if self.rules.has_function("like") {
            for count in [2, 3] {
                self.create_function(b"like", count, 0, None);
            }
        }
        self.rules.set_case_sensitive_like(on);
    }

    fn set_secure_delete(&self, mode: i64) {
        if let Some(file) = self.main_file() {
            file.state
                .set_secure_delete(u8::try_from(mode).unwrap_or(1));
        }
    }

    fn defensive(&self) -> bool {
        self.defensive.get()
    }

    fn read_schema(&self) -> bool {
        let _settled = self.settled();
        self.acquire(Need::Read).is_ok()
            && self.engine().is_some_and(|c| {
                c.get_auto_commit() && c.force_reparse_schema_without_publish().is_ok()
            })
    }

    fn has_table(&self, schema: Option<&str>, name: &str) -> bool {
        let Some(conn) = self.engine() else {
            return true;
        };
        if name.to_ascii_lowercase().starts_with("sqlite_") {
            return true;
        }
        let _settled = self.settled();
        let asked = |f: &&Opened| schema.is_none_or(|s| f.name.eq_ignore_ascii_case(s));
        let files = self.files.borrow();
        if files
            .iter()
            .filter(asked)
            .any(|f| self.take(f, Need::Read).is_err())
        {
            return true;
        }
        let schema = schema.map_or(String::new(), |s| compat::quoted(s) + ".");
        let sql = format!(
            "SELECT 1 FROM {schema}sqlite_schema \
             WHERE type IN ('table', 'view') AND name = '{}' COLLATE NOCASE",
            name.replace('\'', "''")
        );
        conn.prepare(&sql)
            .map_or(true, |mut s| !matches!(step_blocking(&mut s), Ok(false)))
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("open", &self.conn.borrow().is_some())
            .finish_non_exhaustive()
    }
}

/// The error of a failed [`Connection::open`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpenError {
    /// The result code of `sqlite3_open_v2()`.
    pub code: i32,
    /// `sqlite3_errmsg()` of the half-open handle.
    pub message: Vec<u8>,
}

impl OpenError {
    fn new(code: i32) -> Self {
        OpenError {
            code,
            message: errstr(code),
        }
    }

    /// What the engine says, so that no other trouble looks like a file that
    /// cannot be opened.
    fn of(err: LimboError) -> Self {
        let (code, message) = match err {
            LimboError::NotADB => (SQLITE_NOTADB, None),
            // Something of the schema that cannot be read at all.
            LimboError::ParseError(message) if collations::any() => {
                (SQLITE_CANTOPEN, Some(message.into_bytes()))
            }
            err => error_state(err),
        };
        OpenError {
            code,
            message: message.unwrap_or_else(|| errstr(code)),
        }
    }
}

struct BusyGuard<'a>(&'a Cell<u32>);

impl<'a> BusyGuard<'a> {
    fn new(c: &'a Cell<u32>) -> Self {
        c.set(c.get() + 1);
        BusyGuard(c)
    }
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

/// Where and how a database name opens.
struct Target {
    /// The engine path (`:memory:` for a private in-memory database).
    path: String,
    memory: bool,
    /// The shared in-memory database of this name (`cache=shared`).
    shared: Option<String>,
    readonly: bool,
    /// Whether the file is made when there is none.
    create: bool,
}

/// Decodes `%XX` escapes of a URI component.
fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                #[allow(clippy::cast_possible_truncation)]
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// `sqlite3JournalModename()`: the journal modes by `PAGER_JOURNALMODE_*`.
const JOURNAL_MODES: [&str; 6] = ["delete", "persist", "off", "truncate", "memory", "wal"];
/// `PAGER_JOURNALMODE_DELETE`.
const JOURNAL_DELETE: u8 = 0;
/// `PAGER_JOURNALMODE_PERSIST`.
const JOURNAL_PERSIST: u8 = 1;
/// `PAGER_JOURNALMODE_OFF`.
const JOURNAL_OFF: u8 = 2;
/// `PAGER_JOURNALMODE_TRUNCATE`.
const JOURNAL_TRUNCATE: u8 = 3;
/// `PAGER_JOURNALMODE_MEMORY`.
const JOURNAL_MEMORY: u8 = 4;
/// `PAGER_JOURNALMODE_WAL`.
const JOURNAL_WAL: u8 = 5;

/// What a database is to its journal: in memory, a connection's private
/// temporary file (an empty file name), or a named file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DbKind {
    Memory,
    Private,
    File,
}

/// The device and the inode of a file.
type FileId = (u64, u64);

/// A file that databases in memory have attached in this process.
struct OpenFile {
    id: FileId,
    /// Its connections in this process.
    conns: usize,
    state: Arc<FileState>,
    /// The engine's database. A statement may keep it when all connections are
    /// closed, and it goes on with `state`.
    db: std::sync::Weak<tc::Database>,
}

/// The files that databases in memory have attached in this process: the
/// engine has one database for them all, whatever their thread. All others
/// have one of their own ([`FileState::number`]), but where the system only
/// locks files for a process.
static OPEN_FILES: Mutex<Vec<OpenFile>> = Mutex::new(Vec::new());

fn open_files() -> std::sync::MutexGuard<'static, Vec<OpenFile>> {
    OPEN_FILES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the file at `path` is known by, whatever its name: the engine tells
/// files apart that way too.
fn file_id(path: &str) -> Option<FileId> {
    let file = std::fs::metadata(path).ok()?;
    Some((file.dev(), file.ino()))
}

/// `path` with `suffix` appended (`-wal`, `-shm`).
pub(crate) fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// `PRAGMA wal_checkpoint(TRUNCATE)`: the log's frames into the database
/// file, and the log emptied.
fn checkpoint_truncate(conn: &Arc<tc::Connection>) {
    if let Ok(mut stmt) = conn.prepare("PRAGMA wal_checkpoint(TRUNCATE)") {
        while let Ok(true) = step_blocking(&mut stmt) {}
    }
}

/// Closes an engine connection to a file. The last one would bring its log into
/// the file, and read the file for that without a lock; the file has what is in
/// the log.
/// A connection for a moment.
struct Helper(Arc<tc::Connection>);

impl Drop for Helper {
    fn drop(&mut self) {
        close_engine(&self.0);
    }
}

fn close_engine(conn: &Arc<tc::Connection>) {
    conn.wal_auto_actions_disable();
    let _ = panics::caught(|| conn.close());
}

/// Makes the file of a new database as `SQLite` does, mode 0644 less the
/// umask (`SQLITE_DEFAULT_FILE_PERMISSIONS`), before the engine opens it.
fn make_file(path: &str) {
    let _ = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(path);
}

/// Gives the file made beside the database at `path` the database file's mode,
/// as `SQLite` makes its journals (`robust_open()` with the main file's
/// permissions).
pub(crate) fn match_mode(path: &Path, suffix: &str) {
    let name = sibling(path, suffix);
    let (Ok(db), Ok(other)) = (std::fs::metadata(path), std::fs::metadata(&name)) else {
        return;
    };
    let mode = db.permissions().mode() & 0o777;
    if other.permissions().mode() & 0o777 != mode {
        let _ = std::fs::set_permissions(name, std::fs::Permissions::from_mode(mode));
    }
}

/// Gives up the locks of the file databases still open at the end of a request
/// (a persistent PDO connection) that no transaction needs.
pub fn checkpoint_open_files() {
    let _ = LIVE_FILES.try_with(|l| {
        let conns: Vec<Rc<Connection>> = l
            .borrow()
            .iter()
            .filter_map(std::rc::Weak::upgrade)
            .collect();
        for c in conns {
            c.settle();
        }
    });
}

/// A `PRAGMA [schema.]journal_mode [= mode | (mode)]` statement, or one of
/// `wal_checkpoint`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct JournalPragma {
    schema: Option<String>,
    mode: Option<String>,
}

/// An identifier without its quotes.
fn unquote(s: &str) -> String {
    let b = s.as_bytes();
    match (b.first(), b.last()) {
        (Some(b'"'), Some(b'"')) | (Some(b'`'), Some(b'`')) if b.len() >= 2 => {
            s[1..s.len() - 1].replace(&s[..1].repeat(2), &s[..1])
        }
        (Some(b'['), Some(b']')) if b.len() >= 2 => s[1..s.len() - 1].to_string(),
        _ => dequote(s),
    }
}

/// The `journal_mode` pragma `sql` starts with, if it is one.
fn journal_pragma(sql: &[u8]) -> Option<JournalPragma> {
    pragma_with_mode(sql, "journal_mode")
}

/// The pragma `wanted` if `sql` starts with it.
fn pragma_with_mode(sql: &[u8], wanted: &str) -> Option<JournalPragma> {
    use turso_core::ast::{Cmd, PragmaBody, Stmt};
    if !starts_with_keyword(sql, b"pragma") {
        return None;
    }
    let Some(Ok(Cmd::Stmt(Stmt::Pragma { name, body }))) =
        turso_parser::parser::Parser::new(sql).next()
    else {
        return None;
    };
    if !unquote(name.name.as_str()).eq_ignore_ascii_case(wanted) {
        return None;
    }
    let schema = name.namespace.as_ref().map(|n| unquote(n.as_str()));
    let mode = body.map(|b| match b {
        PragmaBody::Equals(v) | PragmaBody::Call(v) => {
            unquote(&name_argument(&v).unwrap_or_else(|| v.to_string()))
        }
    });
    Some(JournalPragma { schema, mode })
}

/// Whether `sql` opens the `temp` database, as SQLite does for a pragma
/// naming it (`sqlite3Pragma()`'s `sqlite3OpenTempDatabase()`) and for a
/// temporary table, view or trigger.
fn opens_temp(sql: &[u8]) -> bool {
    use turso_core::ast::{Cmd, Stmt};
    if !starts_with_keyword(sql, b"pragma") && !starts_with_keyword(sql, b"create") {
        return false;
    }
    let Some(Ok(Cmd::Stmt(stmt))) = turso_parser::parser::Parser::new(sql).next() else {
        return false;
    };
    let temp = |q: &turso_core::ast::QualifiedName| schema_db(q).1;
    match stmt {
        Stmt::Pragma { name, .. } => temp(&name),
        Stmt::CreateTable {
            temporary,
            tbl_name: name,
            ..
        }
        | Stmt::CreateView {
            temporary,
            view_name: name,
            ..
        }
        | Stmt::CreateTrigger {
            temporary,
            trigger_name: name,
            ..
        } => temporary || temp(&name),
        _ => false,
    }
}

/// The `PAGER_JOURNALMODE_*` a pragma's argument names (`sqlite3StrNICmp()`
/// over the argument's length: `w` is `wal`, an empty one `delete`), or the
/// query for none or an unknown one.
fn journal_mode_named(mode: Option<&str>) -> Option<u8> {
    let m = mode?;
    let n = m.len();
    JOURNAL_MODES
        .iter()
        .position(|name| name.len() >= n && name.as_bytes()[..n].eq_ignore_ascii_case(m.as_bytes()))
        .and_then(|i| u8::try_from(i).ok())
}

/// Resolves the file name and flags of `sqlite3_open_v2()` (`sqlite3ParseUri`
/// for `file:` names when `SQLITE_OPEN_URI` is set).
fn resolve_target(filename: &str, flags: i32) -> Result<Target, OpenError> {
    let refused = |code: i32, message: String| {
        Err(OpenError {
            code,
            message: message.into_bytes(),
        })
    };
    let mut readonly = flags & SQLITE_OPEN_READONLY != 0;
    let mut create = flags & SQLITE_OPEN_CREATE != 0;
    let mut memory = flags & SQLITE_OPEN_MEMORY != 0;
    let mut shared = false;
    let mut path = filename.to_string();
    if flags & SQLITE_OPEN_URI != 0 && filename.starts_with("file:") {
        let rest = &filename[5..];
        let (body, query) = rest.split_once('?').unwrap_or((rest, ""));
        let body = body.split_once('#').map_or(body, |(b, _)| b);
        let body = match body.strip_prefix("//") {
            Some(after) => {
                let (authority, p) = after.find('/').map_or((after, ""), |i| after.split_at(i));
                if !authority.is_empty() && authority != "localhost" {
                    return refused(SQLITE_ERROR, format!("invalid uri authority: {authority}"));
                }
                p
            }
            None => body,
        };
        path = String::from_utf8_lossy(&percent_decode(body)).into_owned();
        let query = query.split_once('#').map_or(query, |(q, _)| q);
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            match (key, value) {
                ("mode", "memory") => memory = true,
                ("mode", "ro") => (readonly, create) = (true, false),
                // Not more than the flags allow.
                ("mode", "rw") if !readonly => create = false,
                ("mode", "rwc") if !readonly && create => {}
                ("mode", "rw" | "rwc") => {
                    return refused(SQLITE_PERM, format!("access mode not allowed: {value}"));
                }
                ("mode", _) => {
                    return refused(SQLITE_ERROR, format!("no such access mode: {value}"));
                }
                ("cache", "shared") => shared = true,
                ("cache", "private") => shared = false,
                ("cache", _) => {
                    return refused(SQLITE_ERROR, format!("no such cache mode: {value}"));
                }
                _ => {}
            }
        }
    }
    if path == ":memory:" {
        memory = true;
    }
    if memory {
        let shared = shared.then(|| path.clone());
        return Ok(Target {
            path: ":memory:".to_string(),
            memory: true,
            shared,
            readonly: false,
            create: false,
        });
    }
    if !path.is_empty() {
        // After a `chdir()` the directory of the process may be another one.
        let whole = php_support::vcwd::resolve(Path::new(&path));
        let Some(whole) = whole.to_str() else {
            return Err(OpenError::new(SQLITE_CANTOPEN));
        };
        path = whole.to_string();
    }
    Ok(Target {
        path,
        memory: false,
        shared: None,
        readonly,
        create,
    })
}

/// A fresh name for the private database of an empty file name.
pub(crate) fn temp_database_path() -> std::path::PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("phprust-sqlite-{}-{n}.db", std::process::id()))
}

/// The engine features a `SQLite` database has.
fn database_opts() -> tc::DatabaseOpts {
    tc::DatabaseOpts::new()
        .with_vacuum(true)
        .with_without_rowid(true)
        .with_attach(true)
        // The engine writes a wrong pointer map (`disk::PointerMap`).
        .with_autovacuum(false)
}

/// Makes the file of `target`, if it may, and finds out whether it can be
/// written (the target is made read-only when it cannot).
fn prepare_file(target: &mut Target) -> Result<(), OpenError> {
    let path = Path::new(&target.path);
    if !path.exists() && (target.readonly || !target.create) {
        return Err(OpenError::new(SQLITE_CANTOPEN));
    }
    if path.is_dir() {
        return Err(OpenError::new(SQLITE_CANTOPEN));
    }
    if std::fs::metadata(path).is_ok_and(|m| m.permissions().readonly()) {
        target.readonly = true;
    }
    if !target.readonly {
        make_file(&target.path);
    }
    Ok(())
}

/// The engine database `sqlite3_open_v2()` opens for `target`. It is shared by
/// the connections of this process, so one that only reads does not make it
/// read-only.
fn open_engine(
    target: &Target,
    state: Option<&Arc<FileState>>,
) -> Result<Arc<tc::Database>, OpenError> {
    // A text may have any bytes ([`crate::rawtext`]).
    tc::raw_text::enable();
    let dialect: Arc<dyn tc::dialect::Dialect> = Arc::new(dialect::PhpDialect::new());
    if let Some(shared) = &target.shared {
        tc::Database::open_shared_memory(shared, dialect).map_err(OpenError::of)
    } else {
        let mut options = compat::extend(tc::OpenOptions::new(dialect))
            .flags(tc::OpenFlags::Create)
            .db_opts(database_opts());
        let io: Arc<dyn tc::IO> = match state {
            Some(state) => Arc::new(DiskIo::new(&target.path, state).map_err(OpenError::of)?),
            None => Arc::new(tc::MemoryIO::new()),
        };
        if state.is_some_and(|s| s.number().is_some()) {
            if let Some(schemas) = programs::schemas().filter(|_| !Blind::is()) {
                options = options.schema_store(schemas);
            }
            // Without its file the engine would first look for a database that
            // was opened by the same name, not by this number.
            let file = io.open_file(&target.path, tc::OpenFlags::Create, true);
            let file = tc::storage::database::DatabaseFile::new(file.map_err(OpenError::of)?);
            options = options.storage(Arc::new(file));
        }
        let db = panics::call(|| tc::Database::open(io, &target.path, options));
        programs::drop_stale();
        db.map_err(OpenError::of)
    }
}

/// Opens the database of `target`, whose file is `id`: an engine connection to
/// it, its file, and the state of the file ([`FileState::generation`]) the
/// engine knows, if it was shown the file. One that is `shared` in this process
/// opens under the registry's lock, which the last close holds while it leaves
/// the file as `SQLite` does. A connection that had the file as `before` and
/// can't go on with it gets a new engine, or the one another connection of this
/// process got before it.
#[allow(clippy::type_complexity)]
fn open_database(
    target: &Target,
    id: Option<FileId>,
    shared: bool,
    before: Option<&Arc<FileState>>,
) -> Result<(Arc<tc::Connection>, Option<Arc<FileState>>, Option<u64>), OpenError> {
    // The engine attaches a file to a database in memory by its name.
    let by_name = shared;
    let shared = shared || (id.is_some() && !of_open_files(&target.path));
    let mut files = id.filter(|_| shared).map(|_| open_files());
    if let Some(files) = &mut files {
        files.retain(|o| o.conns > 0 || o.db.strong_count() > 0);
    }
    let known = files
        .as_ref()
        .and_then(|f| f.iter().find(|o| Some(o.id) == id))
        .map(|o| match before {
            Some(before) if Arc::ptr_eq(before, &o.state) => o.state.renewed(),
            _ => Arc::clone(&o.state),
        });
    if by_name && known.as_ref().is_some_and(|s| s.number().is_some()) {
        // It would open the file itself, past all locks.
        return Err(OpenError::new(SQLITE_CANTOPEN));
    }
    let state = match &known {
        _ if target.memory => None,
        Some(state) => Some(Arc::clone(state)),
        None => Some(
            FileState::open(&target.path, id.is_none(), shared)
                .map_err(|_| OpenError::new(SQLITE_CANTOPEN))?,
        ),
    };
    // `sqlite3_open_v2()` does not read the file. The engine does, for the
    // database and for each connection, unless somebody writes to it now: then
    // it is shown an empty one, and reads it again for the first statement.
    let mut hold = Hold::default();
    let gate = state.as_ref().map(|s| s.gate());
    // An engine that others have knows the file as it was before this look at
    // it: if it has changed since, the first statement has it read again.
    let had = known.map(|s| s.generation());
    let read = state
        .as_ref()
        .is_some_and(|s| s.share(&mut hold, !target.readonly).is_ok());
    let seen = state.as_ref().filter(|_| read);
    let seen = seen.map(|s| had.unwrap_or_else(|| s.generation()));
    let made = {
        let _blind = (!read).then(Blind::new);
        open_engine(target, state.as_ref()).and_then(|db| {
            let conn =
                panics::call(|| db.connect(tc::ConnectOpts::new(tc::SessionRole::Superuser)));
            Ok((conn.map_err(OpenError::of)?, db))
        })
    };
    if let Some(s) = &state {
        let _ = s.release(&mut hold, false);
    }
    drop(gate);
    let (conn, db) = made?;
    if let (Some(id), Some(files), Some(state)) = (id, files.as_mut(), &state) {
        let db = Arc::downgrade(&db);
        match files.iter_mut().find(|o| o.id == id) {
            Some(o) => (o.conns, o.db, o.state) = (o.conns + 1, db, Arc::clone(state)),
            None => files.push(OpenFile {
                id,
                conns: 1,
                state: Arc::clone(state),
                db,
            }),
        }
    }
    Ok((conn, state, seen))
}

/// Whether the statement `sql` is, prepared as `stmt`, reads databases.
fn reads_files(stmt: &tc::Statement, sql: &[u8]) -> bool {
    let program = stmt.get_program();
    let begins = |i: &tc::Insn| matches!(i, tc::Insn::Transaction { .. });
    pragma_name(sql).is_some() || program.prepared().insns.iter().any(begins)
}

/// Whether the engine needs the header of the main database for `stmt`, which
/// may read nothing else: it makes a table of its own, sorts, or stands for a
/// statement that does nothing.
fn reads_header(stmt: &tc::Statement) -> bool {
    let program = stmt.get_program();
    let nothing = stmt.get_sql() == compat::NOTHING;
    nothing
        || program.prepared().insns.iter().any(|insn| {
            matches!(
                insn,
                tc::Insn::OpenEphemeral { .. }
                    | tc::Insn::OpenAutoindex { .. }
                    | tc::Insn::SorterOpen { .. }
            )
        })
}

/// What a statement needs of the lock on a database file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Need {
    Nothing,
    /// To read, but not to wait for it.
    Look,
    Read,
    Write,
    /// `BEGIN EXCLUSIVE`
    Alone,
    /// To end the transaction there is.
    Commit,
}

impl Need {
    /// By the statement's program, as its `OP_Transaction` and `OP_AutoCommit`
    /// say in `SQLite`, for the database `name`, which is number `db`.
    fn of(stmt: &tc::Statement, sql: &[u8], db: usize, name: &str) -> Need {
        let sql = skip_space(sql);
        if starts_with_keyword(sql, b"explain") || is_setting(sql) {
            return Need::Nothing;
        }
        let begins = after_keyword(sql, b"begin").map(skip_space);
        if begins.is_some_and(|kind| starts_with_keyword(kind, b"exclusive")) {
            return Need::Alone;
        }
        // Others look at the file without saying so.
        let mut need = match pragma_name(sql) {
            Some((schema, _)) if schema.is_empty() || schema.eq_ignore_ascii_case(name) => {
                Need::Read
            }
            _ => Need::Nothing,
        };
        for insn in &stmt.get_program().prepared().insns {
            match insn {
                // Its modes are none, read, write and concurrent.
                tc::Insn::Transaction {
                    db: used, tx_mode, ..
                } if *used == db => {
                    need = if *tx_mode as u8 > 1 {
                        Need::Write
                    } else {
                        Need::Read
                    };
                }
                tc::Insn::AutoCommit {
                    auto_commit: true,
                    rollback: false,
                    ..
                } => return Need::Commit,
                tc::Insn::Vacuum { db: used } if *used == db => return Need::Write,
                // The tables of pragmas read the schema when they run, and the
                // engine begins to read `main` with a savepoint.
                tc::Insn::Savepoint { .. } if db == tc::MAIN_DB_ID => need = Need::Read,
                tc::Insn::Checkpoint { .. } | tc::Insn::VacuumInto { .. } => need = Need::Read,
                tc::Insn::VOpen { cursor_id } if !is_rtree(stmt, *cursor_id) => need = Need::Read,
                // `rtreecheck()` reads by itself, its first argument may be
                // another database than `main`.
                tc::Insn::Function { func, .. }
                    if crate::rtree::reads(func)
                        && (db == tc::MAIN_DB_ID || func.arg_count > 1) =>
                {
                    need = Need::Read;
                }
                _ => {}
            }
            if need == Need::Write {
                break;
            }
        }
        if need == Need::Write && db == tc::MAIN_DB_ID && writes_only_elsewhere(stmt) {
            return Need::Read;
        }
        need
    }
}

/// Whether a transaction is open in `conn` that has read nothing, in no
/// database.
fn untouched(conn: &Arc<tc::Connection>) -> bool {
    let used = |db: usize| {
        let pager = conn.get_pager_from_database_index(&db);
        pager.is_ok_and(|p| p.holds_read_lock() || p.holds_write_lock())
    };
    let none = tc::connection::TransactionState::None;
    let attached = conn.list_attached_databases();
    !conn.get_auto_commit()
        && conn.get_tx_state() == none
        && !conn.has_active_root_statement()
        && !used(tc::TEMP_DB_ID)
        && !attached
            .iter()
            .filter_map(|name| conn.get_database_id_by_name(name).ok())
            .any(used)
}

/// Has the engine connection `conn` know the collation `name`.
fn give_collation(conn: &Arc<tc::Connection>, name: &str) {
    let known = collations::of(name);
    Arc::make_mut(&mut conn.syms.write().collations).insert(name.to_ascii_lowercase(), known);
}

/// Gives the engine connection `new` what was set for `old`, and what it
/// answers for the last statement.
fn settings_of(old: &Arc<tc::Connection>, new: &Arc<tc::Connection>) -> Result<(), LimboError> {
    new.set_busy_timeout(old.get_busy_timeout());
    new.set_foreign_keys_enabled(old.foreign_keys_enabled());
    new.set_check_constraints_ignored(old.check_constraints_ignored());
    new.set_sync_mode(old.get_sync_mode());
    new.set_cache_size(old.get_cache_size());
    new.set_temp_store(old.get_temp_store());
    new.set_full_column_names(old.get_full_column_names());
    new.set_short_column_names(old.get_short_column_names());
    new.set_count_changes(old.get_count_changes());
    new.set_dqs_dml(old.get_dqs_dml());
    let last = old.last_insert_rowid();
    if last != 0 {
        // Only an INSERT sets it.
        run(new, "ATTACH ':memory:' AS last_rowid")?;
        run(new, "CREATE TABLE last_rowid.t(i INTEGER PRIMARY KEY)")?;
        run(new, &format!("INSERT INTO last_rowid.t VALUES ({last})"))?;
        run(new, "DETACH last_rowid")?;
    }
    new.set_changes(old.changes());
    new.set_query_only(old.is_query_only());
    Ok(())
}

/// Whether the engine has a `VACUUM` in place: not in WebAssembly, where it only
/// has `VACUUM INTO`.
fn engine_vacuums() -> bool {
    #[cfg(test)]
    if crate::locks::as_elsewhere::is() {
        return false;
    }
    !cfg!(target_family = "wasm")
}

/// The database `schema` (in quotes) of `conn` as `VACUUM INTO` writes it, in
/// pages of `size` bytes.
fn copied(conn: &Arc<tc::Connection>, schema: &str, size: i64) -> Result<Vec<u8>, LimboError> {
    let had = conn.get_page_size().get();
    let copy = temp_database_path();
    let _ = std::fs::remove_file(&copy);
    let into = copy.to_string_lossy().replace('\'', "''");
    let made = run(conn, &format!("PRAGMA main.page_size = {size}"))
        .and_then(|()| run(conn, &format!("VACUUM {schema} INTO '{into}'")))
        .and_then(|()| {
            std::fs::read(&copy).map_err(|e| LimboError::InternalError(format!("vacuum: {e}")))
        });
    let _ = run(conn, &format!("PRAGMA main.page_size = {had}"));
    let _ = std::fs::remove_file(&copy);
    let _ = std::fs::remove_file(sibling(&copy, "-wal"));
    made
}

/// Runs `sql` on the engine connection `conn`.
fn run(conn: &Arc<tc::Connection>, sql: &str) -> Result<(), LimboError> {
    let mut stmt = conn.prepare(sql)?;
    while step_blocking(&mut stmt)? {}
    Ok(())
}

/// Whether `stmt` is a `ROLLBACK` of the whole transaction.
fn rolls_back(stmt: &tc::Statement) -> bool {
    let insns = &stmt.get_program().prepared().insns;
    let whole = |i: &tc::Insn| matches!(i, tc::Insn::AutoCommit { rollback: true, .. });
    insns.iter().any(whole)
}

/// Whether a virtual table `stmt` opens is an R*Tree: then the program says which
/// file it reads, as for a table.
fn is_rtree(stmt: &tc::Statement, cursor: usize) -> bool {
    let cursors = &stmt.get_program().prepared().cursor_ref;
    let is = |t: &tc::vtab::VirtualTable| t.columns.iter().any(crate::rtree::is_mark);
    matches!(cursors.get(cursor), Some((_, tc::CursorType::VirtualTable(t))) if is(t))
}

/// The names of the R*Tree tables `stmt` is about.
fn rtrees_of(stmt: &tc::Statement) -> impl Iterator<Item = String> + '_ {
    let cursors = &stmt.get_program().prepared().cursor_ref;
    cursors.iter().filter_map(|(_, kind)| match kind {
        tc::CursorType::VirtualTable(t) => crate::rtree::name_of(t),
        _ => None,
    })
}

/// Whether `stmt` works in other databases only. The engine begins to read
/// `main` with every statement.
fn leaves_main_alone(stmt: &tc::Statement) -> bool {
    use tc::Insn;
    let mut others = false;
    for insn in &stmt.get_program().prepared().insns {
        match insn {
            Insn::Transaction { db, .. } => others |= *db != tc::MAIN_DB_ID,
            Insn::OpenRead { db, .. }
            | Insn::OpenWrite { db, .. }
            | Insn::CreateBtree { db, .. }
            | Insn::ClearBtree { db, .. }
            | Insn::Destroy { db, .. }
            | Insn::ReadCookie { db, .. }
            | Insn::SetCookie { db, .. }
            | Insn::ParseSchema { db, .. }
            | Insn::PageCount { db, .. }
                if *db == tc::MAIN_DB_ID =>
            {
                return false;
            }
            Insn::VOpen { cursor_id } if !is_rtree(stmt, *cursor_id) => return false,
            Insn::Savepoint { .. }
            | Insn::AutoCommit { .. }
            | Insn::Program { .. }
            | Insn::IntegrityCk { .. }
            | Insn::Checkpoint { .. }
            | Insn::VacuumInto { .. } => return false,
            _ => {}
        }
    }
    others
}

/// Whether `stmt` changes the schema of `temp` and nothing in `main`, where the
/// engine begins to write all the same.
fn writes_only_elsewhere(stmt: &tc::Statement) -> bool {
    let mut elsewhere = false;
    for insn in &stmt.get_program().prepared().insns {
        match insn {
            tc::Insn::OpenWrite { db, .. }
            | tc::Insn::CreateBtree { db, .. }
            | tc::Insn::ClearBtree { db, .. }
            | tc::Insn::Destroy { db, .. }
            | tc::Insn::SetCookie { db, .. } => match *db {
                tc::MAIN_DB_ID => return false,
                _ => elsewhere = true,
            },
            tc::Insn::Program { program, .. } if writes_to_main(program) => return false,
            _ => {}
        }
    }
    elsewhere
}

/// Whether the program of a trigger, or of one that it fires, writes to `main`:
/// a trigger of `temp` may, for a table of another database.
fn writes_to_main(program: &impl std::fmt::Debug) -> bool {
    // The type of this one has no name outside the engine. All that writes to a
    // table opens it first, but for a DELETE without a condition.
    let program = format!("{program:?}");
    let main = format!("db: {}", tc::MAIN_DB_ID);
    let of_main = |insn: &str| {
        let fields = insn.split(" }").next().unwrap_or_default();
        fields.split(", ").any(|field| field == main)
    };
    let writes = ["OpenWrite { ", "ClearBtree { "];
    writes
        .iter()
        .any(|insn| program.split(insn).skip(1).any(of_main))
}

/// The schema (empty: none) and the name of the pragma `sql`, as far as they
/// are not quoted.
fn pragma_name(sql: &[u8]) -> Option<(String, String)> {
    let rest = after_keyword(skip_space(sql), b"pragma")?;
    let tokens = compat::tokens(rest);
    let name = |at: usize| tokens.get(at).map(|t| t.name(rest)).unwrap_or_default();
    Some(match tokens.get(1) {
        Some(dot) if dot.is(rest, ".") => (name(0), name(2)),
        _ => (String::new(), name(0)),
    })
}

/// Whether `sql` is `PRAGMA data_version`, which the engine does not know.
fn is_data_version(sql: &[u8]) -> bool {
    pragma_name(sql).is_some_and(|(_, name)| name.eq_ignore_ascii_case("data_version"))
}

/// Whether `sql` is `PRAGMA wal_checkpoint`, for which the engine only looks
/// at its own log.
fn is_checkpoint(sql: &[u8]) -> bool {
    pragma_name(sql).is_some_and(|(_, name)| name.eq_ignore_ascii_case("wal_checkpoint"))
}

/// The name of the pragma `sql` is, if it looks for damage.
fn check_name(sql: &[u8]) -> Option<String> {
    let (_, name) = pragma_name(sql)?;
    let name = name.to_ascii_lowercase();
    matches!(name.as_str(), "integrity_check" | "quick_check").then_some(name)
}

/// Whether `sql` is a pragma about the connection, not about its database:
/// `SQLite` runs it also while somebody writes to the file.
fn is_setting(sql: &[u8]) -> bool {
    const SETTINGS: [&str; 16] = [
        "busy_timeout",
        "cache_size",
        "cache_spill",
        "case_sensitive_like",
        "defer_foreign_keys",
        "foreign_keys",
        "ignore_check_constraints",
        "locking_mode",
        "mmap_size",
        "query_only",
        "read_uncommitted",
        "recursive_triggers",
        "synchronous",
        "temp_store",
        "threads",
        "trusted_schema",
    ];
    pragma_name(sql).is_some_and(|(_, name)| SETTINGS.iter().any(|s| s.eq_ignore_ascii_case(&name)))
}

/// Whether `sql` is about a transaction, for which `SQLite` does not read the
/// schema.
fn is_transaction(sql: &[u8]) -> bool {
    let words: [&[u8]; 6] = [
        b"begin",
        b"commit",
        b"end",
        b"rollback",
        b"savepoint",
        b"release",
    ];
    words.iter().any(|word| after_keyword(sql, word).is_some())
}

/// The result code and message for a file that cannot be used.
fn refused(why: Refusal) -> (i32, Vec<u8>) {
    use std::io::ErrorKind;
    let code = match why {
        Refusal::Lock(LockError::Busy) => SQLITE_BUSY,
        Refusal::Lock(LockError::Io(e)) => match e.kind() {
            ErrorKind::StorageFull => SQLITE_FULL,
            // Only a write has these: `SQLITE_IOERR_WRITE`.
            ErrorKind::FileTooLarge | ErrorKind::QuotaExceeded => SQLITE_IOERR | (3 << 8),
            _ => SQLITE_IOERR,
        },
        Refusal::ReadOnly => SQLITE_READONLY,
        // `SQLITE_READONLY_DIRECTORY` and `SQLITE_READONLY_DBMOVED`
        Refusal::Directory => SQLITE_READONLY | (6 << 8),
        Refusal::Moved => SQLITE_READONLY | (4 << 8),
        Refusal::Other | Refusal::Damaged => SQLITE_CORRUPT,
        Refusal::NotADatabase => SQLITE_NOTADB,
        Refusal::CannotOpen => SQLITE_CANTOPEN,
        Refusal::Engine(e) => {
            let (code, message) = error_state(*e);
            return (code, message.unwrap_or_else(|| errstr(code)));
        }
    };
    (code, errstr(code))
}

/// What a statement does to a savepoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SavepointOp {
    Begin,
    Release,
    RollbackTo,
}

/// What the statement `sql`, prepared as `stmt`, does to which savepoint.
fn savepoint_of(stmt: &tc::Statement, sql: &[u8]) -> Option<(SavepointOp, String)> {
    let sql = skip_space(sql);
    let op = if starts_with_keyword(sql, b"savepoint") {
        SavepointOp::Begin
    } else if starts_with_keyword(sql, b"release") {
        SavepointOp::Release
    } else if starts_with_keyword(sql, b"rollback") {
        SavepointOp::RollbackTo
    } else {
        return None;
    };
    let mut insns = stmt.get_program().prepared().insns.iter();
    insns.find(|insn| matches!(insn, tc::Insn::Savepoint { .. }))?;
    Some((op, last_name(sql)?))
}

/// The name at the end of the statement `sql`.
fn last_name(sql: &[u8]) -> Option<String> {
    let tokens = compat::tokens(sql);
    let name = tokens.iter().rfind(|t| !t.is(sql, ";"))?;
    Some(name.name(sql))
}

/// Gives up the locks on the files when it goes, except those that were there
/// before ([`Connection::settled`]) and those a transaction needs.
struct Settled<'a> {
    conn: &'a Connection,
    /// Which were there, a bit for each file.
    held: u32,
}

impl Drop for Settled<'_> {
    fn drop(&mut self) {
        self.conn.settle_but(self.held);
    }
}

impl Connection {
    /// `sqlite3_open_v2(filename, &db, flags, NULL)`.
    pub fn open(filename: &[u8], flags: i32) -> Result<Rc<Connection>, OpenError> {
        prime_engine_tls();
        let name = until_nul(filename);
        let Ok(name) = std::str::from_utf8(name) else {
            return Err(OpenError::new(SQLITE_CANTOPEN));
        };
        let mut target = resolve_target(name, flags)?;
        let mut temp_path = None;
        if !target.memory && target.path.is_empty() {
            let p = temp_database_path();
            target.path = p.to_string_lossy().into_owned();
            temp_path = Some(p);
        }
        let kind = if target.memory {
            DbKind::Memory
        } else if temp_path.is_some() {
            DbKind::Private
        } else {
            DbKind::File
        };
        if kind != DbKind::Memory {
            prepare_file(&mut target)?;
        }
        let id = (kind == DbKind::File)
            .then(|| file_id(&target.path).ok_or_else(|| OpenError::new(SQLITE_CANTOPEN)))
            .transpose()?;
        let (conn, state, seen) = open_database(&target, id, false, None)?;
        let file = state.map(|state| Opened {
            db: tc::MAIN_DB_ID,
            name: "main".to_string(),
            id,
            own: Arc::new(AtomicU64::new(state.changes_before())),
            in_wal: Cell::new(false),
            state,
            hold: Cell::new(Hold::default()),
            seen: Cell::new(seen),
            fresh: Cell::new(true),
            loose: Cell::new(false),
            used: Cell::new(false),
            readonly: target.readonly,
            journal: Cell::new(JOURNAL_DELETE),
            helper: None,
        });
        let journal = match kind {
            DbKind::Memory => JOURNAL_MEMORY,
            DbKind::Private | DbKind::File => JOURNAL_DELETE,
        };
        let rules = dialect::Handle::new(&conn);
        let c = Rc::new(Connection {
            conn: RefCell::new(Some(conn)),
            busy: Cell::new(0),
            live: Cell::new(0),
            asked_in: RefCell::new(None),
            strict: Cell::new(cfg!(debug_assertions)),
            last: RefCell::new(LastError::default()),
            extended: Cell::new(false),
            temp_path,
            authorizer: RefCell::new(None),
            shared: target.shared,
            flags,
            kind,
            journal: Cell::new(journal),
            temp_journal: Cell::new(JOURNAL_DELETE),
            defensive: Cell::new(false),
            temp_open: Cell::new(false),
            rules,
            as_written: Cell::new(true),
            kept: RefCell::default(),
            files: RefCell::new(file.into_iter().collect()),
            other: Cell::new(false),
            engines: Cell::new(0),
            writes: Together::default(),
            savepoints: RefCell::default(),
            auto_vacuum_mode: Cell::new(None),
            synchronous: Cell::new(None),
            writable_schema: Cell::new(false),
            changed: Cell::new(None),
            busy_ms: Cell::new(0),
            open: Cell::new(0),
            showing: Rc::default(),
            within: Cell::new(false),
            met_corrupt: Cell::new(false),
            programs: RefCell::default(),
            plain: Cell::new(true),
            can_keep: Cell::new(false),
            readonly_attached: RefCell::default(),
            is_readonly: Cell::new(target.readonly),
        });
        LIVE_FILES.with(|l| {
            let mut l = l.borrow_mut();
            l.retain(|w| w.strong_count() > 0);
            l.push(Rc::downgrade(&c));
        });
        Ok(c)
    }

    /// `sqlite3_db_config(db, SQLITE_DBCONFIG_DEFENSIVE, on, NULL)`.
    pub fn set_defensive(&self, on: bool) {
        self.defensive.set(on);
    }

    /// `OP_JournalMode` for the `journal_mode` pragma `p`: the mode it
    /// leaves, or the error of a change into or out of WAL mode inside a
    /// transaction. A pragma naming no schema sets every database and
    /// reports `main`'s. The engine keeps every database in WAL mode;
    /// [`FileState`] leaves the file as the mode says.
    fn journal_mode(&self, p: &JournalPragma) -> Result<&'static str, (i32, Vec<u8>)> {
        let mut want = journal_mode_named(p.mode.as_deref());
        if want == Some(JOURNAL_OFF) && self.defensive.get() {
            // Defensive mode refuses OFF: a query.
            want = None;
        }
        let is = |name: &str| {
            let schema = p.schema.as_deref();
            schema.is_some_and(|s| s.eq_ignore_ascii_case(name))
        };
        let files = self.files.borrow();
        let attached = |f: &&Opened| f.db != tc::MAIN_DB_ID;
        if p.schema.is_none() && want.is_some() {
            for file in files.iter().rev().filter(attached) {
                self.journal_op(false, Some(file), want)?;
            }
            if self.temp_open.get() {
                self.journal_op(true, None, want)?;
            }
        }
        let main = files.first().filter(|f| !attached(f));
        let file = files.iter().find(|f| is(&f.name)).or(main);
        let e = if is("temp") {
            self.journal_op(true, None, want)?
        } else {
            self.journal_op(false, file, want)?
        };
        Ok(JOURNAL_MODES[usize::from(e)])
    }

    /// The `journal_mode` pragma `sql` is, unless the engine is to answer it:
    /// for an attached database without a file.
    fn journal_pragma(&self, sql: &[u8]) -> Option<JournalPragma> {
        let pragma = journal_pragma(sql)?;
        let ours = match pragma.schema.as_deref() {
            None => true,
            Some(s) => {
                let is = |name: &str| name.eq_ignore_ascii_case(s);
                is("main") || is("temp") || self.files.borrow().iter().any(|f| is(&f.name))
            }
        };
        ours.then_some(pragma)
    }

    /// One database's `OP_JournalMode`: that of `temp`, of an attached `file`,
    /// or of `main`, whose file it is unless it is in memory.
    fn journal_op(
        &self,
        temp: bool,
        file: Option<&Opened>,
        want: Option<u8>,
    ) -> Result<u8, (i32, Vec<u8>)> {
        let (cell, kind) = match file {
            _ if temp => (&self.temp_journal, DbKind::Private),
            Some(f) if f.db != tc::MAIN_DB_ID => (&f.journal, DbKind::File),
            _ => (&self.journal, self.kind),
        };
        // Another process may have changed the mode the file is in.
        if let Some(file) = file {
            // How a transaction ends is the connection's own affair.
            let own = |mode: Option<u8>| mode.is_none_or(|m| m != JOURNAL_WAL);
            match self.take(file, Need::Look) {
                // The mode is asked for while somebody writes.
                Err((SQLITE_BUSY, _)) if want.is_none() => {}
                Err((SQLITE_BUSY, _)) if own(want) && own(Some(cell.get())) => {}
                other => other?,
            }
            if file.state.wal() {
                cell.set(JOURNAL_WAL);
            } else if cell.get() == JOURNAL_WAL {
                cell.set(JOURNAL_DELETE);
            }
            self.settle();
        }
        let old = cell.get();
        // Not once the transaction has written (`sqlite3PagerOkToChangeJournalMode()`).
        let fixed = file.is_some_and(|f| f.writes() && f.state.has_begun());
        let mut new = want.filter(|_| !fixed).unwrap_or(old);
        // No WAL for a temporary database or one in memory.
        if new == JOURNAL_WAL && kind != DbKind::File {
            new = old;
        }
        if new != old && (old == JOURNAL_WAL || new == JOURNAL_WAL) {
            // `nVdbeRead`: a statement that has not come to its end reads.
            let reads = |f: &Opened| f.state.holds(f.hold.get()).0;
            if !self.get_autocommit() || self.files.borrow().iter().any(reads) {
                let msg = format!(
                    "cannot change {} wal mode from within a transaction",
                    if new == JOURNAL_WAL { "into" } else { "out of" }
                );
                return Err((SQLITE_ERROR, msg.into_bytes()));
            }
            if let (Some(file), DbKind::File) = (file, kind) {
                if file.readonly {
                    return Err((SQLITE_READONLY, errstr(SQLITE_READONLY)));
                }
                self.take(file, Need::Alone)?;
                let others = file.state.in_wal() > usize::from(file.in_wal.get());
                let set = if others {
                    Err(Refusal::Lock(LockError::Busy))
                } else {
                    file.state.exclude_all().map_err(Refusal::Lock)
                };
                let set = set
                    .and_then(|()| file.state.set_wal(new == JOURNAL_WAL, self.safety(file)))
                    .map_err(refused)
                    .and_then(|written| {
                        if written || new != JOURNAL_WAL {
                            return Ok(());
                        }
                        let begun = self.first_page(file, 0);
                        if begun.is_err() {
                            let _ = file.state.set_wal(false, self.safety(file));
                        }
                        begun
                    });
                self.settle();
                set?;
            }
        }
        if matches!(old, JOURNAL_PERSIST | JOURNAL_TRUNCATE) && new & 1 == 0 {
            // No journal of theirs is left behind.
            if let Some(file) = file.filter(|f| f.id.is_some() && !f.readonly) {
                if self.take(file, Need::Write).is_ok() {
                    let _ = std::fs::remove_file(sibling(file.state.path(), "-journal"));
                }
                self.settle();
            }
        }
        // `sqlite3PagerSetJournalMode()`: a database in memory keeps MEMORY
        // or OFF.
        if kind == DbKind::Memory && new != JOURNAL_MEMORY && new != JOURNAL_OFF {
            new = old;
        }
        cell.set(new);
        Ok(new)
    }

    /// Has the engine write the first page of `file`, which is empty and
    /// locked, as `newDatabase()` does for every transaction that may write:
    /// others are to find it in WAL mode from now on
    /// (`sqlite3BtreeSetVersion()`), or somebody began one for nothing. Its
    /// `user_version` is the one it has.
    fn first_page(&self, file: &Opened, version: i64) -> Result<(), (i32, Vec<u8>)> {
        let Some(conn) = self.engine() else {
            return Ok(());
        };
        let sql = format!(
            "PRAGMA {}.user_version = {version}",
            compat::quoted(&file.name)
        );
        let query_only = conn.get_query_only();
        conn.set_query_only(false);
        let done = self.run_instead(&sql);
        conn.set_query_only(query_only);
        done
    }

    /// Runs `stmt` to its next row or its end. It has failed when what it
    /// committed is not in the database file, whatever the engine says. The
    /// file is needed alone to commit a transaction that could write, also when
    /// it wrote nothing (`vdbeCommit()`), but not to roll it back.
    fn stepped(&self, stmt: &mut tc::Statement) -> Result<bool, LimboError> {
        self.stepped_on(stmt, true)
    }

    /// [`Self::stepped`]; the statement can run `anew` as long as nobody has
    /// seen a row of it.
    fn stepped_on(&self, stmt: &mut tc::Statement, anew: bool) -> Result<bool, LimboError> {
        // A statement that begins has asked for the file ([`Self::take`]).
        for file in self.files.borrow().iter().filter(|_| !anew) {
            if let Err(why) = file.state.goes_on(file.hold.get()) {
                // The engine may have the pages of a state that is gone. When
                // the last statement has ended, the file is read again.
                file.state.fail(why);
                let _ = stmt.reset();
                return Err(LimboError::Busy);
            }
        }
        let row = match step_blocking(stmt) {
            Err(why) if anew && !self.strict.get() => self.step_locked(stmt, why),
            row => row,
        };
        if row.is_err() && self.files.borrow().iter().any(|f| f.state.has_failed()) {
            self.changed_nothing(stmt);
        }
        let row = row?;
        if row {
            return Ok(true);
        }
        let files = self.files.borrow();
        if let Some(conn) = self.engine() {
            if conn.get_auto_commit() && files.len() > 1 {
                // One of the others may be the same file.
                let runs = conn.has_active_root_statement() || self.open.get() > 0;
                let others = files.iter().filter(|f| !f.writes());
                others.for_each(|file| file.settle(&conn, runs));
            }
            for file in files.iter().filter(|f| f.writes()) {
                // Not when it ran from a function another statement called.
                let ended = conn.get_auto_commit() && !file.in_use(&conn).1;
                if ended && !file.state.wal() && !rolls_back(stmt) {
                    if let Err(e) = wait(conn.get_busy_timeout(), || file.state.exclude()) {
                        file.state.fail(e);
                    }
                }
            }
        }
        if files.iter().any(|f| f.state.has_failed()) {
            self.changed_nothing(stmt);
            Err(LimboError::Busy)
        } else {
            Ok(false)
        }
    }

    /// `changes()` is 0 after a statement that did not get the file
    /// (`sqlite3VdbeHalt()`).
    fn changed_nothing(&self, stmt: &tc::Statement) {
        if let Some(conn) = self.engine() {
            if stmt.get_program().prepared().change_cnt_on {
                conn.set_changes(0);
            }
        }
    }

    /// Takes the files the open transaction wrote to for this connection alone,
    /// as `vdbeCommit()` does before anything is written: a statement that has
    /// a transaction for itself can still be undone then.
    fn exclude_others(&self) -> Result<(), LimboError> {
        let limit = self
            .engine()
            .map_or(std::time::Duration::ZERO, |c| c.get_busy_timeout());
        for file in self.files.borrow().iter() {
            if file.id.is_some() && file.writes() && !file.state.wal() {
                if let Err(e) = wait(limit, || file.state.exclude()) {
                    file.state.fail(e);
                    return Err(LimboError::Busy);
                }
            }
        }
        Ok(())
    }

    /// Runs `stmt` again with the files locked for it, if it failed because it
    /// read one that nobody had locked: [`Need::of`] did not know it reads.
    /// Tests see the error, so that it gets to know.
    fn step_locked(&self, stmt: &mut tc::Statement, why: LimboError) -> Result<bool, LimboError> {
        let files = self.files.borrow();
        // Each is asked, so that none tells of it later.
        let unlocked: Vec<bool> = files.iter().map(|f| f.state.was_unlocked()).collect();
        if !unlocked.contains(&true) || stmt.reset().is_err() {
            return Err(why);
        }
        for (file, unlocked) in files.iter().zip(unlocked) {
            let used = file.used.get() || unlocked;
            match self.take(file, Need::Read) {
                Ok(()) => file.used.set(used),
                Err((SQLITE_BUSY, _)) => return Err(LimboError::Busy),
                Err(_) => return Err(why),
            }
        }
        step_blocking(stmt)
    }

    /// Whether this connection may write to database `db` now. A row of a table
    /// that an open query reads is written again for the query to note its
    /// place ([`crate::reading::Readings::hold`]), and the table may be in
    /// another file than those the statement asked for.
    fn locks_to_write(&self, db: usize) -> bool {
        let files = self.files.borrow();
        let file = files.iter().find(|f| f.db == db);
        file.is_none_or(|file| self.take(file, Need::Write).is_ok())
    }

    /// Gives the lock on `main` back for a statement that has no use for it, if
    /// it writes to the same file by another name: else it would wait for this
    /// connection itself.
    fn cover_main(&self, files: &[Opened]) {
        let Some(main) = files.first().filter(|f| f.db == tc::MAIN_DB_ID) else {
            return;
        };
        let same = |f: &&Opened| f.id == main.id && f.writes();
        let written = main.id.is_some() && files.iter().skip(1).any(|f| same(&f));
        if !written || main.writes() || main.state.wal() || main.used.get() {
            return;
        }
        let mut hold = main.hold.get();
        main.state.cover(true);
        let _ = main.state.release(&mut hold, false);
        main.hold.set(hold);
    }

    /// Has the engine's transaction read `main` no longer, which it began to do
    /// for a statement on another database: `SQLite` has no lock on it then,
    /// and others write to it. The next statement that uses it begins again
    /// ([`Self::take`]).
    fn lay_main_aside(&self, conn: &Arc<tc::Connection>) {
        use tc::connection::TransactionState as Tx;
        if conn.get_tx_state() != Tx::Read {
            return;
        }
        let main = self.main_file();
        if let Some(file) = main.filter(|f| f.id.is_some() && !f.used.get()) {
            let mut hold = file.hold.get();
            conn.get_pager().end_read_tx();
            if file.state.holds(hold).0 {
                let _ = file.state.release(&mut hold, false);
                file.hold.set(hold);
            }
        }
    }

    /// How safe this connection wants its transactions in `file`.
    fn safety(&self, file: &Opened) -> Safety {
        let journal = if file.db == tc::MAIN_DB_ID {
            &self.journal
        } else {
            &file.journal
        };
        Safety {
            keep: match journal.get() {
                JOURNAL_PERSIST => Keep::Persist,
                JOURNAL_TRUNCATE => Keep::Truncate,
                JOURNAL_OFF | JOURNAL_MEMORY => Keep::Memory,
                _ => Keep::Delete,
            },
            sync: file.state.sync_level(),
        }
    }

    /// `PRAGMA [schema.]data_version`: a number that is another one when
    /// somebody else has changed the database (`sqlite3PagerDataVersion()`).
    fn data_version(&self, schema: &str) -> Result<u64, (i32, Vec<u8>)> {
        let schema = if schema.is_empty() { "main" } else { schema };
        let files = self.files.borrow();
        let named = |f: &&Opened| f.name.eq_ignore_ascii_case(schema);
        let Some(file) = files.iter().find(named).filter(|f| f.id.is_some()) else {
            return Ok(1);
        };
        let _settled = self.settled();
        self.take(file, Need::Read)?;
        let own = file.own.load(Ordering::Relaxed);
        Ok(1 + file.state.changes().saturating_sub(own))
    }

    /// The row of the `wal_checkpoint` pragma `sql` is (`sqlite3Checkpoint()`):
    /// without the name of a database it is about all of them, and tells of
    /// `main`.
    fn wal_checkpoint(&self, sql: &[u8]) -> Result<[i64; 3], (i32, Vec<u8>)> {
        let pragma = pragma_with_mode(sql, "wal_checkpoint");
        let (schema, mode) = pragma.map_or((None, None), |p| (p.schema, p.mode));
        let mode = match mode.map(|m| m.to_ascii_lowercase()).as_deref() {
            Some("full") => Mode::Full,
            Some("restart") => Mode::Restart,
            Some("truncate") => Mode::Truncate,
            _ => Mode::Passive,
        };
        let Some(conn) = self.engine() else {
            return Err((SQLITE_MISUSE, errstr(SQLITE_MISUSE)));
        };
        let mut row = [0, -1, -1];
        let files = self.files.borrow();
        let named = |f: &&Opened| match &schema {
            Some(name) => name.eq_ignore_ascii_case(&f.name),
            None => true,
        };
        // In a file, it is the file that is in use.
        let main = schema
            .as_ref()
            .is_none_or(|s| s.eq_ignore_ascii_case("main"));
        if main && self.kind == DbKind::Memory && self.rules.readings.any() {
            return Err((SQLITE_LOCKED, errstr(SQLITE_LOCKED)));
        }
        for file in files.iter().filter(|f| f.id.is_some()).filter(named) {
            if file.in_use(&conn) != (false, false) {
                return Err((SQLITE_LOCKED, errstr(SQLITE_LOCKED)));
            }
            // That opens the log.
            self.take(file, Need::Read)?;
            self.settle();
            let moved = file.state.checkpoint(mode, conn.get_busy_timeout());
            let [busy, frames, in_file] = moved.map_err(refused)?;
            row[0] = busy.max(row[0]);
            if schema.is_some() || file.db == tc::MAIN_DB_ID {
                [row[1], row[2]] = [frames, in_file];
            }
        }
        Ok(row)
    }

    /// The file of the main database, unless that is in memory.
    fn main_file(&self) -> Option<Ref<'_, Opened>> {
        let main = |f: &Vec<Opened>| f.first().is_some_and(|f| f.db == tc::MAIN_DB_ID);
        let files = self.files.borrow();
        main(&files).then(|| Ref::map(files, |f| &f[0]))
    }

    /// Takes what `stmt`, prepared from `sql`, needs of the locks on the
    /// database files.
    fn ready(&self, stmt: &tc::Statement, sql: &[u8]) -> Result<(), (i32, Vec<u8>)> {
        let files = self.files.borrow();
        let first = skip_space(sql);
        let begins = starts_with_keyword(first, b"begin");
        let query_only = begins && self.engine().is_some_and(|c| c.get_query_only());
        let waiting = self.savepoints.borrow().next().is_some();
        let tell = waiting
            && !(begins || is_setting(first) || starts_with_keyword(first, b"explain"))
            && reads_files(stmt, first);
        let names = |word: &[u8]| starts_with_keyword(first, word);
        let alone = leaves_main_alone(stmt) || names(b"attach") || names(b"detach");
        let taken = files.iter().try_for_each(|file| {
            let mut need = Need::of(stmt, sql, file.db, &file.name);
            // The engine reads `main` for a savepoint.
            if tell && need == Need::Nothing && file.db == tc::MAIN_DB_ID {
                need = Need::Read;
            }
            // The process has one engine database per file, which others may
            // write to. A transaction may begin all the same.
            let writes = matches!(need, Need::Write | Need::Alone);
            if writes && (if begins { query_only } else { file.readonly }) {
                return Err(refused(Refusal::ReadOnly));
            }
            let used = file.used.get();
            let taken = self.take(file, need);
            if need == Need::Read && file.db == tc::MAIN_DB_ID && alone {
                // Somebody else may have it for himself. Should the engine read
                // it all the same, it is told so ([`Self::step_locked`]).
                file.used.set(used);
                if matches!(taken, Err((SQLITE_BUSY, _))) {
                    return self.engine().map_or(Ok(()), |c| self.read_on(&c));
                }
            }
            taken?;
            if need == Need::Nothing && file.db == tc::MAIN_DB_ID && reads_header(stmt) {
                self.show_page_size(file);
            }
            if need == Need::Commit && file.writes() && file.state.is_blank() {
                let version = self.pragma_value(&compat::quoted(&file.name), "user_version");
                self.first_page(file, version.map_err(with_text)?)?;
            }
            if need == Need::Write && !begins && !self.get_autocommit() {
                file.state.open_journal().map_err(refused)?;
            }
            Ok(())
        });
        let taken = taken.and_then(|()| if tell { self.give_savepoints() } else { Ok(()) });
        if taken.is_err() {
            self.settle();
        } else if files.len() > 1 && alone {
            self.cover_main(&files);
        }
        taken
    }

    /// Has the engine know the first page of the main database's `file` for a
    /// statement that reads no database ([`reads_header`]), as the engine takes
    /// the size of its own pages from there. `SQLite` does not touch
    /// the file for that, so it may be locked, and what is shown is an empty
    /// database with the header that is known.
    fn show_page_size(&self, file: &Opened) {
        let Some(conn) = self.engine() else {
            return;
        };
        if file.id.is_none() || file.state.holds(file.hold.get()).0 {
            return;
        }
        let _blind = Blind::new();
        let pager = conn.get_pager();
        while let Ok(tc::IOResult::IO(io)) = pager.with_header(|header| header.page_size) {
            if io.wait(&*pager.io).is_err() {
                break;
            }
        }
    }

    /// Tells the engine of the savepoints it does not know. The connection has
    /// the lock to read the main database.
    fn give_savepoints(&self) -> Result<(), (i32, Vec<u8>)> {
        let Some(conn) = self.engine() else {
            return Ok(());
        };
        let next = || self.savepoints.borrow().next().map(compat::quoted);
        while let Some(name) = next() {
            let sql = format!("SAVEPOINT {name}");
            let mut stmt = conn.prepare(&sql).map_err(|e| self.told(e, &sql))?;
            while self.stepped(&mut stmt).map_err(|e| self.told(e, &sql))? {}
            self.savepoints.borrow_mut().gave();
        }
        Ok(())
    }

    /// Runs `stmt`, prepared from `sql`, if it is about a savepoint and the
    /// transaction has not read the main database file, or if the engine does
    /// not know what its savepoints are to the transaction (`OP_Savepoint`).
    /// False when the engine runs it as any other statement.
    fn savepoint(&self, stmt: &mut tc::Statement, sql: &[u8]) -> Result<bool, (i32, Vec<u8>)> {
        let (Some((op, name)), Some(conn)) = (savepoint_of(stmt, sql), self.engine()) else {
            return Ok(false);
        };
        let alone = conn.get_auto_commit();
        // Beside a statement that runs the engine would take a BEGIN, but
        // maybe nothing after it.
        let reads = self.main_file().is_none_or(|f| {
            f.id.is_none() || f.in_use(&conn).0 || (alone && conn.has_active_root_statement())
        });
        if alone {
            self.savepoints.borrow_mut().clear();
        }
        if reads && !self.savepoints.borrow().any() {
            return Ok(false);
        }
        let done = self.savepoint_here((op, name), alone, reads.then_some(stmt), sql);
        self.settle();
        done.map(|()| true)
    }

    /// [`Self::savepoint`], with the statement the engine is to run too.
    fn savepoint_here(
        &self,
        (op, name): (SavepointOp, String),
        alone: bool,
        stmt: Option<&mut tc::Statement>,
        sql: &[u8],
    ) -> Result<(), (i32, Vec<u8>)> {
        let given = stmt.is_some();
        let run = || {
            let Some(stmt) = stmt else {
                return Ok(());
            };
            self.give_savepoints()?;
            let failed = |e| with_text(self.error_in(e, sql));
            while self.stepped(stmt).map_err(failed)? {}
            Ok(())
        };
        if op == SavepointOp::Begin {
            if alone {
                self.transaction("BEGIN").map_err(with_text)?;
                self.savepoints.borrow_mut().begin();
            }
            run()?;
            self.savepoints.borrow_mut().open(name, given);
            return Ok(());
        }
        let Some(at) = self.savepoints.borrow().find(&name) else {
            let message = format!("no such savepoint: {name}");
            return Err((SQLITE_ERROR, message.into_bytes()));
        };
        let release = op == SavepointOp::Release;
        if release && self.savepoints.borrow().ends(at) {
            self.transaction("COMMIT").map_err(|failure| {
                let (code, message) = with_text(failure);
                let message = text_of(&message)
                    .replace("cannot commit transaction", "cannot release savepoint");
                (code, message.into_bytes())
            })?;
            self.savepoints.borrow_mut().clear();
        } else {
            run()?;
            self.savepoints
                .borrow_mut()
                .keep(at + usize::from(!release));
        }
        Ok(())
    }

    /// [`Connection::take`] for the main database.
    fn acquire(&self, need: Need) -> Result<(), (i32, Vec<u8>)> {
        self.main_file().map_or(Ok(()), |f| {
            if need == Need::Write && f.readonly {
                return Err(refused(Refusal::ReadOnly));
            }
            self.take(&f, need)?;
            self.give_savepoints()
        })
    }

    /// Tells the engine of the savepoints it does not know, before one of our
    /// own that a statement begins inside them: told of later, they would be
    /// inside ours, and end with it. `writes` as for [`Self::lock_main`].
    fn tell_savepoints(&self, writes: bool) -> Result<(), Failure> {
        if self.savepoints.borrow().next().is_none() {
            return Ok(());
        }
        self.lock_main(writes)
    }

    /// Takes the lock on the main database for a statement that is made of
    /// several; `writes` says whether it writes there. That lock is waited for
    /// only now, not when the database is read already.
    fn lock_main(&self, writes: bool) -> Result<(), Failure> {
        let need = if writes { Need::Write } else { Need::Read };
        self.acquire(need).map_err(|(code, message)| {
            self.settle();
            (code, Some(message))
        })
    }

    /// Takes the lock to write the database `db` for a statement that is made of
    /// several, before the first of them reads it: see [`Self::take`].
    fn wait_to_write(&self, db: &str) -> Result<(), Failure> {
        let files = self.files.borrow();
        let file = files.iter().find(|f| f.name.eq_ignore_ascii_case(db));
        let taken = file.map_or(Ok(()), |f| self.take(f, Need::Write));
        taken.map_err(|(code, message)| {
            self.settle();
            (code, Some(message))
        })
    }

    /// Takes the lock on `file` a statement needs, waiting for it as long as
    /// `sqlite3_busy_timeout()` said (`sqlite3BtreeBeginTrans()`). A
    /// connection that reads already does not wait to write: the one it would
    /// wait for may be waiting for it.
    fn take(&self, file: &Opened, need: Need) -> Result<(), (i32, Vec<u8>)> {
        let Some(conn) = self.engine() else {
            return Ok(());
        };
        let state = &file.state;
        let need = match need {
            // A transaction that begins.
            Need::Write | Need::Alone if file.readonly => Need::Read,
            need => need,
        };
        if need == Need::Nothing {
            return Ok(());
        }
        state.goes_on(file.hold.get()).map_err(refused)?;
        if file.id.is_none() {
            return Ok(());
        }
        let limit = conn.get_busy_timeout();
        let busy = |e: LockError| refused(Refusal::Lock(e));
        let mut hold = file.hold.get();
        let (reads, writes) = state.holds(hold);
        if need == Need::Alone && writes {
            // `sqlite3BtreeBeginTrans()` has nothing to do. The statement fails.
            return Ok(());
        }
        if need == Need::Commit {
            // A COMMIT that does not get the file leaves the transaction open.
            // The engine would give it up.
            return if writes {
                wait(limit, || state.exclude()).map_err(busy)
            } else {
                Ok(())
            };
        }
        // The engine's transaction is that of the process this one was forked
        // from, which may be waiting for it: this one can't have the file.
        let of_parent = || {
            let pager = conn.get_pager_from_database_index(&file.db);
            pager.is_ok_and(|p| p.holds_read_lock())
        };
        let first = if reads || need == Need::Look || of_parent() {
            std::time::Duration::ZERO
        } else {
            limit
        };
        let taken = wait(first, || -> Result<(), Refusal> {
            if !state.holds(hold).0 {
                Self::share(file, &conn, &mut hold)?;
            }
            if matches!(need, Need::Look | Need::Read) || state.holds(hold).1 {
                return Ok(());
            }
            let writer = Writer {
                limit,
                safety: self.safety(file),
                long: self
                    .kept
                    .borrow()
                    .get("wal_autocheckpoint")
                    .map_or(LONG, |n| u32::try_from(*n).unwrap_or(0)),
                with: Arc::clone(&self.writes),
                own: Arc::clone(&file.own),
            };
            state.reserve(&mut hold, writer).inspect_err(|_| {
                if !reads {
                    let _ = state.release(&mut hold, false);
                }
            })
        });
        if matches!(taken, Err(Refusal::Other)) {
            self.other.set(true);
        }
        let taken = taken.map_err(refused).and_then(|()| match need {
            // New readers are kept out while it waits for those there are. In
            // WAL mode it is as good as IMMEDIATE.
            Need::Alone if !state.wal() => wait(limit, || state.exclude()).map_err(busy),
            _ => Ok(()),
        });
        if taken.is_err() && !writes {
            let _ = state.release(&mut hold, reads);
        }
        file.hold.set(hold);
        if taken.is_ok() {
            file.note_wal(state.wal());
        }
        if taken.is_ok() && need != Need::Look {
            file.used.set(true);
        }
        if taken.is_ok() && file.db == tc::MAIN_DB_ID && need != Need::Look {
            return self.read_on(&conn);
        }
        taken
    }

    /// Has the engine's transaction read `main` again if it was laid aside
    /// ([`Self::lay_main_aside`]).
    fn read_on(&self, conn: &Arc<tc::Connection>) -> Result<(), (i32, Vec<u8>)> {
        let pager = conn.get_pager();
        let reads = conn.get_tx_state() == tc::connection::TransactionState::Read;
        if reads && !pager.holds_read_lock() {
            return pager.begin_read_tx().map_err(|e| self.told(e, ""));
        }
        Ok(())
    }

    /// Takes a share of the lock, and has the engine read the file again when
    /// somebody else wrote to it, emptied it (as Laravel's `migrate:fresh`
    /// does) or put another one in its place.
    fn share(file: &Opened, conn: &Arc<tc::Connection>, hold: &mut Hold) -> Result<(), Refusal> {
        let state = &file.state;
        let _gate = state.gate();
        state.share(hold, !file.readonly)?;
        let now = state.generation();
        if file.seen.get() == Some(now) {
            return Ok(());
        }
        let read = Self::read_again(file, conn);
        if read.is_err() {
            let _ = state.release(hold, false);
        } else {
            file.seen.set(Some(now));
        }
        read
    }

    /// After a run of a statement: takes what it needed on views out of the
    /// engine's schema, should the engine have prepared it again, and gives
    /// the rows of its `RETURNING` if it was on a view.
    fn returned_since(&self, before: usize) -> Option<Vec<Vec<tc::Value>>> {
        if self.rules.has_installed.get() {
            if let Some(conn) = self.engine() {
                views::uninstall(&conn, &self.rules);
            }
        }
        if self.rules.returned_count.get() == before {
            return None;
        }
        self.rules.returned_count.set(before);
        Some(self.rules.returned.borrow_mut().split_off(before))
    }

    /// Prepares a statement that [`Self::exec_vtab_ddl`] runs, as one that does
    /// nothing.
    fn prepare_vtab_ddl(&self, sql: &[u8]) -> Option<Result<(Option<tc::Statement>, usize), i32>> {
        let (stmt, parser) = vtab_ddl(sql)?;
        let used = tail_of(sql, parser);
        if let tc::ast::Stmt::DropTable { tbl_name, .. } = &stmt {
            let name = tbl_name.name.as_str();
            if self.rules.has_vtab_meta(name) {
                let mut connected = self.rules.connected.borrow_mut();
                connected.insert(name.to_ascii_lowercase());
            }
        }
        let _ = self.vtab_ddl_in(&stmt)?;
        self.set_error(SQLITE_OK, None);
        Some(
            self.prepare_internal("PRAGMA auto_vacuum=NONE")
                .map(|s| (Some(s), used)),
        )
    }

    /// The database of the virtual table `stmt` creates, renames or drops, if it
    /// is one of ours. The engine's own way knows only a table that was made on
    /// this connection.
    fn vtab_ddl_in(&self, stmt: &tc::ast::Stmt) -> Option<String> {
        use turso_core::ast::Stmt;
        let own = |name: &tc::ast::QualifiedName| {
            let given = name.namespace.as_ref()?.as_str();
            Some(self.rules.attached_as(given).unwrap_or(given.to_string()))
        };
        let name = match stmt {
            Stmt::CreateVirtualTable(t) => {
                let ours = crate::rtree::is_module(t.module_name.as_str());
                return ours.then(|| own(&t.tbl_name).unwrap_or("main".to_string()));
            }
            Stmt::DropTable { tbl_name, .. } => tbl_name,
            Stmt::AlterTable(alter) => &alter.name,
            _ => return None,
        };
        let (db, name) = (own(name), name.name.as_str());
        if let Some((db, _)) = crate::rtree::named(&self.engine()?, db.as_deref(), name) {
            return Some(db);
        }
        let drops = matches!(stmt, Stmt::DropTable { .. });
        let _ = self
            .rules
            .vtab_meta(db.as_deref(), name)
            .filter(|_| drops)?;
        dialect::find(&self.engine()?, db.as_deref(), name).map(|o| o.database)
    }

    /// The statements for that in the database `db`, the last one with
    /// [`crate::rtree_sql::refresh`].
    fn vtab_steps(&self, stmt: &tc::ast::Stmt, sql: &[u8], db: &str) -> tc::Result<Vec<Step>> {
        let conn = self.engine().ok_or(LimboError::TableLocked)?;
        let tc::ast::Stmt::DropTable {
            tbl_name,
            if_exists,
        } = stmt
        else {
            return crate::rtree_sql::steps(&conn, stmt, sql, db);
        };
        let given = tbl_name.name.as_str();
        let (name, shadows) = if let Some((_, table)) = crate::rtree::named(&conn, Some(db), given)
        {
            let shadows = ["rowid", "node", "parent"].map(|of| format!("{}_{of}", table.name));
            (table.name, Vec::from(shadows))
        } else if let Some(meta) = self.rules.vtab_meta(Some(db), given) {
            (meta.name.clone(), meta.shadow_table_names())
        } else if *if_exists {
            return Ok(Vec::new());
        } else {
            return Err(LimboError::ParseError(format!("no such table: {given}")));
        };
        let (schema, prefix) = compat::schema_of(Some(db));
        let row = format!("DELETE FROM {schema} WHERE type = 'table' AND lower(name) = lower(?)");
        let mut steps = vec![(row, vec![tc::Value::build_text(name.clone())])];
        let drop = |s: &String| format!("DROP TABLE IF EXISTS {prefix}{}", compat::quoted(s));
        steps.extend(shadows.iter().map(|s| (drop(s), Vec::new())));
        steps.push(crate::rtree_sql::refresh(&prefix, &[name], &[]));
        Ok(steps)
    }

    /// Creates, renames or drops a virtual table of ours with its shadow
    /// tables, `beside` open queries or not. Returns `Ok(true)` if `sql` does
    /// that.
    fn exec_vtab_ddl(&self, sql: &[u8], beside: bool) -> Result<bool, Failure> {
        use turso_core::ast::{AlterTable, Stmt};
        let Some((stmt, _)) = vtab_ddl(sql) else {
            return Ok(false);
        };
        let Some(conn) = self.engine() else {
            return Err((SQLITE_MISUSE, None));
        };
        if conn.get_auto_commit() {
            conn.maybe_update_schema();
        }
        let Some(db) = self.vtab_ddl_in(&stmt) else {
            return Ok(false);
        };
        let version = format!("PRAGMA {}.schema_version", compat::quoted(&db));
        let look = || self.transaction(&version);
        let known = crate::rtree_sql::has_steps(&conn, &stmt, sql, &db);
        if !known.map_err(|e| self.error_in(e, sql))? {
            // It looks whether that is still so.
            look()?;
            return Ok(true);
        }
        if beside && matches!(stmt, Stmt::DropTable { .. }) {
            return Err((SQLITE_LOCKED, None));
        }
        if conn.get_query_only() {
            return Err((SQLITE_READONLY, None));
        }
        let saved_changes = conn.changes();
        // If one fails, those before it are undone.
        let whole = ("COMMIT", &["ROLLBACK"][..]);
        let (begin, (end, undo)) = if !conn.get_auto_commit() {
            // To drop or rename a table it did not know, `SQLite` reads it
            // first, and one that reads does not wait for those that write.
            let name = match &stmt {
                Stmt::DropTable { tbl_name, .. } => Some(&tbl_name.name),
                Stmt::AlterTable(alter) => Some(&alter.name.name),
                _ => None,
            };
            let connect = |name: &tc::ast::Name| {
                let name = name.as_str().to_ascii_lowercase();
                self.rules.connected.borrow_mut().insert(name)
            };
            if !name.is_some_and(connect) {
                self.wait_to_write(&db)?;
            }
            // The engine has to know the savepoints of the caller before ours.
            look()?;
            let undo = &["ROLLBACK TO \"\u{1}\"", "RELEASE \"\u{1}\""][..];
            ("SAVEPOINT \"\u{1}\"", ("RELEASE \"\u{1}\"", undo))
        } else if conn.has_active_root_statement() {
            // (See `begin_alone()`.)
            ("SAVEPOINT \"\u{1}\"", whole)
        } else {
            ("BEGIN", whole)
        };
        self.transaction(begin)?;
        let done = self.run_vtab_ddl(&conn, &stmt, sql, &db);
        if let Err(e) = done.and_then(|()| self.transaction(end)) {
            for sql in undo {
                let _ = self.transaction(sql);
            }
            conn.set_changes(saved_changes);
            return Err(e);
        }
        if matches!(stmt, Stmt::CreateVirtualTable(_)) {
            // (In SQLite the last statement of that wrote the root node.)
            conn.set_changes(1);
            self.changed.set(None);
        } else {
            conn.set_changes(saved_changes);
        }
        if let Stmt::DropTable { tbl_name, .. } = &stmt {
            self.rules.drop_table_meta(tbl_name.name.as_str());
        }
        let mut connected = self.rules.connected.borrow_mut();
        match &stmt {
            Stmt::CreateVirtualTable(made) => {
                connected.insert(made.tbl_name.name.as_str().to_ascii_lowercase());
            }
            Stmt::DropTable { tbl_name: gone, .. }
            | Stmt::AlterTable(AlterTable { name: gone, .. }) => {
                connected.remove(&gone.name.as_str().to_ascii_lowercase());
            }
            _ => {}
        }
        Ok(true)
    }

    /// [`Self::exec_vtab_ddl`] in its transaction. What to do is looked up when
    /// the file of `db` is locked: another process may have changed it.
    fn run_vtab_ddl(
        &self,
        conn: &Arc<tc::Connection>,
        stmt: &tc::ast::Stmt,
        sql: &[u8],
        db: &str,
    ) -> Result<(), Failure> {
        let failed = |e| self.error_in(e, sql);
        let run = |(step, values): &Step, begins: bool| -> Result<(), Failure> {
            let mut stmt = conn.prepare_internal(step).map_err(failed)?;
            for (at, value) in (1..).map_while(NonZero::new).zip(values) {
                stmt.bind_at(at, value.clone()).map_err(failed)?;
            }
            let ready = self.ready(&stmt, step.as_bytes());
            ready.map_err(|(code, message)| (code, Some(message)))?;
            // In a transaction that hasn't written yet, no nested statement
            // begins to write: what it changes couldn't be undone. One that is
            // prepared like this is nested as long as it lives.
            if begins {
                conn.end_nested();
            }
            let ran = loop {
                match self.stepped(&mut stmt) {
                    Ok(true) => {}
                    done => break done,
                }
            };
            if begins {
                conn.start_nested();
            }
            ran.map(|_| ()).map_err(failed)
        };
        let schema = compat::schema_of(Some(db)).0;
        let nothing = format!("UPDATE {schema} SET sql = sql WHERE rowid = 0");
        let nothing = (nothing, Vec::new());
        // Another process may have changed the schema a moment ago. The engine
        // then prepares this again, and refuses it, as it isn't nested now. But
        // it knows the schema after that, and the file stays locked.
        run(&nothing, true).or_else(|e| match e.0 {
            SQLITE_ERROR => run(&nothing, true),
            _ => Err(e),
        })?;
        let steps = self.vtab_steps(stmt, sql, db).map_err(failed)?;
        let Some(((refresh, _), steps)) = steps.split_last() else {
            return Ok(());
        };
        steps.iter().try_for_each(|step| run(step, false))?;
        // (That one isn't nested: the engine asks our catalog only then.)
        self.transaction(refresh)
    }

    fn recursive_triggers_on(&self) -> bool {
        self.kept
            .borrow()
            .get("recursive_triggers")
            .copied()
            .unwrap_or(0)
            != 0
    }

    fn reverse_unordered_on(&self) -> bool {
        self.kept
            .borrow()
            .get("reverse_unordered_selects")
            .copied()
            .unwrap_or(0)
            != 0
    }

    /// Creates or drops backing shadow tables for `fts3`, `fts4` and `fts5`
    /// virtual tables right after `CREATE VIRTUAL TABLE` or `DROP TABLE`
    /// succeeds.
    fn sync_vtab_shadow(&self, sql: &[u8]) {
        let Some(conn) = self.engine() else {
            return;
        };
        if starts_with_keyword(sql, b"create") {
            let text = String::from_utf8_lossy(sql);
            // `IF NOT EXISTS` leaves a table there that may be one of `SQLite`'s.
            let made = crate::vtabs::parse_create_vtab_sql(&text)
                .filter(|(db, name, ..)| !self.rules.has_index_of_sqlite(db.as_deref(), name));
            if let Some((db, name, module, args)) = made {
                if let Some(meta) = crate::vtabs::VTabMeta::from_spec(&name, &module, &args, None) {
                    let saved_changes = conn.changes();
                    let create_sql = meta.create_backing_sql(db.as_deref());
                    let alone = conn.get_auto_commit();
                    if !alone || self.transaction("BEGIN IMMEDIATE").is_ok() {
                        conn.start_nested();
                        if let Ok(mut stmt) = conn.prepare_internal(&create_sql) {
                            while matches!(step_blocking(&mut stmt), Ok(true)) {}
                        }
                        conn.end_nested();
                        if alone {
                            let _ = self.transaction("COMMIT");
                        }
                    }
                    conn.set_changes(saved_changes);
                    self.rules.register_vtab(meta);
                }
            }
        } else if starts_with_keyword(sql, b"drop") {
            self.drop_orphans();
            let drops = self.rules.take_pending_vtab_drops();
            if drops.is_empty() {
                return;
            }
            let saved_changes = conn.changes();
            let alone = conn.get_auto_commit();
            if !alone || self.transaction("BEGIN IMMEDIATE").is_ok() {
                conn.start_nested();
                for (db, meta) in drops {
                    let prefix = db
                        .as_deref()
                        .map_or(String::new(), |d| format!("{}.", compat::quoted(d)));
                    for shadow in meta.shadow_table_names() {
                        let drop_sql =
                            format!("DROP TABLE IF EXISTS {prefix}{}", compat::quoted(&shadow));
                        if let Ok(mut stmt) = conn.prepare_internal(&drop_sql) {
                            while matches!(step_blocking(&mut stmt), Ok(true)) {}
                        }
                    }
                }
                conn.end_nested();
                if alone {
                    let _ = self.transaction("COMMIT");
                }
            }
            conn.set_changes(saved_changes);
        }
    }

    fn fetch_table_rows(&self, table: &str, col_names: &[String]) -> HashMap<i64, Vec<tc::Value>> {
        let mut map = HashMap::new();
        let Some(conn) = self.engine() else {
            return map;
        };
        let cols_sql = col_names
            .iter()
            .map(|c| compat::quoted(c))
            .collect::<Vec<_>>()
            .join(", ");
        let q = format!("SELECT rowid, {cols_sql} FROM {}", compat::quoted(table));
        if let Ok(mut stmt) = conn.prepare_internal(&q) {
            while matches!(step_blocking(&mut stmt), Ok(true)) {
                if let Some(row) = stmt.row() {
                    if let Some(id) = row.get_value(0).as_int() {
                        let vals = (1..=col_names.len())
                            .map(|i| row.get_value(i).clone())
                            .collect();
                        map.insert(id, vals);
                    }
                }
            }
        }
        map
    }

    fn fetch_matching_rowids(&self, table: &str, where_sql: Option<&str>) -> HashSet<i64> {
        let mut set = HashSet::new();
        let Some(conn) = self.engine() else {
            return set;
        };
        let q = match where_sql {
            Some(w) => format!("SELECT rowid FROM {} WHERE {w}", compat::quoted(table)),
            None => format!("SELECT rowid FROM {}", compat::quoted(table)),
        };
        if let Ok(mut stmt) = conn.prepare_internal(&q) {
            while matches!(step_blocking(&mut stmt), Ok(true)) {
                if let Some(id) = stmt.row().and_then(|r| r.get_value(0).as_int()) {
                    set.insert(id);
                }
            }
        }
        set
    }

    /// Before executing a DML statement under `PRAGMA recursive_triggers = ON`:
    /// 1) For `REPLACE` / `INSERT OR REPLACE` on a table with `DELETE` triggers,
    ///    deletes conflicting rows first so `DELETE` triggers fire.
    /// 2) For `INSERT` / `DELETE` on a table with self-recursive triggers, captures
    ///    the pre-statement snapshot inside an atomic guard transaction.
    fn pre_dml_recursive(&self, sql: &[u8]) -> Result<Option<RecursiveDml>, Failure> {
        if !self.recursive_triggers_on() {
            return Ok(None);
        }
        if !starts_with_keyword(sql, b"insert")
            && !starts_with_keyword(sql, b"replace")
            && !starts_with_keyword(sql, b"delete")
        {
            return Ok(None);
        }
        let Some(conn) = self.engine() else {
            return Ok(None);
        };
        use turso_core::ast::{
            Cmd, InsertBody, OneSelect, ResolveType, Stmt, TriggerCmd, TriggerEvent,
        };
        let Some(Ok(Cmd::Stmt(stmt))) = turso_parser::parser::Parser::new(sql).next() else {
            return Ok(None);
        };
        match stmt {
            Stmt::Insert {
                or_conflict,
                tbl_name,
                columns,
                body,
                ..
            } => {
                let table = tbl_name.name.as_str().to_string();
                let Some(obj) = dialect::find(
                    &conn,
                    tbl_name.namespace.as_ref().map(|n| n.as_str()),
                    &table,
                ) else {
                    return Ok(None);
                };
                let Some(btree) = obj.table.as_ref().and_then(|t| t.btree()) else {
                    return Ok(None);
                };
                let triggers: Vec<Arc<tc::schema::Trigger>> = conn.with_schema(obj.id, |s| {
                    s.get_triggers_for_table(tc::NamespaceId::ROOT, &table)
                        .cloned()
                        .collect()
                });
                let has_del_trigger = triggers
                    .iter()
                    .any(|t| matches!(t.event, TriggerEvent::Delete));
                let is_replace = matches!(or_conflict, Some(ResolveType::Replace));
                let has_self_insert = triggers.iter().any(|t| {
                    matches!(t.event, TriggerEvent::Insert)
                        && t.commands.iter().any(|c| match c {
                            TriggerCmd::Insert { tbl_name: tn, .. } => {
                                tn.as_str().eq_ignore_ascii_case(&table)
                            }
                            _ => false,
                        })
                });
                if !(is_replace && has_del_trigger) && !has_self_insert {
                    return Ok(None);
                }
                let auto_guard = self.begin_unique_guard(obj.id == tc::MAIN_DB_ID);
                if is_replace && has_del_trigger {
                    let all_cols: Vec<String> = btree
                        .columns()
                        .iter()
                        .filter_map(|c| c.name.clone())
                        .collect();
                    let target_cols: Vec<String> = if columns.is_empty() {
                        all_cols.clone()
                    } else {
                        columns.iter().map(|c| c.as_str().to_string()).collect()
                    };
                    let mut key_sets = self.rules.unique_keys(None, &table);
                    if let Some(rowid_col) = btree
                        .columns()
                        .iter()
                        .find(|c| c.is_rowid_alias())
                        .and_then(|c| c.name.as_deref())
                    {
                        if !key_sets
                            .iter()
                            .any(|k| k.len() == 1 && k[0].eq_ignore_ascii_case(rowid_col))
                        {
                            key_sets.push(vec![rowid_col.to_string()]);
                        }
                    }
                    if let InsertBody::Select(sel, _) = &body {
                        let query_sql = sel.to_string();
                        let mut incoming = Vec::new();
                        if let Ok(mut s) = conn.prepare_internal(&query_sql) {
                            while matches!(step_blocking(&mut s), Ok(true)) {
                                if let Some(row) = s.row() {
                                    incoming.push(
                                        (0..row.len())
                                            .map(|i| row.get_value(i).clone())
                                            .collect::<Vec<_>>(),
                                    );
                                }
                            }
                        }
                        for row_vals in incoming {
                            for key_cols in &key_sets {
                                let mut preds = Vec::new();
                                let mut ok = true;
                                for kc in key_cols {
                                    let Some(pos) = target_cols
                                        .iter()
                                        .position(|tc| tc.eq_ignore_ascii_case(kc))
                                    else {
                                        ok = false;
                                        break;
                                    };
                                    let Some(v) = row_vals.get(pos) else {
                                        ok = false;
                                        break;
                                    };
                                    if matches!(v, tc::Value::Null) {
                                        ok = false;
                                        break;
                                    }
                                    preds.push(format!(
                                        "{} = {}",
                                        compat::quoted(kc),
                                        sql_literal(v)
                                    ));
                                }
                                if ok && !preds.is_empty() {
                                    let del_sql = format!(
                                        "DELETE FROM {} WHERE {}",
                                        compat::quoted(&table),
                                        preds.join(" AND ")
                                    );
                                    if let Ok(mut ds) = conn.prepare(&del_sql) {
                                        while let Err(e) = step_blocking(&mut ds) {
                                            if let Some(auto) = auto_guard {
                                                self.finish_unique_guard(auto, false);
                                            }
                                            return Err(self.error_in(e, del_sql.as_bytes()));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if !has_self_insert {
                    return Ok(Some(RecursiveDml {
                        auto_guard,
                        kind: RecursiveDmlKind::ReplaceOnly,
                    }));
                }
                let col_names: Vec<String> = btree
                    .columns()
                    .iter()
                    .filter_map(|c| c.name.clone())
                    .collect();
                let prev_rowids = self.fetch_matching_rowids(&table, None);
                let direct_count = match &body {
                    InsertBody::Select(sel, _) => match &sel.body.select {
                        OneSelect::Values(rows) => rows.len(),
                        OneSelect::Select { .. } => 1,
                    },
                    InsertBody::DefaultValues => 1,
                };
                Ok(Some(RecursiveDml {
                    auto_guard,
                    kind: RecursiveDmlKind::Insert {
                        table,
                        col_names,
                        prev_rowids,
                        direct_count,
                    },
                }))
            }
            Stmt::Delete {
                tbl_name,
                where_clause,
                ..
            } => {
                let table = tbl_name.name.as_str().to_string();
                let Some(obj) = dialect::find(
                    &conn,
                    tbl_name.namespace.as_ref().map(|n| n.as_str()),
                    &table,
                ) else {
                    return Ok(None);
                };
                let Some(btree) = obj.table.as_ref().and_then(|t| t.btree()) else {
                    return Ok(None);
                };
                let has_self_delete = conn.with_schema(obj.id, |s| {
                    s.get_triggers_for_table(tc::NamespaceId::ROOT, &table)
                        .any(|t| {
                            matches!(t.event, TriggerEvent::Delete)
                                && t.commands.iter().any(|c| match c {
                                    TriggerCmd::Delete { tbl_name: tn, .. } => {
                                        tn.as_str().eq_ignore_ascii_case(&table)
                                    }
                                    _ => false,
                                })
                        })
                });
                if !has_self_delete {
                    return Ok(None);
                }
                let auto_guard = self.begin_unique_guard(obj.id == tc::MAIN_DB_ID);
                let col_names: Vec<String> = btree
                    .columns()
                    .iter()
                    .filter_map(|c| c.name.clone())
                    .collect();
                let before_rows = self.fetch_table_rows(&table, &col_names);
                let where_s = where_clause.as_ref().map(std::string::ToString::to_string);
                let direct_ids = self.fetch_matching_rowids(&table, where_s.as_deref());
                Ok(Some(RecursiveDml {
                    auto_guard,
                    kind: RecursiveDmlKind::Delete {
                        table,
                        col_names,
                        before_rows,
                        direct_ids,
                    },
                }))
            }
            _ => Ok(None),
        }
    }

    /// Drives remaining recursive trigger waves after the initial DML ran in Turso
    /// (depth 0 + Turso's depth 1), enforcing SQLite's 1000-level recursion limit.
    fn post_dml_recursive(&self, rec: RecursiveDml, ok: bool) -> Result<(), Failure> {
        const MAX_TRIGGER_DEPTH: usize = 1000;
        let finish = |success: bool| {
            if let Some(auto) = rec.auto_guard {
                self.finish_unique_guard(auto, success);
            }
        };
        if !ok {
            finish(false);
            return Ok(());
        }
        let Some(conn) = self.engine() else {
            finish(true);
            return Ok(());
        };
        use std::collections::VecDeque;
        use turso_core::ast::{TriggerCmd, TriggerEvent};
        let eval_when = |when: &Option<tc::ast::Expr>,
                         qual: &str,
                         rowid: i64,
                         pairs: &[(String, tc::Value)]|
         -> bool {
            let Some(expr) = when else { return true };
            let mut expr = expr.clone();
            substitute_trigger_expr(&mut expr, qual, rowid, pairs);
            let q = format!("SELECT ({expr})");
            let Ok(mut s) = conn.prepare_internal(&q) else {
                return false;
            };
            if matches!(step_blocking(&mut s), Ok(true)) {
                if let Some(v) = s.row().map(|r| r.get_value(0)) {
                    return match v {
                        tc::Value::Null => false,
                        tc::Value::Numeric(Numeric::Integer(i)) => *i != 0,
                        tc::Value::Numeric(Numeric::Float(f)) => f64::from(*f) != 0.0,
                        tc::Value::Text(t) => t.as_str().parse::<f64>().unwrap_or(0.0) != 0.0,
                        tc::Value::Blob(_) => false,
                    };
                }
            }
            false
        };
        let result: Result<(), Failure> = match rec.kind {
            RecursiveDmlKind::ReplaceOnly => Ok(()),
            RecursiveDmlKind::Insert {
                table,
                col_names,
                prev_rowids,
                direct_count,
            } => {
                let triggers: Vec<Arc<tc::schema::Trigger>> = conn.with_schema(0, |s| {
                    s.get_triggers_for_table(tc::NamespaceId::ROOT, &table)
                        .filter(|t| matches!(t.event, TriggerEvent::Insert))
                        .cloned()
                        .collect()
                });
                let after = self.fetch_table_rows(&table, &col_names);
                let mut added: Vec<(i64, Vec<tc::Value>)> = after
                    .into_iter()
                    .filter(|(id, _)| !prev_rowids.contains(id))
                    .collect();
                added.sort_by_key(|(id, _)| *id);
                let mut queue: VecDeque<(i64, Vec<tc::Value>, usize)> = added
                    .into_iter()
                    .skip(direct_count)
                    .map(|(id, vals)| (id, vals, 1))
                    .collect();
                let mut err = None;
                while let Some((rowid, vals, depth)) = queue.pop_front() {
                    if depth >= MAX_TRIGGER_DEPTH {
                        err = Some((
                            SQLITE_ERROR,
                            Some(b"too many levels of trigger recursion".to_vec()),
                        ));
                        break;
                    }
                    let pairs: Vec<(String, tc::Value)> =
                        col_names.iter().cloned().zip(vals.into_iter()).collect();
                    for trig in &triggers {
                        if !eval_when(&trig.when_clause, "new", rowid, &pairs) {
                            continue;
                        }
                        for cmd in &trig.commands {
                            let mut cmd = cmd.clone();
                            substitute_trigger_cmd(&mut cmd, "new", rowid, &pairs);
                            let cmd_sql = cmd.to_string();
                            let before_ids = self.fetch_matching_rowids(&table, None);
                            let run_res = conn.prepare(&cmd_sql).and_then(|mut s| {
                                while step_blocking(&mut s)? {}
                                Ok(())
                            });
                            if let Err(e) = run_res {
                                err = Some(self.error_in(e, cmd_sql.as_bytes()));
                                break;
                            }
                            if matches!(cmd, TriggerCmd::Insert { ref tbl_name, .. } if tbl_name.as_str().eq_ignore_ascii_case(&table))
                            {
                                let after_rows = self.fetch_table_rows(&table, &col_names);
                                let mut newly: Vec<(i64, Vec<tc::Value>)> = after_rows
                                    .into_iter()
                                    .filter(|(id, _)| !before_ids.contains(id))
                                    .collect();
                                newly.sort_by_key(|(id, _)| *id);
                                for (nid, nvals) in newly.into_iter().skip(1) {
                                    queue.push_back((nid, nvals, depth + 2));
                                }
                            }
                        }
                        if err.is_some() {
                            break;
                        }
                    }
                    if err.is_some() {
                        break;
                    }
                }
                err.map_or(Ok(()), Err)
            }
            RecursiveDmlKind::Delete {
                table,
                col_names,
                before_rows,
                direct_ids,
            } => {
                let triggers: Vec<Arc<tc::schema::Trigger>> = conn.with_schema(0, |s| {
                    s.get_triggers_for_table(tc::NamespaceId::ROOT, &table)
                        .filter(|t| matches!(t.event, TriggerEvent::Delete))
                        .cloned()
                        .collect()
                });
                let after_ids = self.fetch_matching_rowids(&table, None);
                let mut queue: VecDeque<(i64, Vec<tc::Value>, usize)> = before_rows
                    .into_iter()
                    .filter(|(id, _)| !after_ids.contains(id) && !direct_ids.contains(id))
                    .map(|(id, vals)| (id, vals, 1))
                    .collect();
                let mut err = None;
                while let Some((rowid, vals, depth)) = queue.pop_front() {
                    if depth >= MAX_TRIGGER_DEPTH {
                        err = Some((
                            SQLITE_ERROR,
                            Some(b"too many levels of trigger recursion".to_vec()),
                        ));
                        break;
                    }
                    let pairs: Vec<(String, tc::Value)> =
                        col_names.iter().cloned().zip(vals.into_iter()).collect();
                    for trig in &triggers {
                        if !eval_when(&trig.when_clause, "old", rowid, &pairs) {
                            continue;
                        }
                        for cmd in &trig.commands {
                            let mut cmd = cmd.clone();
                            substitute_trigger_cmd(&mut cmd, "old", rowid, &pairs);
                            let cmd_sql = cmd.to_string();
                            let before_sub = self.fetch_table_rows(&table, &col_names);
                            let sub_direct = match &cmd {
                                TriggerCmd::Delete {
                                    tbl_name,
                                    where_clause,
                                } if tbl_name.as_str().eq_ignore_ascii_case(&table) => {
                                    let ws =
                                        where_clause.as_ref().map(std::string::ToString::to_string);
                                    Some(self.fetch_matching_rowids(&table, ws.as_deref()))
                                }
                                _ => None,
                            };
                            let run_res = conn.prepare(&cmd_sql).and_then(|mut s| {
                                while step_blocking(&mut s)? {}
                                Ok(())
                            });
                            if let Err(e) = run_res {
                                err = Some(self.error_in(e, cmd_sql.as_bytes()));
                                break;
                            }
                            if let Some(sub_direct) = sub_direct {
                                let after_sub = self.fetch_matching_rowids(&table, None);
                                for (did, dvals) in before_sub {
                                    if !after_sub.contains(&did) && !sub_direct.contains(&did) {
                                        queue.push_back((did, dvals, depth + 2));
                                    }
                                }
                            }
                        }
                        if err.is_some() {
                            break;
                        }
                    }
                    if err.is_some() {
                        break;
                    }
                }
                err.map_or(Ok(()), Err)
            }
        };
        finish(result.is_ok());
        result
    }

    /// `main` says whether the statement it is for writes the main database.
    fn begin_unique_guard(&self, main: bool) -> Option<bool> {
        let auto = self.get_autocommit();
        if !auto {
            self.tell_savepoints(main).ok()?;
        }
        let sql = if auto {
            "BEGIN"
        } else {
            "SAVEPOINT __ferric_unique"
        };
        self.transaction(sql).ok().map(|()| auto)
    }

    fn finish_unique_guard(&self, auto: bool, ok: bool) {
        if auto {
            let _ = self.transaction(if ok { "COMMIT" } else { "ROLLBACK" });
        } else if ok {
            let _ = self.transaction("RELEASE __ferric_unique");
        } else {
            let _ = self.transaction("ROLLBACK TO __ferric_unique");
            let _ = self.transaction("RELEASE __ferric_unique");
        }
    }

    fn writes_readonly_attached(&self, sql: &[u8]) -> bool {
        let ro = self.readonly_attached.borrow();
        if ro.is_empty() {
            return false;
        }
        use turso_core::ast::{Cmd, Stmt};
        let Some(Ok(Cmd::Stmt(stmt))) = turso_parser::parser::Parser::new(sql).next() else {
            return false;
        };
        let target = match &stmt {
            Stmt::Insert { tbl_name, .. }
            | Stmt::Delete { tbl_name, .. }
            | Stmt::CreateTable { tbl_name, .. }
            | Stmt::DropTable { tbl_name, .. } => Some(tbl_name),
            Stmt::Update(u) => Some(&u.tbl_name),
            Stmt::CreateIndex { idx_name, .. } | Stmt::DropIndex { idx_name, .. } => Some(idx_name),
            Stmt::CreateView { view_name, .. } | Stmt::DropView { view_name, .. } => {
                Some(view_name)
            }
            Stmt::CreateTrigger { trigger_name, .. } | Stmt::DropTrigger { trigger_name, .. } => {
                Some(trigger_name)
            }
            Stmt::AlterTable(alter) => Some(&alter.name),
            _ => None,
        };
        let Some(q) = target else {
            return false;
        };
        if let Some(ns) = &q.namespace {
            let ns = unquote(ns.as_str()).to_ascii_lowercase();
            return ro.contains(&ns);
        }
        if let Some(conn) = self.engine() {
            if let Some(found) = dialect::find(&conn, None, &unquote(q.name.as_str())) {
                return ro.contains(&found.database.to_ascii_lowercase());
            }
        }
        false
    }

    /// After a `DROP`: the `TEMP` triggers of a view that is gone go too.
    fn drop_orphans(&self) {
        let Some(conn) = self.engine() else {
            return;
        };
        for name in views::orphans(&conn) {
            let changes = conn.changes();
            let sql = format!("DROP TRIGGER temp.{}", compat::quoted(&name));
            let done = self.run_instead(&sql);
            conn.set_changes(changes);
            if done.is_err() {
                return;
            }
        }
    }

    fn note_attach_or_detach(&self, sql: &[u8]) {
        use turso_core::ast::{Cmd, Stmt};
        if !starts_with_keyword(sql, b"attach") && !starts_with_keyword(sql, b"detach") {
            return;
        }
        let Some(Ok(Cmd::Stmt(stmt))) = turso_parser::parser::Parser::new(sql).next() else {
            return;
        };
        match stmt {
            Stmt::Attach { expr, db_name, .. } => {
                let Some(path) = name_argument(&expr) else {
                    return;
                };
                let Some(alias) = name_argument(&db_name) else {
                    return;
                };
                let ro = resolve_target(&path, SQLITE_OPEN_URI).is_ok_and(|t| t.readonly);
                if ro {
                    let mut set = self.readonly_attached.borrow_mut();
                    set.insert(alias.to_ascii_lowercase());
                    if let Some(plain) = self.rules.attached_as(&alias) {
                        set.insert(plain.to_ascii_lowercase());
                    }
                }
            }
            Stmt::Detach { name } => {
                if let Some(alias) = name_argument(&name) {
                    let mut set = self.readonly_attached.borrow_mut();
                    set.remove(&alias.to_ascii_lowercase());
                    if let Some(plain) = self.rules.attached_as(&alias) {
                        set.remove(&plain.to_ascii_lowercase());
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether a statement may write: not to a database attached with `mode=ro`.
    fn check_access(
        &self,
        sql: &[u8],
        is_readonly_stmt: bool,
    ) -> Result<(), (i32, Option<Vec<u8>>)> {
        let end_tx = is_end_tx(sql);
        self.within.set(!self.get_autocommit());
        if self.met_corrupt.get() && (end_tx || !self.within.get()) {
            self.met_corrupt.set(false);
            if self.within.get() && !starts_with_keyword(sql, b"rollback") {
                let _ = self.transaction("ROLLBACK");
                return Err((SQLITE_CORRUPT, None));
            }
        }
        if self.met_corrupt.get() && !is_readonly_stmt && !starts_with_keyword(sql, b"begin") {
            return Err((SQLITE_CORRUPT, None));
        }
        if !is_readonly_stmt && !end_tx && self.writes_readonly_attached(sql) {
            return Err((SQLITE_READONLY, None));
        }
        Ok(())
    }

    /// Whether other queries are open than the `own` of the caller, or one is
    /// running that has called a function of the application.
    fn is_reading(&self, own: u32) -> bool {
        // Work of this crate's own for a statement is no statement that reads.
        let runs = || self.engine().is_some_and(|c| c.has_active_root_statement());
        self.open.get() > own || (self.rules.running.get() && runs())
    }

    /// The engine's connection when `stmt` is a query that has to join the
    /// transaction of others.
    fn joins(&self, stmt: &tc::Statement, own: u32) -> Option<Arc<tc::Connection>> {
        if !self.is_reading(own) {
            return None;
        }
        // A first step may find that the schema of an attached database is
        // another one, which ends the transaction.
        let query = stmt.get_program().is_readonly()
            && stmt.num_columns() > 0
            && (own > 0 || databases(stmt).all(|(db, _)| db == 0));
        self.engine()
            .filter(|conn| query && conn.get_auto_commit() && conn.get_pager().holds_read_lock())
    }

    /// The first step of `stmt`, `beside` other queries than `own` or not.
    fn first_step(
        &self,
        stmt: &mut tc::Statement,
        beside: bool,
        own: Option<&Rc<Reading>>,
    ) -> Result<bool, LimboError> {
        if !beside {
            return self.stepped(stmt);
        }
        if stmt.get_program().destroys_btree {
            // The engine doesn't count the queries that joined others.
            return Err(LimboError::TableLocked);
        }
        let Some(conn) = self.engine().filter(|conn| conn.get_auto_commit()) else {
            return self.stepped(stmt);
        };
        // A statement of an older schema ends the transaction before it is
        // compiled again. One that is known to be old is compiled first.
        let files = self.files.borrow();
        let version = |db: usize| {
            let file = files.iter().find(|f| f.db == db && db != tc::MAIN_DB_ID);
            let helper = file.map(|f| f.helper.as_ref()).unwrap_or(Some(&conn));
            helper.filter(|_| db == tc::MAIN_DB_ID || file.is_some())
        };
        let old = databases(stmt).any(|(db, cookie)| {
            let now = version(db).map(|conn| conn.read_schema_version());
            now.is_some_and(|now| now.is_ok_and(|now| now != cookie))
        });
        drop(files);
        if old {
            conn.bump_prepare_context_generation();
        }
        let fits = stmt.get_program().is_compatible_with(&conn);
        let compiled = stmt.metrics().reprepares + u64::from(!fits);
        let res = self.stepped(stmt);
        if stmt.metrics().reprepares > compiled && self.kind == DbKind::File {
            self.rules.readings.lose(own);
        }
        res
    }

    /// Keeps the read transaction open as long as a query is, after a
    /// statement that has ended it: a write, or a query without others.
    fn keep_reading(&self, conn: &Arc<tc::Connection>) {
        let pager = conn.get_pager();
        if pager.holds_read_lock() {
            if !conn.has_active_root_statement() {
                end_reading(conn);
            }
            return;
        }
        // Who reads other databases only has no lock on this file.
        let files = self.files.borrow();
        let main = files.iter().find(|f| f.db == tc::MAIN_DB_ID);
        let locked = |f: &Opened| f.id.is_none() || (f.used.get() && f.state.holds(f.hold.get()).0);
        if !self.is_reading(0) || !main.is_none_or(locked) {
            return;
        }
        let _preparing = dialect::preparing(conn);
        let moved = pager.wal_backfill_frame();
        let kept = keep_pages(conn);
        let state = pager.wal_pos();
        // It has a row also when there is no table: a statement without one
        // ends, and the transaction with it.
        if let Ok(mut stmt) = conn.prepare("SELECT EXISTS(SELECT 1 FROM sqlite_schema)") {
            let _ = step_blocking(&mut stmt);
            let _joined = Joined::to(conn.clone());
            drop(stmt);
        }
        let same = pager.wal_pos() == state && pager.wal_backfill_frame() == moved;
        if !kept || !same || !pager.holds_read_lock() {
            self.rules.readings.lose(None);
        }
    }

    /// Whether each database is a file that this connection has no lock on:
    /// [`Self::settle`] has nothing to give up then.
    fn holds_nothing(&self) -> bool {
        let rests = |f: &Opened| f.id.is_some() && !f.state.holds(f.hold.get()).0;
        self.shared.is_none() && self.files.borrow().iter().all(rests)
    }

    /// Gives up what no transaction and no statement needs any more of the
    /// locks on the files.
    fn settle(&self) {
        if let Some(name) = &self.shared {
            if self.engine().is_none_or(|c| c.get_auto_commit()) {
                clear_shared_exclusive(name, std::ptr::from_ref(self) as usize);
            }
        }
        if let Some(conn) = self.engine() {
            if conn.get_auto_commit() {
                self.savepoints.borrow_mut().clear();
                self.within.set(false);
                self.keep_reading(&conn);
            }
            self.lay_main_aside(&conn);
            let runs = conn.has_active_root_statement() || self.open.get() > 0;
            for file in self.files.borrow().iter() {
                file.state.cover(false);
                file.settle(&conn, runs);
            }
        }
    }

    /// Makes the engine connection forget what it knows of the file.
    fn read_again(file: &Opened, conn: &Arc<tc::Connection>) -> Result<(), Refusal> {
        let failed = |e: LimboError| Refusal::Engine(Box::new(e));
        let state = &file.state;
        if file.helper.is_none() && untouched(conn) {
            // The engine reads the schema when no transaction is open. This one
            // may as well begin now.
            run(conn, "COMMIT").map_err(failed)?;
            let read = Self::read_again(file, conn);
            return run(conn, "BEGIN").map_err(failed).and(read);
        }
        if file.helper.is_some() {
            // Not when it is about to be attached.
            if let Ok(pager) = conn.get_pager_from_database_index(&file.db) {
                pager.clear_page_cache(false);
                pager.set_schema_cookie(None);
            }
        }
        // The one whose main database the file is. It leaves the schema it
        // reads where that of an attached database is looked up.
        let conn = file.helper.as_ref().unwrap_or(conn);
        let connect = || {
            let role = tc::ConnectOpts::new(tc::SessionRole::Superuser);
            conn.db.connect(role).map_err(failed)
        };
        // One that reads another database now does neither empty the log nor
        // read the schema.
        let busy = conn.has_active_root_statement();
        let other = (busy || !conn.get_auto_commit()).then(connect);
        let other = other.transpose()?.map(Helper);
        if state.log_is_stale() {
            // Nobody of this process reads: the log only has pages of the file
            // there was.
            checkpoint_truncate(other.as_ref().map_or(conn, |other| &other.0));
            if state.log_is_stale() {
                return Err(Refusal::Lock(LockError::Busy));
            }
        }
        let pager = conn.get_pager();
        if let Some(size) = state.page_size().filter(|_| !pager.db_initialized()) {
            // The file was empty when the engine opened it, and somebody else
            // made the database. The engine takes note of that by beginning
            // to make it.
            if !conn.get_auto_commit() {
                return Err(Refusal::Lock(LockError::Busy));
            }
            let same_size = format!("PRAGMA page_size={size}");
            for sql in [same_size.as_str(), "BEGIN IMMEDIATE", "ROLLBACK"] {
                run(conn, sql).map_err(failed)?;
            }
            state.made_by_another();
        }
        pager.clear_page_cache(false);
        pager.set_schema_cookie(None);
        let Some(other) = other else {
            return conn.maybe_reparse_schema().map_err(failed);
        };
        // After a BEGIN too, the engine takes it over from another connection.
        let read = other.0.maybe_reparse_schema().map_err(failed);
        drop(other);
        conn.maybe_update_schema();
        read
    }

    fn settled(&self) -> Settled<'_> {
        let files = self.files.borrow();
        let held = files
            .iter()
            .enumerate()
            .filter(|(_, f)| f.state.holds(f.hold.get()).0)
            .fold(0, |held, (i, _)| held | (1 << i));
        Settled { conn: self, held }
    }

    /// Gives up the locks that were taken since those of the bits `held` were
    /// there and that no transaction needs.
    fn settle_but(&self, held: u32) {
        if let Some(conn) = self.engine() {
            for (i, file) in self.files.borrow().iter().enumerate() {
                if (held >> i) & 1 == 0 {
                    file.settle(&conn, false);
                }
            }
        }
    }

    /// The result code and message of an engine error of `sql`.
    fn told(&self, err: LimboError, sql: &str) -> (i32, Vec<u8>) {
        with_text(self.error_in(err, sql.as_bytes()))
    }

    /// The file name or the name of an `ATTACH` statement (`codeAttach()`):
    /// a bare name stands for itself. `None` for NULL.
    fn attach_argument(
        &self,
        conn: &Arc<tc::Connection>,
        expr: &turso_core::ast::Expr,
    ) -> Result<Option<String>, (i32, Vec<u8>)> {
        use turso_core::ast::Expr;
        if let Expr::Id(n) | Expr::Name(n) = expr {
            return Ok(Some(unquote(n.as_str())));
        }
        if let Some(text) = name_argument(expr) {
            return Ok(Some(text));
        }
        let value = self.value_of(conn, expr)?;
        Ok(match value {
            tc::Value::Null => None,
            value => Some(value.to_string()),
        })
    }

    /// The value of `expr`, which names no column.
    fn value_of(
        &self,
        conn: &Arc<tc::Connection>,
        expr: &turso_core::ast::Expr,
    ) -> Result<tc::Value, (i32, Vec<u8>)> {
        let sql = format!("SELECT {expr}");
        let value = || -> Result<tc::Value, LimboError> {
            let mut stmt = conn.prepare(&sql)?;
            let row = step_blocking(&mut stmt)?;
            let value = stmt.row().filter(|_| row).map(|r| r.get_value(0));
            Ok(value.cloned().unwrap_or(tc::Value::Null))
        };
        value().map_err(|e| self.told(e, &sql))
    }

    /// Runs `stmt`, prepared from `sql`, if it is about files and not about what
    /// is in them; it `opens` one. False when the engine runs it.
    fn run_on_file(
        &self,
        stmt: &tc::Statement,
        sql: &[u8],
        opens: Option<&Opening>,
    ) -> Result<bool, (i32, Vec<u8>)> {
        let first = skip_space(sql);
        let done = if let Some(opens) = opens {
            match opens.with {
                Opens::Attached => self.attach(stmt, opens),
                Opens::VacuumInto => self.vacuum_into(stmt),
            }
        } else if starts_with_keyword(first, b"vacuum") {
            self.prepare_vacuum(sql).map_err(with_text)
        } else if starts_with_keyword(first, b"detach") {
            self.detach(first).map(|()| false)
        } else if is_checkpoint(first) {
            self.wal_checkpoint(first).map(|_| true)
        } else {
            Ok(false)
        };
        if done.is_err() {
            // The files may have been read for it by now.
            self.settle();
        }
        done
    }

    /// What the statement prepared last opens a file with, if it does.
    fn opens(&self) -> Option<Opening> {
        let asked_in = self.asked_in.take();
        let with = self.rules.names_file.get()?;
        Some(Opening { with, asked_in })
    }

    /// The `ATTACH` or `VACUUM INTO` that `stmt` is, with the values of its
    /// parameters. The engine read it as one, so what cannot be read here is
    /// refused.
    fn opening(stmt: &tc::Statement) -> Result<turso_core::ast::Stmt, (i32, Vec<u8>)> {
        let sql = turso_sqlite::expanded_sql(stmt);
        match turso_parser::parser::Parser::new(sql.as_bytes()).next() {
            Some(Ok(turso_core::ast::Cmd::Stmt(stmt))) => Ok(stmt),
            _ => Err((SQLITE_AUTH, errstr(SQLITE_AUTH))),
        }
    }

    /// Runs `sql` in place of a statement that has no rows.
    fn run_instead(&self, sql: &str) -> Result<(), (i32, Vec<u8>)> {
        let Some(conn) = self.engine() else {
            return Ok(());
        };
        let mut stmt = conn.prepare(sql).map_err(|e| self.told(e, sql))?;
        self.ready(&stmt, sql.as_bytes())?;
        while self.stepped(&mut stmt).map_err(|e| self.told(e, sql))? {}
        Ok(())
    }

    /// Runs `stmt`, a `VACUUM INTO` (`sqlite3RunVacuum()`). `SQLite`
    /// attaches the file, for which it asks the authorizer. The engine would
    /// look for it in the directory of the process and leave an empty log
    /// beside it.
    fn vacuum_into(&self, stmt: &tc::Statement) -> Result<bool, (i32, Vec<u8>)> {
        use turso_core::ast::{Expr, Stmt};
        let Some(conn) = self.engine() else {
            return Ok(false);
        };
        let Stmt::Vacuum {
            name,
            into: Some(into),
        } = Self::opening(stmt)?
        else {
            return Err((SQLITE_AUTH, errstr(SQLITE_AUTH)));
        };
        let refuse = |why: String| Err((SQLITE_ERROR, why.into_bytes()));
        let schema = name.map_or_else(|| "main".to_string(), |n| unquote(n.as_str()));
        if !conn.get_auto_commit() {
            return refuse("cannot VACUUM from within a transaction".to_string());
        }
        let file = match &*into {
            Expr::Id(n) | Expr::Name(n) => unquote(n.as_str()),
            expr => match self.value_of(&conn, expr)? {
                tc::Value::Text(text) => text.to_string(),
                _ => return refuse("non-text filename".to_string()),
            },
        };
        let file = c_string(file);
        let flags = (self.flags & !SQLITE_OPEN_READONLY) | SQLITE_OPEN_CREATE | SQLITE_OPEN_URI;
        let mut target = resolve_target(&file, flags).map_err(|e| (SQLITE_ERROR, e.message))?;
        let auth = self.authorizer.borrow().clone();
        let asked = [Some(file.as_bytes()), None, None, None];
        if auth.is_some_and(|a| a.authorize(SQLITE_ATTACH, asked) != SQLITE_OK) {
            return Err((SQLITE_AUTH, errstr(SQLITE_AUTH)));
        }
        if target.memory || target.path.is_empty() {
            // Nobody sees the copy.
            return Ok(true);
        }
        let mut start = Vec::new();
        let file_there = std::fs::File::open(&target.path);
        if file_there.is_ok_and(|f| f.take(16).read_to_end(&mut start).is_ok_and(|n| n > 0)) {
            if start != crate::disk::DB_MAGIC {
                return Err((SQLITE_NOTADB, errstr(SQLITE_NOTADB)));
            }
            return refuse("output file already exists".to_string());
        }
        // Not a file the engine would be the first to miss.
        if prepare_file(&mut target).is_err() || !Path::new(&target.path).exists() {
            let why = format!("unable to open database: {file}");
            return Err((SQLITE_CANTOPEN, why.into_bytes()));
        }
        let log = sibling(Path::new(&target.path), "-wal");
        if log.is_symlink() {
            // The engine would write where it leads to.
            return Err((SQLITE_CANTOPEN, errstr(SQLITE_CANTOPEN)));
        }
        let ours = !log.exists();
        let run = || -> Result<(), (i32, Vec<u8>)> {
            let path = target.path.replace('\'', "''");
            let sql = format!("VACUUM {} INTO '{path}'", compat::quoted(&schema));
            let _copying = views::Copying::new(&self.rules, &schema);
            let mut stmt = conn.prepare(&sql).map_err(|e| self.told(e, &sql))?;
            self.ready(&stmt, sql.as_bytes())?;
            while self.stepped(&mut stmt).map_err(|e| self.told(e, &sql))? {}
            Ok(())
        };
        let ran = run();
        let left = std::fs::metadata(&log).is_ok_and(|m| m.len() > 0);
        if ours && !left {
            let _ = std::fs::remove_file(log);
        }
        self.settle();
        ran?;
        if !left {
            let done = disk::finish_copy(Path::new(&target.path));
            done.map_err(|_| (SQLITE_IOERR, errstr(SQLITE_IOERR)))?;
        }
        Ok(true)
    }

    /// Runs `stmt`, an `ATTACH` (`attachFunc()`). The engine finds an open database by its file, so
    /// the file is opened as [`Connection::open`] does before, and is read
    /// and written the same way. False when it is no file: the engine runs
    /// the statement then.
    fn attach(&self, stmt: &tc::Statement, opens: &Opening) -> Result<bool, (i32, Vec<u8>)> {
        use turso_core::ast::Stmt;
        const MOST: usize = 10;
        let Some(conn) = self.engine() else {
            return Ok(false);
        };
        let not_authorized = || (SQLITE_AUTH, b"not authorized".to_vec());
        let Stmt::Attach { expr, db_name, .. } = Self::opening(stmt)? else {
            return Err(not_authorized());
        };
        let written = name_argument(&expr).is_some();
        let file = c_string(self.attach_argument(&conn, &expr)?.unwrap_or_default());
        let name = c_string(self.attach_argument(&conn, &db_name)?.unwrap_or_default());
        // The library is built with `SQLITE_USE_URI`: whatever opened the
        // connection, the name may be a URI.
        let flags = self.flags | SQLITE_OPEN_URI;
        let mut target = resolve_target(&file, flags).map_err(|e| (SQLITE_ERROR, e.message))?;
        // The authorizer was asked about the name as written. In another
        // directory that is another file.
        let auth = self.authorizer.borrow().clone();
        if written && opens.asked_in.as_ref() != Some(&current_dir()) {
            let asked = [Some(file.as_bytes()), None, None, None];
            if auth.is_some_and(|a| a.authorize(SQLITE_ATTACH, asked) != SQLITE_OK) {
                return Err(not_authorized());
            }
        }
        if target.memory || target.path.is_empty() {
            // As it was read here: the engine would do that once more.
            let file = match (&target.shared, target.memory) {
                (Some(_), _) => file.as_str(),
                (None, true) => ":memory:",
                _ => "",
            };
            let (file, name) = (file.replace('\'', "''"), compat::quoted(&name));
            self.run_instead(&format!("ATTACH '{file}' AS {name}"))?;
            return Ok(true);
        }
        let refuse = |why: String| Err((SQLITE_ERROR, why.into_bytes()));
        let names = conn.list_attached_databases();
        let temp = |n: &&String| n.eq_ignore_ascii_case("temp");
        if names.iter().filter(|n| !temp(n)).count() >= MOST {
            return refuse(format!("too many attached databases - max {MOST}"));
        }
        if conn.get_database_id_by_name(&name).is_ok() {
            return refuse(format!("database {name} is already in use"));
        }
        let cannot = || {
            let why = format!("unable to open database: {file}");
            (SQLITE_CANTOPEN, why.into_bytes())
        };
        // The schemas that no statement has read yet are read first.
        if let Some(why) = self.look(true) {
            return Err(why);
        }
        prepare_file(&mut target).map_err(|_| cannot())?;
        let id = file_id(&target.path).ok_or_else(cannot)?;
        // The engine attaches a file to a database in memory by its name.
        let shared = self.kind == DbKind::Memory;
        let opened = open_database(&target, Some(id), shared, None);
        let (helper, state, seen) = opened.map_err(|e| match e.code {
            SQLITE_CANTOPEN => cannot(),
            _ => (e.code, e.message),
        })?;
        let Some(state) = state else {
            return Err(cannot());
        };
        let mut opened = Opened {
            db: usize::MAX,
            name,
            id: Some(id),
            own: Arc::new(AtomicU64::new(state.changes_before())),
            in_wal: Cell::new(false),
            state,
            hold: Cell::new(Hold::default()),
            seen: Cell::new(seen),
            fresh: Cell::new(false),
            loose: Cell::new(false),
            used: Cell::new(false),
            readonly: target.readonly,
            journal: Cell::new(JOURNAL_DELETE),
            helper: Some(helper),
        };
        let attached = self
            .take(&opened, Need::Read)
            .and_then(|()| self.attach_opened(&conn, &target.path, &opened.name, &opened.state));
        match attached {
            Ok(db) => {
                opened.db = db;
                opened.used.set(false);
                self.files.borrow_mut().push(opened);
                self.settle();
                Ok(true)
            }
            Err(e) => {
                Self::close_file(opened);
                Err(e)
            }
        }
    }

    /// Has the engine attach the database it has open for the file at `path`,
    /// whose state is `state`; its number.
    fn attach_opened(
        &self,
        conn: &Arc<tc::Connection>,
        path: &str,
        name: &str,
        state: &FileState,
    ) -> Result<usize, (i32, Vec<u8>)> {
        let _attached = Attached::new(state.number());
        // The engine first looks for a database by the file that has the name.
        // That may be the one it had before the file got a new one
        // ([`FileState::renewed`]), or the one a database in memory has attached:
        // no file has this name.
        let id = file_id(path);
        let known = state.is_shared() || open_files().iter().any(|o| Some(o.id) == id);
        let number = state.number().filter(|_| known);
        let nameless = number.map(|n| format!("{path}/{n}"));
        let path = nameless.as_deref().unwrap_or(path);
        // No URI any more.
        let here = if path.starts_with("file:") { "./" } else { "" };
        let path = path.replace('\'', "''");
        let sql = format!("ATTACH '{here}{path}' AS {}", compat::quoted(name));
        let mut stmt = conn.prepare(&sql).map_err(|e| self.told(e, &sql))?;
        self.ready(&stmt, sql.as_bytes())?;
        while step_blocking(&mut stmt).map_err(|e| self.told(e, &sql))? {}
        let engines = self.rules.attached_as(name);
        let id = conn.get_database_id_by_name(engines.as_deref().unwrap_or(name));
        id.map_err(|e| self.told(e, &sql))
    }

    /// Whether the `DETACH` that `sql` is can be done: not while a transaction or
    /// a query uses the database (`detachFunc()`).
    fn detach(&self, sql: &[u8]) -> Result<(), (i32, Vec<u8>)> {
        use turso_core::ast::{Cmd, Stmt};
        let read = turso_parser::parser::Parser::new(sql).next();
        let Some(Ok(Cmd::Stmt(Stmt::Detach { name }))) = read else {
            return Ok(());
        };
        let name = name_argument(&name).unwrap_or_default();
        let files = self.files.borrow();
        let mut attached = files.iter().filter(|f| f.db != tc::MAIN_DB_ID);
        match attached.find(|f| f.name.eq_ignore_ascii_case(&name)) {
            Some(file) if file.used.get() => {
                let why = format!("database {name} is locked");
                Err((SQLITE_ERROR, why.into_bytes()))
            }
            _ => Ok(()),
        }
    }

    /// Closes the files of the databases a `DETACH` took away.
    fn detached(&self) {
        let Some(conn) = self.engine() else {
            return;
        };
        let files = self.files.take();
        let there = |f: &Opened| conn.get_pager_from_database_index(&f.db).is_ok();
        let (kept, gone): (Vec<_>, Vec<_>) = files.into_iter().partition(there);
        self.files.replace(kept);
        gone.into_iter().for_each(Self::close_file);
    }

    fn close_file(mut file: Opened) {
        let mut open = open_files();
        file.let_go(true);
        file.leave(&mut open);
    }

    /// Corrects `changes()` after an UPDATE of an R*Tree table.
    fn count_moved(&self, running: Option<&Running>) {
        if let (Some(moved), Some(conn)) = (running.and_then(Running::changes), self.engine()) {
            conn.set_changes(moved);
        }
    }

    /// Prepares `sql` on the engine connection, past the authorizer (the
    /// statement standing for a `journal_mode` pragma).
    fn prepare_internal(&self, sql: &str) -> Result<tc::Statement, i32> {
        let Some(conn) = self.engine() else {
            return Err(SQLITE_MISUSE);
        };
        let _busy = BusyGuard::new(&self.busy);
        let _preparing = dialect::preparing(&conn);
        panics::call(|| nothing::prepare(&conn, sql))
            .and_then(|stmt| nothing::only_reads(&conn, &self.rules, sql.as_bytes(), stmt))
            .map_err(|e| self.fail(e))
    }

    /// The engine connection (`None` once closed).
    fn engine(&self) -> Option<Arc<tc::Connection>> {
        self.conn.borrow().clone()
    }

    /// Runs `f`, which has the engine do something for this connection. A
    /// panic in it ([`panics`]) becomes the connection's error, and leaves no
    /// transaction that `f` began.
    fn caught<R>(&self, f: impl FnOnce() -> R) -> Result<R, i32> {
        let alone = self.get_autocommit();
        panics::caught(f).map_err(|fault| {
            if alone && !self.get_autocommit() {
                let _ = panics::caught(|| self.transaction("ROLLBACK"));
            }
            self.fail(fault)
        })
    }

    /// Records the last error (`sqlite3Error` / `sqlite3ErrorWithMsg`).
    fn set_error(&self, code: i32, message: Option<Vec<u8>>) {
        *self.last.borrow_mut() = LastError { code, message };
    }

    /// Records an engine error and returns its result code.
    fn fail(&self, err: LimboError) -> i32 {
        let (code, message) = self.error_state(err);
        self.set_error(code, message);
        code
    }

    /// [`Self::fail`] for the statement at the start of `sql`: the error in
    /// `SQLite`'s words ([`messages`]).
    fn fail_in(&self, err: LimboError, sql: &[u8]) -> i32 {
        let (code, message) = self.error_in(err, sql);
        self.set_error(code, message);
        code
    }

    fn error_in(&self, err: LimboError, sql: &[u8]) -> (i32, Option<Vec<u8>>) {
        let damage = matches!(&err, LimboError::Corrupt(m) if panics::is_damage(m));
        let (mut code, message) = self.error_state(err);
        if damage && self.within.get() {
            self.met_corrupt.set(true);
            if self.get_autocommit() {
                // The engine gave the transaction up. SQLite leaves it open:
                // what the application writes next must not be committed by
                // itself.
                let _ = self.transaction("BEGIN");
            }
        }
        let Some(message) = message else {
            return (code, None);
        };
        let Ok(mut text) = String::from_utf8(message) else {
            return (code, None);
        };
        if text.starts_with("foreign key mismatch - ") {
            // The engine has it for a broken constraint.
            code = SQLITE_ERROR;
        }
        if text.starts_with("no such savepoint: ") {
            // The engine has the name in small letters.
            if let Some(name) = last_name(sql) {
                text = format!("no such savepoint: {name}");
            }
        }
        let sql = String::from_utf8_lossy(sql);
        // The engine refuses a trigger that writes to any virtual table.
        let unsafe_use = text.strip_prefix("unsafe use of virtual table \"");
        let table = unsafe_use.and_then(|rest| rest.strip_suffix('"'));
        let table = table.filter(|name| self.rules.has_index_of_sqlite(None, name));
        if let Some(meta) = table.and_then(|name| self.rules.vtab_meta(None, name)) {
            text = crate::vtabs::only_read(&meta);
        }
        if let Some(own) = messages::of_sqlite(&text, &sql, self.engine().as_ref()) {
            text = own;
        }
        if self.rules.has_plain_names() {
            text = self.rules.given_names(&text);
        }
        if text.contains('\0') {
            text = views::given_names(&text);
        }
        (code, Some(text.into_bytes()))
    }

    /// [`error_state`] on this connection: a lock conflict on a shared
    /// in-memory database is `SQLITE_LOCKED`, as in `SQLite`'s shared cache.
    fn error_state(&self, err: LimboError) -> (i32, Option<Vec<u8>>) {
        // Each is asked, so that none tells of it to the next statement.
        let mut failures: Vec<_> = {
            let files = self.files.borrow();
            files.iter().filter_map(|f| f.state.failure()).collect()
        };
        if !failures.is_empty() {
            let (code, message) = refused(failures.swap_remove(0));
            return (code, Some(message));
        }
        let (code, mut message) = error_state(err);
        // The engine finds no function where one with this name takes
        // another number of arguments.
        if let Some(name) = message
            .as_deref()
            .and_then(|m| m.strip_prefix(b"no such function: "))
            .map(text_of)
            .filter(|name| {
                self.rules
                    .functions
                    .borrow()
                    .contains_key(&name.to_ascii_lowercase())
            })
        {
            message = Some(format!("wrong number of arguments to function {name}()").into_bytes());
        }
        if let Some(name) = &self.shared {
            if code & 0xff == SQLITE_BUSY {
                let msg = shared_exclusive_held_by_other(name, std::ptr::from_ref(self) as usize)
                    .then(|| b"database schema is locked: main".to_vec());
                return (SQLITE_LOCKED, msg);
            }
        }
        (code, message)
    }

    /// `sqlite3_close()` (fails with `SQLITE_BUSY` while statements or blobs
    /// are unfinalized). On success the handle becomes closed.
    pub fn close(&self) -> i32 {
        if self.conn.borrow().is_none() {
            return SQLITE_OK;
        }
        if self.busy.get() > 0 {
            return SQLITE_BUSY;
        }
        if self.live.get() > 0 {
            self.set_error(
                SQLITE_BUSY,
                Some(
                    b"unable to close due to unfinalized statements or unfinished backups".to_vec(),
                ),
            );
            return SQLITE_BUSY;
        }
        self.shut();
        SQLITE_OK
    }

    /// Closes the engine connection and removes a private database file.
    /// The file has every transaction already.
    fn shut(&self) {
        let programs = self.programs.take();
        if let Some(conn) = self.engine().filter(|_| self.is_plain()) {
            programs.leave(&conn, self.settings(&conn));
        }
        if let Some(name) = &self.shared {
            clear_shared_exclusive(name, std::ptr::from_ref(self) as usize);
        }
        if let Some(conn) = self.conn.borrow_mut().take() {
            crate::rtree::closed(&conn);
            let alive = engine_tls_alive();
            let mut files = self.files.take();
            let named = files.iter().any(|f| f.id.is_some());
            let mut open = named.then(open_files);
            if alive {
                close_engine(&conn);
            }
            for file in &mut files {
                file.let_go(alive);
            }
            if alive {
                drop(conn);
            } else {
                std::mem::forget(conn);
            }
            if let Some(open) = &mut open {
                for file in &files {
                    file.leave(open);
                }
            }
        }
        if let Some(p) = &self.temp_path {
            let _ = std::fs::remove_file(p);
        }
    }

    /// `sqlite3_errcode()` (or `sqlite3_errcode(NULL)` once closed).
    pub fn errcode(&self) -> i32 {
        if self.conn.borrow().is_none() {
            return errcode_null();
        }
        let code = self.last.borrow().code;
        if self.extended.get() {
            code
        } else {
            code & 0xff
        }
    }

    /// `sqlite3_extended_errcode()`.
    pub fn extended_errcode(&self) -> i32 {
        if self.conn.borrow().is_none() {
            return errcode_null();
        }
        self.last.borrow().code
    }

    /// `sqlite3_errmsg()`.
    pub fn errmsg(&self) -> Vec<u8> {
        if self.conn.borrow().is_none() {
            return errmsg_null();
        }
        let last = self.last.borrow();
        match &last.message {
            Some(m) if last.code != SQLITE_OK => m.clone(),
            _ => errstr(last.code),
        }
    }

    /// Runs `stmt`, whose text is `text`, to its end, or what stands for it.
    fn run_through(
        &self,
        stmt: &mut tc::Statement,
        text: &[u8],
        beside: bool,
    ) -> Result<bool, Failure> {
        if let Some(freed) = self.exec_incremental_vacuum(text) {
            return freed.map(|_| false);
        }
        let done = self.beside_queries(stmt);
        let done = done.map(|done| done.map(|_| false));
        let done = done.unwrap_or_else(|| {
            self.beside_rollback(text, || {
                let _open = self.rules.readings.runs(stmt);
                let mut more = self.first_step(stmt, beside, None)?;
                while more {
                    more = self.stepped_on(stmt, false)?;
                }
                Ok(false)
            })
        });
        done.map_err(|e| self.error_in(e, text))
    }

    /// `sqlite3_exec(db, sql, NULL, NULL, &errmsg)`; on failure returns the
    /// result code and the error text (`None` when there was none).
    pub fn exec(&self, sql: &[u8]) -> Result<(), (i32, Option<Vec<u8>>)> {
        self.caught(|| self.run_all(sql))
            .unwrap_or_else(|rc| Err((rc, Some(self.errmsg()))))
    }

    #[allow(clippy::too_many_lines)]
    fn run_all(&self, sql: &[u8]) -> Result<(), (i32, Option<Vec<u8>>)> {
        if self.conn.borrow().is_none() {
            return Err((SQLITE_MISUSE, None));
        }
        let _busy = BusyGuard::new(&self.busy);
        let next = Cell::new(until_nul(sql));
        self.following(|| self.exec_from(&next))
    }

    /// Runs the statements from `next` on, which is the one that failed when
    /// one does.
    #[allow(clippy::too_many_lines)]
    fn exec_from(&self, next: &Cell<&[u8]>) -> Result<(), Failure> {
        self.set_error(SQLITE_OK, None);
        let mut rest = next.get();
        let mut tries = 0;
        while !rest.is_empty() {
            next.set(rest);
            rest = &rest[compat::empty_statements(rest)..];
            let given = rest;
            let (stmt, used) = match self.prepare_engine(rest) {
                Ok(v) => v,
                Err(rc) => return Err((rc, Some(self.errmsg()))),
            };
            let _preparing = self.engine().as_ref().map(dialect::preparing);
            let opens = self.opens();
            let text = &rest[..used];
            let exclusive = stmt.is_some() && is_begin_exclusive(text);
            let as_written = self.as_written.get();
            let runs = stmt.as_ref().filter(|_| as_written);
            let pragma = runs.and_then(|_| self.journal_pragma(text));
            let makes = nothing::makes_or_drops(text);
            let change = runs
                .filter(|stmt| !(makes && nothing::is(stmt)))
                .and_then(|_| self.schema_change(text));
            if stmt.is_some() && opens_temp(&rest[..used]) {
                self.temp_open.set(true);
            }
            rest = &rest[used..];
            let Some(mut stmt) = stmt else {
                continue;
            };
            if let Some(p) = pragma {
                drop(stmt);
                if let Err((rc, msg)) = self.journal_mode(&p) {
                    self.set_error(rc, Some(msg.clone()));
                    return Err((rc, Some(msg)));
                }
                while rest.first().is_some_and(u8::is_ascii_whitespace) {
                    rest = &rest[1..];
                }
                continue;
            }
            let begun = if as_written {
                self.run_on_file(&stmt, text, opens.as_ref())
                    .and_then(|ran| Ok(ran || self.savepoint(&mut stmt, text)?))
                    .and_then(|ran| {
                        let beside = self.is_reading(0);
                        Ok(ran || self.exec_vtab_ddl(text, beside).map_err(with_text)?)
                    })
            } else {
                Ok(false)
            };
            let begun = begun.and_then(|ran| {
                if ran {
                    return Ok((true, None));
                }
                let begun = self.begin_change(change.as_ref(), &stmt, text)?;
                Ok((false, begun))
            });
            let (ran, begun) = match begun {
                Ok(begun) => begun,
                Err((rc, msg)) => {
                    self.set_error(rc, Some(msg.clone()));
                    return Err((rc, Some(msg)));
                }
            };
            let rec_dml = match self.pre_dml_recursive(text) {
                Ok(r) => r,
                Err((rc, msg)) => {
                    drop(stmt);
                    if let (Some(change), Some(begun)) = (&change, begun) {
                        let _ = self.end_change(change, &begun, Err((rc, msg.clone())));
                    }
                    self.set_error(rc, msg);
                    return Err((rc, Some(self.errmsg())));
                }
            };
            if let Err((rc, msg)) = self.check_access(text, stmt.get_program().is_readonly()) {
                drop(stmt);
                if let Some(r) = rec_dml {
                    let _ = self.post_dml_recursive(r, false);
                }
                if let (Some(change), Some(begun)) = (&change, begun) {
                    let _ = self.end_change(change, &begun, Err((rc, msg.clone())));
                }
                self.set_error(rc, msg);
                return Err((rc, Some(self.errmsg())));
            }
            self.rules.clear_distinct_seen();
            let beside = self.is_reading(0);
            let joined = self.joins(&stmt, 0).map(Joined::to);
            let outer = self.rules.running.replace(true);
            let returned = self.rules.returned_count.get();
            let running = crate::rtree::any().then(|| Running::new(conflict_of(text)));
            let mut done = if ran {
                Ok(false)
            } else {
                self.run_through(&mut stmt, text, beside)
            };
            drop(joined);
            self.rules.running.set(outer);
            self.rules.copying.set(false);
            self.returned_since(returned);
            if let Some(name) = collations::missed() {
                let _ = stmt.reset();
                done = Err(self.error_in(collations::unknown(&name), text));
            }
            let nothing = makes && nothing::is(&stmt);
            let stale = makes && done.is_ok() && nothing::is_stale(&stmt);
            if done.is_ok() {
                self.count_moved(running.as_ref());
                self.note_attach_or_detach(text);
            }
            drop(stmt);
            if let Some(r) = rec_dml {
                if let Err(err) = self.post_dml_recursive(r, done.is_ok()) {
                    done = Err(err);
                }
            }
            if let (Some(change), Some(begun)) = (&change, begun) {
                done = self.end_change(change, &begun, done);
            }
            if stale && tries < nothing::MOST_TRIES {
                self.settle();
                tries += 1;
                rest = given;
                continue;
            }
            tries = 0;
            if stale {
                done = Err((SQLITE_SCHEMA, None));
            }
            if done.is_ok() && makes && !nothing {
                self.sync_vtab_shadow(text);
            }
            if done.is_ok() && !nothing {
                self.maybe_auto_vacuum(text);
            }
            if let Err((rc, message)) = done {
                // Some of its rows may be committed (`OR FAIL`).
                self.settle();
                self.set_error(rc, message);
                self.settle();
                return Err((rc, Some(self.errmsg())));
            }
            if exclusive {
                if let Some(name) = &self.shared {
                    if !self.get_autocommit() {
                        set_shared_exclusive(name, std::ptr::from_ref(self) as usize);
                    }
                }
            }
            self.settle();
            if starts_with_keyword(skip_space(text), b"detach") {
                self.detached();
            }
            while rest.first().is_some_and(u8::is_ascii_whitespace) {
                rest = &rest[1..];
            }
        }
        self.set_error(SQLITE_OK, None);
        Ok(())
    }

    /// Looks at the files before a statement is prepared, so that the engine
    /// knows the schema. If it `reads` it, the result code and message of a
    /// file whose schema cannot be read: one that is locked and was not read
    /// before, or that is no database.
    fn look(&self, reads: bool) -> Option<(i32, Vec<u8>)> {
        for file in self.files.borrow().iter() {
            let need = if file.fresh.get() && reads {
                Need::Read
            } else {
                Need::Look
            };
            let used = file.used.get();
            let taken = self.take(file, need);
            file.used.set(used);
            match taken {
                Ok(()) if need == Need::Read => {
                    file.fresh.set(false);
                    let before = file.state.changes_before();
                    file.own.store(before, Ordering::Relaxed);
                }
                Err((code, message)) if reads && (code != SQLITE_BUSY || need == Need::Read) => {
                    return Some((code, message));
                }
                _ => {}
            }
        }
        None
    }

    /// [`Self::look`], before `sql` is prepared. What begins, divides or ends
    /// a transaction has no use for the schema.
    fn look_for(&self, sql: &[u8]) -> Option<(i32, Vec<u8>)> {
        if is_transaction(sql) {
            return None;
        }
        self.look(!is_setting(sql))
    }

    /// What stands for a statement on `sqlite_schema` that
    /// [`Self::begin_change`] runs: it does nothing.
    fn beside_schema(&self, sql: &[u8]) -> Option<(Instead, usize)> {
        let deleted = compat::schema_delete(self, sql).map(|(_, used)| used);
        let used = deleted.or_else(|| compat::schema_write(self, sql))?;
        Some((Instead::Sql(compat::NOTHING.to_string()), used))
    }

    /// Notes why a file could not be read.
    fn locked_out(&self, (code, message): (i32, Vec<u8>)) -> i32 {
        self.set_error(code, Some(message));
        code
    }
    /// Takes the free pages out of the file: a `VACUUM`, one transaction like
    /// any other.
    fn compact_database(&self) -> Result<(), Failure> {
        if !engine_vacuums() && self.rewrite(None, None)? {
            return Ok(());
        }
        let _copying = views::Copying::new(&self.rules, "main");
        self.run_instead("VACUUM")
            .map_err(|(code, message)| (code, Some(message)))
    }

    /// Executes `PRAGMA [main.]incremental_vacuum[(N)]`, returning `Some(Ok(n))`
    /// with the number of reclaimed pages (each yielding an empty 0-column row
    /// as C SQLite does), or `None` if `sql` is not `incremental_vacuum`.
    fn exec_incremental_vacuum(&self, sql: &[u8]) -> Option<Result<usize, Failure>> {
        if !starts_with_keyword(sql, b"pragma") {
            return None;
        }
        let toks = compat::tokens(sql);
        let body = match toks.last() {
            Some(t) if t.is(sql, ";") => &toks[..toks.len() - 1],
            _ => &toks[..],
        };
        if body.len() < 2 || !body[0].is(sql, "pragma") {
            return None;
        }
        let rest = match &body[1..] {
            [schema, dot, rest @ ..] if dot.is(sql, ".") => {
                if !schema.name(sql).eq_ignore_ascii_case("main") {
                    return None;
                }
                rest
            }
            other => other,
        };
        let (name, tail) = rest.split_first()?;
        if !name.name(sql).eq_ignore_ascii_case("incremental_vacuum") {
            return None;
        }
        let limit: Option<usize> = match tail {
            [] => None,
            [eq, v] if eq.is(sql, "=") => v
                .name(sql)
                .parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
                .map(|n| n as usize),
            [open, v, close] if open.is(sql, "(") && close.is(sql, ")") => v
                .name(sql)
                .parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
                .map(|n| n as usize),
            _ => None,
        };
        if compat::Settings::auto_vacuum(self) != 2 || !self.get_autocommit() {
            return Some(Ok(0));
        }
        let freelist = self
            .pragma_value("main", "freelist_count")
            .unwrap_or(0)
            .max(0) as usize;
        if freelist == 0 {
            return Some(Ok(0));
        }
        let count = limit.map_or(freelist, |n| freelist.min(n));
        if let Err(err) = self.compact_database() {
            return Some(Err(err));
        }
        Some(Ok(count))
    }

    /// Reclaims freelist pages automatically after a write in `auto_vacuum = FULL`.
    fn maybe_auto_vacuum(&self, sql: &[u8]) {
        if compat::Settings::auto_vacuum(self) != 1
            || !self.get_autocommit()
            || self.is_readonly.get()
        {
            return;
        }
        if !starts_with_keyword(sql, b"delete")
            && !starts_with_keyword(sql, b"drop")
            && !starts_with_keyword(sql, b"update")
            && !starts_with_keyword(sql, b"replace")
            && !starts_with_keyword(sql, b"commit")
            && !starts_with_keyword(sql, b"end")
        {
            return;
        }
        if self.pragma_value("main", "freelist_count").unwrap_or(0) > 0 {
            let _ = self.compact_database();
        }
    }

    /// Prepares the first statement of `sql`, returning it (`None` when the
    /// text holds no statement) and the number of bytes it used.
    fn prepare_engine(&self, sql: &[u8]) -> Result<(Option<tc::Statement>, usize), i32> {
        let made = self.following(|| self.prepare_known(sql))?;
        let columns_of = |pragma| pragma_with_mode(sql, pragma).and_then(|p| p.mode);
        if let Some(table) = columns_of("table_info").or_else(|| columns_of("table_xinfo")) {
            let mut connected = self.rules.connected.borrow_mut();
            connected.insert(table.to_ascii_lowercase());
        }
        if let Some(stmt) = made.0.as_ref().filter(|_| crate::rtree::any()) {
            let mut connected = self.rules.connected.borrow_mut();
            connected.extend(rtrees_of(stmt));
        }
        Ok(made)
    }

    /// [`Self::prepare_engine`] with the databases that are open.
    fn prepare_known(&self, sql: &[u8]) -> Result<(Option<tc::Statement>, usize), i32> {
        if !self.knows_enough(sql) {
            return self.prepare_first(sql);
        }
        self.rules.unread.set(false);
        let made = self.prepare_with(sql, false);
        if self.rules.unread.get() {
            let _settled = self.settled();
            for file in self.files.borrow().iter() {
                let used = file.used.get();
                let taken = self.take(file, Need::Read);
                file.used.set(used);
                file.state.was_unlocked();
                if let Err(why) = taken {
                    return Err(self.locked_out(why));
                }
            }
            return self.prepare_with(sql, false);
        }
        // `Parse.checkSchema`: any other error of `SQLite`'s stands, whatever the
        // file says. What only the engine or [`refuses`] can't do is said of the
        // table that is known; there may be another one by now.
        let missing = || {
            let message = text_of(&self.errmsg());
            message.starts_with("no such ")
                || message.contains(" has no column named ")
                || message.contains("WITHOUT ROWID")
                || message.contains("not supported")
        };
        if made.is_ok() || !missing() || !self.looks_different() {
            return made;
        }
        self.prepare_first(sql)
    }

    /// [`Self::prepare_with`] a look at the files. One that nobody has read is
    /// as it was after a statement that did not ask for the schema, such as
    /// `SELECT 1`.
    fn prepare_first(&self, sql: &[u8]) -> Result<(Option<tc::Statement>, usize), i32> {
        let files = self.files.borrow();
        let fresh: Vec<bool> = files.iter().map(|f| f.fresh.get()).collect();
        drop(files);
        let made = self.prepare_with(sql, true);
        if let Ok((Some(stmt), _)) = &made {
            if !reads_files(stmt, sql) {
                for (file, fresh) in self.files.borrow().iter().zip(fresh) {
                    file.fresh.set(fresh);
                }
            }
        }
        made
    }

    /// Whether the statement at the start of `sql` can be prepared without a
    /// look at the files, with the schema that is known, as `SQLite` does: one
    /// that is about rows. When it runs, the engine compares the version of the
    /// schema and prepares it again if that is another one (`OP_Transaction`).
    fn knows_enough(&self, sql: &[u8]) -> bool {
        const ROWS: [&[u8]; 7] = [
            b"select", b"insert", b"update", b"delete", b"replace", b"values", b"with",
        ];
        ROWS.iter().any(|word| after_keyword(sql, word).is_some())
            && !self.asks_all()
            && self.knows_files()
    }

    /// Whether each file was read, so that its schema is known.
    fn knows_files(&self) -> bool {
        let known = |f: &Opened| !f.fresh.get() && f.seen.get().is_some();
        let files = self.files.borrow();
        files.iter().all(|f| f.id.is_none() || known(f))
    }

    /// Whether somebody has changed a file since this connection looked last:
    /// what was not there may be there now (`schemaIsValid()`).
    fn looks_different(&self) -> bool {
        let seen = || -> Vec<Option<u64>> {
            let files = self.files.borrow();
            files.iter().map(|f| f.seen.get()).collect()
        };
        let before = seen();
        let _settled = self.settled();
        let _ = self.look(false);
        before != seen()
    }

    /// [`Self::prepare_engine`], after a `look` at the files or without one.
    #[allow(clippy::too_many_lines)] // one answer of the authorizer after the other
    fn prepare_with(&self, sql: &[u8], look: bool) -> Result<(Option<tc::Statement>, usize), i32> {
        let Some(conn) = self.engine() else {
            return Err(SQLITE_MISUSE);
        };
        self.rules.names_file.set(None);
        self.can_keep.set(false);
        if !programs::leaves_others(sql) {
            self.forget_programs();
            let harmless = pragma_name(sql).is_some_and(|(_, name)| programs::is_harmless(&name));
            self.plain.set(self.plain.get() && harmless);
        }
        let _preparing = dialect::preparing(&conn);
        // As in `SQLite`, a statement can be prepared with the schema that is
        // known while somebody writes to the file.
        let _settled = self.settled();
        let unread = look.then(|| self.look_for(sql)).flatten();
        let asked = self.authorize(sql)?;
        let words = Look::at(sql);
        // A statement that is not to run as it is has no other effect either.
        self.as_written
            .set(matches!(asked, Asked::Run | Asked::Unread));
        if let Some(handled) = self.prepare_vtab_ddl(sql) {
            return handled;
        }
        self.rules.copying.set(false);
        let _views = views::Scope::new(&conn, &self.rules);
        let makes = nothing::makes_or_drops(sql);
        let instead = if matches!(asked, Asked::Nothing(_)) {
            None
        } else if let Some(known) = makes
            .then(|| nothing::virtual_table(&conn, &self.rules, sql))
            .flatten()
        {
            Some(known)
        } else {
            compat::instead(self, sql, words).or_else(|| self.beside_schema(sql))
        };
        if matches!(asked, Asked::Nothing(_) | Asked::Changed(..)) {
            if let Some(why) = unread {
                return Err(self.locked_out(why));
            }
        }
        match asked {
            Asked::Run => {}
            // The engine doesn't prepare it either; something in its place
            // would run unasked.
            Asked::Unread => {
                if matches!(instead, Some((Instead::Sql(_), _))) {
                    return Err(self.not_authorized());
                }
            }
            Asked::Nothing(used) => {
                self.set_error(SQLITE_OK, None);
                let stmt = self.prepare_internal(compat::NOTHING)?;
                return Ok((Some(stmt), used));
            }
            Asked::Changed(stmt, used) => {
                // What the engine gets in place of the statement would show
                // what is to be hidden. It opens no file for one either.
                if instead.is_some() || opens_file(&stmt) {
                    return Err(self.not_authorized());
                }
                self.set_error(SQLITE_OK, None);
                let _busy = BusyGuard::new(&self.busy);
                let mut stmt = stmt;
                let text = String::from_utf8_lossy(sql.get(..used).unwrap_or(sql));
                if let Err(err) = views::rewrite(&mut stmt, &text, &self.rules) {
                    return Err(self.fail_in(err, sql));
                }
                let mut again = stmt.clone();
                let mut plain = stmt.clone();
                let mut stmt = conn.prepare_ast_stmt(*stmt);
                if let Some(first) = stmt.as_ref().ok().filter(|s| has_hash_join(s)) {
                    if changes_order(first, &mut again, &self.rules) {
                        stmt = conn.prepare_ast_stmt(*again).or(stmt);
                    }
                }
                if let Ok(first) = stmt.as_ref() {
                    if collations::only_by_index(first, &self.rules) {
                        collations::not_indexed(&mut plain);
                        stmt = conn.prepare_ast_stmt(*plain).or(stmt);
                    }
                }
                return match stmt {
                    Ok(stmt) => match refuses(&stmt, &self.rules) {
                        Some(e) => Err(self.fail(e)),
                        None => nothing::only_reads(&conn, &self.rules, sql, stmt)
                            .map(|stmt| (Some(stmt), used))
                            .map_err(|e| self.fail_in(e, sql)),
                    },
                    Err(err) => Err(self.fail_in(err, sql)),
                };
            }
        }
        if let Some((instead, used)) = instead {
            if let Some(why) = unread {
                return Err(self.locked_out(why));
            }
            self.set_error(SQLITE_OK, None);
            return match instead {
                Instead::Sql(sql) => self.prepare_internal(&sql).map(|s| (Some(s), used)),
                Instead::Error(message) => {
                    self.set_error(SQLITE_ERROR, Some(message.into_bytes()));
                    Err(SQLITE_ERROR)
                }
            };
        }
        let (prepared, used) = {
            let _busy = BusyGuard::new(&self.busy);
            if let Some(text) = crate::rawtext::plain(sql) {
                let stmt = nothing::prepare(&conn, text);
                let used = match &stmt {
                    Ok(s) if words.is_one() => s.tail_offset().min(sql.len()),
                    Ok(s) => tail_of(sql, s.tail_offset()),
                    Err(_) => 0,
                };
                (
                    stmt.map(|s| in_order(&conn, &self.rules, &text[..used], s))
                        .map(|s| without_index(&conn, &self.rules, &text[..used], s)),
                    used,
                )
            } else {
                let (mut text, mut map) = engine_sql(sql, true);
                let mut stmt = nothing::prepare(&conn, &text);
                if stmt.is_err() {
                    // A quoted string that is a name, where no BLOB can be.
                    (text, map) = engine_sql(sql, false);
                    stmt = nothing::prepare(&conn, &text);
                }
                let end = stmt
                    .as_ref()
                    .map_or(0, |s| tail_of(text.as_bytes(), s.tail_offset()));
                let stmt = stmt
                    .map(|s| in_order(&conn, &self.rules, &text[..end], s))
                    .map(|s| without_index(&conn, &self.rules, &text[..end], s));
                (stmt, sql_position(&map, end))
            }
        };
        if let Some(why) = unread {
            if prepared
                .as_ref()
                .map_or(true, |stmt| reads_files(stmt, sql))
            {
                return Err(self.locked_out(why));
            }
        }
        match prepared {
            // The engine read an `ATTACH` where [`Self::authorize`] saw none.
            Ok(_)
                if self.rules.names_file.get() == Some(Opens::Attached)
                    && self.authorizer.borrow().is_some()
                    && self.asked_in.borrow().is_none() =>
            {
                Err(self.not_authorized())
            }
            Ok(stmt) => {
                if let Some(e) = refuses(&stmt, &self.rules) {
                    return Err(self.fail(e));
                }
                // (A statement on a view is another one while it is prepared.)
                self.can_keep.set(!self.rules.has_installed.get());
                self.set_error(SQLITE_OK, None);
                if !makes {
                    return Ok((Some(stmt), used));
                }
                nothing::only_reads(&conn, &self.rules, sql, stmt)
                    .map(|stmt| (Some(stmt), used))
                    .map_err(|e| self.fail_in(e, sql))
            }
            Err(LimboError::InvalidArgument(msg))
                if msg == "The supplied SQL string contains no statements" =>
            {
                self.set_error(SQLITE_OK, None);
                Ok((None, sql.len()))
            }
            Err(err) => {
                let nothing = match &err {
                    LimboError::ParseError(m) | LimboError::InvalidArgument(m) => {
                        messages::nothing_to_drop(m, sql)
                    }
                    _ => None,
                };
                let Some((nothing, used)) = nothing else {
                    return Err(self.fail_in(err, sql));
                };
                self.set_error(SQLITE_OK, None);
                self.prepare_internal(&nothing).map(|s| (Some(s), used))
            }
        }
    }

    /// `sqlite3_prepare_v2(db, sql, len, &stmt, NULL)`. An SQL text without
    /// any statement (empty, whitespace, comments) succeeds with a NULL
    /// statement, exactly like the C API.
    pub fn prepare(self: &Rc<Self>, sql: &[u8]) -> Result<RawStatement, i32> {
        self.caught(|| self.prepare_one(sql)).and_then(|stmt| stmt)
    }

    fn prepare_one(self: &Rc<Self>, sql: &[u8]) -> Result<RawStatement, i32> {
        if let Some(prepared) = self.prepare_kept(sql) {
            return prepared;
        }
        let sql = until_nul(sql);
        let empty = compat::empty_statements(sql);
        let text = &sql[empty..];
        let (mut stmt, used) = self.prepare_engine(text)?;
        let opens = self.opens();
        // A `journal_mode` pragma runs here ([`RawStatement::step`]): the
        // engine statement stands for its one row.
        let runs = stmt.as_ref().filter(|_| self.as_written.get());
        let as_written = runs.is_some();
        let journal = runs.and_then(|_| self.journal_pragma(&text[..used]));
        let change = runs.and_then(|_| self.schema_change(&text[..used]));
        if stmt.is_some() && opens_temp(&text[..used]) {
            self.temp_open.set(true);
        }
        if journal.is_some() {
            stmt = Some(self.prepare_internal(JOURNAL_ROW)?);
        } else if as_written && is_data_version(&sql[..used]) {
            stmt = Some(self.prepare_internal("SELECT NULL AS data_version")?);
        } else if as_written && is_checkpoint(&sql[..used]) {
            let row = "SELECT NULL AS busy, NULL AS log, NULL AS checkpointed";
            stmt = Some(self.prepare_internal(row)?);
        }
        let sort =
            if stmt.is_some() && self.as_written.get() && journal.is_none() && change.is_none() {
                if let Some((stripped, plan)) = self.prepare_sorted(&text[..used]) {
                    stmt = Some(stripped);
                    Some(plan)
                } else {
                    None
                }
            } else {
                None
            };
        let whole = empty + used == sql.len();
        if let Some(stmt) = stmt.as_ref().filter(|_| whole) {
            let keeps = self.can_keep.get() && self.keeps_programs() && self.knows_files();
            if keeps && programs::has_one(sql) {
                if let Some(conn) = self.engine() {
                    self.programs.borrow_mut().keep(&conn, sql, stmt);
                }
            }
        }
        let mut made = self.statement(stmt, &sql[..empty + used], empty);
        made.journal = journal;
        made.change = change;
        made.opens = opens;
        made.as_written = as_written;
        made.sort = RefCell::new(sort);
        Ok(made)
    }

    /// The statement for the engine's `stmt`, prepared from `sql`, which has
    /// `empty` bytes of empty statements before it.
    fn statement(
        self: &Rc<Self>,
        stmt: Option<tc::Statement>,
        sql: &[u8],
        empty: usize,
    ) -> RawStatement {
        if stmt.is_some() {
            self.live.set(self.live.get() + 1);
        }
        let text = &sql[empty..];
        let selects = starts_with_keyword(text, b"select") || starts_with_keyword(text, b"values");
        let readonly = |stmt: &tc::Statement| stmt.get_program().is_readonly();
        RawStatement {
            is_query: selects && stmt.as_ref().is_some_and(readonly),
            journal: None,
            engine: Cell::new(self.engines.get()),
            asked: RefCell::new((self.asks_all(), self.schemas())),
            change: None,
            opens: None,
            as_written: stmt.is_some(),
            stmt: RefCell::new(stmt),
            sql: sql.into(),
            empty,
            makes: nothing::makes_or_drops(text),
            leaves_others: programs::leaves_others(text),
            conn: Rc::clone(self),
            stepping: Cell::new(0),
            finalize_pending: Cell::new(false),
            state: Cell::new(StepState::Ready),
            result: RefCell::new(LastError::default()),
            damaged: Cell::new(false),
            holds_read: Cell::new(false),
            implicit: Cell::new(false),
            reading: Rc::default(),
            sort: RefCell::new(None),
            buffered: RefCell::new(None),
        }
    }

    /// The statement `sql` with the program it had when it was prepared the last
    /// time, if that is there ([`Programs`]); all else is as in
    /// [`Self::prepare_known`]: the files are not looked at. When it runs and
    /// somebody has changed the schema, the engine prepares it again, like any
    /// other.
    fn prepare_kept(self: &Rc<Self>, sql: &[u8]) -> Option<Result<RawStatement, i32>> {
        let left = self.is_plain() && programs::has_left(sql);
        let settled = (left && !self.knows_files()).then(|| self.settled());
        if settled.is_some() {
            // The first statement about rows reads the schema, which waits for a
            // lock ([`Self::prepare_first`]).
            if let Some(why) = self.look(true) {
                return Some(Err(self.locked_out(why)));
            }
        }
        if !self.keeps_programs() || !self.knows_files() {
            return None;
        }
        let conn = self.engine()?;
        let _preparing = dialect::preparing(&conn);
        conn.maybe_update_schema();
        let mut programs = self.programs.borrow_mut();
        if left {
            programs.take(&conn, self.settings(&conn));
        }
        let program = programs.of(&conn, sql)?;
        drop(programs);
        let program = tc::Program::from_prepared(program);
        let pager = conn.get_pager();
        let stmt = tc::Statement::new(program, conn, pager, tc::QueryMode::Normal, sql.len());
        Some(match stmt {
            Ok(stmt) => {
                self.set_error(SQLITE_OK, None);
                Ok(self.statement(Some(stmt), sql, 0))
            }
            Err(e) => Err(self.fail(e)),
        })
    }

    /// Whether a program depends on nothing but its text and what [`Programs`]
    /// looks at. An authorizer is asked each time, and is to be: what it says is
    /// in the program.
    fn keeps_programs(&self) -> bool {
        !self.asks_all()
            && !self.temp_open.get()
            && !self.rules.attached.get()
            && !self.rules.has_custom_collations()
            && !self.rules.has_vtabs()
    }

    /// Whether this connection compiles like any other with its [`Settings`]: it
    /// has no functions of the application, and nothing was prepared that isn't
    /// about rows, a transaction or a harmless setting.
    ///
    /// [`Settings`]: programs::Settings
    fn is_plain(&self) -> bool {
        self.plain.get() && self.keeps_programs() && !collations::any()
    }

    fn settings(&self, conn: &tc::Connection) -> programs::Settings {
        programs::Settings {
            foreign_keys: conn.foreign_keys_enabled(),
            readonly: self.is_readonly.get(),
        }
    }

    /// Forgets the programs, and so the functions of the application in them.
    fn forget_programs(&self) {
        self.programs.take();
    }

    /// If `sql` is a `SELECT` with top-level `ORDER BY ... COLLATE <custom>`,
    /// prepares the stripped query and returns it with its resolved sort plan
    /// so [`RawStatement::step`] can sort rows using `SQLite`'s merge sort.
    fn prepare_sorted(&self, sql: &[u8]) -> Option<(tc::Statement, sorter::ResolvedSortPlan)> {
        if !self.rules.has_custom_collations() {
            return None;
        }
        let plan = sorter::plan(sql, |name| self.rules.collation(name).is_some())?;
        let stripped = self.prepare_internal(&plan.stripped_sql).ok()?;
        let resolved = sorter::resolve(&plan, &stripped)?;
        Some((stripped, resolved))
    }

    /// `sqlite3_changes()`.
    pub fn changes(&self) -> i64 {
        self.changed
            .get()
            .unwrap_or_else(|| self.engine().map_or(0, |c| c.changes()))
    }

    /// What the engine doesn't do to the schema by itself.
    fn schema_change(&self, sql: &[u8]) -> Option<SchemaChange> {
        if let Some((select, _)) = compat::schema_delete(self, sql) {
            return Some(SchemaChange::Delete(select));
        }
        if compat::schema_write(self, sql).is_some() {
            return String::from_utf8(sql.to_vec())
                .ok()
                .map(SchemaChange::Write);
        }
        let mut change = texts::change(sql)?;
        if let Some(database) = &change.database {
            if let Some(plain) = self.rules.attached_as(database) {
                change.database = Some(plain);
            }
        } else if let Some(table) = &change.table {
            // It is where its table is.
            let found = dialect::find(&self.engine()?, None, table);
            change.database = found.map(|o| o.database);
        }
        Some(SchemaChange::Texts(Box::new(change)))
    }

    /// Changes `sqlite_schema` before the statement that stands for it runs.
    /// A statement whose text is written after it gets a transaction with
    /// room for both, which [`Self::end_change`] ends. `stmt` has the locks it
    /// needs then ([`Self::ready`]): before the schema is read, as one that
    /// reads does not wait for those that write.
    fn begin_change(
        &self,
        change: Option<&SchemaChange>,
        stmt: &tc::Statement,
        text: &[u8],
    ) -> Result<Option<Begun>, (i32, Vec<u8>)> {
        match change {
            None => {
                let ready = self.ready(stmt, text);
                if stmt.get_program().prepared().change_cnt_on {
                    self.changed.set(ready.is_err().then_some(0));
                    if ready.is_err() {
                        self.changed_nothing(stmt);
                    }
                }
                ready.map(|()| None)
            }
            Some(SchemaChange::Delete(select)) => {
                self.delete_schema(select)?;
                self.ready(stmt, text).map(|()| None)
            }
            Some(SchemaChange::Write(sql)) => {
                let count = {
                    let _settled = self.settled();
                    self.write_schema(&[(sql.clone(), Vec::new())])
                };
                self.changed.set(Some(count.map_err(with_text)?));
                self.ready(stmt, text).map(|()| None)
            }
            Some(SchemaChange::Texts(change)) => {
                self.ready(stmt, text)?;
                // (What stands for a virtual table's needs nothing.)
                let of = change.database.as_deref().unwrap_or("main");
                let writes = of.eq_ignore_ascii_case("main");
                self.tell_savepoints(writes).map_err(with_text)?;
                let texts = if change.edits() {
                    self.schema_texts(change.database.as_deref(), false)
                } else {
                    Some(Vec::new())
                };
                Ok(texts.map(|all| {
                    let before: Vec<_> = all.into_iter().map(|(_, object)| object).collect();
                    let broken = self.broken_triggers(change);
                    let alone = self.begin_alone();
                    let within = (!alone && change.edits()).then(|| self.begin_within(&before));
                    Begun {
                        before,
                        broken,
                        alone,
                        within: within.flatten(),
                    }
                }))
            }
        }
    }

    /// Begins a transaction for one statement; false when one is open, or
    /// when the statement has to run without.
    fn begin_alone(&self) -> bool {
        let Some(conn) = self.engine().filter(|c| c.get_auto_commit()) else {
            return false;
        };
        // BEGIN takes no lock: the statement gets those it takes by itself.
        // Beside a statement that still writes, the engine takes a BEGIN, but
        // refuses all that could follow, ROLLBACK too. SAVEPOINT, which begins
        // a transaction as well, it refuses there.
        let begin = if conn.has_active_root_statement() {
            "SAVEPOINT one_statement"
        } else {
            "BEGIN"
        };
        self.transaction(begin).is_ok()
    }

    /// Begins a savepoint for a statement that changes a schema with
    /// collations of the application, or with triggers of views, in a
    /// transaction of the caller: should they not be kept, the statement is
    /// undone alone.
    fn begin_within(&self, before: &[texts::Object]) -> Option<(usize, usize)> {
        let plain =
            !collations::any() || before.iter().all(|[.., sql]| collations::count(sql) == 0);
        if plain && !views::any(&self.engine()?, &self.rules) && !crate::rtree::any() {
            return None;
        }
        self.transaction("SAVEPOINT one_statement").ok()?;
        self.engine().map(|conn| collations::held(&conn))
    }

    /// Ends the savepoint of [`Self::begin_within`]. The schema isn't read
    /// again before the transaction ends, so what the engine knows now has to
    /// have the collations of the texts.
    fn end_within(
        &self,
        change: &SchemaChange,
        begun: &Begun,
        (columns, keys): (usize, usize),
        done: Result<bool, Failure>,
    ) -> Result<bool, Failure> {
        let in_texts = |sql: &String| collations::columns_with_own(sql);
        let kept = || {
            let SchemaChange::Texts(change) = change else {
                return Some(true);
            };
            let texts = self.schema_texts(change.database.as_deref(), false)?;
            let after: usize = texts.iter().map(|(_, [.., sql])| in_texts(sql)).sum();
            let before: usize = begun.before.iter().map(|[.., sql]| in_texts(sql)).sum();
            let now = collations::held(&self.engine()?);
            Some(now == ((columns + after).checked_sub(before)?, keys))
        };
        let done = done.and_then(|row| match kept() {
            Some(true) => Ok(row),
            _ => Err(self.error_in(collations::unsupported(), b"ALTER")),
        });
        if done.is_err() {
            let _ = self.transaction("ROLLBACK TO one_statement");
        }
        let released = self.transaction("RELEASE one_statement");
        done.and_then(|row| released.map(|()| row))
    }

    /// Ends what [`Self::begin_change`] began, `done` being how the statement
    /// ended: its texts are written, and both are committed at once. A process
    /// that is killed, or another one that reads, sees both or neither.
    fn end_change(
        &self,
        change: &SchemaChange,
        begun: &Begun,
        done: Result<bool, Failure>,
    ) -> Result<bool, Failure> {
        let (read, done) = match done.map(|row| (row, self.write_texts(change, &begun.before))) {
            Ok((row, Ok(read))) => {
                let kept = self.keeps_triggers(change, begun);
                let kept = kept.and_then(|()| self.read_triggers(change));
                (read, kept.map(|()| row))
            }
            Ok((_, Err(e))) | Err(e) => (false, Err(e)),
        };
        if !begun.alone {
            return match begun.within {
                Some(held) => self.end_within(change, begun, held, done),
                None => done,
            };
        }
        let done = done.and_then(|row| self.transaction("COMMIT").map(|()| row));
        if done.is_err() && !self.get_autocommit() {
            let _ = self.transaction("ROLLBACK");
        } else if read {
            compat::Settings::read_schema(self);
        }
        done
    }

    /// The triggers of views that can't run, if the statement could change that.
    fn broken_triggers(&self, change: &texts::Change) -> Vec<(String, String)> {
        match self.engine().filter(|_| change.after().is_some()) {
            Some(conn) => views::broken(&conn, &self.rules),
            None => Vec::new(),
        }
    }

    /// Fails if a trigger of a view can't run after an `ALTER TABLE` though it
    /// could before: the view has other columns now.
    fn keeps_triggers(&self, change: &SchemaChange, begun: &Begun) -> Result<(), Failure> {
        let SchemaChange::Texts(change) = change else {
            return Ok(());
        };
        let mut now = self.broken_triggers(change);
        now.retain(|(name, _)| !begun.broken.iter().any(|(n, _)| n == name));
        let at = |name: &str| begun.before.iter().position(|[_, n, _]| n == name);
        now.sort_by_key(|(name, _)| at(name).unwrap_or(usize::MAX));
        match (now.first(), change.after()) {
            (Some((name, why)), Some(after)) => {
                let message = format!("error in trigger {name} after {after}: {why}");
                Err((SQLITE_ERROR, Some(message.into_bytes())))
            }
            _ => Ok(()),
        }
    }

    /// After ALTER TABLE .. RENAME the engine has new texts of the triggers it
    /// knows, made from the statements that run in place of those on R*Tree
    /// tables. The next ALTER TABLE would write them, so it reads those of the
    /// file, in the same transaction.
    fn read_triggers(&self, change: &SchemaChange) -> Result<(), Failure> {
        let SchemaChange::Texts(change) = change else {
            return Ok(());
        };
        let Some(conn) = self.engine().filter(|_| crate::rtree::any()) else {
            return Ok(());
        };
        if !change.edits() || !crate::rtree_sql::has_other_texts(&conn) {
            return Ok(());
        }
        let database = change.database.as_deref().unwrap_or("main");
        let prefix = compat::schema_of(Some(database)).1;
        let changes = conn.changes();
        let done = self.transaction(&crate::rtree_sql::refresh(&prefix, &[], &[]).0);
        conn.set_changes(changes);
        done
    }

    /// Fails for a change of a schema with collations of an application inside
    /// a transaction: the engine leaves them out of what it changes, and
    /// reads the schema with the right text only afterwards.
    fn keeps_collations(
        &self,
        change: &SchemaChange,
        begun: Option<&Begun>,
    ) -> Result<(), LimboError> {
        let SchemaChange::Texts(change) = change else {
            return Ok(());
        };
        if !collations::any() || !change.edits() {
            return Ok(());
        }
        let undone = begun.is_some_and(|b| b.alone || b.within.is_some());
        let texts = self.schema_texts(change.database.as_deref(), false);
        let mut texts = texts.into_iter().flatten();
        // Of an index it can't keep it would write what stands for it.
        let refused = texts.find_map(|(_, [_, name, sql])| {
            collations::changes_text("ALTER TABLE", &name, &sql)
                .or_else(|| (!undone && collations::count(&sql) > 0).then(collations::unsupported))
        });
        refused.map_or(Ok(()), Err)
    }

    /// Runs `sql`, which begins or ends a transaction: every one this crate
    /// makes itself comes through here.
    fn transaction(&self, sql: &str) -> Result<(), Failure> {
        let failed = |e| self.error_in(e, sql.as_bytes());
        if let Some(conn) = self.engine() {
            let mut stmt = conn.prepare(sql).map_err(failed)?;
            let ready = self.ready(&stmt, sql.as_bytes());
            ready.map_err(|(code, message)| (code, Some(message)))?;
            let run = || {
                while self.stepped(&mut stmt)? {}
                Ok(false)
            };
            self.beside_rollback(sql.as_bytes(), run).map_err(failed)?;
        }
        Ok(())
    }

    /// Takes the first step of `sql`, a statement that [`Self::beside_queries`]
    /// leaves alone. If it is a rollback, the queries that are read note their
    /// places before it: see [`crate::reading`].
    fn beside_rollback(
        &self,
        sql: &[u8],
        step: impl FnOnce() -> Result<bool, LimboError>,
    ) -> Result<bool, LimboError> {
        let readings = &self.rules.readings;
        if !readings.any() {
            return step();
        }
        let Some(rest) = after_keyword(sql, b"rollback") else {
            let pragma = after_keyword(sql, b"pragma").map(skip_space);
            let name = pragma.map(|rest| {
                let end = rest
                    .iter()
                    .position(|b| b.is_ascii_whitespace() || matches!(*b, b'(' | b'=' | b';'))
                    .unwrap_or(rest.len());
                let head = &rest[..end];
                head.rsplit(|&b| b == b'.').next().unwrap_or(head)
            });
            return if name.is_some_and(|name| starts_with_keyword(name, b"wal_checkpoint")) {
                Err(LimboError::TableLocked)
            } else {
                step()
            };
        };
        let Some(conn) = self.engine().filter(|conn| !conn.get_auto_commit()) else {
            return step();
        };
        let rest = after_keyword(rest, b"transaction").unwrap_or(rest);
        let savepoint = after_keyword(rest, b"to");
        if savepoint.is_none() || crate::reading::wrote(&conn) {
            let changed = crate::reading::changed_schema(&conn);
            readings.hold(&conn, savepoint.is_some(), |db| self.locks_to_write(db));
            let done = step()?;
            if changed {
                readings.schema_is_undone(&conn);
            }
            return Ok(done);
        }
        // Nothing was written, and a table isn't written to for the places:
        // that would lock the database. The savepoint is only begun again.
        let savepoint = savepoint.unwrap_or_default();
        let savepoint = after_keyword(savepoint, b"savepoint").unwrap_or(savepoint);
        for word in ["RELEASE", "SAVEPOINT"] {
            let sql = format!("{word} {}", String::from_utf8_lossy(savepoint));
            let mut stmt = conn.prepare(sql)?;
            while self.stepped(&mut stmt)? {}
        }
        Ok(false)
    }

    /// Runs `stmt`, which writes, to its end, and gives its rows, if queries are
    /// read beside it: should it fail, they go on. Nothing if there are none.
    fn beside_queries(
        &self,
        stmt: &mut tc::Statement,
    ) -> Option<Result<Vec<Vec<tc::Value>>, LimboError>> {
        const WORDS: [&[u8]; 10] = [
            b"insert", b"replace", b"update", b"delete", b"with", b"create", b"drop", b"alter",
            b"reindex", b"analyze",
        ];
        let readings = &self.rules.readings;
        let program = stmt.get_program();
        if !readings.any() || program.is_readonly() || program.destroys_btree {
            return None;
        }
        let conn = self.engine()?;
        let sql = skip_space(stmt.get_sql().as_bytes());
        if !WORDS.iter().any(|word| starts_with_keyword(sql, word)) {
            return None;
        }
        let run = |sql: &str| {
            let mut stmt = conn.prepare(sql)?;
            while self.stepped(&mut stmt)? {}
            Ok(())
        };
        let lock = |db| self.locks_to_write(db);
        let commits = || self.exclude_others();
        let beside = match crate::reading::Beside::begin(readings, &conn, stmt, run, lock) {
            Ok(beside) => beside?,
            Err(e) => return Some(Err(e)),
        };
        let (mut rows, mut first) = (Vec::new(), true);
        let done = loop {
            match self.stepped_on(stmt, std::mem::take(&mut first)) {
                Ok(true) => {
                    if let Some(row) = stmt.row() {
                        rows.push((0..row.len()).map(|i| row.get_value(i).clone()).collect());
                    }
                }
                Ok(false) => break Ok(rows),
                Err(e) => break Err(e),
            }
        };
        Some(beside.end(readings, &conn, stmt, done, run, lock, commits))
    }

    /// The objects of a database that have a text, with their rowids; or the
    /// `last` one only.
    fn schema_texts(
        &self,
        database: Option<&str>,
        last: bool,
    ) -> Option<Vec<(tc::Value, texts::Object)>> {
        let conn = self.engine()?;
        let database = compat::quoted(database.unwrap_or("main"));
        let which = if last {
            "ORDER BY rowid DESC LIMIT 1"
        } else {
            "WHERE sql IS NOT NULL"
        };
        let mut stmt = conn
            .prepare_internal(format!(
                "SELECT type, name, sql, rowid FROM {database}.sqlite_schema {which}"
            ))
            .ok()?;
        let mut all = Vec::new();
        while step_blocking(&mut stmt).ok()? {
            let row = stmt.row()?;
            let object = [0, 1, 2].map(|i| row.get_value(i).to_string());
            all.push((row.get_value(3).clone(), object));
        }
        Some(all)
    }

    /// Puts the texts `SQLite` keeps in place of the engine's, after a
    /// statement that made or changed objects. The engine's say the same, so
    /// they stay where a write isn't possible. True when a view has columns
    /// with other names now, which the engine doesn't know yet.
    fn write_texts(
        &self,
        change: &SchemaChange,
        before: &[texts::Object],
    ) -> Result<bool, Failure> {
        let SchemaChange::Texts(change) = change else {
            return Ok(false);
        };
        let database = change.database.as_deref();
        // What was made is the last object: a schema of many statements would
        // be read again and again otherwise.
        let Some(now) = self.schema_texts(database, !change.edits()) else {
            return Ok(false);
        };
        // A last look: it undoes the statement rather than damage the file.
        let is_ours = |[.., sql]: &texts::Object| crate::rtree_sql::is_ours(sql);
        if now.iter().any(|(_, object)| is_ours(object)) && !before.iter().any(is_ours) {
            let message = "ALTER TABLE is not supported beside this trigger on an R*Tree table";
            return Err((SQLITE_ERROR, Some(message.as_bytes().to_vec())));
        }
        let mut lost = false;
        let mut other_names = false;
        let update = format!(
            "UPDATE {}.sqlite_schema SET sql = ?1 WHERE rowid = ?2 AND name = ?3",
            compat::quoted(database.unwrap_or("main"))
        );
        let writes: Vec<(String, Vec<tc::Value>)> = now
            .into_iter()
            .filter_map(|(rowid, [kind, name, sql])| {
                let own = change.text(&kind, &name, &sql, before);
                let old = before.iter().find(|[k, n, _]| *k == kind && *n == name);
                let old = old.map(|[_, _, sql]| sql.as_str());
                let changed = own.as_deref().filter(|own| *own != sql);
                let changed = changed.is_some_and(|own| texts::same_after(own, &sql, old));
                if collations::any() && kind == "table" {
                    // The engine left them out, also of what it knows now.
                    let want = own.as_deref().or(old).map_or(0, collations::count);
                    let missing = want != collations::count(&sql);
                    lost |= missing && !changed;
                    other_names |= missing;
                }
                own.filter(|_| changed).map(|own| {
                    other_names |= kind == "view" && old.is_some() && !texts::same(&own, &sql);
                    let [own, name] = [own, name].map(tc::Value::build_text);
                    (update.clone(), vec![own, rowid, name])
                })
            })
            .collect();
        if lost {
            return Err(self.error_in(collations::unsupported(), b"ALTER"));
        }
        if writes.is_empty() {
            return Ok(false);
        }
        if let Some(conn) = self.engine() {
            let changes = conn.changes();
            let written = self.write_schema(&writes);
            conn.set_changes(changes);
            if collations::any() {
                written?;
            }
        }
        Ok(other_names)
    }

    /// Runs statements on `sqlite_schema`, all or none; the number of rows.
    /// Inside a transaction the locks they need are there already.
    fn write_schema(&self, statements: &[(String, Vec<tc::Value>)]) -> Result<i64, Failure> {
        let Some(conn) = self.engine() else {
            return Ok(0);
        };
        let alone = conn.get_auto_commit();
        let run = |sql: &str, values: &[tc::Value]| -> Result<i64, Failure> {
            let failed = |e| self.error_in(e, sql.as_bytes());
            let mut stmt = conn.prepare_internal(sql).map_err(failed)?;
            for (i, value) in values.iter().enumerate() {
                if let Some(i) = NonZero::new(i + 1) {
                    stmt.bind_at(i, value.clone()).map_err(failed)?;
                }
            }
            let ready = self.ready(&stmt, sql.as_bytes());
            ready.map_err(|(code, message)| (code, Some(message)))?;
            while self.stepped(&mut stmt).map_err(failed)? {}
            Ok(stmt.n_change())
        };
        if alone {
            self.transaction("BEGIN IMMEDIATE")?;
        }
        let mut done = Ok(0);
        for (sql, values) in statements {
            done = done.and_then(|count| Ok(count + run(sql, values)?));
        }
        if alone {
            done = done.and_then(|count| self.transaction("COMMIT").map(|()| count));
            if done.is_err() {
                let _ = self.transaction("ROLLBACK");
            }
        }
        done
    }

    /// `DELETE FROM sqlite_schema`, for the objects whose type and name
    /// `select` gives: the engine drops them. As in `SQLite`, no foreign key
    /// is in the way. The tables `SQLite` itself makes stay.
    fn delete_schema(&self, select: &str) -> Result<(), (i32, Vec<u8>)> {
        let Some(conn) = self.engine() else {
            return Err((SQLITE_MISUSE, errstr(SQLITE_MISUSE)));
        };
        let run = |sql: &str| -> Result<Vec<[String; 2]>, Failure> {
            let failed = |e| self.error_in(e, sql.as_bytes());
            let mut rows = Vec::new();
            let mut stmt = conn.prepare(sql).map_err(failed)?;
            let ready = self.ready(&stmt, sql.as_bytes());
            ready.map_err(|(code, message)| (code, Some(message)))?;
            while self.stepped(&mut stmt).map_err(failed)? {
                if let Some(row) = stmt.row() {
                    rows.push([0, 1].map(|i| row.get_value(i).to_string()));
                }
            }
            Ok(rows)
        };
        let drop_all = |rows: &[[String; 2]]| -> Result<(), Failure> {
            for kind in ["trigger", "view", "index", "table"] {
                for [_, name] in rows.iter().filter(|[k, _]| k == kind) {
                    if !name.to_ascii_lowercase().starts_with("sqlite_") {
                        let name = compat::quoted(name);
                        run(&format!("DROP {kind} IF EXISTS main.{name}"))?;
                    }
                }
            }
            Ok(())
        };
        let _settled = self.settled();
        self.acquire(Need::Write)?;
        let keys = conn.foreign_keys_enabled();
        let alone = conn.get_auto_commit();
        conn.set_foreign_keys_enabled(false);
        let done = run(select).and_then(|rows| {
            if alone {
                self.transaction("BEGIN")?;
            }
            let mut done = drop_all(&rows);
            if alone {
                done = done.and_then(|()| self.transaction("COMMIT"));
                if done.is_err() {
                    let _ = self.transaction("ROLLBACK");
                }
            }
            done.map(|()| rows.len())
        });
        conn.set_foreign_keys_enabled(keys);
        let count = done.map_err(with_text)?;
        self.changed.set(i64::try_from(count).ok());
        Ok(())
    }

    /// `sqlite3_last_insert_rowid()`.
    pub fn last_insert_rowid(&self) -> i64 {
        self.engine().map_or(0, |c| c.last_insert_rowid())
    }

    /// `sqlite3_busy_timeout()` (the millisecond count is truncated to a C
    /// `int` like the C extension does implicitly; zero or less turns the
    /// handler off).
    pub fn busy_timeout(&self, ms: i64) -> i32 {
        let Some(conn) = self.engine() else {
            return SQLITE_MISUSE;
        };
        #[allow(clippy::cast_possible_truncation)]
        let ms = ms as c_int;
        let ms = if self.shared.is_some() {
            0
        } else {
            u64::try_from(ms).unwrap_or(0)
        };
        self.busy_ms.set(ms);
        conn.set_busy_timeout(std::time::Duration::from_millis(ms));
        SQLITE_OK
    }

    /// `sqlite3_extended_result_codes()`.
    pub fn extended_result_codes(&self, on: i64) -> i32 {
        if self.conn.borrow().is_none() {
            return SQLITE_MISUSE;
        }
        #[allow(clippy::cast_possible_truncation)]
        let on = on as c_int;
        self.extended.set(on != 0);
        SQLITE_OK
    }

    /// `sqlite3_get_autocommit()`.
    pub fn get_autocommit(&self) -> bool {
        self.engine().is_none_or(|c| c.get_auto_commit())
    }

    /// `sqlite3_load_extension()`. The engine cannot load `SQLite` C
    /// extensions.
    pub fn load_extension(&self, path: &[u8], _c_api_only: bool) -> Result<(), Option<Vec<u8>>> {
        if self.conn.borrow().is_none() {
            return Err(None);
        }
        let mut msg = until_nul(path).to_vec();
        msg.extend_from_slice(b": loading SQLite extensions is not supported");
        Err(Some(msg))
    }

    /// Whether a statement has more to give.
    fn is_stepping(&self, conn: &tc::Connection) -> bool {
        conn.has_active_root_statement() || self.showing.get() > 0
    }

    /// A statement that runs may use the function or the collation.
    fn in_use(&self, what: &str) -> i32 {
        let text = format!("unable to delete/modify {what} due to active statements");
        self.set_error(SQLITE_BUSY, Some(text.into_bytes()));
        SQLITE_BUSY
    }

    /// `sqlite3_create_function_v2()`; `None` removes the function.
    pub fn create_function(
        &self,
        name: &[u8],
        nargs: i64,
        flags: i64,
        func: Option<UserFunction>,
    ) -> i32 {
        let Some(conn) = self.engine() else {
            return SQLITE_MISUSE;
        };
        #[allow(clippy::cast_possible_truncation)]
        let argc = nargs as c_int;
        let name = text_of(until_nul(name));
        // sqlite3CreateFunc: a name longer than 255 bytes or an argument
        // count outside -1..=127 is SQLITE_MISUSE.
        if name.is_empty() || name.len() > 255 || !(-1..=127).contains(&argc) {
            return SQLITE_MISUSE;
        }
        if func.is_some() && self.is_stepping(&conn) && self.rules.finds(&name, argc) {
            return self.in_use("user-function");
        }
        self.forget_programs();
        self.plain.set(false);
        let key = name.to_ascii_lowercase();
        let mut functions = self.rules.functions.borrow_mut();
        let mut all = functions.remove(&key).map_or_else(Vec::new, |f| f.to_vec());
        all.retain(|(n, _)| *n != argc);
        if let Some(func) = func {
            // The engine's function is either scalar or an aggregate.
            let scalar = matches!(func, UserFunction::Scalar(_));
            all.retain(|(_, f)| matches!(**f, UserFunction::Scalar(_)) == scalar);
            all.push((argc, Rc::new(func)));
        }
        if all.is_empty() {
            drop(functions);
            self.rules.count_like();
            let removed = Arc::make_mut(&mut conn.syms.write().functions)
                .remove(&key)
                .is_some();
            if removed {
                conn.bump_prepare_context_generation();
            }
            return SQLITE_OK;
        }
        let all: Overloads = all.into();
        functions.insert(key.clone(), Rc::clone(&all));
        drop(functions);
        self.rules.count_like();
        let made = if matches!(*all[0].1, UserFunction::Scalar(_)) {
            tc::ExternalFunc::new_native_scalar(
                key.clone(),
                arity_of(&all),
                flags & SQLITE_DETERMINISTIC != 0,
                NativeScalar(OneThread(all)),
            )
        } else {
            let argc = if all.len() == 1 { all[0].0 } else { -1 };
            tc::ExternalFunc::new_native_aggregate(
                key.clone(),
                argc,
                NativeAggregate(OneThread(all)),
            )
        };
        match made {
            Ok(f) => {
                Arc::make_mut(&mut conn.syms.write().functions).insert(key, Arc::new(f));
                conn.bump_prepare_context_generation();
                SQLITE_OK
            }
            Err(err) => self.fail(err),
        }
    }

    /// `sqlite3_create_collation_v2()`; `None` removes the collation.
    pub fn create_collation(&self, name: &[u8], func: Option<Box<dyn CollationFunction>>) -> i32 {
        let Some(conn) = self.engine() else {
            return SQLITE_MISUSE;
        };
        let name = text_of(until_nul(name));
        let on = func.is_some();
        if on && self.is_stepping(&conn) && self.rules.has_collation(&name) {
            return self.in_use("collation sequence");
        }
        self.rules.set_collation(&name, func.map(Rc::from));
        if !on {
            conn.unregister_external_collation(&name);
            return SQLITE_OK;
        }
        give_collation(&conn, &name);
        conn.bump_prepare_context_generation();
        SQLITE_OK
    }

    /// Installs the authorizer (`sqlite3_set_authorizer`). The engine has no
    /// authorizer hook: before a statement is prepared the handler is asked
    /// about the actions [`authorizer_calls`] finds in it (only `ATTACH`,
    /// the check `open_basedir` relies on, unless it wants all).
    pub fn set_authorizer(&self, func: Box<dyn AuthorizerFunction>) {
        if self.conn.borrow().is_none() {
            return;
        }
        *self.authorizer.borrow_mut() = Some(Rc::from(func));
    }

    fn not_authorized(&self) -> i32 {
        self.set_error(SQLITE_AUTH, Some(b"not authorized".to_vec()));
        SQLITE_AUTH
    }

    /// Asks the authorizer about the statement at the start of `sql`; `Err`
    /// with the result code when an action is denied, or is to be ignored
    /// where that isn't possible ([`authorize`]).
    fn authorize(&self, sql: &[u8]) -> Result<Asked, i32> {
        let Some(auth) = self.authorizer.borrow().clone() else {
            return Ok(Asked::Run);
        };
        let Some(conn) = self.engine() else {
            return Ok(Asked::Run);
        };
        let mut ask = |code: i32, args: [Option<&str>; 4]| {
            auth.authorize(code, args.map(|v| v.map(str::as_bytes)))
        };
        // What is asked depends on what there is: it has to be what the engine
        // is going to find.
        conn.maybe_update_schema();
        let mut nothing = false;
        let calls = authorizer_calls(sql, auth.wants_all(), Some(&conn));
        let file = calls.iter().any(|(code, _)| *code == SQLITE_ATTACH);
        *self.asked_in.borrow_mut() = file.then(current_dir);
        for (code, args) in calls {
            match ask(code, args.each_ref().map(Option::as_deref)) {
                SQLITE_DENY => return Err(self.not_authorized()),
                SQLITE_IGNORE => nothing = true,
                _ => {}
            }
        }
        if !auth.wants_all() {
            return Ok(Asked::Run);
        }
        let utf8 = crate::rawtext::plain(sql);
        let Some(text) = utf8 else {
            // The engine gets one text or the other, and only as it is.
            let mut read = false;
            for blobs in [true, false] {
                let text = engine_sql(sql, blobs).0;
                let Ok((Some(mut cmd), _)) = rewrite::parse(&text, Some(&self.rules)) else {
                    continue;
                };
                read = true;
                let stmt = rewrite::statement(&mut cmd);
                match authorize::check(stmt, &conn, &self.rules, &mut ask) {
                    Ok(false) if !nothing => {}
                    Err(Stop::Refused(code, message)) => {
                        self.set_error(code, Some(message.into_bytes()));
                        return Err(code);
                    }
                    Ok(_) | Err(Stop::Nothing) => return Err(self.not_authorized()),
                }
            }
            return Ok(if read { Asked::Run } else { Asked::Unread });
        };
        let Ok((Some(mut cmd), used)) = rewrite::parse(text, Some(&self.rules)) else {
            return Ok(Asked::Unread);
        };
        let explained = !matches!(cmd, tc::ast::Cmd::Stmt(_));
        let stmt = rewrite::statement(&mut cmd);
        if nothing {
            return Ok(Asked::Nothing(used));
        }
        match authorize::check(stmt, &conn, &self.rules, &mut ask) {
            Ok(false) => Ok(Asked::Run),
            Ok(true) if !explained => {
                let stmt = std::mem::replace(stmt, tc::ast::Stmt::Commit { name: None });
                Ok(Asked::Changed(Box::new(stmt), used))
            }
            Err(Stop::Nothing) => Ok(Asked::Nothing(used)),
            Err(Stop::Refused(code, message)) => {
                self.set_error(code, Some(message.into_bytes()));
                Err(code)
            }
            Ok(true) => Err(self.not_authorized()),
        }
    }

    /// The file of the attached database `name` (empty: it is in memory).
    fn attached_file(&self, name: &str) -> Option<String> {
        let name = self.rules.attached_as(name).unwrap_or(name.to_string());
        let all = self.engine()?.list_all_databases();
        let found = |(id, known, _): &&(usize, String, String)| {
            *id != 0 && *known != "temp" && known.eq_ignore_ascii_case(&name)
        };
        all.iter().find(found).map(|(_, _, file)| file.clone())
    }

    /// `VACUUM` of the main database, if a pragma has given its pages another
    /// size, which they do not get in WAL mode (`sqlite3RunVacuum()`), or if the
    /// engine has none. The engine has pages of one size as long as a database is
    /// open: then the file is opened again. False when the engine is to do it
    /// all, in pages of the size there is.
    fn resize(&self) -> Result<bool, Failure> {
        let wanted = self.kept.borrow().get("page_size").copied();
        let size = wanted.filter(|size| {
            let files = self.files.borrow();
            let Some(file) = files.first().filter(|_| self.kind == DbKind::File) else {
                return false;
            };
            if file.state.wal() {
                return false;
            }
            let has = |f: &Opened| f.state.page_size().map(i64::from) == Some(*size);
            // The engine has pages of one size in all databases of a connection.
            !has(file)
                && files.iter().skip(1).all(has)
                && self.engine().is_some_and(|conn| self.can_open_again(&conn))
        });
        if wanted.is_some() && compat::Settings::wal(self) {
            self.kept.borrow_mut().remove("page_size");
        }
        if size.is_none() && engine_vacuums() {
            return Ok(false);
        }
        self.rewrite(None, size)
    }

    /// Writes the main database anew, in pages of another `size` or of the one
    /// it has, or the one that is `attached` with that name, which the engine
    /// has no `VACUUM` for: a copy that the engine makes goes into the file as
    /// one transaction. False when the engine is to say why not.
    fn rewrite(&self, attached: Option<&str>, size: Option<i64>) -> Result<bool, Failure> {
        let Some(conn) = self.engine() else {
            return Ok(false);
        };
        let engine_can = attached.is_none() && engine_vacuums();
        let schema = attached.unwrap_or("main");
        let file = conn.get_database_id_by_name(schema).ok().and_then(|db| {
            let mine = |f: &&Opened| f.db == db && f.id.is_some();
            Ref::filter_map(self.files.borrow(), |files| files.iter().find(mine)).ok()
        });
        let Some(file) = file else {
            // Nobody else sees that the file of this connection stays as long.
            return Ok(!engine_can);
        };
        if file.readonly || conn.is_query_only() {
            return if engine_can {
                Ok(false)
            } else {
                Err((SQLITE_READONLY, None))
            };
        }
        let reads = |f: &Opened| f.state.holds(f.hold.get()).0;
        if conn.has_active_root_statement() || self.files.borrow().iter().any(reads) {
            let why = b"cannot VACUUM - SQL statements in progress";
            return Err((SQLITE_ERROR, Some(why.to_vec())));
        }
        let busy = |e: LockError| refused(Refusal::Lock(e));
        // The callbacks of collations are those of this connection, also where a
        // prepared statement runs this.
        let _preparing = dialect::preparing(&conn);
        let _copying = views::Copying::new(&self.rules, schema);
        // Nobody else writes from here on.
        let done = self.take(&file, Need::Write).and_then(|()| {
            let now = i64::from(conn.get_page_size().get());
            let copy = copied(&conn, &compat::quoted(schema), size.unwrap_or(now))
                .map_err(|e| self.told(e, "VACUUM"))?;
            if let Some(name) = collations::missed() {
                // The indexes of the copy are in the order of the bytes.
                return Err(self.told(collations::unknown(&name), "VACUUM"));
            }
            wait(conn.get_busy_timeout(), || file.state.exclude()).map_err(busy)?;
            let done = file.state.replace(copy, self.safety(&file));
            done.map_err(refused)
        });
        drop(file);
        self.settle();
        done.map_err(|(code, message)| (code, Some(message)))?;
        if size.is_some() {
            // Else the next statement does it.
            self.open_again();
        }
        Ok(true)
    }

    /// Runs `run`, and once more when it came to a file the engine cannot go on
    /// with: somebody gave it pages of another size, or put another one in its
    /// place.
    fn following<T, E>(&self, run: impl Fn() -> Result<T, E>) -> Result<T, E> {
        self.other.set(false);
        let done = run();
        if done.is_err() && self.other.take() && self.open_again() {
            return run();
        }
        done
    }

    /// Whether all the databases of `conn` are in files, and none in the
    /// engine's memory: those would be lost with it.
    fn can_open_again(&self, conn: &Arc<tc::Connection>) -> bool {
        let files = self.files.borrow();
        let in_file = |name: &String| {
            let id = conn.get_database_id_by_name(name);
            id.is_ok_and(|id| files.iter().any(|f| f.db == id && f.id.is_some()))
        };
        let temp = |name: &String| name.eq_ignore_ascii_case("temp");
        let empty = || {
            let mut stmt = conn.prepare("SELECT 1 FROM temp.sqlite_schema LIMIT 1")?;
            step_blocking(&mut stmt).map(|row| !row)
        };
        files.first().is_some_and(|f| f.db == tc::MAIN_DB_ID)
            && conn
                .list_attached_databases()
                .iter()
                .all(|name| temp(name) || in_file(name))
            && (!self.temp_open.get() || empty().unwrap_or(false))
    }

    /// Opens the databases again, as the engine has pages of one size as long as
    /// one is open. What was set for the connection stays, but `total_changes()`
    /// begins anew. False when it cannot be done now.
    fn open_again(&self) -> bool {
        let Some(old) = self.engine() else {
            return false;
        };
        // A transaction that has read nothing may as well begin now.
        let begun = untouched(&old) && !self.savepoints.borrow().any();
        let idle = begun || old.get_auto_commit();
        if !idle || old.has_active_root_statement() || !self.can_open_again(&old) {
            return false;
        }
        let Some((new, main)) = self.files.borrow().first().and_then(Opened::again) else {
            return false;
        };
        let _preparing = dialect::preparing(&new);
        let names = self.rules.moved(&new, Vec::new());
        let before = self.files.replace(vec![main]);
        self.conn.replace(Some(Arc::clone(&new)));
        let done: Result<(), LimboError> = settings_of(&old, &new).and_then(|()| {
            new.syms.write().functions = old.syms.read().functions.clone();
            for name in self.rules.collation_names() {
                give_collation(&new, &name);
            }
            new.bump_prepare_context_generation();
            let mut attached = before.iter().skip(1);
            attached.try_for_each(|file| self.attach_again(&new, file))
        });
        let done = done.is_ok() && (!begun || run(&new, "BEGIN").is_ok());
        let (gone, engine) = if done {
            self.engines.set(self.engines.get().wrapping_add(1));
            (before, old)
        } else {
            // As it was.
            self.rules.moved(&old, names);
            self.conn.replace(Some(old));
            (self.files.replace(before), new)
        };
        close_engine(&engine);
        gone.into_iter().for_each(Self::close_file);
        done
    }

    /// Has the engine connection `conn` attach the database `file` too, that
    /// another one has attached.
    fn attach_again(&self, conn: &Arc<tc::Connection>, file: &Opened) -> Result<(), LimboError> {
        let gone = || LimboError::InternalError("the file is not there".to_string());
        let (helper, mut opened) = file.again().ok_or_else(gone)?;
        (opened.db, opened.helper) = (usize::MAX, Some(helper));
        let path = opened.state.path().to_string_lossy().into_owned();
        let attached = self
            .take(&opened, Need::Read)
            .and_then(|()| self.attach_opened(conn, &path, &opened.name, &opened.state));
        let Ok(db) = attached else {
            Self::close_file(opened);
            return Err(gone());
        };
        opened.db = db;
        opened.used.set(false);
        self.files.borrow_mut().push(opened);
        self.settle();
        Ok(())
    }

    /// What the engine leaves undone of the `VACUUM` in `sql`, which is about
    /// to run: a database without any page gets its first one, where the
    /// engine only reports an internal error, an attached database is written
    /// anew here, or left alone where nothing could change, and one that is to
    /// have pages of another size gets them here: true, there is nothing left
    /// to do then.
    fn prepare_vacuum(&self, sql: &[u8]) -> Result<bool, Failure> {
        if !starts_with_keyword(sql, b"vacuum") {
            return Ok(false);
        }
        let ready = self.vacuum_ready(sql);
        // Until the statement has run.
        self.rules.copying.set(matches!(ready, Ok(false)));
        ready
    }

    fn vacuum_ready(&self, sql: &[u8]) -> Result<bool, Failure> {
        let Some(name) = compat::vacuumed(sql, &compat::tokens(sql)) else {
            return Ok(false);
        };
        if name.eq_ignore_ascii_case("temp") {
            return Ok(false);
        }
        let refuse = |why: String| Err((SQLITE_ERROR, Some(why.into_bytes())));
        if !self.get_autocommit() {
            return refuse("cannot VACUUM from within a transaction".to_string());
        }
        if self.rules.readings.any() {
            return refuse("cannot VACUUM - SQL statements in progress".to_string());
        }
        let texts = collations::any().then(|| self.schema_texts(Some(&name), false));
        let mut texts = texts.flatten().into_iter().flatten();
        let own =
            texts.find_map(|(_, [_, name, sql])| collations::changes_text("VACUUM", &name, &sql));
        if let Some(e) = own {
            return Err(self.error_in(e, sql));
        }
        let main = name.eq_ignore_ascii_case("main");
        let in_memory = if main {
            self.kind == DbKind::Memory
        } else {
            match self.attached_file(&name) {
                Some(file) => file.is_empty(),
                None => return refuse(format!("unknown database {name}")),
            }
        };
        if in_memory {
            return Ok(false);
        }
        let known = self.rules.attached_as(&name);
        let schema = compat::quoted(known.as_deref().unwrap_or(&name));
        let pages = self.pragma_value(&schema, "page_count");
        match pages? {
            0 => self.write_first_page(&schema).map(|()| !engine_vacuums()),
            _ if main => self.resize(),
            1 => Ok(false),
            _ => self.rewrite(Some(known.as_deref().unwrap_or(&name)), None),
        }
    }

    /// The number a pragma of the database `schema` (in quotes) answers.
    fn pragma_value(&self, schema: &str, pragma: &str) -> Result<i64, Failure> {
        let Some(conn) = self.engine() else {
            return Ok(0);
        };
        let sql = format!("PRAGMA {schema}.{pragma}");
        let failed = |e| self.error_in(e, sql.as_bytes());
        let mut stmt = conn.prepare(&sql).map_err(failed)?;
        let ready = self.ready(&stmt, sql.as_bytes());
        ready.map_err(|(code, message)| (code, Some(message)))?;
        let mut value = 0;
        let done = loop {
            match self.stepped(&mut stmt) {
                Ok(true) => {
                    let row = stmt.row().and_then(|r| r.get_value(0).as_int());
                    value = row.unwrap_or(value);
                }
                done => break done.map_err(failed),
            }
        };
        drop(stmt);
        self.settle();
        done.map(|_| value)
    }

    /// Writes the first page of an empty database: its `user_version` is
    /// written as it is, under the lock, as another process may have been
    /// quicker.
    fn write_first_page(&self, schema: &str) -> Result<(), Failure> {
        self.transaction("BEGIN IMMEDIATE")?;
        let done = self.pragma_value(schema, "user_version").and_then(|n| {
            self.pragma_value(schema, &format!("user_version = {n}"))
                .map(|_| ())
        });
        let done = done.and_then(|()| self.transaction("COMMIT"));
        if done.is_err() && !self.get_autocommit() {
            let _ = self.transaction("ROLLBACK");
        }
        done
    }

    /// Whether the authorizer is asked about every statement.
    fn asks_all(&self) -> bool {
        let authorizer = self.authorizer.borrow();
        authorizer.as_ref().is_some_and(|a| a.wants_all())
    }

    /// The versions of the schemas as this connection knows them.
    fn schemas(&self) -> Schemas {
        let Some(conn) = self.engine() else {
            return Schemas::default();
        };
        let version = |id| conn.with_schema(id, |s| s.schema_version);
        let mut others = Vec::new();
        if self.temp_open.get() || self.rules.attached.get() {
            let all = dialect::databases(&conn).into_iter().map(|d| d.0);
            others.extend(all.filter(|id| *id != 0).map(|id| (id, version(id))));
        }
        (version(0), others)
    }

    /// `sqlite3_blob_open()`; on failure returns the result code.
    pub fn blob_open(
        self: &Rc<Self>,
        dbname: &[u8],
        table: &[u8],
        column: &[u8],
        rowid: i64,
        writable: bool,
    ) -> Result<RawBlob, i32> {
        self.following(|| self.blob_open_now(dbname, table, column, rowid, writable))
    }

    fn blob_open_now(
        self: &Rc<Self>,
        dbname: &[u8],
        table: &[u8],
        column: &[u8],
        rowid: i64,
        writable: bool,
    ) -> Result<RawBlob, i32> {
        let Some(conn) = self.engine() else {
            return Err(SQLITE_MISUSE);
        };
        let dbname = text_of(until_nul(dbname));
        let table = text_of(until_nul(table));
        if !dbname.eq_ignore_ascii_case("main") {
            self.set_error(
                SQLITE_ERROR,
                Some(format!("no such table: {dbname}.{table}").into_bytes()),
            );
            return Err(SQLITE_ERROR);
        }
        let column = text_of(until_nul(column));
        let without_rowid = conn.with_schema(tc::MAIN_DB_ID, |schema| {
            let table = schema.get_btree_table(tc::NamespaceId::ROOT, &table);
            table.is_some_and(|table| !table.has_rowid)
        });
        if without_rowid {
            self.set_error(
                SQLITE_ERROR,
                Some(format!("cannot open table without rowid: {table}").into_bytes()),
            );
            return Err(SQLITE_ERROR);
        }
        let _settled = self.settled();
        let need = if writable { Need::Write } else { Need::Read };
        if let Err((code, message)) = self.acquire(need) {
            self.set_error(code, Some(message));
            return Err(code);
        }
        match panics::call(|| conn.blob_open(&table, &column, rowid, writable)) {
            Ok(blob) => {
                self.set_error(SQLITE_OK, None);
                self.live.set(self.live.get() + 1);
                Ok(RawBlob {
                    blob: RefCell::new(Some(blob)),
                    conn: Rc::clone(self),
                })
            }
            Err(err) => {
                let rowid_alias = conn
                    .with_schema_mut(|schema| {
                        schema
                            .get_btree_table(tc::NamespaceId::ROOT, &table)
                            .and_then(|t| t.get_column(&column).map(|(_, c)| c.is_rowid_alias()))
                    })
                    .ok()
                    .flatten()
                    .unwrap_or(false);
                Err(self.blob_open_failed(err, &dbname, &table, &column, rowid_alias))
            }
        }
    }

    /// Records why `blob_open` failed, in the words of `sqlite3_blob_open()`
    /// (`vdbeblob.c`), and returns the result code. Each of its refusals is
    /// `SQLITE_ERROR`. `sqlite3LocateTable()` names the schema it was given
    /// ("no such table: main.t"), and the column comes quoted ("no such
    /// column: \"c\""). An INTEGER PRIMARY KEY column (`rowid_alias`) holds
    /// NULL in the record, so `blobSeekToRow()` reports it as "cannot open
    /// value of type null", where the engine names its type. The engine
    /// reports the other refusals in SQLite's words.
    fn blob_open_failed(
        &self,
        err: LimboError,
        dbname: &str,
        table: &str,
        column: &str,
        rowid_alias: bool,
    ) -> i32 {
        let LimboError::InternalError(msg) = err else {
            return self.fail(err);
        };
        let msg = if msg == format!("no such table: {table}") {
            format!("no such table: {dbname}.{table}")
        } else if msg == format!("no such column: {table}.{column}") {
            format!("no such column: \"{column}\"")
        } else if rowid_alias && msg == "cannot open value of type integer" {
            "cannot open value of type null".to_string()
        } else {
            msg
        };
        self.set_error(SQLITE_ERROR, Some(msg.into_bytes()));
        SQLITE_ERROR
    }

    /// Resolves a schema name (`main`, `temp`, or an attached alias) to the
    /// engine's schema name for [`Self::backup_to`].
    fn resolve_backup_schema(&self, name: &str) -> Option<String> {
        if name.eq_ignore_ascii_case("main") {
            return Some("main".to_string());
        }
        if name.eq_ignore_ascii_case("temp") {
            return Some("temp".to_string());
        }
        let plain = self
            .rules
            .attached_as(name)
            .unwrap_or_else(|| name.to_string());
        let all = self.engine()?.list_all_databases();
        all.into_iter()
            .find(|(id, known, _)| *id != 0 && known.eq_ignore_ascii_case(&plain))
            .map(|(_, known, _)| known)
    }

    /// Copies database `source_name` of `self` into `dest_name` of `dest`,
    /// returning the result code `SQLite3::backup()` reports. The engine has
    /// no backup API, so the copy is made in SQL: within one transaction of
    /// the destination, every table, view, index and trigger there is dropped
    /// and those of the source are created again, with the rows of each
    /// table.
    pub fn backup_to(
        self: &Rc<Self>,
        dest: &Rc<Connection>,
        dest_name: &[u8],
        source_name: &[u8],
    ) -> i32 {
        dest.caught(|| self.copy_to(dest, dest_name, source_name))
            .unwrap_or_else(|rc| rc)
    }

    fn copy_to(
        self: &Rc<Self>,
        dest: &Rc<Connection>,
        dest_name: &[u8],
        source_name: &[u8],
    ) -> i32 {
        if self.conn.borrow().is_none() || dest.conn.borrow().is_none() {
            return SQLITE_MISUSE;
        }
        let src_given = text_of(until_nul(source_name));
        let dst_given = text_of(until_nul(dest_name));
        let Some(src_schema) = self.resolve_backup_schema(&src_given) else {
            let msg = format!("unknown database {src_given}");
            dest.set_error(SQLITE_ERROR, Some(msg.into_bytes()));
            return SQLITE_ERROR;
        };
        let Some(dst_schema) = dest.resolve_backup_schema(&dst_given) else {
            let msg = format!("unknown database {dst_given}");
            dest.set_error(SQLITE_ERROR, Some(msg.into_bytes()));
            return SQLITE_ERROR;
        };
        if Rc::ptr_eq(self, dest) && src_schema.eq_ignore_ascii_case(&dst_schema) {
            dest.set_error(
                SQLITE_ERROR,
                Some(b"source and destination must be distinct".to_vec()),
            );
            return SQLITE_ERROR;
        }
        if dest.live.get() > 0 && !dest.get_autocommit() {
            dest.set_error(
                SQLITE_ERROR,
                Some(b"destination database is in use".to_vec()),
            );
            return SQLITE_ERROR;
        }
        // A source in a write transaction cannot be read consistently.
        if self.engine().is_some_and(|c| {
            matches!(
                c.get_tx_state(),
                tc::connection::TransactionState::Write { .. }
            )
        }) {
            return SQLITE_BUSY;
        }
        // The source is read in one transaction: what others commit meanwhile
        // is in the copy as a whole or not at all.
        let alone = !Rc::ptr_eq(self, dest) && self.get_autocommit();
        if alone {
            if let Err((code, message)) = self.transaction("BEGIN") {
                dest.set_error(code, message);
                return code;
            }
        }
        let copied = backup_copy(self, &src_schema, dest, &dst_schema);
        if alone {
            let _ = self.transaction("ROLLBACK");
            // Lets go of the file.
            self.settle();
        }
        match copied {
            Ok(()) => {
                dest.set_error(SQLITE_OK, None);
                SQLITE_OK
            }
            Err((rc, msg)) => {
                if !dest.get_autocommit() {
                    let _ = dest.exec(b"ROLLBACK");
                }
                dest.set_error(rc, Some(msg));
                rc
            }
        }
    }
}

/// The schema objects of database `schema` of `conn`, as (type, name,
/// table, SQL), tables first.
fn schema_objects(conn: &Rc<Connection>, schema: &str) -> Result<Vec<[Vec<u8>; 4]>, i32> {
    let query = if schema.eq_ignore_ascii_case("main") {
        "SELECT type, name, tbl_name, sql FROM sqlite_schema \
         WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
         ORDER BY type <> 'table', rowid"
            .to_string()
    } else {
        let q = compat::quoted(schema);
        format!(
            "SELECT type, name, tbl_name, sql FROM {q}.sqlite_schema \
             WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
             AND tbl_name NOT LIKE '\\_\\_turso\\_internal\\_%' ESCAPE '\\' \
             ORDER BY type <> 'table', rowid"
        )
    };
    let stmt = conn.prepare(query.as_bytes())?;
    let mut out = Vec::new();
    loop {
        match stmt.step() {
            SQLITE_ROW => {
                let col = |i| stmt.column_text(i).unwrap_or_default();
                out.push([col(0), col(1), col(2), col(3)]);
            }
            SQLITE_DONE => break,
            rc => return Err(rc),
        }
    }
    Ok(out)
}

/// A quoted SQL identifier.
fn quote_ident(name: &[u8]) -> Vec<u8> {
    let mut out = vec![b'"'];
    for &b in name {
        out.push(b);
        if b == b'"' {
            out.push(b'"');
        }
    }
    out.push(b'"');
    out
}

/// Inserts `"{schema}".` before the object name in a `CREATE TABLE/VIEW/INDEX/TRIGGER`
/// statement when copying into an attached database.
fn qualify_create_ddl(sql: &[u8], schema: &str) -> Vec<u8> {
    if schema.eq_ignore_ascii_case("main") {
        return sql.to_vec();
    }
    let toks = compat::tokens(sql);
    let kinds = ["table", "view", "index", "trigger"];
    let Some(at) = toks
        .iter()
        .take(4)
        .position(|t| kinds.iter().any(|k| t.is(sql, k)))
    else {
        return sql.to_vec();
    };
    let mut name_idx = at + 1;
    if toks.get(name_idx).is_some_and(|t| t.is(sql, "if"))
        && toks.get(name_idx + 1).is_some_and(|t| t.is(sql, "not"))
        && toks.get(name_idx + 2).is_some_and(|t| t.is(sql, "exists"))
    {
        name_idx += 3;
    }
    let Some(name_tok) = toks.get(name_idx) else {
        return sql.to_vec();
    };
    if toks.get(name_idx + 1).is_some_and(|t| t.is(sql, ".")) {
        return sql.to_vec();
    }
    let prefix = format!("{}.", compat::quoted(schema));
    let mut out = Vec::with_capacity(sql.len() + prefix.len());
    out.extend_from_slice(&sql[..name_tok.start]);
    out.extend_from_slice(prefix.as_bytes());
    out.extend_from_slice(&sql[name_tok.start..]);
    out
}

/// The body of [`Connection::backup_to`]; on failure the result code and
/// the message of the connection that failed.
fn backup_copy(
    src: &Rc<Connection>,
    src_schema: &str,
    dest: &Rc<Connection>,
    dst_schema: &str,
) -> Result<(), (i32, Vec<u8>)> {
    let on_src = |rc: i32| (rc, src.errmsg());
    let on_dest = |rc: i32| (rc, dest.errmsg());
    let exec = |sql: &[u8]| {
        dest.exec(sql)
            .map_err(|(rc, m)| (rc, m.unwrap_or_default()))
    };
    let src_qual = |name: &[u8]| -> Vec<u8> {
        let mut out = quote_ident(src_schema.as_bytes());
        out.push(b'.');
        out.extend(quote_ident(name));
        out
    };
    let dst_qual = |name: &[u8]| -> Vec<u8> {
        let mut out = quote_ident(dst_schema.as_bytes());
        out.push(b'.');
        out.extend(quote_ident(name));
        out
    };
    let source = schema_objects(src, src_schema).map_err(on_src)?;
    exec(b"BEGIN")?;
    for [kind, name, _, _] in schema_objects(dest, dst_schema).map_err(on_dest)? {
        if kind == b"table" || kind == b"view" {
            let mut sql = b"DROP ".to_vec();
            // (A virtual table takes those it keeps its rows in with it.)
            sql.extend_from_slice(if kind == b"table" {
                b"TABLE IF EXISTS "
            } else {
                b"VIEW "
            });
            sql.extend(dst_qual(&name));
            exec(&sql)?;
        }
    }
    let mut made = Vec::new();
    for [kind, name, _, sql] in &source {
        if kind.as_slice() != b"table" {
            continue;
        }
        if made.contains(name) {
            exec(&[b"DELETE FROM ".to_vec(), dst_qual(name)].concat())?;
        } else {
            exec(&qualify_create_ddl(sql, dst_schema))?;
        }
        // It makes the tables that have its rows.
        let second = compat::tokens(sql).get(1).copied();
        if second.is_some_and(|t| t.is(sql, "virtual")) {
            let now = schema_objects(dest, dst_schema).map_err(on_dest)?;
            made.extend(now.into_iter().map(|[_, name, ..]| name));
            continue;
        }
        let mut select = b"SELECT * FROM ".to_vec();
        select.extend(src_qual(name));
        let rows = src.prepare(&select).map_err(on_src)?;
        let n = rows.column_count();
        let mut insert = b"INSERT INTO ".to_vec();
        insert.extend(dst_qual(name));
        insert.extend_from_slice(b" VALUES (");
        for i in 0..n {
            if i > 0 {
                insert.push(b',');
            }
            insert.push(b'?');
        }
        insert.push(b')');
        let ins = dest.prepare(&insert).map_err(on_dest)?;
        loop {
            match rows.step() {
                SQLITE_ROW => {}
                SQLITE_DONE => break,
                rc => return Err(on_src(rc)),
            }
            ins.reset();
            for i in 0..n {
                let idx = i64::from(i) + 1;
                let rc = match rows.column_type(i) {
                    SQLITE_INTEGER => ins.bind_int(idx, rows.column_int64(i)),
                    SQLITE_FLOAT => ins.bind_double(idx, rows.column_double(i)),
                    SQLITE_TEXT => ins.bind_text(idx, &rows.column_text(i).unwrap_or_default()),
                    SQLITE_BLOB => ins.bind_blob(idx, &rows.column_blob(i).unwrap_or_default()),
                    _ => ins.bind_null(idx),
                };
                if rc != SQLITE_OK {
                    return Err(on_dest(rc));
                }
            }
            let rc = ins.step();
            if rc != SQLITE_DONE {
                return Err(on_dest(rc));
            }
        }
    }
    for [kind, _, _, sql] in &source {
        if kind.as_slice() != b"table" {
            exec(&qualify_create_ddl(sql, dst_schema))?;
        }
    }
    // The numbers an application keeps in the header.
    for name in ["user_version", "application_id"] {
        let sql = format!("PRAGMA {}.{name}", compat::quoted(src_schema));
        let stmt = src.prepare(sql.as_bytes()).map_err(on_src)?;
        if stmt.step() == SQLITE_ROW {
            let value = stmt.column_int64(0);
            stmt.finalize();
            exec(format!("PRAGMA {}.{name} = {value}", compat::quoted(dst_schema)).as_bytes())?;
        }
    }
    exec(b"COMMIT")
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Every statement and blob holds an `Rc` to this connection, so none
        // is alive any more (`sqlite3_close_v2()`).
        self.shut();
    }
}

/// Where the statement stands (the VDBE's `eVdbeState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepState {
    /// Prepared or reset, not stepped since.
    Ready,
    /// Stepped, with a row available.
    Row,
    /// Run to completion or failed.
    Halted,
}

/// The offset where the statement at the start of `sql` ends, from the
/// engine's consumed-bytes position: just past its `;`, without the white
/// space, comments and empty statements after it, which the engine consumes
/// too. What is left out here must hold no statement: it would run again.
fn tail_of(sql: &[u8], consumed: usize) -> usize {
    let text = &sql[..consumed.min(sql.len())];
    let comment = |w: &[u8]| w == b"--" || w == b"/*";
    let comments = (text.contains(&b'-') || text.contains(&b'/')) && text.windows(2).any(comment);
    let first = text.iter().position(|b| *b == b';');
    if !comments && first.is_none_or(|at| !text[at + 1..].contains(&b';')) {
        let trimmed = text.trim_ascii_end();
        return if trimmed.ends_with(b";") {
            trimmed.len()
        } else {
            text.len()
        };
    }
    // The first `;` after the last token of anything else: a trigger has
    // more of them inside.
    let (mut at, mut end) = (0, text.len());
    loop {
        let part = &text[at..];
        let tokens = compat::tokens(part);
        let Some(last) = tokens.last() else {
            return end;
        };
        if !last.is(part, ";") {
            return text.len();
        }
        at += last.end;
        if tokens.len() > 1 {
            end = at;
        }
    }
}

/// Buffered rows served by [`RawStatement::step`] for normalized `EXPLAIN` /
/// `EXPLAIN QUERY PLAN` output and `SQLite`-compatible custom-collation sorts.
struct BufferedRows {
    rows: Vec<Vec<tc::Value>>,
    cursor: usize,
    /// Counts them in [`Connection::showing`].
    count: Rc<Cell<u32>>,
}

impl BufferedRows {
    fn new(conn: &Connection, rows: Vec<Vec<tc::Value>>) -> Self {
        conn.showing.set(conn.showing.get() + 1);
        Self {
            rows,
            cursor: 0,
            count: Rc::clone(&conn.showing),
        }
    }
}

impl Drop for BufferedRows {
    fn drop(&mut self) {
        self.count.set(self.count.get() - 1);
    }
}

/// A prepared statement. A NULL statement (SQL without any statement) is
/// represented too; it behaves like the C API with a NULL pointer.
pub(crate) struct RawStatement {
    stmt: RefCell<Option<tc::Statement>>,
    /// Which of the connection's engine connections it is for
    /// ([`Connection::engines`]).
    engine: Cell<u32>,
    /// The `journal_mode` pragma the statement is, run by [`Self::step`].
    journal: Option<JournalPragma>,
    /// Whether the authorizer was asked about it, and the schemas then.
    asked: RefCell<(bool, Schemas)>,
    /// What to do to the schema when it runs.
    change: Option<SchemaChange>,
    /// For an `ATTACH` or a `VACUUM INTO`, what opens the file.
    opens: Option<Opening>,
    /// Whether it runs as it was written ([`Connection::as_written`]).
    as_written: bool,
    /// The statement's text as given, through its tail (`p->zSql`): the
    /// engine keeps it trimmed, and as UTF-8.
    sql: Box<[u8]>,
    /// The length of the empty statements before it in `sql`.
    empty: usize,
    /// [`nothing::makes_or_drops`] of it.
    makes: bool,
    /// [`programs::leaves_others`]
    leaves_others: bool,
    /// Whether it is a query, which writes nothing.
    is_query: bool,
    conn: Rc<Connection>,
    stepping: Cell<u32>,
    finalize_pending: Cell<bool>,
    state: Cell<StepState>,
    /// The outcome of the last run (`p->rc`, `p->zErrMsg`), reported again
    /// by `reset` and `finalize`.
    result: RefCell<LastError>,
    /// Whether the engine statement stands for the last row of a check that
    /// ran into damage.
    damaged: Cell<bool>,
    /// External-collation `ORDER BY` plan when sorted in `SQLite` merge order.
    sort: RefCell<Option<sorter::ResolvedSortPlan>>,
    /// Materialized rows for the current execution (normalized `EXPLAIN` or
    /// custom-collation `ORDER BY`).
    buffered: RefCell<Option<BufferedRows>>,
    /// Whether it is counted as an open query of `conn` ([`Self::opens`]).
    holds_read: Cell<bool>,
    /// Whether it began outside of a transaction of the application.
    implicit: Cell<bool>,
    /// What rollbacks have to know of it while it is read.
    reading: Rc<Reading>,
}

impl std::fmt::Debug for RawStatement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawStatement")
            .field("null", &self.is_null())
            .finish_non_exhaustive()
    }
}

/// An engine value as PHP has it, its strings made by `string`.
#[inline]
fn zval(v: &tc::Value, string: fn(&[u8]) -> ZStr) -> Value {
    match v {
        tc::Value::Null => Value::Null,
        tc::Value::Numeric(Numeric::Integer(i)) => Value::Int(*i),
        tc::Value::Numeric(n @ Numeric::Float(_)) => Value::Float(numeric_float(*n)),
        tc::Value::Text(t) => Value::Str(string(&crate::rawtext::decode_str(t.as_str()))),
        tc::Value::Blob(b) if b.is_empty() => Value::Str(ZStr::empty()),
        tc::Value::Blob(b) => Value::Str(string(b)),
    }
}

impl RawStatement {
    /// The statement's text without the empty statements before it.
    fn text(&self) -> &[u8] {
        &self.sql[self.empty..]
    }

    /// Runs `f` on the engine statement, unless it is NULL or borrowed (a
    /// callback reaching back into the statement it runs from).
    fn with<R>(&self, f: impl FnOnce(&mut tc::Statement) -> R) -> Option<R> {
        let mut guard = self.stmt.try_borrow_mut().ok()?;
        guard.as_mut().map(f)
    }

    /// Runs `f` on the current row, if any.
    fn with_value<R>(&self, col: i32, f: impl FnOnce(&tc::Value) -> R) -> Option<R> {
        if self.state.get() != StepState::Row {
            return None;
        }
        let col = usize::try_from(col).ok()?;
        if let Some(buf) = self.buffered.borrow().as_ref() {
            let row = buf.rows.get(buf.cursor)?;
            let v = row.get(col)?;
            return Some(f(v));
        }
        let guard = self.stmt.try_borrow().ok()?;
        let row = guard.as_ref()?.row()?;
        if col >= row.len() {
            return None;
        }
        let v = row.get_value(col);
        Some(f(v))
    }

    /// Whether the statement pointer is NULL (never prepared or finalized).
    pub fn is_null(&self) -> bool {
        self.stmt.try_borrow().is_ok_and(|s| s.is_none())
    }

    /// Prepares the statement again when the schema changed, as `SQLite` does:
    /// that asks the authorizer again. (The engine does so by itself, but from
    /// the statement as the authorizer left it then.) What a `CREATE` or `DROP`
    /// has to do depends on the schema as well, with all that is done beside it.
    fn ask_again(&self) -> Result<(), i32> {
        let all = self.conn.asks_all();
        let of_schema = || self.makes && self.with(|s| !nothing::is_nowhere(s)) == Some(true);
        if !all && !self.asked.borrow().0 && !of_schema() {
            return Ok(());
        }
        // Another process may have changed it too.
        let _settled = self.conn.settled();
        let _ = self.conn.look(false);
        if let Some(conn) = self.conn.engine() {
            conn.maybe_update_schema();
        }
        if self.asked.borrow().1 == self.conn.schemas() {
            return Ok(());
        }
        self.prepare_anew()
    }

    /// Prepares the statement again for the schema as it is now.
    fn prepare_anew(&self) -> Result<(), i32> {
        let prepared = self.prepare_again(self.isexplain()).and_then(|()| {
            // What runs beside it was decided on when it was made.
            let beside = self.journal.is_some() || self.change.is_some();
            if beside && !self.conn.as_written.get() {
                return Err(self.conn.not_authorized());
            }
            Ok(())
        });
        if let Err(code) = prepared {
            self.state.set(StepState::Halted);
            *self.result.borrow_mut() = LastError {
                code,
                message: Some(self.conn.errmsg()),
            };
            return Err(code);
        }
        *self.asked.borrow_mut() = (self.conn.asks_all(), self.conn.schemas());
        Ok(())
    }

    /// Puts the statement prepared now in the `EXPLAIN` mode `mode` in place of
    /// this one, with its bindings (`sqlite3Reprepare()`).
    fn prepare_again(&self, mode: i32) -> Result<(), i32> {
        let mut text = match mode {
            1 => b"EXPLAIN ".to_vec(),
            2 => b"EXPLAIN QUERY PLAN ".to_vec(),
            _ => Vec::new(),
        };
        text.extend_from_slice(without_explain(self.text()));
        let Some(mut fresh) = self.conn.prepare_engine(&text)?.0 else {
            return Err(SQLITE_ERROR);
        };
        let mut new_sort = None;
        if self.journal.is_some() && mode == 0 {
            // See [`Connection::prepare`].
            fresh = self.conn.prepare_internal(JOURNAL_ROW)?;
        } else if mode == 0
            && self.conn.as_written.get()
            && self.journal.is_none()
            && self.change.is_none()
        {
            if let Some((stripped, plan)) = self.conn.prepare_sorted(without_explain(self.text())) {
                fresh = stripped;
                new_sort = Some(plan);
            }
        }
        let Ok(mut guard) = self.stmt.try_borrow_mut() else {
            return Err(SQLITE_MISUSE);
        };
        let Some(old) = guard.as_mut() else {
            return Err(SQLITE_MISUSE);
        };
        for i in 1..=old.parameters_count().min(fresh.parameters_count()) {
            if let Some(i) = NonZero::new(i) {
                let _ = fresh.bind_at(i, old.parameter_value(i));
            }
        }
        *guard = Some(fresh);
        *self.sort.borrow_mut() = new_sort;
        *self.buffered.borrow_mut() = None;
        self.state.set(StepState::Ready);
        Ok(())
    }

    /// `sqlite3_step()`.
    pub fn step(&self) -> i32 {
        self.conn.other.set(false);
        let begins = self.state.get() != StepState::Row;
        let code = self.step_known();
        // See [`Connection::following`].
        if begins
            && !matches!(code, SQLITE_ROW | SQLITE_DONE)
            && self.conn.other.take()
            && self.conn.open_again()
        {
            return self.step_known();
        }
        code
    }

    /// [`Self::step`] with the databases that are open.
    #[allow(clippy::too_many_lines)]
    fn step_known(&self) -> i32 {
        if self.is_null() {
            return SQLITE_MISUSE;
        }
        let stepping = self.stepping.get();
        let running = self.conn.rules.running.get();
        let run = || {
            if self.makes {
                self.step_made()
            } else {
                self.step_once()
            }
        };
        self.conn.caught(run).unwrap_or_else(|rc| {
            self.stepping.set(stepping);
            self.conn.rules.running.set(running);
            self.failed(rc, Some(self.conn.errmsg()))
        })
    }

    /// Steps a query that has a row to its next one, where that is all there is
    /// to do: none of what [`Self::step_once`] looks at can have changed. Returns
    /// what the step gave and whether that is a row with which all is done; the
    /// rest is left to it.
    fn next_row(&self) -> Option<(Result<bool, LimboError>, bool)> {
        if self.reading.is_lost() || self.buffered.borrow().is_some() {
            return None;
        }
        let mut guard = self.stmt.try_borrow_mut().ok()?;
        let stmt = guard.as_mut()?;
        let conn = &*self.conn;
        let _busy = BusyGuard::new(&conn.busy);
        self.stepping.set(self.stepping.get() + 1);
        let joined = self.joins(stmt).map(Joined::to);
        let outer = conn.rules.running.replace(true);
        let res = conn.stepped_on(stmt, false);
        conn.rules.running.set(outer);
        drop(joined);
        self.stepping.set(self.stepping.get() - 1);
        let is_row = matches!(res, Ok(true))
            && !conn.rules.has_installed.get()
            && !(self.stepping.get() == 0 && self.finalize_pending.get());
        if is_row {
            self.reading.gives();
            conn.set_error(SQLITE_ROW, None);
        }
        Some((res, is_row))
    }

    /// [`Self::step_once`] of a `CREATE` or `DROP`, which is prepared again when
    /// the schema isn't the one in which there was nothing to do.
    fn step_made(&self) -> i32 {
        let mut tries = 0;
        loop {
            let rc = self.step_once();
            if rc != SQLITE_SCHEMA || tries == nothing::MOST_TRIES {
                return rc;
            }
            tries += 1;
            if let Err(rc) = self.prepare_anew() {
                return rc;
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn step_once(&self) -> i32 {
        let mut stepped = None;
        if self.state.get() == StepState::Row && self.is_query && !collations::any() {
            match self.next_row() {
                Some((_, true)) => return SQLITE_ROW,
                Some((res, false)) => stepped = Some(res),
                None => {}
            }
        }
        if self.state.get() != StepState::Row {
            let engine = self.conn.engines.get();
            if self.engine.get() != engine {
                if let Err(code) = self.prepare_again(self.isexplain()) {
                    return self.failed(code, Some(self.conn.errmsg()));
                }
                self.engine.set(engine);
            }
            if let Err(code) = self.ask_again() {
                return code;
            }
        }
        let Ok(mut guard) = self.stmt.try_borrow_mut() else {
            return SQLITE_MISUSE;
        };
        let Some(stmt) = guard.as_mut() else {
            return SQLITE_MISUSE;
        };
        if self.state.get() == StepState::Row && stepped.is_none() && self.reading.is_lost() {
            let joined = self.joins(stmt).map(Joined::to);
            if let Some(again) = self.reading.again(stmt) {
                *stmt = again;
            } else {
                let _ = stmt.reset();
                drop((guard, joined));
                self.conn.rules.readings.ends(&self.reading);
                self.closes();
                return self.failed(SQLITE_ABORT_ROLLBACK, Some(errstr(SQLITE_ABORT_ROLLBACK)));
            }
        }
        // A halted statement is reset before it runs again (SQLite's
        // auto-reset).
        if self.state.get() == StepState::Halted {
            let _ = stmt.reset();
            *self.buffered.borrow_mut() = None;
            self.state.set(StepState::Ready);
        }
        if self.state.get() == StepState::Ready && !self.leaves_others {
            self.conn.forget_programs();
        }
        // The engine may prepare it again now.
        let engine = match self.state.get() {
            StepState::Ready => self.conn.engine(),
            _ if collations::any() => self.conn.engine(),
            _ => None,
        };
        let _preparing = engine.as_ref().map(dialect::preparing);
        // Advancing through already-buffered rows (normalized EXPLAIN or
        // SQLite-compatible custom-collation ORDER BY).
        if self.state.get() == StepState::Row {
            let more = self.buffered.borrow_mut().as_mut().map(|buf| {
                buf.cursor += 1;
                buf.cursor < buf.rows.len()
            });
            if let Some(more) = more {
                drop(guard);
                if more {
                    self.conn.set_error(SQLITE_ROW, None);
                    return SQLITE_ROW;
                }
                *self.buffered.borrow_mut() = None;
                self.state.set(StepState::Halted);
                self.closes();
                *self.result.borrow_mut() = LastError::default();
                self.conn.set_error(SQLITE_DONE, None);
                self.conn.settle();
                return SQLITE_DONE;
            }
        }
        if let (Some(p), StepState::Ready) = (&self.journal, self.state.get()) {
            let row = self.conn.journal_mode(p).and_then(|mode| {
                self.conn
                    .prepare_internal(&format!("SELECT '{mode}' AS journal_mode"))
                    .map_err(|rc| (rc, self.conn.errmsg()))
            });
            match row {
                Ok(s) => *stmt = s,
                Err(e) => return self.refused(e),
            }
        }
        if self.state.get() == StepState::Ready && self.as_written && is_checkpoint(self.text()) {
            let row = self.conn.wal_checkpoint(self.text()).and_then(|[b, l, c]| {
                let row = format!("SELECT {b} AS busy, {l} AS log, {c} AS checkpointed");
                let row = self.conn.prepare_internal(&row);
                row.map_err(|code| (code, self.conn.errmsg()))
            });
            match row {
                Ok(s) => *stmt = s,
                Err(e) => return self.refused(e),
            }
        }
        if self.state.get() == StepState::Ready && self.as_written && is_data_version(self.text()) {
            let schema = pragma_name(self.text()).map_or(String::new(), |(schema, _)| schema);
            let made = self.conn.data_version(&schema).and_then(|n| {
                self.conn
                    .prepare_internal(&format!("SELECT {n} AS data_version"))
                    .map_err(|code| (code, self.conn.errmsg()))
            });
            match made {
                Ok(s) => *stmt = s,
                Err(e) => return self.refused(e),
            }
        }
        if self.state.get() == StepState::Ready && self.damaged.replace(false) {
            match self.conn.prepare_engine(self.text()) {
                Ok((Some(s), _)) => *stmt = s,
                Ok((None, _)) => return SQLITE_MISUSE,
                Err(code) => return self.refused((code, self.conn.errmsg())),
            }
        }
        let starts = self.state.get() == StepState::Ready && crate::rtree::any();
        let running = starts.then(|| Running::new(conflict_of(self.text())));
        if self.state.get() == StepState::Ready && !self.leaves_others {
            let beside = self.conn.is_reading(0);
            match self.conn.exec_vtab_ddl(self.text(), beside) {
                Ok(true) => {
                    drop(guard);
                    self.state.set(StepState::Halted);
                    *self.result.borrow_mut() = LastError::default();
                    self.conn.set_error(SQLITE_DONE, None);
                    self.conn.settle();
                    return SQLITE_DONE;
                }
                Err((code, message)) => {
                    drop(guard);
                    return self.failed(code, message);
                }
                Ok(false) => {}
            }
            if let Some(iv) = self.conn.exec_incremental_vacuum(self.text()) {
                drop(guard);
                match iv {
                    Ok(0) => {
                        self.state.set(StepState::Halted);
                        *self.result.borrow_mut() = LastError::default();
                        self.conn.set_error(SQLITE_DONE, None);
                        self.conn.settle();
                        return SQLITE_DONE;
                    }
                    Ok(n) => {
                        let rows = vec![Vec::new(); n];
                        *self.buffered.borrow_mut() = Some(BufferedRows::new(&self.conn, rows));
                        self.state.set(StepState::Row);
                        *self.result.borrow_mut() = LastError::default();
                        self.conn.set_error(SQLITE_ROW, None);
                        self.conn.settle();
                        return SQLITE_ROW;
                    }
                    Err((code, message)) => return self.failed(code, message),
                }
            }
            match self.conn.prepare_vacuum(self.text()) {
                Ok(true) => {
                    drop(guard);
                    self.state.set(StepState::Halted);
                    *self.result.borrow_mut() = LastError::default();
                    self.conn.set_error(SQLITE_DONE, None);
                    return SQLITE_DONE;
                }
                Err((code, message)) => {
                    drop(guard);
                    return self.failed(code, message);
                }
                Ok(false) => {}
            }
        }
        let mut begun = None;
        if self.state.get() == StepState::Ready {
            let files = self.opens.is_some() || starts_with_keyword(self.text(), b"vacuum");
            if self.as_written {
                let ran = if files {
                    let opens = self.opens.as_ref();
                    self.conn.run_on_file(stmt, self.text(), opens)
                } else {
                    self.conn.savepoint(stmt, self.text())
                };
                match ran {
                    Ok(true) => {
                        self.state.set(StepState::Halted);
                        *self.result.borrow_mut() = LastError::default();
                        self.conn.set_error(SQLITE_DONE, None);
                        return SQLITE_DONE;
                    }
                    Ok(false) => {}
                    Err(e) => return self.refused(e),
                }
            }
            let change = self.change.as_ref();
            let change = change.filter(|_| !(self.makes && nothing::is(stmt)));
            match self.conn.begin_change(change, stmt, self.text()) {
                Ok(b) => begun = b,
                Err(e) => return self.refused(e),
            }
            if let Some(change) = change {
                if let Err(e) = self.conn.keeps_collations(change, begun.as_ref()) {
                    drop(guard);
                    let failure = self.conn.error_in(e, self.text());
                    let (code, message) = match &begun {
                        Some(b) => self.conn.end_change(change, b, Err(failure.clone())),
                        None => Err(failure.clone()),
                    }
                    .err()
                    .unwrap_or(failure);
                    return self.failed(code, message);
                }
            }
        }
        let rec_dml = if self.state.get() == StepState::Ready {
            match self.conn.pre_dml_recursive(self.text()) {
                Ok(r) => r,
                Err((code, message)) => {
                    if let (Some(change), Some(begun)) = (&self.change, begun) {
                        let _ = self
                            .conn
                            .end_change(change, &begun, Err((code, message.clone())));
                    }
                    drop(guard);
                    return self.failed(code, message);
                }
            }
        } else {
            None
        };
        if self.state.get() == StepState::Ready {
            self.conn.rules.clear_distinct_seen();
            if let Err((code, message)) = self
                .conn
                .check_access(self.text(), stmt.get_program().is_readonly())
            {
                if let Some(r) = rec_dml {
                    let _ = self.conn.post_dml_recursive(r, false);
                }
                if let (Some(change), Some(begun)) = (&self.change, begun) {
                    let _ = self
                        .conn
                        .end_change(change, &begun, Err((code, message.clone())));
                }
                drop(guard);
                return self.failed(code, message);
            }
        }
        let _busy = BusyGuard::new(&self.conn.busy);
        self.stepping.set(self.stepping.get() + 1);
        let mut first = self.state.get() == StepState::Ready;
        let query_mode = stmt.get_query_mode();
        let sort_plan = if self.state.get() == StepState::Ready
            && matches!(query_mode, tc::QueryMode::Normal)
        {
            self.sort.borrow().clone()
        } else {
            None
        };
        let reverse_unordered = self.state.get() == StepState::Ready
            && matches!(query_mode, tc::QueryMode::Normal)
            && sort_plan.is_none()
            && self.conn.reverse_unordered_on()
            && is_unordered_select(self.text());
        let buffer_explain = self.state.get() == StepState::Ready
            && matches!(
                query_mode,
                tc::QueryMode::Explain | tc::QueryMode::ExplainQueryPlan { .. }
            );
        let begins = self.state.get() == StepState::Ready;
        let beside = self.conn.is_reading(0);
        let joined = self.joins(stmt).map(Joined::to);
        let outer = self.conn.rules.running.replace(true);
        let returned = self.conn.rules.returned_count.get();
        let mut res = if buffer_explain || sort_plan.is_some() || reverse_unordered {
            let mut rows: Vec<Vec<tc::Value>> = Vec::new();
            let drain = loop {
                match self.conn.stepped_on(stmt, std::mem::take(&mut first)) {
                    Ok(true) => {
                        if let Some(row) = stmt.row() {
                            rows.push((0..row.len()).map(|i| row.get_value(i).clone()).collect());
                        }
                    }
                    Ok(false) => break Ok(()),
                    Err(e) => break Err(e),
                }
            };
            match drain {
                Ok(()) => {
                    let final_rows = if buffer_explain {
                        views::given_rows(&mut rows);
                        match query_mode {
                            tc::QueryMode::Explain => {
                                if let Some(engine) = self.conn.engine() {
                                    explain::normalize_explain(&engine, rows)
                                } else {
                                    rows
                                }
                            }
                            tc::QueryMode::ExplainQueryPlan { .. } => explain::normalize_eqp(rows),
                            tc::QueryMode::Normal => rows,
                        }
                    } else if let Some(plan) = &sort_plan {
                        sorter::sort_rows(
                            rows,
                            plan,
                            |name| self.conn.rules.collation(name),
                            || with_scope(|cx| cx.is_some_and(|c| c.has_exception())),
                        )
                    } else {
                        if reverse_unordered {
                            rows.reverse();
                        }
                        rows
                    };
                    if final_rows.is_empty() {
                        *self.buffered.borrow_mut() = None;
                        Ok(false)
                    } else {
                        *self.buffered.borrow_mut() =
                            Some(BufferedRows::new(&self.conn, final_rows));
                        Ok(true)
                    }
                }
                Err(e) => Err(e),
            }
        } else {
            let ready = self.state.get() == StepState::Ready;
            let readings = &self.conn.rules.readings;
            let written = if ready {
                self.conn.beside_queries(stmt)
            } else {
                None
            };
            let mut res = if let Some(done) = written {
                done.map(|rows| {
                    let any = !rows.is_empty() && begun.is_none();
                    if any {
                        *self.buffered.borrow_mut() = Some(BufferedRows::new(&self.conn, rows));
                    }
                    any
                })
            } else {
                let res = if ready {
                    readings.begins(&self.reading, stmt);
                    self.conn.beside_rollback(self.text(), || {
                        self.conn.first_step(stmt, beside, Some(&self.reading))
                    })
                } else {
                    let step = || self.conn.stepped_on(stmt, first);
                    stepped.take().unwrap_or_else(step)
                };
                if matches!(res, Ok(true)) {
                    if ready {
                        readings.begins(&self.reading, stmt);
                    }
                    self.reading.gives();
                } else {
                    readings.ends(&self.reading);
                }
                res
            };
            while begun.is_some() && matches!(res, Ok(true)) {
                // It has no rows for the caller, and its transaction ends here.
                res = self.conn.stepped(stmt);
            }
            if let Err(ref err) = res {
                if self.state.get() == StepState::Ready
                    && is_integrity_pragma(self.text())
                    && (matches!(err, LimboError::Corrupt(_))
                        || err.sqlite_extended_result_code() & 0xff == SQLITE_CORRUPT)
                {
                    let rows = vec![vec![tc::Value::build_text(err.to_string())]];
                    *self.buffered.borrow_mut() = Some(BufferedRows::new(&self.conn, rows));
                    res = Ok(true);
                }
            }
            res
        };
        self.conn.rules.running.set(outer);
        self.conn.rules.copying.set(false);
        if let Some(rows) = self.conn.returned_since(returned) {
            // `RETURNING` of a statement on a view, which is done.
            if matches!(res, Ok(false)) {
                *self.buffered.borrow_mut() = Some(BufferedRows::new(&self.conn, rows));
                res = Ok(true);
            }
        }
        if let Some(name) = collations::missed() {
            let _ = stmt.reset();
            res = Err(collations::unknown(&name));
        }
        drop(joined);
        self.stepping.set(self.stepping.get() - 1);
        if res.is_ok() {
            self.conn.count_moved(running.as_ref());
        }
        if res.is_ok() && !self.leaves_others {
            self.conn.note_attach_or_detach(self.text());
        }
        let mut res = res.map_err(|e| self.conn.error_in(e, self.text()));
        if let (Some(change), Some(begun)) = (&self.change, begun) {
            if res.is_err() {
                let _ = stmt.reset();
            }
            res = self.conn.end_change(change, &begun, res);
        }
        if matches!(&res, Err((code, _)) if code & 0xff == SQLITE_CORRUPT) {
            // The program of these pragmas goes on with a last row then
            // (`P3` of its `OP_Init`).
            if let Some(name) = check_name(self.text()) {
                let text = text_of(&errstr(SQLITE_CORRUPT));
                let row = self
                    .conn
                    .prepare_internal(&format!("SELECT '{text}' AS {name}"));
                if let Ok(mut row) = row {
                    if matches!(step_blocking(&mut row), Ok(true)) {
                        *stmt = row;
                        self.damaged.set(true);
                        res = Ok(true);
                    }
                }
            }
        }
        drop(guard);
        if let Some(r) = rec_dml {
            if let Err(err) = self.conn.post_dml_recursive(r, res.is_ok()) {
                res = Err(err);
            }
        }
        if matches!(res, Ok(false)) {
            let nothing = self.makes && self.with(|s| nothing::is(s)) == Some(true);
            if nothing && self.with(|s| nothing::is_stale(s)) == Some(true) {
                self.closes();
                self.conn.settle();
                return self.failed(SQLITE_SCHEMA, None);
            }
            if self.makes && !nothing {
                self.conn.sync_vtab_shadow(self.text());
            }
            if !self.is_query && !nothing {
                self.conn.maybe_auto_vacuum(self.text());
            }
            self.closes();
            if !self.is_query && is_begin_exclusive(self.text()) {
                if let Some(name) = &self.conn.shared {
                    if !self.conn.get_autocommit() {
                        set_shared_exclusive(name, std::ptr::from_ref(&*self.conn) as usize);
                    }
                }
            }
            self.conn.settle();
        }
        let row = matches!(res, Ok(true));
        let rc = match res {
            Ok(true) => {
                self.opens();
                if let Some(conn) = self.conn.engine().filter(|_| begins) {
                    self.conn.lay_main_aside(&conn);
                }
                self.state.set(StepState::Row);
                self.conn.set_error(SQLITE_ROW, None);
                SQLITE_ROW
            }
            Ok(false) => {
                self.state.set(StepState::Halted);
                *self.result.borrow_mut() = LastError::default();
                self.conn.set_error(SQLITE_DONE, None);
                SQLITE_DONE
            }
            Err((code, message)) => {
                self.closes();
                self.failed(code, message)
            }
        };
        if !row {
            if rc == SQLITE_DONE && !self.is_query && is_begin_exclusive(self.text()) {
                if let Some(name) = &self.conn.shared {
                    if !self.conn.get_autocommit() {
                        set_shared_exclusive(name, std::ptr::from_ref(&*self.conn) as usize);
                    }
                }
            }
            self.conn.settle();
            if !self.leaves_others && starts_with_keyword(self.text(), b"detach") {
                self.conn.detached();
            }
        }
        if self.stepping.get() == 0 && self.finalize_pending.get() {
            self.finalize();
        }
        rc
    }

    /// Ends the current run with an error.
    fn failed(&self, code: i32, message: Option<Vec<u8>>) -> i32 {
        self.state.set(StepState::Halted);
        *self.result.borrow_mut() = LastError {
            code,
            message: message.clone(),
        };
        self.conn.set_error(code, message);
        code
    }

    /// Notes that the run failed before the engine's statement began.
    fn refused(&self, (code, message): (i32, Vec<u8>)) -> i32 {
        self.failed(code, Some(message))
    }

    /// Ends the current run (`sqlite3VdbeReset`): the outcome of the run
    /// becomes the connection's last error and is returned.
    fn end_run(&self) -> i32 {
        if self.state.get() == StepState::Ready {
            return SQLITE_OK;
        }
        let last = std::mem::take(&mut *self.result.borrow_mut());
        let rc = last.code;
        self.conn.set_error(last.code, last.message);
        self.state.set(StepState::Ready);
        rc
    }

    /// The engine's connection when the statement must not end the transaction
    /// it runs in: another query is open, or it began before the `BEGIN` of the
    /// application. The engine would end that one, with what it wrote.
    fn joins(&self, stmt: &tc::Statement) -> Option<Arc<tc::Connection>> {
        if self.implicit.get() && !self.conn.get_autocommit() {
            return self.conn.engine();
        }
        self.conn.joins(stmt, u32::from(self.holds_read.get()))
    }

    /// Notes that the query is open.
    fn opens(&self) {
        if !self.holds_read.replace(true) {
            self.implicit.set(self.conn.get_autocommit());
            self.conn.open.set(self.conn.open.get() + 1);
        }
    }

    /// Notes that the query, if it was open, isn't any more.
    fn closes(&self) {
        if self.holds_read.replace(false) {
            self.implicit.set(false);
            self.conn.open.set(self.conn.open.get() - 1);
        }
    }

    /// `sqlite3_reset()`.
    pub fn reset(&self) -> i32 {
        if self.is_null() {
            return SQLITE_OK;
        }
        if self.stepping.get() > 0 {
            return SQLITE_MISUSE;
        }
        if self.state.get() == StepState::Ready && self.is_query {
            // It hasn't run since it was prepared or reset.
            return SQLITE_OK;
        }
        let ended = self.state.get() == StepState::Halted;
        let _busy = BusyGuard::new(&self.conn.busy);
        *self.buffered.borrow_mut() = None;
        self.conn.rules.readings.ends(&self.reading);
        let res = self.with(|stmt| {
            let _joined = self.joins(stmt).map(Joined::to);
            panics::call(|| stmt.reset())
        });
        self.closes();
        let Some(res) = res else {
            return SQLITE_MISUSE;
        };
        let rc = self.end_run();
        // The step that ended it has given up the locks.
        if !(ended && self.conn.holds_nothing()) {
            self.conn.settle();
        }
        match res {
            Err(err) if rc == SQLITE_OK => self.conn.fail(err),
            Ok(()) | Err(_) => rc,
        }
    }

    /// `sqlite3_finalize()`; the statement becomes NULL.
    pub fn finalize(&self) {
        if self.is_null() {
            return;
        }
        if self.stepping.get() > 0 {
            self.finalize_pending.set(true);
            return;
        }
        let Ok(mut guard) = self.stmt.try_borrow_mut() else {
            self.finalize_pending.set(true);
            return;
        };
        let stmt = guard.take();
        drop(guard);
        self.conn.rules.readings.ends(&self.reading);
        *self.buffered.borrow_mut() = None;
        self.finalize_pending.set(false);
        if let Some(mut stmt) = stmt {
            let _busy = BusyGuard::new(&self.conn.busy);
            let joined = self.joins(&stmt).map(Joined::to);
            let _ = panics::caught(|| {
                stmt.reset_best_effort();
                drop(stmt);
            });
            drop(joined);
            self.closes();
            self.end_run();
            self.conn.settle();
            self.conn.live.set(self.conn.live.get().saturating_sub(1));
        }
    }

    /// `sqlite3_clear_bindings()`.
    pub fn clear_bindings(&self) -> i32 {
        self.with(tc::Statement::clear_bindings)
            .map_or(SQLITE_MISUSE, |()| SQLITE_OK)
    }

    /// Binds `value` to parameter `idx` (`vdbeUnbind` checks included).
    fn bind(&self, idx: i64, value: tc::Value) -> i32 {
        if self.is_null() {
            return SQLITE_MISUSE;
        }
        if self.state.get() != StepState::Ready {
            self.conn.set_error(SQLITE_MISUSE, None);
            return SQLITE_MISUSE;
        }
        let count = self.bind_parameter_count();
        #[allow(clippy::cast_possible_truncation)]
        let idx = idx as c_int;
        let Some(index) = usize::try_from(idx)
            .ok()
            .filter(|&i| i <= usize::try_from(count).unwrap_or(0))
            .and_then(NonZero::new)
        else {
            self.conn.set_error(SQLITE_RANGE, None);
            return SQLITE_RANGE;
        };
        match self.with(|s| s.bind_at(index, value)) {
            Some(Ok(())) => SQLITE_OK,
            Some(Err(err)) => self.conn.fail(err),
            None => SQLITE_MISUSE,
        }
    }

    /// `sqlite3_bind_null()`.
    pub fn bind_null(&self, idx: i64) -> i32 {
        self.bind(idx, tc::Value::Null)
    }

    /// `sqlite3_bind_int64()`.
    pub fn bind_int(&self, idx: i64, v: i64) -> i32 {
        self.bind(idx, tc::Value::from_i64(v))
    }

    /// `sqlite3_bind_double()`.
    pub fn bind_double(&self, idx: i64, v: f64) -> i32 {
        self.bind(idx, tc::Value::Numeric(Numeric::Float(tc::Double::new(v))))
    }

    /// `sqlite3_bind_text(..., SQLITE_TRANSIENT)`.
    pub fn bind_text(&self, idx: i64, v: &[u8]) -> i32 {
        self.bind(idx, text_value(v))
    }

    /// `sqlite3_bind_blob(..., SQLITE_TRANSIENT)`.
    pub fn bind_blob(&self, idx: i64, v: &[u8]) -> i32 {
        if let Ok(value) = tc::Value::from_slice(v) {
            self.bind(idx, value)
        } else {
            self.conn.set_error(SQLITE_NOMEM, None);
            SQLITE_NOMEM
        }
    }

    /// `sqlite3_bind_parameter_count()`.
    pub fn bind_parameter_count(&self) -> i32 {
        self.with(|s| c_int::try_from(s.parameters_count()).unwrap_or(c_int::MAX))
            .unwrap_or(0)
    }

    /// `sqlite3_bind_parameter_index()` (0 when unknown).
    pub fn bind_parameter_index(&self, name: &[u8]) -> i32 {
        let name = text_of(until_nul(name));
        self.with(|s| {
            s.parameter_index(&name)
                .map_or(0, |i| c_int::try_from(i.get()).unwrap_or(0))
        })
        .unwrap_or(0)
    }

    /// `sqlite3_column_count()`.
    pub fn column_count(&self) -> i32 {
        self.with(|s| c_int::try_from(s.num_columns()).unwrap_or(c_int::MAX))
            .unwrap_or(0)
    }

    /// `sqlite3_data_count()`.
    pub fn data_count(&self) -> i32 {
        if self.state.get() == StepState::Row {
            self.column_count()
        } else {
            0
        }
    }

    /// `sqlite3_column_type()` (`SQLITE_NULL` out of range).
    pub fn column_type(&self, col: i32) -> i32 {
        self.with_value(col, |v| match v {
            tc::Value::Null => SQLITE_NULL,
            tc::Value::Numeric(Numeric::Integer(_)) => SQLITE_INTEGER,
            tc::Value::Numeric(Numeric::Float(_)) => SQLITE_FLOAT,
            tc::Value::Text(_) => SQLITE_TEXT,
            tc::Value::Blob(_) => SQLITE_BLOB,
        })
        .unwrap_or(SQLITE_NULL)
    }

    /// `sqlite3_column_int64()`.
    pub fn column_int64(&self, col: i32) -> i64 {
        self.with_value(col, |v| match v {
            tc::Value::Numeric(n) => numeric_int(*n),
            tc::Value::Text(t) => numeric_int(Numeric::from(t.as_str())),
            tc::Value::Blob(b) => numeric_int(Numeric::from(&*String::from_utf8_lossy(b))),
            tc::Value::Null => 0,
        })
        .unwrap_or(0)
    }

    /// `sqlite3_column_double()`.
    pub fn column_double(&self, col: i32) -> f64 {
        self.with_value(col, |v| match v {
            tc::Value::Numeric(n) => numeric_float(*n),
            tc::Value::Text(t) => numeric_float(Numeric::from(t.as_str())),
            tc::Value::Blob(b) => numeric_float(Numeric::from(&*String::from_utf8_lossy(b))),
            tc::Value::Null => 0.0,
        })
        .unwrap_or(0.0)
    }

    /// `sqlite3_column_text()` + `sqlite3_column_bytes()` (`None` for a NULL
    /// pointer).
    pub fn column_text(&self, col: i32) -> Option<Vec<u8>> {
        self.with_value(col, |v| match v {
            tc::Value::Null => None,
            tc::Value::Text(t) => Some(crate::rawtext::decode_str(t.as_str()).into_owned()),
            tc::Value::Blob(b) => Some(b.clone()),
            tc::Value::Numeric(_) => Some(v.to_string().into_bytes()),
        })
        .flatten()
    }

    /// `sqlite3_column_blob()` + `sqlite3_column_bytes()` (`None` for a NULL
    /// pointer, which includes zero-length BLOBs).
    pub fn column_blob(&self, col: i32) -> Option<Vec<u8>> {
        self.with_value(col, |v| {
            let bytes = match v {
                tc::Value::Null => return None,
                tc::Value::Text(t) => crate::rawtext::decode_str(t.as_str()).into_owned(),
                tc::Value::Blob(b) => b.clone(),
                tc::Value::Numeric(_) => v.to_string().into_bytes(),
            };
            (!bytes.is_empty()).then_some(bytes)
        })
        .flatten()
    }

    /// The value of column `col` of the current row (`null` without a row or
    /// out of range, whose `sqlite3_column_type()` is `SQLITE_NULL`), read in
    /// one look at the row and without a copy between. `string` makes the
    /// string of a `TEXT` or `BLOB`: the two extensions differ in whether a
    /// short one is interned. An empty `BLOB` is the interned empty string in
    /// both, as `sqlite3_column_blob()` returns `NULL` for it.
    pub fn column_zval(&self, col: i32, string: fn(&[u8]) -> ZStr) -> Value {
        self.with_value(col, |v| zval(v, string))
            .unwrap_or(Value::Null)
    }

    /// Gives [`Self::column_zval`] of all columns of the current row to `each`,
    /// which must not come back to this statement. False when there is no row.
    pub fn row_zvals(&self, string: fn(&[u8]) -> ZStr, each: &mut dyn FnMut(Value)) -> bool {
        if self.state.get() != StepState::Row {
            return false;
        }
        if let Some(buf) = self.buffered.borrow().as_ref() {
            let row = buf.rows.get(buf.cursor);
            row.into_iter()
                .flatten()
                .for_each(|v| each(zval(v, string)));
            return row.is_some();
        }
        let Ok(guard) = self.stmt.try_borrow() else {
            return false;
        };
        let row = guard.as_ref().and_then(tc::Statement::row);
        if let Some(row) = row {
            row.get_values().for_each(|v| each(zval(v, string)));
        }
        row.is_some()
    }

    /// The column number `col` names, if it is in range.
    fn column_index(&self, col: i32) -> Option<usize> {
        let col = usize::try_from(col).ok()?;
        (col < usize::try_from(self.column_count()).unwrap_or(0)).then_some(col)
    }

    /// `sqlite3_column_name()`.
    pub fn column_name(&self, col: i32) -> Option<Vec<u8>> {
        let col = self.column_index(col)?;
        let name = self.with(|s| s.get_column_name(col).as_bytes().to_vec())?;
        if name == b"busy_timeout" && starts_with_keyword(self.text(), b"pragma") {
            return Some(b"timeout".to_vec());
        }
        Some(name)
    }

    /// `sqlite3_column_decltype()`.
    pub fn column_decltype(&self, col: i32) -> Option<Vec<u8>> {
        let col = self.column_index(col)?;
        if self.isexplain() != 0 {
            return None;
        }
        self.with(|s| self.decltype(s, col))
            .flatten()
            .or_else(|| self.of_query(col, |s| self.decltype(s, 0)))
            .map(String::into_bytes)
    }

    /// The type of a column as its table has it. The engine writes the
    /// parentheses anew: `DECIMAL(10, 2)` has its blank from the table's text.
    fn decltype(&self, s: &tc::Statement, col: usize) -> Option<String> {
        let kind = s.get_column_decltype(col)?;
        let written = || {
            let origin = s.get_column_origin(col)?;
            let conn = self.conn.engine()?;
            let database = compat::quoted(&origin.database);
            let sql = pragmas::table_text(&conn, &database, &origin.table).ok()?;
            let mut all = texts::types(&sql).into_iter();
            let own = |n: &str| n.eq_ignore_ascii_case(&origin.column);
            all.find(|(name, _)| own(name)).map(|(_, kind)| kind)
        };
        let own = kind.contains(',').then(written).flatten();
        Some(own.filter(|k| !k.is_empty()).unwrap_or(kind))
    }

    /// `sqlite3_column_table_name()`.
    pub fn column_table_name(&self, col: i32) -> Option<Vec<u8>> {
        /// The engine has one name for the tables of all schemas.
        fn name(s: &tc::Statement, col: usize) -> Option<Vec<u8>> {
            let name = s.get_column_table_name(col)?;
            if name != "sqlite_schema" {
                return Some(name.as_bytes().to_vec());
            }
            let temp = s
                .get_column_origin(col)
                .is_some_and(|o| o.database == "temp");
            let name = if temp {
                "sqlite_temp_master"
            } else {
                "sqlite_master"
            };
            Some(name.as_bytes().to_vec())
        }
        let col = self.column_index(col)?;
        if starts_with_keyword(self.text(), b"pragma") {
            // Its rows are of a query that stands for it.
            return None;
        }
        self.with(|s| name(s, col))
            .flatten()
            .or_else(|| self.of_query(col, |s| name(s, 0)))
    }

    /// What `f` says of the first column of the query column `col` is, as in
    /// `SELECT (SELECT a FROM t)`: `SQLite` takes its origin from there.
    fn of_query<R>(&self, col: usize, f: impl FnOnce(&tc::Statement) -> Option<R>) -> Option<R> {
        if !self.sql.contains(&b'(') || self.isexplain() != 0 {
            return None;
        }
        let query = rewrite::scalar_query(std::str::from_utf8(self.text()).ok()?, col)?;
        let conn = self.conn.engine()?;
        let _preparing = dialect::preparing(&conn);
        f(&panics::call(|| conn.prepare(query)).ok()?)
    }

    /// `sqlite3_sql()`.
    pub fn sql(&self) -> Vec<u8> {
        if self.is_null() {
            return Vec::new();
        }
        self.sql.to_vec()
    }

    /// `sqlite3_expanded_sql()`: the text as given, with the bound values in
    /// place of the parameters. The engine expands its trimmed copy, so the
    /// whitespace around it comes from the text as given.
    pub fn expanded_sql(&self) -> Vec<u8> {
        self.with(|s| {
            // As [`in_order`] and [`without_index`] left it.
            let given = |sql: &str| {
                let end = sql.strip_suffix(';').unwrap_or(sql);
                let one = end.strip_suffix(joins::MARK);
                let one = one.map(|s| s.strip_suffix(';').unwrap_or(s));
                let two = one.unwrap_or(end).strip_suffix(collations::MARK);
                two.or(one).unwrap_or(sql).to_string()
            };
            let expanded = given(&turso_sqlite::expanded_sql(s));
            let trimmed = given(s.get_sql());
            match std::str::from_utf8(self.text())
                .ok()
                .and_then(|raw| raw.find(&trimmed).map(|at| (raw, at)))
            {
                Some((raw, at)) => {
                    let mut out = raw.as_bytes()[..at].to_vec();
                    out.extend_from_slice(expanded.as_bytes());
                    out.extend_from_slice(&raw.as_bytes()[at + trimmed.len()..]);
                    out
                }
                None => expanded.into_bytes(),
            }
        })
        .unwrap_or_default()
    }

    /// `sqlite3_stmt_readonly()`.
    pub fn readonly(&self) -> bool {
        if starts_with_keyword(self.text(), b"vacuum") {
            let name = compat::vacuumed(self.text(), &compat::tokens(self.text()));
            return name.is_some_and(|n| n.eq_ignore_ascii_case("temp"));
        }
        if self.journal.is_some() {
            return false;
        }
        // `SQLite` says that a `CREATE` or `DROP` writes whatever it finds, but
        // not of a trigger.
        let of_trigger = || {
            let all = compat::tokens(self.text());
            messages::object(&all, self.text()).is_some_and(|(kind, _)| kind == "trigger")
        };
        self.with(|s| s.get_program().is_readonly()).unwrap_or(true)
            && (!self.makes || of_trigger())
    }

    /// `sqlite3_stmt_busy()`.
    pub fn busy(&self) -> bool {
        !self.is_null() && self.state.get() == StepState::Row
    }

    /// `sqlite3_stmt_isexplain()`.
    pub fn isexplain(&self) -> i32 {
        self.with(|s| match s.get_query_mode() {
            tc::QueryMode::Normal => 0,
            tc::QueryMode::Explain => 1,
            tc::QueryMode::ExplainQueryPlan { .. } => 2,
        })
        .unwrap_or(0)
    }

    /// `sqlite3_stmt_explain()`: the statement is prepared again in `mode`
    /// (0 as written, 1 `EXPLAIN`, 2 `EXPLAIN QUERY PLAN`) and keeps its
    /// bindings, as `sqlite3Reprepare()` does; an `EXPLAIN` the text starts
    /// with no longer counts, as the parser ignores it when re-preparing. The
    /// engine fixes the mode of a statement when it prepares it, so the text
    /// prepared again starts with the keywords of the mode. Only a statement
    /// that is not running may change (`SQLITE_BUSY`).
    pub fn explain(&self, mode: i32) -> i32 {
        if self.is_null() {
            return SQLITE_MISUSE;
        }
        if mode == self.isexplain() {
            return SQLITE_OK;
        }
        if !(0..=2).contains(&mode) {
            return SQLITE_ERROR;
        }
        if self.state.get() != StepState::Ready || self.stepping.get() > 0 {
            return SQLITE_BUSY;
        }
        match self.prepare_again(mode) {
            Ok(()) => SQLITE_OK,
            Err(code) => code,
        }
    }

    /// `sqlite3_errcode(sqlite3_db_handle(stmt))`.
    pub fn db_errcode(&self) -> i32 {
        if self.is_null() {
            return errcode_null();
        }
        self.conn.errcode()
    }

    /// `sqlite3_errmsg(sqlite3_db_handle(stmt))`.
    pub fn db_errmsg(&self) -> Vec<u8> {
        if self.is_null() {
            return errmsg_null();
        }
        self.conn.errmsg()
    }
}

impl Drop for RawStatement {
    fn drop(&mut self) {
        self.conn.rules.readings.ends(&self.reading);
        if let Some(stmt) = self.stmt.get_mut().take() {
            if engine_tls_alive() {
                let joined = self.joins(&stmt).map(Joined::to);
                let _ = panics::caught(|| drop(stmt));
                drop(joined);
                self.closes();
                self.conn.settle();
            } else {
                std::mem::forget(stmt);
            }
            self.conn.live.set(self.conn.live.get().saturating_sub(1));
        }
    }
}

/// `sqlite3VdbeIntValue()` of a number: a REAL is truncated toward zero,
/// saturating (`doubleToInt64`).
#[allow(clippy::cast_possible_truncation)]
fn numeric_int(n: Numeric) -> i64 {
    match n {
        Numeric::Integer(i) => i,
        Numeric::Float(f) => f64::from(f) as i64,
    }
}

/// `sqlite3VdbeRealValue()` of a number.
#[allow(clippy::cast_precision_loss)]
fn numeric_float(n: Numeric) -> f64 {
    match n {
        Numeric::Integer(i) => i as f64,
        Numeric::Float(f) => f64::from(f),
    }
}

/// An open BLOB handle.
pub(crate) struct RawBlob {
    blob: RefCell<Option<tc::Blob>>,
    conn: Rc<Connection>,
}

impl std::fmt::Debug for RawBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawBlob")
            .field("open", &self.blob.borrow().is_some())
            .finish_non_exhaustive()
    }
}

impl RawBlob {
    /// `sqlite3_blob_bytes()`.
    pub fn bytes(&self) -> usize {
        self.blob.borrow().as_ref().map_or(0, tc::Blob::bytes)
    }

    /// `sqlite3_blob_read(blob, buf, len, offset)`.
    pub fn read(&self, buf: &mut [u8], offset: usize) -> i32 {
        let mut guard = self.blob.borrow_mut();
        let Some(blob) = guard.as_mut() else {
            return SQLITE_MISUSE;
        };
        if offset
            .checked_add(buf.len())
            .is_none_or(|end| end > blob.bytes())
        {
            self.conn.set_error(SQLITE_ERROR, None);
            return SQLITE_ERROR;
        }
        match panics::call(|| blob.read(offset, buf)) {
            Ok(()) => SQLITE_OK,
            Err(err) => self.conn.fail(err),
        }
    }

    /// `sqlite3_blob_write(blob, buf, len, offset)`.
    pub fn write(&self, buf: &[u8], offset: usize) -> i32 {
        let mut guard = self.blob.borrow_mut();
        let Some(blob) = guard.as_mut() else {
            return SQLITE_MISUSE;
        };
        if offset
            .checked_add(buf.len())
            .is_none_or(|end| end > blob.bytes())
        {
            self.conn.set_error(SQLITE_ERROR, None);
            return SQLITE_ERROR;
        }
        match panics::call(|| blob.write(offset, buf)) {
            Ok(()) => SQLITE_OK,
            Err(err) => self.conn.fail(err),
        }
    }

    /// `sqlite3_blob_close()`.
    pub fn close(&self) {
        let blob = self.blob.borrow_mut().take();
        if let Some(blob) = blob {
            if engine_tls_alive() {
                let _ = panics::caught(|| blob.close());
                self.conn.settle();
            } else {
                std::mem::forget(blob);
            }
            self.conn.live.set(self.conn.live.get().saturating_sub(1));
        }
    }
}

impl Drop for RawBlob {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::faults;

    fn open() -> Rc<Connection> {
        Connection::open(b":memory:", 0x2 | SQLITE_OPEN_CREATE).expect("open")
    }

    fn mode_of(db: &Rc<Connection>, sql: &str) -> Result<Vec<u8>, i32> {
        let s = db.prepare(sql.as_bytes())?;
        match s.step() {
            SQLITE_ROW => Ok(s.column_text(0).unwrap_or_default()),
            rc => Err(rc),
        }
    }

    /// An `INSERT` that changes one page, on a connection that has the pages in
    /// memory. `SQLite` reads the change counter and writes as much; it has the
    /// page for the journal in memory too, which the engine does not tell us.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_transaction_reads_and_writes_no_more_than_it_has_to() {
        let dir = std::env::temp_dir().join(format!("ffi_calls_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        for (mode, calls) in [("delete", (3, 3)), ("wal", (0, 1))] {
            let file = dir.join(mode);
            let name = file.as_os_str().as_encoded_bytes();
            let db = Connection::open(name, 0x2 | SQLITE_OPEN_CREATE).expect("open");
            mode_of(&db, &format!("PRAGMA journal_mode={mode}")).expect("set");
            db.exec(b"CREATE TABLE t(a); INSERT INTO t VALUES (1)")
                .expect("made");
            for _ in 0..5 {
                let before = faults::CALLS.get();
                db.exec(b"INSERT INTO t VALUES (2)").expect("written");
                let after = faults::CALLS.get();
                assert_eq!((after.0 - before.0, after.1 - before.1), calls, "{mode}");
            }
            let before = faults::CALLS.get();
            let sum = mode_of(&db, "SELECT sum(a) FROM t").expect("read");
            assert_eq!(sum, b"11");
            let read = u32::from(mode == "delete");
            assert_eq!(faults::CALLS.get(), (before.0 + read, before.1), "{mode}");
            db.close();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whatever goes wrong while a statement changes the file, once or for good,
    /// a connection that still has a `SELECT` open reads what the file has, or
    /// nothing. When the `SELECT` has ended, it goes on. No file is damaged.
    #[test]
    #[cfg(target_os = "linux")]
    fn no_connection_goes_on_with_what_is_gone() {
        const STATE: &str = "SELECT count(*) || ' ' || sum(k) FROM t";
        let dir = std::env::temp_dir().join(format!("ffi_lost_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let open = |file: &Path| {
            let name = file.as_os_str().as_encoded_bytes();
            Connection::open(name, 0x2 | SQLITE_OPEN_CREATE).expect("open")
        };
        let state = |db: &Rc<Connection>| mode_of(db, STATE);
        let template = dir.join("template");
        let db = open(&template);
        db.exec(
            b"PRAGMA page_size=1024; PRAGMA synchronous=OFF;
              CREATE TABLE t(id INTEGER PRIMARY KEY, v, k); CREATE INDEX tk ON t(k);
              CREATE TABLE log(x);
              WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 40)
              INSERT INTO t SELECT i, hex(zeroblob(200)), i * 7 % 41 FROM n",
        )
        .expect("made");
        db.close();
        let changes = [
            "INSERT INTO t VALUES (41, hex(zeroblob(3000)), 5)",
            "UPDATE t SET k = k + 1",
            "DELETE FROM t WHERE id > 10",
            "PRAGMA wal_checkpoint(TRUNCATE)",
            "PRAGMA journal_mode=wal",
            "PRAGMA journal_mode=delete",
        ];
        let modes = ["delete", "truncate", "persist", "memory", "off", "wal"];
        let mut refused = [0; 6];
        let each = (0..modes.len()).flat_map(|m| changes.map(|change| (m, change)));
        for (m, change) in each {
            let mode = modes[m];
            // Without a journal on the disk nobody can repair the file when it
            // cannot be done at once.
            let kept = !matches!(mode, "memory" | "off") || change.contains("journal_mode");
            let faults = (0..).flat_map(|n| [(n, 1), (n, 2), (n, 999)]);
            for (first, many) in faults.filter(|(_, many)| kept || *many == 1) {
                let case = format!("{mode}, {change}: {many} from {first}");
                let file = dir.join("db");
                for suffix in ["-journal", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(sibling(&file, suffix));
                }
                std::fs::copy(&template, &file).expect("copied");
                let db = open(&file);
                mode_of(&db, &format!("PRAGMA journal_mode={mode}")).expect("set");
                db.exec(b"INSERT INTO log VALUES (0)").expect("written");
                let before = state(&db).expect("read");
                // Without one the mode can be changed.
                let cursor = (!change.contains("journal_mode")).then(|| {
                    let cursor = db.prepare(b"SELECT id FROM t").expect("prepared");
                    assert_eq!(cursor.step(), SQLITE_ROW);
                    cursor
                });
                let (_, hit) = faults::with_writes(first, many, || db.exec(change.as_bytes()));
                let here = state(&db);
                let there = open(&file);
                let after = state(&there);
                if here.is_ok() {
                    assert_eq!(here, after, "{case}");
                } else {
                    refused[m] += 1;
                    assert!(hit, "{case}");
                }
                let mut written = usize::from(db.exec(b"INSERT INTO log VALUES (1)").is_ok());
                assert!(written == 1 || hit, "{case}");
                if let Some(cursor) = cursor {
                    let row = cursor.step();
                    assert_eq!(row == SQLITE_ROW, here.is_ok(), "{case} {row}");
                    assert!(db.get_autocommit(), "{case}");
                    cursor.finalize();
                }
                let now = state(&db).expect(&case);
                assert_eq!(state(&there).as_ref(), Ok(&now), "{case}");
                assert!(
                    after.as_ref().is_ok_and(|a| *a == now) || (after.is_err() && now == before),
                    "{case}"
                );
                db.exec(b"INSERT INTO log VALUES (2)").expect(&case);
                written += 2;
                db.close();
                let log = mode_of(&there, "SELECT count(*) FROM log").expect(&case);
                assert_eq!(text_of(&log), written.to_string(), "{case}");
                let sound = mode_of(&there, "PRAGMA integrity_check").expect(&case);
                assert_eq!(text_of(&sound), "ok", "{case}");
                there.close();
                if !hit && (many == 999 || !kept) {
                    break;
                }
            }
        }
        // The rule was needed.
        assert!(refused[..3].iter().all(|n| *n > 0), "{refused:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A page cannot be read while a statement of a transaction runs: nothing of
    /// the transaction stays, and no `COMMIT` puts half a statement into the
    /// file.
    #[test]
    fn a_transaction_with_a_read_that_failed_is_rolled_back() {
        let dir = std::env::temp_dir().join(format!("ffi_reads_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        for mode in ["delete", "wal"] {
            let file = dir.join(mode);
            let open = || {
                let name = file.as_os_str().as_encoded_bytes();
                Connection::open(name, 0x2 | SQLITE_OPEN_CREATE).expect("open")
            };
            let first = open();
            first.exec(b"PRAGMA page_size=1024").expect("set");
            mode_of(&first, &format!("PRAGMA journal_mode={mode}")).expect("set");
            first
                .exec(
                    b"PRAGMA synchronous=OFF; CREATE TABLE t(id INTEGER PRIMARY KEY, v, k);
                      CREATE INDEX tk ON t(k); CREATE TABLE log(x);
                      WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
                      INSERT INTO t SELECT i, hex(zeroblob(250)), i * 7 % 61 FROM n",
                )
                .expect("made");
            let state = "SELECT sum(k) || ' ' || (SELECT count(*) FROM log) FROM t";
            let mut failures = 0;
            for nth in 0.. {
                let before = mode_of(&first, state).expect("read");
                let db = open();
                db.exec(b"PRAGMA synchronous=OFF").expect("set");
                let begun = db.exec(b"BEGIN; INSERT INTO log VALUES (1)");
                begun.expect("begun");
                let update = b"UPDATE t SET k = k + 1";
                let (done, hit) = faults::with_a_bad_read(nth, || db.exec(update));
                if let Err((code, message)) = &done {
                    failures += 1;
                    assert!(hit && code & 0xff == SQLITE_IOERR, "{code} {message:?}");
                    let over = db.exec(b"COMMIT").expect_err("rolled back").1;
                    let over = over.expect("a message");
                    assert_eq!(over, b"cannot commit - no transaction is active");
                } else {
                    db.exec(b"COMMIT").expect("committed");
                }
                db.close();
                let after = mode_of(&first, state).expect("read");
                assert_eq!(after == before, done.is_err(), "{mode} {nth}");
                let sound = mode_of(&first, "PRAGMA integrity_check").expect("read");
                assert_eq!(String::from_utf8_lossy(&sound), "ok", "{mode} {nth}");
                if !hit {
                    break;
                }
            }
            assert!(failures > 10, "{mode} {failures}");
            first.close();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The threads of a server have connections of their own to one file.
    #[test]
    #[cfg(target_os = "linux")]
    fn connections_of_threads_keep_out_of_each_other_s_way() {
        const MANY: usize = 40;
        for mode in ["delete", "wal"] {
            let dir = std::env::temp_dir().join(format!("ffi_threads_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            let file = dir.join("a.db");
            let open = || {
                let name = file.as_os_str().as_encoded_bytes();
                let db = Connection::open(name, 0x2 | SQLITE_OPEN_CREATE).expect("open");
                db.busy_timeout(60_000);
                db.exec(b"PRAGMA synchronous=OFF").expect("set");
                db
            };
            let db = open();
            mode_of(&db, &format!("PRAGMA journal_mode={mode}")).expect("set");
            db.exec(b"CREATE TABLE n(v); INSERT INTO n VALUES (0); CREATE TABLE l(who)")
                .expect("made");
            std::thread::scope(|scope| {
                for who in 0..3 {
                    scope.spawn(move || {
                        let db = open();
                        for _ in 0..MANY {
                            db.exec(b"BEGIN IMMEDIATE").expect("begun");
                            let v = mode_of(&db, "SELECT v + 1 FROM n").expect("read");
                            let v = String::from_utf8_lossy(&v).into_owned();
                            let sql = format!("UPDATE n SET v = {v}; INSERT INTO l VALUES ({who})");
                            db.exec(sql.as_bytes()).expect("written");
                            db.exec(b"COMMIT").expect("committed");
                        }
                        db.close();
                    });
                }
            });
            let all = "SELECT v || ' ' || (SELECT count(*) FROM l) FROM n";
            let want = format!("{0} {0}", 3 * MANY);
            assert_eq!(mode_of(&db, all).expect("read"), want.as_bytes(), "{mode}");
            let sound = mode_of(&db, "PRAGMA integrity_check").expect("read");
            assert_eq!(sound, b"ok");
            db.close();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    /// The rows of a query, their columns joined with commas.
    fn rows_of(db: &Rc<Connection>, sql: &str) -> String {
        let s = db.prepare(sql.as_bytes()).expect(sql);
        let mut rows = Vec::new();
        while s.step() == SQLITE_ROW {
            let columns = (0..s.column_count()).map(|i| s.column_text(i));
            let texts: Vec<String> = columns
                .map(|c| c.map_or("-".into(), |c| c.escape_ascii().to_string()))
                .collect();
            rows.push(texts.join(","));
        }
        assert_eq!(db.errcode(), SQLITE_DONE, "{sql}");
        rows.join(" ")
    }

    /// Whether `sql` runs with the program it was compiled to before.
    fn is_kept(db: &Rc<Connection>, sql: &str) -> bool {
        db.prepare_kept(sql.as_bytes()).is_some()
    }

    /// The same after `sql` was prepared.
    fn keeps(db: &Rc<Connection>, sql: &str) -> bool {
        db.prepare(sql.as_bytes()).expect(sql);
        is_kept(db, sql)
    }

    /// `SQLITE_OPEN_READWRITE`.
    const READWRITE: i32 = 0x2;

    /// Whether the test has a process of its own; if not, it is run in one: a
    /// collation that another test names is there for every thread.
    fn is_alone(test: &str) -> bool {
        const ALONE: &str = "PHP_SQLITE_TEST_ALONE";
        if std::env::var_os(ALONE).is_some() {
            return true;
        }
        let tests = std::env::current_exe().expect("this program");
        let ran = std::process::Command::new(tests)
            .args(["--exact", &format!("ffi::tests::{test}")])
            .env(ALONE, "1")
            .output()
            .expect("run");
        let said = String::from_utf8_lossy(&ran.stdout);
        assert!(ran.status.success() && said.contains("1 passed"), "{said}");
        false
    }

    /// `first` prepares `sql` and closes; whether the next connection has the
    /// program of it.
    fn is_left(path: &Path, flags: i32, first: impl Fn(&Rc<Connection>), sql: &str) -> bool {
        let name = path.as_os_str().as_encoded_bytes();
        let db = Connection::open(name, READWRITE).expect("open");
        first(&db);
        db.prepare(sql.as_bytes()).expect(sql).step();
        assert!(db.engine().is_some());
        db.close();
        is_kept(&Connection::open(name, flags).expect("open"), sql)
    }

    /// What a connection compiled runs on the next one of the thread, unless it
    /// had something the next one doesn't have, or the other way round.
    #[test]
    fn a_program_outlives_its_connection() {
        /// PDO has one on each connection.
        struct AsksToAttach;
        impl AuthorizerFunction for AsksToAttach {
            fn wants_all(&self) -> bool {
                false
            }
            fn authorize(&self, _: i32, _: [Option<&[u8]>; 4]) -> i32 {
                SQLITE_OK
            }
        }
        if !is_alone("a_program_outlives_its_connection") {
            return;
        }
        let path = std::env::temp_dir().join(format!("php_sqlite_left_{}", std::process::id()));
        let other = path.with_extension("other");
        let run = |db: &Rc<Connection>, sql: &str| assert_eq!(db.exec(sql.as_bytes()), Ok(()));
        for path in [&path, &other] {
            let name = path.as_os_str().as_encoded_bytes();
            let db = Connection::open(name, READWRITE | SQLITE_OPEN_CREATE).expect("open");
            run(&db, "create table t(a); create index i on t(a)");
        }
        let sql = "select a from t where a like 'x'";
        let left = |sqls: &str| is_left(&path, READWRITE, |db| run(db, sqls), sql);
        assert!(left(""));
        // One database after the other, which may have the same schema.
        assert!(is_left(&other, READWRITE, |_| (), sql));
        run(
            &Connection::open(other.as_os_str().as_encoded_bytes(), READWRITE).expect("open"),
            "create table u(a)",
        );
        assert!(left(""));
        assert!(left("begin; insert into t values(1); commit"));
        let asks = |db: &Rc<Connection>| db.set_authorizer(Box::new(AsksToAttach));
        assert!(is_left(&path, READWRITE, asks, sql));
        assert!(left("pragma synchronous = off; pragma journal_mode = wal"));
        assert!(left("pragma journal_mode = delete"));
        // It reads the schema again, and leaves that one.
        assert!(!left("create table n(a)"));
        assert!(left(""));
        for setting in [
            "pragma foreign_keys = on",
            "pragma case_sensitive_like = on; pragma case_sensitive_like = off",
            "pragma recursive_triggers = on",
            "attach ':memory:' as m",
            "create temp table temporary(a)",
            "pragma writable_schema = on; pragma writable_schema = off",
        ] {
            // Nothing is there from before: one that has something of its own
            // leaves that as it is.
            assert!(is_left(&other, READWRITE, |_| (), "select a from u"));
            assert!(!left(setting), "{setting}");
            assert!(left(""), "{setting}");
        }
        let function = |db: &Rc<Connection>| {
            db.create_function(b"f", 1, 0, None);
        };
        assert!(is_left(&other, READWRITE, |_| (), "select a from u"));
        assert!(!is_left(&path, READWRITE, function, sql));
        assert!(!is_left(&path, SQLITE_OPEN_READONLY, |_| (), sql));
        // Nor does one take it that has something of its own.
        assert!(left(""));
        let db = Connection::open(path.as_os_str().as_encoded_bytes(), READWRITE).expect("open");
        function(&db);
        assert!(!is_kept(&db, sql));
        db.close();
        assert!(left(""));
        let open = |path: &Path| {
            Connection::open(path.as_os_str().as_encoded_bytes(), READWRITE).expect("open")
        };
        let prepares =
            |db: &Rc<Connection>, sql: &str| drop(db.prepare(sql.as_bytes()).expect(sql));
        // One of many instructions is not left, those before it are.
        let columns: Vec<String> = (0..100).map(|i| format!("c{i} unique")).collect();
        let wide = format!("create table wide({})", columns.join(", "));
        run(&open(&path), &wide);
        let long = "replace into wide(c0) values(1)";
        assert!(!is_left(&path, READWRITE, |db| prepares(db, sql), long));
        assert!(programs::has_left(sql.as_bytes()));
        // Of two connections at once the one leaves its programs whose schema was
        // read last, and what is left is of no use to the other.
        let (one, two) = (open(&path), open(&other));
        prepares(&one, "select 1 from t");
        prepares(&two, "select 1 from u");
        assert!(!programs::has_left(sql.as_bytes()), "of another database");
        prepares(&two, sql);
        two.close();
        assert!(programs::has_left(sql.as_bytes()) && !is_kept(&one, sql));
        prepares(&one, sql);
        one.close();
        assert!(is_kept(&open(&other), sql));
        for path in [path, other] {
            std::fs::remove_file(path).expect("removed");
        }
    }

    /// What is left doesn't hold the file, nor the connection.
    #[test]
    fn what_is_left_holds_no_file() {
        if !is_alone("what_is_left_holds_no_file") {
            return;
        }
        let path = std::env::temp_dir().join(format!("php_sqlite_let_go_{}", std::process::id()));
        let name = path.as_os_str().as_encoded_bytes();
        let db = Connection::open(name, READWRITE | SQLITE_OPEN_CREATE).expect("open");
        assert_eq!(db.exec(b"create table t(a unique, b)"), Ok(()));
        db.close();
        let db = Connection::open(name, READWRITE).expect("open");
        for sql in ["select * from t order by b", "insert into t values(1, 2)"] {
            db.prepare(sql.as_bytes()).expect(sql).step();
        }
        let conn = db.engine().expect("a connection");
        let (database, weak) = (Arc::downgrade(&conn.db), Arc::downgrade(&conn));
        drop(conn);
        db.close();
        drop(db);
        assert!(weak.upgrade().is_none() && database.upgrade().is_none());
        assert!(is_left(&path, READWRITE, |_| (), "select 1 from t"));
        std::fs::remove_file(path).expect("removed");
    }

    #[test]
    fn a_program_is_kept_until_something_changes() {
        let db = open();
        let run = |sql: &str| assert_eq!(db.exec(sql.as_bytes()), Ok(()), "{sql}");
        run(
            "create table t(a); create table log(a); create view v as select a from t;
            create trigger i instead of insert on v begin insert into log values(1); end",
        );
        let conn = db.engine().expect("a connection");
        let sql = "select 'x', a from t";
        assert!(keeps(&db, sql));
        for other in ["begin", "insert into t values(1)", "commit", "select 1"] {
            run(other);
            assert!(is_kept(&db, sql), "{other}");
        }
        for other in [
            "select 'X', a from t",
            "select 'x', a from t ",
            "select 'x'",
        ] {
            assert!(!is_kept(&db, other), "{other}");
        }
        // Each of what it depends on is looked at by itself.
        conn.with_schema_mut(|_| ()).expect("the schema");
        assert!(!is_kept(&db, sql));
        assert!(keeps(&db, sql));
        conn.set_foreign_keys_enabled(true);
        assert!(!is_kept(&db, sql));
        conn.set_foreign_keys_enabled(false);
        assert!(keeps(&db, sql));
        let other = db.prepare(b"pragma user_version").expect("prepare");
        assert!(!is_kept(&db, sql));
        assert!(keeps(&db, sql));
        assert_eq!(other.step(), SQLITE_ROW);
        assert!(!is_kept(&db, sql));
        drop(other);

        run("pragma writable_schema = on");
        let long = format!("select '{}'", "x".repeat(3000));
        for sql in [
            "select 1; select 2",
            "insert into v values(1)",
            "delete from sqlite_schema where 0",
            "pragma user_version",
            &long,
        ] {
            assert!(!keeps(&db, sql), "{sql}");
        }
        // The number of rows such a statement changed is not that of the next.
        let insert = "insert into t values(2)";
        assert!(keeps(&db, insert));
        run("delete from sqlite_schema where 0");
        assert_eq!(db.changes(), 0);
        let insert = db.prepare_kept(insert.as_bytes()).expect("kept");
        assert_eq!(insert.expect("prepare").step(), SQLITE_DONE);
        assert_eq!(db.changes(), 1);

        assert!(keeps(&db, sql));
        for n in 0..99 {
            assert!(keeps(&db, &format!("select {n}")));
        }
        assert!(!is_kept(&db, sql));
    }

    /// Where what a program was compiled for is not only in the schema of the one
    /// database, none is kept.
    #[test]
    fn no_program_is_kept_beside_other_databases() {
        struct Same;
        impl CollationFunction for Same {
            fn compare(&self, _: &[u8], _: &[u8]) -> i32 {
                0
            }
        }
        for (sql, kept) in [
            ("create table t(a)", true),
            ("create temp table t(a)", false),
            ("attach ':memory:' as o", false),
            ("create virtual table t using fts3(a)", false),
        ] {
            let db = open();
            assert_eq!(db.exec(sql.as_bytes()), Ok(()), "{sql}");
            assert_eq!(keeps(&db, "select 1"), kept, "{sql}");
        }
        let db = open();
        assert_eq!(
            db.create_collation(b"same", Some(Box::new(Same))),
            SQLITE_OK
        );
        assert!(!keeps(&db, "select 1"));
        // Nor before the database is made.
        let path = std::env::temp_dir().join(format!("php_sqlite_unmade_{}", std::process::id()));
        let db = Connection::open(path.to_string_lossy().as_bytes(), 0x6).expect("open");
        assert!(!keeps(&db, "select 1"));
        db.exec(b"create table t(a)").expect("made");
        assert!(keeps(&db, "select 1"));
        drop(db);
        // Nor before it is read.
        let db = Connection::open(path.to_string_lossy().as_bytes(), 0x6).expect("open");
        assert!(!keeps(&db, "select 1"));
        assert!(keeps(&db, "select * from t"));
        assert!(keeps(&db, "select 1"));
        drop(db);
        std::fs::remove_file(&path).expect("removed");
    }

    /// The programs don't keep a function that was replaced.
    #[test]
    fn a_replaced_function_is_let_go_at_once() {
        struct Function(Rc<Cell<u32>>);
        impl ScalarFunction for Function {
            fn call(&self, _: Vec<ArgValue>) -> FnResult {
                FnResult::Null
            }
        }
        impl Drop for Function {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let db = open();
        let gone = Rc::new(Cell::new(0));
        for replaced in 0..3 {
            let function = UserFunction::Scalar(Box::new(Function(Rc::clone(&gone))));
            assert_eq!(db.create_function(b"f", 0, 0, Some(function)), SQLITE_OK);
            assert_eq!(gone.get(), replaced);
            assert!(keeps(&db, "select f()"));
        }
    }

    /// Another connection changes the schema, and then another process, which here
    /// is one that writes a changed copy of the file over it.
    #[test]
    fn a_change_from_elsewhere_ends_what_is_kept() {
        let path = std::env::temp_dir().join(format!("php_sqlite_kept_{}", std::process::id()));
        let copy = path.with_extension("copy");
        let open = |name: &str| Connection::open(name.as_bytes(), 0x46).expect("open");
        let run = |db: &Rc<Connection>, sql: &str| assert_eq!(db.exec(sql.as_bytes()), Ok(()));
        let sql = "select * from t";
        let prepared = |db: &Rc<Connection>| Connection::prepare(db, sql.as_bytes()).expect(sql);
        let db = open(&path.to_string_lossy());
        run(&db, "create table t(a)");
        assert!(keeps(&db, sql));
        // It is prepared with the schema that is known, as in `SQLite`, and is
        // another one when it runs.
        let runs_with = |db: &Rc<Connection>, columns| {
            let stmt = prepared(db);
            assert_eq!(stmt.column_count(), columns - 1);
            assert_eq!(stmt.step(), SQLITE_DONE);
            assert_eq!(stmt.column_count(), columns);
            assert!(!is_kept(db, sql));
            assert!(keeps(db, sql));
            assert_eq!(prepared(db).column_count(), columns);
        };
        let other = open(&path.to_string_lossy());
        run(&other, "alter table t add column b");
        runs_with(&db, 2);
        drop(other);
        std::fs::copy(&path, &copy).expect("copied");
        let other = open(&copy.to_string_lossy());
        run(&other, "alter table t add column c");
        drop(other);
        std::fs::write(&path, std::fs::read(&copy).expect("read")).expect("written");
        runs_with(&db, 3);
        drop(db);
        for path in [path, copy] {
            std::fs::remove_file(path).expect("removed");
        }
        // Those that share their memory know it at once.
        let name = format!("file:kept{}?mode=memory&cache=shared", std::process::id());
        let (db, other) = (open(&name), open(&name));
        run(&db, "create table t(a)");
        assert!(keeps(&db, sql));
        run(&other, "alter table t add column b");
        assert_eq!(prepared(&db).column_count(), 2);
    }

    /// A row whose statement lost its transaction, or that was read before, is
    /// not to be had by a step of the engine alone.
    #[test]
    fn rows_read_before_are_not_stepped_to() {
        let db = open();
        db.exec(b"create table t(a); insert into t values(1), (2), (3)")
            .expect("made");
        let first = || {
            let stmt = db.prepare(b"select a from t").expect("prepare");
            assert_eq!(stmt.step(), SQLITE_ROW);
            stmt
        };
        assert!(first().next_row().is_some());
        db.exec(b"pragma reverse_unordered_selects = on")
            .expect("set");
        assert!(first().next_row().is_none());
        db.exec(b"pragma reverse_unordered_selects = off; begin; create table u(a)")
            .expect("begun");
        let stmt = first();
        db.exec(b"rollback").expect("rolled back");
        assert!(stmt.reading.is_lost());
        assert!(stmt.next_row().is_none());
    }

    /// The file is `SQLite`'s: two indexes of `t` name a collation the column
    /// doesn't have, and the key of `w`, a table without rowid, has NOCASE.
    #[test]
    fn what_is_sorted_by_another_collation_is_not_written() {
        struct Ci;
        impl CollationFunction for Ci {
            fn compare(&self, a: &[u8], b: &[u8]) -> i32 {
                a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()) as i32
            }
        }
        let own = include_bytes!("../tests/gaps/collation_in_indexes.db");
        let name = format!("collation_in_indexes_{}.db", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, own).unwrap();
        let file = path.to_str().unwrap().as_bytes();
        let db = Connection::open(file, 0x2).unwrap();
        db.create_collation(b"ci", Some(Box::new(Ci)));
        assert_eq!(rows_of(&db, "SELECT count(*) FROM t"), "5");
        let read_only = "can only be read: its index";
        let changes = "is not possible in this database: the";
        for (sql, why) in [
            ("INSERT INTO t(a) VALUES ('d')", read_only),
            ("REPLACE INTO t(id, a) VALUES (1, 'd')", read_only),
            ("UPDATE t SET a = 'd' WHERE id = 1", read_only),
            ("DELETE FROM t WHERE id = 1", read_only),
            ("REINDEX", read_only),
            ("PRAGMA integrity_check", read_only),
            ("VACUUM", changes),
            ("ALTER TABLE u ADD COLUMN z", changes),
            (
                "CREATE INDEX j ON t(a COLLATE ci)",
                "not supported in indexes",
            ),
        ] {
            let rc = db
                .prepare(sql.as_bytes())
                .map_or_else(|rc| rc, |s| s.step());
            assert_eq!(rc, SQLITE_ERROR, "{sql}");
            let message = String::from_utf8_lossy(&db.errmsg()).into_owned();
            assert!(message.contains(why), "{sql}: {message}");
            // Nothing of it is left open.
            assert!(db.get_autocommit(), "{sql}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), own);
        // One of the engine's own collations is no reason.
        assert_eq!(rows_of(&db, "SELECT count(*) FROM w"), "4");
        for sql in [
            "DROP INDEX i",
            "DROP INDEX k",
            "INSERT INTO t(a) VALUES ('d')",
        ] {
            assert_eq!(
                db.prepare(sql.as_bytes()).unwrap().step(),
                SQLITE_DONE,
                "{sql}"
            );
        }
        assert_eq!(rows_of(&db, "SELECT count(*) FROM t"), "6");
        // Without the collation the index of UNIQUE (b, a COLLATE ci) is left
        // alone; what has to compare by it fails.
        drop(db);
        let db = Connection::open(file, 0x2).unwrap();
        let sql = "SELECT id FROM t WHERE a = 'd'";
        let query = db.prepare(sql.as_bytes()).unwrap();
        assert_eq!(query.step(), SQLITE_ROW);
        assert_eq!(query.expanded_sql(), sql.as_bytes());
        drop(query);
        assert_eq!(rows_of(&db, "SELECT id FROM t WHERE b = 'x'"), "1 4");
        for sql in [
            "SELECT count(*) FROM t",
            "SELECT id FROM t ORDER BY a COLLATE ci",
            "DELETE FROM t WHERE id = 1",
            "UPDATE t SET b = 'y'",
        ] {
            assert!(db.prepare(sql.as_bytes()).is_err(), "{sql}");
            let message = String::from_utf8_lossy(&db.errmsg()).into_owned();
            assert_eq!(message, "no such collation sequence: ci", "{sql}");
        }
        drop(db);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
    }

    /// What stands for a view while a statement is prepared is not in the
    /// engine's schema afterwards, also after an error.
    #[test]
    fn nothing_stays_beside_a_view() {
        let db = open();
        let run = |sql: &str| db.exec(sql.as_bytes()).is_ok();
        assert!(run(
            "CREATE TABLE t(a, b); CREATE TABLE log(x); CREATE VIEW v AS SELECT a, b FROM t;
            CREATE TRIGGER l AFTER INSERT ON log BEGIN INSERT INTO v VALUES(new.x, 0); END;
            CREATE TRIGGER i INSTEAD OF INSERT ON v BEGIN INSERT INTO t VALUES(new.a, new.b); END;
            CREATE TRIGGER u INSTEAD OF UPDATE OF a ON v BEGIN UPDATE nope SET a = 1; END;"
        ));
        let conn = db.engine().expect("a connection");
        let schema = || {
            conn.with_schema(tc::MAIN_DB_ID, |schema| {
                let tables = schema.tables(tc::NamespaceId::ROOT);
                let tables = tables
                    .filter_map(|t| t.btree())
                    .map(|t| format!("{:?}", t.name));
                let triggers = schema.triggers(tc::NamespaceId::ROOT);
                let mut all: Vec<String> = tables.collect();
                all.extend(triggers.map(|t| format!("{} {:?} {:?}", t.name, t.time, t.commands)));
                all.sort();
                all
            })
        };
        let before = schema();
        for (sql, works) in [
            ("INSERT INTO v VALUES(1, 2)", true),
            ("INSERT INTO v VALUES(1, 2) RETURNING a, b || 'x'", true),
            ("INSERT INTO log VALUES(3)", true),
            ("INSERT INTO v VALUES(1)", false),
            ("INSERT INTO v VALUES(1, 2) RETURNING nope", false),
            ("UPDATE v SET a = 1", false),
            ("DELETE FROM v", false),
            (
                "CREATE TRIGGER i INSTEAD OF INSERT ON v BEGIN SELECT 1; END",
                false,
            ),
            ("ALTER TABLE t RENAME COLUMN a TO c", false),
            ("VACUUM", true),
        ] {
            assert_eq!(run(sql), works, "{sql}");
            assert_eq!(schema(), before, "{sql}");
            assert!(!db.rules.has_installed.get(), "{sql}");
            assert!(db.rules.made_trigger.borrow().is_none(), "{sql}");
        }
        assert!(!run("SELECT __ferric_returned(1)"));
        assert!(db.rules.returned.borrow().is_empty());
        let insert = db
            .prepare(b"INSERT INTO v VALUES(?, 'again')")
            .expect("prepare");
        assert_eq!(schema(), before);
        for _ in 0..2 {
            assert_eq!(insert.step(), SQLITE_DONE);
            insert.reset();
            // The engine prepares it again for the next run.
            assert!(run("CREATE TABLE n(a); DROP TABLE n"));
        }
        assert_eq!(schema(), before);
        assert_eq!(rows_of(&db, "SELECT count(*) FROM t"), "5");
    }

    #[test]
    fn joins_without_an_index_keep_the_order_of_the_first_table() {
        let db = open();
        db.exec(
            b"create table a(id integer primary key, k); create table b(id integer primary key, k);
              insert into a(k) values(3), (1), (2), (9), (null), (1);
              insert into b(k) values(1), (2), (null), (1), (3);",
        )
        .expect("tables");
        for (from, want) in [
            (
                "a left join b on a.k = b.k",
                "1,5 2,1 2,4 3,2 4,- 5,- 6,1 6,4",
            ),
            (
                "a left join b on (b.k = a.k)",
                "1,5 2,1 2,4 3,2 4,- 5,- 6,1 6,4",
            ),
            ("a join b on a.k = b.k and b.id > 1", "3,2 2,4 6,4 1,5"),
            (
                "a, b where a.k = b.k -- no index",
                "1,5 2,1 2,4 3,2 6,1 6,4",
            ),
        ] {
            let sql = format!("select a.id, b.id from {from}");
            assert_eq!(rows_of(&db, &sql), want, "{sql}");
            let s = db.prepare(sql.as_bytes()).expect("prepare");
            assert_eq!(s.sql(), sql.as_bytes());
            assert_eq!(s.expanded_sql(), sql.as_bytes());
        }
        let others = "select id from a where not exists (select 1 from b where b.k = a.k)";
        assert_eq!(rows_of(&db, others), "4 5");
        assert_eq!(
            rows_of(&db, "select count(*) from a full join b on a.k = b.k"),
            "9"
        );
    }

    #[test]
    fn casts_to_text_keep_bytes_where_no_sql_reads_them() {
        struct Same;
        impl ScalarFunction for Same {
            fn call(&self, args: Vec<ArgValue>) -> FnResult {
                let same = matches!(&args[..], [ArgValue::Text(a), ArgValue::Text(b)] if a == b);
                FnResult::Int(i64::from(same))
            }
        }
        let db = open();
        db.exec(b"create table t(id integer primary key, b, c integer)")
            .expect("table");
        db.exec(b"insert into t(b, c) values(cast(x'61ff' as text), cast('12' as text))")
            .expect("row");
        for name in [&b"regexp"[..], b"glob"] {
            let made = db.create_function(name, 2, 0, Some(UserFunction::Scalar(Box::new(Same))));
            assert_eq!(made, SQLITE_OK);
        }
        for (sql, want) in [
            (
                "select cast(x'ff' as text) regexp cast(x'ff' as text), cast(x'fe' as text) not glob cast(x'ff' as text)",
                "1,1",
            ),
            (
                "select cast(x'ff62' as text), hex(cast(x'e9' as varchar(3)))",
                "\\xffb,E9",
            ),
            ("select b, c, typeof(c) from t", "a\\xff,12,integer"),
            (
                "select typeof(cast(12 as text)), length(cast(x'c3a9ff' as text))",
                "text,2",
            ),
            ("select cast(id as text) as t from t where t = 1", "1"),
            (
                "select cast(id as text) from t where cast(id as text) = 1",
                "1",
            ),
            (
                "select cast(b as text) from t union select 'a' order by 1",
                "a a\\xff",
            ),
        ] {
            assert_eq!(rows_of(&db, sql), want, "{sql}");
        }
    }

    #[test]
    fn journal_pragmas_are_recognised_as_sqlite_parses_them() {
        let p = |m: Option<&str>| JournalPragma {
            schema: None,
            mode: m.map(str::to_string),
        };
        assert_eq!(journal_pragma(b"PRAGMA journal_mode"), Some(p(None)));
        assert_eq!(
            journal_pragma(b" /* c */ pragma Journal_Mode = 'WAL'; select 1"),
            Some(p(Some("WAL")))
        );
        assert_eq!(
            journal_pragma(b"PRAGMA journal_mode(\"delete\")"),
            Some(p(Some("delete")))
        );
        assert_eq!(
            journal_pragma(b"PRAGMA main.journal_mode=off").map(|j| j.schema),
            Some(Some("main".to_string()))
        );
        assert_eq!(
            journal_pragma(b"PRAGMA aux.journal_mode").map(|j| j.schema),
            Some(Some("aux".to_string()))
        );
        assert_eq!(journal_pragma(b"PRAGMA journal_size_limit"), None);
        assert_eq!(journal_pragma(b"SELECT 1"), None);
        assert_eq!(journal_mode_named(Some("w")), Some(JOURNAL_WAL));
        assert_eq!(journal_mode_named(Some("")), Some(JOURNAL_DELETE));
        assert_eq!(journal_mode_named(Some("PERS")), Some(1));
        assert_eq!(journal_mode_named(Some("wall")), None);
        assert_eq!(journal_mode_named(None), None);
    }

    #[test]
    fn sql_of_other_bytes_keeps_them_and_its_positions() {
        let sql = b"select 'a''\xe9', \"\xe9\" -- '\xe9\n; select 'b'";
        let (text, map) = engine_sql(sql, true);
        assert_eq!(
            text,
            "select 'a''\u{f00e9}', \"\u{fffd}\" -- '\u{fffd}\n; select 'b'"
        );
        let next = text.find("; select").expect("second statement") + 1;
        assert_eq!(&sql[sql_position(&map, next)..], b" select 'b'");
        let (text, _) = engine_sql(b"select 1 as '\xe9'", false);
        assert_eq!(text, "select 1 as '\u{fffd}'");
        // A string that is not closed is left for the engine to refuse.
        assert_eq!(engine_sql(b"select '\xe9", true).0, "select '\u{fffd}");
    }

    #[test]
    fn a_file_database_closes_as_sqlite_leaves_it() {
        let dir = std::env::temp_dir().join(format!("ffi_journal_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("j.db");
        let name = path.to_string_lossy().into_owned();
        let db = Connection::open(name.as_bytes(), 0x2 | SQLITE_OPEN_CREATE).expect("open");
        assert_eq!(
            db.exec(b"CREATE TABLE t(a); INSERT INTO t VALUES (1)"),
            Ok(())
        );
        assert_eq!(mode_of(&db, "PRAGMA journal_mode"), Ok(b"delete".to_vec()));
        assert_eq!(db.close(), SQLITE_OK);
        let header = std::fs::read(&path).expect("read");
        assert_eq!(&header[18..20], &[1, 1]);
        assert!(!sibling(&path, "-wal").exists());
        assert_eq!(
            std::fs::metadata(&path).expect("stat").permissions().mode() & 0o022,
            0
        );
        let db = Connection::open(name.as_bytes(), 0x2).expect("reopen");
        assert_eq!(mode_of(&db, "PRAGMA journal_mode=WAL"), Ok(b"wal".to_vec()));
        assert_eq!(db.exec(b"BEGIN"), Ok(()));
        assert_eq!(
            mode_of(&db, "PRAGMA journal_mode=delete"),
            Err(SQLITE_ERROR)
        );
        assert_eq!(
            db.errmsg(),
            b"cannot change out of wal mode from within a transaction"
        );
        assert_eq!(db.exec(b"COMMIT"), Ok(()));
        assert_eq!(db.close(), SQLITE_OK);
        assert_eq!(&std::fs::read(&path).expect("read")[18..20], &[2, 2]);
        assert!(!sibling(&path, "-wal").exists());
        let db = Connection::open(name.as_bytes(), 0x2).expect("reopen");
        assert_eq!(mode_of(&db, "PRAGMA journal_mode"), Ok(b"wal".to_vec()));
        assert_eq!(db.close(), SQLITE_OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_statement_that_only_sorts_needs_no_lock() {
        let dir = std::env::temp_dir().join(format!("ffi_sorts_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        for mode in ["wal", "delete"] {
            let path = dir.join(mode).to_string_lossy().into_owned();
            let open = || Connection::open(path.as_bytes(), 0x2 | SQLITE_OPEN_CREATE);
            let (one, two) = (open().expect("open"), open().expect("open"));
            let start = format!("PRAGMA journal_mode = {mode}; CREATE TABLE t(a)");
            assert_eq!(one.exec(start.as_bytes()), Ok(()));
            let first = |sql: &str| {
                let rows = one.prepare(sql.as_bytes()).expect(sql);
                assert_eq!(rows.step(), SQLITE_ROW, "{mode}: {sql}");
                rows.column_int64(0)
            };
            for n in 1..3 {
                let write = format!("BEGIN EXCLUSIVE; INSERT INTO t VALUES ({n})");
                assert_eq!(two.exec(write.as_bytes()), Ok(()));
                for sql in [
                    "SELECT 2 AS a UNION SELECT 1",
                    "SELECT 2 AS a UNION ALL SELECT 1 ORDER BY a",
                    "SELECT 1 INTERSECT SELECT 1",
                ] {
                    assert_eq!(first(sql), 1);
                }
                assert_eq!(two.exec(b"COMMIT"), Ok(()));
                // What was shown for them is not taken for the file.
                assert_eq!(first("SELECT count(*) FROM t"), n);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_read_without_the_lock_gets_it() {
        let dir = std::env::temp_dir().join(format!("ffi_unlocked_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("a.db").to_string_lossy().into_owned();
        let open = || Connection::open(path.as_bytes(), 0x2 | SQLITE_OPEN_CREATE).expect("open");
        let (one, two) = (open(), open());
        assert_eq!(one.exec(b"CREATE TABLE t(a)"), Ok(()));
        for (n, strict) in [(1, true), (2, false), (3, false)] {
            assert_eq!(two.exec(b"INSERT INTO t VALUES (1)"), Ok(()));
            one.strict.set(strict);
            let (stmt, _) = one.prepare_engine(b"SELECT count(*) FROM t").expect("read");
            let mut stmt = stmt.expect("a statement");
            // The engine knows no page any more, and [`Connection::ready`] was
            // not asked.
            one.engine()
                .expect("open")
                .get_pager()
                .clear_page_cache(false);
            let ran = one.stepped(&mut stmt);
            if strict {
                let why = ran.expect_err("refused").to_string();
                assert!(why.contains("without a lock"), "{why}");
            } else {
                assert!(ran.expect("a row"));
                let count = stmt.row().and_then(|r| r.get_value(0).as_int());
                assert_eq!(count, Some(n));
            }
            drop(stmt);
            one.settle();
            assert!(
                !one.files.borrow()[0]
                    .state
                    .holds(one.files.borrow()[0].hold.get())
                    .0
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_link_beside_the_database_is_not_followed() {
        let dir = std::env::temp_dir().join(format!("ffi_links_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        for (i, (mode, suffix)) in [("delete", "-journal"), ("wal", "-wal"), ("wal", "-shm")]
            .into_iter()
            .enumerate()
        {
            let (name, outside) = (path(&format!("{i}.db")), path(&format!("out{i}")));
            std::os::unix::fs::symlink(&outside, format!("{name}{suffix}")).expect("a link");
            let db = Connection::open(name.as_bytes(), 0x2 | SQLITE_OPEN_CREATE).expect("open");
            let sql = format!("PRAGMA journal_mode = {mode}; CREATE TABLE t(a)");
            let (code, message) = db.exec(sql.as_bytes()).expect_err("refused");
            assert_eq!(code & 0xff, SQLITE_CANTOPEN, "{suffix}");
            assert_eq!(
                message.as_deref(),
                Some(&b"unable to open database file"[..])
            );
            drop(db);
            assert!(!Path::new(&outside).exists(), "{suffix}");
            // A database that has pages, and a link that leads to a file.
            let (name, link) = (path(&format!("{i}b.db")), path(&format!("{i}b.db{suffix}")));
            let open = || Connection::open(name.as_bytes(), 0x2 | SQLITE_OPEN_CREATE);
            assert_eq!(open().expect("open").exec(sql.as_bytes()), Ok(()));
            for there in [false, true] {
                let _ = std::fs::remove_file(&link);
                if there {
                    std::fs::write(&outside, "text").expect("written");
                }
                std::os::unix::fs::symlink(&outside, &link).expect("a link");
                let db = open().expect("open");
                let (code, _) = db.exec(b"INSERT INTO t VALUES (1)").expect_err("refused");
                assert_eq!(code & 0xff, SQLITE_CANTOPEN, "{suffix}");
                drop(db);
                assert!(Path::new(&link).is_symlink(), "{suffix}");
                let text = std::fs::read(&outside).ok();
                assert_eq!(text.as_deref(), there.then_some(&b"text"[..]), "{suffix}");
            }
        }
        std::os::unix::fs::symlink(path("out"), path("copy.db-wal")).expect("a link");
        let db = Connection::open(path("a.db").as_bytes(), 0x2 | SQLITE_OPEN_CREATE).expect("open");
        assert_eq!(db.exec(b"CREATE TABLE t(a)"), Ok(()));
        let copy = |name: &str| db.exec(format!("VACUUM INTO '{}'", path(name)).as_bytes());
        assert!(copy("copy.db").is_err());
        assert!(!dir.join("out").exists());
        assert_eq!(copy("other.db"), Ok(()));
        let bytes = std::fs::read(path("other.db")).expect("a copy");
        assert_eq!(bytes[18..20], [1, 1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connections_of_one_process_are_as_independent_as_processes() {
        let dir = std::env::temp_dir().join(format!("ffi_own_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let open = |name: &str| {
            Connection::open(path(name).as_bytes(), 0x2 | SQLITE_OPEN_CREATE).expect("open")
        };
        let run = |db: &Rc<Connection>, sql: &str| {
            let text = |(_, m): Failure| text_of(&m.unwrap_or_default());
            db.exec(sql.as_bytes()).map_err(text)
        };
        let count = |db: &Rc<Connection>, table: &str| {
            let rows = db.prepare(format!("SELECT count(*) FROM {table}").as_bytes());
            let rows = rows.expect("prepared");
            assert_eq!(rows.step(), SQLITE_ROW);
            rows.column_int64(0)
        };
        let locked = Err("database is locked".to_string());
        for mode in ["wal", "delete"] {
            let (one, two) = (open(mode), open(mode));
            assert_eq!(run(&one, &format!("PRAGMA journal_mode = {mode}")), Ok(()));
            assert_eq!(run(&one, "CREATE TABLE t(a)"), Ok(()));
            assert_eq!(run(&two, "INSERT INTO t VALUES (1)"), Ok(()));
            assert_eq!(count(&one, "t"), 1);
            let three = open("other");
            assert_eq!(run(&three, "CREATE TABLE IF NOT EXISTS u(a)"), Ok(()));
            let attach = |name: &str| format!("ATTACH '{}' AS b", path(name));
            assert_eq!(run(&one, &attach("other")), Ok(()));
            assert_eq!(run(&one, "INSERT INTO b.u VALUES (2)"), Ok(()));
            assert_eq!(run(&one, "BEGIN; INSERT INTO b.u VALUES (3)"), Ok(()));
            assert_eq!(run(&three, "INSERT INTO u VALUES (4)"), locked);
            assert_eq!(run(&one, "ROLLBACK; DETACH b"), Ok(()));
            assert_eq!(run(&three, "DROP TABLE u"), Ok(()));
            // The file it has already.
            assert_eq!(run(&one, &attach(mode)), Ok(()));
            assert_eq!(run(&two, "INSERT INTO t VALUES (4)"), Ok(()));
            assert_eq!((count(&one, "b.t"), count(&one, "main.t")), (2, 2));
            assert_eq!(run(&one, "DETACH b"), Ok(()));
            assert_eq!((one.close(), two.close()), (SQLITE_OK, SQLITE_OK));
            assert_eq!(three.close(), SQLITE_OK);
            assert!(!sibling(&dir.join(mode), "-wal").exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `journal_mode` pragma naming no schema sets `temp` only once it is
    /// open: a pragma naming it opens it, as a temporary table does
    /// (php8.5's output for `new SQLite3("")`).
    #[test]
    fn a_pragma_without_schema_sets_temp_once_it_is_open() {
        let db = Connection::open(b"", 0x2 | SQLITE_OPEN_CREATE).expect("open");
        let modes: Vec<Vec<u8>> = [
            "PRAGMA journal_mode=persist",
            "PRAGMA temp.journal_mode",
            "PRAGMA journal_mode=truncate",
            "PRAGMA temp.journal_mode",
        ]
        .iter()
        .map(|q| mode_of(&db, q).expect("pragma"))
        .collect();
        assert_eq!(
            modes,
            [&b"persist"[..], b"delete", b"truncate", b"truncate"]
        );
        let db = Connection::open(b"", 0x2 | SQLITE_OPEN_CREATE).expect("open");
        assert_eq!(db.exec(b"CREATE TEMP TABLE x(a)"), Ok(()));
        assert_eq!(
            mode_of(&db, "PRAGMA journal_mode=persist"),
            Ok(b"persist".to_vec())
        );
        assert_eq!(
            mode_of(&db, "PRAGMA temp.journal_mode"),
            Ok(b"persist".to_vec())
        );
    }

    #[test]
    fn settings_are_told_from_what_reads_the_file() {
        for sql in [
            "PRAGMA foreign_keys = ON",
            " /* x */ pragma main.busy_timeout(5)",
            "PRAGMA Synchronous",
        ] {
            assert!(is_setting(sql.as_bytes()), "{sql}");
        }
        for sql in [
            "PRAGMA user_version",
            "PRAGMA main.table_info(foreign_keys)",
            "PRAGMA foreign_key_check",
            "SELECT 1",
            "PRAGMA",
        ] {
            assert!(!is_setting(sql.as_bytes()), "{sql}");
        }
    }

    #[test]
    fn statements_say_what_they_need() {
        let db = open();
        assert_eq!(db.exec(b"CREATE TABLE t(a)"), Ok(()));
        let conn = db.engine().expect("open");
        let need = |sql: &str| {
            let stmt = conn.prepare(sql).expect("prepared");
            Need::of(&stmt, sql.as_bytes(), tc::MAIN_DB_ID, "main")
        };
        for (sql, wanted) in [
            ("SELECT 1", Need::Nothing),
            ("SELECT * FROM t", Need::Read),
            ("INSERT INTO t VALUES (1)", Need::Write),
            ("EXPLAIN INSERT INTO t VALUES (1)", Need::Nothing),
            // The engine begins to write to `main`, and reads it for that.
            ("CREATE TEMP TABLE u(a)", Need::Read),
            ("CREATE TEMP TABLE u AS SELECT * FROM t", Need::Read),
            ("CREATE TABLE u(a)", Need::Write),
            ("VACUUM", Need::Write),
            ("PRAGMA user_version", Need::Read),
            ("PRAGMA user_version = 3", Need::Write),
            ("BEGIN", Need::Nothing),
            ("BEGIN IMMEDIATE", Need::Write),
            ("begin exclusive transaction", Need::Alone),
        ] {
            assert_eq!(need(sql), wanted, "{sql}");
        }
        assert_eq!(db.exec(b"BEGIN"), Ok(()));
        assert_eq!(need("COMMIT"), Need::Commit);
        assert_eq!(need("ROLLBACK"), Need::Nothing);
        for (sql, whole) in [("ROLLBACK", true), ("COMMIT", false), ("SELECT 1", false)] {
            let stmt = db.prepare_internal(sql).expect("prepared");
            assert_eq!(rolls_back(&stmt), whole, "{sql}");
        }
    }

    #[test]
    fn errstr_is_sqlite_s() {
        assert_eq!(errstr(SQLITE_OK), b"not an error");
        assert_eq!(errstr(SQLITE_ERROR), b"SQL logic error");
        assert_eq!(errstr(2), b"unknown error");
        assert_eq!(errstr(SQLITE_CANTOPEN), b"unable to open database file");
        assert_eq!(errstr(SQLITE_NOLFS), b"unknown error");
        assert_eq!(errstr(SQLITE_RANGE), b"column index out of range");
        assert_eq!(errstr(28), b"warning message");
        assert_eq!(errstr(29), b"unknown error");
        assert_eq!(errstr(SQLITE_ROW), b"another row available");
        assert_eq!(errstr(SQLITE_DONE), b"no more rows available");
        assert_eq!(errstr(SQLITE_ABORT_ROLLBACK), b"abort due to ROLLBACK");
        assert_eq!(errstr(SQLITE_CONSTRAINT | (8 << 8)), b"constraint failed");
        assert_eq!(errstr(-1), b"unknown error"); // -1 & 0xff is past the table
    }

    #[test]
    fn a_file_that_cannot_be_written_has_sqlites_code() {
        use std::io::ErrorKind;
        let of = |kind, what| {
            let e = tc::CompletionError::IOError(kind, what);
            error_state(LimboError::CompletionError(e))
        };
        assert_eq!(of(ErrorKind::StorageFull, "pwritev"), (SQLITE_FULL, None));
        assert_eq!(of(ErrorKind::StorageFull, "truncate"), (SQLITE_FULL, None));
        // SQLITE_IOERR_WRITE, _READ, _FSYNC and SQLITE_IOERR.
        assert_eq!(of(ErrorKind::FileTooLarge, "pwrite"), (778, None));
        assert_eq!(of(ErrorKind::QuotaExceeded, "pwritev"), (778, None));
        assert_eq!(of(ErrorKind::Other, "pread"), (266, None));
        assert_eq!(of(ErrorKind::Other, "sync"), (1034, None));
        assert_eq!(of(ErrorKind::Other, "remove_file"), (SQLITE_IOERR, None));
        assert_eq!(of(ErrorKind::NotFound, "open").0, SQLITE_CANTOPEN);
        let short = LimboError::CompletionError(tc::CompletionError::ShortWrite);
        assert_eq!(error_state(short), (SQLITE_FULL, None));
        assert_eq!(errstr(778), b"disk I/O error");
        assert_eq!(errstr(SQLITE_FULL), b"database or disk is full");
    }

    #[test]
    fn escape_q_doubles_quotes_and_stops_at_nul() {
        assert_eq!(escape_q(b"it's").as_deref(), Some(&b"it''s"[..]));
        assert_eq!(escape_q(b"a\0'b").as_deref(), Some(&b"a"[..]));
        assert_eq!(escape_q(b"").as_deref(), Some(&b""[..]));
    }

    #[test]
    fn a_statement_ends_at_its_own_semicolon() {
        for (sql, rest) in [
            ("select 1; ", " "),
            ("select 1; -- two", " -- two"),
            ("select 1; ; ", " ; "),
            ("select 1 -- two", ""),
            ("select ';' /* ; */", ""),
            ("/* x */ ; insert into t values(3);", ""),
            ("; -- a\n; select 1 /* b */; -- c\n ; ", " -- c\n ; "),
            (
                "create trigger r after insert on t begin -- c\n select 1; select 2; end; -- d",
                " -- d",
            ),
        ] {
            let end = tail_of(sql.as_bytes(), sql.len());
            assert_eq!(&sql[end..], rest, "{sql}");
        }
    }

    #[test]
    fn statements_run_and_report_sqlite_codes() {
        let db = open();
        assert_eq!(
            db.exec(b"CREATE TABLE t(a INTEGER, b TEXT); INSERT INTO t VALUES (1, 'x')"),
            Ok(())
        );
        let s = db.prepare(b"SELECT a, b FROM t").expect("prepare");
        assert_eq!(s.column_count(), 2);
        assert_eq!(s.column_name(1).as_deref(), Some(&b"b"[..]));
        assert_eq!(s.step(), SQLITE_ROW);
        assert_eq!(s.column_type(0), SQLITE_INTEGER);
        assert_eq!(s.column_int64(0), 1);
        assert_eq!(s.column_text(1).as_deref(), Some(&b"x"[..]));
        assert_eq!(s.step(), SQLITE_DONE);
        assert_eq!(db.errcode(), SQLITE_DONE);
        assert!(db.prepare(b"  -- nothing").expect("empty").is_null());
        let err = db.prepare(b"SELECT * FROM missing").expect_err("no table");
        assert_eq!(err, SQLITE_ERROR);
        assert_eq!(db.errmsg(), b"no such table: missing");
    }

    /// The process ends before each write in turn that gives the file pages of
    /// another size: the next one finds all rows, in the old pages or the new.
    #[test]
    fn a_process_that_dies_while_the_page_size_changes() {
        let dir = std::env::temp_dir().join(format!("php_sqlite_resize_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let (made, file) = (dir.join("made.db"), dir.join("a.db"));
        let open = |path: &Path| {
            let flags = 0x2 | SQLITE_OPEN_CREATE;
            Connection::open(path.as_os_str().as_encoded_bytes(), flags).expect("open")
        };
        let rows: Vec<String> = (0..300)
            .map(|i| format!("({i}, '{}')", "x".repeat(i * 9 % 5000)))
            .collect();
        let sql = format!(
            "create table t(a, b); create index i on t(b); insert into t values {}",
            rows.join(",")
        );
        assert_eq!(open(&made).exec(sql.as_bytes()), Ok(()));
        for size in [512, 65536] {
            let vacuum = format!("pragma page_size = {size}; vacuum");
            let mut sizes = Vec::new();
            for writes in 0.. {
                std::fs::copy(&made, &file).expect("copy");
                let db = open(&file);
                let (done, died) = crate::files::faults::with_writes(writes, u32::MAX, || {
                    let done = db.exec(vacuum.as_bytes());
                    drop(db);
                    done
                });
                assert_eq!(done.is_err(), died, "{writes} writes: {done:?}");
                let db = open(&file);
                let answer = |sql: &str| {
                    let s = db.prepare(sql.as_bytes()).expect("prepare");
                    assert_eq!(s.step(), SQLITE_ROW, "{sql} after {writes} writes");
                    text_of(&s.column_text(0).unwrap_or_default())
                };
                assert_eq!(answer("pragma integrity_check"), "ok", "{writes} writes");
                let all = answer("select count(*) || ' ' || sum(length(b)) from t");
                assert_eq!(all, "300 403650", "{writes} writes");
                sizes.push(answer("pragma page_size"));
                drop(db);
                std::fs::remove_file(&file).expect("remove");
                let _ = std::fs::remove_file(sibling(&file, "-journal"));
                if !died {
                    break;
                }
            }
            assert!(sizes.len() > 14, "{sizes:?}");
            assert_eq!(sizes.pop(), Some(size.to_string()));
            assert!(sizes.iter().all(|s| s == "4096"), "{sizes:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every kind of `VACUUM`, with one connection and beside another one.
    fn vacuums(name: &str) {
        let dir = std::env::temp_dir().join(format!("php_sqlite_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("directory");
        let file = dir.join("a.db");
        let open = || Connection::open(file.to_string_lossy().as_bytes(), 0x6).expect("open");
        let all = |db: &Rc<Connection>| {
            let rows = rows_of(db, "select count(*) || ' ' || sum(length(b)) from t");
            (rows, rows_of(db, "pragma integrity_check"))
        };
        for mode in ["delete", "wal"] {
            for size in [0, 512, 65536] {
                for others in [false, true] {
                    let case = format!("{mode}, {size}, {others}");
                    let db = open();
                    assert_eq!(rows_of(&db, &format!("pragma journal_mode = {mode}")), mode);
                    let made = "create table t(a integer primary key, b); create index i on t(b);
                        insert into t with recursive r(x) as (select 1 union all select x + 1
                        from r where x < 60) select x, hex(zeroblob(x * 20)) from r;
                        delete from t where a > 50";
                    db.exec(made.as_bytes()).expect(&case);
                    let other = others.then(open);
                    let had = ("50 51000".to_string(), "ok".to_string());
                    if let Some(other) = &other {
                        assert_eq!(all(other), had, "{case}");
                    }
                    let kept = db.prepare(b"select count(*) from t").expect(&case);
                    if size > 0 {
                        db.exec(format!("pragma page_size = {size}").as_bytes())
                            .expect(&case);
                    }
                    db.exec(b"vacuum").expect(&case);
                    assert_eq!(all(&db), had, "{case}");
                    let sizes = if mode == "wal" || size == 0 {
                        4096
                    } else {
                        size
                    };
                    let sizes = sizes.to_string();
                    assert_eq!(rows_of(&db, "pragma page_size"), sizes, "{case}");
                    assert_eq!(rows_of(&db, "pragma freelist_count"), "0", "{case}");
                    if let Some(other) = &other {
                        assert_eq!(all(other), had, "{case}");
                        assert_eq!(rows_of(other, "pragma page_size"), sizes, "{case}");
                        let more = other.exec(b"insert into t values(51, 'other')");
                        assert_eq!(more, Ok(()), "{case}");
                    }
                    // One that is opened now has the same.
                    let third = open();
                    let more = third.exec(b"insert into t values(53, 'third')");
                    assert_eq!(more, Ok(()), "{case}");
                    drop(third);
                    let more = db.exec(b"insert into t values(52, 'this')");
                    assert_eq!(more, Ok(()), "{case}");
                    let rows = 52 + i64::from(others);
                    assert_eq!(kept.step(), SQLITE_ROW, "{case}");
                    assert_eq!(kept.column_int64(0), rows, "{case}");
                    drop(kept);
                    if let Some(other) = &other {
                        assert_eq!(all(other).1, "ok", "{case}");
                        assert_eq!(other.exec(b"vacuum"), Ok(()), "{case}");
                    }
                    let now = all(&db);
                    db.close();
                    drop(other);
                    let db = open();
                    assert_eq!(all(&db), now, "{case}");
                    assert_eq!(rows_of(&db, "pragma page_size"), sizes, "{case}");
                    db.close();
                    let left: Vec<_> = std::fs::read_dir(&dir).expect("read").collect();
                    assert_eq!(left.len(), 1, "{case}: {left:?}");
                    std::fs::remove_file(&file).expect("remove");
                }
            }
        }
        // A transaction or a reader is in the way, and a VACUUM of nothing.
        let (db, other) = (open(), open());
        assert_eq!(db.exec(b"vacuum"), Ok(()));
        assert_eq!(rows_of(&db, "pragma page_count"), "1");
        db.exec(b"create table t(a); insert into t values(1), (2); pragma page_size = 512")
            .expect("made");
        let reading = other.prepare(b"select a from t").expect("select");
        assert_eq!(reading.step(), SQLITE_ROW);
        assert_eq!(db.exec(b"vacuum").map_err(|e| e.0), Err(SQLITE_BUSY));
        assert_eq!(reading.step(), SQLITE_ROW);
        drop(reading);
        assert_eq!(db.exec(b"begin; insert into t values(3)"), Ok(()));
        assert!(db.exec(b"vacuum").is_err());
        assert_eq!(db.exec(b"commit; vacuum"), Ok(()));
        assert_eq!(rows_of(&other, "select a from t"), "1 2 3");
        assert_eq!(rows_of(&other, "pragma page_size"), "512");
        drop((db, other));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_vacuum_is_seen_by_all_connections() {
        vacuums("vacuums");
        vacuums_of_two_files("two_files");
    }

    /// A connection with two files goes on when others have given both pages of
    /// another size.
    fn vacuums_of_two_files(name: &str) {
        let dir = std::env::temp_dir().join(format!("php_sqlite_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("directory");
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let open = |name| Connection::open(path(name).as_bytes(), 0x6).expect("open");
        let (a, b, both) = (open("a"), open("b"), open("a"));
        let made = b"create table t(a); insert into t values(1), (2)";
        assert_eq!((a.exec(made), b.exec(made)), (Ok(()), Ok(())));
        let attach = format!("attach '{}' as b", path("b"));
        assert_eq!(both.exec(attach.as_bytes()), Ok(()));
        let sum = "select sum(t.a) || ' ' || (select sum(a) from b.t) from t";
        let kept = both.prepare(sum.as_bytes()).expect("select");
        for (i, size) in [8192, 512, 1024].into_iter().enumerate() {
            let sized = format!("insert into t values(10); pragma page_size = {size}; vacuum");
            assert_eq!(a.exec(sized.as_bytes()), Ok(()), "{size}");
            assert_eq!(b.exec(sized.as_bytes()), Ok(()), "{size}");
            let now = 3 + 10 * (i + 1);
            assert_eq!(rows_of(&both, sum), format!("{now} {now}"), "{size}");
            assert_eq!(kept.step(), SQLITE_ROW, "{size}");
            assert_eq!(kept.reset(), SQLITE_OK, "{size}");
            assert_eq!(rows_of(&both, "pragma b.page_size"), size.to_string());
            let files = rows_of(&both, "select file from pragma_database_list");
            assert!(files.ends_with("/b"), "{files}");
        }
        assert_eq!(both.exec(b"insert into b.t values(7)"), Ok(()));
        assert_eq!(rows_of(&b, "select max(rowid) from t"), "6");
        drop((kept, both, a, b));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Where the system has no locks of open files, the connections of a process
    /// share an engine, and in WebAssembly that has no `VACUUM`.
    #[test]
    fn a_vacuum_is_seen_by_all_connections_that_share_an_engine() {
        crate::locks::as_elsewhere::run(|| {
            vacuums("vacuums_elsewhere");
            vacuums_of_two_files("two_files_elsewhere");
        });
    }

    /// The log a program left that was killed stays as it is when a connection
    /// that only reads is closed.
    #[test]
    fn a_connection_that_only_reads_leaves_the_log() {
        let dir = std::env::temp_dir().join(format!("php_sqlite_left_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory");
        let [there, left] = ["there.db", "left.db"].map(|name| dir.join(name));
        let open = |path: &Path, flags| {
            let name = path.to_string_lossy().into_owned();
            Connection::open(name.as_bytes(), flags).expect("open")
        };
        let db = open(&there, 0x6);
        db.exec(b"pragma journal_mode = wal; create table t(a); insert into t values(1)")
            .expect("made");
        for file in ["", "-wal"] {
            std::fs::copy(sibling(&there, file), sibling(&left, file)).expect("copied");
        }
        let files = || ["", "-wal"].map(|file| std::fs::read(sibling(&left, file)).ok());
        let before = files();
        let reads = open(&left, 0x1);
        assert_eq!(rows_of(&reads, "select a from t"), "1");
        drop(reads);
        assert!(before[1].is_some() && files() == before);
        let writes = open(&left, 0x6);
        assert_eq!(rows_of(&writes, "select a from t"), "1");
        drop(writes);
        assert!(files()[1].is_none());
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Opening reads the engine's log, which another connection has written:
    /// somebody else may have the file locked just then.
    #[test]
    fn a_locked_file_is_opened_where_connections_share_an_engine() {
        crate::locks::as_elsewhere::run(|| {
            let name = format!("php_sqlite_locked_{}.db", std::process::id());
            let path = std::env::temp_dir().join(name);
            let name = path.to_string_lossy().into_owned();
            let open = || Connection::open(name.as_bytes(), 0x6).expect("open");
            let a = open();
            a.exec(b"create table t(a); insert into t values(1)")
                .expect("made");
            let file = |path: &Path| {
                let mut options = std::fs::File::options();
                options.read(true).write(true).open(path)
            };
            let again = path.clone();
            let own = file(&path).expect("open");
            let outside = crate::locks::FileLock::new(own, Box::new(move || file(&again)));
            let mut hold = Hold::default();
            outside.share(&mut hold).expect("shared");
            outside.reserve(&mut hold, false).expect("reserved");
            outside.exclude().expect("exclusive");
            let b = open();
            let (code, _) = b.exec(b"insert into t values(2)").expect_err("written");
            assert_eq!(code, SQLITE_BUSY);
            outside.release(&mut hold, false).expect("released");
            assert_eq!(b.exec(b"insert into t values(2)"), Ok(()));
            assert_eq!(rows_of(&a, "select a from t"), "1 2");
            drop((a, b));
            let _ = std::fs::remove_file(&path);
        });
    }

    /// The database in memory has the file under its name, the other connection
    /// under a number: each has an engine of its own.
    #[test]
    fn a_file_a_database_in_memory_has_is_opened_by_another_connection() {
        let name = format!("php_sqlite_attached_{}.db", std::process::id());
        let path = std::env::temp_dir()
            .join(name)
            .to_string_lossy()
            .into_owned();
        let open = || Connection::open(path.as_bytes(), 0x6).expect("open");
        let made = open().exec(b"create table t(a); insert into t values(1)");
        assert_eq!(made, Ok(()));
        let memory = Connection::open(b":memory:", 0x6).expect("open");
        let attach = format!("attach '{path}' as f");
        assert_eq!(memory.exec(attach.as_bytes()), Ok(()));
        assert_eq!(rows_of(&memory, "select a from f.t"), "1");
        let db = open();
        assert_eq!(db.exec(b"insert into t values(2)"), Ok(()));
        assert_eq!(memory.exec(b"insert into f.t values(3)"), Ok(()));
        assert_eq!(db.exec(b"insert into t values(4)"), Ok(()));
        assert_eq!(rows_of(&memory, "select a from f.t"), "1 2 3 4");
        assert_eq!(rows_of(&db, "select a from t"), "1 2 3 4");
        drop((memory, db));
        assert_eq!(rows_of(&open(), "pragma integrity_check"), "ok");
        let _ = std::fs::remove_file(&path);
    }

    /// The engine finds a file to attach to a database in memory by its name: it
    /// does not find it any more after it got a new engine, and must not open
    /// it past the locks.
    #[test]
    fn a_file_with_a_new_engine_is_not_attached_to_a_database_in_memory() {
        crate::locks::as_elsewhere::run(|| {
            let name = format!("php_sqlite_renewed_{}.db", std::process::id());
            let path = std::env::temp_dir()
                .join(name)
                .to_string_lossy()
                .into_owned();
            let db = Connection::open(path.as_bytes(), 0x6).expect("open");
            db.exec(b"create table t(a); insert into t values(1)")
                .expect("made");
            let memory = Connection::open(b":memory:", 0x6).expect("open");
            let attach = format!("attach '{path}' as f");
            assert_eq!(memory.exec(attach.as_bytes()), Ok(()));
            assert_eq!(rows_of(&memory, "select a from f.t"), "1");
            assert_eq!(memory.exec(b"detach f"), Ok(()));
            db.exec(b"pragma page_size = 512; vacuum").expect("vacuum");
            let (code, _) = memory.exec(attach.as_bytes()).expect_err("attached");
            assert_eq!(code, SQLITE_CANTOPEN);
            assert_eq!(db.exec(b"insert into t values(2)"), Ok(()));
            db.close();
            // The engine wants pages of one size in all databases.
            assert_eq!(memory.exec(b"pragma page_size = 512"), Ok(()));
            assert_eq!(memory.exec(attach.as_bytes()), Ok(()));
            assert_eq!(rows_of(&memory, "select a from f.t"), "1 2");
            drop(memory);
            let _ = std::fs::remove_file(&path);
        });
    }

    #[test]
    fn an_index_with_a_collation_stays_in_order_when_the_page_size_changes() {
        struct Lower;
        impl CollationFunction for Lower {
            fn compare(&self, a: &[u8], b: &[u8]) -> i32 {
                a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()) as i32
            }
        }
        let name = format!("page_size_collation_{}.db", std::process::id());
        let path = std::env::temp_dir().join(name);
        let open = || {
            let name = path.to_string_lossy().into_owned();
            let db = Connection::open(name.as_bytes(), 0x6).expect("open");
            let made = db.create_collation(b"ci", Some(Box::new(Lower)));
            assert_eq!(made, SQLITE_OK);
            db
        };
        for (sql, size, rows) in [
            ("", 1024, "A b C d"),
            ("pragma user_version = 0", 1024, "A b C d"),
            (
                "delete from t where a = 'b'; insert into t values('e'), ('B')",
                1024,
                "A B C d e",
            ),
        ] {
            let _ = std::fs::remove_file(&path);
            let db = open();
            let made = "create table t(a collate ci unique);
                insert into t values('b'), ('A'), ('C'), ('d'); pragma page_size = 1024; vacuum";
            db.exec(made.as_bytes()).expect("vacuum");
            db.exec(sql.as_bytes()).expect(sql);
            db.close();
            let file = std::fs::read(&path).expect("read");
            assert_eq!(crate::disk::page_size(&file), Some(size), "{sql}");
            let db = open();
            assert_eq!(rows_of(&db, "pragma integrity_check"), "ok", "{sql}");
            assert_eq!(rows_of(&db, "select a from t order by a"), rows, "{sql}");
            assert_eq!(
                rows_of(&db, "select count(*) from t where a = 'B'"),
                "1",
                "{sql}"
            );
            db.close();
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn vacuum_of_an_empty_file_writes_its_first_page() {
        let dir = std::env::temp_dir().join(format!("php_sqlite_vacuum_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let size = |name: &str| std::fs::metadata(path(name)).map_or(0, |m| m.len());
        let open = |name: &str| {
            Connection::open(path(name).as_bytes(), 0x2 | SQLITE_OPEN_CREATE).expect("open")
        };
        let db = open("a.db");
        assert_eq!(db.exec(b"pragma user_version = 7"), Ok(()));
        drop(db);
        let db = open("b.db");
        assert_eq!(db.exec(b"pragma page_size = 8192; vacuum"), Ok(()));
        assert!(db.get_autocommit());
        assert_eq!(db.exec(b"attach ':memory:' as x"), Ok(()));
        assert_eq!(db.exec(b"detach x"), Ok(()));
        drop(db);
        assert_eq!(size("b.db"), 8192);
        let db = open("c.db");
        let attach = |name: &str, db: &str| format!("attach '{}' as {name}", path(db));
        assert_eq!(db.exec(attach("o", "d.db").as_bytes()), Ok(()));
        assert_eq!(db.exec(attach("\"p q\"", "a.db").as_bytes()), Ok(()));
        assert_eq!(
            db.exec(b"attach ':memory:' as m; create table m.t(a)"),
            Ok(())
        );
        assert_eq!(
            db.exec(b"vacuum o; vacuum \"p q\"; vacuum m; vacuum temp"),
            Ok(())
        );
        assert_eq!(db.exec(b"begin; vacuum temp"), Ok(()));
        for sql in ["vacuum", "vacuum o", "vacuum m"] {
            assert!(db.exec(sql.as_bytes()).is_err(), "{sql}");
            let message = String::from_utf8_lossy(&db.errmsg()).into_owned();
            assert_eq!(message, "cannot VACUUM from within a transaction", "{sql}");
        }
        assert_eq!(
            db.exec(b"commit; create table o.t(a); insert into o.t values (1)"),
            Ok(())
        );
        assert_eq!(
            db.exec(b"insert into o.t values (zeroblob(100000)); delete from o.t"),
            Ok(())
        );
        assert_eq!(db.exec(b"vacuum o"), Ok(()));
        assert_eq!(size("d.db"), 2 * 4096);
        assert!(db.get_autocommit());
        assert!(db.exec(b"vacuum nosuch").is_err());
        assert_eq!(db.errmsg(), b"unknown database nosuch");
        drop(db);
        assert_eq!(size("i.db"), 0);
        let db = open("a.db");
        let version = db.prepare(b"pragma user_version").expect("prepare");
        assert_eq!(version.step(), SQLITE_ROW);
        assert_eq!(version.column_int64(0), 7);
        version.finalize();
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_if_exists_in_an_unknown_database() {
        let db = open();
        for (sql, reads) in [
            ("drop table if exists x.t", false),
            ("DROP INDEX IF EXISTS [x].\"t\" ;", false),
            ("drop view if exists x.t", false),
            ("drop trigger if exists x.t", true),
        ] {
            let stmt = db.prepare(sql.as_bytes()).expect(sql);
            assert_eq!(stmt.readonly(), reads, "{sql}");
            assert_eq!(stmt.sql(), sql.as_bytes());
            assert_eq!(stmt.step(), SQLITE_DONE, "{sql}");
        }
        let all = b"drop table if exists x.t; create table made(a)";
        assert_eq!(db.exec(all), Ok(()));
        assert_eq!(db.exec(b"drop table made"), Ok(()));
        for (sql, message) in [
            ("drop table x.t", "no such table: x.t"),
            ("drop index \"a b\".[c d]", "no such index: a b.c d"),
            ("drop view main.v", "no such view: main.v"),
            ("explain drop trigger x.t", "no such trigger: x.t"),
            ("alter table x.t rename to u", "no such table: x.t"),
            ("create temp table x.t(a)", "unknown database x"),
            (
                "create temp table main.t(a)",
                "temporary table name must be unqualified",
            ),
            ("create table if not exists x.t(a)", "unknown database x"),
        ] {
            assert!(db.prepare(sql.as_bytes()).is_err(), "{sql}");
            assert_eq!(String::from_utf8_lossy(&db.errmsg()), message, "{sql}");
        }
    }

    #[test]
    fn a_create_beside_other_statements_leaves_no_transaction() {
        let db = open();
        db.exec(b"create table t(a); insert into t values (1), (2)")
            .expect("exec");
        let reads = db.prepare(b"select a from t").expect("prepare");
        assert_eq!(reads.step(), SQLITE_ROW);
        assert_eq!(db.exec(b"create  index i on t(a  )"), Ok(()));
        assert!(db.get_autocommit());
        assert_eq!(reads.step(), SQLITE_ROW);
        reads.finalize();
        let writes = db
            .prepare(b"insert into t values (3), (4) returning a")
            .expect("prepare");
        assert_eq!(writes.step(), SQLITE_ROW);
        // The engine refuses it; `SQLite` doesn't.
        assert!(db.exec(b"create  index j on t(a  )").is_err());
        assert!(db.get_autocommit());
        let made = db.prepare(b"create  view v as select  1").expect("prepare");
        assert_ne!(made.step(), SQLITE_DONE);
        assert!(db.get_autocommit());
        assert_eq!(writes.step(), SQLITE_ROW);
        assert_eq!(writes.step(), SQLITE_DONE);
        assert_eq!(db.exec(b"begin; commit; create  index j on t(a  )"), Ok(()));
        assert!(db.get_autocommit());
    }

    #[test]
    fn bind_checks_range_and_busy() {
        let db = open();
        let s = db.prepare(b"SELECT ?1 + 1").expect("prepare");
        assert_eq!(s.bind_parameter_count(), 1);
        assert_eq!(s.bind_int(2, 5), SQLITE_RANGE);
        assert_eq!(s.bind_int(1, 41), SQLITE_OK);
        assert_eq!(s.step(), SQLITE_ROW);
        assert_eq!(s.column_int64(0), 42);
        assert_eq!(s.bind_int(1, 1), SQLITE_MISUSE);
        assert_eq!(s.reset(), SQLITE_OK);
        assert_eq!(s.bind_int(1, 1), SQLITE_OK);
    }

    #[test]
    fn close_is_refused_while_statements_live() {
        let db = open();
        let s = db.prepare(b"SELECT 1").expect("prepare");
        assert_eq!(db.close(), SQLITE_BUSY);
        s.finalize();
        assert_eq!(db.close(), SQLITE_OK);
        assert_eq!(db.errcode(), SQLITE_NOMEM);
    }

    /// `sqlite3_blob_open()`'s refusals, as php8.5's `SQLite3::openBlob()`
    /// reports them.
    #[test]
    fn blob_open_fails_in_sqlite_s_words() {
        let db = open();
        assert_eq!(
            db.exec(
                b"CREATE TABLE t (id INTEGER PRIMARY KEY, b BLOB, n, i, r, s TEXT UNIQUE); \
                  INSERT INTO t VALUES (1, x'41', NULL, 5, 1.5, 'u'); \
                  CREATE VIEW v AS SELECT * FROM t; \
                  CREATE TABLE w (k PRIMARY KEY, b) WITHOUT ROWID"
            ),
            Ok(())
        );
        let fails = |db_name: &str, table: &str, column: &str, rowid, writable, message: &str| {
            let err = db
                .blob_open(
                    db_name.as_bytes(),
                    table.as_bytes(),
                    column.as_bytes(),
                    rowid,
                    writable,
                )
                .err();
            assert_eq!(err, Some(SQLITE_ERROR), "{table}.{column}");
            assert_eq!(db.errcode(), SQLITE_ERROR, "{table}.{column}");
            assert_eq!(db.errmsg(), message.as_bytes(), "{table}.{column}");
        };
        for (table, column, rowid, message) in [
            ("t", "id", 1, "cannot open value of type null"),
            ("t", "n", 1, "cannot open value of type null"),
            ("t", "i", 1, "cannot open value of type integer"),
            ("t", "r", 1, "cannot open value of type real"),
            ("t", "b", 9, "no such rowid: 9"),
            ("nope", "b", 1, "no such table: main.nope"),
            ("t", "nope", 1, "no such column: \"nope\""),
            ("v", "b", 1, "cannot open view: v"),
            ("w", "b", 1, "cannot open table without rowid: w"),
        ] {
            fails("main", table, column, rowid, false, message);
        }
        fails("MAIN", "nope", "b", 1, false, "no such table: MAIN.nope");
        fails("foo", "t", "b", 1, false, "no such table: foo.t");
        fails(
            "main",
            "t",
            "s",
            1,
            true,
            "cannot open indexed column for writing",
        );
        assert!(db.blob_open(b"main", b"T", b"B", 1, false).is_ok());
    }

    /// `sqlite3_sql()` is the text as given through its tail: whitespace
    /// before it and after it (when no `;` ends it) is kept, and so is
    /// `sqlite3_expanded_sql()`'s.
    #[test]
    fn sql_is_the_text_as_given() {
        let db = open();
        let s = db.prepare(b"  SELECT 1 ;  SELECT 2").expect("prepare");
        assert_eq!(s.sql(), b"  SELECT 1 ;");
        let s = db.prepare(b"SELECT :a  ").expect("prepare");
        assert_eq!(s.sql(), b"SELECT :a  ");
        assert_eq!(s.bind_text(1, b"x"), SQLITE_OK);
        assert_eq!(s.expanded_sql(), b"SELECT 'x'  ");
        let s = db.prepare(b"\tSELECT ?1 + ?2 ;").expect("prepare");
        assert_eq!(s.bind_int(1, 1), SQLITE_OK);
        assert_eq!(s.expanded_sql(), b"\tSELECT 1 + NULL ;");
        assert_eq!(db.prepare(b"  ").expect("empty").sql(), b"");
    }

    /// `sqlite3_stmt_explain()` prepares the statement again in the mode and
    /// keeps its bindings; an `EXPLAIN` in the text stops counting, and a
    /// statement with a row pending is busy.
    #[test]
    fn explain_mode_changes_and_keeps_bindings() {
        let db = open();
        let s = db.prepare(b"EXPLAIN SELECT 1").expect("prepare");
        assert_eq!(s.isexplain(), 1);
        assert_eq!(s.explain(0), SQLITE_OK);
        assert_eq!(s.isexplain(), 0);
        assert_eq!(s.step(), SQLITE_ROW);
        assert_eq!(s.column_int64(0), 1);
        assert_eq!(s.sql(), b"EXPLAIN SELECT 1");
        let s = db.prepare(b"explain query plan SELECT 1").expect("prepare");
        assert_eq!(s.isexplain(), 2);
        let s = db.prepare(b"SELECT ?1 + 1").expect("prepare");
        assert_eq!(s.bind_int(1, 41), SQLITE_OK);
        assert_eq!(s.explain(3), SQLITE_ERROR);
        assert_eq!(s.explain(1), SQLITE_OK);
        assert_eq!(s.isexplain(), 1);
        assert_eq!(s.column_name(1).as_deref(), Some(&b"opcode"[..]));
        assert_eq!(s.step(), SQLITE_ROW);
        assert_eq!(s.column_text(1).as_deref(), Some(&b"Init"[..]));
        assert_eq!(s.explain(0), SQLITE_BUSY);
        assert_eq!(s.reset(), SQLITE_OK);
        assert_eq!(s.explain(2), SQLITE_OK);
        assert_eq!(s.column_name(3).as_deref(), Some(&b"detail"[..]));
        assert_eq!(s.explain(0), SQLITE_OK);
        assert_eq!(s.step(), SQLITE_ROW);
        assert_eq!(s.column_int64(0), 42);
        assert_eq!(s.explain(1), SQLITE_BUSY);
        assert_eq!(s.sql(), b"SELECT ?1 + 1");
    }

    #[test]
    fn column_zval_of_every_type() {
        use crate::conv::{stringl, stringl_fast};
        let db = open();
        let s = db
            .prepare(
                "SELECT NULL, 42, -3.5, '', 'a', 'h\u{e9}llo', ?1, X'', X'00FF7F', X'61'"
                    .as_bytes(),
            )
            .expect("prepare");
        assert_eq!(s.bind_text(1, &[0xFF, 0xFE, b'x']), SQLITE_OK);
        assert!(s.column_zval(1, stringl).is_null(), "no row yet");
        assert_eq!(s.step(), SQLITE_ROW);

        assert!(s.column_zval(0, stringl).is_null());
        assert_eq!(s.column_zval(1, stringl).as_int(), Some(42));
        let float = s.column_zval(2, stringl).as_float();
        assert_eq!(float.map(f64::to_bits), Some((-3.5_f64).to_bits()));
        // The bytes, and whether ext/sqlite3 and pdo_sqlite have it interned.
        let strings: [(i32, &[u8], bool, bool); 7] = [
            (3, b"", false, true),
            (4, b"a", false, true),
            (5, "h\u{e9}llo".as_bytes(), false, false),
            (6, &[0xFF, 0xFE, b'x'], false, false),
            (7, b"", true, true),
            (8, &[0x00, 0xFF, 0x7F], false, false),
            (9, b"a", false, true),
        ];
        for (col, bytes, own, fast) in strings {
            for (string, interned) in [
                (stringl as fn(&[u8]) -> ZStr, own),
                (stringl_fast as fn(&[u8]) -> ZStr, fast),
            ] {
                let v = s.column_zval(col, string);
                let v = v.as_str().expect("a string");
                assert_eq!(v.as_bytes(), bytes, "column {col}");
                assert_eq!(v.is_interned(), interned, "column {col}");
            }
        }
        assert!(s.column_zval(99, stringl).is_null());
        assert!(s.column_zval(-1, stringl).is_null());

        // All in one go are the same.
        let mut col = 0;
        assert!(s.row_zvals(stringl_fast, &mut |v| {
            let one = s.column_zval(col, stringl_fast);
            assert_eq!(format!("{v:?}"), format!("{one:?}"), "column {col}");
            col += 1;
        }));
        assert_eq!(col, 10);
        assert_eq!(s.step(), SQLITE_DONE);
        assert!(!s.row_zvals(stringl, &mut |_| panic!("no row any more")));
    }
}
