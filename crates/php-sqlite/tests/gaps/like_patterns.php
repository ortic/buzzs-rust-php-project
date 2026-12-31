<?php
// LIKE and GLOB: what they match, whatever the pattern and the text are.
require __DIR__ . '/ask.php';
$db = PDO::connect('sqlite::memory:');
$db->exec('CREATE TABLE t(id INTEGER PRIMARY KEY, x)');

echo "-- each pattern with each text: a line for a pattern, a digit for a text\n";
$texts = ['', 'a', 'A', 'b', 'aa', 'ab', 'Ab', 'aab', 'abab', 'abcabd', 'xabcabdx', '%', '_', 'a%b', 'a_b', 'a\\b', '100%', "ab\0cd", "\0ab", 'é', 'É', 'aéb', "a\xe9b", "\xe9", "\xff\xfe",
    "\x80a", "a\u{1f600}b", "\u{F00E9}", "k", "K", "\u{212a}", "@", "`", "[", "{", "a]b", "a-b", "a^b", str_repeat('ab', 40), str_repeat('x', 70) . 'aBc', 'aBc' . str_repeat('x', 70), 12, 1.5, -7, null];
$patterns = ['', '%', '%%', '%%%', '_', '__', '%_', '_%', '%_%', '_%_', '%__%', 'a', 'A', 'a%', '%a', '%a%', '%A%', '%b', '%ab', '%AB%', '%ab%ab%', '%ab%%ab', '%ab_', '%a_b%', '%a%_b%', '%abd%', '%abd', 'a%b', '%c%', '%ab%c', '%z%', '%z',
    '%é%', '%É%', '%é', 'a_b', "%\xe9%", "%\xe9", "_\xe9_", "%\x80%", "%\u{1f600}%", "%\u{F00E9}%", '%k%', '%K%', "%\u{212a}%", '%@%', '%`%', '%[%', '%{%', '%]%', '%-%', "a%\0b", "\0", "%b\0", '%aBc%', '%aBc', 'abc%', '%xa%', '1%', '%5', '%.%', '-%', '\\%', '%\\%', '%\\', '%\\%%', '%\\_%', '\\a%', '%\\ab%', '%\\\\%'];
$s = $db->prepare('INSERT INTO t(x) VALUES (?)');
foreach ($texts as $x) {
    $s->bindValue(1, $x, is_null($x) ? PDO::PARAM_NULL : (is_int($x) ? PDO::PARAM_INT : PDO::PARAM_STR));
    $s->execute();
}
$line = function (string $sql, array $values, string $end = '') use ($db): string {
    try {
        $s = $db->prepare($sql);
        $s->execute($values);
        return implode('', array_map(fn($r) => $r[0] ?? 'n', $s->fetchAll(PDO::FETCH_NUM))) . $end;
    } catch (PDOException $e) {
        return $e->getMessage() . $end;
    }
};
$name = fn(string $p): string => preg_match('/^[ -~]*$/D', $p) ? "'$p'" : "x'" . bin2hex($p) . "'";
foreach ($patterns as $p) {
    $g = strtr($p, ['%' => '*', '_' => '?']);
    echo $name($p), "\n  ", $line('SELECT x LIKE ? FROM t', [$p]), "\n  ", $line('SELECT x LIKE ? ESCAPE \'\\\' FROM t', [$p]), "\n  ", $line('SELECT x GLOB ? FROM t', [$g]), "\n";
}

echo "-- GLOB with a set\n";
foreach (['[a]', '[ab]*', '*[b]', '*[^a]', '*[a-c]*', '*[^a-c]*', '*[]]*', '*[]-]*', '[^]]*', '*[a-]*', '*[-a]*', '[a', '*[a', '*[^', '[', '*[', '*[]', '[]', '*[é]*', "*[\xe9]*", "*[\x80-\xff]*", '*[k-l]*', '*[[]*', '*[*]*', '*[?]*', 'a[?]b', '?[?]?', '[a][b]', '*[a]*[b]*', '*[b-a]*'] as $p) {
    echo $name($p), '  ', $line('SELECT x GLOB ? FROM t', [$p]), "\n";
}

echo "-- the escape character\n";
foreach (['%', '_', 'a', 'A', 'é', "\xe9", '', 'ab', "\0", "a\0", "\0a", null, 1, 12, '!'] as $e) {
    $what = $e === null ? 'NULL' : (is_int($e) ? $e : $name($e));
    foreach (['%a%', 'a%', '%%b', '_a', '__b', '%_b', 'aab', '%aab%', 'AAb', '%é%', 'é%', '1%', '%1%', '%11%', '!%%', '%!%%', '%!', '!', '%!!%'] as $p) {
        echo "$what ", $name($p), '  ', $line('SELECT x LIKE ? ESCAPE ? FROM t', [$p, $e]), "\n";
    }
}

// Not a blob for a text: Debian's SQLite is built to match none (LIKE_DOESNT_MATCH_BLOBS), SQLite's own default and ours is to read it as a text.
echo "-- a number and NULL on either side\n";
ask($db, "SELECT NULL LIKE 'a' ESCAPE 'ab'", "SELECT 'a' LIKE NULL ESCAPE ''", "SELECT NULL LIKE 'a' ESCAPE NULL", "SELECT NULL LIKE 'a' ESCAPE '!'",
    "SELECT 12 LIKE '1%', 12 LIKE 12, 1.5 LIKE '%.%', 1e100 LIKE '%e+%', -0.0 LIKE '0.0', 9223372036854775807 LIKE '%7', 12 GLOB '1?', '12' GLOB 12, 1 LIKE 1.0", 'SELECT NULL LIKE NULL, NULL LIKE 1, 1 LIKE NULL, NULL GLOB NULL, NULL GLOB 1, 1 GLOB NULL, NOT (NULL LIKE 1)',
    "SELECT 'a' LIKE 'a' ESCAPE NULL", "SELECT like('A%', 'abc'), like('A!%', 'a%', '!'), glob('a*', 'abc'), like(NULL, 1)", "SELECT 'abc' NOT LIKE 'A%', 'abc' NOT GLOB 'A*'", "SELECT like('a')", "SELECT glob('a', 'b', 'c')", "SELECT like(1, 2, 3, 4)", 'SELECT count(*) FROM t WHERE x LIKE x', 'SELECT count(*) FROM t WHERE x GLOB x');

echo "-- the longest pattern\n";
foreach ([49999, 50000, 50001] as $n) {
    foreach (['a', '%', '_'] as $c) {
        $p = str_repeat($c, $n - 1) . 'b';
        $same = str_repeat('a', $n - 1) . 'B';
        echo $n, $c, ' ', implode(' | ', [$line('SELECT ? LIKE ?', [$same, $p]), $line("SELECT ? LIKE ? ESCAPE '!'", [$same, $p]), $line('SELECT ? GLOB ?', [$same, strtr($p, '%_', '*?')]), $line('SELECT ? LIKE ?', ['b', $p]), $line('SELECT ? LIKE ?', [null, $p])]), "\n";
    }
}
echo $line('SELECT ? LIKE ?', ['x', 'x' . "\0" . str_repeat('a', 50000)]), "\n", $line('SELECT ? LIKE ?', ['x', 'x' . "\0" . str_repeat('a', 49998)]), "\n";
echo $line('SELECT ? LIKE ?', [str_repeat('a', 3000), str_repeat('%a', 400) . '%b']), $line('SELECT ? LIKE ?', [str_repeat('ab', 3000), str_repeat('%a_', 400) . 'c%']), "\n";

echo "-- random patterns: 100 of them a line, four a digit\n";
mt_srand(20261231);
$pick = fn(array $of) => $of[mt_rand(0, count($of) - 1)];
$alphabets = ['ab' => ['a', 'b', 'A', 'B'], 'abc' => ['a', 'b', 'c', 'd', 'C', ' '], 'marks' => ['a', 'A', '%', '_', '!', '*', '?'], 'edges' => ['@', '`', '[', '{', 'Z', 'z', ']', '^', '-', '0'], 'letters of more bytes' => ['a', 'é', 'É', '€', "\u{1f600}", 'b'], 'bytes' => ['a', "\xe9", "\x80", "\xc3", "\xff", 'B', "\u{F00E9}"], 'zero' => ['a', 'b', "\0"]];
$draw = function (array $letters, int $n) use ($pick): string {
    for ($s = ''; $n > 0; $n--) $s .= $pick($letters);
    return $s;
};
/** A pattern that goes with $text, or nearly. */
$around = function (string $text, array $letters, bool $glob) use ($pick): string {
    for ($p = '', $i = 0; $i < strlen($text); $i++) {
        $c = $text[$i];
        switch (mt_rand(0, 9)) {
            case 0: $p .= '%'; $i += mt_rand(0, 9); break;
            case 1: $p .= '_'; break;
            case 2: $p .= '%' . $c; break;
            case 3: $p .= $glob ? "[$c]" : (mt_rand(0, 1) ? strtoupper($c) : strtolower($c)); break;
            case 4: $p .= mt_rand(0, 9) ? $c : $pick($letters); break;
            case 5: $p .= !$glob && mt_rand(0, 1) ? '!' . $c : $c; break;
            default: $p .= $c;
        }
    }
    return $p . $pick(['', '', '%', '%%', '_', '!']);
};
foreach ($alphabets as $what => $letters) {
    foreach (['LIKE' => 'SELECT ? LIKE ?', 'ESCAPE' => "SELECT ? LIKE ? ESCAPE '!'", 'GLOB' => 'SELECT ? GLOB ?'] as $how => $sql) {
        $s = $db->prepare($sql);
        for ($n = 0, $bits = '', $k = 0; $k < 400; $k++) {
            $text = $draw($letters, mt_rand(0, 3) ? mt_rand(0, 12) : mt_rand(50, 90));
            $glob = $how === 'GLOB';
            $p = mt_rand(0, 3) ? $around($text, $letters, $glob) : $draw([...$letters, '%', '%', '_', $glob ? '[' : '!'], mt_rand(0, 8));
            $s->execute([$text, $glob ? strtr($p, ['%' => '*', '_' => '?']) : $p]);
            $bits .= $got = $s->fetchColumn();
            $n += $got;
        }
        echo "$what $how $n\n";
        foreach (str_split($bits, 100) as $part) echo '  ', implode('', array_map(fn($b) => dechex(bindec($b)), str_split($part, 4))), "\n";
    }
}

$s = null;
echo "-- PRAGMA case_sensitive_like\n";
foreach ([1, 0] as $on) {
    $db->exec("PRAGMA case_sensitive_like = $on");
    foreach (['a', 'A', '%a%', '%A%', '%aBc%', '%abc', '_b', '%é%', '%É%', "%\xe9%", '%\\%%'] as $p) {
        echo "$on ", $name($p), '  ', $line('SELECT x LIKE ? FROM t', [$p]), ' ', $line("SELECT x LIKE ? ESCAPE '\\' FROM t", [$p]), ' ', $line('SELECT x GLOB ? FROM t', [strtr($p, '%_', '*?')]), "\n";
    }
}

echo "-- functions of one's own with these names\n";
$say = fn(string $f): Closure => fn(mixed ...$a): string => $f . '(' . implode(',', array_map('show', $a)) . ')';
$db->createFunction('like', $say('like2'), 2);
ask($db, $two = "SELECT 'a' LIKE 'A', 'a' LIKE 'A' ESCAPE '!', 'a' GLOB 'A', like('p', 't'), x'ff' LIKE 'é', NULL LIKE 1");
$db->createFunction('like', $say('like3'), 3);
$db->createFunction('glob', $say('glob'), 2);
ask($db, $two, "SELECT count(*) FROM t WHERE x LIKE 'a%'");
$db->exec('PRAGMA case_sensitive_like = 1');
ask($db, $two);
$other = PDO::connect('sqlite::memory:');
ask($other, $two);
