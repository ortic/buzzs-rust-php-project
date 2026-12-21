// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The `Value` memory layout the trace JIT reads through, a `zval`'s: the
//! payload at offset 0 and the type byte at offset 8. `php-vm`'s JIT guards
//! compiled-variable slots by comparing that byte directly.

use php_runtime::{Obj, Value};

const TYPE: usize = 8;

fn bytes(v: &Value) -> [u8; 16] {
    // SAFETY: `Value` is 16 bytes (`value_is_16_bytes` in the crate's
    // own tests); this only copies it.
    unsafe { std::mem::transmute_copy(v) }
}

#[test]
fn type_byte_and_int_payload() {
    // `IS_UNDEF` .. `IS_STRING` (Zend/zend_types.h).
    assert_eq!(bytes(&Value::UNDEF)[TYPE], 0);
    assert_eq!(bytes(&Value::Null)[TYPE], 1);
    assert_eq!(bytes(&Value::Bool(false))[TYPE], 2);
    assert_eq!(bytes(&Value::Bool(true))[TYPE], 3);
    assert_eq!(bytes(&Value::Int(7))[TYPE], 4);
    assert_eq!(bytes(&Value::Float(1.0))[TYPE], 5);
    assert_eq!(bytes(&Value::string("s"))[TYPE], 6);

    let b = bytes(&Value::Int(-0x1122_3344_5566_7788i64));
    assert_eq!(
        i64::from_ne_bytes(b[..8].try_into().unwrap()),
        -0x1122_3344_5566_7788i64
    );
}

#[test]
fn object_type_and_payload_reach() {
    // `IS_OBJECT`: the JIT's receiver guard compares it before
    // dereferencing the handle.
    assert_eq!(bytes(&Value::Object(Obj::dummy("C")))[TYPE], 8);

    // The object's data sits one fixed displacement behind the handle
    // (the JIT's `OBJ_PAYLOAD`).
    assert_eq!(php_runtime::value::obj_payload_offset::<u64>(), 32);
}
