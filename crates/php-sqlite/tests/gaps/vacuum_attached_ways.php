<?php // VACUUM of an attached file: what stays, who sees it, and when it is refused.
$file = "$argv[1]/a.db";
$one = fn (SQLite3 $db, string $q) => @$db->querySingle($q) ?? 'NULL';
$try = function (SQLite3 $db, string $q) {
    $done = @$db->exec($q);
    echo $q, ': ', $done ? 'done' : $db->lastErrorCode() . ' ' . $db->lastErrorMsg(), "\n";
};
$fill = "WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000) INSERT INTO t(a, b) SELECT 'row ' || i, i % 7 FROM n";
foreach (['delete', 'wal'] as $mode) {
    echo "== $mode\n";
    @unlink($file);
    $o = new SQLite3($file);
    echo $one($o, "PRAGMA journal_mode = $mode"), "\n";
    $o->exec("PRAGMA user_version = 5; PRAGMA application_id = 6;
        CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a TEXT, b);
        CREATE INDEX i ON t(b, a DESC) WHERE b > 1;
        CREATE TABLE w(k TEXT PRIMARY KEY, v) WITHOUT ROWID;
        INSERT INTO w VALUES ('k', x'00ff'), ('é', NULL);
        CREATE VIEW v AS SELECT count(*) AS n FROM t;
        CREATE TRIGGER g AFTER DELETE ON w BEGIN INSERT INTO t(a) VALUES (old.k); END;
        CREATE TRIGGER h INSTEAD OF INSERT ON v BEGIN INSERT INTO w VALUES (new.n, 1); END;
        $fill; DELETE FROM t WHERE id > 20");
    $db = new SQLite3(':memory:');
    $db->exec("CREATE TABLE m(x); INSERT INTO m VALUES (1); ATTACH '$file' AS \"o \"\"q\"");
    $n = '"o ""q"';
    $pages = $one($db, "PRAGMA $n.page_count");
    $sum = $one($db, "SELECT group_concat(id || a || b) FROM $n.t");
    $try($db, "VACUUM $n");
    var_dump($one($db, "PRAGMA $n.page_count") < $pages, $one($db, "PRAGMA $n.freelist_count"));
    var_dump($sum === $one($db, "SELECT group_concat(id || a || b) FROM $n.t"), $one($db, "PRAGMA $n.integrity_check"));
    echo $one($db, "PRAGMA $n.journal_mode"), ' ', $one($db, "PRAGMA $n.user_version"), ' ', $one($db, "PRAGMA $n.application_id"), "\n";
    $r = $db->query("SELECT type, name, tbl_name, sql FROM $n.sqlite_schema");
    while ($x = $r->fetchArray(SQLITE3_NUM)) echo implode('|', array_map(fn ($v) => $v ?? 'NULL', $x)), "\n";
    // The other connection, which had read the file before.
    echo $one($o, 'PRAGMA page_count') == $one($db, "PRAGMA $n.page_count") ? 'seen' : 'not seen', "\n";
    $o->exec("INSERT INTO t(a) VALUES ('new'); DELETE FROM w; INSERT INTO v VALUES (9)");
    echo $one($db, "SELECT group_concat(id || a) FROM $n.t WHERE id > 19"), ' ', $one($db, "SELECT k FROM $n.w"), "\n";
    // Refused.
    $db->exec('BEGIN');
    $try($db, "VACUUM $n");
    $db->exec('COMMIT');
    $r = $db->query("SELECT id FROM $n.t");
    $r->fetchArray();
    $try($db, "VACUUM $n");
    $r->finalize();
    unset($r);
    $db->exec('PRAGMA query_only = 1');
    $try($db, "VACUUM $n");
    $db->exec('PRAGMA query_only = 0');
    $try($o, 'BEGIN IMMEDIATE');
    $try($db, "VACUUM $n");
    $o->exec('COMMIT');
    $try($db, "VACUUM nosuch");
    // A prepared one, twice.
    $s = $db->prepare("VACUUM $n");
    var_dump((bool) @$s->execute(), (bool) @$s->execute());
    $s->close();
    $db->exec("INSERT INTO $n.t(a) VALUES ('last')");
    echo $one($o, 'SELECT max(id) FROM t'), ' ', $one($o, 'PRAGMA integrity_check'), ' ', $one($db, 'SELECT x FROM m'), "\n";
    $db->close();
    $o->close();
    $r = new SQLite3($file, SQLITE3_OPEN_READONLY);
    echo $one($r, 'SELECT count(*) FROM t'), "\n";
    $r->close();
}
