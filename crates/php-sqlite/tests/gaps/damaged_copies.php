<?php // VACUUM, VACUUM INTO and INSERT INTO a SELECT * FROM b copy cells as they are: with a page that is damaged they fail as in SQLite, and the file stays as it was.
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
            file_put_contents("$dir/x.db", $bytes);
            $d = new SQLite3("$dir/x.db");
            $done = @$d->exec(str_replace('$into', "$dir/into.db", $sql)) ? 'ok' : $d->lastErrorCode() . ' ' . $d->lastErrorMsg();
            echo "$name, $of, $what, $copy: $done";
            if (str_starts_with($copy, 'INSERT')) echo ', u ', @$d->querySingle('SELECT count(*) FROM u'), ', other ', $d->querySingle('SELECT count(*) FROM other');
            if (str_ends_with($copy, 'transaction')) echo @$d->exec('COMMIT') ? ', committed' : ', not committed: ' . $d->lastErrorMsg();
            $d->close();
            echo $done == 'ok' || str_ends_with($copy, 'transaction') ? '' : (file_get_contents("$dir/x.db") === $bytes ? ', file as before' : ', FILE CHANGED'), "\n";
            foreach (['x.db', 'into.db', 'x.db-journal'] as $file) if (is_file("$dir/$file")) unlink("$dir/$file");
        }
    }
}
