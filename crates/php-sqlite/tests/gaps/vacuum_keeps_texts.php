<?php // VACUUM and VACUUM INTO copy the texts of the schema as they are; ALTER TABLE changes them in place. The texts of all objects after each step, and whether the objects still work.
$dir = $argv[1];
$made = [
    'CREATE TABLE a(k,v)',
    "create  table  b ( x INTEGER  PRIMARY KEY , y TEXT DEFAULT 'q' /* why */ , z ) -- end",
    'CREATE TABLE IF NOT EXISTS c("p q" INT, [r s] TEXT, `t` BLOB, CHECK("p q">0))',
    'CREATE INDEX ak ON a(k)',
    "create unique index  IF NOT EXISTS  bx on b(y  COLLATE  NOCASE desc) where  y>'a'",
    'CREATE INDEX "i j" ON c([r s],lower(t))',
    'CREATE VIEW va AS SELECT k,v FROM a WHERE k=1',
    'create view if not exists  vb(m,n) as select  x , y  from b -- the rows',
    "CREATE TRIGGER ta AFTER INSERT ON a BEGIN INSERT INTO b(y) VALUES(new.k);DELETE FROM b WHERE x=99; END",
    'create trigger if not exists  tb  before  update of y on b when new.y<>old.y begin select  1; end',
    "CREATE VIEW \"v \"\"3\"\"\" AS SELECT 'it''s'||x'41',1e3,.5,- 1,NOT 0 , k IS NOT NULL,k==1 FROM a",
    'CREATE TABLE d AS SELECT k AS kk,v FROM a',
    'CREATE TABLE main.e(o)',
    'CREATE INDEX main.eo ON e(o)',
    'CREATE TABLE w(a,b,PRIMARY KEY(a,b))WITHOUT ROWID',
    'CREATE INDEX wb ON w(b  ASC)',
    'CREATE TABLE au(id INTEGER PRIMARY KEY AUTOINCREMENT,x)',
];
$run = function (SQLite3 $db, string $sql) {
    if (!@$db->exec($sql)) {
        echo "$sql: ", $db->lastErrorMsg(), "\n";
    }
};
$last = [];
$show = function (string $title, SQLite3 $db, string $schema = 'main') use (&$last) {
    echo "== $title\n";
    $now = [];
    $rows = $db->query("SELECT type, name, tbl_name, sql FROM $schema.sqlite_schema ORDER BY type, name");
    while ($row = $rows->fetchArray(SQLITE3_NUM)) {
        $now["$row[0] $row[1]"] = "on $row[2]: " . ($row[3] ?? 'NULL');
    }
    foreach (array_diff_assoc($now, $last) + array_diff_key($last, $now) as $object => $text) {
        echo "$object ", isset($now[$object]) ? $text : 'gone', "\n";
    }
    $last = $now;
};
$works = function (SQLite3 $db) {
    foreach (['INSERT INTO a VALUES (1, 2)', "UPDATE b SET y = 'z' || x"] as $sql) {
        @$db->exec($sql) || print $db->lastErrorMsg() . "\n";
    }
    foreach (['SELECT count(*) FROM va', 'SELECT max(m), max(n) FROM vb', 'PRAGMA integrity_check'] as $sql) {
        echo implode(' ', @$db->querySingle($sql, true) ?: [$db->lastErrorMsg()]), "\n";
    }
};
foreach (['delete', 'wal'] as $mode) {
    echo "\n#### $mode\n";
    $last = [];
    $db = new SQLite3("$dir/$mode.db");
    $db->querySingle("PRAGMA journal_mode=$mode");
    foreach ($made as $sql) {
        $run($db, $sql);
    }
    $show('made', $db);
    $run($db, 'VACUUM');
    $show('VACUUM', $db);
    $works($db);
    $run($db, "VACUUM INTO '$dir/$mode-copy.db'");
    $copy = new SQLite3("$dir/$mode-copy.db");
    $show('VACUUM INTO', $copy);
    $works($copy);
    $copy->close();
    $changes = [
        'ALTER TABLE a RENAME TO  a2',
        'ALTER TABLE a2 RENAME TO a',
        'ALTER TABLE b RENAME COLUMN y TO yy',
        'ALTER TABLE b RENAME yy TO "y"',
        'ALTER TABLE d ADD COLUMN  n INT  DEFAULT 5',
        'ALTER TABLE d DROP COLUMN kk',
        'ALTER TABLE e RENAME TO [e 2]',
        'ALTER TABLE w RENAME COLUMN b TO bb',
    ];
    foreach ($changes as $sql) {
        $run($db, $sql);
        $show($sql, $db);
        $run($db, 'VACUUM');
        $show('VACUUM', $db);
    }
    $works($db);
    $db->close();
}
