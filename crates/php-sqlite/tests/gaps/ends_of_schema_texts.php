<?php // How far the text goes that SQLite keeps of a CREATE statement: comments and blanks behind its last word, for each kind of object; and whether a VACUUM leaves them.
$made = [
    'CREATE VIEW v AS SELECT a FROM t -- c',
    'CREATE VIEW v AS SELECT a FROM t /* c */  ',
    'CREATE VIEW v AS SELECT a FROM t /* c */ ;',
    "CREATE VIEW v AS SELECT a FROM t -- c\n; SELECT 2",
    'CREATE VIEW v AS SELECT a FROM t ; -- c',
    "CREATE VIEW v AS SELECT a FROM t  \n ;",
    'CREATE VIEW v AS SELECT 1 -- c',
    'CREATE INDEX v ON t(a) -- c',
    'CREATE INDEX v ON t(a) /* c */ ;',
    'CREATE INDEX v ON t(a)  ;',
    'CREATE INDEX v ON t(a) WHERE a>1 /* c */ ; ',
    "CREATE INDEX v ON t(a) -- c\n;-- d",
    'CREATE TABLE v(a) -- c',
    'CREATE TABLE v(a) /* c */ ;',
    'CREATE TABLE v(a PRIMARY KEY) WITHOUT ROWID -- c',
    'CREATE TABLE v(a PRIMARY KEY) WITHOUT ROWID /* c */  ;',
    'CREATE TRIGGER v AFTER INSERT ON t BEGIN SELECT 1; END -- c',
    'CREATE TRIGGER v AFTER INSERT ON t BEGIN SELECT 1; END /* c */ ;',
    'CREATE VIEW v AS SELECT a FROM t /* c',
    'CREATE INDEX v ON t(a) /* c',
];
foreach ($made as $i => $sql) {
    $file = "$argv[1]/$i.db";
    $db = new SQLite3($file);
    $db->exec('CREATE TABLE t(a)');
    echo json_encode($sql), "\n";
    @$db->exec($sql) || print $db->lastErrorMsg() . "\n";
    $text = fn () => json_encode($db->querySingle("SELECT sql FROM sqlite_schema WHERE name = 'v'"));
    echo '  ', $made = $text(), "\n";
    $db->exec('VACUUM');
    echo $text() === $made ? '' : '  after VACUUM ' . $text() . "\n";
    if (str_contains($sql, ' VIEW ')) {
        echo '  column ', json_encode($db->query('SELECT * FROM v')->columnName(0)), "\n";
    }
    $db->close();
}
