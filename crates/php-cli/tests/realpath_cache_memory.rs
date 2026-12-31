// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The realpath cache is not the request's memory (`realpath_cache_add()`,
//! `Zend/zend_virtual_cwd.c`: `malloc`): `memory_get_usage()` counts neither
//! its entries nor that they go. Expected: `/usr/bin/php8.5 -n`.

use std::process::Command;

const CODE: &str = r#"
$d = sys_get_temp_dir(); $real = realpath($d); clearstatcache(true);
$i = $size = $used = $freed = 0;
$before = memory_get_usage();
for ($i = 0; $i < 3; $i++) { $real = realpath($d); $real = realpath("$d/../."); $real = realpath($d); }
$size = realpath_cache_size(); $used = memory_get_usage();
clearstatcache(true); $freed = memory_get_usage();
echo $size > 0 ? "cached" : "not cached", " ", $used - $before, " ", $freed - $before, " ", realpath_cache_size();
"#;

#[test]
fn the_realpath_cache_is_not_the_request_s_memory() {
    let out = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-r", CODE])
        .output()
        .expect("run the CLI");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "cached 0 0 0");
}
