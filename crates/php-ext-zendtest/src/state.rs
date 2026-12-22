// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Per-request state (`ZT_G(...)` globals reset in `RINIT`/`RSHUTDOWN`).

use php_runtime::{Obj, Value, ZArray};
use php_vm::Vm;
use std::cell::RefCell;

/// One entry of the global weak map (`ZT_G(global_weakmap)`).
struct WeakEntry {
    key: php_runtime::ObjWeak,
    /// The key the dump uses (the object address, like
    /// `zend_object_to_weakref_key`).
    id: i64,
    value: Value,
}

#[derive(Default)]
struct State {
    weakmap: Vec<WeakEntry>,
    /// Values kept alive by `zend_leak_variable()`.
    leaked: Vec<Value>,
    /// `ZT_G(request_value)`.
    request_value: i64,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// `PHP_RINIT(zend_test)`.
pub(crate) fn request_startup(_vm: &mut Vm) {
    STATE.with(|s| *s.borrow_mut() = State::default());
}

/// `PHP_RSHUTDOWN(zend_test)`: drops the weak map values and, as the
/// SAPI deactivation does, deletes the temporary files of the uploads
/// `zend_test_handle_post_data()` parsed (`SG(rfc1867_uploaded_files)`).
pub(crate) fn request_shutdown(vm: &mut Vm) {
    let old = STATE.with(|s| std::mem::take(&mut *s.borrow_mut()));
    php_cli_server::multipart::cleanup(&std::mem::take(&mut vm.rfc1867_uploaded_files));
    drop(old);
}

/// `zend_test_set_request_value()`: the previous value.
pub(crate) fn set_request_value(v: i64) -> i64 {
    STATE.with(|s| std::mem::replace(&mut s.borrow_mut().request_value, v))
}

fn weak_id(o: &Obj) -> i64 {
    i64::try_from(o.addr() >> 3).unwrap_or_default()
}

/// Drops entries whose object is gone (`zend_weakrefs_notify`).
fn prune(st: &mut State) {
    st.weakmap.retain(|e| e.key.strong_count() > 0);
}

/// `zend_weakrefs_hash_add`: `false` if the object is already a key.
pub(crate) fn weakmap_attach(o: &Obj, v: Value) -> bool {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        prune(&mut st);
        let id = weak_id(o);
        if st.weakmap.iter().any(|e| e.id == id) {
            return false;
        }
        st.weakmap.push(WeakEntry {
            key: o.downgrade(),
            id,
            value: v,
        });
        true
    })
}

/// `zend_weakrefs_hash_del`.
pub(crate) fn weakmap_remove(o: &Obj) -> bool {
    let removed = STATE.with(|s| {
        let mut st = s.borrow_mut();
        prune(&mut st);
        let id = weak_id(o);
        let pos = st.weakmap.iter().position(|e| e.id == id)?;
        Some(st.weakmap.remove(pos))
    });
    removed.is_some()
}

/// A copy of the weak map keyed by object id.
pub(crate) fn weakmap_dump() -> ZArray {
    let entries: Vec<(i64, Value)> = STATE.with(|s| {
        let mut st = s.borrow_mut();
        prune(&mut st);
        st.weakmap.iter().map(|e| (e.id, e.value.clone())).collect()
    });
    ZArray::from_pairs(entries)
}

/// `zend_leak_variable()`: keeps an extra reference until the end of the
/// request.
pub(crate) fn leak(v: Value) {
    STATE.with(|s| s.borrow_mut().leaked.push(v));
}
