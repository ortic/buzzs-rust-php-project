// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Temporaries an op consumes are released: `$a[$k] .= "x" . $i` and
//! `$o->p .= "x" . $i` once kept every right-hand side. Hundreds of
//! statement and operand combinations run in loops, after which
//! `memory_get_usage()` is back where it was, as in PHP 8.5.

use std::io::Write;
use std::process::{Command, Stdio};

const SCRIPT: &str = r##"<?php
// Each statement run many times: memory that stays is a leak.
class P { static $p = ""; public $p2 = ""; public ?string $t = ""; public $arr = []; public int $n = 0; static $sa = [1 => ""];
  function __get($n) { return $this->arr[$n] ?? ""; } function __set($n, $v) { $this->arr[$n] = $v; }
  function m($a, $b = 1) { return $a; } static function sm($a) { return $a; } function own($i) { $this->p2 .= ",k" . $i . "x"; $this->t .= "k" . $i; $this->p2 = "a" . $i; $this->t = ""; return $this; } }
class H { public string $h { get => $this->h . "x"; set(string $v) => $v . "y"; } public $q = ""; function __construct() { $this->h = ""; } function __toString() { return "str" . $this->q; } }
function f($a, ...$r) { return $a; } function &rf(&$x) { return $x; } function g($i) { yield "a" . $i; yield from ["b" . $i]; return "c" . $i; }
$V = ['"a" . $i', '"k$i:0"', '[$i, "z" . $i]', 'new H', 'f("q" . $i)', '($i + 0.5)', '(object)["a" => "v" . $i]', '$cv . $i', 'fn() => $i'];
$S = ['$c[1] = @;', '$c["k" . $i % 8] = @;', '$c[] = @; $c = [];', '$o->p = @;', '$o->{"p" . $i % 3} = @;', '$h->q = @;', 'P::$p = @;', '$n[1][2] = @;', '$o->a[1] = @;', '$z = @;', '$r = @;',
 '$z = [@, @];', '$z = ["k" . $i => @];', '[$x, $y] = [@, @];', '[, $y] = [@, @];', '["a" => $x] = ["a" => @];', '$z = f(@);', '$z = f(@, @, @);', '$z = f(...[@, @]);', '$z = P::sm(@);', '$z = $po->m(@, @);', '$z = $po->m(b: @, a: @);', 'f(@);', '@;',
 '$z = (@) == (@);', '$z = (@) === (@);', '$z = (@) ?: 1;', '$z = $nul ?? (@);', '$z = (@) ?? 1;', '$u = null; $u["a" . $i] ??= @;', '$o->nn = null; $o->nn ??= @;', '$z = (bool)(@);', '$z = !(@);', '$z = is_string(@);', '$z = gettype(@);', '$z = match(true) { (@) == 1 => @, default => @ };', 'switch (@) { case "a": break; case "b" . $i: break; default: }',
 '$z = isset((@)[1]);', '$z = (@)[1] ?? 0;', '$z = isset($c["zz" . $i]);', '$z = empty($c["zz" . $i]);', '$c["q" . $i] = @; unset($c["q" . $i]);', '$o->{"q" . $i} = @; unset($o->{"q" . $i});', '$z = isset($o->{"q" . $i});',
 'try { throw new Exception("m" . $i); } catch (Exception $e) { $z = @; }', 'foreach ([@, @] as $k => $x) { }', 'foreach ([@, @] as $x) { break; }', 'foreach ([@, @] as $x) { try { if ($x) continue; } finally { $z = @; } }', 'foreach (["k" . $i => @] as $k => &$x) { } unset($x);', 'foreach (g($i) as $x) { $z = @; }', 'foreach (g($i) as $x) { $z = @; break; }', '$z = (function() use ($i, $cv) { return @; })();', 'static $st; $st = @;', '$z = clone $po; $z->p2 = @;', '$ar = [@]; $z = rf($ar[0]);', '$z = $c; $z[3] = @;', '$ar = ["x" . $i, @]; $z = [...$ar, @];', '$z = array_map(fn($x) => $x, [@]);', '$z = (array)(@);', '$z = (@) instanceof H;', '$z = [@][0];', '$z = [[@, @], @][0][1];', '$GLOBALS["gg"] = @;', '$n[1]["k" . $i % 4][] = @; $n[1] = [];', '$po->own($i);', '$z = $po->{"dyn" . $i % 3};', '$po->dyn = @;'];
$W = ['"a" . $i', '"k$i:0"', 'f("q" . $i)', '$cv . $i', '$i', '(string)$i'];
$A = ['$c[1] .= @; $c[1] = "";', '$c["k1"] .= @; $c["k1"] = "";', '$c["k" . 1] .= @; $c["k1"] = "";', '$o->p .= @; $o->p = "";', '$z = ($c[1] .= @); $c[1] = "";', '$z = ($o->p .= @); $o->p = "";', '$h->q .= @; $h->q = "";', '$h->h .= @; $h->h = "";', 'P::$p .= @; P::$p = "";', 'P::$sa[1] .= @; P::$sa[1] = "";', '$n[1][2] .= @; $n[1][2] = "";', '$r .= @; $r = "";', '$s .= @; $s = "";', '$z = ($s .= @); $s = "";', '$po->t .= @; $po->t = "";', '$po->mg .= @; $po->mg = "";', '$o->a[1] .= @; $o->a[1] = "";', '$rr[0] .= @; $rr[0] = "";',
 '$z = (@) . (@);', '$z = "x" . (@) . "y" . (@);', '$z = "x{$c[1]}" . (@);', '$z = $h . (@);', '$z = strlen(@);', '$z = (@)[0];', '$z = (@) < (@);', '$z = (@) <=> "b";', '$z = str_replace("a", @, "banana");', '$z = md5(@);', '$z = substr(@, 1);', '$z = $c[@] ?? 1;', '$z = $o->{@} ?? 1;', '$z = in_array(@, ["a", "b"]);', '$z = [@ => 1];', '$z = explode("k", @);', '$z = (@) & (@);', '$z = (@) | (@);', '$z = ~("a" . $i);', '$z = "$cv" . @;', '$q2 = @; $q2[3] = "z";', '$q2 = @; $q2[30] = "z";', '$q2 = @; $z = $q2++;', '$q2 = @; $z = $q2[1];', '$z = print("") . (@);', '$z = P::sm(@) . "x";', '$z = sprintf("%s-%s", @, @);', '$$dyn = @;', '$z = array_key_exists(@, $c);', '$z = isset($c[@]);', 'unset($c[@]);', '$z = (int)("1" . $i);', '$z = ("1" . $i) + 1;', '$f[1] += ("1" . $i); $f[1] = 0;', '$f[1] -= $i . ""; $f[1] = 0;', '$po->n += ("1" . $i); $po->n = 0;', 'echo "" . substr(@, 0, 0);'];
$n = 0;
foreach ([[$S, $V], [$A, $W]] as [$stmts, $vals]) foreach ($stmts as $st) foreach ($vals as $v) {
  $code = str_replace('@', $v, $st);
  try { $fn = eval('return function() { $o = new stdClass; $o->p = ""; $o->a = [1 => ""]; $h = new H; $po = new P; $q = ""; $r = &$q; $s = ""; $f = [1 => 0]; $n = [1 => [2 => ""]]; $c = array_fill(0, 9, ""); $c["k1"] = ""; $cv = "cv"; $nul = null; $xx = ""; $rr = [&$xx]; $dyn = "dd"; $z = null; $err = 0;
 for ($i = 100000; $i < 100600; $i++) { try { ' . $code . ' } catch (Error $e) { $err++; } } $e = null; P::$p = ""; };'); } catch (ParseError $e) { continue; }
  $n++;
  set_error_handler(fn() => true);
  $fn(); $fn(); gc_collect_cycles(); $a = memory_get_usage(); $fn(); $fn(); gc_collect_cycles(); $b = memory_get_usage(); restore_error_handler();
  if ($b - $a > 3000) fprintf(STDERR, "%s: %d\n", $code, $b - $a);
}
fprintf(STDERR, "done $n\n");
"##;

/// Builtins, classes, iterators, generators, fibers and extensions used
/// over and over.
const LIBRARY_SCRIPT: &str = r##"<?php
// builtins & classes: does repeated use leak?
interface I {} abstract class AB implements I { abstract function x(); } trait T1 { public $tp = "t"; function tt() { return static::class . $this->tp; } }
class C1 extends AB { use T1; public $a; function __construct($a = null) { $this->a = $a; } function x() { return "x" . $this->a; } function __call($n, $a) { return $a; } static function __callStatic($n, $a) { return $a; } function __isset($n) { return true; } function __unset($n) {} function __get($n) { return "g" . $n; } }
class IT implements IteratorAggregate, ArrayAccess, Countable { public $d = []; function getIterator(): Iterator { return new ArrayIterator($this->d + ["z" . count($this->d)]); } function offsetGet($o): mixed { return "v" . $o; } function offsetSet($o, $v): void { if ($o === null) { $this->d = [$v]; } else $this->d[$o] = $v; } function offsetExists($o): bool { return true; } function offsetUnset($o): void { unset($this->d[$o]); } function count(): int { return 3; } }
enum E1: string { case A = "a"; case B = "b"; const K = self::A; function l() { return "l" . $this->value; } }
function gen($n) { try { for ($k = 0; $k < $n; $k++) { $r = yield "k" . $k => ["v" . $k]; } } finally { $q = "f" . $n; } return "r" . $n; }
$L = <<<'X'
$z = json_encode(["a" => $i, "b" => ["c" . $i, 1.5, null]]);
$z = json_decode('{"a":{"b":[1,2,"x' . $i . '"]}}');
$z = json_decode('{"a":{"b":[1,2,"x' . $i . '"]}}', true);
$z = json_decode('{"a":' . $i);
$z = unserialize(serialize([$i, new C1("q" . $i), "s" . $i]));
$z = @unserialize('a:2:{i:0;s:3:"abc";i:1;O:2:"C1":1:{s:1:"a";s:9:"zz');
$z = preg_match('/(\d)(\d+)/', "ab" . $i, $m);
$z = preg_match_all('/(?<n>\d)/', "ab" . $i, $m, PREG_SET_ORDER | PREG_OFFSET_CAPTURE);
$z = preg_replace_callback('/\d/', fn($m) => $m[0] . "x", "ab" . $i);
$z = preg_replace(['/a/', '/b/'], ["x" . $i, "y"], ["ab" . $i, "ba"]);
$z = preg_split('/,/', "a,b," . $i);
$z = array_map(null, ["a" . $i], ["b" . $i]);
$z = array_filter(["a" . $i, "", "c"], fn($x) => $x !== "");
$z = array_filter(["a" . $i => 1, "b" => 2], fn($v, $k) => $v > 1, ARRAY_FILTER_USE_BOTH);
$z = array_reduce(["a" . $i, "b"], fn($c, $x) => $c . $x, "q");
$z = ["b" . $i, "a" . $i, "c"]; usort($z, fn($a, $b) => strcmp($a, $b)); sort($z); rsort($z); shuffle($z);
$z = ["b" . $i => 1, "a" . $i => 2]; ksort($z); uksort($z, fn($a, $b) => $a <=> $b); asort($z); uasort($z, fn($a, $b) => $a <=> $b);
$z = ["x" . $i, "y"]; array_walk($z, function(&$v, $k, $u) { $v .= $u; }, "u" . $i);
$z = [3, "x" . $i]; array_push($z, "p" . $i, [$i]); array_pop($z); array_shift($z); array_unshift($z, "u" . $i); array_splice($z, 0, 1, ["s" . $i, "t"]);
$z = array_merge(["a" . $i => "v" . $i], ["b" => "w" . $i]) + ["c" . $i => 1];
$z = array_merge_recursive(["a" => ["v" . $i]], ["a" => ["w" . $i]]); $z = array_replace_recursive($z, ["a" => ["x" . $i]]);
$z = array_combine(["k" . $i, "l"], [$i, "v" . $i]); $z = array_flip(["f" . $i]); $z = array_unique(["u" . $i, "u" . $i]);
$z = array_column([["id" => $i, "n" => "n" . $i]], "n", "id"); $z = array_chunk(["a" . $i, "b", "c"], 2, true);
$z = array_diff(["a" . $i, "b"], ["b"]); $z = array_intersect_key(["a" . $i => 1], ["a" . $i => 2]); $z = array_udiff(["a" . $i], ["b"], fn($a, $b) => strcmp($a, $b));
$z = compact("i", "cv"); extract(["ex" => "e" . $i]);
$z = range("a", "e"); $z = str_split("abc" . $i, 2); $z = implode(",", ["a" . $i, $i, 1.5]); $z = explode(",", "a,b" . $i, -1);
$z = sprintf("%05d %s %'*10s %.2f", $i, "s" . $i, "p", 1.5); $z = vsprintf("%s", ["v" . $i]); $z = number_format($i, 2);
$z = str_replace(["a", "b"], ["x" . $i, "y"], "ab" . $i, $cnt); $z = strtr("ab" . $i, ["a" => "z" . $i, "b" => "c"]); $z = substr_replace("abc" . $i, "x" . $i, 1, 1);
$z = ucwords("ab cd" . $i); $z = trim(" a" . $i . " "); $z = strrev("a" . $i); $z = wordwrap("aaa bbb " . $i, 3, "\n", true); $z = nl2br("a\n" . $i); $z = htmlspecialchars("<a" . $i); $z = html_entity_decode("&lt;" . $i);
$z = var_export(["a" . $i, new C1("b" . $i)], true); $z = print_r(["a" . $i], true);
ob_start(); var_dump(["a" . $i, new C1("b" . $i)]); $z = ob_get_clean();
ob_start(fn($b) => $b . "x" . $i); echo "o" . $i; $z = ob_get_flush();
$z = date("Y-m-d", $i); $z = new DateTime("@" . $i); $z = $z->modify("+1 day")->format("c"); $z = (new DateTimeImmutable("2020-01-01"))->diff(new DateTimeImmutable("2021-02-03"))->days;
foreach (new DatePeriod(new DateTime("2020-01-01"), new DateInterval("P1D"), 2) as $d) { $z = $d; }
try { $z = new DateTime("bad" . $i . "zz"); } catch (Exception $e) { $z = $e->getMessage(); }
$z = new ArrayObject(["a" . $i => "b" . $i]); $z["c"] = "d" . $i; foreach ($z as $k => $v) { } unset($z["c"]); $y = $z->getArrayCopy();
$z = new SplObjectStorage; $z[new C1("s" . $i)] = "d" . $i; foreach ($z as $o2) { $y = $z[$o2]; }
$z = new SplPriorityQueue; $z->insert("a" . $i, $i); $z->insert("b", 1); $y = $z->extract();
$z = new SplDoublyLinkedList; $z->push("a" . $i); $z[] = "b" . $i; $y = $z->shift(); $z = new SplFixedArray(3); $z[0] = "f" . $i; $z = new SplMinHeap; $z->insert([1, "h" . $i]); $y = $z->extract();
$z = iterator_to_array(new LimitIterator(new ArrayIterator(["a" . $i, "b", "c"]), 1, 2)); $z = iterator_to_array(new CallbackFilterIterator(new ArrayIterator(["a" . $i, "b"]), fn($x) => $x == "b"));
$z = iterator_to_array(new RecursiveIteratorIterator(new RecursiveArrayIterator([["a" . $i], ["b" . $i]])), false);
$g = gen(3); foreach ($g as $k => $v) { $z = $k; } $z = $g->getReturn();
$g = gen(3); $g->current(); $z = $g->send("s" . $i); unset($g);
$g = gen(3); $g->current(); try { $g->throw(new Exception("t" . $i)); } catch (Exception $e) { }
$fb = new Fiber(function($a) { $b = Fiber::suspend("s" . $a); return $b . "r"; }); $z = $fb->start("a" . $i); $fb->resume("b" . $i); $z = $fb->getReturn();
$fb = new Fiber(function($a) { $b = Fiber::suspend("s" . $a); return $b . "r"; }); $z = $fb->start("a" . $i); unset($fb);
$z = new C1("n" . $i); $y = $z->undefinedM("a" . $i, [$i]); $y = C1::undefinedS("b" . $i); $y = isset($z->{"q" . $i}); unset($z->{"q" . $i}); $y = $z->{"r" . $i}; $y = $z->tt();
$z = new IT; $z[] = "a" . $i; $z["k" . $i] = "v" . $i; $y = $z["o" . $i]; $y = isset($z["k" . $i]); $y = $z["zz" . $i] ?? 1; unset($z["k" . $i]); foreach ($z as $k => $v) { } $y = count($z); $y = [...$z];
$z = E1::from("a"); $y = E1::tryFrom("zz" . $i); $y = $z->l(); $y = E1::cases(); try { E1::from("n" . $i); } catch (ValueError $e) { }
$z = call_user_func_array([new C1("c" . $i), "x"], []); $z = call_user_func("strrev", "a" . $i); $z = (new C1("fc" . $i))->x(...); $y = $z(); $z = strlen(...); $y = $z("a" . $i);
$z = Closure::bind(function() { return $this->a; }, new C1("cl" . $i), C1::class); $y = $z(); $y = $z->call(new C1("cm" . $i));
$z = new ReflectionClass("C1"); $y = $z->getMethods(); $y = $z->getProperties(); $y = $z->newInstance("ri" . $i); $y = $z->newInstanceArgs(["a" => "x" . $i]); $y = (new ReflectionMethod("C1", "x"))->invoke($y); $y = (new ReflectionFunction("gen"))->getParameters()[0]->getName();
$z = new class("an" . $i) { public $v; function __construct($v) { $this->v = $v; } }; $y = $z->v;
$z = eval('return "ev" . $i;');
$z = create("x" . $i);
try { strlen(); } catch (Error $e) { $z = $e->getTraceAsString(); }
try { strlen([$i]); } catch (Error $e) { $z = (string)$e; }
try { (function(int $x) {})("a" . $i); } catch (Error $e) { $z = $e->getMessage(); }
try { throw new Exception("a" . $i, 3, new Exception("b" . $i)); } catch (Exception $e) { $z = $e->getPrevious()->getMessage(); }
try { try { throw new Exception("a" . $i); } finally { $z = "f" . $i; } } catch (Exception $e) { }
$z = md5("a" . $i, true); $z = hash("sha256", "a" . $i); $z = base64_encode("a" . $i); $z = bin2hex("a" . $i); $z = crc32("a" . $i); $z = hash_hmac("sha1", "a" . $i, "k" . $i); $h = hash_init("md5"); hash_update($h, "a" . $i); $z = hash_final($h);
$z = pack("Na*", $i, "a" . $i); $z = unpack("Nx/a*y", $z); $z = parse_url("http://h/p?q=" . $i); parse_str("a[]=1&b=" . $i, $z); $z = http_build_query(["a" => [$i, "b" . $i]]);
$fp = fopen("php://memory", "w+"); fwrite($fp, "l" . $i . "\nm"); rewind($fp); $z = fgets($fp); $z = stream_get_contents($fp); fclose($fp);
$fp = fopen("php://temp", "w+"); fputcsv($fp, ["a" . $i, "b c"], escape: ""); rewind($fp); $z = fgetcsv($fp, escape: ""); $z = file_get_contents("data:,x" . $i);
$z = WeakReference::create($po = new C1("w" . $i)); $y = $z->get(); unset($po, $y); $z = new WeakMap; $po = new C1("wm"); $z[$po] = "v" . $i; unset($po);
$z = clone new C1(["c" . $i]); $z->a[] = "d" . $i; $y = $z == new C1(["c" . $i]); $y = (array)$z; $y = (object)["a" . $i => 1]; $y = get_object_vars($z); $y = method_exists($z, "x" . $i); $y = $z instanceof I;
$q = ["r" . $i]; $q["self"] = &$q; unset($q);
$q = new stdClass; $q->me = $q; $q->s = "cy" . $i; unset($q);
$q = ["a" => ["b" => "x" . $i]]; ["a" => ["b" => $y]] = $q; [$q["a"]["b"], $y] = [$y, $q["a"]["b"]]; foreach ($q as ["b" => $y]) { }
$z = "x" . $i; $y = &$z; $y .= "q" . $i; unset($y); $z = [&$z]; unset($z);
static $sv = 0; $sv = "s" . $i; $z = $sv;
$z = "a" . $i; $z[1] = "q"; $y = $z[2]; $y = "{$z}[$i]"; $y = $z <=> "b" . $i; $y = "$z$z";
set_error_handler(fn($n, $m) => strlen($m)); $z = $undef; $z = ["a"]["k" . $i] ?? "d" . $i; $z = [1][$i]; $z = "1a" + 1; restore_error_handler();
$z = simplexml_load_string("<a><b c='1'>x" . $i . "</b></a>"); $y = (string)$z->b; $y = $z->b["c"]; $z->b = "n" . $i; $y = $z->asXML(); foreach ($z as $n2) { }
$z = new DOMDocument; $z->loadXML("<a><b>x" . $i . "</b></a>"); $y = $z->getElementsByTagName("b")->item(0)->textContent; $z->documentElement->appendChild($z->createElement("q", "v" . $i)); $y = $z->saveXML(); $y = (new DOMXPath($z))->query("//b")->length;
$z = mb_strtoupper("ä" . $i); $z = mb_substr("äö" . $i, 1); $z = mb_convert_encoding("ä" . $i, "ISO-8859-1", "UTF-8"); $z = mb_str_split("äö" . $i); $z = iconv("UTF-8", "UTF-16", "a" . $i);
$z = gzcompress("a" . $i); $z = gzuncompress($z); $z = gzencode("a" . $i); $z = gzdecode($z);
$z = filter_var("1" . $i, FILTER_VALIDATE_INT, ["options" => ["min_range" => 1]]); $z = filter_var("a" . $i . "@b.c", FILTER_VALIDATE_EMAIL); $z = ctype_digit("1" . $i); $z = uniqid("a" . $i); $z = random_bytes(5);
$z = new NumberFormatter("en", 1); $y = $z->format($i); $z = new Collator("de"); $y = $z->compare("a" . $i, "b"); $z = Normalizer::normalize("a" . $i);
$z = gmp_add($i, "123456789012345678901234567890"); $y = (string)($z * 3); $z = bcadd("1." . $i, "2", 5); $z = new BcMath\Number("1." . $i); $y = $z + 1;
$z = new PDO("sqlite::memory:"); $z->exec("create table t(a)"); $st = $z->prepare("insert into t values(?)"); $st->execute(["v" . $i]); $y = $z->query("select a from t")->fetchAll(PDO::FETCH_ASSOC);
$z = PhpToken::tokenize('<?php $a = "x' . $i . '";'); $z = token_get_all('<?php echo ' . $i . ';');
X;
function create($x) { $f = function() use ($x) { return $x; }; $o = new C1($f); return $o->a; }
$n = 0;
foreach (explode("\n", trim($L)) as $code) {
  $fn = eval('return function($cnt) { $cv = "cv"; for ($i = 100000; $i < 100000 + $cnt; $i++) { ' . $code . ' } };');
  $n++; ob_start(); $fn(100); $fn(100); gc_collect_cycles(); $a = memory_get_usage(); $fn(300); gc_collect_cycles(); $b = memory_get_usage(); ob_end_clean();
  if ($b - $a > 6000) fprintf(STDERR, "%s: %d\n", substr($code, 0, 150), $b - $a);
}
fprintf(STDERR, "done $n\n");
"##;

fn check(script: &str, done: &str, jit_hot: &str) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "memory_limit=1G"])
        .env("BUZZS_JIT_HOT", jit_hot)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run php");
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(script.as_bytes()).expect("send the script");
    drop(stdin);
    let out = child.wait_with_output().expect("wait for php");
    assert_eq!(String::from_utf8_lossy(&out.stderr), done);
}

#[test]
fn operations_release_their_temporaries() {
    check(SCRIPT, "done 933\n", "1000");
}

#[test]
fn operations_release_their_temporaries_compiled_at_once() {
    check(SCRIPT, "done 933\n", "1");
}

#[test]
fn builtins_and_classes_release_what_they_use() {
    check(LIBRARY_SCRIPT, "done 82\n", "1000");
}

/// An op that throws still releases its operands (their destructors run),
/// and a closure's return type checks leave nothing behind. Expected
/// output: PHP 8.5.
#[test]
fn throwing_operations_release_their_operands() {
    let script = r##"<?php
// How often the temporaries' destructors ran when an op threw, and whether
// memory stayed behind.
class Q { public $v; static $n = 0; function __construct($v) { $this->v = [$v, "x" . $v]; } function __destruct() { self::$n++; } }
class G { static $n = 0; function __get($n) { throw new Exception("get"); } function __destruct() { self::$n++; } }
class K { }
class M { }
$undefined_throws = function ($n, $m) { throw new Exception($m); };
$cases = [
    '$z = (new G)->zz;', '$z = (new G)?->zz;', '$z = (new G)->zz->y;', '(new G)->{"z" . $i};', '$z = (new Q($i))->{new Q($i)};',
    '$z = (new Q($i))->$undef;', '$z = (new Q($i)) . $undef;', '$z = $undef . (new Q($i));', '$z = $undef + (new Q($i));',
    '$z = (new Q($i)) - $undef;', '$z = (new Q($i)) == $undef;', '$z = [(new Q($i)) => 1];', '$z = ["a" => 1, (new Q($i)) => new Q($i)];',
    '(new Q($i))->{$undef}();', '(new Q($i))->{new Q($i)}();', 'echo new Q($i);', 'print new Q($i);',
    '$z = (new Q($i)) + $undef;', '$z = (new Q($i)) === $undef;', '$z = $undef !== (new Q($i));', '$z = match ($undef) { (new Q($i)) => 1 };',
    '$z = isset((new Q($i))->v[$undef]);', '$z = isset((new Q($i))->{$undef});', '$z = (new Q($i))[$undef];', '$z = (new Q($i))::{$undef};',
    '$z = [new Q($i), ...$undef];', '$z = max(new Q($i), ...$undef);', '$z = [...new Q($i)];', '$z = [...$i];',
    '$z = (fn(): K => new K)();', '$z = (fn(): K|M => $i % 2 ? new K : new M)();', '$z = (function ($k): ?K { return $k; })(new K);',
    '$z = (fn(): string => new Q($i))();', '$c = ["a" => ""]; $c["a"] .= "x" . $i;', '$o = new stdClass; $o->p = ""; $o->p .= "x" . $i;',
];
set_error_handler($undefined_throws);
foreach ($cases as $c) {
    $f = eval('return function ($n) { $m = ""; for ($i = 1000; $i < 1000 + $n; $i++) { try { ' . $c . ' } catch (Throwable $e) { $m = get_class($e) . ": " . $e->getMessage(); if ($e->getPrevious()) $m .= " after " . $e->getPrevious()->getMessage(); } } return $m; };');
    $f(100);
    Q::$n = G::$n = 0;
    $before = memory_get_usage();
    $m = $f(500);
    $grown = memory_get_usage() - $before;
    echo $c, " ", Q::$n, " ", G::$n, " ", $grown > 1500 ? "leaks" : "ok", " ", strstr($m, "{closure") ? "closure" : $m, "\n";
}
"##;
    let expected = r##"$z = (new G)->zz; 0 500 ok Exception: get
$z = (new G)?->zz; 0 500 ok Exception: get
$z = (new G)->zz->y; 0 500 ok Exception: get
(new G)->{"z" . $i}; 0 500 ok Exception: get
$z = (new Q($i))->{new Q($i)}; 1000 0 ok Error: Object of class Q could not be converted to string
$z = (new Q($i))->$undef; 500 0 ok Exception: Undefined variable $undef
$z = (new Q($i)) . $undef; 500 0 ok Exception: Undefined variable $undef
$z = $undef . (new Q($i)); 500 0 ok Exception: Undefined variable $undef
$z = $undef + (new Q($i)); 500 0 ok Exception: Undefined variable $undef
$z = (new Q($i)) - $undef; 500 0 ok Exception: Undefined variable $undef
$z = (new Q($i)) == $undef; 500 0 ok Exception: Undefined variable $undef
$z = [(new Q($i)) => 1]; 500 0 ok TypeError: Cannot access offset of type Q on array
$z = ["a" => 1, (new Q($i)) => new Q($i)]; 1000 0 ok TypeError: Cannot access offset of type Q on array
(new Q($i))->{$undef}(); 500 0 ok Exception: Undefined variable $undef
(new Q($i))->{new Q($i)}(); 1000 0 ok Error: Method name must be a string
echo new Q($i); 500 0 ok Error: Object of class Q could not be converted to string
print new Q($i); 500 0 ok Error: Object of class Q could not be converted to string
$z = (new Q($i)) + $undef; 500 0 ok Exception: Undefined variable $undef
$z = (new Q($i)) === $undef; 500 0 ok Exception: Undefined variable $undef
$z = $undef !== (new Q($i)); 500 0 ok Exception: Undefined variable $undef
$z = match ($undef) { (new Q($i)) => 1 }; 500 0 ok Exception: Undefined variable $undef
$z = isset((new Q($i))->v[$undef]); 500 0 ok Exception: Undefined variable $undef
$z = isset((new Q($i))->{$undef}); 500 0 ok Exception: Undefined variable $undef
$z = (new Q($i))[$undef]; 500 0 ok Error: Cannot use object of type Q as array after Undefined variable $undef
$z = (new Q($i))::{$undef}; 500 0 ok TypeError: Cannot use value of type null as class constant name after Undefined variable $undef
$z = [new Q($i), ...$undef]; 500 0 ok Error: Only arrays and Traversables can be unpacked, null given after Undefined variable $undef
$z = max(new Q($i), ...$undef); 500 0 ok TypeError: Only arrays and Traversables can be unpacked, null given after Undefined variable $undef
$z = [...new Q($i)]; 500 0 ok TypeError: Only arrays and Traversables can be unpacked, Q given
$z = [...$i]; 0 0 ok Error: Only arrays and Traversables can be unpacked, int given
$z = (fn(): K => new K)(); 0 0 ok 
$z = (fn(): K|M => $i % 2 ? new K : new M)(); 0 0 ok 
$z = (function ($k): ?K { return $k; })(new K); 0 0 ok 
$z = (fn(): string => new Q($i))(); 500 0 ok closure
$c = ["a" => ""]; $c["a"] .= "x" . $i; 0 0 ok 
$o = new stdClass; $o->p = ""; $o->p .= "x" . $i; 0 0 ok 
"##;
    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "memory_limit=1G"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run php");
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(script.as_bytes()).expect("send the script");
    drop(stdin);
    let out = child.wait_with_output().expect("wait for php");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}
