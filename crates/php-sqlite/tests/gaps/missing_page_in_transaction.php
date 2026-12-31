<?php
// A page that a damaged file doesn't have, met inside a transaction: SQLite leaves the transaction open and refuses to
// write in it. What the program writes next must not be committed by itself.
[, $dir] = $argv;
$f = "$dir/x.db";
$d = new SQLite3($f);
$d->exec('PRAGMA page_size = 512; CREATE TABLE t(a, b); CREATE TABLE other(x); INSERT INTO other VALUES(1)');
for ($i = 0; $i < 100; $i++) $d->exec("INSERT INTO t VALUES($i, '" . str_repeat('x', 50) . "')");
$root = $d->querySingle("SELECT rootpage FROM sqlite_master WHERE name = 't'");
$d->close();
$bytes = file_get_contents($f);
$at = ($root - 1) * 512;
$cell = unpack('n', $bytes, $at + 12 + 2 * 3)[1];
$bytes = substr_replace($bytes, pack('N', 5000), $at + $cell, 4);
foreach (['SELECT count(b) FROM t', 'UPDATE t SET a = a + 1', 'DELETE FROM t WHERE a > 1', 'INSERT INTO other SELECT b FROM t'] as $sql) {
    foreach (['ROLLBACK', 'COMMIT'] as $end) {
        file_put_contents($f, $bytes);
        $d = new SQLite3($f);
        $d->exec('BEGIN; INSERT INTO other VALUES(2)');
        echo "$sql: ", @$d->exec($sql === 'SELECT count(b) FROM t' ? 'CREATE TEMP TABLE c AS ' . $sql : $sql) ? 'ok' : $d->lastErrorMsg();
        echo ', query: ', @$d->querySingle('SELECT count(b) FROM t') ? 'ok' : $d->lastErrorMsg();
        foreach (['INSERT INTO other VALUES(3)', $end, 'INSERT INTO other VALUES(4)'] as $next) echo ", $next: ", @$d->exec($next) ? 'ok' : $d->lastErrorMsg();
        $d->close();
        $d = new SQLite3($f);
        echo ', other: ', $d->querySingle('SELECT group_concat(x) FROM other'), "\n";
        $d->close();
    }
}
unlink($f);
