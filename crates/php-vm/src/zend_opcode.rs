// Derived from php-src Zend/zend_opcode.c, Zend/zend_compile.h. Similarity metric to original: 24%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause

//! `pass_two`: an op array's ops and literals in one block, laid out as C
//! lays them out for the executor (the literals 16-byte aligned after the
//! ops, so that `RT_CONSTANT` reads a literal at a byte offset from its
//! op), and the operands turned from the compiler's numbers into the
//! offsets the handlers read (ALIGNING_DATA.md, step 3).

use crate::zend_op::{ex_num_to_var, op, ZendOp, ZnodeOp, IS_CONST, IS_TMP_VAR, IS_VAR};
use php_runtime::{Kind, Value, ZStr};
use std::alloc::{self, Layout};
use std::cell::Cell;
use std::ptr::{self, NonNull};

thread_local! {
    /// When true (compiling or decoding a cached opcache script), constant
    /// array literals and counted string literals in [`OpBlock::from_parts`]
    /// are promoted to permanent uncounted `IS_ARRAY_IMMUTABLE` / interned
    /// handles (`type_flags == 0`), matching C opcache's `zend_persist_zval`.
    static PERSIST_IMMUTABLE_LITERALS: Cell<bool> = const { Cell::new(false) };
}

/// RAII guard enabling permanent immutable literal promotion for newly built
/// [`OpBlock`]s (used by opcache script caching and bytecode-cache decoding).
#[derive(Debug)]
pub(crate) struct PersistImmutableLiterals(bool);

impl PersistImmutableLiterals {
    #[must_use]
    pub(crate) fn new(enable: bool) -> Self {
        PersistImmutableLiterals(PERSIST_IMMUTABLE_LITERALS.with(|c| c.replace(enable)))
    }
}

impl Drop for PersistImmutableLiterals {
    fn drop(&mut self) {
        PERSIST_IMMUTABLE_LITERALS.with(|c| c.set(self.0));
    }
}

/// Whether permanent immutable literal promotion is active on this thread.
#[inline]
pub(crate) fn persist_immutable_literals_active() -> bool {
    PERSIST_IMMUTABLE_LITERALS.with(Cell::get)
}

/// The literal array `a` made uncounted: until the scripts are given up when
/// it is one of a script that is kept ([`crate::kept_heap`]), else for good.
fn immutable(a: &php_runtime::ZArray) -> Option<php_runtime::ZArray> {
    if php_memlimit::in_kept() {
        a.to_immutable_kept()
    } else {
        a.to_immutable_persistent()
    }
}

/// Promotes a constant `Value::Array` or counted `Value::Str` into a permanent
/// uncounted handle (`IS_ARRAY_IMMUTABLE` / permanent interned string) outside
/// per-request `memory_limit` accounting.
pub(crate) fn persist_const_value(v: Value) -> Value {
    match v.kind() {
        Kind::Array(a) if !a.is_uncounted() => {
            let persisted = php_memlimit::persistent(|| immutable(a));
            match persisted {
                Some(imm) => Value::Array(imm),
                None => {
                    a.try_mark_uncounted();
                    v
                }
            }
        }
        Kind::Str(s) if !s.is_interned() => {
            let interned = php_memlimit::persistent(|| {
                let is = ZStr::intern_permanent(s.as_bytes());
                if s.is_valid_utf8() {
                    is.mark_valid_utf8();
                }
                is
            });
            Value::Str(interned)
        }
        _ => v,
    }
}

/// `ZEND_MM_ALIGNED_SIZE_EX(size, 16)`.
const fn aligned16(size: usize) -> usize {
    (size + 15) & !15
}

/// Memory that all processes which read a script cache's segment see, for what
/// they make of its images ([`crate::bytecode_cache::body::Place`]).
#[derive(Clone, Copy, Debug)]
pub struct Blocks {
    /// What some process put there for a key, an address in the segment.
    pub find: fn(usize) -> Option<NonNull<u8>>,
    /// Gives a key of a generation of the segment so many bytes, 16-byte
    /// aligned, once they are written, or those it has already.
    pub share: fn(i64, usize, usize, &mut dyn FnMut(NonNull<u8>)) -> Option<NonNull<u8>>,
    /// Whether the uncounted string at an address is there in all processes.
    pub same: fn(usize) -> bool,
    /// The first of so many numbers in a row, from 2^31 on, none of which is
    /// ever given again; `None` when they are used up.
    pub numbers: fn(u32) -> Option<u32>,
    /// The first of so many numbers in a row, from 1 on, none of which is
    /// given again before a restart; `None` when they are used up.
    pub functions: fn(u32) -> Option<u32>,
}

/// An op array's ops followed by its literals in one allocation
/// (`op_array->opcodes`, `op_array->literals` after `pass_two`).
#[derive(Debug)]
// (The pointer first: it is in the cache line of an op array's hot fields.)
#[repr(C)]
pub struct OpBlock {
    base: NonNull<u8>,
    last: u32,
    last_literal: u32,
    /// It lies in memory all processes read ([`share`](Self::share)).
    shared: bool,
}

/// What lies before the ops of a shared block: the numbers of ops and
/// literals, and which handlers the ops have
/// ([`crate::observer::handler_forms`]).
type SharedHead = [u32; 4];

impl OpBlock {
    /// Byte offset of the pointer to the ops.
    pub(crate) const BASE_OFFSET: usize = std::mem::offset_of!(OpBlock, base);

    /// The block's layout: the ops, padded to 16 bytes, then the literals.
    fn layout(last: usize, last_literal: usize) -> Layout {
        let size = aligned16(size_of::<ZendOp>() * last) + size_of::<Value>() * last_literal;
        Layout::from_size_align(size.max(1), 16).expect("an op array's size")
    }

    /// The ops (`op_array->opcodes`).
    #[must_use]
    pub fn ops(&self) -> &[ZendOp] {
        // SAFETY: the block starts with `last` initialised ops.
        unsafe {
            std::slice::from_raw_parts(self.base.as_ptr().cast::<ZendOp>(), self.last as usize)
        }
    }

    /// The literals (`op_array->literals`).
    #[must_use]
    #[allow(clippy::cast_ptr_alignment)] // 16-byte aligned after the ops
    pub fn literals(&self) -> &[Value] {
        // SAFETY: `last_literal` initialised values follow the padded ops.
        unsafe {
            std::slice::from_raw_parts(
                self.base
                    .as_ptr()
                    .add(aligned16(size_of::<ZendOp>() * self.last as usize))
                    .cast::<Value>(),
                self.last_literal as usize,
            )
        }
    }

    /// Ops as `pass_two` left them (each constant operand its literal's
    /// byte offset from the op) and their literals, laid out in one block
    /// as `pass_two` lays them out, so the offsets hold: `pass_two`'s
    /// block, and an op array read back from the file cache
    /// (`zend_file_cache_unserialize_op_array`) or copied.
    #[must_use]
    pub fn from_parts(ops: &[ZendOp], mut literals: Vec<Value>) -> OpBlock {
        let last = ops.len();
        let last_literal = literals.len();
        if PERSIST_IMMUTABLE_LITERALS.with(Cell::get) {
            php_memlimit::persistent(|| {
                for v in &mut literals {
                    match v.kind() {
                        Kind::Array(a) => {
                            if let Some(imm) = immutable(a) {
                                *v = Value::Array(imm);
                            } else {
                                a.try_mark_uncounted();
                            }
                        }
                        Kind::Str(s) if s.is_counted() => {
                            let interned = ZStr::intern_permanent(s.as_bytes());
                            if s.is_valid_utf8() {
                                interned.mark_valid_utf8();
                            }
                            *v = Value::Str(interned);
                        }
                        _ => {}
                    }
                }
            });
        } else {
            for v in &literals {
                if let Some(a) = v.as_array() {
                    a.try_mark_uncounted();
                }
            }
        }
        let layout = Self::layout(last, last_literal);
        // SAFETY: the layout has a non-zero size; the ops are copied and
        // the literals moved into it (the vector's copies forgotten, not
        // dropped).
        unsafe {
            let base = alloc::alloc(layout);
            let Some(base) = NonNull::new(base) else {
                alloc::handle_alloc_error(layout);
            };
            #[allow(clippy::cast_ptr_alignment)] // the block is 16-byte aligned
            let to = base.as_ptr().cast::<ZendOp>();
            ptr::copy_nonoverlapping(ops.as_ptr(), to, last);
            #[allow(clippy::cast_ptr_alignment)] // 16-byte aligned after the ops
            let lits = base
                .as_ptr()
                .add(aligned16(size_of_val(ops)))
                .cast::<Value>();
            let mut literals = std::mem::ManuallyDrop::new(literals);
            ptr::copy_nonoverlapping(literals.as_ptr(), lits, last_literal);
            // The values moved: the vector's buffer goes without them.
            literals.set_len(0);
            std::mem::ManuallyDrop::drop(&mut literals);
            OpBlock {
                base,
                last: u32::try_from(last).expect("an op array's size"),
                last_literal: u32::try_from(last_literal).expect("an op array's size"),
                shared: false,
            }
        }
    }

    /// The block [`share`](Self::share) put at `at`; `None` when its ops
    /// have other handlers than they would get here.
    ///
    /// # Safety
    /// It is there, and stays as it is for as long as the result is used.
    pub(crate) unsafe fn shared(at: NonNull<u8>) -> Option<OpBlock> {
        // SAFETY: the head `share` wrote, and the ops after it.
        unsafe {
            let [last, last_literal, forms, _] = at.cast::<SharedHead>().read();
            (forms == crate::observer::handler_forms()).then(|| OpBlock {
                base: at.add(size_of::<SharedHead>()),
                last,
                last_literal,
                shared: true,
            })
        }
    }

    /// Whether the block lies in memory all processes read.
    #[must_use]
    pub fn is_shared(&self) -> bool {
        self.shared
    }

    /// This block where every process that reads the op array with the key
    /// `key` of the segment's `generation` finds it (`zend_persist_op_array`
    /// puts it there): nobody writes to its ops from here on. `None` when it
    /// has a literal that is this process's own, or there is no room.
    pub(crate) fn share(&self, generation: i64, key: usize, memory: Blocks) -> Option<OpBlock> {
        let same: &dyn Fn(usize) -> bool = &memory.same;
        let own = Self::layout(self.last as usize, self.last_literal as usize).size();
        let mut size = size_of::<SharedHead>() + own;
        for v in self.literals() {
            size += match v.kind() {
                Kind::Undef | Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Float(_) => 0,
                Kind::Str(s) if s.is_same_at(same) => 0,
                Kind::Array(a) => a.shared_size(same)?,
                _ => return None,
            };
        }
        let head: SharedHead = [
            self.last,
            self.last_literal,
            crate::observer::handler_forms(),
            0,
        ];
        let there = (memory.share)(generation, key, size, &mut |to| {
            // SAFETY: `size` bytes, 16-byte aligned, no one else's yet: the
            // head, the ops and literals, then the literals' arrays.
            unsafe {
                to.cast::<SharedHead>().write(head);
                let base = to.add(size_of::<SharedHead>()).as_ptr();
                ptr::copy_nonoverlapping(self.base.as_ptr(), base, own);
                let mut arrays = base.add(own);
                let literals = self.literals().as_ptr().addr() - self.base.addr().get();
                #[allow(clippy::cast_ptr_alignment)] // 16-byte aligned after the ops
                let literals = base.add(literals).cast::<Value>();
                for i in 0..self.last_literal as usize {
                    let v = literals.add(i);
                    if let Kind::Array(a) = (*v).kind() {
                        let shared = a.share_into(&mut arrays);
                        (*v).set_shared_array(shared);
                    }
                }
                debug_assert_eq!(arrays.addr(), to.addr().get() + size);
            }
        })?;
        // SAFETY: just written, or by another process before.
        unsafe { OpBlock::shared(there) }
    }

    /// Frees the block with the arrays of its literals, which nothing counts.
    /// `kept`: how many arrays the thread kept before it was made
    /// ([`php_runtime::kept_array_count`]).
    ///
    /// # Safety
    /// Nothing has the address of the block or of one of those arrays, which
    /// [`from_parts`](Self::from_parts) made persistent for it; no other
    /// array was kept since.
    pub(crate) unsafe fn free(self, kept: usize) {
        php_memlimit::persistent(|| {
            if php_runtime::kept_array_count() > kept {
                // SAFETY: the contract. They are on the thread's list, those
                // in one of them too.
                unsafe { php_runtime::free_kept_arrays(kept) };
                return;
            }
            for v in self.literals() {
                if let Kind::Array(a) = v.kind() {
                    // SAFETY: the contract; the handle here is not used again,
                    // and dropping it with the block does nothing.
                    unsafe { ptr::read(a).free_immutable() };
                }
            }
        });
    }

    /// The block for a copy of a trait's method (`zend_add_trait_method`):
    /// a shared one itself, else [a copy](Self::duplicate).
    #[must_use]
    pub fn for_trait_copy(&self) -> OpBlock {
        if self.shared {
            return OpBlock { ..*self };
        }
        self.duplicate()
    }

    /// A copy of the block: the same ops (their handlers too), each
    /// literal a copy of this one's.
    #[must_use]
    pub fn duplicate(&self) -> OpBlock {
        Self::from_parts(self.ops(), self.literals().to_vec())
    }
}

impl Drop for OpBlock {
    fn drop(&mut self) {
        if self.shared {
            return;
        }
        // SAFETY: the literals are this block's own values, released once;
        // the block was allocated with this layout.
        unsafe {
            let lits = self.literals().as_ptr().cast_mut();
            for i in 0..self.last_literal as usize {
                ptr::drop_in_place(lits.add(i));
            }
            alloc::dealloc(
                self.base.as_ptr(),
                Self::layout(self.last as usize, self.last_literal as usize),
            );
        }
    }
}

/// What `pass_two` needs of the op array besides its ops and literals.
#[derive(Clone, Debug, Default)]
pub struct PassTwo {
    /// `op_array->last_var`: the compiled variables, before the
    /// temporaries.
    pub last_var: u32,
    /// `ZEND_ACC_GENERATOR`.
    pub generator: bool,
    /// The op ranges of constant expressions. PHP evaluates those from
    /// their syntax tree (`zend_ast_evaluate`), so their operands stay in
    /// the order an "Unsupported operand types" names them in.
    pub const_exprs: Vec<(u32, u32)>,
}

/// `ZEND_PASS_TWO_UPDATE_JMP_TARGET`: the op number `node` holds becomes
/// the byte offset of that op from `at`.
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
fn jmp_target(at: usize, node: ZnodeOp) -> ZnodeOp {
    ((node as isize - at as isize) * size_of::<ZendOp>() as isize) as i32 as u32
}

/// `pass_two`: the ops and literals laid out in one block, each constant
/// operand made its literal's byte offset from its op, each temporary its
/// slot's byte offset from the frame (after the `last_var` compiled
/// variables), each jump its target's byte offset from its op, and a
/// generator's `ZEND_RETURN` its `ZEND_GENERATOR_RETURN`. The compiler
/// gives a compiled variable as its offset already (`lookup_cv`), a
/// constant as its literal's index, a temporary as its number and a jump
/// as its target's op number.
///
/// (The switch tables, `ZEND_FAST_CALL`, `ZEND_BRK`/`ZEND_CONT`,
/// `ZEND_GOTO` and `ZEND_RECV_INIT`'s cache slot need the compiler's
/// tables: they come with its port.)
///
/// # Panics
/// When an operand names a literal past `literals`.
#[must_use]
#[allow(clippy::cast_possible_truncation)] // op arrays are far below 4 GiB
pub fn pass_two(mut ops: Vec<ZendOp>, mut literals: Vec<Value>, info: PassTwo) -> OpBlock {
    let last = ops.len();
    let last_literal = literals.len();
    // `zend_vm_set_opcode_handler`'s `SPEC_RULE_COMMUTATIVE`: the operands
    // of a commutative op swapped when `op1_type < op2_type`
    // (`zend_swap_operands`), so a constant or temporary is `op2` (the
    // recursion guard of `[[]] === $a` is then `$a`'s).
    for (at, o) in ops.iter_mut().enumerate() {
        if o.op1_type < o.op2_type
            && matches!(o.opcode, op::MUL | op::BW_OR | op::BW_AND | op::BW_XOR)
            && info
                .const_exprs
                .iter()
                .any(|&(start, end)| (start as usize..end as usize).contains(&at))
        {
            continue;
        }
        if matches!(
            o.opcode,
            op::MUL
                | op::BW_OR
                | op::BW_AND
                | op::BW_XOR
                | op::BOOL_XOR
                | op::IS_IDENTICAL
                | op::IS_NOT_IDENTICAL
                | op::IS_EQUAL
                | op::IS_NOT_EQUAL
        ) && o.op1_type < o.op2_type
        {
            std::mem::swap(&mut o.op1_type, &mut o.op2_type);
            std::mem::swap(&mut o.op1, &mut o.op2);
        }
    }
    // `ZEND_ASSERT_CHECK`: if the result of `assert()` is unused, the
    // check's is too (the call is the op before its jump target).
    for at in 0..last {
        if ops[at].opcode == op::ASSERT_CHECK {
            let call = (ops[at].op2 as usize).checked_sub(1);
            if call.is_some_and(|c| c < last && ops[c].result_type == crate::zend_op::IS_UNUSED) {
                ops[at].result_type = crate::zend_op::IS_UNUSED;
            }
        }
    }
    let lit_base = aligned16(size_of::<ZendOp>() * last);
    for (at, opline) in ops.iter_mut().enumerate() {
        match opline.opcode {
            op::JMP | op::FAST_CALL => opline.op1 = jmp_target(at, opline.op1),
            op::JMPZ
            | op::JMPNZ
            | op::JMPZ_EX
            | op::JMPNZ_EX
            | op::JMP_SET
            | op::COALESCE
            | op::FE_RESET_R
            | op::FE_RESET_RW
            | op::JMP_NULL
            | op::BIND_INIT_STATIC_OR_JMP
            | op::JMP_FRAMELESS => opline.op2 = jmp_target(at, opline.op2),
            op::CATCH if opline.extended_value & 1 == 0 => opline.op2 = jmp_target(at, opline.op2),
            // (Its result unused when the call's is: below.)
            op::ASSERT_CHECK => opline.op2 = jmp_target(at, opline.op2),
            // The jump table's op numbers and the default's, made offsets.
            op::SWITCH_LONG | op::SWITCH_STRING | op::MATCH => {
                if let Some(t) = literals.get(opline.op2 as usize).and_then(Value::as_array) {
                    let mut nt = php_runtime::HashTable::with_capacity(t.len());
                    for (k, v) in t.iter() {
                        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                        let n = v.as_int().map_or(0, |n| n as u32);
                        // The offset, signed (`ZEND_OPLINE_NUM_TO_OFFSET`).
                        #[allow(clippy::cast_possible_wrap)]
                        let off = i64::from(jmp_target(at, n) as i32);
                        nt.insert(k.clone(), Value::Int(off));
                    }
                    literals[opline.op2 as usize] =
                        Value::Array(php_runtime::ZArray::from_table(nt));
                }
                opline.extended_value = jmp_target(at, opline.extended_value);
            }
            // Absolute index to relative offset.
            op::FE_FETCH_R | op::FE_FETCH_RW => {
                opline.extended_value = jmp_target(at, opline.extended_value);
            }
            op::RETURN | op::RETURN_BY_REF if info.generator => {
                opline.opcode = op::GENERATOR_RETURN;
            }
            op::RETURN | op::RETURN_BY_REF | op::GENERATOR_CREATE => {
                // Conservative CV release bound for `LeaveFast`; narrowed per
                // return op once the op array is finalized.
                opline.op2 = info.last_var;
            }
            _ => {}
        }
        let here = at * size_of::<ZendOp>();
        // `ZEND_PASS_TWO_UPDATE_CONSTANT`: the literal's offset from the op.
        let constant = |n: ZnodeOp| -> ZnodeOp {
            assert!((n as usize) < last_literal, "a constant past the literals");
            let lit = lit_base + n as usize * size_of::<Value>();
            (lit as isize - here as isize) as i32 as u32
        };
        if opline.op1_type == IS_CONST {
            opline.op1 = constant(opline.op1);
        } else if opline.op1_type & (IS_VAR | IS_TMP_VAR) != 0 {
            opline.op1 = ex_num_to_var(info.last_var + opline.op1);
        }
        if opline.op2_type == IS_CONST {
            opline.op2 = constant(opline.op2);
        } else if opline.op2_type & (IS_VAR | IS_TMP_VAR) != 0 {
            opline.op2 = ex_num_to_var(info.last_var + opline.op2);
        }
        if opline.result_type & (IS_VAR | IS_TMP_VAR) != 0 {
            opline.result = ex_num_to_var(info.last_var + opline.result);
        }
    }
    OpBlock::from_parts(&ops, literals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zend_op::{op_jmp_addr, rt_constant, IS_CV, IS_UNUSED};

    fn op(opcode: u8) -> ZendOp {
        ZendOp {
            handler: 0,
            op1: 0,
            op2: 0,
            result: 0,
            extended_value: 0,
            lineno: 1,
            opcode,
            op1_type: IS_UNUSED,
            op2_type: IS_UNUSED,
            result_type: IS_UNUSED,
        }
    }

    #[test]
    fn constants_temporaries_and_jumps_become_cs_offsets() {
        // `$a = 1 + $b; jmp 0; return "s";` with one compiled variable
        // before it (`$b`, offset 80) and two temporaries.
        let mut add = op(crate::zend_op::op::ADD);
        add.op1_type = IS_CONST;
        add.op1 = 0;
        add.op2_type = IS_CV;
        add.op2 = ex_num_to_var(0);
        add.result_type = IS_TMP_VAR;
        add.result = 1;
        let mut jmp = op(crate::zend_op::op::JMP);
        jmp.op1 = 0;
        let mut ret = op(crate::zend_op::op::RETURN);
        ret.op1_type = IS_CONST;
        ret.op1 = 1;
        let block = pass_two(
            vec![add, jmp, ret],
            vec![Value::Int(1), Value::Str(php_runtime::ZStr::from("s"))],
            PassTwo {
                last_var: 1,
                generator: false,
                ..PassTwo::default()
            },
        );
        let ops = block.ops();
        // The temporary past the one compiled variable: slot 2, 112 bytes.
        assert_eq!(ops[0].result, 112);
        // A compiled variable is left as the compiler gave it.
        assert_eq!(ops[0].op2, 80);
        // SAFETY: ops of the block, their operands as `pass_two` made them.
        unsafe {
            assert_eq!(
                (*rt_constant(&raw const ops[0], ops[0].op1)).as_int(),
                Some(1)
            );
            let s = &*rt_constant(&raw const ops[2], ops[2].op1);
            assert_eq!(
                s.as_str().map(|z| z.as_bytes().to_vec()),
                Some(b"s".to_vec())
            );
            assert_eq!(
                op_jmp_addr(&raw const ops[1], ops[1].op1),
                &raw const ops[0]
            );
        }
        // The literals start 16-byte aligned after the 96 bytes of ops.
        let gap = block.literals().as_ptr() as usize - ops.as_ptr() as usize;
        assert_eq!(gap, 96);
    }

    #[test]
    fn a_generators_return_becomes_generator_return() {
        let block = pass_two(
            vec![op(crate::zend_op::op::RETURN)],
            Vec::new(),
            PassTwo {
                last_var: 0,
                generator: true,
                ..PassTwo::default()
            },
        );
        assert_eq!(block.ops()[0].opcode, crate::zend_op::op::GENERATOR_RETURN);
    }
}

/// `zend_live_range`: temporary `var` (a frame offset, its kind in the low
/// bits) is live from op `start` up to op `end`, so an exception thrown in
/// between frees it (`cleanup_live_vars`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveRange {
    /// `var`: `EX_NUM_TO_VAR` of the temporary, or'ed with its kind.
    pub var: u32,
    /// `start`.
    pub start: u32,
    /// `end`.
    pub end: u32,
}

/// `ZEND_LIVE_TMPVAR`.
pub const ZEND_LIVE_TMPVAR: u32 = 0;
/// `ZEND_LIVE_LOOP`.
pub const ZEND_LIVE_LOOP: u32 = 1;
/// `ZEND_LIVE_SILENCE`.
pub const ZEND_LIVE_SILENCE: u32 = 2;
/// `ZEND_LIVE_ROPE`.
pub const ZEND_LIVE_ROPE: u32 = 3;
/// `ZEND_LIVE_NEW`.
pub const ZEND_LIVE_NEW: u32 = 4;
/// `ZEND_LIVE_MASK`.
pub const ZEND_LIVE_MASK: u32 = 7;
/// `ZEND_FREE_ON_RETURN`.
const ZEND_FREE_ON_RETURN: u32 = 1;

/// `emit_live_range_raw`.
fn emit_live_range_raw(
    out: &mut Vec<LiveRange>,
    last_var: u32,
    var_num: u32,
    kind: u32,
    start: u32,
    end: u32,
) {
    debug_assert!(start < end);
    out.push(LiveRange {
        var: ex_num_to_var(last_var + var_num) | kind,
        start,
        end,
    });
}

/// Whether `opcode` is a call's start (`ZEND_INIT_*`, `ZEND_NEW`).
fn is_init_call(opcode: u8) -> bool {
    matches!(
        opcode,
        op::INIT_FCALL
            | op::INIT_FCALL_BY_NAME
            | op::INIT_NS_FCALL_BY_NAME
            | op::INIT_DYNAMIC_CALL
            | op::INIT_USER_CALL
            | op::INIT_METHOD_CALL
            | op::INIT_STATIC_METHOD_CALL
            | op::INIT_PARENT_PROPERTY_HOOK_CALL
            | op::NEW
    )
}

/// `emit_live_range`: the range of temporary `var_num` from its definition
/// at op `start` to its use at op `end`, by the kind of definition.
#[allow(clippy::cast_possible_truncation)]
fn emit_live_range(
    ops: &[ZendOp],
    out: &mut Vec<LiveRange>,
    last_var: u32,
    var_num: u32,
    mut start: u32,
    end: u32,
) {
    let def = &ops[start as usize];
    let kind = match def.opcode {
        // Never the first definition.
        op::ADD_ARRAY_ELEMENT | op::ADD_ARRAY_UNPACK | op::ROPE_ADD => return,
        // A boolean, a class, a `FAST_CALL`: nothing to destroy.
        op::JMPZ_EX
        | op::JMPNZ_EX
        | op::BOOL
        | op::BOOL_NOT
        | op::FETCH_CLASS
        | op::DECLARE_ANON_CLASS
        | op::FAST_CALL => {
            return;
        }
        op::BEGIN_SILENCE => {
            start += 1;
            ZEND_LIVE_SILENCE
        }
        // A rope's range includes the op that makes it.
        op::ROPE_INIT => ZEND_LIVE_ROPE,
        op::FE_RESET_R | op::FE_RESET_RW => {
            start += 1;
            ZEND_LIVE_LOOP
        }
        op::NEW => {
            // Not fully made until its constructor's call: a `NEW` range
            // up to that call, a temporary's after it.
            let orig_start = start;
            let mut level = 0;
            let mut at = start;
            while at + 1 < end {
                at += 1;
                start += 1;
                let o = ops[at as usize].opcode;
                if is_init_call(o) {
                    level += 1;
                } else if matches!(
                    o,
                    op::DO_FCALL | op::DO_FCALL_BY_NAME | op::DO_ICALL | op::DO_UCALL
                ) {
                    if level == 0 {
                        break;
                    }
                    level -= 1;
                }
            }
            emit_live_range_raw(
                out,
                last_var,
                var_num,
                ZEND_LIVE_NEW,
                orig_start + 1,
                start + 1,
            );
            if start + 1 == end {
                return;
            }
            start += 1;
            ZEND_LIVE_TMPVAR
        }
        op::COPY_TMP => {
            // Split: from the definition to the use in the "null" branch,
            // and from the "non-null" branch's start to its `FREE`.
            let rt_var_num = ex_num_to_var(last_var + var_num);
            if ops[end as usize].opcode != op::FREE {
                start += 1;
                emit_live_range_raw(out, last_var, var_num, ZEND_LIVE_TMPVAR, start, end);
                return;
            }
            let mut block_start = end as usize;
            while ops[block_start - 1].opcode == op::FREE {
                block_start -= 1;
            }
            if block_start as u32 != end {
                emit_live_range_raw(
                    out,
                    last_var,
                    var_num,
                    ZEND_LIVE_TMPVAR,
                    block_start as u32,
                    end,
                );
            }
            let mut use_at = end as usize;
            loop {
                use_at -= 1;
                let u = &ops[use_at];
                if u.opcode == op::COPY_TMP && u.result == rt_var_num {
                    emit_live_range_raw(out, last_var, var_num, ZEND_LIVE_TMPVAR, start + 1, end);
                    return;
                }
                if (u.op1_type & (IS_TMP_VAR | IS_VAR) != 0 && u.op1 == rt_var_num)
                    || (u.op2_type & (IS_TMP_VAR | IS_VAR) != 0 && u.op2 == rt_var_num)
                {
                    break;
                }
            }
            emit_live_range_raw(
                out,
                last_var,
                var_num,
                ZEND_LIVE_TMPVAR,
                start + 1,
                use_at as u32,
            );
            return;
        }
        _ => {
            start += 1;
            ZEND_LIVE_TMPVAR
        }
    };
    emit_live_range_raw(out, last_var, var_num, kind, start, end);
}

/// These ops only change their result, not make it.
fn is_fake_def(o: &ZendOp) -> bool {
    matches!(
        o.opcode,
        op::ROPE_ADD | op::ADD_ARRAY_ELEMENT | op::ADD_ARRAY_UNPACK
    )
}

/// These ops do not consume their first operand: something later frees it.
fn keeps_op1_alive(o: &ZendOp) -> bool {
    matches!(
        o.opcode,
        op::CASE
            | op::CASE_STRICT
            | op::SWITCH_LONG
            | op::SWITCH_STRING
            | op::MATCH
            | op::MATCH_ERROR
            | op::FETCH_LIST_R
            | op::FETCH_LIST_W
            | op::COPY_TMP
            | op::EXT_STMT
    )
}

/// `zend_calc_live_ranges`, at the end of `pass_two` (the operands already
/// frame offsets): each temporary's range from its definition to its last
/// use, walking the ops backwards; a loop variable freed early (`FREE_ON_RETURN`)
/// splits its range, the free's `op2` then the distance to the loop's end.
/// Sorted by start.
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn calc_live_ranges(ops: &mut [ZendOp], last_var: u32, t: u32) -> Vec<LiveRange> {
    const NONE: u32 = u32::MAX;
    let var_num_of = |var: u32| crate::zend_op::ex_var_to_num(var) - last_var;
    let mut last_use = vec![NONE; t as usize];
    let mut out = Vec::new();
    let mut opnum = ops.len() as u32;
    while opnum > 0 {
        opnum -= 1;
        let o = ops[opnum as usize];
        // `SEPARATE` redeclares its op1: not a definition here.
        if o.opcode == op::SEPARATE {
            continue;
        }
        if o.result_type & (IS_TMP_VAR | IS_VAR) != 0 && !is_fake_def(&o) {
            let var_num = var_num_of(o.result);
            let lu = last_use[var_num as usize];
            if lu != NONE {
                if opnum + 1 != lu {
                    emit_live_range(ops, &mut out, last_var, var_num, opnum, lu);
                }
                last_use[var_num as usize] = NONE;
            }
        }
        if o.op1_type & (IS_TMP_VAR | IS_VAR) != 0 {
            let var_num = var_num_of(o.op1);
            if last_use[var_num as usize] == NONE {
                if !keeps_op1_alive(&o) {
                    // `OP_DATA` is part of the op before it.
                    last_use[var_num as usize] = opnum - u32::from(o.opcode == op::OP_DATA);
                }
            } else if (o.opcode == op::FREE || o.opcode == op::FE_FREE)
                && o.extended_value & ZEND_FREE_ON_RETURN != 0
            {
                let mut jump_offset = 1usize;
                while {
                    let n = &ops[opnum as usize + jump_offset];
                    (n.opcode == op::FREE || n.opcode == op::FE_FREE)
                        && n.extended_value & ZEND_FREE_ON_RETURN != 0
                } {
                    jump_offset += 1;
                }
                if ops[opnum as usize + jump_offset].opcode == op::VERIFY_RETURN_TYPE {
                    jump_offset += 1;
                }
                // The free before an early return or break ends a range:
                // the rest of the loop is another.
                let opnum_last_use = last_use[var_num as usize];
                if opnum + jump_offset as u32 + 1 != opnum_last_use {
                    emit_live_range_raw(
                        &mut out,
                        last_var,
                        var_num,
                        if o.opcode == op::FE_FREE {
                            ZEND_LIVE_LOOP
                        } else {
                            ZEND_LIVE_TMPVAR
                        },
                        opnum + jump_offset as u32 + 1,
                        opnum_last_use,
                    );
                }
                last_use[var_num as usize] = opnum;
                let last = ops[opnum_last_use as usize];
                let mut dist = opnum_last_use - opnum;
                if last.extended_value & ZEND_FREE_ON_RETURN != 0 {
                    dist += last.op2;
                }
                ops[opnum as usize].op2 = dist;
            }
        }
        if o.op2_type & (IS_TMP_VAR | IS_VAR) != 0 {
            let var_num = var_num_of(o.op2);
            if o.opcode == op::FE_FETCH_R || o.opcode == op::FE_FETCH_RW {
                // A `FE_FETCH`'s op2 is a definition.
                let lu = last_use[var_num as usize];
                if lu != NONE {
                    if opnum + 1 != lu {
                        emit_live_range(ops, &mut out, last_var, var_num, opnum, lu);
                    }
                    last_use[var_num as usize] = NONE;
                }
            } else if last_use[var_num as usize] == NONE {
                last_use[var_num as usize] = opnum;
            }
        }
    }
    out.reverse();
    // `zend_sort` by start, if the reversal did not sort them.
    if out.windows(2).any(|w| w[0].start > w[1].start) {
        out.sort_by_key(|r| r.start);
    }
    out
}
