// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The text of the schema. `SQLite` keeps a `CREATE` statement as it was
//! written and edits that text in `ALTER TABLE`; the engine writes both anew
//! from the tree. A text of ours takes the place of the engine's only if it
//! says the same ([`same`]).

use crate::compat::{quoted, tokens, Token};
use crate::rewrite::{self, Visit};
use std::cell::RefCell;
use turso_core::ast::{
    As, Cmd, ColumnConstraint, CreateTableBody, ResultColumn, Stmt, TableConstraint,
};

/// The tokens of all of `sql`, also those after a `;`.
fn all_tokens(sql: &str) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::new();
    let mut from = 0;
    while let Some(rest) = sql.as_bytes().get(from..) {
        let more = tokens(rest);
        let Some(last) = more.last() else { break };
        let end = from + last.end;
        out.extend(more.iter().map(|t| Token {
            start: t.start + from,
            end: t.end + from,
        }));
        from = end;
    }
    out
}

/// A `CREATE` statement up to the name of what it makes.
struct Head {
    /// `table`, `index`, `view` or `trigger`.
    kind: &'static str,
    unique: bool,
    /// The database it names (`temp` for `CREATE TEMP`).
    database: Option<String>,
    /// The index of the token with the name.
    name: usize,
}

fn head(sql: &[u8], tokens: &[Token]) -> Option<Head> {
    let is = |i: usize, w: &str| tokens.get(i).is_some_and(|t| t.is(sql, w));
    if !is(0, "create") {
        return None;
    }
    let mut at = 1;
    let mut database = None;
    if is(at, "temp") || is(at, "temporary") {
        database = Some("temp".to_string());
        at += 1;
    }
    let unique = is(at, "unique");
    at += usize::from(unique);
    let kind = ["table", "index", "view", "trigger"]
        .into_iter()
        .find(|k| is(at, k))?;
    at += 1;
    if is(at, "if") && is(at + 1, "not") {
        at += 3;
    }
    if is(at + 1, ".") {
        database = Some(tokens.get(at)?.name(sql));
        at += 2;
    }
    tokens.get(at)?;
    Some(Head {
        kind,
        unique,
        database,
        name: at,
    })
}

/// `sqlite_schema.sql` for the `CREATE TABLE` statement `input`
/// (`sqlite3EndTable()`); none for `CREATE TABLE ... AS`.
pub(crate) fn created_table(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let all = tokens(bytes);
    let head = head(bytes, &all)?;
    if head.kind != "table" || !all.get(head.name + 1)?.is(bytes, "(") {
        return None;
    }
    let (end, body) = match all.last()? {
        t if t.is(bytes, ";") => (t.start, &all[..all.len() - 1]),
        _ => (input.len(), &all[..]),
    };
    // Up to the parenthesis, or with what follows the options.
    let last = body.last()?;
    let end = if last.is(bytes, ")") { last.end } else { end };
    let text = input.get(all.get(head.name)?.start..end)?;
    Some(format!("CREATE TABLE {text}"))
}

thread_local! {
    /// The last `CREATE VIRTUAL TABLE` that was read: the engine translates it
    /// right after that.
    static VIRTUAL: RefCell<String> = const { RefCell::new(String::new()) };
}

pub(crate) fn note_virtual_table(sql: &str) {
    VIRTUAL.with_borrow_mut(|last| sql.clone_into(last));
}

/// The text `SQLite` stores for the virtual table `name`: that of the statement,
/// from the name on.
pub(crate) fn virtual_table(name: &str) -> Option<String> {
    VIRTUAL.with_borrow(|sql| {
        let bytes = sql.as_bytes();
        let all = tokens(bytes);
        let using = all.iter().position(|t| t.is(bytes, "using"))?;
        let own = all.get(using.checked_sub(1)?)?;
        let last = all.iter().rfind(|t| !t.is(bytes, ";"))?;
        let text = sql.get(own.start..last.end)?;
        own.name(bytes)
            .eq_ignore_ascii_case(name)
            .then(|| format!("CREATE VIRTUAL TABLE {text}"))
    })
}

/// Takes out what differs between texts that say the same.
struct Plain;

impl Visit for Plain {
    fn check(&mut self, source: &mut Option<String>) {
        *source = None;
    }

    fn column(&mut self, c: &mut ResultColumn) {
        if let ResultColumn::Expr(_, name @ Some(As::ImplicitColumnName(_))) = c {
            *name = None;
        }
    }
}

fn plain(sql: &str) -> Option<Stmt> {
    let (cmd, _) = rewrite::parse_unnamed(sql).ok()?;
    let Some(Cmd::Stmt(mut stmt)) = cmd else {
        return None;
    };
    rewrite::visit(&mut stmt, &mut Plain);
    if let Stmt::CreateTable { body, .. } = &mut stmt {
        // The engine's text lacks those of the application.
        crate::collations::take(body).ok()?;
    }
    if let Stmt::CreateTable { if_not_exists, .. }
    | Stmt::CreateIndex { if_not_exists, .. }
    | Stmt::CreateView { if_not_exists, .. }
    | Stmt::CreateTrigger { if_not_exists, .. } = &mut stmt
    {
        // The engine keeps the words.
        *if_not_exists = false;
    }
    if let Stmt::CreateTable {
        body:
            CreateTableBody::ColumnsAndConstraints {
                columns,
                constraints,
                options,
            },
        ..
    } = &mut stmt
    {
        let key: Vec<&str> = constraints
            .iter()
            .filter_map(|c| match &c.constraint {
                TableConstraint::PrimaryKey { columns, .. } => Some(columns),
                _ => None,
            })
            .flatten()
            .filter_map(|c| Some(crate::collations::column_of(c)?.0.as_str()))
            .filter(|_| options.contains_without_rowid())
            .collect();
        // The engine writes the constraints of a column in its own order,
        // leaves out BINARY and NULL, and adds NOT NULL to the key of a table
        // WITHOUT ROWID, which it has in any case.
        for c in columns {
            let name = c.col_name.as_str();
            let is_key = key.iter().any(|k| k.eq_ignore_ascii_case(name));
            c.constraints.retain(|c| match &c.constraint {
                ColumnConstraint::Collate { collation_name } => {
                    !collation_name.as_str().eq_ignore_ascii_case("binary")
                }
                ColumnConstraint::NotNull {
                    nullable,
                    conflict_clause,
                } => !(*nullable || is_key && conflict_clause.is_none()),
                _ => true,
            });
            c.constraints.sort_by_cached_key(|c| format!("{c:?}"));
        }
        for text in [&mut options.without_rowid_text, &mut options.strict_text] {
            *text = text.take().map(|_| String::new());
        }
    }
    Some(stmt)
}

/// Whether the `CREATE TABLE` `text` is read as this very `body`: quicker
/// than [`same`], and what an ordinary statement needs.
pub(crate) fn makes(text: &str, body: &CreateTableBody) -> bool {
    let Ok((Some(Cmd::Stmt(Stmt::CreateTable { body: mut own, .. })), _)) =
        rewrite::parse_stored(text)
    else {
        return false;
    };
    // Those of the application are taken out of `body`.
    crate::collations::take(&mut own).is_ok() && own == *body
}

/// Whether two texts of the schema say the same.
pub(crate) fn same(a: &str, b: &str) -> bool {
    match (plain(a), plain(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Whether `text` says the same as `engine`, the engine's text after a change
/// of what was `before` (nothing for a new object). In that, the columns of a view that had their name
/// from the text of an expression keep it as one that is given, and new names
/// may be in lower case.
pub(crate) fn same_after(text: &str, engine: &str, before: Option<&str>) -> bool {
    /// The texts of expressions that are names.
    #[derive(Default)]
    struct Texts(Vec<String>);
    impl Visit for Texts {
        fn column(&mut self, c: &mut ResultColumn) {
            if let ResultColumn::Expr(_, Some(As::ImplicitColumnName(n))) = c {
                self.0.push(n.as_str().to_string());
            }
        }
    }
    /// Takes them out where they are given names.
    struct Without(Vec<String>);
    impl Visit for Without {
        fn column(&mut self, c: &mut ResultColumn) {
            if let ResultColumn::Expr(_, name @ Some(As::As(_))) = c {
                let known =
                    |n: &As| matches!(n, As::As(n) if self.0.iter().any(|t| t == n.as_str()));
                name.take_if(|n| known(n));
            }
        }
    }
    if same(text, engine) {
        return true;
    }
    let lower = str::to_ascii_lowercase;
    let before = lower(before.unwrap_or(text));
    let mut texts = Texts::default();
    if let Ok((Some(mut cmd), _)) = rewrite::parse_unnamed(&before) {
        rewrite::visit(rewrite::statement(&mut cmd), &mut texts);
    }
    let (Some(text), Some(mut engine)) = (plain(&lower(text)), plain(&lower(engine))) else {
        return false;
    };
    rewrite::visit(&mut engine, &mut Without(texts.0));
    text == engine
}

/// The definitions of the columns in a `CREATE TABLE`, and the token that
/// ends the last one: the comma before the constraints or the parenthesis.
fn columns<'a>(sql: &[u8], tokens: &'a [Token]) -> Option<(Vec<&'a [Token]>, &'a Token)> {
    let head = head(sql, tokens).filter(|h| h.kind == "table")?;
    let open = head.name + 1;
    if !tokens.get(open)?.is(sql, "(") {
        return None;
    }
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut from = open + 1;
    let mut before = open;
    for (i, t) in tokens.iter().enumerate().skip(open) {
        match t.bytes(sql) {
            b"(" => depth += 1,
            b")" => depth = depth.checked_sub(1)?,
            _ => {}
        }
        let ends = depth == 0;
        if ends || (depth == 1 && t.is(sql, ",")) {
            let part = tokens.get(from..i)?;
            let constraint = ["constraint", "primary", "unique", "check", "foreign"]
                .iter()
                .any(|w| part.first().is_some_and(|t| t.is(sql, w)));
            if constraint {
                return Some((parts, tokens.get(before)?));
            }
            parts.push(part);
            before = i;
            from = i + 1;
        }
        if ends {
            return Some((parts, t));
        }
    }
    None
}

/// The columns of a `CREATE TABLE` with a default value, and its text as
/// `PRAGMA table_info` shows it (`sqlite3AddDefaultValue()`).
pub(crate) fn defaults(sql: &str) -> Vec<(String, String)> {
    let bytes = sql.as_bytes();
    let all = tokens(bytes);
    let Some((parts, _)) = columns(bytes, &all) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for part in parts {
        let mut depth = 0i32;
        for (i, t) in part.iter().enumerate().skip(1) {
            match t.bytes(bytes) {
                b"(" => depth += 1,
                b")" => depth -= 1,
                _ if depth == 0 && t.is(bytes, "default") => {
                    if let Some(text) = default(sql, &part[i + 1..]) {
                        out.push((part[0].name(bytes), text.to_string()));
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// The columns of a `CREATE TABLE` with their types as they were written.
pub(crate) fn types(sql: &str) -> Vec<(String, String)> {
    const CONSTRAINTS: [&str; 11] = [
        "constraint",
        "primary",
        "not",
        "null",
        "unique",
        "check",
        "default",
        "collate",
        "references",
        "generated",
        "as",
    ];
    let bytes = sql.as_bytes();
    let all = tokens(bytes);
    let (parts, _) = columns(bytes, &all).unwrap_or((Vec::new(), &Token { start: 0, end: 0 }));
    let of = |part: &[Token]| {
        let (name, rest) = part.split_first()?;
        let ends = |t: &Token| CONSTRAINTS.iter().any(|w| t.is(bytes, w));
        let words = rest.get(..rest.iter().position(ends).unwrap_or(rest.len()))?;
        let kind = match words {
            [] => String::new(),
            [one] => {
                let kind = one.name(bytes);
                // `sqlite3StdType`
                let all = ["ANY", "BLOB", "INT", "INTEGER", "REAL", "TEXT"];
                let known = all.iter().find(|k| kind.eq_ignore_ascii_case(k));
                known.map_or(kind, |k| (*k).to_string())
            }
            [first, .., last] => sql.get(first.start..last.end)?.to_string(),
        };
        Some((name.name(bytes), kind))
    };
    parts.into_iter().filter_map(of).collect()
}

/// The text of a default value: what `tokens` starts with.
fn default<'a>(sql: &'a str, tokens: &[Token]) -> Option<&'a str> {
    let bytes = sql.as_bytes();
    let first = tokens.first()?;
    if first.is(bytes, "(") {
        let mut depth = 0i32;
        let close = tokens.iter().find(|t| {
            match t.bytes(bytes) {
                b"(" => depth += 1,
                b")" => depth -= 1,
                _ => {}
            }
            depth == 0
        })?;
        return sql.get(first.end..close.start).map(str::trim);
    }
    let signed = first.is(bytes, "-") || first.is(bytes, "+");
    let blob = first.is(bytes, "x")
        && tokens
            .get(1)
            .is_some_and(|t| t.start == first.end && bytes[t.start] == b'\'');
    let last = tokens.get(usize::from(signed || blob))?;
    sql.get(first.start..last.end)
}

/// What a statement does to the texts of the schema.
#[derive(Debug, PartialEq, Eq)]
enum Edit {
    Created {
        kind: &'static str,
        name: String,
        text: String,
        /// `IF NOT EXISTS`
        unless: bool,
    },
    RenameTable {
        old: String,
        new: String,
    },
    RenameColumn {
        old: String,
        new: String,
        /// The new name was given in quotes.
        quoted: bool,
    },
    Add {
        table: String,
        definition: String,
    },
    Drop {
        table: String,
        column: String,
    },
}

/// A statement whose text, or edit of a text, `SQLite` keeps otherwise than
/// the engine.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Change {
    /// The database, as far as the statement names it.
    pub database: Option<String>,
    /// The table it is about.
    pub table: Option<String>,
    edit: Edit,
}

/// An object of the schema: its type, name and text.
pub(crate) type Object = [String; 3];

fn start(sql: &[u8]) -> &[u8] {
    let blank = sql.iter().take_while(|b| b.is_ascii_whitespace()).count();
    sql.get(blank..).unwrap_or(&[])
}

/// The change the statement `sql` makes to the texts of the schema.
pub(crate) fn change(sql: &[u8]) -> Option<Change> {
    // Nothing else costs more than this look.
    let first = start(sql);
    let word = |w: &[u8]| {
        first
            .get(..w.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(w))
    };
    if !word(b"create") && !word(b"alter") && !word(b"--") && !word(b"/*") {
        return None;
    }
    let sql = std::str::from_utf8(sql).ok()?;
    let bytes = sql.as_bytes();
    let mut all = all_tokens(sql);
    let semicolon = all.last().filter(|t| t.is(bytes, ";")).copied();
    while all.last().is_some_and(|t| t.is(bytes, ";")) {
        all.pop();
    }
    if all.first()?.is(bytes, "alter") {
        return alter(sql, &all);
    }
    let head = head(bytes, &all)?;
    let name = all.get(head.name)?;
    // Up to the `;` or the end, comments and blanks included, for an index;
    // without the blanks at the end for a view; up to the last word for a trigger
    // (`sqlite3CreateIndex()`, `sqlite3CreateView()`, `sqlite3FinishTrigger()`).
    let kind = head.kind;
    let end = match kind {
        "index" | "view" => semicolon.map_or(sql.len(), |t| t.start),
        "table" => return None,
        _ => all.last()?.end,
    };
    let unique = if head.unique { "UNIQUE " } else { "" };
    let mut text = sql.get(name.start..end)?;
    if kind == "view" {
        text = text.trim_end_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    }
    let on = all.iter().skip(head.name).position(|t| t.is(bytes, "on"));
    let table = on.filter(|_| kind != "view").and_then(|on| {
        let at = head.name + on + 1;
        let qualified = all.get(at + 1).is_some_and(|t| t.is(bytes, "."));
        all.get(if qualified { at + 2 } else { at })
    });
    Some(Change {
        database: head.database,
        table: table.map(|t| t.name(bytes)),
        edit: Edit::Created {
            kind,
            name: name.name(bytes),
            text: format!("CREATE {unique}{} {text}", kind.to_ascii_uppercase()),
            unless: all.iter().take(head.name).any(|t| t.is(bytes, "exists")),
        },
    })
}

/// The text `SQLite` stores of the object that `sql` creates.
pub(crate) fn created(sql: &[u8]) -> Option<String> {
    match change(sql)?.edit {
        Edit::Created { text, .. } => Some(text),
        _ => None,
    }
}

fn alter(sql: &str, tokens: &[Token]) -> Option<Change> {
    let bytes = sql.as_bytes();
    let is = |i: usize, w: &str| tokens.get(i).is_some_and(|t| t.is(bytes, w));
    if !is(1, "table") {
        return None;
    }
    let (database, at) = if is(3, ".") {
        (Some(tokens.get(2)?.name(bytes)), 4)
    } else {
        (None, 2)
    };
    let table = tokens.get(at)?.name(bytes);
    let about = Some(table.clone());
    let verb = at + 1;
    let column = verb + 1 + usize::from(is(verb + 1, "column") && tokens.len() > verb + 2);
    let name = |i: usize| tokens.get(i).map(|t| t.name(bytes));
    let edit = if is(verb, "rename") && is(verb + 1, "to") && tokens.len() == verb + 3 {
        Edit::RenameTable {
            old: table,
            new: name(verb + 2)?,
        }
    } else if is(verb, "rename") && is(column + 1, "to") && tokens.len() == column + 3 {
        let new = tokens.get(column + 2)?;
        Edit::RenameColumn {
            old: name(column)?,
            new: new.name(bytes),
            quoted: matches!(bytes[new.start], b'"' | b'\'' | b'`' | b'['),
        }
    } else if is(verb, "add") {
        let text = sql.get(tokens.get(column)?.start..tokens.last()?.end)?;
        Edit::Add {
            table,
            definition: text.to_string(),
        }
    } else if is(verb, "drop") && tokens.len() == column + 1 {
        Edit::Drop {
            table,
            column: name(column)?,
        }
    } else {
        return None;
    };
    Some(Change {
        database,
        table: about,
        edit,
    })
}

/// `sql` with `new` in place of each of `tokens`.
fn replaced(sql: &str, tokens: &[Token], new: impl Fn(Token) -> String) -> Option<String> {
    let mut out = String::with_capacity(sql.len());
    let mut copied = 0;
    for t in tokens {
        out.push_str(sql.get(copied..t.start)?);
        out.push_str(&new(*t));
        copied = t.end;
    }
    out.push_str(sql.get(copied..)?);
    Some(out)
}

/// The names in `sql` that `RENAME` changes from `from` to `new`: only those
/// that mean the table or column. The engine has found them for its own text
/// of the object, which has the same names in the same order.
fn renamed(sql: &str, engine: &str, from: &str, new: &str) -> Option<Vec<Token>> {
    let names = |text: &str| -> Vec<(Token, String)> {
        let bytes = text.as_bytes();
        let name = |t: &Token| bytes[t.start] != b'\'' && t.is_name(bytes);
        let named = |t: Token| (t, t.name(bytes));
        all_tokens(text)
            .into_iter()
            .filter(name)
            .map(named)
            .filter(|(_, n)| n.eq_ignore_ascii_case(from) || n.eq_ignore_ascii_case(new))
            .collect()
    };
    let (own, engine) = (names(sql), names(engine));
    if own.len() != engine.len() {
        return None;
    }
    let case_only = from.eq_ignore_ascii_case(new);
    let changed = |((token, own), (_, engine)): ((Token, String), (Token, String))| {
        // The engine has some of the new names in lower case.
        let to_new = engine == new || !case_only && engine.eq_ignore_ascii_case(new);
        (own.eq_ignore_ascii_case(from) && to_new).then_some(token)
    };
    Some(own.into_iter().zip(engine).filter_map(changed).collect())
}

/// `sql` after what is called `from` in it got the name `new`: `engine` is the
/// engine's text of that.
pub(crate) fn after_rename(sql: &str, engine: &str, from: &str, new: &str) -> Option<String> {
    let meant = renamed(sql, engine, from, new)?;
    replaced(sql, &meant, |_| quoted(new))
}

impl Change {
    /// Whether the objects as they are before the statement are needed.
    pub fn edits(&self) -> bool {
        !matches!(self.edit, Edit::Created { unless: false, .. })
    }

    /// What it is called in the error of a trigger that can't run after it;
    /// none if `SQLite` doesn't look at the triggers then.
    pub fn after(&self) -> Option<&'static str> {
        match self.edit {
            Edit::RenameTable { .. } | Edit::RenameColumn { .. } => Some("rename"),
            Edit::Drop { .. } => Some("drop column"),
            Edit::Created { .. } | Edit::Add { .. } => None,
        }
    }

    /// The text `SQLite` has after the change for an object of the schema,
    /// from the texts `before` it. The caller compares it with the engine's,
    /// which is `engine`.
    pub fn text(&self, kind: &str, name: &str, engine: &str, before: &[Object]) -> Option<String> {
        let eq = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        let old = |name: &str| {
            before
                .iter()
                .find(|[k, n, _]| k == kind && eq(n, name))
                .map(|[_, _, sql]| sql.as_str())
        };
        match &self.edit {
            Edit::Created {
                kind: made,
                name: own,
                text,
                unless,
            } => (kind == *made && eq(name, own) && !(*unless && old(name).is_some()))
                .then(|| text.clone()),
            Edit::RenameTable { old: from, new } => {
                let own = kind == "table" && eq(name, new);
                after_rename(old(if own { from } else { name })?, engine, from, new)
            }
            Edit::RenameColumn {
                old: from,
                new,
                quoted: always,
            } => {
                let sql = old(name)?;
                let meant = renamed(sql, engine, from, new)?;
                replaced(sql, &meant, |t| {
                    let plain = !matches!(sql.as_bytes()[t.start], b'"' | b'`' | b'[');
                    if plain && !always {
                        new.clone()
                    } else {
                        quoted(new)
                    }
                })
            }
            Edit::Add { table, definition } => {
                if kind != "table" || !eq(name, table) {
                    return None;
                }
                let sql = old(name)?;
                let all = tokens(sql.as_bytes());
                let (_, end) = columns(sql.as_bytes(), &all)?;
                let (head, tail) = (sql.get(..end.start)?, sql.get(end.start..)?);
                Some(format!("{head}, {definition}{tail}"))
            }
            Edit::Drop { table, column } => {
                if kind != "table" || !eq(name, table) {
                    return None;
                }
                let sql = old(name)?;
                let bytes = sql.as_bytes();
                let all = tokens(bytes);
                let (parts, end) = columns(bytes, &all)?;
                let at = parts
                    .iter()
                    .position(|p| p.first().is_some_and(|t| eq(&t.name(bytes), column)))?;
                let (from, to) = if let Some(next) = parts.get(at + 1) {
                    (parts[at].first()?.start, next.first()?.start)
                } else {
                    // From the comma in front of it.
                    let own = parts[at].first()?.start;
                    (sql.get(..own)?.rfind(',')?, end.start)
                };
                Some(format!("{}{}", sql.get(..from)?, sql.get(to..)?))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_of_a_table() {
        for (sql, want) in [
            (
                "create  temp table if not exists x.`t 1` ( a int , -- c\n b ) ;",
                Some("CREATE TABLE `t 1` ( a int , -- c\n b )"),
            ),
            (
                "CREATE TABLE t(a int) strict ;",
                Some("CREATE TABLE t(a int) strict "),
            ),
            ("create table t as select 1", None),
        ] {
            assert_eq!(created_table(sql).as_deref(), want, "{sql}");
        }
    }

    #[test]
    fn types_as_written() {
        let sql = "CREATE TABLE t(id integer primary key, n varchar( 9 ) not null, \
                   d NUMERIC(10, 2) default 1, w double  precision, x, y text check (y > 1), \
                   unique (n))";
        let want = [
            ("id", "INTEGER"),
            ("n", "varchar( 9 )"),
            ("d", "NUMERIC(10, 2)"),
            ("w", "double  precision"),
            ("x", ""),
            ("y", "TEXT"),
        ];
        let got = types(sql);
        for ((name, kind), want) in got.iter().zip(want) {
            assert_eq!((name.as_str(), kind.as_str()), want);
        }
    }

    #[test]
    fn default_values() {
        let sql = "CREATE TABLE t(a float default -1.23, b default (0), c default ( 1+2 ), \
                   d default x'41' not null, e text, f default 'a,b', g default 1e-5, \
                   check (a > default_), primary key (a))";
        let want = [
            ("a", "-1.23"),
            ("b", "0"),
            ("c", "1+2"),
            ("d", "x'41'"),
            ("f", "'a,b'"),
            ("g", "1e-5"),
        ];
        let want: Vec<_> = want
            .iter()
            .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
            .collect();
        assert_eq!(defaults(sql), want);
    }

    fn after(
        sql: &str,
        [kind, name, engine]: [&str; 3],
        before: &[(&str, &str, &str)],
    ) -> Option<String> {
        let before: Vec<Object> = before
            .iter()
            .map(|(k, n, s)| [(*k).to_string(), (*n).to_string(), (*s).to_string()])
            .collect();
        change(sql.as_bytes())?.text(kind, name, engine, &before)
    }

    #[test]
    fn alter_edits_the_text() {
        let table = "CREATE TABLE `t 1`(`id` int, v text, unique (v))";
        let index = "CREATE INDEX \"ix\" on \"t 1\"(\"v\")";
        let view = "CREATE VIEW w as select v, o.v, 'v' from \"t 1\", o";
        let before = [
            ("table", "t 1", table),
            ("index", "ix", index),
            ("view", "w", view),
        ];
        // With the engine's text, for the statements that need it.
        let check = |sql: &str, kind: &str, name: &str, engine: &str, want: &str| {
            assert_eq!(
                after(sql, [kind, name, engine], &before).as_deref(),
                Some(want),
                "{sql}"
            );
        };
        let rename = "alter table `t 1` rename to u;";
        check(
            rename,
            "table",
            "u",
            "CREATE TABLE u (id int, v text, UNIQUE (v))",
            "CREATE TABLE \"u\"(`id` int, v text, unique (v))",
        );
        check(
            rename,
            "index",
            "ix",
            "CREATE INDEX ix ON u (v)",
            "CREATE INDEX \"ix\" on \"u\"(\"v\")",
        );
        check(
            rename,
            "view",
            "w",
            "CREATE VIEW w AS SELECT v, o.v, 'v' FROM u, o",
            "CREATE VIEW w as select v, o.v, 'v' from \"u\", o",
        );
        let column = "alter table \"t 1\" rename column v to w";
        check(
            column,
            "table",
            "t 1",
            "CREATE TABLE \"t 1\" (id int, w text, UNIQUE (w))",
            "CREATE TABLE `t 1`(`id` int, w text, unique (w))",
        );
        check(
            column,
            "index",
            "ix",
            "CREATE INDEX ix ON \"t 1\" (w)",
            "CREATE INDEX \"ix\" on \"t 1\"(\"w\")",
        );
        check(
            column,
            "view",
            "w",
            "CREATE VIEW w AS SELECT w, o.v, 'v' FROM \"t 1\", o",
            "CREATE VIEW w as select w, o.v, 'v' from \"t 1\", o",
        );
        check(
            "alter table \"t 1\" add x int default 5 ;",
            "table",
            "t 1",
            "",
            "CREATE TABLE `t 1`(`id` int, v text, x int default 5, unique (v))",
        );
        check(
            "alter table \"t 1\" drop column id",
            "table",
            "t 1",
            "",
            "CREATE TABLE `t 1`(v text, unique (v))",
        );
    }

    #[test]
    fn texts_that_say_the_same() {
        assert!(same(
            "CREATE TABLE t(a int primary key, check (a>1)) without rowid",
            "CREATE TABLE \"t\" (a int PRIMARY KEY, CHECK (a > 1)) WITHOUT ROWID"
        ));
        assert!(!same("CREATE TABLE t(a int)", "CREATE TABLE t(a text)"));
        assert!(!same("CREATE TABLE t(a int", "CREATE TABLE t(a int"));
    }

    #[test]
    fn a_renamed_view_says_the_same() {
        let before = "CREATE VIEW v as select a  , t.C+1, (select max(c  ) from t) from t";
        let engine = "CREATE VIEW v AS SELECT a, t.d2 + 1 AS \"t.C+1\", \
                      (SELECT max (d2) AS \"max(c  )\" FROM t) AS \"(select max(c  ) from t)\" FROM t";
        let text = "CREATE VIEW v as select a  , t.D2+1, (select max(D2  ) from t) from t";
        assert!(!same(text, engine));
        assert!(same_after(text, engine, Some(before)));
        let other = text.replace("+1", "+2");
        assert!(!same_after(&other, engine, Some(before)));
        let made = "CREATE VIEW v AS SELECT a + 1 AS \"a+1\" FROM t";
        assert!(same_after("CREATE VIEW v as select a+1 from t", made, None));
        assert!(!same_after(
            "CREATE VIEW v as select a+2 from t",
            made,
            None
        ));
    }

    #[test]
    fn created_objects() {
        for (sql, kind, name, want) in [
            (
                "create unique index if not exists main.i on t(a) ;",
                "index",
                "i",
                "CREATE UNIQUE INDEX i on t(a) ",
            ),
            (
                "create trigger r after insert on t begin delete from u; select 1; end;",
                "trigger",
                "r",
                "CREATE TRIGGER r after insert on t begin delete from u; select 1; end",
            ),
            (
                "create view v as select 1 ;",
                "view",
                "v",
                "CREATE VIEW v as select 1",
            ),
            (
                "create view v as select 1 -- one\n ;",
                "view",
                "v",
                "CREATE VIEW v as select 1 -- one",
            ),
            (
                "create index i on t(a) /* all */  ",
                "index",
                "i",
                "CREATE INDEX i on t(a) /* all */  ",
            ),
            (
                "create trigger r after insert on t begin select 1; end -- one",
                "trigger",
                "r",
                "CREATE TRIGGER r after insert on t begin select 1; end",
            ),
        ] {
            assert_eq!(
                after(sql, [kind, name, ""], &[]).as_deref(),
                Some(want),
                "{sql}"
            );
        }
        assert_eq!(change(b"select 1"), None);
    }

    #[test]
    fn virtual_table_matches_case_insensitively() {
        note_virtual_table("create virtual table if not exists main.Notes using FTS5(body);");
        assert_eq!(
            virtual_table("notes").as_deref(),
            Some("CREATE VIRTUAL TABLE Notes using FTS5(body)")
        );
        assert_eq!(
            virtual_table("Notes").as_deref(),
            Some("CREATE VIRTUAL TABLE Notes using FTS5(body)")
        );
        assert_eq!(virtual_table("other"), None);
    }
}
