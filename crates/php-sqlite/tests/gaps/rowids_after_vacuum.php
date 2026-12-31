<?php
// Only VACUUM gives the rows of a table without a key and an index new rowids, not what auto_vacuum and
// incremental_vacuum do; a VACUUM of another page size or of an attached database gives them, too.
$dir = $argv[1];
$n = 0;
$say = function (SQLite3 $d, string $k, string $schema = 'main') {
    $of = fn($t) => $d->querySingle("SELECT count(*) || ' rows, rowids ' || min(rowid) || ' to ' || max(rowid) || ', ' || sum(rowid) FROM $schema.$t");
    echo "$k: ", $of('t'), ' | ', $of('u'), ' | ', $of('v'), ' ', $d->querySingle("PRAGMA $schema.integrity_check"), "\n";
};
$fill = function (SQLite3 $d, string $schema = 'main') {
    $d->exec("CREATE TABLE $schema.t(a, b); CREATE TABLE $schema.u(a, b); CREATE INDEX $schema.u_a ON u(a); CREATE TABLE $schema.v(a INTEGER PRIMARY KEY, b); BEGIN");
    foreach (['t', 'u', 'v'] as $t) for ($i = 1; $i <= 300; $i++) $d->exec("INSERT INTO $schema.$t VALUES($i, '" . str_repeat('x', $i % 50 ? 40 : 6000) . "')");
    $d->exec('COMMIT');
};
foreach ([512, 4096] as $size) foreach (['DELETE', 'WAL'] as $journal) foreach ([0, 1, 2] as $mode) {
    $d = new SQLite3("$dir/" . $n++);
    $d->exec("PRAGMA page_size = $size; PRAGMA auto_vacuum = $mode; PRAGMA journal_mode = $journal");
    $fill($d);
    $k = "$size $journal auto_vacuum $mode";
    foreach (['DELETE FROM t WHERE a % 3; DELETE FROM u WHERE a % 3; DELETE FROM v WHERE a % 3', 'BEGIN; DELETE FROM t WHERE a < 90; DELETE FROM u WHERE a < 90; COMMIT', 'UPDATE t SET b = 1', 'PRAGMA incremental_vacuum(5)', 'PRAGMA incremental_vacuum', 'VACUUM', 'DELETE FROM t WHERE a > 250; DELETE FROM u WHERE a > 250'] as $sql) {
        $d->exec($sql);
        $say($d, "$k, " . substr($sql, 0, 30));
    }
}
$d = new SQLite3("$dir/size");
$fill($d);
$d->exec('DELETE FROM t WHERE a % 3; DELETE FROM u WHERE a % 3; PRAGMA page_size = 1024; VACUUM');
$say($d, 'another page size');
$d = new SQLite3("$dir/main");
$fill($d);
$d->exec("ATTACH '$dir/attached' AS two");
$fill($d, 'two');
$d->exec('DELETE FROM two.t WHERE a % 3; DELETE FROM two.u WHERE a % 3; VACUUM two');
$say($d, 'attached', 'two');
$d->exec("DELETE FROM t WHERE a % 2; VACUUM INTO '$dir/into'");
$say(new SQLite3("$dir/into"), 'VACUUM INTO');
$d->exec('VACUUM');
$say($d, 'VACUUM after it');
