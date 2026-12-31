<?php // An open query keeps its place when a statement beside it fails or a savepoint is rolled back: tables with an index that lacks a row that failed, tables without rowids, tables of a read-only file or of one that another connection writes to.
[, $dir] = $argv; $file = "$dir/other.db"; @unlink($file);
$o = new SQLite3($file); $o->exec('CREATE TABLE far(a, b); INSERT INTO far VALUES(1, 1), (2, 2), (3, 3), (4, 4)'); $o->close(); unset($o);
$five = "SELECT 1 a UNION SELECT 2 UNION SELECT 3 UNION SELECT 4 UNION SELECT 5";
$cases = [
 'index on json' => ["CREATE TABLE r(a INTEGER PRIMARY KEY, b, c); CREATE INDEX j ON r(json_extract(c, '$.x')); CREATE INDEX i ON r(b); INSERT INTO r SELECT a, a, '{}' FROM ($five)", 'SELECT * FROM r', "INSERT INTO r VALUES(-5, 0, 'bad')"],
 'without rowid' => ["CREATE TABLE r(a INTEGER PRIMARY KEY, b UNIQUE) WITHOUT ROWID; INSERT INTO r SELECT a, a FROM ($five)", 'SELECT * FROM r', 'INSERT INTO w VALUES(6), (1)'],
 'without rowid, NOCASE' => ["CREATE TABLE r(k TEXT COLLATE NOCASE PRIMARY KEY, b CHECK(b < 9)) WITHOUT ROWID; INSERT INTO r SELECT 'k' || a, a FROM ($five)", 'SELECT * FROM r', 'INSERT INTO w VALUES(6), (1)'],
 'sqlite_master' => ['CREATE TABLE r1(a); CREATE TABLE r2(a); CREATE TABLE r3(a)', 'SELECT name FROM sqlite_master', 'INSERT INTO w VALUES(6), (1)'],
 'sqlite_sequence' => ["CREATE TABLE r1(a INTEGER PRIMARY KEY AUTOINCREMENT); CREATE TABLE r2(a INTEGER PRIMARY KEY AUTOINCREMENT); INSERT INTO r1 VALUES(1); INSERT INTO r2 VALUES(2)", 'SELECT name FROM sqlite_sequence', 'INSERT INTO w VALUES(6), (1)'],
 'read-only file' => ["ATTACH 'file:$file?mode=ro' AS o", 'SELECT a FROM o.far', 'INSERT INTO w VALUES(6), (1)'],
 'a file that another writes to' => ["ATTACH '$file' AS o", 'SELECT a FROM o.far', 'INSERT INTO w VALUES(6), (1)', 1],
 'with a CHECK' => ["CREATE TABLE r(a INTEGER PRIMARY KEY, b, CHECK(b < 9)); INSERT INTO r SELECT a, a FROM ($five)", 'SELECT * FROM r', 'INSERT INTO w VALUES(6), (1)'],
 'empty beside' => ["CREATE TABLE r(a INTEGER PRIMARY KEY, b); INSERT INTO r SELECT a, a FROM ($five); CREATE TABLE e(a)", 'SELECT * FROM r LEFT JOIN e ON e.a = r.a', 'INSERT INTO w VALUES(6), (1)'],
 'generated columns' => ["CREATE TABLE r(a INTEGER PRIMARY KEY, g AS (a + 1), h AS (a * 2) STORED); CREATE UNIQUE INDEX rg ON r(g); INSERT INTO r(a) SELECT a FROM ($five)", 'SELECT a, h FROM r', 'INSERT INTO w VALUES(6), (1)'],
 'expression, unique' => ["CREATE TABLE r(a PRIMARY KEY, b) WITHOUT ROWID; CREATE UNIQUE INDEX rb ON r(b + 1); INSERT INTO r SELECT a, a FROM ($five)", 'SELECT * FROM r', 'INSERT INTO w VALUES(6), (1)'],
];
foreach ($cases as $name => $case) foreach (['alone', 'BEGIN', 'savepoint', 'nothing written', 'query_only'] as $how) {
    [$make, $read, $fails] = $case;
    $d = new SQLite3("$dir/m.db", SQLITE3_OPEN_READWRITE | SQLITE3_OPEN_CREATE | 0x40); // 0x40: names of files may be URIs
    $d->busyTimeout(1);
    $d->exec("$make; CREATE TABLE w(a UNIQUE); INSERT INTO w VALUES(1), (2)");
    if (isset($case[3])) {
        $other = new SQLite3($file);
        $other->exec('BEGIN IMMEDIATE');
    }
    match ($how) {
        'BEGIN' => $d->exec('BEGIN; INSERT INTO w VALUES(70)'),
        'savepoint' => $d->exec('BEGIN; INSERT INTO w VALUES(70); SAVEPOINT x; INSERT INTO w VALUES(71)'),
        'nothing written' => $d->exec('BEGIN; SAVEPOINT x'),
        default => null,
    };
    $q = $d->query($read);
    $rows = [$q->fetchArray(SQLITE3_NUM)[0]];
    if ($how == 'query_only') $d->exec('SAVEPOINT x; INSERT INTO w VALUES(5); PRAGMA query_only = 1');
    $done = @$d->exec($how == 'alone' || $how == 'BEGIN' ? $fails : 'ROLLBACK TO x') ? 'ok' : $d->lastErrorMsg();
    while ($row = $q->fetchArray(SQLITE3_NUM)) $rows[] = $row[0];
    $q->finalize();
    echo "$name, $how: $done, ", implode(' ', $rows);
    if ($how == 'query_only') $d->exec('PRAGMA query_only = 0; RELEASE x');
    elseif ($how != 'alone') echo $d->exec('COMMIT') ? ', committed' : ', not committed';
    echo ', w: ', $d->querySingle('SELECT group_concat(a) FROM w'), ', ', $d->querySingle('PRAGMA integrity_check'), "\n";
    $d->close();
    if (isset($case[3])) $other->close();
    unlink("$dir/m.db");
}
