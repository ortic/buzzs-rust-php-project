<?php // VACUUM of an attached file, and what its sqlite_schema lists when a table has AUTOINCREMENT.
$db = new SQLite3(':memory:');
$db->exec("ATTACH '$argv[1]/a.db' AS other");
$db->exec('CREATE TABLE other.t(id INTEGER PRIMARY KEY AUTOINCREMENT, a)');
$db->exec('CREATE INDEX other.i ON t(a)');
$db->exec("INSERT INTO other.t(a) WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000) SELECT 'row ' || i FROM n");
$db->exec('DELETE FROM other.t WHERE id > 10');
$pages = fn () => $db->querySingle('PRAGMA other.page_count');
$before = $pages();
echo @$db->exec('VACUUM other') ? 'done' : $db->lastErrorMsg(), "\n";
var_dump($pages() < $before, $db->querySingle('SELECT count(*) FROM other.t'), $db->querySingle('PRAGMA other.integrity_check'));
$rows = $db->query('SELECT type, name, sql FROM other.sqlite_schema');
while ($row = $rows->fetchArray(SQLITE3_NUM)) {
    echo implode(' ', $row), "\n";
}
