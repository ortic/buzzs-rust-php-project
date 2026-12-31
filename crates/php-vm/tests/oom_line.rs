// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The line a `memory_limit` fatal names, with the real allocator.
//!
//! php-src records the location when the allocation that crosses the limit
//! is made (`zend_mm_delayed_verror`: `zend_get_executed_lineno()`), which
//! is the line of the op the running frame last saved (`SAVE_OPLINE()`), not
//! necessarily that of the op allocating: `ZEND_ASSIGN` and
//! `ZEND_ASSIGN_DIM` save as they start, `ZEND_CONCAT` of two strings does
//! not. Each script below was run through `/usr/bin/php8.5` (8.5.13) and
//! the expected line is the one it printed.
//! One test: the counters and the pending violation are process-wide.

use php_vm::{Vm, VmOptions};
use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;
#[derive(Clone, Default)]
struct Sink(Rc<RefCell<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The script's output; it lowers `memory_limit` itself, as it did under
/// the oracle.
fn run(source: &str) -> String {
    let sink = Sink::default();
    let options = VmOptions {
        ini: [
            ("display_errors".to_string(), "1".to_string()),
            ("memory_limit".to_string(), "128M".to_string()),
        ]
        .into_iter()
        .collect(),
    };
    let mut vm = Vm::new(&options, Box::new(sink.clone()));
    let _status = vm.run_script(source.as_bytes(), "t.php");
    drop(vm);
    let out = sink.0.borrow().clone();
    String::from_utf8(out).expect("UTF-8 output")
}

/// What the script printed before the fatal error, and the line the error
/// names.
fn fatal_line(source: &str) -> (String, u32) {
    let out = run(source);
    let (before, rest) = out
        .split_once("\nFatal error: Allowed memory size of ")
        .unwrap_or_else(|| panic!("no memory_limit fatal in: {out}"));
    let line = rest
        .split_once(" in t.php on line ")
        .and_then(|(_, l)| l.lines().next())
        .and_then(|l| l.parse().ok())
        .unwrap_or_else(|| panic!("no line in: {out}"));
    (before.to_string(), line)
}

#[test]
fn the_fatal_names_the_line_of_the_op_last_saved() {
    let _memlimit_guard = crate::lock();

    // `$a[] = v`: `ZEND_ASSIGN_DIM` saves before it grows the array.
    let (before, line) = fatal_line(
        r#"<?php ini_set('memory_limit', '8M');
$a = [];
echo "start\n";
while (true) {
    $a[] = 1;
}
"#,
    );
    assert_eq!((before.as_str(), line), ("start\n", 5));

    // `$a[k] = v`, after a statement that saved another line.
    let (_, line) = fatal_line(
        r"<?php ini_set('memory_limit', '8M');
$a = []; $i = 0;
while (true) {
    $i++;
    $t = time();
    $a[$i] = $t;
}
",
    );
    assert_eq!(line, 6);

    // `ZEND_CONCAT` of two strings allocates without saving: the line is
    // the one `ZEND_ASSIGN` saved the time before.
    let (before, line) = fatal_line(
        r#"<?php ini_set('memory_limit', '8M');
$s = 'x';
echo "start\n";
while (true) {
    $s = $s . $s . "x";
}
"#,
    );
    assert_eq!((before.as_str(), line), ("start\n", 5));

    // The `ZEND_ASSIGN_DIM` of a statement over two lines is on the first;
    // `ZEND_COUNT`, on the second, saved before it.
    let (_, line) = fatal_line(
        r"<?php ini_set('memory_limit', '8M');
$a = []; $b = [1, 2];
while (true) {
    $a[] =
        count($b);
}
",
    );
    assert_eq!(line, 4);

    // The concatenation on line 7 crosses the limit, and nothing saved
    // since the `.=` of line 5; the error is raised when the script ends
    // (no interrupt check runs before).
    let (before, line) = fatal_line(
        r#"<?php ini_set('memory_limit', '6M');
function test() {
    $a = 'aaaaaaaaaaaaaaaa';
    for ($i = 0; $i < 17; $i++) {
        $a .= $a;
    }
    $b = $a . $a;
    echo "Done\n";
}
test();
echo "after\n";
"#,
    );
    assert_eq!((before.as_str(), line), ("Done\nafter\n", 5));

    // `ZEND_FETCH_DIM_R` and `ZEND_FETCH_OBJ_R` save, though they allocate
    // nothing: the concatenations after them are reported on their line,
    // not on that of the assignment before.
    let (_, line) = fatal_line(
        r"<?php ini_set('memory_limit', '8M');
$c = ['']; $s = 'x'; $t = 0;
while (true) {
    $t = 1;
    $s = $c[0] . $s . $s;
}
",
    );
    assert_eq!(line, 5);
    let (_, line) = fatal_line(
        r"<?php ini_set('memory_limit', '8M');
$o = new stdClass; $o->e = ''; $s = 'x'; $t = 0;
while (true) {
    $t = 1;
    $s = $o->e . $s . $s;
}
",
    );
    assert_eq!(line, 5);

    // Every form of the read saves, and so does `ZEND_ASSIGN_OBJ`, whatever
    // the slot held: the concatenation that crosses the limit names them, not
    // the assignment of line 5.
    for read in [
        "$o->e",
        "$o->o->e",
        "$o->o?->e",
        "$o->dyn",
        "(string) $o->e",
    ] {
        let (_, line) = fatal_line(&format!(
            r"<?php ini_set('memory_limit', '8M');
class O {{ public $e = ''; public ?O $o = null; }}
$o = new O; $o->o = new O; @$o->dyn = ''; $s = 'x'; $t = 0;
while (true) {{
    $t = 1;
    $s = {read} . $s . $s;
}}
"
        ));
        assert_eq!(line, 6, "{read}");
    }
    for write in [
        "$o->e = 1",
        "$o->e = $t",
        "$o->i = 2",
        "$o->a = [$t]",
        "$o->o = $o",
        "$o->dyn = 2",
    ] {
        let (_, line) = fatal_line(&format!(
            r"<?php ini_set('memory_limit', '8M');
class O {{ public $e = ''; public int $i = 1; public $a = []; public ?O $o = null; }}
$o = new O; @$o->dyn = ''; $s = 'x'; $t = 0;
while (true) {{
    $t = 1;
    {write};
    $s = $s . $s;
}}
"
        ));
        assert_eq!(line, 6, "{write}");
    }

    // So do a cast to the type the value has, a jump on anything but `true`,
    // `false` and `null`, `!` of it, `++` and `--` through a reference and a
    // compound assignment of a property.
    let kinds = "class O { public int $i = 1; public float $f = 1.0; public $n = 1; }
$o = new O; @$o->dyn = 1; $e = ''; $i = 1; $l = [1]; $r = 1; $q = &$r; $s = 'x'; $t = 0;";
    for read in [
        "(string) $e",
        "($i ? '' : 'a')",
        "($e ? 'a' : '')",
        "($l ? '' : 'a')",
        "($i && $i ? '' : 'a')",
        "(!$i ? 'a' : '')",
    ] {
        let (_, line) = fatal_line(&format!(
            r"<?php ini_set('memory_limit', '8M');
{kinds}
while (true) {{
    $t = 1;
    $s = {read} . $s . $s;
}}
"
        ));
        assert_eq!(line, 6, "{read}");
    }
    for write in [
        "$r++",
        "$r--",
        "++$r",
        "--$r",
        "$o->i += 2",
        "$o->f *= 1.0",
        "$o->n -= 1",
        "$o->dyn += 1",
        "if ($i) { }",
        "if ($l) { }",
    ] {
        let (_, line) = fatal_line(&format!(
            r"<?php ini_set('memory_limit', '8M');
{kinds}
while (true) {{
    $t = 1;
    {write};
    $s = $s . $s;
}}
"
        ));
        assert_eq!(line, 6, "{write}");
    }

    // A property's array, in the method that appends to it.
    let (_, line) = fatal_line(
        r"<?php ini_set('memory_limit', '8M');
class Box { public $items = []; static $all = [];
    function add($v) {
        $this->items[] = $v;
    }
}
$box = new Box;
while (true) {
    $box->add(1);
}
",
    );
    assert_eq!(line, 4);

    // A static property's.
    let (_, line) = fatal_line(
        r"<?php ini_set('memory_limit', '8M');
class Box { static $all = []; }
$i = 0;
while (true) {
    $i++;
    Box::$all[] = $i;
}
",
    );
    assert_eq!(line, 6);

    // `ZEND_ROPE_END` saves before it joins the parts.
    let (_, line) = fatal_line(
        r#"<?php ini_set('memory_limit', '8M');
$s = 'x'; $t = 0;
while (true) {
    $t = 1;
    $s = "a{$s}b{$s}c";
}
"#,
    );
    assert_eq!(line, 5);

    // `ZEND_CONCAT` of a string and an int saves before it converts the
    // int: the line is the concatenation's, not that of the
    // `ZEND_ASSIGN_DIM` (line 7) of the time before.
    let (_, line) = fatal_line(
        r"<?php ini_set('memory_limit', '8M');
$pre = str_repeat('p', 100);
$keep = [];
$i = 0;
while (true) {
    $i++;
    $keep[] =
        $pre . $i;
}
",
    );
    assert_eq!(line, 8);

    // `ZEND_FUNC_GET_ARGS` saves before it builds its array.
    let (_, line) = fatal_line(
        r"<?php ini_set('memory_limit', '8M');
function g() {
    $x = 1;
    return func_get_args();
}
$keep = [];
while (true) {
    $keep[] = g(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16);
}
",
    );
    assert_eq!(line, 4);
}
