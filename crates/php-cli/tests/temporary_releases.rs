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

fn check(jit_hot: &str) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "memory_limit=1G"])
        .env("BUZZS_JIT_HOT", jit_hot)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run php");
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(SCRIPT.as_bytes()).expect("send the script");
    drop(stdin);
    let out = child.wait_with_output().expect("wait for php");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "done 933\n");
}

#[test]
fn operations_release_their_temporaries() {
    check("1000");
}

#[test]
fn operations_release_their_temporaries_compiled_at_once() {
    check("1");
}
