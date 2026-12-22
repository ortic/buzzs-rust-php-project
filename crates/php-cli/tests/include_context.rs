// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! What an included file runs with (`$this`, scopes, the symbol table of
//! the function including it), compiled or from the script cache; and INI
//! changes in place. Expected output: `/usr/bin/php8.5 -n`.

use std::io::Write;
use std::process::{Command, Stdio};

/// Runs `src` from the standard input, without and with opcache.
fn assert_output(src: &str, expected: &str) {
    for opcache in ["0", "1"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
            .args(["-n", "-d", "memory_limit=1G"])
            .args(["-d", &format!("opcache.enable={opcache}")])
            .args(["-d", &format!("opcache.enable_cli={opcache}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("php runs");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(src.as_bytes())
            .expect("write");
        let out = child.wait_with_output().expect("php ends");
        let out = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out, expected, "opcache {opcache}");
    }
}

#[test]
fn an_included_file_runs_with_its_includers_context() {
    assert_output(
        r#"<?php
$d = sys_get_temp_dir() . '/inc_ctx_' . getmypid(); mkdir($d);
$w = fn($n, $c) => file_put_contents("$d/$n.php", $c) && touch("$d/$n.php", time() - 100);
$w('ctx', '<?php
echo isset($this) ? get_class($this) . "/" . $this->p . "/" . $this->hid() : "no this", " ";
try { echo self::class, "/", static::class, " "; } catch (Error $e) { echo $e->getMessage(), " "; }
$local .= "+"; $made = ($made ?? 0) + 1;
return [$local, func()];');
$w('Auto', '<?php class Auto { const X = 1; static function f() { return new Auto2; } }');
$w('Auto2', '<?php class Auto2 extends Auto { }');
$w('thr', '<?php $a = 1; $before = "set"; throw new Exception("from file");');
$w('bt', '<?php foreach (debug_backtrace() as $f) echo $f["function"], ":", $f["line"] ?? "-", ":", isset($f["file"]) ? basename($f["file"]) : "-", ":", count($f["args"] ?? []), " "; echo __LINE__, "\n"; return;');
$w('nest', '<?php $n = ($n ?? 0) + 1; if ($n < 4) include __FILE__; $deep = $n; echo $n, " ";');
$w('fun', '<?php if (!function_exists("later")) { function later() { return __FUNCTION__ . basename(__FILE__); } } class_exists("Auto2"); return later();');
function func() { return __FUNCTION__; }
class A {
    private $p = 'priv';
    private function hid() { return 'hidden'; }
    function m($f) { $local = 'm'; $r = include $f; return [$r, $local, $made]; }
    static function s($f) { $local = 's'; $r = include $f; return [$r, $local, $made]; }
    function c() { return function ($f) { $local = 'c'; $r = include $f; return [$r, $local, $made]; }; }
    function g($f) { $local = 'g'; yield include $f; yield $local; }
    function t($f) { try { include $f; } catch (Exception $e) { return [$e->getMessage(), basename($e->getFile()), $e->getLine(), count($e->getTrace()), $before]; } finally { $a++; echo "a=$a "; } }
}
class B extends A {}
function plain($f) { $local = 'f'; $r = include $f; return [$r, $local, $made]; }
function vars($f) { $x = 1; $r = include $f; $v = array_keys(get_defined_vars()); sort($v); return $v; }
spl_autoload_register(function ($c) use ($d) { echo "[load $c]"; if (is_file("$d/$c.php")) include "$d/$c.php"; });
for ($i = 0; $i < 3; $i++) {
    echo json_encode([(new A)->m("$d/ctx.php"), (new B)->m("$d/ctx.php"), A::s("$d/ctx.php"), B::s("$d/ctx.php")]), "\n";
    echo json_encode([(new B)->c()("$d/ctx.php"), plain("$d/ctx.php"), iterator_to_array((new B)->g("$d/ctx.php"), false)]), "\n";
    echo json_encode((new B)->t("$d/thr.php")), "\n";
    (function ($f) { include $f; })("$d/bt.php"); (new A)->m("$d/bt.php") && 0;
    echo json_encode(vars("$d/nest.php")), "\n";
    echo plain("$d/fun.php")[0], " ", get_class(Auto::f()), "\n";
    $fn = function ($f) { return [include_once $f, include_once $f, @include "$f.none"]; };
    echo json_encode($fn("$d/fun.php")), "\n";
}
echo count(get_included_files()), "\n";
array_map('unlink', glob("$d/*.php")); rmdir($d);
"#,
        r#"A/priv/hidden A/A B/priv/hidden A/B no this A/A no this A/B [[["m+","func"],"m+",1],[["m+","func"],"m+",1],[["s+","func"],"s+",1],[["s+","func"],"s+",1]]
B/priv/hidden A/B no this Cannot use "self" in the global scope B/priv/hidden A/B [[["c+","func"],"c+",1],[["f+","func"],"f+",1],[["g+","func"],"g+"]]
a=2 ["from file","thr.php",1,2,"set"]
include:33:Standard input code:0 {closure:Standard input code:33}:33:Standard input code:1 1
include:19:Standard input code:0 m:33:Standard input code:1 1

Warning: Undefined variable $made in Standard input code on line 19
4 4 4 4 ["deep","f","n","r","x"]
[load Auto2][load Auto]
Warning: Undefined variable $made in Standard input code on line 26
laterfun.php Auto2
[true,true,false]
A/priv/hidden A/A B/priv/hidden A/B no this A/A no this A/B [[["m+","func"],"m+",1],[["m+","func"],"m+",1],[["s+","func"],"s+",1],[["s+","func"],"s+",1]]
B/priv/hidden A/B no this Cannot use "self" in the global scope B/priv/hidden A/B [[["c+","func"],"c+",1],[["f+","func"],"f+",1],[["g+","func"],"g+"]]
a=2 ["from file","thr.php",1,2,"set"]
include:33:Standard input code:0 {closure:Standard input code:33}:33:Standard input code:1 1
include:19:Standard input code:0 m:33:Standard input code:1 1

Warning: Undefined variable $made in Standard input code on line 19
4 4 4 4 ["deep","f","n","r","x"]

Warning: Undefined variable $made in Standard input code on line 26
laterfun.php Auto2
[true,true,false]
A/priv/hidden A/A B/priv/hidden A/B no this A/A no this A/B [[["m+","func"],"m+",1],[["m+","func"],"m+",1],[["s+","func"],"s+",1],[["s+","func"],"s+",1]]
B/priv/hidden A/B no this Cannot use "self" in the global scope B/priv/hidden A/B [[["c+","func"],"c+",1],[["f+","func"],"f+",1],[["g+","func"],"g+"]]
a=2 ["from file","thr.php",1,2,"set"]
include:33:Standard input code:0 {closure:Standard input code:33}:33:Standard input code:1 1
include:19:Standard input code:0 m:33:Standard input code:1 1

Warning: Undefined variable $made in Standard input code on line 19
4 4 4 4 ["deep","f","n","r","x"]

Warning: Undefined variable $made in Standard input code on line 26
laterfun.php Auto2
[true,true,false]
7
"#,
    );
}

#[test]
fn ini_changes_keep_the_original_value() {
    assert_output(
        r#"<?php
for ($i = 0; $i < 3; $i++) { $o = error_reporting(0); echo $o, ini_get('error_reporting'), " "; error_reporting($o); echo ini_get('error_reporting'), " "; }
echo error_reporting(E_ALL & ~E_NOTICE), "\n";
$e = ini_get_all('core')['error_reporting']; unset($e['builtin_default_value']); print_r($e); ini_restore('error_reporting'); var_dump(error_reporting(), ini_get('error_reporting'));
foreach (['precision' => ['5', 'x', '-1', ''], 'memory_limit' => ['256M', '1', '-1', '300M'], 'date.timezone' => ['Europe/Zurich', 'No/Where', 'UTC'], 'zend.assertions' => ['0', '1', '-1'], 'allow_url_include' => ['1'], 'nope' => ['1'], 'session.name' => ['a', '1', ''], 'max_execution_time' => ['0', '5']] as $k => $vs) {
    foreach ($vs as $v) { echo $k, "=", $v, ": "; var_dump(ini_set($k, $v)); var_dump(ini_get($k)); }
    $a = ini_get_all(null)[$k] ?? null; unset($a['builtin_default_value']); echo json_encode($a), "\n"; ini_restore($k); var_dump(ini_get($k));
}
ignore_user_abort(true); var_dump(ini_get('ignore_user_abort')); ignore_user_abort(false); var_dump(ini_get('ignore_user_abort'));
"#,
        r#"307190 30719 307190 30719 307190 30719 30719
Array
(
    [global_value] => 30711
    [local_value] => 30711
    [access] => 7
)
int(30719)
string(0) ""
precision=5: string(2) "14"
string(1) "5"
precision=x: string(1) "5"
string(1) "x"
precision=-1: string(1) "x"
string(2) "-1"
precision=: string(2) "-1"
string(0) ""
{"global_value":"14","local_value":"","access":7}
string(2) "14"
memory_limit=256M: string(2) "1G"
string(4) "256M"
memory_limit=1: 
Warning: Failed to set memory limit to 1 bytes (Current memory usage is 2097152 bytes) in Standard input code on line 6
bool(false)
string(4) "256M"
memory_limit=-1: string(4) "256M"
string(2) "-1"
memory_limit=300M: string(2) "-1"
string(4) "300M"
{"global_value":"1G","local_value":"300M","access":7}
string(2) "1G"
date.timezone=Europe/Zurich: string(3) "UTC"
string(13) "Europe/Zurich"
date.timezone=No/Where: 
Warning: ini_set(): Invalid date.timezone value 'No/Where', using 'Europe/Zurich' instead in Standard input code on line 6
bool(false)
string(13) "Europe/Zurich"
date.timezone=UTC: string(13) "Europe/Zurich"
string(3) "UTC"
{"global_value":"UTC","local_value":"UTC","access":7}
string(3) "UTC"
zend.assertions=0: string(1) "1"
string(1) "0"
zend.assertions=1: string(1) "0"
string(1) "1"
zend.assertions=-1: 
Warning: zend.assertions may be completely enabled or disabled only in php.ini in Standard input code on line 6
bool(false)
string(1) "1"
{"global_value":"1","local_value":"1","access":7}
string(1) "1"
allow_url_include=1: bool(false)
string(1) "0"
{"global_value":"0","local_value":"0","access":4}
string(1) "0"
nope=1: bool(false)
bool(false)
null
bool(false)
session.name=a: 
Warning: ini_set(): Session ini settings cannot be changed after headers have already been sent (sent from Standard input code on line 2) in Standard input code on line 6
bool(false)
string(9) "PHPSESSID"
session.name=1: 
Warning: ini_set(): Session ini settings cannot be changed after headers have already been sent (sent from Standard input code on line 2) in Standard input code on line 6
bool(false)
string(9) "PHPSESSID"
session.name=: 
Warning: ini_set(): Session ini settings cannot be changed after headers have already been sent (sent from Standard input code on line 2) in Standard input code on line 6
bool(false)
string(9) "PHPSESSID"
{"global_value":"PHPSESSID","local_value":"PHPSESSID","access":7}

Warning: ini_restore(): Session ini settings cannot be changed after headers have already been sent (sent from Standard input code on line 2) in Standard input code on line 7
string(9) "PHPSESSID"
max_execution_time=0: string(1) "0"
string(1) "0"
max_execution_time=5: string(1) "0"
string(1) "5"
{"global_value":"0","local_value":"5","access":7}
string(1) "0"
string(1) "1"
string(1) "0"
"#,
    );
}
