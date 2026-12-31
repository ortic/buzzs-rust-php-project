<?php
// What VACUUM and VACUUM INTO leave of rowids, root pages, sizes, and of rows and entries that no
// statement would write: SQLite copies the b-trees of a table and its indexes as they are.
$dir = $argv[1];
$say = fn(string $k, $v) => print("$k: " . (is_string($v) ? $v : json_encode($v)) . "\n");
$tables = [
    'no key' => ['CREATE TABLE t(a, b)'],
    'an index' => ['CREATE TABLE t(a, b)', 'CREATE INDEX i ON t(b)'],
    'a partial index' => ['CREATE TABLE t(a, b)', 'CREATE INDEX i ON t(b) WHERE a % 2'],
    'an index of an expression' => ['CREATE TABLE t(a, b)', 'CREATE INDEX i ON t(a + 1, b DESC)'],
    'UNIQUE' => ['CREATE TABLE t(a UNIQUE, b)'],
    'PRIMARY KEY' => ['CREATE TABLE t(a PRIMARY KEY, b)'],
    'INTEGER PRIMARY KEY' => ['CREATE TABLE t(a INTEGER PRIMARY KEY, b)', 'CREATE INDEX i ON t(b)', 'CREATE INDEX j ON t(b, a)'],
    'AUTOINCREMENT' => ['CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT, b)', 'CREATE TABLE s(a INTEGER PRIMARY KEY AUTOINCREMENT)', 'INSERT INTO s VALUES(7)', 'DELETE FROM s'],
    'hidden rowid' => ['CREATE TABLE t(a, b, rowid, _rowid_, oid)', 'CREATE INDEX i ON t(b)'],
    'NOCASE' => ['CREATE TABLE t(a, b COLLATE NOCASE)', 'CREATE INDEX i ON t(b)', 'CREATE INDEX j ON t(b COLLATE RTRIM DESC)'],
    'WITHOUT ROWID' => ['CREATE TABLE t(a PRIMARY KEY, b) WITHOUT ROWID', 'CREATE INDEX i ON t(b)'],
    'WITHOUT ROWID, two columns' => ['CREATE TABLE t(a, b, PRIMARY KEY(b DESC, a)) WITHOUT ROWID', 'CREATE UNIQUE INDEX i ON t(a)'],
    'STRICT, generated' => ['CREATE TABLE t(a INT, b TEXT, c INT AS (a * 2) STORED, d TEXT AS (b || a)) STRICT', 'CREATE INDEX i ON t(d)', 'CREATE INDEX j ON t(c)'],
];
foreach ($tables as $name => $sqls) {
    foreach (['VACUUM', 'VACUUM INTO'] as $how) {
        $f = "$dir/" . md5($name . $how);
        $d = new SQLite3($f);
        foreach ($sqls as $sql) $d->exec($sql);
        $d->exec('CREATE TABLE u(z)');
        $d->exec('CREATE INDEX uz ON u(z)');
        $d->exec('CREATE VIEW v AS SELECT 1');
        $d->exec('CREATE TABLE last(x)');
        $d->exec('BEGIN');
        $s = $d->prepare('INSERT INTO t(a, b) VALUES(?, ?)');
        for ($i = 1; $i <= 1500; $i++) {
            $s->bindValue(1, $i);
            $s->bindValue(2, ($i % 3 ? 'Text ' : 'text ') . $i * 7919 % 1501 . str_repeat($i % 100 ? ' ' : 'long', $i % 100 ? $i % 7 : 1500));
            $s->execute();
        }
        $s->close();
        $d->exec("INSERT INTO last VALUES(1), (2), (3)");
        $d->exec('DELETE FROM last WHERE x = 1');
        $d->exec('DELETE FROM t WHERE a % 4 = 1');
        $d->exec('COMMIT');
        if ($how === 'VACUUM') {
            $d->exec('VACUUM');
        } else {
            $d->exec("VACUUM INTO '$f.2'");
            $d->close();
            $d = new SQLite3("$f.2");
        }
        $say("$name, $how", $d->querySingle('SELECT group_concat(name || rootpage) FROM sqlite_schema'));
        $say('  pages', implode(' ', array_map(fn($p) => $d->querySingle("PRAGMA $p"), ['page_count', 'freelist_count', 'schema_version', 'integrity_check'])));
        $hidden = str_contains($name, 'ROWID') || $name === 'hidden rowid';
        $say('  t', implode(' ', $d->querySingle('SELECT count(*), ' . ($hidden ? '' : 'min(rowid), max(rowid), sum(rowid), ') . 'sum(a), min(b), max(b), sum(length(b)) FROM t', true)));
        $say('  last', $d->querySingle('SELECT group_concat(rowid || x) FROM last'));
        if ($name === 'AUTOINCREMENT') {
            $say('  sequence', $d->querySingle("SELECT group_concat(rowid || name || seq) FROM sqlite_sequence"));
            $d->exec('INSERT INTO t(b) VALUES(1)');
            $say('  next', $d->querySingle('SELECT max(a) FROM t'));
        }
        $d->close();
    }
}

// Rows and entries as only a file has them: written with another schema than the one that is there.
$f = "$dir/odd";
$write = function (string $before, string $after, string ...$sqls) use ($f, $say) {
    @unlink($f);
    $d = new SQLite3($f);
    foreach ($sqls as $sql) $d->exec($sql);
    $d->close();
    $bytes = file_get_contents($f);
    if (strlen($before) !== strlen($after) || substr_count($bytes, $before) !== 1) die("$before isn't there once\n");
    file_put_contents($f, str_replace($before, $after, $bytes));
    return new SQLite3($f);
};
$look = function (SQLite3 $d, string $what) use ($say) {
    foreach (['VACUUM', 'REINDEX'] as $sql) {
        $r = $d->query('PRAGMA integrity_check');
        for ($l = []; $row = $r->fetchArray(SQLITE3_NUM); ) $l[] = $row[0];
        $say("$what, before $sql", count($l) . ' ' . $l[0]);
        $r = $d->query('SELECT typeof(a), quote(a), typeof(b), hex(b) FROM t NOT INDEXED');
        for ($l = []; $row = $r->fetchArray(SQLITE3_NUM); ) $l[] = implode(' ', $row);
        $say('  rows', implode(', ', $l));
        $say("  $sql", @$d->exec($sql) ? 'done' : $d->lastErrorMsg());
    }
};
$look($write('CREATE TABLE t(a BLOB, b BLOB)', 'CREATE TABLE t(a BLOB, b REAL)', 'CREATE TABLE t(a BLOB, b BLOB)',
    "INSERT INTO t VALUES(1, 2), (2.5, 'x'), (x'00ff', 7), ('7', 8)"), 'another affinity');
$look($write('b CHECK (b > 0)', 'b CHECK (b > 5)', 'CREATE TABLE t(a, b CHECK (b > 0))', 'INSERT INTO t VALUES(1, 1), (2, 9)'), 'a CHECK that rows break');
$look($write('t(a          , b)', 't(a  NOT NULL, b)', 'CREATE TABLE t(a          , b)', "INSERT INTO t VALUES(NULL, 1), (2, 9)"), 'NULL in a NOT NULL column');
$look($write('ON t(a       )', 'ON t(a   DESC)', 'CREATE TABLE t(a, b)', 'CREATE INDEX i ON t(a       )', "INSERT INTO t VALUES(1, 1), (2, 2), (3, 3)"), 'an index in the wrong order');
$look($write('ON t(a COLLATE BINARY)', 'ON t(a COLLATE NOCASE)', 'CREATE TABLE t(a, b)', 'CREATE INDEX i ON t(a COLLATE BINARY)', "INSERT INTO t VALUES('a', 1), ('B', 2), ('c', 3)"), 'an index with another collation');
$look($write('ON t(a) WHERE b > 1', 'ON t(a) WHERE b > 2', 'CREATE TABLE t(a, b)', 'CREATE INDEX i ON t(a) WHERE b > 1', 'INSERT INTO t VALUES(1, 1), (2, 2), (3, 3)'), 'an entry too many');
$look($write('PRIMARY KEY(a ASC )', 'PRIMARY KEY(a DESC)', 'CREATE TABLE t(a, b, PRIMARY KEY(a ASC )) WITHOUT ROWID', 'INSERT INTO t VALUES(1, 1), (2, 2)'), 'WITHOUT ROWID in the wrong order');
$d = $write('CREATE TABLE t(a, b)', 'CREATE TABLE t(a, b)', 'CREATE TABLE t(a, b)', "INSERT INTO t VALUES(CAST(x'e4f6' AS TEXT), 1), (CAST(x'f3b08280ff' AS TEXT), CAST(zeroblob(9000) || x'ff' AS TEXT))");
$d->exec('VACUUM');
$say('texts that are not UTF-8', $d->querySingle('SELECT group_concat(hex(a) || length(CAST(b AS BLOB)) || hex(substr(CAST(b AS BLOB), -2))) FROM t'));

// A row that ALTER TABLE ADD COLUMN has not given a value stays short, a file with a page size
// or an auto_vacuum of its own keeps it, and one that is asked for another gets that.
foreach ([[512, 0], [4096, 1], [65536, 2], [1024, 0]] as [$size, $auto]) {
    @unlink("$dir/size");
    $d = new SQLite3("$dir/size");
    $d->exec("PRAGMA page_size = $size; PRAGMA auto_vacuum = $auto");
    $d->exec('CREATE TABLE t(a, b); CREATE INDEX i ON t(a)');
    $d->exec("WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 400) INSERT INTO t SELECT x, printf('%0*d', x * 7, x) FROM c");
    $d->exec("ALTER TABLE t ADD c DEFAULT 'none'");
    $d->exec('DELETE FROM t WHERE a % 3 = 0');
    $state = fn() => implode(' ', array_map(fn($p) => $d->querySingle("PRAGMA $p"), ['page_size', 'auto_vacuum', 'page_count', 'freelist_count', 'integrity_check'])) . ' ' . implode(' ', $d->querySingle('SELECT count(*), sum(length(b)), min(c), max(rowid) FROM t', true));
    if ($auto) { $say("size $size, auto_vacuum $auto", substr($state(), 0, 7)); continue; }
    $d->exec('VACUUM');
    $say("size $size, auto_vacuum $auto", $state());
}
