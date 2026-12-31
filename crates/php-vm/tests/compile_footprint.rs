// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Memory footprint of compiling a PHP script with the real request allocator
//! installed (one test: the counters are process-wide).

use php_parser::ParseOptions;
use php_runtime::ZStr;
use php_vm::compiler::{compile, CompileOptions};
use php_vm::few::Few;
use std::io::Write;
use std::rc::Rc;

/// Asserts that `table`, held by nothing else any more, took the room of its
/// `len` elements and no more than 64 bytes beside them (as the allocator
/// rounds that up).
fn assert_no_spare_room<T: Clone>(name: &str, table: Few<T>, len: usize) {
    let elements = table.to_vec();
    assert_eq!(elements.len(), len, "{name}");
    let bytes = size_of_val(elements.as_slice());
    let before = php_memlimit::usage();
    drop(table);
    let freed = before - php_memlimit::usage();
    assert!(freed >= bytes, "{name}: {freed} for {bytes} bytes, shared?");
    let most = php_memlimit::zend_size(bytes + 64);
    assert!(freed <= most, "{name}: {freed} for {bytes} bytes");
}

/// A compiled op array keeps no more than 64 spare bytes per table
/// (`pass_two` reallocates the opcodes to their count): a function of a
/// loaded code base would otherwise hold up to twice its code.
#[test]
fn compiled_tables_have_no_spare_capacity() {
    let _memlimit_guard = crate::lock();
    // One more than a power of two of each: a vector that grew by doubling
    // has room for almost as many again.
    let mut src = b"<?php\n".to_vec();
    for i in 0..257 {
        writeln!(
            src,
            "static $s{i} = 'value {i}'; try {{ foreach ($a as $v{i}) {{ f(); }} }} finally {{ g(); }}"
        )
        .expect("writing to a Vec cannot fail");
    }
    let program = php_parser::parse(&src, &ParseOptions::default()).expect("source parses");
    let opts = CompileOptions {
        filename: ZStr::from("t.php"),
        ..CompileOptions::default()
    };
    let unit = compile(&program, Rc::from(&src[..]), opts).expect("source compiles");
    let oa = unit.main.code.zend_op_array().expect("zend op array");
    assert!(!oa.block.ops().is_empty());
    assert!(!oa.block.literals().is_empty());
    let (vars, try_catch) = (oa.vars.clone(), oa.try_catch.clone());
    let (live_range, statics) = (oa.live_range.clone(), oa.static_variables.clone());
    let ranges = live_range.len();
    assert!(ranges >= 257, "{ranges} live ranges");
    drop(unit);
    // (`$s0`, `$v0` and so on, and `$a`.)
    assert_no_spare_room("variables", vars, 2 * 257 + 1);
    assert_no_spare_room("try blocks", try_catch, 257);
    assert_no_spare_room("live ranges", live_range, ranges);
    assert_no_spare_room("static variables", statics, 257);
}
