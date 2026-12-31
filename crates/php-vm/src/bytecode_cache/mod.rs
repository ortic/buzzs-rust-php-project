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

pub mod body;
pub mod codec;
pub(crate) mod for_all;
mod graph;
mod lists;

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
    encode_in_two(prefix, unit).map(|e| e.image.concat())
}

/// A unit encoded by [`encode_in_two`].
#[derive(Debug)]
pub struct Encoded {
    /// [`encode_after`]'s bytes, in two parts.
    pub image: [Vec<u8>; 2],
    /// Where each op array is in the image.
    pub bodies: body::Bodies,
}

/// [`encode_after`], the image in two parts, one to follow the other.
///
/// # Errors
/// As [`encode`].
pub fn encode_in_two(prefix: &[u8], unit: &CompiledUnit) -> EResult<Encoded> {
    let mut w = Writer::new();
    let bodies = graph::encode_unit(unit, &mut w)?;
    let (head, body) = w.finish_in_two(prefix);
    let image = [head, body];
    // The functions are read from it one by one, when it is too late for an
    // error ([`body`]).
    #[cfg(debug_assertions)]
    crate::kept_heap::of_a_script(|| {
        php_memlimit::persistent(|| {
            let arrays = php_runtime::kept_array_count();
            let back = decode(&image.concat()[prefix.len()..]);
            assert!(back.is_ok(), "{}: {back:?}", unit.main.code.filename);
            // SAFETY: the unit that has them is dropped here.
            unsafe { php_runtime::free_kept_arrays(arrays) };
        });
    });
    Ok(Encoded { image, bodies })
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

/// [`decode`], but leaves the op array of each function where it is until it
/// is first needed ([`body`]).
///
/// # Errors
/// When what is read now is truncated or malformed, or the place was given up.
///
/// # Safety
/// `place.image` was written by [`encode`] (of this build) or read back by
/// [`decode`] before; it can be read and is not written while
/// `place.is_current` answers `true` for `place.generation`, and stays mapped
/// for the life of the process.
pub unsafe fn decode_in_place(place: body::Place) -> DResult<CompiledUnit> {
    php_memlimit::note_loading();
    php_memlimit::persistent(|| {
        // SAFETY: the caller's.
        let image = unsafe { body::SharedImage::new(place) };
        image.read(|table, body, counted| {
            let mut r = Reader::asking(table, body, counted, true);
            let unit = graph::decode_unit_in_place(&mut r, image.clone())?;
            r.expect_end()?;
            Ok(unit)
        })
    })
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

/// The strings `declarations` hold at an address in `range`, by what
/// [`encode_declarations`] comes across until it is done or refuses one.
#[cfg(debug_assertions)]
pub(crate) fn strings_within(
    declarations: &PersistentDeclarations,
    range: std::ops::Range<usize>,
) -> Vec<String> {
    let mut w = Writer::new();
    w.watch(range);
    let _ = graph::encode_declarations(declarations, &mut w);
    w.watched()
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
    use crate::func::Fun;
    use crate::zend_opcode::Blocks;
    use std::ptr::NonNull;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A unit compiled as the script cache compiles one: its constant
    /// values persisted (`zend_persist_zval`, every string interned), as
    /// they decode.
    fn compile_src(src: &str, level: u32) -> CompiledUnit {
        let program =
            php_parser::parse(src.as_bytes(), &php_parser::ParseOptions::default()).expect("parse");
        let opts = CompileOptions {
            filename: "/app/test.php".into(),
            optimization_level: level,
            special_builtins: u32::MAX,
            ..CompileOptions::default()
        };
        let _persist = crate::zend_opcode::PersistImmutableLiterals::new(true);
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
        assert!(!bad(&|o| o[2].op2 = 2), "return op2 past last_var");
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
        assert!(crate::func::Handle::ptr_eq(
            &back.decls,
            &back.main.code.decls
        ));
        // A function declared inside `outer` is in `outer`'s table and in
        // the unit's table: both must be the same decoded function.
        let unit_fns = &back.decls.functions;
        let outer = unit_fns
            .iter()
            .find(|f| f.name.as_bytes().eq_ignore_ascii_case(b"app\\outer"))
            .expect("outer");
        let nested = &outer.code.decls.functions;
        assert!(!nested.is_empty(), "outer declares functions");
        for f in nested.iter() {
            assert!(
                unit_fns.iter().any(|g| crate::func::Fun::ptr_eq(f, g)),
                "nested {:?} is not shared with the unit table",
                String::from_utf8_lossy(f.name.as_bytes())
            );
        }
        // Runtime state starts empty.
        assert!(back.main.statics().borrow().is_empty());
    }

    /// `image` as a segment of its own holds it, at the generation 7.
    fn placed(image: Vec<u8>, is_current: fn(i64) -> bool) -> body::Place {
        body::Place {
            image: std::ptr::NonNull::from(Vec::leak(image)),
            generation: 7,
            is_current,
            blocks: None,
        }
    }

    /// The blocks of all tests: key, address and length.
    static MADE: std::sync::Mutex<Vec<(usize, usize, usize)>> = std::sync::Mutex::new(Vec::new());
    fn find(key: usize) -> Option<NonNull<u8>> {
        let made = MADE.lock().unwrap();
        let &(_, at, _) = made.iter().find(|m| m.0 == key)?;
        NonNull::new(std::ptr::with_exposed_provenance_mut(at))
    }
    /// Pages of its own, which nobody can write to once it is made, as with
    /// `opcache.protect_memory=1`: who does, if only what is there already,
    /// ends the tests with a SIGSEGV.
    #[allow(clippy::unnecessary_wraps)] // as `Blocks::share` is
    fn share(
        _: i64,
        key: usize,
        len: usize,
        write: &mut dyn FnMut(NonNull<u8>),
    ) -> Option<NonNull<u8>> {
        let len = len.next_multiple_of(PAGE);
        let layout = std::alloc::Layout::from_size_align(len, PAGE).unwrap();
        // SAFETY: not empty.
        let block = NonNull::new(unsafe { std::alloc::alloc_zeroed(layout) }).unwrap();
        write(block);
        read_only(block, len, true);
        let at = block.as_ptr().expose_provenance();
        MADE.lock().unwrap().push((key, at, len));
        Some(block)
    }
    /// (Or several.)
    const PAGE: usize = 1 << 16;

    fn read_only(block: NonNull<u8>, len: usize, is: bool) {
        #[cfg(unix)]
        {
            let write = if is { 0 } else { libc::PROT_WRITE };
            // SAFETY: a leaked block of whole pages.
            let r = unsafe { libc::mprotect(block.as_ptr().cast(), len, libc::PROT_READ | write) };
            assert_eq!(r, 0, "mprotect");
        }
        #[cfg(not(unix))]
        let _ = (block, len, is);
    }

    /// What a restart does to the blocks of the image at `place`: the memory
    /// is others'.
    fn restart(place: body::Place) {
        let within = place.image.cast::<u8>().addr().get();
        let within = within..within + place.image.len();
        for &(key, at, len) in MADE.lock().unwrap().iter() {
            if within.contains(&key) {
                let block = NonNull::new(std::ptr::with_exposed_provenance_mut::<u8>(at)).unwrap();
                read_only(block, len, false);
                // SAFETY: the leaked block; nothing looks at it from here on.
                unsafe { block.write_bytes(0xa5, len) };
            }
        }
    }

    fn blocks() -> Blocks {
        static NEXT: AtomicU32 = AtomicU32::new(1 << 31);
        static FUNCTIONS: AtomicU32 = AtomicU32::new(1);
        Blocks {
            find,
            share,
            same: |_| false,
            numbers: |n| Some(NEXT.fetch_add(n, Ordering::Relaxed)),
            functions: |n| Some(FUNCTIONS.fetch_add(n, Ordering::Relaxed)),
        }
    }

    /// The functions of a unit, those of its classes too.
    fn all_functions(unit: &CompiledUnit) -> Vec<Fun> {
        let mut all = unit.decls.functions.to_vec();
        for class in unit.decls.classes.iter() {
            all.extend(class.methods.iter().map(|m| m.func.clone()));
        }
        all
    }

    /// What one reader makes of the parameters and return types is every
    /// later one's, and the unit is the one read without.
    #[test]
    fn parameters_are_made_once_for_all_readers() {
        let source = "<?php namespace N; interface I {}
        class A implements I {
            function m(self $a, ?I $longer_name = null, string|int $s = 'a longer default'): ?static {}
            function n(/** a comment */ array $e = [], float $f = 1.5, bool &...$rest): (I&\\Countable)|null {}
            function code($x = PHP_INT_SIZE . 'x' . self::class): I {}
            function attribute(#[\\SensitiveParameter] A $y): void {}
        }
        function g(A $a, I&\\Countable $b, iterable $c = [], $d = -1): \\Some\\Other\\Name {}
        function none() {}";
        let image = encode(&compile_src(source, 0)).expect("encode");
        let own = decode(&image).expect("decode");
        let mut place = placed(image.clone(), |g| g == 7);
        place.blocks = Some(blocks());
        // SAFETY: the image was leaked, and nothing writes it.
        let read = || unsafe { decode_in_place(place) }.expect("decode");
        let units = [read(), read()];
        let [first, second] = units.each_ref().map(all_functions);
        assert_eq!(first.len(), 6);
        for ((f, g), private) in first.iter().zip(&second).zip(all_functions(&own)) {
            let name = f.name.to_string_lossy();
            assert_eq!(format!("{:?}", f.params), format!("{:?}", private.params));
            assert_eq!(f.return_type, private.return_type, "{name}");
            let shared = !matches!(name.as_ref(), "code" | "attribute");
            let same = std::ptr::eq(f.params.as_ptr(), g.params.as_ptr());
            assert_eq!(same, shared, "{name}");
            if let (Some(a), Some(b)) = (&f.return_type, &g.return_type) {
                assert!(std::ptr::eq(&raw const **a, &raw const **b), "{name}");
                assert_eq!(
                    a.class_refs(),
                    private.return_type.as_ref().unwrap().class_refs()
                );
            }
            for p in f.params.iter().filter_map(|p| p.ty.as_ref()) {
                assert_eq!(p.lc_cache.get().is_some(), shared, "nothing to add later");
            }
        }
        // (Not the image's bytes: a string read in place has other flags.)
        let [one, other] = units.each_ref().map(|u| encode(u).expect("encode"));
        assert!(one == other, "the units differ");
        // The units go after a restart.
        restart(place);
        drop((first, second, units));
    }

    /// The functions one reader makes are every later one's, nothing writes
    /// them, and what each thread has of its own of them goes when they do.
    #[test]
    #[allow(clippy::too_many_lines)] // a script and what holds for its functions
    fn functions_are_made_once_for_all_readers() {
        let source = "<?php namespace N; trait T { function t() { static $n = 0; return ++$n; } }
        class A { use T;
            /** a comment that is long enough */
            function m(self $a, int ...$more): ?static { return $a; }
            function many() { $a = $b = $c = $d = $e = $f = $g = $h = $i = $the_last_one = 1;
                return compact('a', 'the_last_one') + [$b, $c, $d, $e, $f, $g, $h, $i]; }
            #[\\Deprecated] function attribute() {}
            function names_a_class() { return new class { function inner() { return 1; } }; }
        }
        interface I { function nothing(string $of = 'a default'): iterable; }
        function counts(int $by) { static $n = 0, $list = [], $s = 'a longer string'; return $n += $by; }
        function not_plain() { static $n = [1, 2]; return $n; }
        function outer($x) {
            $f = function () use ($x, &$y) { return fn () => $x . $y; };
            function declared() { return 'declared'; }
            return $f;
        }";
        let image = encode(&compile_src(source, 0)).expect("encode");
        let len = image.len();
        let own = decode(&image).expect("decode");
        let mut place = placed(image, |g| g == 7);
        place.blocks = Some(blocks());
        // SAFETY: the image was leaked, and nothing writes it.
        let read = || unsafe { decode_in_place(place) }.expect("decode");
        let units = [read(), read()];
        let [first, second] = units.each_ref().map(all_functions);
        let private = all_functions(&own);
        assert_eq!(first.len(), private.len());
        for ((f, g), p) in first.iter().zip(&second).zip(&private) {
            let name = f.name.to_string_lossy();
            let shared = !matches!(&*name, "attribute" | "names_a_class" | "N\\not_plain");
            assert_eq!(f.is_for_all(), shared, "{name}");
            assert_eq!(Fun::ptr_eq(f, g), shared, "{name}");
            assert!(!p.is_for_all());
            // The same function in every way.
            assert_eq!(format!("{:?}", f.params), format!("{:?}", p.params));
            assert_eq!(format!("{:?}", f.uses), format!("{:?}", p.uses));
            assert_eq!(
                format!("{:?}", f.doc_comment),
                format!("{:?}", p.doc_comment)
            );
            assert_eq!(format!("{:?}", f.class_name), format!("{:?}", p.class_name));
            assert_eq!(f.return_type, p.return_type, "{name}");
            assert_eq!((f.flags, f.required), (p.flags, p.required), "{name}");
            assert_eq!((f.line_start, f.line_end), (p.line_start, p.line_end));
            assert_eq!(f.call_shape(), p.call_shape(), "{name}");
            assert_eq!(f.has_statics(), p.has_statics(), "{name}");
            assert_eq!(f.code.decls.functions.len(), p.code.decls.functions.len());
            assert_eq!(
                format!("{:?}", f.code.cv_names),
                format!("{:?}", p.code.cv_names)
            );
            for cv in &p.code.cv_names {
                let (at, there) = (
                    p.code.cv_named(cv.as_bytes()),
                    f.code.cv_named(cv.as_bytes()),
                );
                assert!(at.is_some() && at == there, "{name}: {cv:?}");
            }
            assert_eq!(f.code.cv_named(b"no such variable"), None);
            // Its own op array, where the table says, with its own variables.
            assert!(!f.was_used());
            let (oa, other) = (f.zend_op_array(), p.zend_op_array());
            assert_eq!(oa.is_some(), other.is_some(), "{name}");
            if let (Some(oa), Some(other)) = (oa, other) {
                assert!(std::ptr::eq(oa, f.zend_op_array().unwrap()));
                assert_eq!(oa.block.ops().len(), other.block.ops().len());
                assert!(f.mark_used(3) && !f.mark_used(3) && f.was_used());
                f.clear_mark();
                f.statics().borrow_mut().push(None);
                assert_eq!(g.statics().borrow().len(), usize::from(shared));
                f.clear_statics();
            }
            assert!(!f.was_used() && f.statics().borrow().is_empty());
        }
        let [one, other] = units.each_ref().map(|u| encode(u).expect("encode"));
        assert!(one == other, "the units differ");
        // Another reader has the same functions, and op arrays of its own.
        let addresses = |unit: &CompiledUnit| {
            let counts = |f: &&Fun| f.name.as_bytes().ends_with(b"counts");
            let f = unit.decls.functions.iter().find(counts).expect("counts");
            let oa = f.zend_op_array().expect("on C's ops");
            (Fun::as_ptr(f).addr(), std::ptr::from_ref(oa).addr())
        };
        let (at, blocks) = (place.image.expose_provenance().get(), place.blocks);
        let there = std::thread::scope(|s| {
            let other = s.spawn(move || {
                let image = std::ptr::with_exposed_provenance_mut::<u8>(at);
                let image = std::ptr::slice_from_raw_parts_mut(image, len);
                let place = body::Place {
                    image: NonNull::new(image).unwrap(),
                    generation: 7,
                    is_current: |g| g == 7,
                    blocks,
                };
                // SAFETY: as above.
                addresses(&unsafe { decode_in_place(place) }.expect("decode"))
            });
            other.join().unwrap()
        });
        let here = addresses(&units[0]);
        assert!(there.0 == here.0 && there.1 != here.1);
        // The units go after a restart.
        restart(place);
        assert!(!for_all::sweep(), "the units are there");
        drop((first, second, units));
        assert!(for_all::sweep(), "op arrays of units that went");
        assert!(!for_all::sweep());
        for_all::give_up();
    }

    /// What one reader makes of a function, its ops, literals and constant
    /// arrays, is every later one's.
    #[test]
    fn op_blocks_are_made_once_for_all_readers() {
        let source = "<?php function f($a) {
            $x = ['one' => [1, 2, 'a longer string'], 'the second key' => [], 3 => 1.5];
            return $a . 'a string of the function' . count($x);
        }";
        let image = encode(&compile_src(source, 0)).expect("encode");
        let mut place = placed(image, |g| g == 7);
        place.blocks = Some(Blocks {
            same: |_| true,
            ..blocks()
        });
        let read = || {
            // SAFETY: the image was leaked, and nothing writes it.
            let unit = unsafe { decode_in_place(place) }.expect("decode");
            let f = unit.decls.functions[0].clone();
            let block = &f.zend_op_array().expect("on C's ops").block;
            assert!(block.is_shared());
            let array = |v: &php_runtime::Value| v.as_array().cloned();
            let array = block.literals().iter().find_map(array).expect("an array");
            (block.ops().as_ptr(), array, encode(&unit).expect("encode"))
        };
        let (first, second) = (read(), read());
        assert_eq!(first.0, second.0);
        assert_eq!(first.2, second.2);
        let within = |a: &php_runtime::ZArray| {
            let at = std::ptr::from_ref(&**a).addr();
            let made = MADE.lock().unwrap();
            made.iter()
                .any(|&(_, from, len)| (from..from + len).contains(&at))
        };
        for a in [first.1, second.1] {
            assert!(a.is_immutable() && within(&a));
            assert_eq!(a.len(), 3);
            let one = a.iter().next().and_then(|(_, v)| v.as_array().cloned());
            let one = one.expect("the array in it");
            assert!(one.is_immutable() && within(&one));
            assert_eq!(one.len(), 3);
        }
    }

    /// Every op array of the unit left in the image, until it is asked for;
    /// then the unit is the one read in one go.
    #[test]
    fn units_read_in_place_are_the_same_unit() {
        for level in [0, DEFAULT_OPTIMIZATION_LEVEL] {
            let unit = compile_src(PROGRAM, level);
            let image = encode(&unit).expect("encode");
            // (Where no string can stay: a string that does is an interned
            // one when it is encoded again.)
            let mut place = placed([&[0; 4], &image[..]].concat(), |g| g == 7);
            // SAFETY: within the leaked bytes.
            place.image = std::ptr::NonNull::from(unsafe { &place.image.as_ref()[4..] });
            // SAFETY: the image was leaked, and nothing writes it.
            let back = unsafe { decode_in_place(place) }.expect("decode");
            for f in back.decls.functions.iter() {
                assert!(
                    format!("{:?}", f.code.zend).starts_with('('),
                    "not read yet"
                );
            }
            let again = encode(&back).expect("re-encode");
            assert_eq!(image, again, "level {level}: re-encoding differs");
            for f in back.decls.functions.iter() {
                let oa = f.zend_op_array().expect("on C's ops");
                assert!(
                    std::ptr::eq(oa.arg_info.as_ptr(), f.params.as_ptr()),
                    "one parameter list"
                );
                assert!(oa.statics_of.is_null() || oa.statics_of == Fun::as_ptr(f));
            }
        }
    }

    /// A compiled unit leaves the op arrays nothing asked for to its image;
    /// the others stay where those who asked found them.
    #[test]
    fn a_compiled_unit_leaves_what_nothing_asked_for() {
        for level in [0, DEFAULT_OPTIMIZATION_LEVEL] {
            let unit = compile_src(PROGRAM, level);
            let Encoded { image, bodies } = encode_in_two(&[0; 4], &unit).expect("encode");
            let image = image.concat();
            let functions = &unit.decls.functions;
            let left = || functions.iter().filter(|f| f.code.zend.is_left()).count();
            assert_eq!(left(), 0);
            let asked = std::ptr::from_ref(functions[0].zend_op_array().expect("on C's ops"));
            let mut place = placed(image.clone(), |g| g == 7);
            // (Where no string can stay, as above.)
            // SAFETY: within the leaked bytes.
            place.image = std::ptr::NonNull::from(unsafe { &place.image.as_ref()[4..] });
            // SAFETY: the unit's image, which was leaked and nothing writes.
            unsafe { bodies.leave_unasked(place) };
            assert_eq!(left(), functions.len() - 1);
            assert!(!functions[0].code.zend.is_left());
            assert_eq!(encode(&unit).expect("again"), image[4..], "level {level}");
            assert_eq!(left(), 0, "read by the encoder");
            for f in functions.iter() {
                let oa = f.zend_op_array().expect("on C's ops");
                assert!(
                    std::ptr::eq(oa.arg_info.as_ptr(), f.params.as_ptr()),
                    "one parameter list"
                );
                assert!(oa.statics_of.is_null() || oa.statics_of == Fun::as_ptr(f));
            }
            let still = functions[0].zend_op_array().expect("on C's ops");
            assert!(std::ptr::eq(asked, still));
        }
    }

    /// Doc comments are not copied out of an image that stays, and are what
    /// they were in one that is copied.
    #[test]
    fn long_strings_stay_in_the_image() {
        let src = "<?php /** a comment longer than a word \u{e4} */ function f() {}\n\
                   class C { /** another one, of the method */ function M() {} }";
        let unit = compile_src(src, 0);
        let image = encode(&unit).expect("encode");
        let docs = |u: &CompiledUnit| {
            let f = u.decls.functions[0].doc_comment.clone();
            let m = u.decls.classes[0].methods[0].func.doc_comment.clone();
            [f.expect("comment"), m.expect("comment")]
        };
        let copied = docs(&decode(&image).expect("decode"));
        let place = placed(image, |_| true);
        // SAFETY: the image was leaked, and nothing writes it.
        let kept = docs(&unsafe { decode_in_place(place) }.expect("decode"));
        for ((a, b), was) in copied.iter().zip(&kept).zip(&docs(&unit)) {
            assert_eq!(
                (a.as_bytes(), b.as_bytes()),
                (was.as_bytes(), was.as_bytes())
            );
            assert_eq!(b.hash_value(), a.hash_value());
            assert_eq!(b.is_valid_utf8(), was.is_valid_utf8());
            assert!(a.is_counted() && !b.is_counted() && !b.is_permanent());
        }
    }

    /// A run-time cache longer than what is left of the function's bytes.
    #[test]
    fn a_function_with_many_calls_is_read_in_place() {
        use std::fmt::Write as _;
        let mut src = String::from("<?php function f($o) {");
        for i in 0..500 {
            let _ = write!(src, "$o->m{i}(C{i}::X, g{i}());");
        }
        let unit = compile_src(&(src + "}"), DEFAULT_OPTIMIZATION_LEVEL);
        let image = encode(&unit).expect("encode");
        // SAFETY: the image was leaked, and nothing writes it.
        let back = unsafe { decode_in_place(placed(image.clone(), |g| g == 7)) };
        assert_eq!(encode(&back.expect("decode")).expect("again"), image);
    }

    /// Bytes of another generation than the unit's are not used.
    #[test]
    fn an_image_given_up_is_not_read() {
        thread_local! {
            static NOW: std::cell::Cell<i64> = const { std::cell::Cell::new(7) };
        }
        let unit = compile_src(PROGRAM, 0);
        let place = placed(encode(&unit).expect("encode"), |g| NOW.get() == g);
        // SAFETY: the image was leaked, and nothing writes it.
        let image = unsafe { body::SharedImage::new(place) };
        assert_eq!(image.read(|_, _, _| Ok(1)).ok(), Some(1));
        // Given up while it is read, and before.
        let r = image.read(|_, _, _| {
            NOW.set(8);
            Ok(1)
        });
        assert!(r.is_err());
        assert!(image.read(|_, _, _| Ok(1)).is_err());
        // SAFETY: as above.
        assert!(unsafe { decode_in_place(place) }.is_err());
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
