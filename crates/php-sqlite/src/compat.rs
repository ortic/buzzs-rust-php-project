// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Where the engine answers other than `SQLite`, and SQL of its own or a table
//! of ours makes up for it:
//!
//! * [`extend`] hides the tables the engine keeps for `AUTOINCREMENT` from
//!   `sqlite_schema`, and stands in for the modules it lacks (full-text
//!   search, R*Tree), so that the other tables of such a file can be used.
//! * [`instead`] gives the SQL to run in place of a statement.
//! * [`schema_delete`] finds `DELETE FROM sqlite_schema`, which
//!   `PRAGMA writable_schema` allows.

use crate::ffi::step_blocking;
use crate::look::Look;
use crate::{dialect, pragmas};
use std::sync::Arc;
use turso_core as tc;
use turso_core::native_ext::{
    ConstraintInfo, ConstraintUsage, IndexInfo, OrderByInfo, VTabKind, VirtualTable,
    VirtualTableCursor, VirtualTableModule,
};
use turso_core::types::IOResultOr;
use turso_core::{IOResult, LimboError, Numeric};
use turso_ext::ResultCode;

/// The start of the names of the engine's own tables.
const INTERNAL: &str = "__turso_internal_";
/// The first name after all of these (`` ` `` follows `_`). Comparing with it
/// calls no function, which the application could have replaced.
const AFTER_INTERNAL: &str = "__turso_internal`";

/// The modules of `SQLite` the engine has not.
const MISSING: [&str; 3] = ["fts4aux", "fts5vocab", "geopoly"];

/// Full-text modules implemented in [`crate::vtabs`] over shadow
/// B-tree tables.
const SUPPORTED_VTABS: [&str; 3] = ["fts3", "fts4", "fts5"];

/// The name the engine knows a module by, for it finds only that one: `SQLite`
/// takes it in any case.
pub(crate) fn module(name: &str) -> Option<&'static str> {
    let ours = SUPPORTED_VTABS.into_iter().chain(["rtree", "rtree_i32"]);
    let mut all = MISSING.into_iter().chain(ours);
    all.find(|known| known.eq_ignore_ascii_case(name))
}

/// Adds the tables of this module to those of a database.
pub(crate) fn extend(mut options: tc::OpenOptions) -> tc::OpenOptions {
    for name in ["sqlite_schema", "sqlite_master"] {
        options = options.table_overlay(name, SchemaModule);
    }
    for name in MISSING {
        options = options.native_module(name, VTabKind::VirtualTable, MissingModule(name));
    }
    for name in SUPPORTED_VTABS {
        options = options.native_module(name, VTabKind::VirtualTable, SupportedVTabModule(name));
    }
    for (name, int) in [("rtree", false), ("rtree_i32", true)] {
        let module = crate::rtree::Module { int };
        options = options.native_module(name, VTabKind::VirtualTable, module);
    }
    options
}

/// The schema table of a database, and the prefix of the names in it.
pub(crate) fn schema_of(database: Option<&str>) -> (String, String) {
    let prefix = database.map_or(String::new(), |d| format!("{}.", quoted(d)));
    let schema = match database {
        Some(d) if d.eq_ignore_ascii_case("temp") => "sqlite_temp_schema".to_string(),
        Some(_) => format!("{prefix}sqlite_schema"),
        None => "main.sqlite_schema".to_string(),
    };
    (schema, prefix)
}

/// A plan that uses none of the constraints: the engine checks them.
fn every_row(constraints: &[ConstraintInfo]) -> IndexInfo {
    IndexInfo {
        constraint_usages: constraints
            .iter()
            .map(|_| ConstraintUsage {
                argv_index: None,
                omit: false,
            })
            .collect(),
        ..IndexInfo::default()
    }
}

/// `sqlite_schema` without the engine's own tables.
#[derive(Debug)]
struct SchemaModule;

impl VirtualTableModule for SchemaModule {
    type Table = SchemaTable;

    fn schema(&self, _args: &[tc::Value]) -> tc::Result<String> {
        Ok(
            "CREATE TABLE sqlite_schema(type TEXT, name TEXT, tbl_name TEXT, rootpage INT, sql TEXT)"
                .to_string(),
        )
    }

    fn create(&self, _args: &[tc::Value]) -> tc::Result<SchemaTable> {
        Ok(SchemaTable)
    }

    fn innocuous(&self) -> bool {
        true
    }
}

#[derive(Debug)]
struct SchemaTable;

impl VirtualTable for SchemaTable {
    type Cursor = SchemaCursor;

    fn open(&self, conn: Arc<tc::Connection>) -> tc::Result<SchemaCursor> {
        Ok(SchemaCursor {
            conn,
            rows: Vec::new(),
            at: 0,
        })
    }

    fn best_index(
        &self,
        constraints: &[ConstraintInfo],
        _order_by: &[OrderByInfo],
    ) -> Result<IndexInfo, ResultCode> {
        Ok(every_row(constraints))
    }
}

struct SchemaCursor {
    conn: Arc<tc::Connection>,
    /// The rowid and the five columns of each row.
    rows: Vec<Vec<tc::Value>>,
    at: usize,
}

/// The text of a column (empty when it has none).
fn text(row: &[tc::Value], column: usize) -> &str {
    match row.get(column) {
        Some(tc::Value::Text(t)) => t.as_str(),
        _ => "",
    }
}

impl VirtualTableCursor for SchemaCursor {
    fn filter(
        &mut self,
        _args: &[tc::Value],
        _idx_str: Option<&str>,
        _idx_num: i32,
    ) -> IOResultOr<bool> {
        let mut stmt = self.conn.prepare_internal(
            "SELECT rowid, type, name, tbl_name, rootpage, sql FROM sqlite_schema",
        )?;
        self.at = 0;
        self.rows.clear();
        while step_blocking(&mut stmt)? {
            let Some(row) = stmt.row() else { break };
            let row: Vec<tc::Value> = (0..6).map(|i| row.get_value(i).clone()).collect();
            if !text(&row, 3).starts_with(INTERNAL) {
                self.rows.push(row);
            }
        }
        // `SQLite` makes `sqlite_sequence` after the first table that needs
        // it, the engine before.
        let counted =
            |row: &Vec<tc::Value>| text(row, 5).to_ascii_lowercase().contains("autoincrement");
        if let Some(i) = self
            .rows
            .iter()
            .position(|r| text(r, 2) == "sqlite_sequence")
        {
            if !self.rows[..i].iter().any(counted) && self.rows.get(i + 1).is_some_and(counted) {
                self.rows.swap(i, i + 1);
            }
        }
        Ok(IOResult::Done(!self.rows.is_empty()))
    }

    fn next(&mut self) -> IOResultOr<bool> {
        self.at += 1;
        Ok(IOResult::Done(self.at < self.rows.len()))
    }

    fn column(&mut self, column: usize) -> IOResultOr<tc::Value> {
        let value = self.rows.get(self.at).and_then(|r| r.get(column + 1));
        Ok(IOResult::Done(value.cloned().unwrap_or(tc::Value::Null)))
    }

    fn rowid(&self) -> i64 {
        match self.rows.get(self.at).and_then(|r| r.first()) {
            Some(tc::Value::Numeric(Numeric::Integer(i))) => *i,
            _ => 0,
        }
    }
}

/// A module the engine has not: its tables are in the schema, and any use of
/// one says so.
#[derive(Debug)]
struct MissingModule(&'static str);

fn no_such_module(name: &str) -> String {
    format!("no such module: {name}")
}

impl VirtualTableModule for MissingModule {
    type Table = MissingTable;

    /// The arguments that are not options name the columns.
    fn schema(&self, args: &[tc::Value]) -> tc::Result<String> {
        let mut names: Vec<String> = Vec::new();
        for i in 0..args.len() {
            let arg = text(args, i).trim();
            let name = match tokens(arg.as_bytes()).first() {
                Some(t) if !arg.contains('=') => t.name(arg.as_bytes()),
                _ => continue,
            };
            if !name.is_empty() && !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                names.push(name);
            }
        }
        if names.is_empty() {
            names.push("content".to_string());
        }
        let columns: Vec<String> = names.iter().map(|n| quoted(n)).collect();
        Ok(format!("CREATE TABLE x({})", columns.join(", ")))
    }

    fn create(&self, _args: &[tc::Value]) -> tc::Result<MissingTable> {
        Ok(MissingTable(self.0))
    }
}

#[derive(Debug)]
struct MissingTable(&'static str);

impl VirtualTable for MissingTable {
    type Cursor = SchemaCursor;

    fn open(&self, _conn: Arc<tc::Connection>) -> tc::Result<SchemaCursor> {
        Err(LimboError::SqlError(no_such_module(self.0)))
    }

    fn best_index(
        &self,
        constraints: &[ConstraintInfo],
        _order_by: &[OrderByInfo],
    ) -> Result<IndexInfo, ResultCode> {
        Ok(every_row(constraints))
    }

    fn rename(&mut self, _name: &str) -> tc::Result<()> {
        Err(LimboError::SqlError(no_such_module(self.0)))
    }

    /// Dropping the table alone would leave the tables it keeps its data in.
    fn destroy(&mut self) -> tc::Result<()> {
        Err(LimboError::SqlError(no_such_module(self.0)))
    }
}

/// Virtual table registration for `fts3`, `fts4` and `fts5`. Storage and query execution are handled via shadow B-tree
/// tables in [`crate::vtabs`]; registering the module lets `CREATE VIRTUAL
/// TABLE`, `DROP TABLE`, and existing SQLite databases load cleanly without
/// touching disk on open.
#[derive(Debug)]
struct SupportedVTabModule(&'static str);

impl VirtualTableModule for SupportedVTabModule {
    type Table = SupportedVTabTable;

    fn schema(&self, args: &[tc::Value]) -> tc::Result<String> {
        let raw_args: Vec<String> = (0..args.len())
            .map(|i| text(args, i).trim().to_string())
            .collect();
        let meta = crate::vtabs::VTabMeta::from_spec("x", self.0, &raw_args, None)
            .ok_or_else(|| LimboError::SqlError(no_such_module(self.0)))?;
        let columns: Vec<String> = meta.columns.iter().map(|n| quoted(n)).collect();
        Ok(format!("CREATE TABLE x({})", columns.join(", ")))
    }

    fn create(&self, _args: &[tc::Value]) -> tc::Result<SupportedVTabTable> {
        Ok(SupportedVTabTable)
    }
}

#[derive(Debug)]
struct SupportedVTabTable;

impl VirtualTable for SupportedVTabTable {
    type Cursor = SchemaCursor;

    fn open(&self, conn: Arc<tc::Connection>) -> tc::Result<SchemaCursor> {
        Ok(SchemaCursor {
            conn,
            rows: Vec::new(),
            at: 0,
        })
    }

    fn best_index(
        &self,
        constraints: &[ConstraintInfo],
        _order_by: &[OrderByInfo],
    ) -> Result<IndexInfo, ResultCode> {
        Ok(every_row(constraints))
    }

    fn rename(&mut self, _name: &str) -> tc::Result<()> {
        Ok(())
    }

    fn destroy(&mut self) -> tc::Result<()> {
        Ok(())
    }
}

/// `name` as a quoted SQL name.
pub(crate) fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A token of an SQL text: a word, a number or a quoted text as a whole,
/// anything else byte by byte. Whitespace and comments are left out.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Token {
    pub start: usize,
    pub end: usize,
}

impl Token {
    pub fn bytes(self, sql: &[u8]) -> &[u8] {
        &sql[self.start..self.end]
    }

    pub fn is(self, sql: &[u8], word: &str) -> bool {
        self.bytes(sql).eq_ignore_ascii_case(word.as_bytes())
    }

    /// The token without its quotes.
    pub fn name(self, sql: &[u8]) -> String {
        let text = String::from_utf8_lossy(self.bytes(sql));
        let inner = |t: &str| t.get(1..t.len() - 1).unwrap_or("").to_string();
        match text.as_bytes() {
            [q @ (b'\'' | b'"' | b'`'), _, ..] => {
                let q = char::from(*q).to_string();
                inner(&text).replace(&q.repeat(2), &q)
            }
            [b'[', _, ..] => inner(&text),
            _ => text.into_owned(),
        }
    }

    pub fn is_name(self, sql: &[u8]) -> bool {
        matches!(sql[self.start], b'"' | b'`' | b'[' | b'\'' | b'_' | 0x80..)
            || sql[self.start].is_ascii_alphabetic()
    }
}

/// The end of the number at `at`, with what `SQLite` counts to a wrong one.
fn number(sql: &[u8], at: usize) -> usize {
    let hex = matches!(sql.get(at..at + 2), Some(b"0x" | b"0X"));
    let mut end = at + 1;
    while let Some(&b) = sql.get(end) {
        let sign = matches!(b, b'+' | b'-')
            && !hex
            && matches!(sql[end - 1], b'e' | b'E')
            && sql.get(end + 1).is_some_and(u8::is_ascii_digit);
        if !(sign || b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'$' | 0x80..)) {
            break;
        }
        end += 1;
    }
    end
}

/// The tokens of the first statement of `sql`, with the `;` that ends it.
pub(crate) fn tokens(sql: &[u8]) -> Vec<Token> {
    let mut out = Vec::new();
    let mut at = 0;
    let find = |from: usize, what: &[u8]| {
        sql.get(from..)
            .and_then(|s| s.windows(what.len()).position(|w| w == what))
            .map_or(sql.len(), |i| from + i + what.len())
    };
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80;
    while at < sql.len() {
        let start = at;
        at = match sql[at] {
            b if b.is_ascii_whitespace() => {
                at += 1;
                continue;
            }
            b'-' if sql.get(at + 1) == Some(&b'-') => {
                at = find(at, b"\n");
                continue;
            }
            b'/' if sql.get(at + 1) == Some(&b'*') => {
                at = find(at + 2, b"*/");
                continue;
            }
            b'[' => find(at, b"]"),
            q @ (b'\'' | b'"' | b'`') => {
                let mut end = find(at + 1, &[q]);
                while sql.get(end) == Some(&q) {
                    end = find(end + 1, &[q]);
                }
                end
            }
            b if b.is_ascii_digit()
                || (b == b'.' && sql.get(at + 1).is_some_and(u8::is_ascii_digit)) =>
            {
                number(sql, at)
            }
            b if word(b) => sql[at..]
                .iter()
                .position(|b| !word(*b))
                .map_or(sql.len(), |n| at + n),
            _ => at + 1,
        };
        out.push(Token { start, end: at });
        if sql[start] == b';' {
            break;
        }
    }
    out
}

/// The length of the empty statements before the first statement of `sql`:
/// semicolons, with white space and comments around them. The engine skips
/// them, so whatever looks at a statement's text has to do the same.
pub(crate) fn empty_statements(sql: &[u8]) -> usize {
    let first = sql.iter().find(|b| !b.is_ascii_whitespace());
    if !matches!(first, Some(b';' | b'-' | b'/')) {
        return 0;
    }
    let mut at = 0;
    while let [only] = tokens(&sql[at..]).as_slice() {
        if !only.is(&sql[at..], ";") {
            break;
        }
        at += only.end;
    }
    if at == sql.len() {
        0
    } else {
        at
    }
}

/// What the connection knows that a statement's answer depends on.
pub(crate) trait Settings {
    /// What `PRAGMA auto_vacuum` answers.
    fn auto_vacuum(&self) -> u8;
    fn set_auto_vacuum(&self, _mode: u8) {}
    /// The level `PRAGMA synchronous` set for the main database or the attached
    /// one `schema`, if the engine has not the same.
    fn synchronous(&self, schema: Option<&str>) -> Option<u8>;
    fn set_synchronous(&self, schema: Option<&str>, level: u8);
    /// Whether a transaction is open.
    fn in_transaction(&self) -> bool {
        false
    }
    fn set_writable_schema(&self, on: bool);
    /// Whether rows of `sqlite_schema` can be deleted.
    fn writable_schema(&self) -> bool;
    /// Whether the main database is in memory and no transaction is open.
    fn idle_in_memory(&self) -> bool;
    /// Whether the main database has a page, and with it an encoding.
    fn has_pages(&self) -> bool {
        false
    }
    fn encoding(&self) -> crate::rawtext::DbEncoding {
        crate::rawtext::DbEncoding::Utf8
    }
    fn set_encoding(&self, _enc: crate::rawtext::DbEncoding) {}
    /// Whether `name` is an attached database.
    fn is_attached(&self, _name: &str) -> bool {
        false
    }
    /// Whether the table exists, in the named database or in any.
    fn has_table(&self, schema: Option<&str>, name: &str) -> bool;
    /// The value a pragma was given that the engine has no use for.
    fn kept(&self, _pragma: &str) -> Option<i64> {
        None
    }
    fn keep(&self, _pragma: &'static str, _value: i64) {}
    /// Whether the main database is in WAL mode.
    fn wal(&self) -> bool {
        false
    }
    /// Whether the main database is in memory.
    fn in_memory(&self) -> bool {
        false
    }
    /// Whether `PRAGMA ignore_check_constraints` is on.
    fn checks_ignored(&self) -> bool {
        false
    }
    fn set_case_sensitive_like(&self, _on: bool) {}
    fn set_secure_delete(&self, _mode: i64) {}
    /// `SQLITE_DBCONFIG_DEFENSIVE`: nothing may change what the file says of itself.
    fn defensive(&self) -> bool {
        false
    }
    /// Reads the schema again; `false` inside a transaction.
    fn read_schema(&self) -> bool {
        true
    }
}

/// A statement that does nothing.
pub(crate) const NOTHING: &str = "PRAGMA auto_vacuum=NONE";

/// What to prepare in place of a statement.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Instead {
    Sql(String),
    /// The error preparing it gives.
    Error(String),
}

/// Gives `done` the stretches of `sql` that are in neither quotes nor a
/// comment, until it answers `true`. One that begins with `;` is the first of
/// another statement. Values are often most of a statement, so they are
/// passed over at the speed the standard library looks for a byte.
pub(crate) fn unquoted(sql: &[u8], mut done: impl FnMut(&[u8]) -> bool) {
    /// Where `end` is from `at` on, or the end of `sql`.
    fn find(sql: &[u8], mut at: usize, end: u8) -> usize {
        const PART: usize = 64;
        while sql.get(at..at + PART).is_some_and(|p| !p.contains(&end)) {
            at += PART;
        }
        let rest = sql.get(at..).unwrap_or_default();
        let found = rest.iter().position(|b| *b == end);
        found.map_or(sql.len(), |i| at + i)
    }
    /// The bytes that are looked at, as each statement comes here several times.
    const SPECIAL: [bool; 256] = {
        let (mut special, bytes, mut n) = ([false; 256], b";'\"`[-/", 0);
        while n < bytes.len() {
            special[bytes[n] as usize] = true;
            n += 1;
        }
        special
    };
    let (mut from, mut at) = (0, 0);
    while let Some(&b) = sql.get(at) {
        if !SPECIAL[usize::from(b)] {
            at += 1;
            continue;
        }
        if b == b';' && from < at {
            if done(&sql[from..at]) {
                return;
            }
            from = at;
        }
        let next = sql.get(at + 1);
        let end = match b {
            b'\'' | b'"' | b'`' => find(sql, at + 1, b),
            b'[' => find(sql, at + 1, b']'),
            b'-' if next == Some(&b'-') => find(sql, at + 2, b'\n'),
            b'/' if next == Some(&b'*') => {
                let mut star = find(sql, at + 2, b'*');
                while sql.get(star + 1).is_some_and(|b| *b != b'/') {
                    star = find(sql, star + 1, b'*');
                }
                star + 1
            }
            _ => {
                at += 1;
                continue;
            }
        };
        if done(&sql[from..at]) {
            return;
        }
        at = end + 1;
        from = at;
    }
    done(sql.get(from..).unwrap_or_default());
}

/// Whether the first statement of `sql` names a `pragma_` function. What
/// follows its `;` isn't read: `exec()` asks for each of its statements.
fn names_pragma(sql: &[u8]) -> bool {
    const FUNCTION: &[u8] = b"pragma";
    if !sql.contains(&b'_') {
        return false;
    }
    let mut found = false;
    unquoted(sql, |part| {
        let named = |at: usize| {
            let from = at.checked_sub(FUNCTION.len());
            let before = from.and_then(|from| part.get(from..at));
            before.is_some_and(|w| w.eq_ignore_ascii_case(FUNCTION))
        };
        let mut bytes = part.iter().enumerate();
        let ended = part.first() == Some(&b';');
        found = !ended && bytes.any(|(at, b)| *b == b'_' && named(at));
        ended || found
    });
    found
}

/// Whether the first statement of `sql` contains a `COLLATE` keyword.
pub(crate) fn names_collate(sql: &[u8]) -> bool {
    const WORD: &[u8] = b"collate";
    let mut found = false;
    unquoted(sql, |part| {
        let ended = part.first() == Some(&b';');
        found = !ended
            && part
                .windows(WORD.len())
                .any(|w| w.eq_ignore_ascii_case(WORD));
        ended || found
    });
    found
}

/// What to run in place of the first statement of `sql`, and that
/// statement's length.
pub(crate) fn instead(conn: &dyn Settings, sql: &[u8], look: Look) -> Option<(Instead, usize)> {
    let first = sql.iter().find(|b| !b.is_ascii_whitespace())?;
    let first_lower = first.to_ascii_lowercase();
    let other = !matches!(first_lower, b'p' | b'c' | b'v' | b'-' | b'/');
    let has_pragma = other && look.pragma() && names_pragma(sql);
    let selects = matches!(first_lower, b's' | b'v' | b'-' | b'/');
    let has_collate = selects && look.collate() && names_collate(sql);
    if other && !has_pragma && !has_collate {
        return None;
    }
    let tokens = tokens(sql);
    let used = statement_end(sql, &tokens)?;
    let body = match tokens.last() {
        Some(t) if t.is(sql, ";") => &tokens[..tokens.len() - 1],
        _ => &tokens[..],
    };
    let made = if body.first()?.is(sql, "pragma") {
        pragma(conn, sql, &body[1..])
    } else if body[0].is(sql, "create") {
        create(sql, body)
    } else if body[0].is(sql, "vacuum") {
        // The engine refuses a database in memory, where it has no effect,
        // and all but main.
        match vacuumed(sql, body) {
            Some(name) if name.eq_ignore_ascii_case("main") => conn
                .idle_in_memory()
                .then(|| Instead::Sql(NOTHING.to_string())),
            Some(name) if name.eq_ignore_ascii_case("temp") || conn.is_attached(&name) => {
                Some(Instead::Sql(NOTHING.to_string()))
            }
            Some(name) => Some(Instead::Error(format!("unknown database {name}"))),
            None => None,
        }
    } else {
        let pragma_made = (has_pragma || (!other && names_pragma(sql)))
            .then(|| pragma_functions(sql, body))
            .flatten();
        pragma_made.or_else(|| {
            (has_collate && (body[0].is(sql, "select") || body[0].is(sql, "values")))
                .then(|| compound_order_by_collate(sql, body))
                .flatten()
        })
    };
    made.map(|m| (m, used))
}

/// The length of the statement at the start of `sql` with the tokens `all`: up
/// to its semicolon, or everything.
pub(crate) fn statement_end(sql: &[u8], all: &[Token]) -> Option<usize> {
    let last = all.last()?;
    Some(if last.is(sql, ";") {
        last.end
    } else {
        sql.len()
    })
}

/// The database a `VACUUM` without `INTO` names, `main` if none.
pub(crate) fn vacuumed(sql: &[u8], tokens: &[Token]) -> Option<String> {
    match tokens {
        [_] => Some("main".to_string()),
        [_, end] if end.is(sql, ";") => Some("main".to_string()),
        [_, name] => Some(name.name(sql)),
        [_, name, end] if end.is(sql, ";") => Some(name.name(sql)),
        _ => None,
    }
}

/// The engine's compound `SELECT` `ORDER BY` resolves `COLLATE` with
/// `TextCollation::new()` instead of the connection's custom-collation
/// catalog, whereas a plain `SELECT` uses the catalog. Wrapping the
/// compound body as a subquery keeps column names, ordering, and `LIMIT`
/// intact while letting custom collations resolve.
fn compound_order_by_collate(sql: &[u8], body: &[Token]) -> Option<Instead> {
    let mut depth = 0usize;
    let mut saw_compound = false;
    let mut order_idx = None;
    for (i, t) in body.iter().enumerate() {
        match t.bytes(sql) {
            b"(" => depth += 1,
            b")" => depth = depth.saturating_sub(1),
            _ if depth == 0 => {
                if t.is(sql, "union") || t.is(sql, "intersect") || t.is(sql, "except") {
                    saw_compound = true;
                } else if saw_compound
                    && t.is(sql, "order")
                    && body.get(i + 1).is_some_and(|n| n.is(sql, "by"))
                {
                    order_idx = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let order_idx = order_idx?;
    let mut has_custom_collate = false;
    let mut depth = 0usize;
    for i in (order_idx + 2)..body.len() {
        match body[i].bytes(sql) {
            b"(" => depth += 1,
            b")" => depth = depth.saturating_sub(1),
            _ if depth == 0 && body[i].is(sql, "limit") => break,
            _ if depth == 0 && body[i].is(sql, "collate") => {
                if let Some(name) = body.get(i + 1) {
                    let n = name.name(sql);
                    if !n.eq_ignore_ascii_case("binary")
                        && !n.eq_ignore_ascii_case("nocase")
                        && !n.eq_ignore_ascii_case("rtrim")
                    {
                        has_custom_collate = true;
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    if !has_custom_collate {
        return None;
    }
    let prefix = std::str::from_utf8(&sql[body[0].start..body[order_idx].start])
        .ok()?
        .trim_end();
    let tail = std::str::from_utf8(&sql[body[order_idx].start..body.last()?.end]).ok()?;
    Some(Instead::Sql(format!("SELECT * FROM ({prefix}) {tail}")))
}

/// `sqlite3Atoi()`: the number a text starts with, 0 if there is none or it is out of range.
fn atoi(text: &str) -> i32 {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let hex = digits.strip_prefix("0x").or(digits.strip_prefix("0X"));
    let (digits, radix) = match hex {
        Some(hex) if !negative && hex.starts_with(|c: char| c.is_ascii_hexdigit()) => (hex, 16),
        _ => (digits, 10),
    };
    let end = digits.find(|c: char| !c.is_digit(radix));
    let n = i64::from_str_radix(&digits[..end.unwrap_or(digits.len())], radix).unwrap_or(0);
    i32::try_from(if negative { -n } else { n }).unwrap_or(0)
}

/// The number `getSafetyLevel()` reads (`dflt` for a word it does not know).
fn safety_level(value: &str, dflt: u8) -> u8 {
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        // `(u8)sqlite3Atoi(z)`
        return value[..digits]
            .parse::<i32>()
            .map_or(0, |n| n.to_le_bytes()[0]);
    }
    match value.to_ascii_lowercase().as_str() {
        "on" | "yes" | "true" => 1,
        "off" | "no" | "false" => 0,
        "full" => 2,
        "extra" => 3,
        _ => dflt,
    }
}

/// Pragmas with one value the engine doesn't know, or only in part. A value
/// is answered only where the database behaves as it says, so what can't be
/// turned on stays off.
fn setting(conn: &dyn Settings, name: &str, value: Option<&str>, main: bool) -> Option<Instead> {
    let answer = |v: &str| Some(Instead::Sql(format!("SELECT {v} AS {name}")));
    let nothing = || Some(Instead::Sql(NOTHING.to_string()));
    let number = value.map(|v| {
        let digits = v.strip_prefix('-').unwrap_or(v);
        let end = digits.bytes().take_while(u8::is_ascii_digit).count();
        let n = digits[..end].parse::<i64>().unwrap_or(0);
        if v.starts_with('-') {
            -n
        } else {
            n
        }
    });
    match name {
        "case_sensitive_like" => {
            if let Some(v) = value {
                conn.set_case_sensitive_like(safety_level(v, 0) != 0);
            }
            nothing()
        }
        "writable_schema" => {
            let Some(v) = value else {
                return answer(if conn.writable_schema() { "1" } else { "0" });
            };
            conn.set_writable_schema(safety_level(v, 0) != 0);
            if v.eq_ignore_ascii_case("reset") && !conn.read_schema() {
                return Some(Instead::Error(
                    "the schema can't be read again inside a transaction".to_string(),
                ));
            }
            nothing()
        }
        // They have no effect in `SQLite` either: on Linux, without a shared
        // cache, for a database without `ANALYZE` limits and helper threads.
        "fullfsync" | "checkpoint_fullfsync" | "read_uncommitted" => {
            let kept: &'static str = match name {
                "fullfsync" => "fullfsync",
                "checkpoint_fullfsync" => "checkpoint_fullfsync",
                _ => "read_uncommitted",
            };
            match value {
                Some(v) => {
                    conn.keep(kept, i64::from(safety_level(v, 0) != 0));
                    nothing()
                }
                None => answer(&conn.kept(kept).unwrap_or(0).to_string()),
            }
        }
        "analysis_limit" => {
            if let Some(n) = number.filter(|n| *n >= 0) {
                conn.keep("analysis_limit", n);
            }
            answer(&conn.kept("analysis_limit").unwrap_or(0).to_string())
        }
        "threads" => {
            /// `SQLITE_MAX_WORKER_THREADS`
            const MOST: i64 = 8;
            if let Some(n) = number.filter(|n| *n >= 0) {
                conn.keep("threads", n.min(MOST));
            }
            answer(&conn.kept("threads").unwrap_or(0).to_string())
        }
        "wal_autocheckpoint" => {
            // The engine gets it too, and doesn't tell it.
            if let Some(n) = number {
                conn.keep("wal_autocheckpoint", u32::try_from(n).map_or(0, i64::from));
            }
            None
        }
        "cache_size" if main => match number {
            // The engine gets it too, and takes at least 200 pages.
            Some(n) => {
                conn.keep("cache_size", n);
                None
            }
            None => answer(&conn.kept("cache_size")?.to_string()),
        },
        "page_size" if main => match value {
            // The engine gets it too.
            Some(_) => {
                if let Some(n) = number.filter(|n| (512..=65536).contains(n) && n.count_ones() == 1)
                {
                    conn.keep("page_size", n);
                }
                None
            }
            None => None,
        },
        // No log is left behind that a limit could cut.
        "journal_size_limit" if main && !conn.wal() => {
            if let Some(n) = number {
                conn.keep("journal_size_limit", n.max(-1));
            }
            answer(&conn.kept("journal_size_limit").unwrap_or(-1).to_string())
        }
        "recursive_triggers" => match value {
            Some(v) => {
                conn.keep("recursive_triggers", i64::from(safety_level(v, 0) != 0));
                nothing()
            }
            None => answer(&conn.kept("recursive_triggers").unwrap_or(0).to_string()),
        },
        "reverse_unordered_selects" => match value {
            Some(v) => {
                conn.keep(
                    "reverse_unordered_selects",
                    i64::from(safety_level(v, 0) != 0),
                );
                nothing()
            }
            None => answer(
                &conn
                    .kept("reverse_unordered_selects")
                    .unwrap_or(0)
                    .to_string(),
            ),
        },
        "trusted_schema" => match value {
            Some(v) => {
                conn.keep("trusted_schema", i64::from(safety_level(v, 1) != 0));
                nothing()
            }
            None => answer(&conn.kept("trusted_schema").unwrap_or(1).to_string()),
        },
        "secure_delete" => {
            if let Some(v) = value {
                let mode = if v.eq_ignore_ascii_case("fast") {
                    2
                } else {
                    i64::from(safety_level(v, 1) != 0)
                };
                conn.keep("secure_delete", mode);
                conn.set_secure_delete(mode);
            }
            answer(&conn.kept("secure_delete").unwrap_or(1).to_string())
        }
        // What the engine always does.
        "cell_size_check" | "empty_result_callbacks" | "legacy_alter_table" => match value {
            Some(_) => nothing(),
            None => answer("0"),
        },
        "hard_heap_limit" | "soft_heap_limit" => answer("0"),
        _ => None,
    }
}

#[allow(clippy::too_many_lines)] // one arm per pragma
fn pragma(conn: &dyn Settings, sql: &[u8], tokens: &[Token]) -> Option<Instead> {
    let (schema, rest) = match tokens {
        [schema, dot, rest @ ..] if dot.is(sql, ".") => (Some(schema.name(sql)), rest),
        _ => (None, tokens),
    };
    let (name, rest) = rest.split_first()?;
    let value = match rest {
        [] => None,
        [eq, value @ ..] if eq.is(sql, "=") => Some(value),
        [open, value @ .., close] if open.is(sql, "(") && close.is(sql, ")") => Some(value),
        _ => return None,
    };
    let value = match value {
        Some([v]) => Some(v.name(sql)),
        // A signed number.
        Some([sign, v]) if sign.is(sql, "+") => Some(v.name(sql)),
        Some([_, v]) => Some(format!("-{}", v.name(sql))),
        Some(_) => return None,
        None => None,
    };
    let main = schema
        .as_deref()
        .is_none_or(|s| s.eq_ignore_ascii_case("main"));
    let name = name.name(sql).to_ascii_lowercase();
    if pragmas::takes_object(&name) {
        return Some(Instead::Sql(match value {
            Some(v) => dialect::pragma_query(&name, Some(&v), schema.as_deref()),
            None => NOTHING.to_string(),
        }));
    }
    if pragmas::is_check(&name) {
        if let Some(table) = &value {
            if table.parse::<i32>().is_err() && !conn.has_table(schema.as_deref(), table) {
                let table = schema.map_or(table.clone(), |s| format!("{s}.{table}"));
                return Some(Instead::Error(format!("no such table: {table}")));
            }
        }
        let query = || dialect::pragma_query(&name, value.as_deref(), schema.as_deref());
        return conn.checks_ignored().then(|| Instead::Sql(query()));
    }
    if value.is_none() && !pragmas::columns(&name).is_empty() {
        return Some(Instead::Sql(dialect::pragma_query(&name, None, None)));
    }
    if name == "locking_mode" && main && conn.in_memory() {
        // Such a database is always locked; what is set without its name is
        // for the databases opened next (`db->dfltLockMode`).
        let modes = ["normal", "exclusive"];
        let set = value
            .as_deref()
            .and_then(|v| modes.iter().position(|m| v.eq_ignore_ascii_case(m)));
        let mode = match (&schema, set) {
            (None, None) if conn.kept("locking_mode") != Some(1) => modes[0],
            (None, Some(set)) => {
                conn.keep("locking_mode", i64::from(set == 1));
                modes[1]
            }
            _ => modes[1],
        };
        return Some(Instead::Sql(format!("SELECT '{mode}' AS locking_mode")));
    }
    if let Some(made) = setting(conn, &name, value.as_deref(), main) {
        return Some(made);
    }
    let attached = schema.as_deref().filter(|s| !main && conn.is_attached(s));
    let made = match (name.as_str(), value) {
        ("auto_vacuum", None) if main && conn.auto_vacuum() > 0 => {
            format!("SELECT {} AS auto_vacuum", conn.auto_vacuum())
        }
        ("encoding", None) if main => {
            format!("SELECT '{}' AS encoding", conn.encoding().as_str())
        }
        // Once the database has a page, `SQLite` ignores the pragma, whatever
        // it says; before, UTF-8 / UTF-16le / UTF-16be are accepted.
        ("encoding", Some(v)) if main => {
            if !conn.has_pages() {
                match crate::rawtext::DbEncoding::parse(&v) {
                    Some(enc) => conn.set_encoding(enc),
                    None => return Some(Instead::Error(format!("unsupported encoding: {v}"))),
                }
            }
            NOTHING.to_string()
        }
        ("auto_vacuum", Some(v)) if main => {
            let mode = match v.to_ascii_lowercase().as_str() {
                "full" | "1" => 1,
                "incremental" | "2" => 2,
                _ => match v.parse::<i64>() {
                    Ok(1) => 1,
                    Ok(2) => 2,
                    _ => 0,
                },
            };
            conn.set_auto_vacuum(mode);
            NOTHING.to_string()
        }
        ("incremental_vacuum", _) if main => NOTHING.to_string(),
        ("schema_version", Some(_)) if conn.defensive() => NOTHING.to_string(),
        // The engine takes nothing but a number.
        ("schema_version", Some(v)) => {
            let schema = schema.map_or(String::new(), |s| quoted(&s) + ".");
            format!("PRAGMA {schema}schema_version = {}", atoi(&v))
        }
        ("synchronous", None) if main || attached.is_some() => {
            format!("SELECT {} AS synchronous", conn.synchronous(attached)?)
        }
        ("synchronous", Some(value)) if main || attached.is_some() => {
            if conn.in_transaction() {
                let why = "Safety level may not be changed inside a transaction";
                return Some(Instead::Error(why.to_string()));
            }
            // `(getSafetyLevel(zRight,0,1)+1) & PAGER_SYNCHRONOUS_MASK`
            let level = safety_level(&value, 1).wrapping_add(1) & 7;
            let level = level.max(1) - 1;
            conn.set_synchronous(attached, level);
            let schema = attached.map_or(String::new(), |s| quoted(s) + ".");
            format!("PRAGMA {schema}synchronous={}", level.min(2))
        }
        // Its mode is looked at when it runs. The engine refuses a word that is
        // none, where `SQLite` does what it does without one.
        ("wal_checkpoint", Some(_)) => {
            let schema = schema.map_or(String::new(), |s| quoted(&s) + ".");
            format!("PRAGMA {schema}wal_checkpoint")
        }
        ("table_list", None) => {
            let schema = schema.map_or(String::new(), |s| {
                format!(
                    " AND tl.schema = '{}' COLLATE NOCASE",
                    s.replace('\'', "''")
                )
            });
            format!(
                "SELECT * FROM pragma_table_list AS tl \
                 WHERE (tl.name < '{INTERNAL}' OR tl.name >= '{AFTER_INTERNAL}'){schema}"
            )
        }
        _ => return None,
    };
    Some(Instead::Sql(made))
}

fn create(sql: &[u8], tokens: &[Token]) -> Option<Instead> {
    if tokens.get(1)?.is(sql, "virtual") {
        let using = tokens.iter().position(|t| t.is(sql, "using"))?;
        let module = tokens.get(using + 1)?.name(sql);
        return MISSING
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&module))
            .then(|| Instead::Error(no_such_module(&module)));
    }
    None
}

/// A query with `pragma_table_list` without the engine's own tables.
fn pragma_functions(sql: &[u8], tokens: &[Token]) -> Option<Instead> {
    /// The words that can follow a table and are not its other name.
    const AFTER: [&str; 17] = [
        "where",
        "order",
        "group",
        "having",
        "limit",
        "join",
        "left",
        "right",
        "full",
        "inner",
        "cross",
        "natural",
        "on",
        "using",
        "union",
        "except",
        "intersect",
    ];
    let mut out = String::new();
    let mut copied = 0;
    for (i, t) in tokens.iter().enumerate() {
        let next = tokens.get(i + 1);
        if !t.name(sql).eq_ignore_ascii_case("pragma_table_list")
            || next.is_some_and(|n| n.is(sql, "(") || n.is(sql, "."))
            || i == 0
            || !["from", "join", ","]
                .iter()
                .any(|w| tokens[i - 1].is(sql, w))
        {
            continue;
        }
        let named = next.is_some_and(|n| n.is_name(sql) && !AFTER.iter().any(|w| n.is(sql, w)));
        out.push_str(std::str::from_utf8(&sql[copied..t.start]).ok()?);
        out.push_str("(SELECT * FROM pragma_table_list WHERE name < '");
        out.push_str(INTERNAL);
        out.push_str("' OR name >= '");
        out.push_str(AFTER_INTERNAL);
        out.push_str("')");
        if !named {
            out.push_str(" AS pragma_table_list");
        }
        copied = t.end;
    }
    if copied == 0 {
        return None;
    }
    out.push_str(std::str::from_utf8(&sql[copied..tokens.last()?.end]).ok()?);
    Some(Instead::Sql(out))
}

/// The query for the type and name of the objects the first statement of
/// `sql` deletes from `sqlite_schema`, if it is one that may, and that
/// statement's length.
pub(crate) fn schema_delete(conn: &dyn Settings, sql: &[u8]) -> Option<(String, usize)> {
    if !conn.writable_schema() {
        return None;
    }
    let tokens = tokens(sql);
    let used = tokens.last()?.end;
    let tokens = match tokens.last()? {
        t if t.is(sql, ";") => &tokens[..tokens.len() - 1],
        _ => &tokens[..],
    };
    let [delete, from, rest @ ..] = tokens else {
        return None;
    };
    if !delete.is(sql, "delete") || !from.is(sql, "from") {
        return None;
    }
    let rest = match rest {
        [main, dot, rest @ ..] if dot.is(sql, ".") => {
            if !main.name(sql).eq_ignore_ascii_case("main") {
                return None;
            }
            rest
        }
        _ => rest,
    };
    let (table, condition) = rest.split_first()?;
    let table = table.name(sql).to_ascii_lowercase();
    if table != "sqlite_master" && table != "sqlite_schema"
        || condition.first().is_some_and(|t| !t.is(sql, "where"))
        || condition
            .iter()
            .any(|t| matches!(sql[t.start], b'?' | b':' | b'@' | b'$'))
    {
        return None;
    }
    let condition = match (condition.first(), condition.last()) {
        (Some(a), Some(z)) => std::str::from_utf8(&sql[a.start..z.end]).ok()?,
        _ => "",
    };
    Some((
        format!("SELECT type, name FROM main.{table} {condition}"),
        used,
    ))
}

/// Whether the first statement of `sql` changes or adds rows of
/// `sqlite_schema`, as `PRAGMA writable_schema` allows, and that statement's
/// length. One with parameters is left to the engine, which refuses it.
pub(crate) fn schema_write(conn: &dyn Settings, sql: &[u8]) -> Option<usize> {
    if !conn.writable_schema() {
        return None;
    }
    let tokens = tokens(sql);
    let is = |i: usize, w: &str| tokens.get(i).is_some_and(|t| t.is(sql, w));
    let table = match (is(0, "update"), is(0, "insert") && is(1, "into")) {
        (true, _) => 1,
        (_, true) => 2,
        _ => return None,
    };
    let table = if is(table + 1, ".") {
        is(table, "main").then_some(table + 2)?
    } else {
        table
    };
    let name = tokens.get(table)?.name(sql).to_ascii_lowercase();
    let refused =
        |t: &Token| matches!(sql[t.start], b'?' | b':' | b'@' | b'$') || t.is(sql, "returning");
    (matches!(name.as_str(), "sqlite_master" | "sqlite_schema") && !tokens.iter().any(refused))
        .then(|| tokens.last().map(|t| t.end))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn empty_statements_before_the_first() {
        for (sql, length) in [
            ("select 1; select 2", 0),
            ("-- a\nselect 1", 0),
            ("; select 1", 1),
            ("/* a */ ; ;select 1;", 11),
            (";;", 0),
            ("", 0),
        ] {
            assert_eq!(empty_statements(sql.as_bytes()), length, "{sql}");
        }
    }

    #[test]
    fn pragma_functions_are_found_in_the_first_statement() {
        for (sql, want) in [
            ("select * from pragma_table_info('t')", true),
            ("select * from PRAGMA_table_info('t')", true),
            ("select 'a''b', \"c\", [d] from pragma_user_version", true),
            ("select 1 /*/ ; */ from pragma_user_version", true),
            ("select 1 -- ;\n from pragma_user_version", true),
            ("select 1; select * from pragma_user_version", false),
            ("select a - b, 'x' from t", false),
            ("select ';' ; select * from pragma_user_version", false),
        ] {
            assert_eq!(names_pragma(sql.as_bytes()), want, "{sql}");
        }
    }

    #[derive(Default)]
    struct Conn {
        synchronous: Cell<Option<u8>>,
        writable: Cell<bool>,
    }

    impl Settings for Conn {
        fn auto_vacuum(&self) -> u8 {
            2
        }
        fn synchronous(&self, _: Option<&str>) -> Option<u8> {
            self.synchronous.get()
        }
        fn set_synchronous(&self, _: Option<&str>, level: u8) {
            self.synchronous.set(Some(level));
        }
        fn set_writable_schema(&self, on: bool) {
            self.writable.set(on);
        }
        fn writable_schema(&self) -> bool {
            self.writable.get()
        }
        fn idle_in_memory(&self) -> bool {
            true
        }
        fn has_table(&self, _schema: Option<&str>, name: &str) -> bool {
            name == "here"
        }
    }

    fn run(conn: &Conn, sql: &str) -> Option<(Instead, usize)> {
        instead(conn, sql.as_bytes(), Look::at(sql.as_bytes()))
    }

    fn sql(conn: &Conn, given: &str) -> String {
        match run(conn, given) {
            Some((Instead::Sql(s), _)) => s,
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn synchronous_levels() {
        let c = Conn::default();
        assert_eq!(run(&c, "PRAGMA synchronous"), None);
        // What php8.5 answers after each of them.
        for (value, level) in [
            ("off", 0),
            ("normal", 1),
            ("full", 2),
            ("EXTRA", 3),
            ("3", 3),
            ("7", 0),
            ("bogus", 1),
            ("on", 1),
        ] {
            let set = sql(&c, &format!("PRAGMA synchronous = {value};"));
            assert_eq!(
                set,
                format!("PRAGMA synchronous={}", level.min(2)),
                "{value}"
            );
            assert_eq!(c.synchronous.get(), Some(level), "{value}");
        }
        assert_eq!(
            sql(&c, "pragma main.synchronous"),
            "SELECT 1 AS synchronous"
        );
        assert_eq!(run(&c, "pragma other.synchronous=1"), None);
    }

    #[test]
    fn other_pragmas() {
        let c = Conn::default();
        assert_eq!(sql(&c, "PRAGMA auto_vacuum"), "SELECT 2 AS auto_vacuum");
        assert_eq!(sql(&c, "PRAGMA auto_vacuum(1)"), "PRAGMA auto_vacuum=NONE");
        let error = |s: &str| Some((Instead::Error(s.to_string()), 0));
        let run = |s: &str| run(&c, s).map(|(i, _)| (i, 0));
        assert_eq!(run("PRAGMA integrity_check(here)"), None);
        assert_eq!(run("PRAGMA integrity_check(5)"), None);
        assert_eq!(run("PRAGMA integrity_check"), None);
        assert_eq!(
            run("PRAGMA main.quick_check('gone')"),
            error("no such table: main.gone")
        );
        assert_eq!(run("SELECT 1"), None);
        assert_eq!(sql(&c, "vacuum;"), "PRAGMA auto_vacuum=NONE");
        assert_eq!(sql(&c, "vacuum \"main\""), "PRAGMA auto_vacuum=NONE");
        assert_eq!(run("VACUUM INTO 'x'"), None);
        assert_eq!(run("CREATE TABLE t(a UNIQUE, UNIQUE(a, 'b'))"), None);
    }

    #[test]
    fn the_length_is_the_statements() {
        let c = Conn::default();
        let text = "/* ; */ PRAGMA synchronous='1' ; SELECT 1";
        assert_eq!(run(&c, text).map(|(_, n)| n), Some(text.len() - 9));
    }

    #[test]
    fn create_statements() {
        let c = Conn::default();
        // The tree gets the name right (`rewrite`); the text stays as it is.
        assert_eq!(
            run(&c, "CREATE TABLE t('it''s' int, UNIQUE ('it''s'))"),
            None
        );
        assert_eq!(
            run(&c, "create virtual table if not exists f using GEOPOLY(a)").map(|(i, _)| i),
            Some(Instead::Error("no such module: GEOPOLY".to_string()))
        );
    }

    #[test]
    fn table_lists() {
        const LIST: &str = "(SELECT * FROM pragma_table_list \
                            WHERE name < '__turso_internal_' OR name >= '__turso_internal`')";
        let c = Conn::default();
        for (given, want) in [
            (
                "select a from X where b",
                "select a from X AS pragma_table_list where b",
            ),
            ("select a from X as t, u", "select a from X as t, u"),
            ("select a from u, X t", "select a from u, X t"),
            (
                "select 'pragma_table_list' from X",
                "select 'pragma_table_list' from X AS pragma_table_list",
            ),
        ] {
            let made = sql(&c, &given.replace('X', "pragma_table_list"));
            assert_eq!(made, want.replace('X', LIST));
        }
        assert_eq!(run(&c, "select * from pragma_table_list('t')"), None);
    }

    #[test]
    fn pragmas_of_objects() {
        const INFO: &str = "SELECT \"seqno\" AS \"seqno\", \"cid\" AS \"cid\", \
                            \"name\" AS \"name\" FROM pragma_index_info";
        let c = Conn::default();
        assert_eq!(
            sql(&c, "pragma index_info('it''s')"),
            format!("{INFO}('it''s')")
        );
        assert_eq!(
            sql(&c, "pragma main.index_info = i"),
            format!("{INFO}('i', 'main')")
        );
        assert_eq!(sql(&c, "pragma index_info"), NOTHING);
        assert_eq!(
            run(&c, "select * from pragma_table_info('t', 'main')"),
            None
        );
    }

    #[test]
    fn deleting_from_the_schema() {
        let c = Conn::default();
        let sql = b"delete from \"main\".sqlite_master where type in ('view');";
        assert_eq!(schema_delete(&c, sql), None);
        let made = run(&c, "PRAGMA writable_schema = 1").map(|(made, _)| made);
        assert_eq!(made, Some(Instead::Sql(NOTHING.to_string())));
        assert_eq!(
            schema_delete(&c, sql),
            Some((
                "SELECT type, name FROM main.sqlite_master where type in ('view')".to_string(),
                sql.len()
            ))
        );
        assert_eq!(schema_delete(&c, b"delete from t where a = 1"), None);
        assert_eq!(
            schema_delete(&c, b"delete from sqlite_master where name = ?"),
            None
        );
    }

    #[test]
    fn compound_order_by_custom_collation() {
        let c = Conn::default();
        assert_eq!(
            sql(&c, "SELECT 'a' UNION SELECT 'b' ORDER BY 1 COLLATE reverse"),
            "SELECT * FROM (SELECT 'a' UNION SELECT 'b') ORDER BY 1 COLLATE reverse"
        );
        assert_eq!(
            sql(
                &c,
                "SELECT 'a' UNION ALL SELECT 'b' ORDER BY 1 COLLATE reverse LIMIT 1;"
            ),
            "SELECT * FROM (SELECT 'a' UNION ALL SELECT 'b') ORDER BY 1 COLLATE reverse LIMIT 1"
        );
        assert_eq!(
            run(&c, "SELECT 'a' UNION SELECT 'b' ORDER BY 1 COLLATE nocase"),
            None
        );
        assert_eq!(run(&c, "SELECT 'a' ORDER BY 1 COLLATE reverse"), None);
    }
}
