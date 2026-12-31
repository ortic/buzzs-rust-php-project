<?php // PRAGMA schema_version = N is a write: it is in the file and in its transaction, waits for its lock, and every connection reads the schema again.
require __DIR__ . '/ask.php';
$open = fn (string $name) => new PDO("sqlite:$argv[1]/$name", options: [PDO::ATTR_TIMEOUT => 0]);
$names = fn (string $what) => print("-- $what\n");
foreach (['delete', 'wal'] as $mode) {
    $names("journal_mode = $mode: one connection, then another");
    [$a, $b] = [$open("$mode.db"), $open("$mode.db")];
    ask($a, "pragma journal_mode = $mode", 'create table t(a)', 'insert into t values(1)');
    ask($b, 'pragma schema_version', 'select * from t');
    ask($a, 'pragma schema_version = 100', 'pragma schema_version', 'select changes(), total_changes()');
    ask($b, 'pragma schema_version', 'select * from t', 'select * from pragma_schema_version');
    if ($mode === 'delete') echo 'in the header: ', unpack('N', file_get_contents("$argv[1]/$mode.db", false, null, 40, 4))[1], "\n";
    $names('beside a writer');
    ask($b, 'begin immediate');
    ask($a, 'pragma schema_version = 200', 'pragma schema_version');
    ask($b, 'rollback', 'pragma schema_version');
    $names('in a transaction');
    ask($a, 'begin', 'pragma schema_version = 300', 'pragma schema_version');
    ask($b, 'pragma schema_version', 'begin immediate');
    ask($a, 'rollback', 'pragma schema_version', 'begin', 'insert into t values(2)', 'savepoint s', 'pragma schema_version = 400', 'create table u(a)', 'pragma schema_version', 'rollback to s', 'pragma schema_version', 'select * from t', 'commit');
    ask($b, 'pragma schema_version', 'select * from t');
    ask($a, 'begin', 'pragma schema_version = 500', 'create table u(a)', 'insert into u values(7)', 'commit', 'pragma schema_version');
    ask($b, 'select * from u', 'pragma schema_version');
    $names('the number that the others know, for a schema of its own');
    ask($a, 'begin', 'create table y(a)', 'pragma schema_version = ' . $a->query('pragma schema_version')->fetchColumn(), 'select * from y', 'insert into y values(1)', 'select * from y', 'rollback', 'select * from y', 'pragma schema_version');
    $names('the values it takes');
    foreach (['-1', '0', '2147483647', '2147483648', '4294967296', "'7'", '"8"', 'abc', '1.9', '+5', '0x10', 'on'] as $v) ask($a, "pragma schema_version = $v", 'pragma schema_version');
    ask($a, 'pragma main.schema_version(660)');
    ask($b, 'pragma main.schema_version', 'create table w(a)', 'pragma schema_version');
    ask($a, 'select * from w');
    $names('an attached file, and temp');
    $a->exec("attach '$argv[1]/$mode-o.db' as o");
    ask($a, 'create table o.v(a)', 'pragma o.schema_version = 77', 'pragma o.schema_version', 'pragma schema_version', 'select * from o.v');
    ask($c = $open("$mode-o.db"), 'pragma schema_version', 'begin immediate');
    ask($a, 'pragma o.schema_version = 78', 'pragma schema_version = 670', 'create temp table x(a)', 'pragma temp.schema_version = 88', 'pragma temp.schema_version', 'select * from x');
    $c = null;
    $names('query_only, and VACUUM');
    ask($a, 'detach o', 'pragma query_only = 1', 'pragma schema_version = 99', 'pragma query_only = 0', 'pragma schema_version', 'vacuum', 'pragma schema_version', 'pragma integrity_check');
    $names('a statement that is prepared already');
    $s = $a->prepare('select * from t');
    foreach ([600, 600, 601] as $v) {
        $a->exec("pragma schema_version = $v");
        $s->execute();
        echo show($s->fetchAll(PDO::FETCH_NUM)), "\n";
    }
    $names('beside a query that isn\'t at its end');
    $s->execute();
    echo show($s->fetch(PDO::FETCH_NUM)), "\n";
    ask($a, 'pragma schema_version = 700', 'pragma schema_version');
    echo show($s->fetchAll(PDO::FETCH_NUM)), "\n";
    $s = null;
    $names('the text of a table changed by hand, as SQLite\'s documentation of ALTER TABLE has it');
    ask($b, 'select * from t');
    ask($a, 'begin', 'pragma writable_schema = on', "update sqlite_schema set sql = 'CREATE TABLE t(a, b DEFAULT 5)' where name = 't'", 'pragma schema_version = 701', 'pragma writable_schema = off', 'commit', 'select * from t', 'pragma integrity_check');
    ask($b, 'select * from t', 'insert into t values(3, 4)', 'pragma schema_version');
}
