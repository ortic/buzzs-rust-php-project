// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! When an op releases the temporary that held an object's last handle, its
//! destructor runs in that op: before a jump's branch, before the next op,
//! and a destructor that throws makes it the throwing op. The expected
//! outputs are `/usr/bin/php8.5 -n`'s (PHP 8.5.12)
//! (ref: Zend/zend_vm_def.h `FREE_OP1`, `FREE_OP1_VAR_PTR`,
//! `ZEND_FE_RESET_R`, `ZEND_FE_FETCH_RW`).

use super::common;

use php_vm::VmOptions;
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

fn check(source: &str, expected: &str) {
    let sink = Sink::default();
    let mut vm = common::vm_with_stdlib(&VmOptions::default(), Box::new(sink.clone()));
    vm.run_script(source.as_bytes(), "t.php");
    drop(vm);
    let output = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
    for (number, (ours, theirs)) in output.lines().zip(expected.lines()).enumerate() {
        assert_eq!(ours, theirs, "output line {}", number + 1);
    }
    assert_eq!(output, expected);
}

#[test]
fn a_temporary_is_destroyed_by_the_op_that_releases_it() {
    check(
        include_str!("temporary_release/ops.php"),
        include_str!("temporary_release/ops.out"),
    );
}

/// A throwing destructor (the op's result freed with it), and which object
/// a `foreach` keeps alive while it runs.
#[test]
fn throwing_destructors_and_iterated_temporaries() {
    check(
        include_str!("temporary_release/throws_and_iterators.php"),
        include_str!("temporary_release/throws_and_iterators.out"),
    );
}

/// The variable of a `foreach` by reference assigned something else in the
/// loop: an array or object goes on being iterated, anything else warns.
#[test]
fn a_foreach_by_reference_follows_its_variable() {
    check(
        include_str!("temporary_release/foreach_by_ref_replaced.php"),
        include_str!("temporary_release/foreach_by_ref_replaced.out"),
    );
}

/// `new` of a class whose constructor cannot be called, or throws: the
/// object is released with the op, its handle free for the next one.
#[test]
fn an_object_whose_constructor_failed_is_released() {
    check(
        include_str!("temporary_release/failed_constructors.php"),
        include_str!("temporary_release/failed_constructors.out"),
    );
}

/// A nullsafe chain is short-circuited as an argument
/// (`zend_ast_is_short_circuited` in `zend_compile_args_ex`); a typed
/// static property after a failed operation
/// (`zend_binary_assign_op_typed_prop`); writes through a generator's
/// value iterated by reference; `defined()` of a number.
#[test]
fn nullsafe_arguments_and_failed_static_writes() {
    check(
        include_str!("temporary_release/nullsafe_arguments.php"),
        include_str!("temporary_release/nullsafe_arguments.out"),
    );
}
