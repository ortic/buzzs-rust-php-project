<?php
// INSERT INTO t SELECT * FROM s: SQLite copies the b-trees as they are when the tables are alike.
// The rows then keep the rowids of s, if t is empty and has an index, and that is what
// lastInsertRowID() says. All other tables get new rowids.
$with = 'WITHOUT ROWID';
$cases = [
    // name => [columns of t, columns of s, index of t, index of s, more SQL]
    'nothing but columns' => ['(a, b)', '(a, b)'],
    'an index' => ['(a, b)', '(a, b)', '(a)', '(a)'],
    'two in s' => ['(a, b)', '(a, b)', '(a)', '(b); CREATE INDEX k ON s(a)'],
    'an index in s' => ['(a, b)', '(a, b)', null, '(a)'],
    'an index in t' => ['(a, b)', '(a, b)', '(a)'],
    'UNIQUE' => ['(a UNIQUE, b)', '(a UNIQUE, b)'],
    'UNIQUE and an index' => ['(a UNIQUE, b)', '(a, b); CREATE UNIQUE INDEX k ON s(a)'],
    'UNIQUE, ON CONFLICT ABORT and an index' => ['(a UNIQUE ON CONFLICT ABORT, b)', '(a, b); CREATE UNIQUE INDEX k ON s(a)'],
    'UNIQUE, other conflict' => ['(a UNIQUE ON CONFLICT IGNORE, b)', '(a UNIQUE, b)'],
    'PRIMARY KEY' => ['(a PRIMARY KEY, b)', '(a PRIMARY KEY, b)'],
    'PRIMARY KEY and UNIQUE' => ['(a PRIMARY KEY, b)', '(a UNIQUE, b)'],
    'INTEGER PRIMARY KEY' => ['(a INTEGER PRIMARY KEY, b)', '(a INTEGER PRIMARY KEY, b)'],
    'INTEGER PRIMARY KEY, index' => ['(a INTEGER PRIMARY KEY, b)', '(a INTEGER PRIMARY KEY, b)', '(b, a)', '(b, a)'],
    'INTEGER PRIMARY KEY in t' => ['(a INTEGER PRIMARY KEY, b)', '(a INTEGER, b)', '(b)', '(b)'],
    'INTEGER PRIMARY KEY, REPLACE' => ['(a INTEGER PRIMARY KEY ON CONFLICT REPLACE, b)', '(a INTEGER PRIMARY KEY, b)'],
    'AUTOINCREMENT' => ['(a INTEGER PRIMARY KEY AUTOINCREMENT, b)', '(a INTEGER PRIMARY KEY, b)'],
    'WITHOUT ROWID' => ["(a PRIMARY KEY, b) $with", "(a PRIMARY KEY, b) $with", '(b)', '(b)'],
    'WITHOUT ROWID, other order' => ["(a, b, PRIMARY KEY(a DESC)) $with", "(a PRIMARY KEY, b) $with"],
    'WITHOUT ROWID in t' => ["(a PRIMARY KEY, b) $with", '(a PRIMARY KEY, b)'],
    'other names' => ['(a, b)', '(b, a)', '(a, b + 1) WHERE a > 0', '(b, a + 1) WHERE b > 0'],
    'other names, same index' => ['(a, b)', '(b, a)', '(a)', '(a)'],
    'DEFAULT of b' => ['(a, b DEFAULT 1)', '(a, b DEFAULT 2)', '(a)', '(a)'],
    'the same DEFAULT of b' => ['(a, b DEFAULT (1 + 1))', '(a, b DEFAULT (1 + 1))', '(a)', '(a)'],
    'DEFAULT of a' => ['(a DEFAULT 1, b)', '(a DEFAULT 2, b)', '(a)', '(a)'],
    'NOT NULL in t' => ['(a, b NOT NULL)', '(a, b)', '(a)', '(a)'],
    'NOT NULL in s' => ['(a, b)', '(a, b NOT NULL)', '(a)', '(a)'],
    'CHECK' => ['(a, b CHECK(b > 0))', '(a, b CHECK(b > 0))', '(a)', '(a)'],
    'CHECK with names' => ['(a, b, CHECK(b > 0), CONSTRAINT c CHECK(a > 0))', '(x, y CHECK(y > 0), CHECK(x > 0))', '(a)', '(x)'],
    'CHECK in t' => ['(a, b CHECK(b > 0))', '(a, b)', '(a)', '(a)'],
    'CHECK in s' => ['(a, b)', '(a, b CHECK(b > 0))', '(a)', '(a)'],
    'another CHECK' => ['(a, b CHECK(b > 0))', '(a, b CHECK(0 < b))', '(a)', '(a)'],
    'types of one affinity' => ['(a, b VARCHAR(9))', '(a, b TEXT)', '(a)', '(a)'],
    'types of two affinities' => ['(a, b TEXT)', '(a, b)', '(a)', '(a)'],
    'collation of b' => ['(a, b COLLATE NOCASE)', '(a, b)', '(a)', '(a)'],
    'collation of the index' => ['(a, b)', '(a, b)', '(a COLLATE NOCASE)', '(a)'],
    'one collation' => ['(a, b COLLATE nocase)', '(a, b COLLATE NOCASE)', '(b)', '(b)'],
    'order of the index' => ['(a, b)', '(a, b)', '(a)', '(a DESC)'],
    'partial' => ['(a, b)', '(a, b)', '(a) WHERE b > 1', '(a) WHERE b > 1'],
    'partial, another WHERE' => ['(a, b)', '(a, b)', '(a) WHERE b > 1', '(a) WHERE b > 2'],
    'partial in s' => ['(a, b)', '(a, b)', '(a)', '(a) WHERE b > 2'],
    'expression' => ['(a, b)', '(a, b)', '(a + b, b)', '(a + b, b)'],
    'expression, other order' => ['(a, b)', '(a, b)', '(a + b)', '(b + a)'],
    'STRICT' => ['(a INT, b ANY) STRICT', '(a INTEGER, b ANY) STRICT', '(a)', '(a)'],
    'STRICT in t' => ['(a INT, b INT) STRICT', '(a INT, b INT)', '(a)', '(a)'],
    'STRICT in s' => ['(a INT, b INT)', '(a INT, b INT) STRICT', '(a)', '(a)'],
    'a foreign key' => ['(a, b REFERENCES p(x))', '(a, b)', '(a)', '(a)'],
    'a foreign key that counts' => ['(a, b REFERENCES p(x))', '(a, b)', '(a)', '(a)', 'INSERT INTO p VALUES(2), (5), (9), (7); PRAGMA foreign_keys = 1'],
    'a trigger' => ['(a, b)', '(a, b)', '(a)', '(a)', 'CREATE TRIGGER g AFTER INSERT ON t BEGIN SELECT 1; END'],
    'a TEMP trigger' => ['(a, b)', '(a, b)', '(a)', '(a)', 'CREATE TEMP TRIGGER g BEFORE INSERT ON main.t BEGIN SELECT 1; END'],
    'a trigger on DELETE' => ['(a, b)', '(a, b)', '(a)', '(a)', 'CREATE TRIGGER g AFTER DELETE ON t BEGIN SELECT 1; END'],
];
$verbs = ['INSERT', 'INSERT OR IGNORE', 'INSERT OR REPLACE', 'INSERT OR FAIL', 'INSERT OR ROLLBACK', 'REPLACE'];
$show = function (SQLite3 $d, bool $ok, bool $rowid, string $table = 't'): string {
    $error = $ok ? 'ok' : $d->lastErrorMsg();
    [$n, $id] = [$d->changes(), $d->lastInsertRowID()];
    $rows = $d->querySingle($rowid
        ? "SELECT group_concat(r || '=' || a || '/' || b, ' ') FROM (SELECT rowid r, a, b FROM $table NOT INDEXED ORDER BY rowid)"
        : "SELECT group_concat(a || '/' || b, ' ') FROM (SELECT a, b FROM $table ORDER BY a)");
    return "$error, $n, $id: $rows " . $d->querySingle('PRAGMA integrity_check');
};
foreach ($cases as $name => $c) {
    foreach (['empty' => '', 'rows' => 'INSERT INTO t VALUES(5, 7), (3, 7)', 'no rows in s' => 'DELETE FROM s'] as $how => $fill) {
        foreach ($verbs as $verb) {
            if ($how === 'no rows in s' && $verb !== 'INSERT') continue;
            $d = new SQLite3(':memory:');
            $d->exec("CREATE TABLE p(x PRIMARY KEY); CREATE TABLE t$c[0]; CREATE TABLE s$c[1]");
            if (isset($c[2])) $d->exec("CREATE INDEX i ON t$c[2]");
            if (isset($c[3])) $d->exec("CREATE INDEX j ON s$c[3]");
            $d->exec('INSERT INTO s VALUES(1, 1), (5, 5), (9, 9), (2, 2)');
            $d->exec("DELETE FROM s WHERE 1 IN (SELECT 1) AND " . (str_contains($c[1], '(x') ? 'x' : (str_starts_with($c[1], '(b') ? 'b' : 'a')) . ' = 1');
            if ($fill) $d->exec($fill);
            if (isset($c[4])) $d->exec($c[4]);
            $d->exec('BEGIN');
            $ok = @$d->exec("$verb INTO t SELECT * FROM s");
            $more = $name === 'AUTOINCREMENT' ? ', sequence ' . json_encode($d->querySingle('SELECT seq FROM sqlite_sequence')) : '';
            echo "$name, $how, $verb: ", $show($d, $ok, !str_contains($c[0], $with)), $more, "\n";
        }
    }
}

echo "-- forms of the statement\n";
foreach (['INSERT INTO t SELECT * FROM s', 'INSERT INTO t(a, b) SELECT * FROM s', 'INSERT INTO t SELECT a, b FROM s', 'INSERT INTO t SELECT s.* FROM s', 'INSERT INTO t SELECT * FROM s AS q',
    'INSERT INTO t SELECT * FROM main.s NOT INDEXED', 'INSERT INTO t SELECT * FROM s WHERE 1', 'INSERT INTO t SELECT * FROM s ORDER BY b', 'INSERT INTO t SELECT * FROM s LIMIT 9',
    'INSERT INTO t SELECT ALL * FROM s', 'INSERT INTO t SELECT * FROM s GROUP BY a', 'INSERT INTO t SELECT * FROM s UNION ALL SELECT 4, 4', 'INSERT INTO t SELECT * FROM (SELECT * FROM s)',
    'INSERT INTO t SELECT * FROM v', 'WITH w AS (SELECT 1) INSERT INTO t SELECT * FROM s', 'INSERT INTO t WITH w AS (SELECT 1) SELECT * FROM s', 'INSERT INTO t SELECT * FROM s, (SELECT 1) WHERE 0', 'INSERT INTO t SELECT * FROM s RETURNING rowid',
    'INSERT INTO t SELECT * FROM s WHERE true ON CONFLICT DO NOTHING', 'INSERT INTO t AS x SELECT * FROM s', 'INSERT INTO main.t SELECT * FROM t'] as $sql) {
    $d = new SQLite3(':memory:');
    $d->exec('CREATE TABLE t(a, b); CREATE INDEX i ON t(a); CREATE TABLE s(a, b); CREATE INDEX j ON s(a); CREATE VIEW v AS SELECT * FROM s; INSERT INTO s VALUES(1, 1), (5, 5), (9, 9), (2, 2); DELETE FROM s WHERE a = 1');
    echo "$sql: ", $show($d, (bool) @$d->exec($sql), true), "\n";
}

echo "-- generated columns, rowids at the end, hidden rowids\n";
foreach (['(a, b AS (a + 1))' => '(a, b AS (a + 1))', '(a, b AS (a + 1) STORED)' => '(a, b AS (a + 1) STORED)', '(a, b AS (a + 2))' => '(a, b AS (a + 1))', '(a, b)' => '(a, b AS (a + 1))'] as $t => $s) {
    foreach (['', 'CREATE INDEX i ON t(a); CREATE INDEX j ON s(a)'] as $index) {
        foreach (['', 'INSERT INTO t(a) VALUES(4)'] as $fill) {
            $d = new SQLite3(':memory:');
            $d->exec("CREATE TABLE t$t; CREATE TABLE s$s; $index; INSERT INTO s(rowid, a) VALUES(3, 3), (7, 8); $fill");
            echo "$t $s [$index] [$fill]: ", $show($d, (bool) @$d->exec('INSERT INTO t SELECT * FROM s'), true), "\n";
        }
    }
}
$d = new SQLite3(':memory:');
$d->exec('CREATE TABLE t(a, b); CREATE TABLE s(a, b); INSERT INTO s VALUES(1, 1), (2, 2), (3, 3); INSERT INTO t(rowid, a, b) VALUES(-5, 0, 0)');
echo $show($d, $d->exec('INSERT INTO t SELECT * FROM s'), true), "\n";
$d->exec('INSERT INTO t(rowid, a, b) VALUES(9223372036854775806, 0, 0)');
$d->exec('INSERT INTO t SELECT * FROM s');
echo $d->changes(), ' ', $d->querySingle("SELECT count(*) || ' ' || count(DISTINCT rowid) || ' ' || min(rowid) || ' ' || max(rowid) || ' ' || sum(a) FROM t"), ' ', json_encode($d->lastInsertRowID() > 3), ' ', $d->querySingle('PRAGMA integrity_check'), "\n";
$d->exec('CREATE TABLE u(rowid, _rowid_, oid UNIQUE); CREATE TABLE w(rowid, _rowid_, oid UNIQUE); INSERT INTO w VALUES(1, 2, 3), (4, 5, 6); DELETE FROM w WHERE oid = 3; INSERT INTO u SELECT * FROM w');
echo $d->changes(), ' ', $d->lastInsertRowID(), ' ', $d->querySingle('PRAGMA integrity_check'), "\n";

echo "-- rows that belong between those of t\n";
foreach (['', 'CREATE INDEX i ON t(b); CREATE INDEX j ON s(b)', 'CREATE INDEX i ON t(b COLLATE NOCASE DESC, a); CREATE INDEX j ON s(b COLLATE NOCASE DESC, a)'] as $index) {
    foreach (['a % 2', 'a > 900', 'a < 300', 'a = 777'] as $first) {
        foreach (['NOT (a % 2)', 'a <= 900', 'a BETWEEN 300 AND 900', 'a > 700'] as $second) {
            $d = new SQLite3(':memory:');
            $d->exec("CREATE TABLE t(a INTEGER PRIMARY KEY, b); CREATE TABLE s(a INTEGER PRIMARY KEY, b); $index");
            $d->exec('CREATE TABLE n(a INTEGER PRIMARY KEY, b)');
            $d->exec("WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 1500) INSERT INTO n SELECT i, CASE i % 3 WHEN 0 THEN 'Text ' ELSE 'text ' END || (i * 7919 % 1501) || CASE WHEN i % 100 THEN '' ELSE hex(zeroblob(700)) END FROM c");
            $d->exec("INSERT INTO t SELECT * FROM n WHERE $first; INSERT INTO s SELECT * FROM n WHERE $second");
            $d->exec('BEGIN; INSERT INTO t VALUES(5000, 1)');
            $ok = @$d->exec('INSERT INTO t SELECT * FROM s');
            echo '[', substr($index, 20, 24), "] $first, $second: ", $ok ? 'ok' : $d->lastErrorMsg(), ' ', $d->changes(), ' ', $d->lastInsertRowID(), ' ', $d->querySingle("SELECT count(*) || ' ' || sum(a) || ' ' || sum(length(b)) FROM t"),
                ' ', $d->querySingle("SELECT count(*) FROM (SELECT a, b, lag(b) OVER () p FROM (SELECT a, b FROM t ORDER BY b)) WHERE p > b"), ' ', $d->querySingle('PRAGMA integrity_check'), "\n";
        }
    }
}

echo "-- several databases, a trigger that copies, an open statement\n";
$dir = $argv[1];
$d = new SQLite3("$dir/one");
$d->exec("ATTACH '$dir/two' AS two; CREATE TABLE t(a, b UNIQUE); CREATE TABLE two.t(a, b UNIQUE); CREATE TEMP TABLE u(a, b UNIQUE)");
$d->exec("INSERT INTO t VALUES(1, CAST(x'C3' AS TEXT)), (2, 'b'), (3, CAST(x'FF00FF' AS TEXT)); DELETE FROM t WHERE a = 2");
$d->exec('INSERT INTO two.t SELECT * FROM main.t');
echo $d->changes(), ' ', $d->lastInsertRowID(), ' ', $d->querySingle("SELECT group_concat(rowid || '=' || a || hex(b)) FROM two.t"), "\n";
$d->exec('INSERT INTO u SELECT * FROM two.t');
echo $d->changes(), ' ', $d->lastInsertRowID(), ' ', $d->querySingle("SELECT group_concat(rowid || '=' || a || hex(b)) FROM u"), ' ', $d->querySingle('PRAGMA integrity_check'), "\n";
$d = new SQLite3(':memory:');
$d->exec('CREATE TABLE t(a, b UNIQUE); CREATE TABLE s(a, b UNIQUE); CREATE TABLE start(x); CREATE TRIGGER g AFTER INSERT ON start BEGIN INSERT INTO t SELECT * FROM s; END; INSERT INTO s VALUES(1, 1), (2, 2), (3, 3); DELETE FROM s WHERE a < 3');
$d->exec('INSERT INTO start VALUES(1)');
echo $show($d, true, true), "\n";
$d->exec('CREATE TABLE q(a, b); CREATE TABLE r(a, b)');
for ($i = 1; $i <= 300; $i++) $d->exec("INSERT INTO q VALUES($i, 'q'); INSERT INTO r VALUES($i, 'r')");
$open = $d->query('SELECT a, b FROM q');
for ($i = 0; $i < 250; $i++) $open->fetchArray();
$d->exec('INSERT INTO q SELECT * FROM r');
for ($n = 0, $sum = 0; $row = $open->fetchArray(SQLITE3_NUM); $n++) $sum += $row[0];
echo "$n rows more, $sum\n";
$s = $d->prepare('INSERT INTO q SELECT * FROM r');
for ($i = 0; $i < 3; $i++) {
    $s->execute();
    echo $d->changes(), ' ', $d->lastInsertRowID(), "\n";
}
$s = $d->prepare('INSERT OR IGNORE INTO t SELECT * FROM s');
foreach (['', 'DELETE FROM t', 'DROP INDEX IF EXISTS none', 'DELETE FROM t; CREATE INDEX t_a ON t(a)', 'DELETE FROM t; CREATE INDEX s_a ON s(a)'] as $sql) {
    $d->exec($sql);
    $s->execute();
    echo "[$sql] ", $show($d, true, true), "\n";
}
