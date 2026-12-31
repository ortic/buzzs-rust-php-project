// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `INSTEAD OF` triggers.
//!
//! The engine stores and reads such triggers, but neither makes nor fires
//! them. It fires `BEFORE INSERT` triggers of tables. So a statement that
//! writes to a view is prepared as an `INSERT` into a table with the values
//! the triggers see, `old.x` and `new.x`, as columns, and with copies of the
//! triggers. The last trigger of that table says `raise(IGNORE)`: no row gets
//! any further, so the table needs no page of the file.
//!
//! These tables and copies are in the engine's schema only while it prepares
//! the statement ([`Scope`]). No statement that changes, lists or copies the
//! schema meets them, and nothing of them is ever written. Their names have a
//! NUL, which no name in a statement has.
//!
//! What this can't express is refused: see [`refused`].

use crate::compat::quoted;
use crate::dialect::{self, Object, PhpDialect, Rules};
use crate::rewrite::{self, Visit};
use crate::{rtree_sql, texts};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;
use turso_core as tc;
use turso_core::ast::{
    AlterTableBody, As, Cmd, Expr, FromClause, InsertBody, JoinOperator, JoinedSelectTable,
    Literal, Name, OneSelect, Operator, QualifiedName, ResolveType, ResultColumn, Select,
    SelectBody, SelectTable, Set, Stmt, TriggerCmd, TriggerEvent, TriggerTime, Type, Update,
    Upsert, UpsertDo, With,
};
use turso_core::schema::ident::Ident;
use turso_core::schema::view::extract_view_columns;
use turso_core::schema::{BTreeTable, Schema, Table, Trigger, View};
use turso_core::{
    Catalog, CatalogCmd, CmdContext, CreateTrigger, CreateVirtualTable, DropTrigger, Insn,
    LimboError, LoadStep, NamespaceId, ProgramBuilder, RenameColumn, RewrittenTrigger,
    SqliteCatalog,
};

/// The function that keeps a row of `RETURNING`.
pub(crate) const KEEP: &str = "__ferric_returned";

/// The page of a table that never gets a row.
const NO_PAGE: i64 = 0;

/// How many values the engine takes in a row of a query. An `UPDATE` has two
/// for each column of the view.
const MOST_VALUES: usize = 2000;

/// The names of a rowid.
const ROWID: [&str; 3] = ["rowid", "_rowid_", "oid"];

fn error(message: impl Into<String>) -> LimboError {
    LimboError::ParseError(message.into())
}

/// The error for what can't be done here though `SQLite` can.
fn refused(what: &str) -> LimboError {
    error(format!("{what} is not supported on a view with triggers"))
}

fn name(text: impl Into<String>) -> Name {
    Name::exact(text.into())
}

fn column(table: &str, column: impl Into<String>) -> Box<Expr> {
    Box::new(Expr::Qualified(name(table), name(column)))
}

fn literal(number: &str) -> Expr {
    Expr::Literal(Literal::Numeric(number.to_string()))
}

fn is_rowid(name: &str) -> bool {
    ROWID.iter().any(|n| name.eq_ignore_ascii_case(n))
}

/// What of ours is in the engine's schema now.
#[derive(Default)]
pub(crate) struct Installed {
    tables: Vec<String>,
    /// Our copy of a table's trigger, and the trigger itself.
    replaced: Vec<(Arc<Trigger>, Arc<Trigger>)>,
    /// The names of views that a table has too, for an `ALTER TABLE`.
    stand_ins: Vec<String>,
    /// The triggers of views in attached databases, for the same.
    moved: Vec<Moved>,
}

/// A trigger of a view in an attached database, whose schema can't get a table
/// beside the view. The table is in `main`, under a name of ours, and the
/// engine reads the trigger as one of it.
struct Moved {
    sql: String,
    table: String,
    /// How often the engine has read the text. First it looks whether what the
    /// trigger names is there, the view too, then it changes the text.
    reads: usize,
    /// What the engine makes of the names of the table and of the view.
    names: Option<(String, String)>,
}

/// A trigger that is being made: what its row in `sqlite_schema` says.
pub(crate) struct Stored {
    view: String,
    sql: String,
}

/// While this lives, the engine copies one of the databases: the triggers it
/// makes then are those of that one.
pub(crate) struct Copying<'a>(&'a Rules, bool, Option<String>);

impl<'a> Copying<'a> {
    pub fn new(rules: &'a Rules, schema: &str) -> Self {
        crate::rtree::reads_triggers(None);
        let attached = Some(schema).filter(|name| !name.eq_ignore_ascii_case("main"));
        let had = rules.copied.replace(attached.map(str::to_string));
        Copying(rules, rules.copying.replace(true), had)
    }
}

impl Drop for Copying<'_> {
    fn drop(&mut self) {
        self.0.copying.set(self.1);
        self.0.copied.replace(self.2.take());
    }
}

/// While this lives, statements on views can be prepared.
pub(crate) struct Scope<'a> {
    conn: &'a Arc<tc::Connection>,
    rules: &'a Rules,
}

impl<'a> Scope<'a> {
    pub fn new(conn: &'a Arc<tc::Connection>, rules: &'a Rules) -> Self {
        Scope { conn, rules }
    }
}

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        uninstall(self.conn, self.rules);
    }
}

/// Takes out of the engine's schema what [`rewrite`] put there.
pub(crate) fn uninstall(conn: &tc::Connection, rules: &Rules) {
    *rules.made_trigger.borrow_mut() = None;
    if !rules.has_installed.replace(false) {
        return;
    }
    let installed = rules.installed.take();
    let _ = conn.with_schema_mut(|schema| {
        for table in &installed.tables {
            schema.remove_table(NamespaceId::ROOT, table);
            schema.remove_triggers_for_table(NamespaceId::ROOT, table);
        }
        for view in &installed.stand_ins {
            schema.take_table(NamespaceId::ROOT, view);
        }
        for trigger in schema.triggers_mut(NamespaceId::ROOT) {
            let own = installed.replaced.iter();
            if let Some((_, own)) = own.clone().find(|(ours, _)| Arc::ptr_eq(ours, trigger)) {
                *trigger = Arc::clone(own);
            }
        }
    });
}

/// `text` with the views' names in place of our tables'.
pub(crate) fn given_names(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('\0') {
        out.push_str(before);
        rest = after.split_once('\0').map_or(after, |(_, name)| name);
    }
    out.push_str(rest);
    out
}

/// The same for the rows of an `EXPLAIN`.
pub(crate) fn given_rows(rows: &mut [Vec<tc::Value>]) {
    for value in rows.iter_mut().flatten() {
        if let tc::Value::Text(text) = value {
            let text = text.as_str();
            if text.contains('\0') || text.contains(KEEP) {
                let text = given_names(text).replace(KEEP, "returning");
                *value = tc::Value::build_text(text);
            }
        }
    }
}

/// The kinds of statements on a view, with the triggers an `UPDATE` fires
/// ([`key`]), for they depend on its columns.
#[derive(Clone)]
enum Kind {
    Insert,
    Update(Vec<String>),
    Delete,
}

impl Kind {
    /// Whether statements of the two kinds have one table. There is one copy
    /// of each trigger: the engine wouldn't know that another one is the same,
    /// and would fire it within itself.
    fn shares(&self, other: &Kind) -> bool {
        match (self, other) {
            (Kind::Insert, Kind::Insert) | (Kind::Delete, Kind::Delete) => true,
            (Kind::Update(a), Kind::Update(b)) => a.is_empty() == b.is_empty(),
            _ => false,
        }
    }
}

/// What tells a trigger from the others of a view.
fn key(trigger: &Trigger, temporary: bool) -> String {
    format!("{}{}", if temporary { "temp." } else { "" }, trigger.name)
}

/// A table that is made for statements on a view.
struct Made {
    database: usize,
    view: String,
    kind: Kind,
    name: String,
    /// The definitions of its columns.
    columns: String,
}

/// A view and what its tables here are made of.
struct Target {
    object: Object,
    view: Arc<View>,
    columns: Vec<String>,
}

impl Target {
    fn new(conn: &Arc<tc::Connection>, object: Object) -> Option<Self> {
        let mut view = object.view.clone()?;
        if let Some(now) = columns_now(conn, object.id, &view) {
            Arc::make_mut(&mut view).columns = now;
        }
        let of_view = view.columns.iter();
        let columns = of_view.map(|c| c.name.clone().unwrap_or_default());
        let columns = columns.collect();
        Some(Target {
            object,
            view,
            columns,
        })
    }

    fn position(&self, column: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(column))
    }

    /// The error of `SQLite` for a view no trigger of which fires.
    fn read_only(&self) -> LimboError {
        error(format!(
            "cannot modify {} because it is a view",
            self.object.name
        ))
    }
}

/// The columns of a view. The engine keeps those it had when the schema was
/// read, but an `ALTER TABLE` since then can have changed a `SELECT *`.
fn columns_now(conn: &tc::Connection, id: usize, view: &View) -> Option<Vec<tc::schema::Column>> {
    if id == tc::TEMP_DB_ID {
        return None;
    }
    let read = conn.with_schema(id, |schema| {
        extract_view_columns(NamespaceId::ROOT, &view.select_stmt, schema)
    });
    let mut columns: Vec<_> = read.ok()?.columns.into_iter().map(|c| c.column).collect();
    if view.explicit_columns.is_empty() {
        return Some(columns);
    }
    if view.explicit_columns.len() != columns.len() {
        return None;
    }
    for (c, given) in columns.iter_mut().zip(&view.explicit_columns) {
        c.name = Some(given.clone());
    }
    Some(columns)
}

/// `old.x` and `new.x` with the names our columns have.
struct Rows<'a> {
    target: &'a Target,
    kind: &'a Kind,
    missing: Option<String>,
    /// Whether the rowid of an `INSERT` was among them.
    rowid: bool,
    /// How many of our own names come next: those in what [`real`] gives.
    own: usize,
}

impl Visit for Rows<'_> {
    fn expr(&mut self, e: &mut Expr) {
        let Expr::Qualified(row, x) = e else {
            return;
        };
        if self.own > 0 {
            self.own -= 1;
            return;
        }
        let (row, x) = (row.as_str(), x.as_str());
        let old = row.eq_ignore_ascii_case("old");
        if !old && !row.eq_ignore_ascii_case("new") {
            return;
        }
        let there = match self.kind {
            Kind::Insert => !old,
            Kind::Update(_) => true,
            Kind::Delete => old,
        };
        match self.target.position(x) {
            Some(i) if there => {
                let prefix = if old { 'o' } else { 'n' };
                let value = column("new", format!("{prefix}{i}"));
                *e = if affinity(&self.target.view.columns[i]) == "Real" {
                    self.own = 3;
                    real(value)
                } else {
                    *value
                };
            }
            None if there && is_rowid(x) => {
                self.rowid |= matches!(self.kind, Kind::Insert);
                self.own = usize::from(self.rowid);
                *e = no_rowid(self.kind);
            }
            _ => {
                self.missing.get_or_insert_with(|| format!("{row}.{x}"));
            }
        }
    }
}

/// What triggers read of a view, as the names our columns have.
struct Read<'a> {
    target: &'a Target,
    columns: Vec<String>,
}

impl Visit for Read<'_> {
    fn expr(&mut self, e: &mut Expr) {
        if let Expr::Qualified(row, x) = e {
            if let Some(i) = self.target.position(x.as_str()) {
                let old = row.as_str().eq_ignore_ascii_case("old");
                self.columns
                    .push(format!("{}{i}", if old { 'o' } else { 'n' }));
            }
        }
    }
}

/// The affinity of a column; the engine doesn't let us name its type.
fn affinity(column: &tc::schema::Column) -> String {
    format!("{:?}", column.affinity())
}

/// What a trigger reads of a `REAL` column: integers are reals there.
fn real(value: Box<Expr>) -> Expr {
    let integer = Expr::Literal(Literal::String("'integer'".to_string()));
    let of_type = rewrite::function_call("typeof", vec![value.clone()]);
    let is_integer = Expr::Binary(Box::new(of_type), Operator::Equals, Box::new(integer));
    let cast = Expr::Cast {
        expr: value.clone(),
        type_name: Some(Type {
            name: "REAL".to_string(),
            size: None,
            array_dimensions: 0,
        }),
    };
    Expr::Case {
        base: None,
        when_then_pairs: vec![(Box::new(is_integer), Box::new(cast))],
        else_expr: Some(value),
    }
}

/// What a view has as rowid: for an `INSERT` the one that is given.
fn no_rowid(kind: &Kind) -> Expr {
    match kind {
        Kind::Insert => {
            let given = vec![column("new", "r"), Box::new(literal("-1"))];
            rewrite::function_call("coalesce", given)
        }
        _ => Expr::Literal(Literal::Null),
    }
}

/// The parameters in an expression, each replaced by a column of our table.
struct Parameters<'a>(&'a mut Vec<Expr>);

impl Visit for Parameters<'_> {
    fn expr(&mut self, e: &mut Expr) {
        if matches!(e, Expr::Parameter(_)) {
            let given = std::mem::replace(e, *column("new", format!("p{}", self.0.len())));
            self.0.push(given);
        }
    }
}

/// Whether there is a query in an expression.
struct Queries(bool);

impl Visit for Queries {
    fn query(&mut self, _: &mut Select) {
        self.0 = true;
    }
}

/// What a statement does to a table: the event, and the columns of an `UPDATE`.
type Done = (TriggerEvent, Vec<String>);

fn columns_set(sets: &[Set]) -> Vec<String> {
    let names = sets.iter().flat_map(|s| &s.col_names);
    names.map(|n| n.as_str().to_string()).collect()
}

/// What an `INSERT` does.
fn inserts(replaces: bool, upsert: Option<&Upsert>) -> Vec<Done> {
    let mut all = vec![(TriggerEvent::Insert, Vec::new())];
    if replaces {
        all.push((TriggerEvent::Delete, Vec::new()));
    }
    let mut next = upsert;
    while let Some(upsert) = next {
        if let UpsertDo::Set { sets, .. } = &upsert.do_clause {
            all.push((TriggerEvent::Update, columns_set(sets)));
        }
        next = upsert.next.as_deref();
    }
    all
}

/// Whether a trigger is one for what is done.
fn fires(trigger: &Trigger, (event, set): &Done) -> bool {
    match (&trigger.event, event) {
        (TriggerEvent::UpdateOf(of), TriggerEvent::Update) => of
            .iter()
            .any(|c| set.iter().any(|s| s.eq_ignore_ascii_case(c.as_str()))),
        (a, b) => a == b,
    }
}

/// Whether a statement writes one row at most.
fn one_row(body: &InsertBody) -> bool {
    match body {
        InsertBody::DefaultValues => true,
        InsertBody::Select(query, _) => {
            query.body.compounds.is_empty()
                && matches!(&query.body.select, OneSelect::Values(rows) if rows.len() == 1)
        }
    }
}

/// A statement on a view, as it is prepared.
struct Write {
    table: Name,
    columns: Vec<Name>,
    body: InsertBody,
}

/// What a statement needs in the schema.
struct Builder<'a> {
    conn: &'a Arc<tc::Connection>,
    rules: &'a Rules,
    made: Vec<Made>,
    /// The triggers of our tables: which one it is of those of its table, and
    /// the trigger.
    triggers: Vec<(String, usize, Trigger)>,
    replaced: Vec<(Arc<Trigger>, Arc<Trigger>)>,
    /// The triggers that were looked at: for a view its table here, or the
    /// database of the trigger, and its name.
    seen: Vec<(String, String)>,
    /// The `UPDATE OF` triggers, each with its table: the column `f` with this
    /// number says whether a statement fires it.
    marks: Vec<(String, String)>,
    /// The triggers being copied, and whether each one is a view's.
    open: Vec<(String, bool)>,
    /// The view of a statement with `RETURNING` and what the statement does:
    /// `SQLite` takes it also if the triggers of the view are all for other
    /// events, and statements in triggers that do the same to the view.
    returns: Option<(usize, String, TriggerEvent)>,
}

impl<'a> Builder<'a> {
    fn new(conn: &'a Arc<tc::Connection>, rules: &'a Rules) -> Self {
        Builder {
            conn,
            rules,
            made: Vec::new(),
            triggers: Vec::new(),
            replaced: Vec::new(),
            seen: Vec::new(),
            marks: Vec::new(),
            open: Vec::new(),
            returns: None,
        }
    }

    fn install(mut self) -> tc::Result<()> {
        // The trigger that is added last fires first.
        self.triggers.sort_by_key(|(_, i, _)| std::cmp::Reverse(*i));
        let triggers = self.triggers.into_iter().map(|(t, _, copy)| (t, copy));
        let triggers = triggers.collect();
        let made = self.made.into_iter();
        let tables = made.map(|m| hidden_table(m.name, &m.columns));
        let tables = tables.collect::<tc::Result<_>>()?;
        install(self.conn, self.rules, tables, triggers, self.replaced)
    }
}

/// Prepares what a statement on a view needs, and changes the statement to
/// one on it. Also a statement on a table whose triggers write to views.
pub(crate) fn rewrite(stmt: &mut Stmt, sql: &str, rules: &Rules) -> tc::Result<()> {
    if matches!(stmt, Stmt::Attach { .. }) {
        rules.attaches.set(true);
    }
    let writes = matches!(
        stmt,
        Stmt::Insert { .. } | Stmt::Update(_) | Stmt::Delete { .. } | Stmt::CreateTrigger { .. }
    );
    let alters = match stmt {
        Stmt::AlterTable(alter) => matches!(
            alter.body,
            AlterTableBody::RenameColumn { .. } | AlterTableBody::DropColumn(_)
        ),
        _ => false,
    };
    if !writes && !alters && !rules.has_installed.get() {
        return Ok(());
    }
    // What VACUUM writes is a copy.
    if rules.copying.get() && !matches!(stmt, Stmt::CreateTrigger { .. }) {
        return Ok(());
    }
    let Some(conn) = rules.connection() else {
        return Ok(());
    };
    uninstall(&conn, rules);
    if matches!(stmt, Stmt::CreateTrigger { .. }) {
        return create(&conn, rules, stmt, sql);
    }
    if !(writes || alters) || !any(&conn, rules) {
        return Ok(());
    }
    if let Stmt::AlterTable(alter) = stmt {
        let renames = matches!(alter.body, AlterTableBody::RenameColumn { .. });
        return stand_ins(&conn, rules, &alter.name, renames);
    }
    let mut builder = Builder::new(&conn, rules);
    builder.statement(stmt)?;
    builder.install()
}

/// The `INSTEAD OF` triggers there are, each with its database.
fn all_of(conn: &Arc<tc::Connection>) -> Vec<(usize, Arc<Trigger>)> {
    let mut all = Vec::new();
    for (id, _, _) in conn.list_all_databases() {
        conn.with_schema(id, |schema| {
            let of = schema.triggers(NamespaceId::ROOT);
            let of = of.filter(|t| t.time == TriggerTime::InsteadOf);
            all.extend(of.map(|t| (id, Arc::clone(t))));
        });
    }
    all
}

/// The view of a trigger in the database `id`.
fn view_of(conn: &Arc<tc::Connection>, id: usize, trigger: &Trigger) -> Option<Object> {
    let databases = conn.list_all_databases();
    let of = |id: usize| databases.iter().find(|(i, _, _)| *i == id);
    let database = match trigger.target_database_id {
        Some(id) => Some(of(id)?.1.clone()),
        None if id == tc::TEMP_DB_ID => None,
        None => Some(of(id)?.1.clone()),
    };
    dialect::find(conn, database.as_deref(), &trigger.table_name).filter(|o| o.view.is_some())
}

/// Before the engine renames or drops a column of `altered` it looks for the
/// table of each trigger. Views with triggers have one for this time.
fn stand_ins(
    conn: &Arc<tc::Connection>,
    rules: &Rules,
    altered: &QualifiedName,
    renames: bool,
) -> tc::Result<()> {
    let database = altered.namespace.as_ref().map(Name::as_str);
    let altered = dialect::find(conn, database, altered.name.as_str());
    // What the engine refuses it must not find.
    let Some(altered) = altered.filter(|o| o.view.is_none()) else {
        return Ok(());
    };
    let mut names = Vec::new();
    let mut moved = Vec::new();
    // The engine reads those of the table's database, then those of `temp`.
    let mut all = all_of(conn);
    all.retain(|(id, _)| *id == altered.id || *id == tc::TEMP_DB_ID);
    all.sort_by_key(|(id, _)| *id != altered.id);
    for (id, trigger) in all {
        let Some(target) = view_of(conn, id, &trigger).and_then(|o| Target::new(conn, o)) else {
            continue;
        };
        let columns: Vec<String> = target.columns.iter().map(|c| quoted(c)).collect();
        let mut own = target.view.name.clone();
        // What isn't in `temp` is looked for in `main`.
        if target.object.id != tc::MAIN_DB_ID && target.object.id != tc::TEMP_DB_ID {
            if !renames {
                continue;
            }
            own = format!("\0m{}\0{own}", moved.len());
            moved.push(Moved {
                sql: trigger.sql.clone(),
                table: own.clone(),
                reads: 0,
                names: None,
            });
        }
        let name = own.to_ascii_lowercase();
        let table = hidden_table(own, &columns.join(", "))?;
        conn.with_schema_mut(|schema| {
            if schema.get_table(NamespaceId::ROOT, &name).is_none() {
                let table = Arc::new(Table::BTree(Arc::new(table)));
                schema.insert_table(NamespaceId::ROOT, name.clone(), table);
                names.push(name);
            }
        })?;
    }
    rules.has_installed.set(true);
    let mut installed = rules.installed.borrow_mut();
    installed.stand_ins = names;
    installed.moved = moved;
    Ok(())
}

/// A text the engine reads from the schema: see [`Moved`].
pub(crate) fn read_stored(cmd: Option<&mut Cmd>, sql: &str) {
    let Some(Cmd::Stmt(Stmt::CreateTrigger { tbl_name, .. })) = cmd else {
        return;
    };
    let Some(rules) = dialect::current().filter(|r| r.has_installed.get()) else {
        return;
    };
    let mut installed = rules.installed.borrow_mut();
    let mut moved = installed.moved.iter_mut();
    let Some(moved) = moved.find(|m| m.reads < 2 && m.sql == sql) else {
        return;
    };
    moved.reads += 1;
    if moved.reads == 1 {
        return;
    }
    let ours = QualifiedName::fullname(name("main"), name(moved.table.clone()));
    let own = std::mem::replace(tbl_name, ours);
    let text = |n: &QualifiedName| match &n.namespace {
        Some(database) => format!("{}.{}", database.as_ident(), n.name.as_ident()),
        None => n.name.as_ident(),
    };
    moved.names = Some((text(tbl_name), text(&own)));
}

/// The texts the engine made of such triggers, with the names of the views.
fn moved_back(
    conn: &tc::Connection,
    triggers: &[RewrittenTrigger],
) -> tc::Result<Vec<RewrittenTrigger>> {
    let rules = dialect::current();
    let installed = rules.as_ref().map(|r| r.installed.borrow());
    let moved = installed.iter().flat_map(|i| &i.moved);
    let names: Vec<_> = moved.filter_map(|m| m.names.as_ref()).collect();
    let mut triggers = triggers.to_vec();
    for trigger in &mut triggers {
        if let Some((ours, own)) = names.iter().find(|(n, _)| trigger.sql.contains(n.as_str())) {
            trigger.sql = trigger.sql.replacen(ours.as_str(), own, 1);
        }
        if crate::rtree::any() {
            let of = trigger.namespace;
            let before = conn.with_schema(of.database_id, |schema| {
                let mut all = schema.triggers(of.id);
                all.find(|t| t.name == trigger.name).map(|t| t.sql.clone())
            });
            if let Some(before) = before {
                trigger.sql = rtree_sql::given_back(&trigger.sql, &before);
            }
        }
        // Nothing of ours is written.
        if trigger.sql.contains('\0') || rtree_sql::is_ours(&trigger.sql) {
            return Err(refused("ALTER TABLE"));
        }
    }
    Ok(triggers)
}

/// The triggers that can't run, each with the error.
pub(crate) fn broken(conn: &Arc<tc::Connection>, rules: &Rules) -> Vec<(String, String)> {
    if !any(conn, rules) {
        return Vec::new();
    }
    let _preparing = dialect::preparing(conn);
    let _views = Scope::new(conn, rules);
    let mut all = Vec::new();
    for (id, trigger) in all_of(conn) {
        let done = prepared(conn, rules, id, &trigger);
        uninstall(conn, rules);
        if let Err(e) = done {
            let text = match e {
                LimboError::ParseError(text) => text,
                e => e.to_string(),
            };
            all.push((trigger.name.clone(), given_names(&text)));
        }
    }
    all
}

/// Prepares a statement that fires `trigger` alone.
fn prepared(
    conn: &Arc<tc::Connection>,
    rules: &Rules,
    id: usize,
    trigger: &Trigger,
) -> tc::Result<()> {
    let target = view_of(conn, id, trigger).and_then(|o| Target::new(conn, o));
    let target = target.ok_or_else(|| error(format!("no such table: {}", trigger.table_name)))?;
    let kind = match trigger.event {
        TriggerEvent::Insert => Kind::Insert,
        TriggerEvent::Delete => Kind::Delete,
        _ => Kind::Update(vec![key(trigger, id == tc::TEMP_DB_ID)]),
    };
    let mut builder = Builder::new(conn, rules);
    let table = format!("\0c\0{}", target.object.name);
    builder.made.push(Made {
        database: id,
        // No statement in the trigger is for this one.
        view: String::new(),
        columns: columns_of(&target, &kind),
        kind: kind.clone(),
        name: table.clone(),
    });
    builder.open.push((trigger.name.clone(), true));
    let copy = builder.copy(&target, &kind, trigger, id == tc::TEMP_DB_ID)?;
    builder.triggers.push((table.clone(), 0, copy));
    builder.install()?;
    let write = Write {
        table: name(table),
        columns: Vec::new(),
        body: InsertBody::DefaultValues,
    };
    conn.prepare_ast_stmt(insert(write, None, None, Vec::new()))
        .map(drop)
}

/// Whether a database of the connection has such a trigger.
pub(crate) fn any(conn: &Arc<tc::Connection>, rules: &Rules) -> bool {
    let has = |schema: &Schema| {
        schema
            .triggers(NamespaceId::ROOT)
            .any(|t| t.time == TriggerTime::InsteadOf)
    };
    let attached = || {
        rules.attaches.get()
            && conn
                .list_all_databases()
                .iter()
                .any(|(id, _, _)| *id != tc::MAIN_DB_ID && conn.with_schema(*id, has))
    };
    conn.with_schema(tc::MAIN_DB_ID, has)
        || (conn.has_temp_database() && conn.with_schema(tc::TEMP_DB_ID, has))
        || attached()
}

fn install(
    conn: &Arc<tc::Connection>,
    rules: &Rules,
    tables: Vec<BTreeTable>,
    triggers: Vec<(String, Trigger)>,
    replaced: Vec<(Arc<Trigger>, Arc<Trigger>)>,
) -> tc::Result<()> {
    if tables.is_empty() && replaced.is_empty() {
        return Ok(());
    }
    rules.has_installed.set(true);
    *rules.installed.borrow_mut() = Installed {
        tables: tables.iter().map(|t| t.name.as_str().to_string()).collect(),
        replaced: replaced.clone(),
        stand_ins: Vec::new(),
        moved: Vec::new(),
    };
    conn.with_schema_mut(|schema| {
        for table in tables {
            schema.add_btree_table(NamespaceId::ROOT, Arc::new(table))?;
        }
        for (table, trigger) in triggers {
            schema.add_trigger(NamespaceId::ROOT, trigger, &table)?;
        }
        for trigger in schema.triggers_mut(NamespaceId::ROOT) {
            if let Some((ours, _)) = replaced.iter().find(|(_, own)| Arc::ptr_eq(own, trigger)) {
                *trigger = Arc::clone(ours);
            }
        }
        Ok(())
    })?
}

fn hidden_table(name: String, columns: &str) -> tc::Result<BTreeTable> {
    let sql = format!("CREATE TABLE t({columns})");
    let mut table = BTreeTable::from_stored_sql(&PhpDialect::new(), &sql, NO_PAGE, false)?;
    table.name = Ident::with_rules(name, table.name.rules());
    Ok(table)
}

/// The commands of a trigger of ours.
fn commands(body: &str) -> tc::Result<Vec<TriggerCmd>> {
    let sql = format!("CREATE TRIGGER t BEFORE INSERT ON t BEGIN {body} END");
    match rewrite::parse_stored(&sql)?.0 {
        Some(Cmd::Stmt(Stmt::CreateTrigger { commands, .. })) => Ok(commands),
        _ => Err(error("no trigger")),
    }
}

/// A trigger of ours beside the copies.
fn own_trigger(name: &str, when: Option<Expr>, commands: Vec<TriggerCmd>) -> Trigger {
    Trigger::new(
        format!("\0{name}"),
        String::new(),
        String::new(),
        Some(TriggerTime::Before),
        TriggerEvent::Insert,
        true,
        when,
        commands,
        false,
        None,
    )
}

/// `CREATE TRIGGER ... INSTEAD OF`: made as `BEFORE` trigger of a table that
/// is there now; [`PhpCatalog`] writes the row the statement asks for.
fn create(conn: &Arc<tc::Connection>, rules: &Rules, stmt: &mut Stmt, sql: &str) -> tc::Result<()> {
    *rules.made_trigger.borrow_mut() = None;
    let Stmt::CreateTrigger {
        temporary,
        trigger_name,
        time,
        tbl_name,
        ..
    } = stmt
    else {
        return Ok(());
    };
    if *time != Some(TriggerTime::InsteadOf) {
        return Ok(());
    }
    let named = trigger_name.namespace.as_ref();
    if !*temporary && named.is_some_and(|n| n.as_str().eq_ignore_ascii_case("temp")) {
        *temporary = true;
        trigger_name.namespace = None;
    }
    // Where there is no view, the engine has the right error.
    *time = Some(TriggerTime::Before);
    let of_trigger = trigger_name.namespace.as_ref().filter(|_| !*temporary);
    let database = tbl_name.namespace.as_ref().or(of_trigger);
    let database = database.map(|n| n.as_str().to_string());
    let given = tbl_name.name.as_str().to_string();
    let copied = rules.copying.get().then(|| {
        let attached = rules.copied.borrow().clone();
        attached.unwrap_or_else(|| "main".to_string())
    });
    let found = dialect::find(conn, database.as_deref().or(copied.as_deref()), &given);
    // A trigger is in the database of its view, only one in `temp` may not be.
    let holds = found.as_ref().map(|o| o.database.clone());
    let holds = holds.or_else(|| database.clone());
    if let (Some(own), Some(holds)) = (of_trigger, holds) {
        if !own.as_str().eq_ignore_ascii_case(&holds) {
            return Err(error(format!(
                "trigger {} cannot reference objects in database {holds}",
                trigger_name.name.as_str()
            )));
        }
    }
    let Some(object) = found else {
        // Before the engine sees that there is such a trigger already.
        let main = if *temporary { "" } else { "main." };
        return match database {
            None => Err(error(format!("no such table: {main}{given}"))),
            Some(database) => Err(error(format!("no such table: {database}.{given}"))),
        };
    };
    if object.view.is_none() {
        if given.len() >= 7 && given[..7].eq_ignore_ascii_case("sqlite_") {
            return Ok(());
        }
        return Err(error(format!(
            "cannot create INSTEAD OF trigger on table: {given}"
        )));
    }
    let in_temp = object.id == tc::TEMP_DB_ID;
    let Some(text) = texts::created(crate::ffi::without_explain(sql.as_bytes())) else {
        return Err(refused("this trigger"));
    };
    if in_temp {
        // A trigger of a view in there is in there too.
        *temporary = true;
        trigger_name.namespace = None;
    }
    // Its own database has to have the table, and any will do. The copy that
    // VACUUM makes has them all.
    let any = conn.with_schema(object.id, |schema| {
        let mut all = schema.tables(NamespaceId::ROOT).filter_map(|t| t.btree());
        all.find(|t| !t.name.as_str().to_ascii_lowercase().starts_with("sqlite_"))
            .map(|t| t.name.as_str().to_string())
    });
    let any = any.filter(|_| !*temporary);
    if any.is_none() && !*temporary && (object.id != tc::MAIN_DB_ID || copied.is_some()) {
        return Err(refused("a trigger in a database without a table"));
    }
    *tbl_name = if let Some(any) = any {
        QualifiedName {
            namespace: tbl_name.namespace.take(),
            name: name(any),
            alias: None,
        }
    } else {
        let stand_in = format!("\0{}\0{given}", "new");
        let table = hidden_table(stand_in.clone(), "x")?;
        install(conn, rules, vec![table], Vec::new(), Vec::new())?;
        QualifiedName {
            namespace: temporary.then(|| name("main")),
            name: name(stand_in),
            alias: None,
        }
    };
    *rules.made_trigger.borrow_mut() = Some(Stored {
        view: given,
        sql: text,
    });
    Ok(())
}

impl Builder<'_> {
    /// Changes a statement of the application.
    fn statement(&mut self, stmt: &mut Stmt) -> tc::Result<()> {
        let (target, returning) = match stmt {
            Stmt::Insert {
                tbl_name,
                returning,
                ..
            }
            | Stmt::Delete {
                tbl_name,
                returning,
                ..
            } => (tbl_name, returning),
            Stmt::Update(Update {
                tbl_name,
                returning,
                ..
            }) => (tbl_name, returning),
            _ => return Ok(()),
        };
        let database = target.namespace.as_ref().map(|n| n.as_str().to_string());
        let Some(object) = dialect::find(self.conn, database.as_deref(), target.name.as_str())
        else {
            return Ok(());
        };
        let returning = std::mem::take(returning);
        let Some(target) = Target::new(self.conn, object.clone()) else {
            let done = match stmt {
                Stmt::Insert {
                    or_conflict,
                    body,
                    returning: given,
                    ..
                } => {
                    *given = returning;
                    let upsert = match body {
                        InsertBody::Select(_, upsert) => upsert.as_deref(),
                        InsertBody::DefaultValues => None,
                    };
                    inserts(self.fires_on_replace(*or_conflict), upsert)
                }
                Stmt::Update(update) => {
                    update.returning = returning;
                    let mut done = vec![(TriggerEvent::Update, columns_set(&update.sets))];
                    if self.fires_on_replace(update.or_conflict) {
                        done.push((TriggerEvent::Delete, Vec::new()));
                    }
                    done
                }
                Stmt::Delete {
                    returning: given, ..
                } => {
                    *given = returning;
                    vec![(TriggerEvent::Delete, Vec::new())]
                }
                _ => return Ok(()),
            };
            return self.table(&object, &done);
        };
        if !returning.is_empty() && !self.triggers_of(&target, None).is_empty() {
            let event = match stmt {
                Stmt::Insert { .. } => TriggerEvent::Insert,
                Stmt::Update(_) => TriggerEvent::Update,
                _ => TriggerEvent::Delete,
            };
            self.returns = Some((target.object.id, target.view.name.clone(), event));
        }
        let empty = || InsertBody::DefaultValues;
        let (mut write, kind, with, or_conflict) = match stmt {
            Stmt::Insert {
                with,
                or_conflict,
                columns,
                body,
                ..
            } => {
                let body = std::mem::replace(body, empty());
                let write = self.insert(&target, columns, body)?;
                (write, Kind::Insert, with.take(), *or_conflict)
            }
            Stmt::Update(update) => {
                if let Some(tc::ast::Indexed::IndexedBy(index)) = &update.indexed {
                    return Err(error(format!("no such index: {}", index.as_str())));
                }
                let from = update.from.take();
                let source = update.tbl_name.clone();
                let condition = update.where_clause.take();
                let (write, kind) =
                    self.update(&target, &source, &mut update.sets, from, condition)?;
                (write, kind, update.with.take(), update.or_conflict)
            }
            Stmt::Delete {
                with,
                tbl_name,
                indexed,
                where_clause,
                ..
            } => {
                if let Some(tc::ast::Indexed::IndexedBy(index)) = indexed {
                    return Err(error(format!("no such index: {}", index.as_str())));
                }
                let write = self.delete(&target, tbl_name, where_clause.take())?;
                (write, Kind::Delete, with.take(), None)
            }
            _ => return Ok(()),
        };
        let returning = if returning.is_empty() {
            Vec::new()
        } else {
            self.returning(&target, &kind, returning, &mut write)?
        };
        self.name_columns(&target, &mut write)?;
        *stmt = insert(write, with, or_conflict, returning);
        Ok(())
    }

    /// Changes a command of a trigger. Names in it are looked for in the
    /// database `within`, or in all of them.
    fn command(&mut self, command: &mut TriggerCmd, within: Option<&str>) -> tc::Result<bool> {
        let named = match command {
            TriggerCmd::Insert { tbl_name, .. }
            | TriggerCmd::Update { tbl_name, .. }
            | TriggerCmd::Delete { tbl_name, .. } => tbl_name.clone(),
            TriggerCmd::Select(_) => return Ok(false),
        };
        let Some(object) = dialect::find(self.conn, within, named.as_str()) else {
            let database = within.map_or(String::new(), |d| format!("{d}."));
            return Err(error(format!(
                "no such table: {database}{}",
                named.as_str()
            )));
        };
        let Some(target) = Target::new(self.conn, object.clone()) else {
            let done = match command {
                TriggerCmd::Insert {
                    or_conflict,
                    upsert,
                    ..
                } => inserts(self.fires_on_replace(*or_conflict), upsert.as_deref()),
                TriggerCmd::Update {
                    or_conflict, sets, ..
                } => {
                    let mut done = vec![(TriggerEvent::Update, columns_set(sets))];
                    if self.fires_on_replace(*or_conflict) {
                        done.push((TriggerEvent::Delete, Vec::new()));
                    }
                    done
                }
                _ => vec![(TriggerEvent::Delete, Vec::new())],
            };
            self.table(&object, &done)?;
            return Ok(false);
        };
        let source = QualifiedName {
            namespace: within.map(name),
            name: named,
            alias: None,
        };
        let (write, or_conflict) = match command {
            TriggerCmd::Insert {
                or_conflict,
                col_names,
                select,
                upsert,
                returning,
                ..
            } => {
                if !returning.is_empty() {
                    return Err(error("cannot use RETURNING in a trigger"));
                }
                let body = InsertBody::Select(select.clone(), upsert.take());
                (self.insert(&target, col_names, body)?, *or_conflict)
            }
            TriggerCmd::Update {
                or_conflict,
                sets,
                from,
                where_clause,
                ..
            } => {
                let (from, condition) = (from.take(), where_clause.take());
                let (write, _) = self.update(&target, &source, sets, from, condition)?;
                (write, *or_conflict)
            }
            TriggerCmd::Delete { where_clause, .. } => {
                (self.delete(&target, &source, where_clause.take())?, None)
            }
            TriggerCmd::Select(_) => return Ok(false),
        };
        let InsertBody::Select(select, _) = write.body else {
            return Err(refused("DEFAULT VALUES in a trigger"));
        };
        *command = TriggerCmd::Insert {
            or_conflict,
            tbl_name: write.table,
            col_names: write.columns,
            select,
            upsert: None,
            returning: Vec::new(),
        };
        Ok(true)
    }

    /// Gives the table for `INSERT`s into a view a column for the rowid.
    fn with_rowid(&mut self, target: &Target) {
        const ROWID: &str = ", r INTEGER";
        let id = target.object.id;
        for m in &mut self.made {
            // The one of `prepared` has no view.
            let same = m.view == target.view.name || m.view.is_empty();
            if m.database == id
                && same
                && matches!(m.kind, Kind::Insert)
                && !m.columns.contains(ROWID)
            {
                m.columns.push_str(ROWID);
            }
        }
    }

    /// Names the columns of a statement if its table has more than the view.
    fn name_columns(&self, target: &Target, write: &mut Write) -> tc::Result<()> {
        let table = write.table.as_str();
        let made = self.made.iter().find(|m| m.name == table);
        let more = made.is_some_and(|m| m.columns != columns_of(target, &m.kind));
        let InsertBody::Select(query, _) = &write.body else {
            return Ok(());
        };
        if !more || !write.columns.is_empty() {
            return Ok(());
        }
        let count = target.columns.len();
        if let Some(values) = supplied(query).find(|values| *values != count) {
            return Err(error(format!(
                "table {} has {count} columns but {values} values were supplied",
                target.object.name
            )));
        }
        write.columns = names_of('n', target);
        Ok(())
    }

    /// Whether rows that are replaced fire `DELETE` triggers.
    fn fires_on_replace(&self, or_conflict: Option<ResolveType>) -> bool {
        or_conflict == Some(ResolveType::Replace) && self.rules.recursive_triggers.get()
    }

    fn insert(&mut self, target: &Target, columns: &[Name], body: InsertBody) -> tc::Result<Write> {
        let table = self.view(target, &Kind::Insert)?;
        if matches!(body, InsertBody::Select(_, Some(_))) {
            return Err(error("cannot UPSERT a view"));
        }
        let mut into = Vec::with_capacity(columns.len());
        for c in columns {
            match target.position(c.as_str()) {
                Some(i) => into.push(name(format!("n{i}"))),
                None if is_rowid(c.as_str()) => {
                    self.with_rowid(target);
                    into.push(name("r"));
                }
                None => {
                    return Err(error(format!(
                        "table {} has no column named {}",
                        target.object.name,
                        c.as_str()
                    )));
                }
            }
        }
        if into.is_empty() && !self.open.is_empty() {
            // The table may get columns for the parameters of the statement.
            into = names_of('n', target);
        }
        Ok(Write {
            table,
            columns: into,
            body,
        })
    }

    fn update(
        &mut self,
        target: &Target,
        source: &QualifiedName,
        sets: &mut Vec<Set>,
        from: Option<FromClause>,
        condition: Option<Box<Expr>>,
    ) -> tc::Result<(Write, Kind)> {
        let set = columns_set(sets);
        let done = (TriggerEvent::Update, set);
        let fired = self.triggers_of(target, Some(&done));
        if fired.is_empty() && !self.returns(target, &done.0) {
            return Err(target.read_only());
        }
        let (_, set) = &done;
        let unknown = set
            .iter()
            .find(|c| target.position(c).is_none() && !is_rowid(c));
        if let Some(unknown) = unknown {
            return Err(error(format!("no such column: {unknown}")));
        }
        let fired: Vec<_> = fired.iter().map(|(t, temp)| key(t, *temp)).collect();
        let kind = Kind::Update(fired);
        let table = self.view(target, &kind)?;
        let own = source.alias.as_ref().unwrap_or(&source.name).as_str();
        let mut now: Vec<Box<Expr>> = target.columns.iter().map(|c| column(own, c)).collect();
        let before = now.clone();
        for s in sets.drain(..) {
            for (c, value) in one_by_one(s)? {
                if let Some(i) = target.position(c.as_str()) {
                    now[i] = value;
                }
            }
        }
        let mut values: Vec<_> = before.into_iter().chain(now).collect();
        let mut columns = [names_of('o', target), names_of('n', target)].concat();
        if let Kind::Update(fired) = &kind {
            for (i, (of, trigger)) in self.marks.iter().enumerate() {
                if of == table.as_str() && fired.contains(trigger) {
                    columns.push(name(format!("f{i}")));
                    values.push(Box::new(literal("1")));
                }
            }
        }
        if columns.len() > MOST_VALUES && self.returns.is_none() {
            let read = self.read(target);
            let all = columns.into_iter().zip(values);
            (columns, values) = all
                .filter(|(c, _)| c.as_str().starts_with('f') || read.contains(c.as_str()))
                .unzip();
        }
        let write = Write {
            table,
            columns,
            body: InsertBody::Select(select(plain(values), source, from, condition), None),
        };
        Ok((write, kind))
    }

    /// What all triggers of a view read of its rows.
    fn read(&self, target: &Target) -> HashSet<String> {
        let mut read = Read {
            target,
            columns: Vec::new(),
        };
        for (trigger, _) in self.triggers_of(target, None) {
            let mut trigger = Trigger::clone(&trigger);
            if let Some(when) = &mut trigger.when_clause {
                rewrite::visit_expr(when, &mut read);
            }
            for command in &mut trigger.commands {
                rewrite::visit_command(command, &mut read);
            }
        }
        read.columns.into_iter().collect()
    }

    fn delete(
        &mut self,
        target: &Target,
        source: &QualifiedName,
        condition: Option<Box<Expr>>,
    ) -> tc::Result<Write> {
        let table = self.view(target, &Kind::Delete)?;
        let own = source.alias.as_ref().unwrap_or(&source.name).as_str();
        let values = plain(target.columns.iter().map(|c| column(own, c)).collect());
        Ok(Write {
            table,
            columns: names_of('o', target),
            body: InsertBody::Select(select(values, source, None, condition), None),
        })
    }

    /// The triggers a statement on a view fires, or all of the view, the one
    /// that fires last first; and whether each one is a `TEMP` trigger.
    fn triggers_of(&self, target: &Target, done: Option<&Done>) -> Vec<(Arc<Trigger>, bool)> {
        let view = &target.view.name;
        let id = target.object.id;
        let of = |database: usize| -> Vec<Arc<Trigger>> {
            self.conn.with_schema(database, |schema| {
                schema
                    .get_triggers_for_table(NamespaceId::ROOT, view)
                    .filter(|t| {
                        t.time == TriggerTime::InsteadOf && done.is_none_or(|d| fires(t, d))
                    })
                    .cloned()
                    .collect()
            })
        };
        // The engine has the last one first.
        let mut all: Vec<_> = of(id).into_iter().rev().map(|t| (t, false)).collect();
        if id == tc::TEMP_DB_ID {
            all.iter_mut().for_each(|(_, temporary)| *temporary = true);
        } else if self.has_temp() {
            let meant = |t: &Arc<Trigger>| match t.target_database_id {
                Some(database) => database == id,
                None => dialect::find(self.conn, None, view).is_some_and(|o| o.id == id),
            };
            // They fire before the others, the first one made first.
            let of_temp = of(tc::TEMP_DB_ID).into_iter().filter(meant);
            all.extend(of_temp.map(|t| (t, true)));
        }
        all
    }

    /// Whether a statement on a view needs no trigger that fires.
    fn returns(&self, target: &Target, event: &TriggerEvent) -> bool {
        self.returns.as_ref().is_some_and(|(id, view, of)| {
            *id == target.object.id && *view == target.view.name && of == event
        })
    }

    fn has_temp(&self) -> bool {
        self.conn.has_temp_database()
    }

    /// The table that stands for a view in a statement of this kind.
    fn view(&mut self, target: &Target, kind: &Kind) -> tc::Result<Name> {
        let id = target.object.id;
        let every = target.columns.iter().cloned();
        let every = every.chain(ROWID.iter().map(ToString::to_string));
        let done = match kind {
            Kind::Insert => (TriggerEvent::Insert, Vec::new()),
            Kind::Update(_) => (TriggerEvent::Update, every.collect()),
            Kind::Delete => (TriggerEvent::Delete, Vec::new()),
        };
        // In the order in which they fire, for the first error is the one given.
        let all = self.triggers_of(target, Some(&done)).into_iter().rev();
        let mut fired: Vec<_> = all.enumerate().collect();
        if let Kind::Update(names) = kind {
            fired.retain(|(_, (t, temporary))| names.contains(&key(t, *temporary)));
        }
        if fired.is_empty() && !self.returns(target, &done.0) {
            return Err(target.read_only());
        }
        for (_, (trigger, _)) in &fired {
            self.recurses(&trigger.name, true)?;
        }
        let known =
            |m: &Made| m.database == id && m.view == target.view.name && m.kind.shares(kind);
        let at = match self.made.iter().position(known) {
            Some(at) => at,
            None => {
                let table = format!("\0{}\0{}", self.made.len(), target.object.name);
                let guard = own_trigger("last", None, commands("SELECT raise(IGNORE);")?);
                self.triggers.push((table.clone(), usize::MAX, guard));
                self.made.push(Made {
                    database: id,
                    view: target.view.name.clone(),
                    kind: kind.clone(),
                    name: table,
                    columns: columns_of(target, kind),
                });
                self.made.len() - 1
            }
        };
        let table = self.made[at].name.clone();
        for (i, (trigger, temporary)) in fired {
            let own = (table.clone(), key(&trigger, temporary));
            if self.seen.contains(&own) {
                continue;
            }
            self.seen.push(own.clone());
            let mut mark = None;
            if matches!(trigger.event, TriggerEvent::UpdateOf(_)) {
                let column = format!("f{}", self.marks.len());
                let _ = write!(self.made[at].columns, ", {column}");
                mark = Some(column);
                self.marks.push(own);
            }
            self.open.push((trigger.name.clone(), true));
            let mut copy = self.copy(target, kind, &trigger, temporary)?;
            self.open.pop();
            if let Some(mark) = mark {
                let fires = column("new", mark);
                copy.when_clause = Some(match copy.when_clause.take() {
                    Some(when) => Expr::Binary(fires, Operator::And, Box::new(when)),
                    None => *fires,
                });
            }
            self.triggers.push((table.clone(), i, copy));
        }
        Ok(name(table))
    }

    /// Refuses a trigger of a view that fires itself where `SQLite` would run
    /// it again. By default neither does.
    fn recurses(&self, trigger: &str, of_view: bool) -> tc::Result<()> {
        let from = self.open.iter().position(|(t, _)| t == trigger);
        let through_view = |from: usize| of_view || self.open[from..].iter().any(|(_, v)| *v);
        if from.is_some_and(through_view) && self.rules.recursive_triggers.get() {
            return Err(refused(
                "PRAGMA recursive_triggers with a recursive trigger",
            ));
        }
        Ok(())
    }

    /// A trigger of a view as trigger of our table.
    fn copy(
        &mut self,
        target: &Target,
        kind: &Kind,
        trigger: &Trigger,
        temporary: bool,
    ) -> tc::Result<Trigger> {
        let mut copy = trigger.clone();
        copy.time = TriggerTime::Before;
        copy.event = TriggerEvent::Insert;
        copy.target_database_id = None;
        // Its names are those of its own database, or of any for a TEMP one.
        let database = target.object.database.clone();
        let within = (!temporary).then_some(database.as_str());
        let attached = !temporary && target.object.id != tc::MAIN_DB_ID;
        // A copy in `main` that finds what an attached database has.
        copy.temporary = temporary || attached;
        let mut rows = Rows {
            target,
            kind,
            missing: None,
            rowid: false,
            own: 0,
        };
        if let Some(when) = &mut copy.when_clause {
            rewrite::visit_expr(when, &mut rows);
        }
        for command in &mut copy.commands {
            rewrite::visit_command(command, &mut rows);
        }
        let Rows { missing, rowid, .. } = rows;
        if let Some(missing) = missing {
            return Err(error(format!("no such column: {missing}")));
        }
        if rowid {
            self.with_rowid(target);
        }
        for command in &mut copy.commands {
            let own = self.command(command, within)?;
            if attached {
                self.found_first(command, &database, own)?;
            }
        }
        if attached {
            let mut names = Qualify {
                conn: self.conn,
                database: &database,
            };
            if let Some(when) = &mut copy.when_clause {
                rewrite::visit_expr(when, &mut names);
            }
            for command in &mut copy.commands {
                rewrite::visit_command(command, &mut names);
            }
        }
        Ok(copy)
    }

    /// Refuses a command of an attached database's trigger whose table the
    /// engine would take from another database.
    fn found_first(&self, command: &TriggerCmd, database: &str, own: bool) -> tc::Result<()> {
        let (TriggerCmd::Insert { tbl_name, .. }
        | TriggerCmd::Update { tbl_name, .. }
        | TriggerCmd::Delete { tbl_name, .. }) = command
        else {
            return Ok(());
        };
        if own {
            return Ok(());
        }
        let first = dialect::find(self.conn, None, tbl_name.as_str());
        match first {
            Some(o) if !o.database.eq_ignore_ascii_case(database) => Err(refused(&format!(
                "a trigger of {database} with the table {}, which {} has too,",
                tbl_name.as_str(),
                o.database
            ))),
            _ => Ok(()),
        }
    }

    /// Looks for triggers of a table, and of those they write to, that write
    /// to views. Only those of `main` can be changed; for the others the
    /// engine says that a view can't be modified.
    fn table(&mut self, object: &Object, done: &[Done]) -> tc::Result<()> {
        let table = object.name.to_ascii_lowercase();
        let of = |database: usize| -> Vec<Arc<Trigger>> {
            self.conn.with_schema(database, |schema| {
                schema
                    .get_triggers_for_table(NamespaceId::ROOT, &table)
                    .filter(|t| t.time != TriggerTime::InsteadOf)
                    .filter(|t| done.iter().any(|d| fires(t, d)))
                    .cloned()
                    .collect()
            })
        };
        let mut all = Vec::new();
        if object.id != tc::TEMP_DB_ID && self.has_temp() {
            all.extend(of(tc::TEMP_DB_ID).into_iter().map(|t| (t, tc::TEMP_DB_ID)));
        }
        all.extend(of(object.id).into_iter().map(|t| (t, object.id)));
        for (trigger, id) in all {
            self.recurses(&trigger.name, false)?;
            let key = (id.to_string(), trigger.name.clone());
            if self.seen.contains(&key) {
                continue;
            }
            self.seen.push(key);
            let temporary = id == tc::TEMP_DB_ID;
            let mut copy = Trigger::clone(&trigger);
            let mut changed = false;
            self.open.push((trigger.name.clone(), false));
            for command in &mut copy.commands {
                let within = (!temporary).then_some(object.database.as_str());
                changed |= self.command(command, within)?;
            }
            self.open.pop();
            if changed && id == tc::MAIN_DB_ID {
                self.replaced.push((Arc::new(copy), trigger));
            }
        }
        Ok(())
    }

    /// Makes the last trigger but one keep the rows of `RETURNING`. The
    /// engine has only the names of the columns; it gives no row.
    fn returning(
        &mut self,
        target: &Target,
        kind: &Kind,
        returning: Vec<ResultColumn>,
        write: &mut Write,
    ) -> tc::Result<Vec<ResultColumn>> {
        let view = target.object.name.as_str();
        let (mut names, mut values) = (Vec::new(), Vec::new());
        // The first one tells this statement from those in triggers that write
        // to the view again.
        let mut given = vec![literal("1")];
        for c in returning {
            match c {
                ResultColumn::Star => {
                    for c in &target.columns {
                        names.push(name(c));
                        values.push(column(view, c));
                    }
                }
                ResultColumn::TableStar(_) => {
                    return Err(error(
                        "RETURNING may not use \"TABLE.*\" wildcards".to_string(),
                    ));
                }
                ResultColumn::Expr(e, shown) => {
                    let plain = match &*e {
                        Expr::Id(n) | Expr::Name(n) | Expr::Qualified(_, n) => {
                            let of_view = target.position(n.as_str());
                            Some(of_view.map_or(n.clone(), |i| name(&target.columns[i])))
                        }
                        _ => None,
                    };
                    names.push(match shown {
                        Some(As::As(n) | As::Elided(n)) => n,
                        Some(As::ImplicitColumnName(n) | As::ReplacedColumnName(n)) => {
                            plain.unwrap_or(n)
                        }
                        None => plain.unwrap_or_else(|| name(e.to_string())),
                    });
                    values.push(e);
                }
            }
        }
        let mut queries = Queries(false);
        for value in &mut values {
            rewrite::visit_expr(value, &mut queries);
            rewrite::visit_expr(value, &mut Parameters(&mut given));
        }
        if queries.0 && !(matches!(kind, Kind::Insert) && one_row(&write.body)) {
            // SQLite runs it once if it is the same for all rows.
            return Err(refused("a query in RETURNING of several rows"));
        }
        let mut row = String::new();
        let prefix = if matches!(kind, Kind::Delete) {
            'o'
        } else {
            'n'
        };
        for (i, c) in target.columns.iter().enumerate() {
            let _ = write!(row, "new.{prefix}{i} AS {}, ", quoted(c));
        }
        let rowid = if matches!(kind, Kind::Insert) {
            "-1"
        } else {
            "NULL"
        };
        let rowids = ROWID.iter().filter(|n| target.position(n).is_none());
        let rowids: Vec<String> = rowids.map(|n| format!("{rowid} AS {n}")).collect();
        row.push_str(&rowids.join(", "));
        let row = row.trim_end_matches(", ");
        let view = quoted(view);
        let mut keep = commands(&format!("SELECT {KEEP}(0) FROM (SELECT {row}) AS {view};"))?;
        if let Some(TriggerCmd::Select(Select { body, .. })) = keep.first_mut() {
            if let OneSelect::Select { columns, .. } = &mut body.select {
                if let Some(ResultColumn::Expr(e, _)) = columns.first_mut() {
                    if let Expr::FunctionCall { args, .. } = &mut **e {
                        *args = values;
                    }
                }
            }
        }
        let table = write.table.as_str().to_string();
        let own = own_trigger("returning", Some(*column("new", "p0")), keep);
        self.triggers.push((table.clone(), usize::MAX - 1, own));
        self.parameters(&table, given, target, write)?;
        let null = || Box::new(Expr::Literal(Literal::Null));
        let named = |n| ResultColumn::Expr(null(), Some(As::As(n)));
        Ok(names.into_iter().map(named).collect())
    }

    /// Gives our table the values of the parameters in `RETURNING`.
    fn parameters(
        &mut self,
        table: &str,
        given: Vec<Expr>,
        target: &Target,
        write: &mut Write,
    ) -> tc::Result<()> {
        if let Some(made) = self.made.iter_mut().find(|m| m.name == table) {
            for i in 0..given.len() {
                let _ = write!(made.columns, ", p{i}");
            }
        }
        self.name_columns(target, write)?;
        if write.columns.is_empty() {
            write.columns = names_of('n', target);
        }
        let count = write.columns.len();
        if let InsertBody::Select(query, _) = &write.body {
            if let Some(values) = supplied(query).find(|values| *values != count) {
                return Err(error(format!("{values} values for {count} columns")));
            }
        }
        write
            .columns
            .extend((0..given.len()).map(|i| name(format!("p{i}"))));
        let body = std::mem::replace(&mut write.body, InsertBody::DefaultValues);
        let InsertBody::Select(source, _) = body else {
            let nulls = (0..count).map(|_| Expr::Literal(Literal::Null));
            let row = nulls.chain(given).map(Box::new).collect();
            write.body = InsertBody::Select(values(vec![row]), None);
            return Ok(());
        };
        let mut source = source;
        let simple = source.body.compounds.is_empty();
        match &mut source.body.select {
            OneSelect::Values(rows) if simple => {
                for row in rows {
                    row.extend(given.iter().cloned().map(Box::new));
                }
                write.body = InsertBody::Select(source, None);
                return Ok(());
            }
            OneSelect::Select {
                distinctness: None,
                columns,
                ..
            } if simple => {
                let given = given.into_iter().map(Box::new);
                columns.extend(given.map(|e| ResultColumn::Expr(e, None)));
                write.body = InsertBody::Select(source, None);
                return Ok(());
            }
            _ => {}
        }
        let extra = given
            .into_iter()
            .map(|e| ResultColumn::Expr(Box::new(e), None));
        let columns = std::iter::once(ResultColumn::Star).chain(extra).collect();
        let from = FromClause {
            select: Box::new(SelectTable::Select {
                select: source,
                alias: None,
                lateral: false,
            }),
            joins: Vec::new(),
        };
        write.body = InsertBody::Select(plain_select(columns, Some(from), None), None);
        Ok(())
    }
}

/// How many values the rows of a query have, as far as that is plain.
fn supplied(query: &Select) -> impl Iterator<Item = usize> {
    let mut all = Vec::new();
    match &query.body.select {
        OneSelect::Values(rows) => all.extend(rows.iter().map(Vec::len)),
        OneSelect::Select { columns, .. } => {
            if columns.iter().all(|c| matches!(c, ResultColumn::Expr(..))) {
                all.push(columns.len());
            }
        }
    }
    all.into_iter()
}

/// The columns of our table with the old or the new values.
fn names_of(prefix: char, target: &Target) -> Vec<Name> {
    let all = 0..target.columns.len();
    all.map(|i| name(format!("{prefix}{i}"))).collect()
}

/// The definitions of the columns of our table.
fn columns_of(target: &Target, kind: &Kind) -> String {
    let mut out = String::new();
    let mut add = |prefix: char, converts: bool| {
        for (i, c) in target.view.columns.iter().enumerate() {
            let sep = if out.is_empty() { "" } else { ", " };
            let of_type = match affinity(c).as_str() {
                "Text" if converts => " TEXT",
                "Numeric" if converts => " NUMERIC",
                "Integer" if converts => " INT",
                "Real" if converts => " REAL",
                _ => "",
            };
            let _ = write!(out, "{sep}{prefix}{i}{of_type}");
            let collation = c.collation().name();
            if !collation.eq_ignore_ascii_case("binary") {
                let _ = write!(out, " COLLATE {}", quoted(&collation));
            }
        }
    };
    // Only UPDATE converts values to the types of a view.
    match kind {
        Kind::Insert => add('n', false),
        Kind::Update(fired) => {
            add('o', false);
            // As long as a trigger fires.
            add('n', !fired.is_empty());
        }
        Kind::Delete => add('o', false),
    }
    out
}

/// The columns and values of a part of `SET`.
fn one_by_one(set: Set) -> tc::Result<Vec<(Name, Box<Expr>)>> {
    let Set { col_names, expr } = set;
    if col_names.len() == 1 {
        return Ok(col_names.into_iter().map(|n| (n, expr.clone())).collect());
    }
    let wrong = |values: usize| {
        error(format!(
            "{} columns assigned {values} values",
            col_names.len()
        ))
    };
    match *expr {
        Expr::Parenthesized(all) if all.len() == col_names.len() => {
            Ok(col_names.into_iter().zip(all).collect())
        }
        Expr::Parenthesized(all) => Err(wrong(all.len())),
        Expr::Subquery(query) => {
            // One query for each column.
            let numbered = query
                .order_by
                .iter()
                .any(|o| matches!(*o.expr, Expr::Literal(Literal::Numeric(_))));
            let single = query.body.compounds.is_empty() && !numbered;
            let OneSelect::Select {
                distinctness: None,
                columns,
                ..
            } = &query.body.select
            else {
                return Err(refused("SET of several columns from such a query"));
            };
            let plain = |c: &ResultColumn| matches!(c, ResultColumn::Expr(..));
            if !single || !columns.iter().all(plain) {
                return Err(refused("SET of several columns from such a query"));
            }
            if columns.len() != col_names.len() {
                return Err(wrong(columns.len()));
            }
            let part = |i: usize| {
                let mut query = query.clone();
                if let OneSelect::Select { columns, .. } = &mut query.body.select {
                    let one = columns.swap_remove(i);
                    *columns = vec![one];
                }
                Box::new(Expr::Subquery(query))
            };
            Ok(col_names
                .into_iter()
                .enumerate()
                .map(|(i, n)| (n, part(i)))
                .collect())
        }
        _ => Err(wrong(1)),
    }
}

fn plain(values: Vec<Box<Expr>>) -> Vec<ResultColumn> {
    let columns = values.into_iter().map(|e| ResultColumn::Expr(e, None));
    columns.collect()
}

fn plain_select(
    columns: Vec<ResultColumn>,
    from: Option<FromClause>,
    condition: Option<Box<Expr>>,
) -> Select {
    Select {
        with: None,
        body: SelectBody {
            select: OneSelect::Select {
                distinctness: None,
                columns,
                from,
                where_clause: condition,
                group_by: None,
                window_clause: Vec::new(),
            },
            compounds: Vec::new(),
        },
        order_by: Vec::new(),
        limit: None,
    }
}

fn values(rows: Vec<Vec<Box<Expr>>>) -> Select {
    Select {
        with: None,
        body: SelectBody {
            select: OneSelect::Values(rows),
            compounds: Vec::new(),
        },
        order_by: Vec::new(),
        limit: None,
    }
}

/// `SELECT columns FROM view, from WHERE condition`.
pub(crate) fn select(
    columns: Vec<ResultColumn>,
    view: &QualifiedName,
    from: Option<FromClause>,
    condition: Option<Box<Expr>>,
) -> Select {
    let mut joins = Vec::new();
    if let Some(from) = from {
        joins.push(JoinedSelectTable {
            operator: JoinOperator::Comma,
            table: from.select,
            constraint: None,
        });
        joins.extend(from.joins);
    }
    let alias = view.alias.clone().map(As::As);
    let own = QualifiedName {
        alias: None,
        ..view.clone()
    };
    let from = FromClause {
        select: Box::new(SelectTable::Table(own, alias, None)),
        joins,
    };
    plain_select(columns, Some(from), condition)
}

fn insert(
    write: Write,
    with: Option<With>,
    or_conflict: Option<ResolveType>,
    returning: Vec<ResultColumn>,
) -> Stmt {
    Stmt::Insert {
        with,
        or_conflict,
        tbl_name: QualifiedName {
            // The tables of an attached database can have such names too.
            namespace: Some(name("main")),
            name: write.table,
            alias: None,
        },
        columns: write.columns,
        body: write.body,
        returning,
        overriding_system_value: false,
    }
}

/// Names the database of each table a query reads.
struct Qualify<'a> {
    conn: &'a Arc<tc::Connection>,
    database: &'a str,
}

impl Visit for Qualify<'_> {
    fn table(&mut self, t: &mut SelectTable) {
        if let SelectTable::Table(table, ..) = t {
            let there = dialect::find(self.conn, Some(self.database), table.name.as_str());
            if table.namespace.is_none() && there.is_some() {
                table.namespace = Some(name(self.database));
            }
        }
    }
}

/// The engine's catalog, with the rows of `INSTEAD OF` triggers, and virtual
/// tables with the text they were given. The engine has a form of its own, that
/// it can't read after IF NOT EXISTS, and `VACUUM` gives it to every table, as it
/// makes them again.
#[derive(Debug)]
pub(crate) struct PhpCatalog;

impl Catalog for PhpCatalog {
    fn emit(
        &self,
        program: &mut ProgramBuilder,
        ctx: &CmdContext<'_>,
        cmd: &CatalogCmd<'_>,
    ) -> tc::Result<()> {
        match cmd {
            CatalogCmd::CreateView(view) if view.name == rtree_sql::REFRESH => {
                rtree_sql::refreshed(program, ctx, view.select);
                Ok(())
            }
            CatalogCmd::RenameTable(rename) => {
                if rename
                    .temp_triggers
                    .iter()
                    .any(|t| rtree_sql::is_ours(&t.sql))
                {
                    return Err(refused("ALTER TABLE"));
                }
                // It makes the texts while it runs.
                rtree_sql::reads_triggers(program, None);
                SqliteCatalog.emit(program, ctx, cmd)
            }
            CatalogCmd::CreateTrigger(trigger) => {
                rtree_sql::reads_triggers(program, Some(ctx.database_id));
                let rules = dialect::current();
                let made = rules.and_then(|r| r.made_trigger.borrow_mut().take());
                let Some(Stored { view, sql }) = made else {
                    return SqliteCatalog.emit(program, ctx, cmd);
                };
                let own = CreateTrigger {
                    table: &view,
                    sql: &sql,
                    ..*trigger
                };
                SqliteCatalog.emit(program, ctx, &CatalogCmd::CreateTrigger(own))
            }
            CatalogCmd::DropView(view) => {
                SqliteCatalog.emit(program, ctx, cmd)?;
                let db = ctx.database_id;
                let names: Vec<String> = ctx.connection.with_schema(db, |schema| {
                    schema
                        .get_triggers_for_table(view.namespace, view.name)
                        .filter(|t| t.time == TriggerTime::InsteadOf)
                        // In `temp` some are of views of other databases.
                        .filter(|t| t.target_database_id.is_none_or(|of| of == db))
                        .map(|t| t.name.clone())
                        .collect()
                });
                for name in names {
                    let trigger = DropTrigger {
                        namespace: view.namespace,
                        name: &name,
                    };
                    SqliteCatalog.emit(program, ctx, &CatalogCmd::DropTrigger(trigger))?;
                    program.emit_insn(Insn::DropTrigger {
                        db,
                        namespace: view.namespace,
                        trigger_name: name,
                    });
                }
                Ok(())
            }
            CatalogCmd::RenameColumn(rename) => {
                let own = RenameColumn {
                    triggers: &moved_back(ctx.connection, rename.triggers)?,
                    ..*rename
                };
                // It has the texts already, and reads them to run them.
                rtree_sql::reads_triggers(program, Some(ctx.database_id));
                SqliteCatalog.emit(program, ctx, &CatalogCmd::RenameColumn(own))
            }
            CatalogCmd::CreateVirtualTable(CreateVirtualTable { name, sql }) => {
                let given = texts::virtual_table(name);
                let sql = given.as_deref().unwrap_or(sql);
                let own = CreateVirtualTable { name, sql };
                SqliteCatalog.emit(program, ctx, &CatalogCmd::CreateVirtualTable(own))
            }
            _ => SqliteCatalog.emit(program, ctx, cmd),
        }
    }

    fn load_steps(&self) -> Vec<Box<dyn LoadStep>> {
        let mut steps = SqliteCatalog.load_steps();
        steps.push(Box::new(crate::rtree::Triggers));
        steps
    }
}

/// The `TEMP` triggers whose view is gone, by a `DROP VIEW` in another
/// database.
pub(crate) fn orphans(conn: &Arc<tc::Connection>) -> Vec<String> {
    let all = conn.list_all_databases();
    if !all.iter().any(|(id, _, _)| *id == tc::TEMP_DB_ID) {
        return Vec::new();
    }
    let of_views: Vec<Arc<Trigger>> = conn.with_schema(tc::TEMP_DB_ID, |schema| {
        let all = schema.triggers(NamespaceId::ROOT);
        all.filter(|t| t.time == TriggerTime::InsteadOf)
            .cloned()
            .collect()
    });
    let gone = |t: &Arc<Trigger>| {
        let there = |id: usize| {
            conn.with_schema(id, |s| {
                s.get_view(NamespaceId::ROOT, &t.table_name).is_some()
            })
        };
        match t.target_database_id {
            Some(id) => all.iter().any(|(i, _, _)| *i == id) && !there(id),
            None => !all.iter().any(|(id, _, _)| there(*id)),
        }
    };
    of_views
        .iter()
        .filter(|t| gone(t))
        .map(|t| t.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_names_in_an_error() {
        for (text, want) in [
            ("no such table: t", "no such table: t"),
            ("table \0{}12\0v has 2 columns", "table v has 2 columns"),
            ("\0{}0\0v.n0 \0{}1\0w", "v.n0 w"),
        ] {
            assert_eq!(super::given_names(&text.replace("{}", "")), want);
        }
    }
}
