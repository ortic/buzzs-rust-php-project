// buzzs-rust-php-project - Copyright (c) 2026 git001 (Aleks)
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The bytecode cache: compiled scripts serialized to bytes and back, so
//! `opcache.file_cache` stores bytecode (as `zend_file_cache.c` does)
//! rather than source that has to be compiled again.
//!
//! An image is the string table, then the body ([`graph`]). The file
//! header around it (magic, system id, timestamp, checksum) belongs to
//! `php-opcache`'s file cache; [`format_id`] is the part of the system id
//! that names this encoding. As in php-src, the system id alone says
//! whether an entry is this build's (`zend_file_cache_script_load`
//! compares `info.system_id` with `zend_system_id`): an image carries no
//! version of its own.
//!
//! ref: `ext/opcache/zend_file_cache.c`

pub mod codec;
mod graph;

use crate::compiler::CompiledUnit;
use crate::persistence::PersistentDeclarations;
use codec::{DResult, DecodeError, EResult, Reader, Writer};

/// Identifies this encoding for the cache's system id: the engine version
/// (php-src's `PHP_VERSION`) and the build id (a hash of the engine's
/// sources, `build.rs`; php-src's `ZEND_EXTENSION_BUILD_ID` and
/// `ZEND_BIN_ID`). A cache directory shared by two builds keeps their
/// entries apart whenever the encoding of a type, the compiler, the
/// optimizer or the meaning of an op changed.
#[must_use]
pub fn format_id() -> String {
    format!(
        "phprust-bytecode-{}-{}",
        env!("CARGO_PKG_VERSION"),
        env!("PHPRUST_BUILD_ID")
    )
}

/// Splits an image made by [`Writer::finish`] into its string table and body.
fn unframe(image: &[u8]) -> DResult<(&[u8], &[u8])> {
    let (table_len, rest) = image
        .split_first_chunk::<8>()
        .ok_or(DecodeError("truncated header"))?;
    let table_len =
        usize::try_from(u64::from_le_bytes(*table_len)).map_err(|_| DecodeError("table size"))?;
    if table_len > rest.len() {
        return Err(DecodeError("string table exceeds image"));
    }
    Ok(rest.split_at(table_len))
}

/// Serializes a compiled unit.
///
/// # Errors
/// When the unit holds a value without a compile-time form (an object,
/// a resource or a reference); such a unit is not cached.
pub fn encode(unit: &CompiledUnit) -> EResult<Vec<u8>> {
    encode_after(&[], unit)
}

/// [`encode`]'s image after the bytes of `prefix`.
///
/// # Errors
/// As [`encode`].
pub fn encode_after(prefix: &[u8], unit: &CompiledUnit) -> EResult<Vec<u8>> {
    let mut w = Writer::new();
    graph::encode_unit(unit, &mut w)?;
    Ok(w.finish(prefix))
}

/// Reads a unit written by [`encode`]. The result shares nothing with
/// any other unit and has empty runtime caches.
///
/// # Errors
/// When the image is truncated or malformed.
pub fn decode(image: &[u8]) -> DResult<CompiledUnit> {
    let (table, body) = unframe(image)?;
    let mut r = Reader::new(table, body)?;
    let unit = graph::decode_unit(&mut r)?;
    r.expect_end()?;
    Ok(unit)
}

/// Serializes a preload image: the functions and classes an
/// `opcache.preload` script declared, and the units it compiled
/// (`zend_persist_script` of the `$PRELOAD$` script).
///
/// # Errors
/// When a declaration holds a value without a compile-time form (an
/// object, a resource or a reference); such an image is not stored.
pub fn encode_declarations(declarations: &PersistentDeclarations) -> EResult<Vec<u8>> {
    let mut w = Writer::new();
    graph::encode_declarations(declarations, &mut w)?;
    Ok(w.finish(&[]))
}

/// Reads a preload image written by [`encode_declarations`]. The result
/// shares nothing with the process that wrote it.
///
/// # Errors
/// When the image is truncated or malformed.
pub fn decode_declarations(image: &[u8]) -> DResult<PersistentDeclarations> {
    let (table, body) = unframe(image)?;
    let mut r = Reader::new(table, body)?;
    let declarations = graph::decode_declarations(&mut r)?;
    r.expect_end()?;
    Ok(declarations)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::optimizer::DEFAULT_OPTIMIZATION_LEVEL;
    use crate::compiler::{compile, CompileOptions};
    use std::rc::Rc;

    fn compile_src(src: &str, level: u32) -> CompiledUnit {
        let program =
            php_parser::parse(src.as_bytes(), &php_parser::ParseOptions::default()).expect("parse");
        let opts = CompileOptions {
            filename: "/app/test.php".into(),
            optimization_level: level,
            special_builtins: u32::MAX,
            ..CompileOptions::default()
        };
        compile(&program, Rc::from(src.as_bytes()), opts).expect("compile")
    }

    /// Covers every shared object kind: nested functions and closures
    /// (listed in two tables), classes with methods, constants, property
    /// defaults and hooks, enums with cases, attributes on constants and
    /// parameters, typed parameters with constant-expression defaults,
    /// static variables and constant arrays.
    const PROGRAM: &str = r"<?php
        namespace App;
        use Attribute;
        #[Attribute] class Marker { public function __construct(public string $why = 'x') {} }
        #[Marker('const')] const LIMIT = [1, 2, 'three' => 3.5, 'nested' => ['a', null, true]];
        interface Shape { public function area(): float; }
        trait Named { public function name(): string { return static::class; } }
        abstract class Base implements Shape {
            use Named;
            public const ORIGIN = ['x' => 0, 'y' => 0];
            protected static int $count = 0;
            public function __construct(protected readonly float $scale = 1.0 * 2) { static::$count++; }
        }
        final class Circle extends Base {
            public string $label { get => 'circle ' . $this->r; set => $value; }
            public function __construct(private float $r, #[Marker] int|string $id = PHP_INT_MAX) { parent::__construct(); }
            public function area(): float { return M_PI * $this->r ** 2 * $this->scale; }
        }
        enum Suit: string { case Hearts = 'H'; case Spades = 'S';
            public function color(): string { return match ($this) { self::Hearts => 'Red', self::Spades => 'Black' }; } }
        function outer(array $xs = LIMIT): \Closure {
            static $calls = 0; $calls++;
            function inner_declared(int $n): int { return $n * 2; }
            $k = 3;
            return fn(int $x) => $x * $k + inner_declared($x) + $calls;
        }
        $obj = new class(2) extends Base { public function area(): float { return 0.0; } };
        echo outer()(4), Suit::Hearts->color(), (new Circle(1.5))->area(), $obj->area();
        __halt_compiler(); trailing data
    ";

    /// An op array on C's ops whose operands, jumps or ranges point past
    /// its literals, frame or ops is refused (a cache miss), not run.
    #[test]
    fn zend_op_references_past_their_tables_are_refused() {
        use crate::zend_compile::TryCatch;
        use crate::zend_op::{ex_num_to_var, op, ZendOp, IS_CONST, IS_CV, IS_TMP_VAR, IS_UNUSED};
        use crate::zend_opcode::{pass_two, LiveRange, PassTwo};
        use php_runtime::{Value, ZStr};
        let mk = |opcode| ZendOp {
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
        };
        // `T0 = 1 + $b; jmp 0; return "s";`: one compiled variable, one
        // temporary.
        let mut add = mk(op::ADD);
        (add.op1_type, add.op1) = (IS_CONST, 0);
        (add.op2_type, add.op2) = (IS_CV, ex_num_to_var(0));
        (add.result_type, add.result) = (IS_TMP_VAR, 0);
        let jmp = mk(op::JMP);
        let mut ret = mk(op::RETURN);
        (ret.op1_type, ret.op1) = (IS_CONST, 1);
        let block = pass_two(
            vec![add, jmp, ret],
            vec![Value::Int(1), Value::Str(ZStr::from("s"))],
            PassTwo {
                last_var: 1,
                generator: false,
                ..PassTwo::default()
            },
        );
        let ops = block.ops().to_vec();
        let literals = block.literals().to_vec();
        let check = |ops: &[ZendOp], tc: &[TryCatch], lr: &[LiveRange]| {
            graph::zend_ops_in_range(ops, &literals, 1, 1, tc, lr)
        };
        let ok_lr = LiveRange {
            var: ex_num_to_var(1),
            start: 1,
            end: 2,
        };
        assert!(check(&ops, &[], &[ok_lr]));
        let bad = |f: &dyn Fn(&mut [ZendOp])| {
            let mut ops = ops.clone();
            f(&mut ops);
            check(&ops, &[], &[])
        };
        assert!(!bad(&|o| o[0].op1 += 32), "constant past the literals");
        assert!(!bad(&|o| o[0].op1 += 8), "constant inside a literal");
        assert!(!bad(&|o| o[0].op2 = ex_num_to_var(1)), "compiled variable");
        assert!(!bad(&|o| o[0].result = ex_num_to_var(2)), "temporary");
        assert!(!bad(&|o| o[1].op1 = 64), "jump past the ops");
        assert!(!bad(&|o| o[1].op1 = 16), "jump inside an op");
        let frameless = |o: &mut [ZendOp]| {
            o[1] = mk(op::FRAMELESS_ICALL_1);
            o[1].extended_value = 1000;
        };
        assert!(!bad(&frameless), "frameless function");
        let try_past = TryCatch {
            try_op: 3,
            ..TryCatch::default()
        };
        assert!(!check(&ops, &[try_past], &[]), "try past the ops");
        let lr_past = LiveRange {
            var: ex_num_to_var(2),
            ..ok_lr
        };
        assert!(!check(&ops, &[], &[lr_past]), "live range past the frame");
    }

    #[test]
    fn units_roundtrip_byte_for_byte() {
        for level in [0, DEFAULT_OPTIMIZATION_LEVEL] {
            let unit = compile_src(PROGRAM, level);
            let image = encode(&unit).expect("encode");
            let back = decode(&image).expect("decode");
            let again = encode(&back).expect("re-encode");
            assert_eq!(image, again, "level {level}: re-encoding differs");
            assert_eq!(back.anon_end, unit.anon_end);
            assert_eq!(back.meta, unit.meta);
            assert_eq!(back.warnings, unit.warnings);
        }
    }

    #[test]
    fn decoded_units_keep_shared_identity() {
        let unit = compile_src(PROGRAM, DEFAULT_OPTIMIZATION_LEVEL);
        let back = decode(&encode(&unit).expect("encode")).expect("decode");
        // The unit's table is the main op array's table.
        assert!(Rc::ptr_eq(&back.decls, &back.main.code.decls));
        // A function declared inside `outer` is in `outer`'s table and in
        // the unit's table: both must be the same decoded function.
        let unit_fns = back.decls.functions.borrow();
        let outer = unit_fns
            .iter()
            .find(|f| f.name.as_bytes().eq_ignore_ascii_case(b"app\\outer"))
            .expect("outer");
        let nested = outer.code.decls.functions.borrow();
        assert!(!nested.is_empty(), "outer declares functions");
        for f in nested.iter() {
            assert!(
                unit_fns.iter().any(|g| Rc::ptr_eq(f, g)),
                "nested {:?} is not shared with the unit table",
                String::from_utf8_lossy(f.name.as_bytes())
            );
        }
        // Runtime state starts empty.
        assert!(back.main.statics.borrow().is_empty());
    }

    #[test]
    fn truncated_images_and_garbage_are_rejected() {
        let unit = compile_src("<?php echo 1 + 2;", 0);
        let mut image = encode(&unit).expect("encode");
        assert!(decode(&image).is_ok());
        assert!(decode(&image[..image.len() - 1]).is_err());
        assert!(decode(&[]).is_err());
        // A string table said to be longer than the image.
        image[7] ^= 0xff;
        assert_eq!(
            decode(&image).err(),
            Some(DecodeError("string table exceeds image"))
        );
    }
}
