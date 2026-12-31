<?php
// NOT INDEXED means nothing to a WITHOUT ROWID table in SQLite: its indexes are searched all the same.
$d = new SQLite3(':memory:');
$d->exec('CREATE TABLE t(a INT, b INT, c TEXT, PRIMARY KEY(a)) WITHOUT ROWID; CREATE INDEX tb ON t(b, c); CREATE TABLE r(a INT, b INT, c TEXT); CREATE INDEX rb ON r(b, c)');
$d->exec("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 40) INSERT INTO t SELECT i, i * 7 % 10, 'c' || (i * 3 % 7) FROM n");
$d->exec('INSERT INTO r SELECT * FROM t');
foreach (['t', 'r'] as $table) {
    foreach (['b = 3', 'b > 7', 'b IN (2, 4)', "b = 3 AND c > 'c2'", 'a = 7', 'b = 1 OR a = 2', "c = 'c1'"] as $where) {
        foreach (['', 'ORDER BY b', 'ORDER BY a DESC'] as $order) {
            $sql = "SELECT a, b, c FROM $table NOT INDEXED WHERE $where $order";
            $rows = $d->query($sql);
            $out = [];
            while ($row = $rows->fetchArray(SQLITE3_NUM)) $out[] = implode('/', $row);
            echo "$sql: ", implode(' ', $out), $where === 'b = 3' ? ' | ' . $d->querySingle("EXPLAIN QUERY PLAN $sql", true)['detail'] : '', "\n";
        }
    }
    foreach (["UPDATE $table NOT INDEXED SET c = 'x' WHERE b = 3", "DELETE FROM $table NOT INDEXED WHERE b = 4"] as $sql) {
        $plan = $d->querySingle("EXPLAIN QUERY PLAN $sql", true)['detail'];
        $d->exec($sql);
        echo "$sql: ", $d->changes(), " | $plan\n";
    }
}
foreach (["r LEFT JOIN t NOT INDEXED ON t.b = r.a AND t.c = 'c1'", 't NOT INDEXED RIGHT JOIN r ON t.b = r.a', 't NOT INDEXED FULL JOIN r ON t.a = r.b'] as $join) {
    $rows = $d->query("SELECT r.a, t.a FROM $join WHERE coalesce(r.a, 1) < 12 ORDER BY r.a, t.a");
    $out = [];
    while ($row = $rows->fetchArray(SQLITE3_NUM)) $out[] = "$row[0]/$row[1]";
    echo "$join: ", implode(' ', $out), "\n";
}
echo $d->querySingle('PRAGMA integrity_check'), "\n";
