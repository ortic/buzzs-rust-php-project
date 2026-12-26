// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
use std::process::{Command, Output};

fn php(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "memory_limit=1G"])
        .args(args)
        .output()
        .expect("spawn php")
}

#[test]
fn ri_main_prints_core_configuration() {
    let output = php(&[
        "-d",
        "precision=17",
        "-d",
        "display_errors=stderr",
        "--ri",
        "main",
    ]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    let s = String::from_utf8(output.stdout).unwrap();
    assert!(s.starts_with("\nDirective => Local Value => Master Value\n"));
    assert!(s.contains("precision => 17 => 17\n"));
    assert!(s.contains("display_errors => STDERR => STDERR\n"));
    assert!(s.contains("html_errors => Off => Off\n"));
    assert!(s.contains("memory_limit => 1G => 1G\n"));
    // main/main.c registers it on php-src master (PHP 8.5: ext/standard).
    assert!(s.contains("default_socket_timeout => 60 => 60\n"));
    assert!(!s.contains("date.timezone"));
}

#[test]
fn rextinfo_main_alias_and_case_sensitive_special_name() {
    let short = php(&["--ri", "main"]);
    let long = php(&["--rextinfo", "main"]);
    assert!(short.status.success());
    assert!(long.status.success());
    assert_eq!(short.stdout, long.stdout);
    let missing = php(&["--ri", "MAIN"]);
    assert_eq!(missing.status.code(), Some(1));
    assert_eq!(missing.stdout, b"Extension 'MAIN' not present.\n");
}

#[test]
fn ini_diff_reports_cli_defines_against_builtin_defaults() {
    let output = php(&[
        "-d",
        "precision=17",
        "-d",
        "auto_prepend_file=",
        "--ini=diff",
    ]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    let s = String::from_utf8(output.stdout).unwrap();
    assert!(s.starts_with("Non-default INI settings:\n"));
    assert!(s.contains("precision: \"14\" -> \"17\"\n"));
    assert!(s.contains("auto_prepend_file: (none) -> \"\"\n"));
    assert!(s.contains("html_errors: \"1\" -> \"0\"\n"));
    assert!(s.contains("implicit_flush: \"0\" -> \"1\"\n"));
    assert!(s.contains("max_execution_time: \"30\" -> \"0\"\n"));
    assert!(s.contains("memory_limit: \"128M\" -> \"1G\"\n"));
    assert!(!s.contains("serialize_precision:"));
    let names: Vec<&str> = s
        .lines()
        .skip(1)
        .map(|line| line.split(':').next().unwrap())
        .collect();
    assert!(names
        .windows(2)
        .all(|w| w[0].to_ascii_lowercase() <= w[1].to_ascii_lowercase()));
}

#[test]
fn ini_diff_unknown_argument_is_rejected() {
    let output = php(&["--ini=bogus"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"Unknown argument for --ini\n");
}

#[test]
fn ini_get_all_core_lists_every_extensions_directives() {
    // Core is module number 0, which PHP_FUNCTION(ini_get_all) does not
    // filter on (php8.5 -n: 'core' holds pcre.*, session.*, date.*).
    let output = php(&[
        "-r",
        "$c = ini_get_all('core', false); $a = ini_get_all(null, false); \
         var_dump(isset($c['pcre.jit'], $c['session.name'], $c['precision']), \
         count($c) === count($a), isset(ini_get_all('pcre')['precision']));",
    ]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "bool(true)\nbool(true)\nbool(false)\n"
    );
}

#[test]
fn ini_directives_belong_to_their_extensions() {
    // php8.5 -n: assert.* are ext/standard's, date.timezone date's,
    // mbstring.language mbstring's; arg_separator and highlight.bg do not
    // exist (highlight.bg is a removed directive).
    let output = php(&[
        "-r",
        "$core = (new ReflectionExtension('Core'))->getINIEntries(); \
         var_dump(array_key_exists('assert.active', $core), \
         array_key_exists('date.timezone', $core), \
         array_key_exists('mbstring.language', $core), \
         ini_get('arg_separator'), ini_get('highlight.bg')); \
         echo implode(',', array_keys(ini_get_all('standard', false))), \"\\n\"; \
         var_dump(array_key_exists('date.timezone', ini_get_all('date')), \
         array_key_exists('mbstring.language', ini_get_all('mbstring')));",
    ]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "bool(false)\nbool(false)\nbool(false)\nbool(false)\nbool(false)\n\
         assert.active,assert.bail,assert.callback,assert.exception,assert.warning,\
         from,session.trans_sid_hosts,\
         session.trans_sid_tags,unserialize_max_depth,url_rewriter.hosts,\
         url_rewriter.tags,user_agent\nbool(true)\nbool(true)\n"
    );
}

#[test]
fn zend_signals_are_gone() {
    // php-src master removed Zend Signals (GH-25627): no `zend.signal_check`
    // directive and no "Zend Signal Handling" row in `phpinfo()`. (PHP 8.5
    // has both.)
    let output = php(&[
        "-r",
        "var_dump(ini_get('zend.signal_check'), \
         array_key_exists('zend.signal_check', ini_get_all())); \
         ob_start(); phpinfo(INFO_GENERAL); $info = ob_get_clean(); \
         var_dump(str_contains($info, 'Zend Signal Handling')); \
         preg_match('/^Thread Safety => .*\\n(?:Thread API => .*\\n)?(.*) => /m', $info, $m); \
         echo $m[1], \"\\n\";",
    ]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "bool(false)\nbool(false)\nbool(false)\nZend Memory Manager\n"
    );
}

#[test]
fn phpinfo_api_numbers_are_masters() {
    // main/php.h `PHP_API_VERSION`, Zend/zend_modules.h `ZEND_MODULE_API_NO`,
    // Zend/zend_extensions.h `ZEND_EXTENSION_API_NO` and the two build ids
    // (`"API" <number> ZEND_BUILD_TS ...`), as `php_print_info` prints them.
    let output = php(&[
        "-r",
        "ob_start(); phpinfo(INFO_GENERAL); $info = ob_get_clean(); \
         foreach (['PHP API', 'PHP Extension', 'Zend Extension', 'Zend Extension Build', \
         'PHP Extension Build'] as $row) { \
         preg_match('/^' . $row . ' => (.*)$/m', $info, $m); echo $row, ' => ', $m[1], \"\\n\"; }",
    ]);
    assert!(output.status.success());
    let ts = if cfg!(feature = "zts") { "TS" } else { "NTS" };
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "PHP API => 20261113\nPHP Extension => 20261113\nZend Extension => 420261113\n\
             Zend Extension Build => API420261113,{ts}\nPHP Extension Build => API20261113,{ts}\n"
        )
    );
}

#[test]
fn stream_directives_of_main_belong_to_core() {
    // php-src master registers default_socket_timeout and
    // auto_detect_line_endings in main/main.c (PHP 8.5 has them in
    // ext/standard/file.c, next to user_agent, which stays there).
    let output = php(&[
        "-r",
        "$core = (new ReflectionExtension('Core'))->getINIEntries(); \
         $std = (new ReflectionExtension('standard'))->getINIEntries(); \
         foreach (['default_socket_timeout', 'auto_detect_line_endings', 'user_agent'] as $k) { \
         echo $k, ':', (int) array_key_exists($k, $core), (int) array_key_exists($k, $std), \
         (int) array_key_exists($k, ini_get_all('standard')), \
         (int) array_key_exists($k, ini_get_all('core')), \"\\n\"; }",
    ]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "default_socket_timeout:1001\nauto_detect_line_endings:1001\nuser_agent:0111\n"
    );
}

#[test]
fn ri_standard_lists_directives_in_registration_order() {
    let output = php(&["--ri", "standard"]);
    assert!(output.status.success());
    let s = String::from_utf8(output.stdout).unwrap();
    let names: Vec<&str> = s
        .lines()
        .skip_while(|l| !l.starts_with("Directive => "))
        .skip(1)
        .filter_map(|l| l.split(" => ").next())
        .filter(|n| !n.is_empty())
        .collect();
    assert_eq!(
        names,
        [
            "unserialize_max_depth",
            "user_agent",
            "from",
            "assert.active",
            "assert.bail",
            "assert.warning",
            "assert.callback",
            "assert.exception",
            "session.trans_sid_tags",
            "session.trans_sid_hosts",
            "url_rewriter.tags",
            "url_rewriter.hosts",
        ]
    );
}

#[test]
fn ri_main_shows_colour_and_boolean_displayers() {
    // php8.5 -n --ri main: the colour displayer prints a <span> in text
    // mode too (zend_uv.html_errors is always 1).
    let output = php(&["--ri", "main"]);
    assert!(output.status.success());
    let s = String::from_utf8(output.stdout).unwrap();
    assert!(s.contains(
        "highlight.string => <span style=\"color: #DD0000\">#DD0000</span> => <span style=\"color: #DD0000\">#DD0000</span>\n"
    ));
    assert!(s.contains("implicit_flush => On => On\n"));
    assert!(s.contains("display_errors => STDOUT => STDOUT\n"));
    assert!(s.contains("zend.enable_gc => On => On\n"));
}

#[test]
fn opcaches_directives_belong_to_the_module_of_its_name() {
    // (php8.5 looks `ini_get_all()`'s name up as it is written, master in
    // lower case; the reflection's list is the same in both.)
    let output = php(&[
        "-r",
        "echo count(ini_get_all('Zend OPcache')), ' ', count(ini_get_all('zend opcache', false)), ' ', \
         count((new ReflectionExtension('Zend OPcache'))->getINIEntries()), ' ', \
         var_export(@ini_get_all('opcache'), true);",
    ]);
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "54 54 54 false");
}
