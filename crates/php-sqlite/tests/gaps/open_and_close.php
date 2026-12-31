<?php // Processes that open a file, insert a row and close it, again and again, at the same time: each opening succeeds, and each row is there at the end.
[$_, $dir] = $argv;
$insert = '$errors = [];
for ($i = 0; $i < 25; $i++) try {
    $db = new PDO("sqlite:$argv[1]", null, null, [PDO::ATTR_TIMEOUT => 20]);
    $db->exec("insert into t values($argv[2], $i)");
    $db = null;
} catch (PDOException $e) {
    $errors[] = $e->getMessage();
}
echo $errors ? json_encode(array_count_values($errors)) : "no errors", "\n";';
foreach (['delete', 'wal'] as $mode) {
    $f = "$dir/$mode.db";
    $db = new PDO("sqlite:$f");
    $db->query("pragma journal_mode = $mode")->fetchAll();
    $db->exec('create table t(process, n)');
    $db = null;
    $command = [PHP_BINARY, ...array_merge(...array_map(fn($f) => ['-c', $f], array_filter([php_ini_loaded_file()]))), '-d', 'memory_limit=1G', '-r', $insert, $f];
    $running = [];
    for ($i = 0; $i < 4; $i++) $running[$i] = proc_open([...$command, $i], [1 => ['pipe', 'w'], 2 => ['redirect', 1]], $pipes[$i]);
    foreach ($running as $i => $process) {
        echo "$mode, process $i: ", stream_get_contents($pipes[$i][1]);
        proc_close($process);
    }
    $db = new PDO("sqlite:$f");
    echo $db->query('select count(*) from t')->fetchColumn(), ' rows, ', $db->query('pragma integrity_check')->fetchColumn(), "\n";
    $db = null;
}
