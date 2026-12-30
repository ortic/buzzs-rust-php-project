<?php
// $list[...] of the doubly linked lists: every form, on every index, of the
// classes themselves and of children that declare the methods behind it.
set_error_handler(function ($n, $m) { echo "<$m> "; return true; });
class D { public $x = 1; function __construct(public $n) { } function __destruct() { echo "~$this->n"; foreach (debug_backtrace() as $f) if (!str_starts_with($f['function'], '{')) echo ' ', $f['class'] ?? '', $f['type'] ?? '', $f['function'], '(', implode(', ', array_map('get_debug_type', $f['args'] ?? [])), ')'; echo '; '; } }
class Get extends SplQueue { function offsetGet($i): mixed { echo "get($i) "; return parent::offsetGet($i); } }
class Set extends SplStack { function offsetSet($i, $v): void { echo 'set(', json_encode($i), ') '; parent::offsetSet($i, $v); } }
class Has extends SplDoublyLinkedList { function offsetExists($i): bool { echo "has($i) "; return $i == 1 || parent::offsetExists($i); } function offsetUnset($i): void { echo "unset($i) "; if ($i) parent::offsetUnset($i); } function count(): int { return 42; } }
class Push extends SplQueue { function push(mixed $v): void { echo 'push '; parent::push($v); } function isEmpty(): bool { return true; } }
class Plain extends SplStack { public $p = 1; }
function show($l) { $o = []; foreach (clone $l as $k => $v) $o[] = $k . '=' . ($v instanceof D ? "D$v->n" : json_encode($v)); return '[' . implode(' ', $o) . '] ' . count($l); }
function on($name, $f, $l) { echo "$name: "; try { $r = $f($l); echo $r instanceof D ? "D$r->n" : json_encode($r), ' '; } catch (Throwable $e) { echo get_class($e), ' ', $e->getMessage(), ' ', preg_replace('/^\{closure.*/', '{closure}', $e->getTrace()[0]['function'] ?? ''), ' '; $e = null; } echo show($l), "\n"; }
$keys = [0, 1, 2, 3, -1, PHP_INT_MAX, '0', '1', '01', 'x', '', 1.7, true, false, null, [], new ArrayObject];
$name = fn($k) => is_object($k) ? 'object' : json_encode($k);
foreach (['SplDoublyLinkedList', 'SplQueue', 'SplStack', 'Get', 'Set', 'Has', 'Push', 'Plain'] as $class) {
    echo "## $class\n";
    foreach ($keys as $k) foreach ([
        '[] read' => fn($l) => $l[$k], '[] ??' => fn($l) => $l[$k] ?? 'none', 'isset' => fn($l) => isset($l[$k]), 'empty' => fn($l) => empty($l[$k]),
        '[] =' => fn($l) => $l[$k] = 'new', '[] = object' => function ($l) use ($k) { $l[$k] = new D('in'); $l[$k] = new D('second'); $l[$k] = 0; return 1; }, '[] .=' => fn($l) => $l[$k] .= 'z', '[]++' => function ($l) use ($k) { $l[$k]++; }, 'unset' => function ($l) use ($k) { unset($l[$k]); },
        '[][] =' => function ($l) use ($k) { $l[$k]['a'] = 1; }, '& []' => function ($l) use ($k) { $r = &$l[$k]; $r = 1; }, '[] = &' => function ($l) use ($k) { $v = 1; $l[$k] = &$v; $v = 2; }] as $op => $f) { if ($k !== 0 && $k !== 1 && $k !== 3 && $class !== 'SplStack' || $class === 'Set' && $op === '[] = object') continue; $l = new $class; $l[] = null; $l[] = 'one'; $l[] = [3]; on("$op {$name($k)}", $f, $l); }
}
echo "## appended, and counted\n";
foreach (['SplDoublyLinkedList', 'SplQueue', 'SplStack', 'Get', 'Set', 'Has', 'Push', 'Plain'] as $class) {
    $l = new $class; $v = 'ref'; $r = &$v; $l[] = $r; $l[] = $v; $r = 'changed'; $l[] = $undefined; $l[null] = 'null'; $l[] = new D('kept'); $q = $l[] = 5; echo $class, ' ', $q, ' ', show($l), count($l), $l->count(), json_encode($l->isEmpty()), ' ';
    foreach ($l as $k => $v) { if ($k === 1) { $l[] = 'while iterating'; $l[$k] = 'replaced'; echo json_encode($l[$k]); } if ($k > 8) break; echo $k, ' '; } echo count($l), ' ';
    $c = clone $l; $c[] = 'clone'; $c[0] = 'c0'; echo count($l), count($c), json_encode($l[0]), ' '; $s = unserialize(serialize($c)); $s[] = 1; echo count($s), json_encode($s[0]), ' ';
    $l[4] = null; echo "\n"; $c = $s = $l = null; echo "\n";
}
echo "## nothing left behind\n";
$l = new SplQueue; $l[] = $l; $l[] = [$l]; $l[0] = 1; $l[1] = 2; $w = WeakReference::create($l); $l = null; var_dump($w->get());
$l = new SplStack; for ($i = 0; $i < 5; $i++) $l[] = $i; $l->rewind(); $l->next(); echo $l->current(); $l[3] = 'x'; unset($l[1]); echo $l->current(), $l->key(), ' '; $l->next(); echo json_encode($l->current()), show($l), "\n";
