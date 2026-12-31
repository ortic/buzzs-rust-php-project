<?php
// A WITHOUT ROWID table is the index of its PRIMARY KEY: REINDEX sorts its rows
// again, and integrity_check says which aren't in order. Another collation,
// written over the one in the file, stands for whatever left them in a wrong one.
chdir($argv[1]);

function unsorted(string $rows, string $columns = 'a TEXT COLLATE BINARY PRIMARY KEY, b, c'): SQLite3
{
    @unlink('t.db');
    $d = new SQLite3('t.db');
    $d->exec("CREATE TABLE t($columns) WITHOUT ROWID; CREATE INDEX i ON t(b); INSERT INTO t $rows");
    $d->close();
    file_put_contents('t.db', str_replace('COLLATE BINARY', 'COLLATE NOCASE', file_get_contents('t.db')));
    $d = new SQLite3('t.db');
    $d->enableExceptions(true);
    return $d;
}

function check(SQLite3 $d, string $pragma): string
{
    $found = [];
    for ($r = $d->query("PRAGMA $pragma"); $row = $r->fetchArray(SQLITE3_NUM);) {
        $found[$row[0]] = ($found[$row[0]] ?? 0) + 1;
    }
    return implode(', ', array_map(fn ($text, $n) => "$n x $text", array_keys($found), $found));
}

$rows = "WITH n(i) AS (VALUES(0) UNION ALL SELECT i + 1 FROM n WHERE i < 299)
    SELECT char(iif(i % 2, 65, 97) + i * 7 % 25) || i, i, zeroblob(i * 20) FROM n";
foreach (['REINDEX', 'REINDEX t', 'REINDEX main.t', 'REINDEX nocase', 'REINDEX binary', 'REINDEX rtrim', 'REINDEX i', 'REINDEX sqlite_autoindex_t_1', 'REINDEX main.SQLITE_AUTOINDEX_T_1'] as $sql) {
    $d = unsorted($rows);
    echo $sql, "\n  before: ", check($d, 'integrity_check'), '; ', check($d, 'quick_check'), "\n";
    $d->exec($sql);
    echo '  after: ', $now = check($d, 'integrity_check'), '; ', $d->querySingle("SELECT count(*) || ' rows, ' || sum(length(c)) || ' bytes' FROM t"), "\n";
    if ($now === '1 x ok') {
        echo '  from x on: ', $d->querySingle("SELECT group_concat(a, ' ') FROM (SELECT a, c FROM t WHERE a > 'x2')"), "\n";
    }
    $d->close();
}

// Rows that have the same key in the new order: the table keeps them.
$d = unsorted("VALUES ('a', 1, 1), ('B', 2, 2), ('A', 3, 3)");
$d->exec('BEGIN; CREATE TABLE u(a)');
foreach (['REINDEX t', 'REINDEX sqlite_autoindex_t_2'] as $sql) {
    try {
        $d->exec($sql);
    } catch (Exception $e) {
        echo $e->getMessage(), ', ', $d->lastExtendedErrorCode(), "\n";
    }
}
$d->exec('COMMIT');
echo $d->querySingle('SELECT group_concat(a || b) FROM t'), ', ', $d->querySingle('SELECT count(*) FROM u'), "\n";
$d->close();

// The collation of a column that isn't in the key doesn't order the table; a key
// that goes down; keys of two columns; equal keys one after the other.
foreach ([
    ['a TEXT COLLATE BINARY PRIMARY KEY, b COLLATE RTRIM, c', 'REINDEX rtrim', $rows],
    ['a TEXT COLLATE BINARY, b, c, PRIMARY KEY(a DESC)', 'REINDEX t', $rows],
    ['a TEXT COLLATE BINARY, b, c, PRIMARY KEY(b DESC, a)', 'DROP INDEX i; REINDEX nocase', str_replace('|| i, i,', '|| i, i % 9,', $rows)],
    ['a TEXT COLLATE BINARY PRIMARY KEY, b, c', 'REINDEX i', "VALUES ('A', 1, 1), ('a', 2, 2), ('b', 3, 3)"],
] as [$columns, $sql, $values]) {
    $d = unsorted($values, $columns);
    echo "$columns: ", check($d, 'integrity_check'), '; ', check($d, 'quick_check'), "\n";
    $d->exec($sql);
    echo "  $sql: ", check($d, 'integrity_check'), '; ', $d->querySingle("SELECT group_concat(a, ' ') FROM (SELECT a, b, c FROM t LIMIT 12)"), "\n";
    $d->close();
}
