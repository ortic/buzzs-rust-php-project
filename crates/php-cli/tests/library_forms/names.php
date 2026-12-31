<?php
// $matches with the names of groups: each match has them as its keys, whatever is done to an earlier array.
function dump(string $what, mixed $m): void { echo $what, ' ', json_encode($m, JSON_INVALID_UTF8_SUBSTITUTE | JSON_UNESCAPED_UNICODE), "\n"; }
$re = '/(?<year>\d{4})-(?<month>\d\d)(-(?<day>\d\d))?(?<rest>x)?/';
foreach (['2026-12-31', '2026-12', '2026-12x', 'none', '1999-01-02 2000-03'] as $s) {
    foreach ([0, PREG_OFFSET_CAPTURE, PREG_UNMATCHED_AS_NULL, PREG_OFFSET_CAPTURE | PREG_UNMATCHED_AS_NULL] as $f) {
        preg_match($re, $s, $m, $f); dump("one $f", $m);
        foreach ([PREG_PATTERN_ORDER, PREG_SET_ORDER] as $o) { preg_match_all($re, $s, $m, $f | $o); dump("all $f $o", $m); }
        echo preg_replace_callback($re, function ($m) { return '<' . implode(',', array_keys($m)) . '>'; }, $s, -1, $n, $f), " $n\n";
    }
}
// A key that is changed is a string of its own.
preg_match($re, '2026-12-31', $m);
foreach ($m as $k => $v) { $k .= '!'; $k[0] = 'Q'; $keys[] = $k; }
$first = array_keys($m)[1]; $first[0] = 'Z'; $first .= $first;
unset($m['year']); $m['month'] = [1]; $m['year'] = 'late';
dump('changed', [$keys, $first, $m]);
preg_match($re, '2027-01-02', $n); dump('again', $n);
$both = $m + $n; ksort($both); dump('both', array_keys($both));
// (?J): the group that matched wins, and the place of its name is the first one's.
foreach (['a1', 'b2', 'c'] as $s) {
    preg_match('/(?J)(?:a(?<n>\d)|b(?<n>\d)|(?<other>c))/', $s, $m); dump("J $s", $m);
    preg_match_all('/(?J)(?:a(?<n>\d)|b(?<n>\d)|(?<other>c))/', "$s a7 b8", $m, PREG_SET_ORDER); dump("J all", $m);
    preg_match_all('/(?J)(?:a(?<n>\d)|b(?<n>\d)|(?<other>c))/', "$s a7 b8", $m); dump("J all", $m);
}
// With a mark, with names beyond ASCII, with a name an array has in another case.
preg_match('/(?<w>a)(*MARK:here)b/', 'ab', $m); dump('mark', $m);
preg_match_all('/(?<w>a)(*MARK:here)b|(?<v>c)/', 'abcab', $m); dump('mark all', $m);
preg_match('/(?<größe>\d+)(?<W>ü)?/u', 'xx 12ü', $m); dump('utf', $m); var_dump(isset($m['größe'], $m['W']), preg_match('/^\w+$/u', array_keys($m)[1]));
preg_match('/(?<w>.)(?<W>.)/s', "\xff\xfe", $m); var_dump(array_map('bin2hex', $m));
echo preg_replace_callback_array(['/(?<a>x)/' => fn($m) => "[$m[a]]", '/(?<b>y)(?<a>z)?/' => fn($m) => count($m) . $m['b']], 'xyzy'), "\n";
// The names outlive the pattern: more patterns than the cache holds, then the array.
preg_match('/(?<kept>k)(?<also>l)/', 'kl', $kept);
for ($i = 0; $i < 4200; $i++) preg_match("/(?<n$i>$i)/", (string) $i, $m);
dump('kept', [$kept, $m]); preg_match('/(?<kept>k)(?<also>l)/', 'kl', $m); var_dump($m === $kept);
