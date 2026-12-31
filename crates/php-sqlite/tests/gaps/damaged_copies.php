<?php // VACUUM, VACUUM INTO and INSERT INTO a SELECT * FROM b copy cells as they are: with a page of a table that is damaged they fail as in SQLite, and the file stays as it was.
[, $dir] = $argv;
const SIZE = 1024;
function make(string $file, string $table): void {
    $d = new SQLite3($file);
    $d->exec('PRAGMA page_size = ' . SIZE . "; $table; CREATE TABLE other(x); INSERT INTO other VALUES(1), (2)");
    $d->exec("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 40) INSERT INTO t SELECT i, printf('%0' || (100 + i) || 'd', i) || CASE WHEN i = 20 THEN hex(zeroblob(1700)) ELSE '' END FROM n");
    $d->close();
}
// The pages of a b-tree, the inner ones first: [page number, type].
function pages(string $bytes, int $root): array {
    $at = ($root - 1) * SIZE;
    $type = ord($bytes[$at]);
    $all = [[$root, $type]];
    if ($type == 5 || $type == 2) {
        for ($i = 0; $i < u16($bytes, $at + 3); $i++) array_push($all, ...pages($bytes, u32($bytes, $at + u16($bytes, $at + 12 + 2 * $i))));
        array_push($all, ...pages($bytes, u32($bytes, $at + 8)));
    }
    return $all;
}
function u16(string $b, int $at): int { return unpack('n', $b, $at)[1]; }
function u32(string $b, int $at): int { return unpack('N', $b, $at)[1]; }
function varint(string $b, int &$at): int {
    for ($v = 0; ; ) { $c = ord($b[$at++]); $v = $v << 7 | $c & 127; if ($c < 128) return $v; }
}
function put(string $b, int $at, string $new): string { return substr_replace($b, $new, $at, strlen($new)); }
// The cell with overflow pages: [offset of the cell, offset of its first overflow page's number]
function long_cell(string $b, array $tree, bool $has_rowid): array {
    foreach ($tree as [$page, $type]) for ($i = 0, $at = ($page - 1) * SIZE; $type != 5 && $i < u16($b, $at + 3); $i++) {
        $cell = $p = $at + u16($b, $at + ($type == 2 ? 12 : 8) + 2 * $i) + ($type == 2 ? 4 : 0);
        $size = varint($b, $p);
        if ($has_rowid) varint($b, $p);
        if ($size < 1700) continue;
        $min = intdiv((SIZE - 12) * 32, 255) - 23;
        $local = $min + ($size - $min) % (SIZE - 4);
        if ($local > ($has_rowid ? SIZE - 35 : intdiv((SIZE - 12) * 64, 255) - 23)) $local = $min;
        return [$cell, $p + $local];
    }
}
// SQLite refuses some damaged indexes, and copies others with the damage. Here the index is built again from its table.
// Either way no row is lost, and what says ok is sound after a REINDEX.
function outcome(SQLite3 $d, string $into, string $done, bool $same): string {
    if ($done != 'ok') return $done == '11 database disk image is malformed' && $same ? 'no harm done' : $done . ($same ? '' : ', FILE CHANGED');
    if (is_file($into)) $d = new SQLite3($into);
    $rows = $d->querySingle('SELECT count(*) || " " || sum(length(b)) FROM t NOT INDEXED');
    if (!@$d->exec('REINDEX')) return 'REINDEX: ' . $d->lastErrorMsg();
    $sound = $d->querySingle('PRAGMA integrity_check');
    return $rows == '40 8220' && $sound == 'ok' ? 'no harm done' : "rows $rows, $sound";
}
$tables = [
    'rowids' => 'CREATE TABLE t(a INTEGER PRIMARY KEY, b)',
    'no key' => 'CREATE TABLE t(a, b)',
    'index' => 'CREATE TABLE t(a, b); CREATE INDEX i ON t(b)',
    'without rowid' => 'CREATE TABLE t(a PRIMARY KEY, b) WITHOUT ROWID',
];
$damages = [
    'none' => fn($b, $tree) => $b,
    'type of a leaf' => fn($b, $tree) => put($b, ($tree[1][0] - 1) * SIZE, "\0"),
    'leaf of another kind' => fn($b, $tree) => put($b, ($tree[1][0] - 1) * SIZE, chr($tree[1][1] ^ 7)),
    'cell pointer behind the page' => fn($b, $tree) => put($b, ($tree[2][0] - 1) * SIZE + 10, "\xff\xf0"),
    'cell pointer to the last byte' => fn($b, $tree) => put($b, ($tree[2][0] - 1) * SIZE + 10, pack('n', SIZE - 1)),
    'number of cells' => fn($b, $tree) => put($b, ($tree[2][0] - 1) * SIZE + 3, "\xff\xff"),
    'no cells' => fn($b, $tree) => put($b, ($tree[2][0] - 1) * SIZE + 3, "\0\0"),
    'child behind the file' => fn($b, $tree) => put($b, ($tree[0][0] - 1) * SIZE + 8, pack('N', 9999)),
    'child is the root' => fn($b, $tree) => put($b, ($tree[0][0] - 1) * SIZE + 8, pack('N', $tree[0][0])),
    'size of a cell' => fn($b, $tree) => put($b, ($tree[1][0] - 1) * SIZE + u16($b, ($tree[1][0] - 1) * SIZE + 8), "\xff\x7f"),
    'chain ends' => fn($b, $tree, $long) => put($b, $long[1], pack('N', 0)),
    'chain leaves the file' => fn($b, $tree, $long) => put($b, $long[1], pack('N', 9999)),
    'chain ends later' => fn($b, $tree, $long) => put($b, (u32($b, $long[1]) - 1) * SIZE, pack('N', 0)),
    'chain leaves the file later' => fn($b, $tree, $long) => put($b, (u32($b, $long[1]) - 1) * SIZE, pack('N', 9999)),
    'chain in a loop' => fn($b, $tree, $long) => put($b, (u32($b, $long[1]) - 1) * SIZE, pack('N', u32($b, $long[1]))),
    'size of the long cell' => fn($b, $tree, $long) => put($b, $long[0], "\xff\x7f"),
];
$copies = [
    'VACUUM' => 'VACUUM',
    'VACUUM INTO' => 'VACUUM INTO \'$into\'',
    'INSERT' => 'INSERT INTO u SELECT * FROM t',
    'INSERT in a transaction' => 'BEGIN; INSERT INTO other VALUES(3); INSERT INTO u SELECT * FROM t',
];
foreach ($tables as $name => $table) {
    make("$dir/sound.db", "$table; " . preg_replace(['/TABLE t/', '/INDEX i ON t/'], ['TABLE u', 'INDEX j ON u'], $table));
    $sound = file_get_contents("$dir/sound.db");
    $d = new SQLite3("$dir/sound.db");
    $trees = ['t' => $d->querySingle("SELECT rootpage FROM sqlite_master WHERE name = 't'")];
    if ($name == 'index') $trees['i'] = $d->querySingle("SELECT rootpage FROM sqlite_master WHERE name = 'i'");
    $d->close();
    unlink("$dir/sound.db");
    foreach ($trees as $of => $root) foreach ($damages as $what => $damage) {
        $tree = pages($sound, $root);
        $bytes = $damage($sound, $tree, long_cell($sound, $tree, $tree[0][1] == 5));
        foreach ($copies as $copy => $sql) {
            // (SQLite reads the rows of the root twice then, and says so. Here the page is malformed.)
            if ("$name, $what" == 'rowids, child is the root' && str_starts_with($copy, 'INSERT')) continue;
            file_put_contents("$dir/x.db", $bytes);
            $d = new SQLite3("$dir/x.db");
            $done = @$d->exec(str_replace('$into', "$dir/into.db", $sql)) ? 'ok' : $d->lastErrorCode() . ' ' . $d->lastErrorMsg();
            if ($of == 'i' && $what != 'none' && $copy[0] == 'V') {
                echo "$name, $of, $what, $copy: ", outcome($d, "$dir/into.db", $done, file_get_contents("$dir/x.db") === $bytes), "\n";
                foreach (['x.db', 'into.db', 'x.db-journal'] as $file) if (is_file("$dir/$file")) unlink("$dir/$file");
                continue;
            }
            echo "$name, $of, $what, $copy: $done";
            if ($copy == 'INSERT') echo ', u ', @$d->querySingle('SELECT count(*) FROM u'), ', other ', $d->querySingle('SELECT count(*) FROM other');
            if (str_ends_with($copy, 'transaction')) echo @$d->exec('COMMIT') ? ', committed' : ', not committed: ' . $d->lastErrorMsg();
            $d->close();
            echo $done == 'ok' || str_ends_with($copy, 'transaction') ? '' : (file_get_contents("$dir/x.db") === $bytes ? ', file as before' : ', FILE CHANGED'), "\n";
            foreach (['x.db', 'into.db', 'x.db-journal'] as $file) if (is_file("$dir/$file")) unlink("$dir/$file");
        }
    }
}
// More damages of the index, most of which SQLite copies.
make("$dir/sound.db", $tables['index'] . '; CREATE TABLE u(a, b)');
$sound = file_get_contents("$dir/sound.db");
$d = new SQLite3("$dir/sound.db");
$tree = pages($sound, $d->querySingle("SELECT rootpage FROM sqlite_master WHERE name = 'i'"));
$d->close();
unlink("$dir/sound.db");
$leaf = ($tree[1][0] - 1) * SIZE;
for ($end = long_cell($sound, $tree, false)[1]; $next = u32($sound, (u32($sound, $end) - 1) * SIZE); ) $end = (u32($sound, $end) - 1) * SIZE;
$damages = [
    'last page of a chain behind the file' => put($sound, $end, pack('N', 9999)),
    'last page of a chain missing' => put($sound, $end, pack('N', 0)),
    'cell pointer plus the size of 16 pages' => put($sound, $leaf + 8, pack('n', u16($sound, $leaf + 8) + 16 * SIZE)),
    'entry of no bytes' => put($sound, $leaf + u16($sound, $leaf + 8), "\0"),
    'two of them' => put(put($sound, $end, pack('N', 9999)), $leaf + u16($sound, $leaf + 8), "\0"),
];
foreach ($damages as $what => $bytes) foreach (['VACUUM', "VACUUM INTO '$dir/into.db'"] as $sql) {
    file_put_contents("$dir/x.db", $bytes);
    $d = new SQLite3("$dir/x.db");
    $done = @$d->exec($sql) ? 'ok' : $d->lastErrorCode() . ' ' . $d->lastErrorMsg();
    echo "index, i, $what, ", substr($sql, 0, 11), ': ', outcome($d, "$dir/into.db", $done, file_get_contents("$dir/x.db") === $bytes), "\n";
    $d->close();
    foreach (['x.db', 'into.db', 'x.db-journal'] as $file) if (is_file("$dir/$file")) unlink("$dir/$file");
}
// The same for the index of a table without rows.
foreach (['', ' WITHOUT ROWID'] as $kind) foreach (['VACUUM', 'VACUUM INTO'] as $copy) {
    $d = new SQLite3("$dir/x.db");
    $d->exec('PRAGMA page_size = ' . SIZE . "; CREATE TABLE t(a PRIMARY KEY, b)$kind; CREATE INDEX i ON t(b)");
    $root = $d->querySingle("SELECT rootpage FROM sqlite_master WHERE name = 'i'");
    $d->close();
    file_put_contents("$dir/x.db", $bytes = put(file_get_contents("$dir/x.db"), ($root - 1) * SIZE + 3, "\xff\xff"));
    $d = new SQLite3("$dir/x.db");
    $done = @$d->exec($copy == 'VACUUM' ? $copy : "VACUUM INTO '$dir/into.db'");
    echo "no rows$kind, i, number of cells, $copy: ", $done || ($d->lastErrorCode() == 11 && file_get_contents("$dir/x.db") === $bytes) ? 'no harm done' : $d->lastErrorMsg(), "\n";
    $d->close();
    foreach (['x.db', 'into.db', 'x.db-journal'] as $file) if (is_file("$dir/$file")) unlink("$dir/$file");
}
