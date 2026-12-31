<?php
// Statements that are prepared once and run again and again: nothing of one run
// may reach the next, whatever happened between them.
require __DIR__ . '/ask.php';
chdir($argv[1]);
$d = new PDO('sqlite:t.db');
$other = new PDO('sqlite:t.db', null, null, [PDO::ATTR_TIMEOUT => 0]);
mt_srand(7);
$model = [];

function told(PDOException $e): string
{
    return $e->errorInfo[1] . ' ' . $e->errorInfo[2];
}

// Runs a prepared statement; what was refused is counted by its message.
function run(PDOStatement $s, array $values): bool
{
    global $refused;
    try {
        $s->execute($values);
        return true;
    } catch (PDOException $e) {
        $refused[told($e)] = ($refused[told($e)] ?? 0) + 1;
        return false;
    }
}

function look(string $what): void
{
    global $d, $model, $refused;
    ksort($model);
    $rows = [];
    foreach ($d->query('SELECT id, a, b, c FROM t NOT INDEXED ORDER BY id', PDO::FETCH_NUM) as [$id, $a, $b, $c]) {
        $rows[$id] = [$a, $b, $c];
    }
    $byIndex = $d->query('SELECT count(*), sum(a) FROM t INDEXED BY ta WHERE a > -1')->fetch(PDO::FETCH_NUM);
    $check = $d->query('PRAGMA integrity_check')->fetchAll(PDO::FETCH_COLUMN);
    ksort($refused);
    echo $what, ': ', count($rows), ' rows, ', $rows === $model ? 'as expected' : 'OTHERS THAN EXPECTED', ', by the index ', implode(' ', $byIndex), ', ', implode(' / ', $check), "\n";
    foreach ($refused as $message => $times) {
        echo "  $times x $message\n";
    }
    $refused = [];
}

$d->exec("CREATE TABLE t(id INTEGER PRIMARY KEY, a INT CHECK (a >= 0), b TEXT UNIQUE, c);
    CREATE INDEX ta ON t(a);
    CREATE INDEX tb ON t(c, a);
    CREATE TRIGGER t1 BEFORE INSERT ON t WHEN new.c = 'abort' BEGIN SELECT RAISE(ABORT, 'aborted'); END;
    CREATE TRIGGER t2 BEFORE INSERT ON t WHEN new.c = 'fail' BEGIN SELECT RAISE(FAIL, 'failed'); END;
    CREATE TRIGGER t3 BEFORE INSERT ON t WHEN new.c = 'rollback' BEGIN SELECT RAISE(ROLLBACK, 'rolled back'); END");
$refused = [];
$insert = $d->prepare('INSERT INTO t VALUES (?, ?, ?, ?)');
$update = $d->prepare('UPDATE t SET a = ?, b = ? WHERE id = ?');
$delete = $d->prepare('DELETE FROM t WHERE id = ?');
$replace = $d->prepare('REPLACE INTO t VALUES (?, ?, ?, ?)');

function insert(int $id, int $a, string $b, string $c): void
{
    global $insert, $model;
    if (run($insert, [$id, $a, $b, $c])) {
        $model[$id] = [$a, $b, $c];
    }
}

function change(int $n, bool $refusals = true): void
{
    global $update, $delete, $replace, $model;
    for ($i = 0; $i < $n; $i++) {
        $id = mt_rand(1, 900);
        $a = mt_rand($refusals ? -20 : 0, 500);
        $b = 'text ' . mt_rand(1, $refusals ? 1500 : 90000000);
        switch (mt_rand(0, 5)) {
            case 0: case 1: case 2:
                insert($id, $a, $b, str_repeat('x', mt_rand(0, 40) ** 2));
                break;
            case 3:
                if (run($update, [$a, $b, $id]) && isset($model[$id])) {
                    $model[$id] = [$a, $b, $model[$id][2]];
                }
                break;
            case 4:
                if (run($delete, [$id])) {
                    unset($model[$id]);
                }
                break;
            case 5:
                if (run($replace, [$id, $a, $b, 'r'])) {
                    $model = array_filter($model, fn ($row) => $row[1] !== $b);
                    $model[$id] = [$a, $b, 'r'];
                }
        }
    }
}

$d->exec('BEGIN');
change(1200);
look('one transaction');
$d->exec('COMMIT');
look('committed');

$before = $model;
$d->exec('BEGIN');
change(300);
$d->exec('ROLLBACK');
$model = $before;
look('rolled back');
change(60);
look('each on its own');

$d->exec('BEGIN');
foreach (range(1, 12) as $i) {
    $before = $model;
    $d->exec('SAVEPOINT s');
    change(40);
    if ($i % 3) {
        $d->exec('ROLLBACK TO s');
        $model = $before;
        change(5);
    }
    $d->exec('RELEASE s');
}
look('savepoints');
foreach (['abort', 'fail'] as $c) {
    insert(1000, 1, 'new', $c);
    change(20);
}
look('refused by triggers');
$d->exec('COMMIT');
$before = $model;
$d->exec('BEGIN');
change(20);
insert(1000, 1, 'new', 'rollback');
$model = $before;
var_dump($d->inTransaction());
try {
    $d->exec('ROLLBACK');
} catch (PDOException $e) {
    echo told($e), "\n";
}
look('rolled back by a trigger');

// A query that isn't at its end reads the rows that are changed.
$d->exec('BEGIN');
$read = $d->prepare('SELECT id FROM t WHERE a >= ? ORDER BY a');
$read->execute([100]);
for ($seen = 0; $seen < 50 && $read->fetchColumn() !== false; $seen++) {
    change(3);
}
$read->closeCursor();
echo $seen, " read\n";
look('beside a query');
$d->exec('COMMIT');

// The indexes get other pages, and the pages other uses.
foreach (['DROP INDEX tb', 'CREATE TABLE u AS SELECT * FROM t', 'CREATE INDEX tb ON t(c)', 'DROP TABLE u', 'VACUUM', 'REINDEX', 'DROP INDEX tb; CREATE INDEX tb ON t(a, c)'] as $sql) {
    $d->exec($sql);
    change(30);
    look($sql);
}

// Another connection writes between two runs.
$model2 = $other->prepare('INSERT INTO t VALUES (?, ?, ?, ?)');
foreach (range(1, 40) as $i) {
    $model2->execute([2000 + $i, $i, "other $i", str_repeat('o', $i * 50)]);
    $model[2000 + $i] = [$i, "other $i", str_repeat('o', $i * 50)];
    change(3);
}
look('beside another connection');
foreach (['WAL', 'DELETE'] as $mode) {
    $other = $model2 = null;
    echo $d->query("PRAGMA journal_mode = $mode")->fetchColumn(), "\n";
    $other = new PDO('sqlite:t.db');
    $model2 = $other->prepare('UPDATE t SET a = a + 1 WHERE id = ?');
    foreach (range(1, 40) as $i) {
        $model2->execute([2000 + $i]);
        if (isset($model[2000 + $i])) {
            $model[2000 + $i][0]++;
        }
        change(3);
        if ($i % 10 == 0 && $mode === 'WAL') {
            $other->query('PRAGMA wal_checkpoint(TRUNCATE)')->fetchAll();
        }
    }
    look("beside another connection, $mode");
}
$other = $model2 = null;

// Another process does.
foreach (['WAL', 'DELETE'] as $mode) {
    $d->query("PRAGMA journal_mode = $mode")->fetchAll();
    foreach (range(1, 8) as $i) {
        process('t.db', "UPDATE t SET a = a + 1, c = c || 'p' WHERE id > 2000", $i % 3 ? 'SELECT 1' : 'PRAGMA wal_checkpoint(TRUNCATE)');
        foreach ($model as $id => $row) {
            if ($id > 2000) {
                $model[$id] = [$row[0] + 1, $row[1], $row[2] . 'p'];
            }
        }
        change(4);
    }
    look("beside another process, $mode");
}
