<?php
// A function or a collation that there is isn't replaced while a statement runs, which may use it.
$one = fn() => 'mine';
$two = fn($a, $b) => 0;
$try = function (string $what, bool $done): void { echo "  $what: ", $done ? 'done' : 'refused', "\n"; };

// Each function of a new connection to SQLite 3.46, with its numbers of arguments (-1: any).
$all = '->:2 ->>:2 abs:1 acos:1 acosh:1 asin:1 asinh:1 atan:1 atan2:2 atanh:1 avg:1 bm25:-1 ceil:1 ceiling:1 changes:0 char:-1 coalesce:-1 concat:-1 concat_ws:-1 cos:1 cosh:1 count:0/1 cume_dist:0 current_date:0 current_time:0 current_timestamp:0 date:-1 datetime:-1 degrees:1 dense_rank:0 exp:1 first_value:1 floor:1 format:-1 fts3_tokenizer:1/2 fts5:1 fts5_source_id:0 glob:2 group_concat:1/2 hex:1 highlight:-1 ifnull:2 iif:3 instr:2 json:1 json_array:-1 json_array_length:1/2 json_error_position:1 json_extract:-1 json_group_array:1 json_group_object:2 json_insert:-1 json_object:-1 json_patch:2 json_pretty:1/2 json_quote:1 json_remove:-1 json_replace:-1 json_set:-1 json_type:1/2 json_valid:1/2 jsonb:1 jsonb_array:-1 jsonb_extract:-1 jsonb_group_array:1 jsonb_group_object:2 jsonb_insert:-1 jsonb_object:-1 jsonb_patch:2 jsonb_remove:-1 jsonb_replace:-1 jsonb_set:-1 julianday:-1 lag:1/2/3 last_insert_rowid:0 last_value:1 lead:1/2/3 length:1 like:2/3 likelihood:2 likely:1 ln:1 load_extension:1/2 log:1/2 log10:1 log2:1 lower:1 ltrim:1/2 match:2 matchinfo:1/2 max:-1/1 min:-1/1 mod:2 nth_value:2 ntile:1 nullif:2 octet_length:1 offsets:1 optimize:1 percent_rank:0 pi:0 pow:2 power:2 printf:-1 quote:1 radians:1 random:0 randomblob:1 rank:0 replace:3 round:1/2 row_number:0 rtreecheck:-1 rtreedepth:1 rtreenode:2 rtrim:1/2 sign:1 sin:1 sinh:1 snippet:-1 soundex:1 sqlite_compileoption_get:1 sqlite_compileoption_used:1 sqlite_log:2 sqlite_source_id:0 sqlite_version:0 sqrt:1 strftime:-1 string_agg:2 substr:2/3 substring:2/3 subtype:1 sum:1 tan:1 tanh:1 time:-1 timediff:2 total:1 total_changes:0 trim:1/2 trunc:1 typeof:1 unhex:1/2 unicode:1 unixepoch:-1 unlikely:1 upper:1 zeroblob:1';
$d = PDO::connect('sqlite::memory:');
$d->exec('CREATE TABLE t(a); INSERT INTO t VALUES (1), (2), (3)');
$q = $d->query('SELECT a FROM t');
$q->fetch();
$n = 0;
foreach (explode(' ', $all) as $of) {
    [$name, $counts] = explode(':', $of);
    foreach (explode('/', $counts) as $count) {
        $n++;
        if ($d->createFunction($name, $one, (int)$count)) echo "  $name with $count was replaced\n";
    }
}
echo "$n functions of SQLite\n";
foreach ([['upper', 2], ['UPPER', 1], ['max', 3], ['like', -1], ['regexp', 2], ['coalesce', 1], ['date', 1], ['now', 0], ['uuid4', 0], ['new', 1]] as [$name, $count]) $try("$name with $count", $d->createFunction($name, $one, $count));
foreach (['nocase', 'BINARY', 'RTrim', 'fresh'] as $name) $try("collation $name", $d->createCollation($name, $two));
echo json_encode([$d->errorInfo(), $q->fetchAll(PDO::FETCH_COLUMN)]), "\n";
$q = null;
$try('afterwards upper with 1', $d->createFunction('upper', $one, 1));
$try('afterwards collation nocase', $d->createCollation('nocase', fn($a, $b) => strcmp($b, $a)));
echo json_encode($d->query("SELECT upper('a'), 'a' < 'b' COLLATE NOCASE")->fetch(PDO::FETCH_NUM)), "\n";

echo "functions of one's own\n";
foreach (["SELECT mine(a) FROM t", "SELECT 1", "SELECT a FROM t WHERE a > 5", "UPDATE t SET a = a RETURNING a", "INSERT INTO t VALUES (4)", "PRAGMA user_version", "SELECT a FROM t ORDER BY a DESC", "EXPLAIN SELECT 1"] as $sql) {
    $d = PDO::connect('sqlite::memory:');
    $d->exec('CREATE TABLE t(a); INSERT INTO t VALUES (1), (2)');
    $d->createFunction('mine', $one, 1);
    $d->createAggregate('all_of', fn() => 1, fn() => 2, 1);
    $d->createCollation('back', $two);
    $q = $d->query($sql);
    $row = $q->fetch(PDO::FETCH_NUM);
    echo "$sql\n";
    foreach (['mine' => 1, 'Mine' => 2, 'all_of' => 1, 'other' => 1] as $name => $count) $try("$name with $count", $d->createFunction($name, fn() => 'other', $count));
    $try('all_of, an aggregate', $d->createAggregate('all_of', fn() => 1, fn() => 3, 1));
    $try('collation back', $d->createCollation('back', $two));
    $d->exec('PRAGMA case_sensitive_like = 1');
    if (str_contains($sql, 'mine')) echo '  ', json_encode($q->fetch(PDO::FETCH_NUM)), "\n";
    $q = null;
    echo '  ', json_encode($d->query("SELECT mine(1), 'a' LIKE 'A'")->fetch(PDO::FETCH_NUM)), "\n";
}

echo "SQLite3\n";
$s = new SQLite3(':memory:');
$s->createFunction('mine', $one, 1);
$q = $s->query('SELECT 1 UNION ALL SELECT 2');
$q->fetchArray();
foreach (['mine' => 1, 'upper' => 1, 'fresh' => 1] as $name => $count) {
    $try("$name with $count", $s->createFunction($name, $one, $count));
    echo '  ', $s->lastErrorCode(), ' ', $s->lastErrorMsg(), "\n";
}
$try('aggregate sum', $s->createAggregate('sum', fn() => 1, fn() => 2, 1));
$try('collation nocase', $s->createCollation('nocase', $two));
echo '  ', $s->lastErrorCode(), ' ', $s->lastErrorMsg(), "\n";
$s->enableExceptions(true);
$try('mine with 1, with exceptions', $s->createFunction('mine', $one, 1));
$q = null;
$try('mine with 1, afterwards', $s->createFunction('mine', $one, 1));
$q = $s->query('SELECT 1 UNION ALL SELECT 2');
$q->fetchArray();
$q->reset();
$try('mine with 1, after reset()', $s->createFunction('mine', $one, 1));

echo "a function for any number hides SQLite's\n";
$d = PDO::connect('sqlite::memory:');
$d->createFunction('upper', $one, -1);
$q = $d->query('SELECT 1');
foreach ([['upper', -1], ['upper', 1], ['lower', 1], ['upper', 1]] as [$name, $count]) $try("$name with $count", $d->createFunction($name, $one, $count));

echo "which statements run\n";
foreach (['PRAGMA table_info(t)', 'PRAGMA database_list', 'PRAGMA user_version = 3', 'EXPLAIN SELECT a FROM t', 'EXPLAIN QUERY PLAN SELECT a FROM t', 'VALUES (1), (2)', 'SELECT count(*) FROM t', 'SELECT * FROM v', 'DELETE FROM t WHERE b = 1 RETURNING a', 'DELETE FROM t WHERE a = 5 RETURNING a', 'SELECT a COLLATE back FROM t ORDER BY 1 COLLATE back', 'SELECT DISTINCT a COLLATE back FROM t', 'CREATE TABLE u(a)'] as $sql) {
    $d = PDO::connect('sqlite::memory:');
    $d->exec("CREATE TABLE t(a, b); INSERT INTO t VALUES ('a', 1), ('b', 2); CREATE VIEW v AS SELECT a FROM t");
    $d->createFunction('mine', $one, 1);
    $d->createCollation('back', fn($a, $b) => $b <=> $a);
    $q = $d->query($sql);
    $did = [];
    foreach ([fn() => $q->fetch(), fn() => $q->fetchAll(), fn() => $q->execute() && $q->fetch(), fn() => $q->closeCursor()] as $then) {
        $then();
        $did[] = $d->createFunction('mine', $one, 1) ? 'done' : 'refused';
        if (str_starts_with($sql, 'CREATE')) break;
    }
    echo '  ', implode(', ', $did), "  $sql\n";
}
