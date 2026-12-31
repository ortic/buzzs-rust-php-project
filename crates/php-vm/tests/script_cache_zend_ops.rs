// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! A script the script cache keeps as an image (the form its shared
//! segment and its file cache hold) keeps its op arrays on C's ops, as
//! opcache keeps C's op arrays with the persistent script: a VM that reads
//! the image back (another thread's, another process's) runs them, with
//! the output of the request that compiled it. So does every request a
//! preload image starts.
//!
//! The script cache here is a stand-in for opcache: the compile hook
//! compiles a file as opcache does (its parse kept, then C's ops:
//! `Vm::compile_zend_ops_for_cache`) and keeps its image
//! (`bytecode_cache::encode`); every later compile or include of the file,
//! in any VM, is served from the image (`bytecode_cache::decode`).
//! Expected output from `/usr/bin/php8.5 -d memory_limit=1G`.

use php_runtime::ZStr;
use php_vm::compiler::CompiledUnit;
use php_vm::include::CompileOutcome;
use php_vm::{Vm, VmOptions, VmResult};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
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

thread_local! {
    /// The kept images, by file name.
    static IMAGES: RefCell<HashMap<Vec<u8>, Vec<u8>>> = RefCell::new(HashMap::new());
    /// Each compile (`false`) or read back (`true`): the file's base name
    /// and the op arrays on C's ops its unit holds.
    static EVENTS: RefCell<Vec<(bool, String, usize)>> = const { RefCell::new(Vec::new()) };
}

fn base_name(filename: &ZStr) -> String {
    let path = String::from_utf8_lossy(filename.as_bytes()).into_owned();
    path.rsplit('/').next().unwrap_or_default().to_string()
}

/// The op arrays on C's ops a unit holds: its main code's, its functions'
/// and closures', its classes' methods'.
fn zend_op_arrays(unit: &CompiledUnit) -> usize {
    let functions = unit
        .decls
        .functions
        .iter()
        .filter(|f| f.code.has_zend_op_array())
        .count();
    let methods = unit
        .decls
        .classes
        .iter()
        .flat_map(|c| c.methods.iter())
        .filter(|m| m.func.code.has_zend_op_array())
        .count();
    usize::from(unit.main.code.has_zend_op_array()) + functions + methods
}

/// The unit of `filename` read back from its image, installed.
fn from_image(vm: &mut Vm, filename: &ZStr) -> Option<Rc<CompiledUnit>> {
    let image = IMAGES.with(|i| i.borrow().get(filename.as_bytes()).cloned())?;
    let unit = Rc::new(php_vm::bytecode_cache::decode(&image).expect("the image reads back"));
    // Read back whole: written again, it is the same image.
    assert_eq!(
        php_vm::bytecode_cache::encode(&unit).expect("encode again"),
        image
    );
    if !vm.install_cached_unit(&unit, filename) {
        return None;
    }
    EVENTS.with(|e| {
        e.borrow_mut()
            .push((true, base_name(filename), zend_op_arrays(&unit)));
    });
    Some(unit)
}

fn compile_and_keep(
    vm: &mut Vm,
    src: Rc<[u8]>,
    filename: &ZStr,
    skip_shebang: bool,
) -> VmResult<CompileOutcome> {
    if let Some(unit) = from_image(vm, filename) {
        return Ok(CompileOutcome::Ok(unit));
    }
    vm.keep_next_parse_for_cache();
    let out = vm.with_ignore_other_files(|vm| {
        vm.compile_source_default(src.clone(), filename, false, skip_shebang)
    })?;
    if let CompileOutcome::Ok(unit) = &out {
        vm.compile_zend_ops_for_cache(unit, &src, filename);
        let image = php_vm::bytecode_cache::encode(unit).expect("the unit has an image");
        IMAGES.with(|i| i.borrow_mut().insert(filename.as_bytes().to_vec(), image));
        EVENTS.with(|e| {
            e.borrow_mut()
                .push((false, base_name(filename), zend_op_arrays(unit)));
        });
    }
    Ok(out)
}

fn kept_unit(vm: &mut Vm, filename: &ZStr) -> VmResult<Option<Rc<CompiledUnit>>> {
    Ok(from_image(vm, filename))
}

struct Tree(PathBuf);

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tree(name: &str, files: &[(&str, &str)]) -> Tree {
    let dir = std::env::temp_dir().join(format!(
        "php-vm-script-cache-zend-ops-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    for (f, body) in files {
        std::fs::write(dir.join(f), body).expect("write");
    }
    Tree(dir.canonicalize().expect("canonical temp dir"))
}

/// One request in a VM of its own: `main.php` of `dir`.
fn request(dir: &Path) -> String {
    let sink = Sink::default();
    let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
    let main = dir.join("main.php");
    let src = std::fs::read(&main).expect("main.php");
    let path = ZStr::from(main.to_str().expect("UTF-8 path"));
    let r = vm.run_main(&src, &path);
    let status = vm.shutdown(r);
    drop(vm);
    let output = String::from_utf8(sink.0.borrow().clone()).expect("UTF-8 output");
    assert_eq!(status, 0, "{output}");
    output
}

/// A function's static variables, a `switch` jump table, `try`/`catch`/
/// `finally`, a class with a promoted constructor property and a static
/// factory, a closure binding by reference, an arrow function, and
/// literals of every kind, `\0` included.
const LIB: &str = r#"<?php
function counter() { static $n = 0; return ++$n; }
function pick($k) {
    switch ($k) { case 'a': return 1; case 'b': return 2; default: return 0; }
}
function guarded($x) {
    try {
        if ($x) { throw new RuntimeException("boom"); }
        return "ok";
    } catch (RuntimeException $e) {
        return "caught " . $e->getMessage();
    } finally {
        echo "finally\n";
    }
}
class Shape {
    public function __construct(private float $r) {}
    public function area(): float { return 3.0 * $this->r * $this->r; }
    public static function unit(): static { return new static(1.0); }
}
$total = 10;
$add = function ($a) use (&$total) { $total += $a; return $total; };
$double = fn($x) => $x * 2;
$keys = ['k' => "v\0w", 'n' => [1, 2.5, true, null]];
return [$add, $double, $keys];
"#;

const MAIN: &str = r"<?php
[$add, $double, $keys] = require __DIR__ . '/lib.php';
echo counter(), counter(), counter(), PHP_EOL;
echo pick('a'), pick('b'), pick('z'), PHP_EOL;
echo guarded(false), PHP_EOL, guarded(true), PHP_EOL;
echo Shape::unit()->area(), ' ', (new Shape(2))->area(), PHP_EOL;
echo $add(5), ' ', $add(1), ' ', $double(21), PHP_EOL;
var_dump($keys);
";

const EXPECTED: &str = "123\n120\nfinally\nok\nfinally\ncaught boom\n3 12\n15 16 42\n\
                        array(2) {\n  [\"k\"]=>\n  string(3) \"v\0w\"\n  [\"n\"]=>\n  array(4) {\n    \
                        [0]=>\n    int(1)\n    [1]=>\n    float(2.5)\n    [2]=>\n    bool(true)\n    \
                        [3]=>\n    NULL\n  }\n}\n";

#[test]
fn a_cached_scripts_image_keeps_its_op_arrays_on_cs_ops() {
    fresh_cache();
    let dir = tree("image", &[("lib.php", LIB), ("main.php", MAIN)]);
    // The first request compiles both files; each later one, in a VM of
    // its own, reads them back from their images.
    for _ in 0..3 {
        assert_eq!(request(&dir.0), EXPECTED);
    }
    let events = EVENTS.with(|e| e.borrow().clone());
    let compiled: Vec<_> = events.iter().filter(|e| !e.0).cloned().collect();
    let read_back: Vec<_> = events.iter().filter(|e| e.0).cloned().collect();
    assert_eq!(
        compiled.iter().map(|e| e.1.as_str()).collect::<Vec<_>>(),
        ["main.php", "lib.php"]
    );
    // `lib.php`: its main code, three functions, two closures, the
    // constructor, `area()` and `unit()`; `main.php`: its main code.
    assert_eq!(
        compiled.iter().map(|e| e.2).collect::<Vec<_>>(),
        [1, 1 + 3 + 2 + 3],
        "{events:?}"
    );
    assert_eq!(read_back.len(), 4, "{events:?}");
    for (_, name, n) in &read_back {
        let at_compile = compiled.iter().find(|c| c.1 == *name).map(|c| c.2);
        assert_eq!(Some(*n), at_compile, "{name}: op arrays read back");
    }
}

/// The functions and classes a preload script declared keep their op arrays
/// on C's ops in the preload image, and in the image read back from the
/// shared segment: every request runs them.
#[test]
fn a_preload_image_keeps_its_op_arrays_on_cs_ops() {
    fresh_cache();
    let dir = tree("preload", &[("lib.php", LIB)]);
    let sink = Sink::default();
    let mut startup = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
    let preload = format!("<?php require '{}/lib.php';", dir.0.display());
    let result = startup.run_preload(preload.as_bytes(), &ZStr::from("preload.php"));
    let image = startup.finish_preload(result).expect("preload request");
    let bytes = php_vm::bytecode_cache::encode_declarations(&image).expect("encode");
    let shared = php_vm::bytecode_cache::decode_declarations(&bytes).expect("decode");
    for image in [&image, &shared] {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.install_persistent_declarations(image).expect("install");
        for name in ["counter", "pick", "guarded"] {
            let Some(php_vm::func::Func::User(f)) = vm.functions.get(name.as_bytes()) else {
                panic!("{name} is preloaded");
            };
            assert!(f.code.has_zend_op_array(), "{name} on C's ops");
        }
        let shape = vm.classes.get(&ZStr::from("shape")).cloned();
        let shape = shape.expect("Shape is preloaded");
        for m in ["__construct", "area"] {
            let method = shape.find_method(m.as_bytes()).expect("a method of Shape");
            let php_vm::func::Func::User(f) = &method.func else {
                panic!("Shape::{m} is a user method");
            };
            assert!(f.code.has_zend_op_array(), "Shape::{m} on C's ops");
        }
        let r = vm.run_main(
            b"<?php echo counter(), counter(), pick('b'), ' ', guarded(true), ' ', Shape::unit()->area(), PHP_EOL;",
            &ZStr::from("request.php"),
        );
        assert_eq!(vm.shutdown(r), 0);
        drop(vm);
        let output = String::from_utf8(sink.0.borrow().clone()).expect("UTF-8 output");
        assert_eq!(output, "122 finally\ncaught boom 3\n");
    }
}

/// Each test starts with no image kept and nothing recorded.
fn fresh_cache() {
    IMAGES.with(|i| i.borrow_mut().clear());
    EVENTS.with(|e| e.borrow_mut().clear());
    Vm::set_compile_hook(compile_and_keep);
    Vm::set_precompiled_hook(kept_unit);
}
