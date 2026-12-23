<?php
function lvl($l) { echo $l, ': ', var_export(error_reporting(), true), ' ', var_export(ini_get('error_reporting'), true), "\n"; }
lvl('start'); error_reporting(error_reporting()); lvl('same');
var_dump(error_reporting(4294967297)); lvl('wide'); error_reporting(-1); lvl('all bits'); error_reporting(-9223372036854775807 - 1); lvl('lowest');
error_reporting(4294967295); lvl('ten digits'); error_reporting(0); lvl('none'); error_reporting(10); lvl('ten');
ini_restore('error_reporting'); lvl('restored'); ini_set('error_reporting', '7 '); lvl('ini_set'); error_reporting(7); lvl('same as ini'); error_reporting(null); lvl('null');
error_reporting(8); lvl('eight'); ini_set('error_reporting', '30719'); lvl('back');
@error_reporting(4437); lvl('silenced same'); @error_reporting(3); lvl('silenced other'); @lvl('inside');
function quiet() { $o = error_reporting(0); echo $nothing; error_reporting($o); return $o; } error_reporting(E_ALL); quiet(); lvl('around'); echo $shown;
foreach (['E_ALL', '4.9', 'abc'] as $v) { try { error_reporting($v); } catch (TypeError $e) { echo $e->getMessage(), "\n"; } lvl('text'); }
ini_restore('error_reporting'); lvl('end');
