<?php // What the schema of each database shows of a table with AUTOINCREMENT: the rows of C in its order, also in the file.
$dir = $argv[1];
$show = function (SQLite3 $db, string $q) {
    echo $q, "\n";
    $r = @$db->query($q) ?: exit($db->lastErrorMsg());
    while ($x = $r->fetchArray(SQLITE3_NUM)) {
        echo '    ', implode('|', array_map(fn ($v) => $v ?? 'NULL', $x)), "\n";
    }
};
foreach (['main' => 'main.db', 'other' => 'other.db', 'temp' => null] as $n => $file) {
    echo "-- $n\n";
    $db = new SQLite3($n == 'main' ? "$dir/$file" : ':memory:');
    $n == 'other' && $db->exec("ATTACH '$dir/$file' AS other");
    $db->exec("CREATE TABLE $n.t(id INTEGER PRIMARY KEY AUTOINCREMENT, a UNIQUE);
        CREATE INDEX $n.i ON t(a);
        INSERT INTO $n.t(a) VALUES ('x'), ('y');
        CREATE TABLE $n.plain(b)");
    $show($db, "SELECT rowid, type, name, tbl_name, rootpage FROM $n.sqlite_schema");
    $show($db, "SELECT name FROM $n.sqlite_master WHERE type = 'table'");
    $show($db, "SELECT count(*), max(rootpage) FROM $n.sqlite_schema");
    $show($db, "SELECT name FROM pragma_table_list WHERE schema = '$n' ORDER BY name");
    $show($db, "PRAGMA $n.page_count");
    $show($db, "SELECT * FROM $n.sqlite_sequence");
    $db->exec("ALTER TABLE $n.t RENAME TO u; DELETE FROM $n.u; INSERT INTO $n.u(a) VALUES ('z')");
    $show($db, "SELECT * FROM $n.u, $n.sqlite_sequence");
    $db->exec("DROP TABLE $n.u; CREATE TABLE $n.t2(id INTEGER PRIMARY KEY AUTOINCREMENT, a); INSERT INTO $n.t2(a) VALUES (1)");
    $show($db, "SELECT rowid, name FROM $n.sqlite_schema");
    $show($db, "PRAGMA $n.integrity_check");
    $db->close();
    if ($file) {
        $db = new SQLite3("$dir/$file");
        $show($db, 'SELECT name, sql FROM sqlite_schema');
        $show($db, 'PRAGMA page_count');
    }
}
