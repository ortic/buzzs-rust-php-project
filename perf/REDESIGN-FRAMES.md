# Call frames and the call protocol: prototype measurements (issue #45, step 1)

Branch `perf/redesign-frames` on 70713cc0. aarch64, instruction counts
(`instructions:u`), JIT off for the micro-benchmarks
(`percall.sh ... mwbench/mc2.php`, loop subtracted), JIT on (the default)
for the applications. Binaries: release with line tables
(`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`); the baseline build of
70713cc0 measures the same as `php-rb39` (f 584 vs 583).

## Where a plain call goes (baseline, `f($i)`, body `return $x + 1`)

Per call, by ELF symbol (address-based count from callgrind
`--dump-instr=yes`; callgrind's own function names mislabel inlined code
here, so the counts were re-attributed through `nm`):

| Part | Instructions |
|---|---:|
| `run_tape`: core exit at `CallInit`, the `WHY_CALL` arm, a frame-loop round (`frames.last_mut`, reload, `tape.get`, `JitCtx::maybe_for_tape`, `St`), core re-entry; the same again at `Return` (`break`, `match ops.get(at)`, `flush`, plain test), plus the callee's `Add`/`Return` dispatch and the caller's assignment | 220 |
| `calls::call_plain` (plan lookup, guards, two passes over the arguments, frame readying, field stores) | 201 |
| `Vm::return_plain::<false>` (tests, result move, `release_plain`, pop) | 163 |
| **total** | **584** (C 8.5: 132) |

By kind: loads 144, branches 137, compares 56, moves 59, arithmetic 69,
spills 46, stores 34, prologue/epilogue saves 27. No single step is
large: the cost is ~12 steps of 15-40 instructions each.

Inside `call_plain`, the second argument pass (`plan_arg` returning
`Option<Value>`, then `CvSlot::replace` and the drop test of the old
value) was ~50 of the 201, mostly moves of the `Option<Value>` through the
stack.

## Approaches tried

| Variant | f | g | alt (f+g) | empty loop | Laravel unit | MW Api |
|---|---:|---:|---:|---:|---:|---:|
| baseline 70713cc0 | 584 | 629 | 1,485 | 45 | 133.35G | 271.52G |
| P1: call and return made inside `run_core` (new arms in the core loop, `St` reassigned, callee/caller tape taken up there) | 618 | 660 | 1,551 | 49 | | |
| P2: P1 with `call_plain`/`return_plain` inlined into the core's helpers | 587 | 626 | 1,486 | 49 | | |
| P3: P2 + lean argument pass | 559 | 569 | 1,409 | 50 | | |
| P4: P3 + callee entry cached in the plan | 546 | 557 | 1,379 | 49 | | |
| P5: P4 + return type check reads the scopes lazily | 540 | 553 | 1,370 | 49 | **138.13G (+3.6%)** | **280.01G (+3.1%)** |
| A1: frame switch in `run_tape`'s inner loop (core untouched) + lean argument pass + lazy scopes | 514 | 530 | 1,316 | 45 | 132.21G (-0.86%) | 268.51G (-1.11%) |
| **A2 (committed): A1, and a return the loop declined still gets the base-frame attempt after it** | **512** | **528** | **1,316** | **46** | **131.87G (-1.11%)** | **268.20G (-1.22%)** |

Methods and static calls with A2 (JIT off; baseline in brackets): `$this->m()`
684 (757), `$o->m()` 705 (778), `self::s()` 627 (700), `O::s()` 570 (644).

(Apps: each binary measured twice, alternating with the baseline; the
readings of each binary agree to 0.02%. PHPT on Zend/tests, tests/lang,
tests/classes, ext/standard general_functions + array, ext/spl,
ext/reflection: 0 of 8,888 results changed.)

### P1-P5: the call inside the core loop (rejected)

`run_core` got an extra parameter (`CoreEnv`: VM, base, whether a call is
being prepared) and two arms: a `CallInit` with a plan made the call
through an out-of-line `core_call` and continued in the callee with the
`St` and instruction pointer it returned; the `Exit` of an `Op::Return`
(marked in its `k`) did the same through `core_return`. Exits of the core
after such a switch were handed to `run_tape` as a pending stop, handled
once the new frame's locals were looked up.

What it showed:

* The frame-loop round trips really are ~125 per call: `run_tape` went
  from 220 to 95 per call.
* But the out-of-line helpers cost what they saved (76 + 82 per call in
  P1: prologues, the frame and tape looked up again, `Core` returned
  through memory).
* Worst: the empty loop went from 45 to 49 instructions per iteration
  in every variant. Adding a parameter and making `st` loop-carried
  changed `run_core`'s register allocation, and that tax on every tape
  instruction cost the applications 3-4%. This is the trap
  `perf-call-path-experiments` describes (code added near `run_core`
  slows every instruction), now measured: +4 per loop iteration costs
  more than -45 per call gives back.

### A: switch frames in `run_tape`'s inner loop (kept)

`run_core` stays as it was. In `run_tape`'s inner loop, after a planned
call (`call_plain`) and after a plain return (`return_plain::<false>`),
the new current frame's op array, tape and resume instruction are looked
up (`take_up`: safe point due? tape decoded and without live JIT tables?
frame `usable`?) and the loop goes on with `c`, `ops`, `lits`, `tbase`,
`fp` and `p` replaced (`continue`), instead of a round through the outer
`'frames` loop. A JIT-hooked tape (`jctx` is `Some`) on either side keeps
the old path. A return the inner loop declines is not tried again after
the loop.

Combined with:

* the lean argument pass in `call_planned`: each argument written into
  the (released, undefined) compiled variable with `ptr::write`, read by
  kind in one match, without `Option<Value>` round trips (f -25, g -60);
* `return_plain`'s return-type closure capturing the scopes by reference
  (read only for a declared type).

Covered: every call a plan makes (functions, methods, static calls), every
return of a plain frame to a caller above the run's base, on tapes the
JIT does not hook. Not covered: calls made through `run_call` (prepared,
unplanned), builtins, the base frame of a nested execution, JIT-hooked
tapes (those take the old path).

## What remains of the 512, and what the next step must remove

After A2, per call of `f` (callgrind, by symbol): `run_tape` 184 (was
220; ~25 of it is the callee's `Add` and `Return` dispatch and the
caller's assignment), `call_plain` 175 (was 201), `return_plain` 154 (was
163). On the alternating ruler (`f` then `g`, per pair): `call_plain`
442, `run_tape` 360, `return_plain` 303, `ready_frame_slow` 211.

The plain call is still ~4x C. With the frame switch done, the remaining
cost is in the frame itself:

1. **Readying a pooled frame for a changed callee** (alt ruler: 1,316 for
   two calls vs 514 + 530 = 1,044 alone: ~135 per call). The frames are
   pooled per depth; 83% of planned calls in the apps find the pooled
   frame last used by another function: four `Vec` fits, three `Rc`
   exchanges (`func`, `ufunc`, `code` all hold the same function), the
   variable store's names. A contiguous VM-stack frame sized from the op
   array (php-src's `zend_vm_stack_push_call_frame`) has none of this.
2. **Field resets at release** (~15 stores in `release_plain`) for fields
   every entry writes again: write on entry, not on exit.
3. **The temporaries loop at return** (~25): php-src frees no TMP at
   return because every TMP is consumed by its user; ours can hold
   values.
4. **Twelve layers of `Option`/bounds tests** on `Vec` slots: with slots
   at fixed offsets after a frame header, the checks become offsets.
5. **Prologues** of `call_plain` and `return_plain` (~32): they are
   out of line because inlining them into `run_tape` spilled the
   loop's registers (measured before, `call-plans-design`).

## Recommendation

* Keep approach A (commit on this branch): it is the
  `ZEND_VM_ENTER`/`ZEND_VM_LEAVE` part of the protocol, it moves both
  apps by 1.1-1.2%, and it does not touch `run_core`. It is ready for
  review as it is (tests, clippy on the changed lines and PHPT pass);
  the JIT-on micro battery (x86 acceptance) was not run on this box.
* Never add state or arms to `run_core` for calls: the 4-instruction
  loop tax outweighs any per-call saving at application call densities.
* The next step that can reach the issue's exit criterion (≤ 200) is the
  frame layout, not the protocol: a contiguous slot block per call on a
  VM stack (header with raw `*const UserFunction`/op array pointers kept
  alive by the function table or the closure the frame holds, CVs and
  TMPs at fixed offsets), so that readying is a pointer bump and the
  `St` of the callee is `frame + const`. Items 1-4 above go away together;
  measured separately (cold state behind a pointer, lazy vars, this
  prototype's lean loop) each moves the ruler by 5-25 only.

## Step 2: the frame layout, prototyped as a light frame (28 Nov 2026)

Base a5887085, release builds in this worktree's target dir (`php-b2`:
f 513, g 529, alt 1,315, `$this->m()` 685, `$o->m()` 705, `self::s()` 627;
Laravel unit 131.58G, MW Api 266.87G).

### What was built

A partial switch is possible for one class of calls only: a callee whose
tape, from its first op to its returns, has nothing but instructions that
need neither the `Frame` nor the VM (`leaf_safe`: the numeric core rows,
jumps, `Return`). For those, a planned function call (`calls::light_call`)
puts the callee's compiled variables and temporaries at fixed offsets of
one preallocated slot block (`Vm::light_slots`, 64 slots), copies the
arguments there, stores the caller's resume point and nothing else: no
pooled frame is readied, no `Frame` field written, no `Rc` touched, no
frame pushed. `light_run` runs the callee's tape on that block with its own
copy of `run_core`, and its `Return` (`calls::light_return`) moves the
value to the caller's slot and forgets the scalars. Anything else the
callee stops at (an overflowing `+`, a poll, an undefined variable, a
value whose release could run user code) turns the light frame into the
real frame it stands for (`calls::light_materialize`) and the normal path
goes on from that op. Methods, closures, typed or defaulted parameters
and declared return types are not covered (they need `$this`, the scopes
or the frame's handles, i.e. the `Frame` itself).

The full diff is `perf/light-frame-prototype.diff` (the variant that
measured best on the apps, L6; not committed as code).

### Numbers

| Variant | f | g | alt | empty loop | methods | Laravel unit | MW Api |
|---|---:|---:|---:|---:|---:|---:|---:|
| baseline a5887085 | 513 | 529 | 1,315 | 46 | 685 / 705 / 627 | 131.58G | 266.87G |
| L1/L3: light frame run by `run_tape`'s own core (state checked at each core stop) | 454 | 483 | 967 | 51 | | 135.60G (+3.0%) | 275.33G (+3.2%) |
| L4: light frame on its own core (`light_run`), one test in `run_tape` | 416 | 449 | 893 | 46 | | 133.30G (+1.3%) | 270.74G (+1.5%) |
| L5: L4, the "may be a leaf" test inline | 419 | 453 | 899 | 45 | 706 / 726 / – | 132.19G (+0.46%) | 268.07G (+0.44%) |
| L6: `run_tape` untouched, the light run inside `call_plain` | 491 | 524 | 1,042 | 45 | 688 / 708 / 632 | 131.65G (+0.05%) | 267.06G (+0.07%) |

(Output of a battery of leaf, overflow, string/array/object-returning and
undefined-variable cases is identical to the baseline and to C 8.5, JIT
on and off.)

Per call of `f` in L4 (callgrind by symbol): `light_call` 133,
`light_return` 113 (+14 drop glue), `light_run` 98 (its prologue, the
`St`, the callee's own `Add` and dispatch, ~25 of it), `run_tape` 48.

### What this shows

* **The layout is worth it where it applies.** With no frame to ready or
  release, the alternating ruler drops by a third (1,315 -> 893): the
  ~105 per call of readying a pooled frame for another function and the
  ~15 field resets are gone, as predicted. `f` drops by a fifth
  (513 -> 416) even though `light_call`/`light_return` are still written
  as generic, checked Rust; straight-line versions should bring a leaf
  call to ~250.
* **It does not reach the apps as a side path.** Leaf functions are rare
  in Laravel and MediaWiki (their calls are methods reading properties),
  so the light path cannot win there, and every attempt to test for it
  costs the calls that are not leaves: 1.3% with an out-of-line test in
  `run_tape`, 0.45% with an inline one (~20 instructions per method call
  of register shuffling in `run_tape`, as before: the loop is fragile
  under any change), ~0.05% with the test moved into `call_plain`.
* **Core-loop changes are taxed again.** Running the light frame on
  `run_tape`'s core (L1-L3) changed its register allocation: the empty
  loop went 46 -> 51 and the apps lost 3%. Giving the light frame a core
  of its own (a second instance of the `run_core` loop in `light_run`)
  removed the tax entirely. That is the useful technique for any further
  fast path: run it on its own copy of the core, never add state to
  `run_tape`'s.

### Recommendation

The light frame stays a prototype (no app gain). The layout itself should
be done for real, for every user frame, because the cost it removes
(readying, releasing, `Rc` traffic, `Option`/bounds checks per slot) is
exactly the cost of the calls apps make, methods included. As a side
path it can only ever cover leaves.

What the full change takes (estimate):

1. A VM stack of slot blocks: frame header (raw `*const UserFunction`,
   op array, `$this`, scope, called class as handles owned by the frame,
   flags word, `ip`, return target, argument count, cold pointer) plus
   CVs and TMPs at fixed offsets; frames addressed by index or pointer;
   the pool and `ready_*`/`release_*`/`reinit_*` functions removed.
2. `Frame` users: `.cvs`/`.tmps` are touched at ~740 sites in 38 files,
   `vm.frames` at ~320, `Frame` named ~830 times (backtraces, reflection,
   `func_get_args`, `compact`/`extract`, symbol-table attach,
   generators/fibers, the GC's frame scan, exceptions, the JIT's slot
   bases). Most become accessor calls on a frame view; the symbol table,
   generators (frames moved into `GenData`) and fibers (own stacks) need
   real design.
3. Builtin frames on the same stack (header only), the call protocol
   (`call_plain`, `enter`, `push_*_from_native`) and returns rewritten
   against it; the light frame's `light_run` technique for the hot path.

That is several weeks for one person, done in stages behind the existing
API (first a `FrameView` accessor layer over today's `Frame`, then the
storage swap), with the PHPT dirs and both apps measured at each stage.

## Frame migration, stage 1: the slot accessor layer (28 Nov 2026)

Base 2b46fe36. The migration to one contiguous slot block per call starts
with an accessor layer, so that the storage swap changes one module.

### The API (`crates/php-vm/src/vm.rs`)

`Frame` no longer has `cvs` and `tmps` fields. It has `slots: FrameSlots`,
whose two vectors are private to `vm.rs`:

| Accessor | Gives |
|---|---|
| `f.slots.cvs()` / `f.slots.cvs_mut()` | `&[CvSlot]` / `&mut [CvSlot]` |
| `f.slots.tmps()` / `f.slots.tmps_mut()` | `&[Value]` / `&mut [Value]` |
| `f.slots.split_mut()` | `(&mut [CvSlot], &mut [Value])`: one op reads one kind and writes the other |
| storage, `vm.rs` only | `from_vecs`, `fit_cvs`/`fit_tmps` (readying), `cut_*`, `clear_*_buffer`, `shrink_released_*` (pool release) |
| `tmps_storage_mut()` | `#[doc(hidden)]`, only for the frame-pool tests (capacity checks) |

Why a field of its own rather than methods on `Frame`: a borrow of
`f.slots` leaves `f.code`, `f.this`, `f.iters`, ... free, just as the two
vector fields did. With accessors on `Frame`, a slot borrow would lock the
whole frame, and about 30 functions that hold a literal or `$this` while
writing a slot would need restructuring. Only four functions in the whole
crate held a variable and a temporary at once; they now use `split_mut`.

Everything returns slices, so the accessors compile to the same loads as
before. Measured against a release build of 2b46fe36 (JIT off per call;
apps JIT on, each measured twice alternating):

| | baseline 2b46fe36 | step 1 (6e823433) | step 2 (01cb0b89) |
|---|---:|---:|---:|
| f | 514 | 512 | 513 |
| alt (f+g) | 1,317 | 1,315 | 1,316 |
| `$this->m()` / `$o->m()` / `self::s()` | 684 / 705 / 628 | 686 / 706 / 628 | 685 / 706 / 627 |
| empty loop | 45-46 | 45-46 | 45-46 |
| Laravel unit | 131.486-131.488G | 131.490G (+0.003%) | 131.482G (-0.004%) |
| MW Api | 266.874-266.898G | 266.871-266.888G (noise) | 266.859-266.898G (noise) |

PHPT on the 17 directories: 0 of 12,636 results changed against the
baseline binary. `cargo test -p php-vm`: only the known float-math
failure. No clippy warning on a changed line.

### What is migrated and what is not

* All ~540 slot accesses outside `vm.rs`, in 30 files (the tape and its
  families, `exec.rs`/`hot.rs`/spec helpers, `call.rs`, `place.rs`, the
  generators, closures, reflection, the GC's frame scan, the JIT's
  frame-reading helpers, `php-ext-stdarr`'s symbol table, the tests), are
  migrated. The compiler enforces it: the vectors are private.
* Inside `vm.rs`, every slot read and write goes through the accessors,
  including the symbol-table attach and sync, the frame build from a
  symbol table and the release loops. The only code that touches the
  vectors is `FrameSlots`' own methods (the sizing and pool operations
  above) and `vm.rs`'s unit tests.
* Not behind the layer yet: the *sizing policy*. `FrameStack`'s pool
  (`push_in_place`, `reinit_*`, `ready_released_for`, `clear_for_reuse`,
  `release_*`, `drop_pool`) still decides when a frame's slots are
  resized, kept or given back, by calling the `FrameSlots` methods.
  Stage 2 replaces that policy, not just the storage.

### How the stage-2 storage swap plugs in

`FrameSlots` becomes `{ base: *mut Slot, ncv: u32, ntmp: u32 }` (or a
block index), pointing into the VM stack, a `Vec<MaybeUninit<Slot>>`
grown in chunks that never move (php-src's `zend_vm_stack` pages). The
accessors build their slices from it. Pushing a call means bumping the
stack top by `ncv + ntmp` slots and initialising them (CVs undefined,
TMPs null). Popping means releasing the counted values and lowering the
top; nothing is kept for the next call, so the pool's readying and release
functions mostly go away. The hard parts:

1. **Symbol table attach** (`attach_symbol_table`, sync, `extract`,
   `$$x`, `get_defined_vars`): it maps CV slots into a `VarStore`. It
   already works on `cvs_mut()` slices, so it is unaffected as long as a
   frame's slot block does not move while attached. It does not: blocks
   only move with their frame.
2. **Generators**: a generator's frame lives in `GenData` as a
   `Box<Frame>` and is swapped onto the stack at each resume
   (`push_boxed`/`pop_boxed`). Its slots cannot live on the shared stack
   between resumes. A generator's `FrameSlots` must own a heap block (a
   second variant, or a block allocated off-stack at creation), and
   `push_boxed` pushes only the header. This is also step 2 of the issue
   ("generators keep their frame in place").
3. **Fibers**: a fiber's frames are moved off the shared stack on
   suspension (`split_off`/`drain`/`extend` in `fiber.rs`). Slot pointers
   into the VM stack would dangle. Each fiber needs its own VM stack
   segment (php-src gives every fiber its own `zend_vm_stack`), so the
   stack must be per execution context, not per `Vm`.
4. **GC frame scan** (`gc/traverse.rs`, `gc/collect.rs`, `gc::cvs_released`):
   it reads slices through the accessors and keeps working unchanged. Only
   frames saved by fibers and generators need their blocks visited, as
   today.
5. **JIT slot bases**: the tape core and the traces take raw `cvs`/`tmps`
   base pointers (`St`, the trace ABI `f(st.cvs, st.tmps, frame)`). Those
   become `base` and `base + ncv`, the same ABI. A trace that calls a
   function (not done today) would have to reload them after the stack
   grows, unless chunks never move, which is why the stack must be
   chunked.
6. **Frame headers**: `Frame` itself (≈280 bytes, ~30 fields) stays in
   `FrameStack.vec` in stage 2. Moving the header into the block, with
   raw function and op-array pointers and a flags word, is a separate
   stage 3. It touches the ~320 `vm.frames` uses (backtraces, reflection,
   `func_get_args`, exceptions), which should first get their own
   accessor layer (`FrameStack` already hides most of it behind
   `last`/`get`/`iter`).

Effort: stage 2 (slots on a chunked VM stack, generators owning blocks,
per-fiber stack segments) is about one to two weeks. Stage 3 (headers in
the block, protocol rewrite, the light-frame core technique on the hot
path) is several more.

### The frame stack behind its own layer (stage 1, part 2)

Base f2265649. The ~320 direct `vm.frames` uses now go through
`FrameStack` methods only; its storage (`vec`, `live`) is private to
`vm.rs`, and it no longer derefs to `[Frame]`.

| Accessor | For |
|---|---|
| `len()`, `is_empty()`, `last()`/`last_mut()`, `first()`/`first_mut()`, `get(i)`/`get_mut(i)`, `stack[i]` (`Index<usize>`) | the live frames, by depth |
| `iter()` / `iter_mut()` → `FrameIter` / `FrameIterMut` | walks (backtraces, the GC's frame scan, `debug_backtrace`, the symbol-table sync); newtypes over the slice iterators, double-ended and exact-size, so callers never see a slice. An `impl Iterator` return was tried first: the borrow it holds lasts to the end of scope (it might have a destructor), which broke two extensions' code. |
| `both_mut(i)` / `both(i)` | frames `i-1` and `i`, both present: a call's caller and the released frame it readies, a return's caller and callee |
| `pair_mut(i)` | the same as two options (three call sites that use one side alone) |
| `pooled(i)`, `pooled_mut(i)`, `pooled_at(i)`, `pooled_at_mut(i)` | a frame live or released (the pool slot a call is readied in) |
| `enter_pooled(live)`, `leave_released()` | the readied frame becomes the top; the released top leaves the live frames |
| `split_pooled_mut(i)` | the planned call and the plain return only: `both_mut`'s pair left an unfolded null test there (+2 to +6 per call, the register-allocation lottery), so those two keep the raw split |
| `push`, `pop`, `truncate`, `push_in_place`, `push_builtin`, `ensure_pooled`, `release_*`, `pop_cleared_top`, `push_boxed`/`pop_boxed`, `drop_pool` | as before (they were already methods) |

Not behind the layer: whole-stack moves. Fibers (`fiber.rs`: `insert`,
`splice`, `drain`, `split_off`, `extend`) and the reflection call that
runs code under a borrowed stack (`reflection/misc.rs`: `split_off`,
`drain`, `From<Vec<Frame>>`) move `Frame` values in and out of
`Vec<Frame>`s. Moving the headers onto a VM stack makes those moves of
stack segments; they are the fiber design question listed above.

Measured (release build of f2265649 as baseline, JIT off per call, apps
JIT on, each twice alternating):

| | baseline f2265649 | part 1 (`vec`/`live` private) | part 2 (no `Deref`) |
|---|---:|---:|---:|
| f / alt | 513 / 1,316 | 513 / 1,317 | 513 / 1,317 |
| `$this->m()` / `$o->m()` / `self::s()` | 685 / 706 / 628 | 685 / 706 / 628 | 684 / 705 / 628 |
| empty loop | 45-46 | 45-46 | 45-46 |
| Laravel unit | 131.479-131.480G | 131.425G (-0.04%) | 131.425G (-0.04%) |
| MW Api | 266.57-266.88G | 266.77G (-0.04%) | 266.42-266.46G (-0.06%) |

(The MediaWiki baseline moved from 266.85G to 266.57G between the two
rounds: the box's disk filled up in between. Each column is compared with
the baseline readings alternating with it.)

PHPT on the 17 directories: 0 of 12,636 results changed against the
baseline binary. `cargo test -p php-vm`: only the known float-math
failure. `cargo test --workspace --no-run` builds; it was run without
debug info (`CARGO_PROFILE_DEV_DEBUG=0`), because with it the test
binaries of the whole workspace are ~60G and filled the disk once. No
clippy warning on a changed line.

## Stage 2a: generators keep their frame in place (28 Nov 2026)

Base 875797cb. Each frame on `FrameStack` is now in a heap block of its
own (`vec: Vec<Box<Frame>>`), which never moves while the frame lives, as
php-src's generator `execute_data` stays in its own allocation. A
generator's frame stays in the generator's box. Resuming it swaps that box
with the pool's released frame at that depth (`push_boxed`), and `yield`
swaps them back (`pop_boxed`): two pointers move, not two 280-byte frames.
The generator's return now also puts the pool frame back
(`generator::take_spare`), instead of dropping it and growing the pool at
the next call there. Creation, frames lent for a `yield from` chain or an
exception made inside the generator, and the destructor's hidden frame
move the box too (`push_box`/`pop_box`). Fibers' stashed frames are
`Vec<Box<Frame>>` as well (`split_off`, `drain`, `splice`, `extend` move
pointers).

This is not the "generator's slots in a heap block of its own" variant.
Slots are still the frame's own vectors, and in stage 2b only plain
frames' slots move to the VM stack. The header was the expensive part,
because it is what was swapped.

Measured (release, JIT off per iteration, apps JIT on; `rd/gen.php`:
`gen` = `foreach` over a 3-`yield` generator, `genk` = with keys and a
local `foreach`, `from` = `yield 0; yield from gen()`, `send` = one
`send()`, `fiber` = one `resume()`/`suspend()`, `deep` = one `next()`
from 20 frames down):

| | 875797cb | stage 2a | |
|---|---:|---:|---:|
| gen / genk / from | 15,317 / 14,993 / 37,699 | 13,695 / 13,684 / 32,864 | -10.6% / -8.7% / -12.8% |
| send / fiber / deep | 3,597 / 29,384 / 2,948 | 3,243 / 26,722 / 2,594 | -9.8% / -9.1% / -12.0% |
| f / alt | 513-514 / 1,316-1,317 | 519-520 / 1,326 | +6 / +10 |
| `$this->m()` / `$o->m()` / `self::s()` | 685 / 707 / 628 | 693-694 / 714-716 / 637-638 | +9 / +8 / +10 |
| empty loop | 45 | 45-46 | |
| Laravel unit | 131.425-131.428G | 131.186-131.188G | -0.18% |
| MW Api | 266.56-266.58G | 265.47-265.53G | -0.40% |

The apps were measured three times against the base, each time
alternating with it. Two rounds were on the build without fibers' boxed
stashes, and one on the build with them. Those builds also passed the two
frames of the planned call and the plain return to an inner function,
which was dropped afterwards (see below). The final build's per-call
counts equal theirs to within one instruction.

**The cost is on every call.** The planned call and the plain return now
reach the caller's and the callee's frames through two pointers, not at
one base and `+280`. The compiler can no longer address both from one
register, so the callee's pointer is spilled (`call_plain` +5,
`return_plain` +2, from callgrind and the annotated assembly). Reading
each box once (`.map(|f| &mut **f)` at the split) is needed: without it
the counts were f 529 and alt 1,351. Passing the two frames to an inner
function as `noalias` arguments was tried and changed nothing, so it was
not kept. Both apps still come out ahead: in them, generator resumes are
frequent enough to outweigh 5 to 10 instructions per call.

Alternative measured and dropped: keeping `Vec<Frame>` and making the
swap cheaper (three `memcpy`s through a stack buffer instead of
`mem::swap`'s word-at-a-time exchange, which costs ~235 instructions for
a frame, plus the pool frame put back at the return). gen 15,318 ->
15,195 (-0.8%), with the ruler unchanged. The swaps were not the
expensive part. The memcpys, the pool's growth and the frame drops
around them were, and only moving pointers removes them.

Where 2b plugs in: with frames that never move, a plain frame's slot
block on the chunked VM stack can be addressed from the frame (or the
frame put in the block's head, stage 3) without any of the pool's
readying. The per-call cost above is the first thing stage 2b's protocol
should take back: the planned call's own view of the stack (one base
pointer for the caller's and the callee's blocks) is what the inline
layout had.

## Stage 2b, revised: cheaper readying instead of a slot stack (28 Nov 2026)

Base 63344f3f (2a integrated). The chunked slot stack for plain frames
was prototyped and dropped (branch `proto/slot-stack`, 18a42e81). It had
f 520 -> 574 and alt 1,326 -> 1,379. Today's pool already makes a call
of the same function nearly free: its released frame keeps its slots
sized and cleared. A stack makes every call pay for the bump,
initialising the block and lowering it again. It also does not bring
back one base for the caller's and callee's headers. The stack belongs
in stage 3, with the headers in the same block.

What was done instead:

1. **High-water slot vectors** (4b7a4184). `FrameSlots` is a view (pointer
   and length) of the first `ncv`/`ntmp` elements of its vectors. The
   elements past it are released slots kept for a later call that needs
   more. Fitting a released frame to another function is a length store
   (`fit_tmps`/`fit_cvs`); growing past the mark is out of line.
2. **The changed-callee readying out of line of its own** (33fe9d40):
   `ready_frame_slow` keeps only `ready_released_for`, and the rest moves
   to `ready_frame_cold`, so its prologue saves fewer registers.
   `forget_released` cuts with one length store.

Measured (release, JIT off per iteration, apps JIT on, two rounds
alternating with the base):

| | 63344f3f | 4b7a4184 | 33fe9d40 |
|---|---:|---:|---:|
| f / alt | 519 / 1,327 | 516 / 1,287 | 516 / 1,282 |
| `$this->m()` / `$o->m()` / `self::s()` | 696 / 716 / 639 | 688 / 708 / 633 | 686 / 707 / 633 |
| gen / send / fiber | 13,696 / 3,244 / 26,723 | | 13,695 / 3,235 / 27,029 |
| Laravel unit | 130.763-130.764G | | 129.822-129.823G (-0.72%) |
| MW Api | 264.78-264.82G | | 263.16-263.17G (-0.62%) |

PHPT on the 17 directories: 0 of 12,636 results changed against the base
binary.

Tried and dropped:

- **Passing `run_tape`'s current-frame pointer** to `call_plain` and
  `return_plain` (the caller's or the returning frame not looked up
  again). f went 516 -> 518 and `$this->m()` 686 -> 695: the extra
  argument cost more in register allocation than the lookup.
- **Release-time resets of the fields every planned entry rewrites**
  (`ip`, `ret`, `caller_strict`, `direct_argc`, `direct`, `plain`). Not
  done: the generic and builtin readying paths (`push_in_place`,
  `push_builtin`, `ready_frame`) rely on them being reset (a stale
  `direct_argc` alone changes `func_num_args()` and backtraces). Moving
  the resets there moves the stores to the builtin call, which apps make
  more often.

f stays 3 above the goal of 513. What is left there is the 2a two-pointer
cost, which only one base for both headers (stage 3) removes. The `Rc`
traffic for `code`/`ufunc`/`func` (three exchanges per changed callee,
~20 instructions) is still there. Removing it means deriving `ufunc` from
`func` (59 uses) or a frame header with raw function pointers (stage 3).
The fiber micro is 1.1% worse (not looked into; `FrameSlots`, and so
every frame, grew by two pointers and two lengths, 24 bytes).

## Stage 3: the plan (headers and slots in one block)

Goal: one block per call, `[header | compiled variables | temporaries]`,
reached from a single base pointer. The header holds raw handles (the
function, its op array) owned through one counted reference, and the
caller and callee of a planned call or a plain return are addressed from
the same base. The end state is the light-frame prototype's numbers for
every call (L4: f 416, alt 893; the straight-line estimate is ~250 per
leaf call), not only for leaves. Each sub-step below is measurable alone
on the ruler (f / alt / the three method calls) and the two apps. Every
one keeps today's API: `Frame` fields that move become accessors first.

| Step | What | Expected per call |
|---|---|---|
| 3.1 | **One function handle.** `ufunc` stops being a field and is derived from `func` (`Frame::ufunc()`, `Func::User`). It was always the same `Rc` (every writer sets both), so a changed callee's readying makes one `Rc` exchange less, and the generic user call one clone and drop less. | alt −5 to −10 per pair; f ±1 (the accessor tests the variant) |
| 3.2 | **The op array borrowed from the function.** `code` becomes a handle that borrows `uf.code` in a user frame (raw pointer, valid while `func` holds the function) and owns an `Rc` only for main, include, eval and builtin frames. The readying of a changed callee makes no `Rc` exchange for it. Every write of `func` updates `code` with it (one setter). | alt −10 to −15 per pair |
| 3.3 | **Headers in a depth-indexed arena.** The pooled frames live in chunks of frames that never move (64 a chunk), one per depth, and the live frames are reached through a pointer array (a generator's or a suspended fiber's frame overrides its depth's pointer, as `push_boxed` does today). The planned call and the plain return find the callee at arena slot `live`, and the caller one frame below it when the pointer array says so (one test), so both are addressed from one base. | f −4 to −7 (2a's two-pointer cost back), methods likewise |
| 3.4 | **Slots in the arena slot.** Each arena slot carries an inline area for a few compiled variables and temporaries (spilled to today's high-water vectors when a function needs more). `St` (the tape core's slot bases) becomes the frame pointer plus constants for most calls, and the view's loads and bounds tests go. | −5 to −10 (view loads, `Option`/bounds tests per slot) |
| 3.5 | **The VM stack proper.** Variable-size blocks `[header | cvs | tmps]` are bump-allocated on chunked pages (`zend_vm_stack`), and the pool and its readying and release states are removed: CVs are initialised on push, as `i_init_func_execute_data` does. A generator's block is on the heap (it outlives the call), and each fiber has its own stack segment. The light frame's own-core technique (`light_run`) is applied to the hot path. This step makes the per-call init cheaper than the pool's readying, which the 2b prototype showed it was not with separate headers. | toward f ~420 (L4), alt ~900 |
| 3.6 | **Variadic declarations take the planned call** (independent of the above). A plan for `function v(...$a)` collects the extra arguments into the variadic array at the call, so the frame is plain and returns through `return_plain` instead of being materialised and leaving through `return_simple`. | a 3-argument variadic call ~3,200 → ~900 |

**3.1, done.** Base 50e92558; release builds, JIT off per iteration, apps
JIT on, two rounds alternating with the base:

| | 50e92558 | 3.1 |
|---|---:|---:|
| f / alt | 516 / 1,283 | 514 / 1,257 |
| `$this->m()` / `$o->m()` / `self::s()` | 687 / 708 / 632 | 687 / 709 / 634 |
| gen / send / fiber | 13,696 / 3,236 / 27,030 | 13,705 / 3,238 / 26,935 |
| Laravel unit | 129.722G | 129.550-129.551G (-0.13%) |
| MW Api | 263.18G | 262.69-262.77G (-0.17%) |

Deriving `ufunc` on every read (a test of `func`'s variant) first cost the
method calls +8 (`call_plain` +5, `return_plain` +2). An uncounted copy of
the function's address (`ufn`), set by the only two writers of `func`
(`set_func`, `take_func`), serves the hot tests instead: the planned
call's "same function" test and the plain return's declared type. PHPT on
the 17 directories plus ext/intl (the change reaches php-ext-intl's and
php-ext-simplexml's reads): 0 of 13,232 results changed.

**3.2, done** (def20ea6). `Frame::code` is a `CodeHandle`, an
`Rc<OpArray>` the frame may hold uncounted. The readying of a released
frame for another function (`borrow_user_code`) takes the new function's
code as a bitwise copy of the function's own handle, never dropped.
Every other change of `func` (`set_func`, `take_func`) first makes a
borrowed code owned, so it never outlives its function. `CodeHandle` is
not `Clone`: `.clone()` gives a counted `Rc`. Measured against 3.1 (same
method):

| | 3.1 | 3.2 |
|---|---:|---:|
| f / alt | 514 / 1,257 | 511 / 1,240 |
| `$this->m()` / `$o->m()` / `self::s()` | 687 / 709 / 634 | 684 / 705 / 631 |
| gen / send / fiber | 13,705 / 3,238 / 26,935 | 13,708 / 3,247 / 27,049 |
| Laravel unit | 129.550G | 129.425G (-0.10%) |
| MW Api | 262.67-262.68G | 262.44G (-0.09%) |

PHPT (17 directories + ext/intl): 0 of 13,232 changed. Since 50e92558,
3.1 and 3.2 together: f 516 -> 511, alt 1,283 -> 1,240, Laravel -0.23%,
MW Api -0.28%.

Order: 3.1 and 3.2 are small and pay on the apps' changed-callee calls
(83% of planned calls). 3.3 and 3.4 are the layout. 3.5 is the large one,
done last, when the frame users all go through accessors. 3.6 can go at
any time.

## Stage 3.4/3.5: design of the VM stack (3.3 skipped)

3.3 (a depth-indexed arena of headers) was dropped before it was built.
It could win back at most ~4 per call: 2a's +7, less the adjacency test.
That needed per-entry slot tracking for generators, which take over a
depth, and for fibers, which drain the resumer's frames out of the middle
of the stack.

### Block layout

One block per call on a chunked VM stack (256 KiB pages, the
`slot_stack::SlotStack` of the 2b prototype, branch `proto/slot-stack`):

```
base -> [ Header (hot, ~64 bytes) | cvs: ncv x 16 bytes | tmps: ntmp x 16 bytes ]
```

The header holds what every call writes or every hot op reads:

* the caller's result target `ret: u32` and `ip`;
* `func: *const UserFunction` and `code: *const OpArray`, raw, kept alive
  by one counted handle (the 3.1/3.2 arrangement: the function's handle,
  the code borrowed; owned only for main, include and eval);
* `this: Option<Obj>`, plus `scope` and `called` (raw, the class table
  holds them);
* `argc: u32`, the flags (`ZEND_CALL_INFO`), and `prev: *mut Header`
  (`EX(prev_execute_data)`);
* `cold: *mut FrameCold` for the rest, allocated on first use: named
  arguments, the generator, a caught exception, `@` masks, the
  symbol-table mapping, iterators, finally states, pending calls, the
  extra-argument buffer, statics, the closure, builtin and magic names,
  and the variable store.

`St` (the tape core's slot bases) becomes `base + size_of::<Header>()`
and `+ 16 * ncv`, computed from the frame pointer instead of loaded.

### What lives where

| Frame | Where |
|---|---|
| user functions and methods (planned, prepared, generic) | a block on the VM stack |
| a generator's frame | a heap block of the same layout, made by `ZEND_GENERATOR_CREATE` (the call's block copied there once). Resuming links it in through `prev` and copies nothing |
| a fiber's frames | blocks on the fiber's own VM stack (php-src's `zend_fiber_vm_stack`). The frame chain is the `prev` list, so a fiber's frames never sit in the middle of another stack. The resumer's frames stay put, and the fiber prefix stash and fillers (`fiber_install_prefix`) go away |
| builtin frames (`push_builtin`) | a header-only block on the current stack |
| main, include, eval and const-expr frames | blocks with `code` owned. Main's slots are mapped to the global symbol table as today: `attach_symbol_table` already works on the slot slices |

### The FrameStack methods

| Today | Then |
|---|---|
| `len`, `is_empty`, `get(i)`, `stack[i]`, `iter`, `first`, `last` | a depth counter, and walks over `prev`. Index access becomes a walk; its users are cold (backtraces, the GC's frame scan, `func_get_args` of a caller), except `last`, which is the current-frame register |
| `push`, `push_in_place`, `push_builtin`, `ensure_pooled`, `enter_pooled` | `push_block(code)`: bump, then initialise the header |
| `pop`, `release_*`, `pop_cleared_top`, `leave_released`, `truncate`, `clear` | release slots and handles, then lower the top (`zend_vm_stack_free_call_frame`) |
| `push_boxed`/`pop_boxed`/`push_box`/`pop_box` | link or unlink a heap block |
| `drain`, `split_off`, `splice`, `insert`, `extend`, `into_vec`, `From` | gone: fibers switch stacks and chains instead of moving frames |
| `pooled*`, `both*`, `pair_mut`, `drop_pool` | gone with the pool |

### What the measured cuts show

* **A block per call costs more than today's pool** (2b prototype,
  branch `proto/slot-stack`: planned calls' slots on the stack,
  f 520 -> 574). Pushing a block pays a bump, the slot initialisation
  and the lower. The pool readies a frame for the same function with one
  test, and since 2b (high-water vectors) a changed callee with a few
  length stores.
* **Packing the frame's flags into one word gains nothing** (3.4a,
  branch `proto/flags-word`). All eleven booleans became one `u16`, the
  planned call's entry became one store, its release one
  read-modify-write, and its releasability test one mask. Measured:
  f 511 -> 511, alt 1,240 -> 1,244, methods ±1. The compiler had already
  merged the byte stores, so per-line profiles overstated what the flags
  cost.
* **Leaf calls without any `Frame`** (the light frame, L4) reach f 416,
  alt 893. That is the ceiling of a slim header for calls that need no
  frame state.

So the gain of 3.4/3.5 does not come from the layout or the flags. It
comes from not doing work per call at all: no handles to exchange, no
slot vectors, no released state to restore, the tape's `St` derived from
the frame pointer, and the callee's tape taken up without the
`take_up` reload. The light frame did exactly that for leaves.

### Estimate

Done fully, with the header at C's ~10 stores and the light frame's
own-core path for every user call, a plain call should land between L4's
416 and C's ~250, against today's 511. That is −20% to −50% per call.
Calls are a large part of the apps' instructions, but not most of them.
My rough expectation for the apps is −2% to −5%, unverified: no prototype
has covered non-leaf calls, because every frame user needs a `Frame` today.

Effort: the header view (the ~830 `Frame` uses through accessors that a
block header can serve) takes 3–4 days, before anything gets faster. The
stack itself (blocks, the `prev` chain, generator heap blocks, per-fiber
stacks, the pool removed, the reflection paths over suspended fibers,
the GC's frame scan) takes one to two weeks more. There is no small cut
that measures it: a mixed stack needs every frame consumer to accept both
kinds of frame, which is the header view itself.

## Calls by name, class constants and call plans (29 Nov 2026)

Measured with the usual ruler: user-space instructions, two alternating
rounds of Laravel unit and MediaWiki Api, the per-call micro (JIT off),
PHPT on the 17 directories plus ext/intl.

### Landed

| Commit | What | Laravel unit | MW Api |
|---|---|---|---|
| iterator methods per class | SPL's `valid`/`current`/... looked up once per class (`Class::named_method`); the four shared entries of `call_method_by_name` thrashed (1,145,291 of 1,146,350 calls missed in ApiParseTest) | −0.03% | −0.13% |
| `get_declared_*` cache | `Versioned` class table and order; the lists reused while both are unchanged (PHPUnit asks after every file it loads) | −0.03% | −0.88% (both) |
| anonymous classes at compile time | `get_declared_classes()` order and `class_exists()` as php-src (a correctness fix) | −0.02% | −0.01% |
| `self::` constants substituted | `zend_try_ct_eval_class_const` for the class being compiled; ApiParseTest's class-constant ops −48% | −0.18% | −0.57% |
| class-constant hit copied in place | the cache hit without a guard, a `Weak::as_ptr` or an `Option<Value>` through the stack | −0.02% | −0.05% |

### The call/return pair against C (JIT off, per call)

| | ours | C 8.5 |
|---|---|---|
| `f($i)` | 513 | 132 |
| alt | 1,227 | 294 |
| `$this->m()` | 691 | 176 |
| `$o->m()` | 729 | 194 |
| `self::s()` | 633 | 210 |

`f()`: `call_plain` 221, `return_plain` 198, `run_tape` 95 (the call's
dispatch, the callee's ops, the caller's next op). The call and return
family is ~14% of Laravel unit and ~15% of MW Api; `run_call` (calls
without a plan) alone is 5.4% and 3.0%.

### Census: why a user call has no plan (MW Api / Laravel unit, calls)

`call_plain` succeeds 46.1M / 18.6M times and declines 3.5M / 1.4M; the
calls through `run_call` instead: 10.3M / 2.4M (plus `new`).

| Reason | MW Api | Laravel |
|---|---|---|
| the object's class calls another method than the plan's (decline) | 3.12M | 0.91M |
| a `FetchClassConst` between the call's start and its `Send` | 2.55M | 0.51M |
| no plan yet: the JIT has not settled the callee, or the method site never builds one | 1.38M | 0.68M |
| other ops between start and `Send` (`Rope`, `Coalesce`, `FetchObjProp`, `Bin`, `Cast`) | ~1.0M | ~0.2M |
| a `Send` of a place the plan cannot read | 0.51M | 0.01M |
| an argument undefined or a reference / a parameter type refusing it | 0.30M | 0.13M |

### Measured, waiting to land (perf/call-plans-3)

- Class-constant argument kind (`PLAN_CCONST`): a `FetchClassConst` into
  the temporary the next `Send` passes is read from its cache entry by
  the plan; a miss hands the call back. Laravel −0.13%, MW Api +0.005%
  (noise), PHPT 0 changed (measured on the previous base).
- Polymorphic method plans (`Plan::alts`): up to three further plans per
  method site, one per method, made from the site's method cache as
  objects of such classes come; tried out of line from the tape's call
  exit after `call_plain` declines, so that the planned call itself is
  unchanged (the first version, which branched inside `call_planned`,
  cost the plain call 8–10 instructions in register spills). The
  alternatives live in the plan, so `Tape::clear_plans` empties them.
  Ruler unchanged; the apps are not measured yet on the final version.

### Tried and dropped

- A plan site waiting for its callee's JIT fate looked at again only
  every 32 calls (it worked its plan out on every call): Laravel
  +0.035%, MW Api −0.03%. The extra cost is spread over unchanged code
  (an inlining shift in the one-unit LTO build), but it costs an app, so
  it stays out; it may ride along with a change that more than pays.
- Arguments of a planned call read without a bounds test each (one
  length test up front, `get_unchecked` after): Laravel +0.05%, MW Api
  +0.13%, `f()` +6. The compiler already folds the per-element tests;
  the up-front test and the re-derived slices cost more.
- Not built, from the line-level profile: a lazy release state (~8
  stores a call, but every consumer of a released frame would have to
  restore the header, and `caller_strict`, `direct`, `plain` are public
  fields with 170+ uses), a header template copied from the plan (the
  same fields regrouped), a result move specialised on the plan's
  `dst` (~2 compares). The census pools remove whole unplanned calls
  (hundreds of instructions each) and came first.

### Next

- Measure `PLAN_CCONST` and the polymorphic plans on perf/call-plans-3.
- Other ops between a call's start and its sends (`Rope`, `Coalesce`,
  `FetchObjProp`): ~1.0M MW calls.
- Method sites that never build a plan (`site_accessor != 1`), and the
  JIT wait, without a cost to Laravel.

Measured apart on fa471d70 (29 Nov, evening): the class-constant argument kind alone gives Laravel unit 122.200G → 122.022G (−0.15%) and MW Api 238.401G → 237.604G (−0.33%), and it landed. Together with the polymorphic method plans the pair gave Laravel +0.013% and MW Api −0.18%, so the polymorphic plans cost both apps. They wait on `poly3b` (3276f783): find the cost first.

### Polymorphic method plans, dropped (29–30 Nov 2026)

Up to three further plans per method site (`Plan::alts`), one per method,
tried out of line after `call_plain` declined. Census (Laravel unit / MW
Api): 1.42M / 3.79M tries, 0.47M / 2.63M calls made by an alternative,
0.43M / 0.68M tries that could not make one (155 / 665 were ever made;
the rest failed again on every call), 0.05M / 0.37M declines for the
plan's own class. With the failed attempts capped at 8 per plan and a
cheap class test first, against a7fdf782: Laravel +0.18%, MW Api +0.08%,
the ruler ±1. Even with 2.6M MW calls planned through an alternative the
total got worse. Two suspects, not verified: an alternative takes calls
off the prepared path, where the JIT counts a function's calls before it
compiles it whole; and a site alternating between methods leaves the
pooled frame released for the other function, so each planned call
readies it (`ready_frame_slow`).

### Where unprepared sends come from (MW Api / Laravel, sends)

- after `new` whose prepared constructor call a nested call in its
  arguments flushed (`new Foo(bar())`): ~2.0M / 0.15M, the bulk of MW's
  6.8M flushes; keeping the outer call prepared across a nested one needs
  a stack of prepared calls;
- `InitFCall` sends of places after a flush: ~0.7M MW;
- `static::` calls with literal arguments: 0.30M Laravel.

### Accessor-marked method sites, measured, not landed

A method site whose first call was an accessor (`site_accessor == 2`)
never works out a call plan, though 1.02M MW / 0.56M Laravel calls there
go to a user method that is none (the accessor path hands it on). Letting
such a site build its plan for the object at hand (85afd1e8, on 898c7587):
MW Api −0.24%, Laravel unit +0.09%, PHPT 0 changed, ruler ±1. Laravel's
accessor objects at those sites now try the plan first and decline (the
class differs) before their accessor path. With the plan remembering
the last two classes whose method is another (2024224c, a negative mark
that skips the method lookup of their decline): MW Api −0.35%, Laravel
+0.075%, so the decline itself, not its lookup, is what Laravel pays.
Both parked on branch accplan. Next: build the plan only at sites whose
non-accessor calls dominate (a per-site count), so that an accessor
site's objects never try a plan.
