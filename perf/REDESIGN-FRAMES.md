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

### The header view, done (1 Dec 2026, branch `perf/frame-header-view`)

Every `Frame` field but `slots` is private, reached through accessors
(e8128998 iterators and finally states, 45e8294d the flags, 57da5b45
pending calls, closure and statics, ea2dbf61 the argument buffer,
1b9db3e4 the code, 744fa70b the rest). Where a user needs two fields at
once, a split accessor lends them apart (`slots_iters_mut`,
`calls_slots_code_mut`, `closure_slots_mut`, `slots_args_mut`,
`slots_code_mut`). `slots` stays a public field on purpose: `FrameSlots`
already hides its storage behind raw bases (`cvs()`, `tmps_mut()`,
`split_mut()`), so 3.4 repoints those bases into the block and its ~990
users do not change.

Every step measured neutral against its parent: laravel-routes and
kit-routes within 0.01%, MW Api +0.03% (layout), JIT-off per call
identical. One defect was caught by PHPT and fixed (d15e9cc3): turning a
bool field into a getter makes `std::mem::take(&mut f.flag())` take from
a temporary, which compiles. The converted flags were searched for that
pattern; ext/zend_test and ext/opcache are now part of the gate.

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

## Stage 3.6 plan: fibers on their own frame stacks (2 Dec 2026)

Measured on `perf/statics-plain` (1cbd4226, x86, callgrind, JIT off):
`f2($x, $y)` 667 (C 169), `$o->m($x, $y)` 793 (C 221). Per call of `f2`:
`call_plain` ~260, `run_tape`'s share ~114, `return_plain` ~173, the
result store ~46. No source line of the three is above 9 instructions:
the trims left (kind-free argument copy, done in 1cbd4226: −18) are worth
a few each, as 3.4a found for the flags.

The block stack (3.4/3.5) cannot start while fibers move frames: today a
resumed fiber's frames are spliced into `vm.frames` at the index `base`
they started at (`fiber_switch_in`), with filler frames or a stash of the
resumer's frames (`fiber_install_prefix`) so that indices line up, and
`ReflectionFiber` splits and re-joins the vector (`reflection/misc.rs`).
A block stack has no middle to splice into. So this stage comes first:

1. **A fiber owns a `FrameStack`.** Resuming swaps it in as `vm.frames`
   (`std::mem::swap`, nothing moved) and keeps the resumer's stack in a
   chain (`vm.resumers: Vec<FrameStack>`, php-src's
   `stack_bottom->prev_execute_data = EG(current_execute_data)`).
   Suspending swaps back. No fillers, no stash.
2. **Indices become per stack.** The ~200 index sites in 34 files
   (`frames.len()` 117, `frames[i]`/`get(i)` 77, 22 `base: usize`
   parameters, `tape_base` 18, `running_fiber_bases`) fall in three
   groups:
   * the run loops' bottom frame (`base`, `tape_base`): an index into the
     current stack, which is what they already are while their loop runs
     (a loop below a fiber switch is suspended on its coroutine until the
     switch back);
   * walkers over every frame (backtraces, the GC's frame scan,
     `func_get_args` of a caller, `debug_backtrace`, the observer): walk
     the current stack, then each resumer's, newest first;
   * fiber bookkeeping (`d.base`, `running_fiber_bases`): gone; a fiber's
     frames are its whole stack.
3. **Checks:** Zend/tests/fibers, ext/reflection (ReflectionFiber), the
   GC tests with fibers, ext/zend_test's observer fiber tests, plus the
   usual gate. Expected to be neutral on the apps (no fibers there) and
   cheaper per fiber switch.

Estimate: two to three days. Then 3.4: blocks on each stack, header and
slots in one block, generators' frames in heap blocks.

### Stage 3.6: the sites, classified (2 Dec 2026)

A full pass over `crates/*/src` (multi-line forms included) found 428
frame-index sites, not ~200: **233 LOCAL, 60 CALLER, 92 WALK, 43 FIBER**.
The list, by file and line, is `perf/stage36-sites.md` (taken on
e827f48a; recheck line numbers before use). Decisions it forces:

* **Each fiber stack starts with a hidden builtin frame** (php-src's
  `zend_fiber_function` frame; today `fiber_start_internal` pushes it on
  the resumer's side). With it, the 60 CALLER sites (`len - 2`: strict
  types of the caller, `func_get_args`, `get_called_class`, `compact`,
  `extract`, `Closure::getCurrent`, ...) see what php-src sees at a
  fiber's bottom and need no change.
* **A root-stack handle for the global scope.** 21 sites take frame 0 as
  `{main}` (`main_is_global_top`, `global_scope_top`, `GlobalCv`,
  `global_slot_addr`, the cached global reads in `exec/spec.rs`,
  `store_in_globals`, `bind_global_cached`). Inside a fiber they would
  read the fiber's first frame as the global scope, silently. They get
  `Vm::root_frames()` (the outermost resumer stack, or `vm.frames` when
  no fiber runs) and must be converted in the same commit as the swap.
* **A chain walker for the 92 WALK sites:** `Vm::walk_frames()` (the
  current stack top-down, then each resumer's). 45 are nearest-match
  searches (nearest user frame for `static::`, strict types, the error
  location); they only cross when every frame of the fiber stack is a
  builtin (`new Fiber('intdiv')`), which is observable in error
  file/line. 26 are full walks (backtraces, the GC root scan, symbol
  table mirrors) or keys into side tables.
* **Index-keyed side tables become (stack, index)**: `attribute_call_sites`,
  `trampoline_entry`, `CallerSymbols.frame`, `cv_root.frame`, and the
  depth markers `including`, `QUIET_AT`, `PENDING_NONVAR_REF` (a fiber
  switch inside their window is unlikely, but possible).
* **Per stack:** the 50,000-frame limit; the frame pool (each fiber stack
  pools its own frames); `drop_pool` before `memory_get_usage()` must
  drop every stack's pool. The GC root scan covers `vm.resumers` too.

Order: (1) add the hidden bottom frame on the fiber side, behaviour
unchanged; (2) `walk_frames` / `root_frames` / (stack, index) keys,
introduced while there is still one stack, so each conversion is checked
by the gate on its own; (3) the swap itself, deleting fillers, stash,
`base` and `running_fiber_bases`. Checks per step: Zend/tests/fibers,
ext/reflection, ext/zend_test (observer fiber tests), the GC tests, the
usual gate, and `new Fiber('<builtin>')` error locations against C.

### Stage 3.6 progress (2 Dec 2026, branch `perf/frame-stack`)

* Step 1 (a2e0029a): every fiber's frames start with a nameless internal
  frame. It exposed `get_called_class()` (and `get_class()` /
  `get_parent_class()` without arguments) looking only at `len - 2`; they
  now walk past unscoped internal frames as `zend_get_called_scope` /
  `zend_get_executed_scope` do (`new Fiber('get_called_class')` gives
  "Fiber", as in C; a Rust test pins it).
* Step 2a (ce42404c): the 21 ROOT sites read `Vm::root_frames()` /
  `root_frames_mut()` / `root_is_current()`. One site needing a split
  borrow reads the field and is marked `ROOT (stage 3.6)`.
* Step 2b (2933a718): the 41 `frames.iter().rev()` searches call
  `Vm::walk_frames()` (concrete `Rev<FrameIter>`: an opaque iterator
  kept borrows alive across later `&mut vm` uses).
* Each step: PHPT gate 0 of 12,630 changed; Laravel and the global/call
  micros unchanged.

* Step 2c (badd0deb): chain indices. `Vm::chain_len()` /
  `chain_frame(i)` / `chain_frame_mut(i)` number every frame oldest
  first (root stack first, then each resumed stack); `chain_base()` turns
  a current-stack index into a chain index. The backtrace, the argument
  lists it reads, `attribute_call_sites` and `trampoline_entry` use them;
  `func_get_args()` passes `chain_base() + idx`. The order-free full
  walks use `walk_frames()` / `walk_frames_mut()`.
* Step 2d (77568878): `nearest_code_frame()` and
  `rebuild_chain_symbol_table()` for the HTTP wrapper's and zend_test's
  `set_local_var`. `rebuild_symbol_table(idx)` stays a current-stack
  index (CallerSymbols: the caller is on the current stack, a fiber's
  bottom frame included).

Step 3, the swap, changes only these accessors' bodies plus fiber.rs and
ReflectionFiber: `FiberData` holds a `FrameStack`; `fiber_switch_in`
swaps it with `vm.frames` and pushes the resumer's stack on
`vm.resumers`; `root_frames()` is `resumers.first()` or `frames`;
`walk_frames()` chains `frames` then `resumers` newest first (a struct
without drop); `chain_len()` sums, `chain_frame(i)` indexes through
`resumers` then `frames`; `chain_base()` is the resumers' total;
`root_is_current()` is `resumers.is_empty()`. Deleted: fillers, stash,
`base`, `SLACK`, `running_fiber_bases` (the zend_test observer marks a
fiber's bottom by its nameless frame instead). Still to check then: the
GC scan of suspended fibers' stacks (`gc/traverse.rs`), `drop_pool`
before `memory_get_usage()` for every stack, the 50,000-frame limit per
stack, and the depth markers (`including`, `QUIET_AT`,
`PENDING_NONVAR_REF`) across a switch.

* Step 3 (the swap): `FiberData::stacks` holds a suspended fiber's
  `FrameStack` (plus the stacks of fibers suspended with it, a
  `_ZendTestFiber` inside a `Fiber` or the reverse: one stack per running
  fiber, so running fiber `k` of `vm.fibers` runs on chain stack `k + 1`).
  `fiber_switch_in` swaps it in as `vm.frames` and pushes the resumer's
  on `vm.resumers`; on the way back it splits them off again and frees
  their spare frames (`FrameStack::drop_spare`: a suspended fiber keeps
  no pool). Deleted: fillers, stash, `base`, `SLACK`,
  `running_fiber_bases` (zend_test's observer reads
  `Vm::fiber_stack_starts()`, chain indices). `walk_frames()` is a chain
  of the current stack and the resumers' (`FrameWalk`, a nameable
  `Chain<Rev, FlatMap<.., fn>>`), `ReflectionFiber::getTrace()` swaps the
  fiber's stack in alone. `memory_get_usage()` drops every resumer's
  pool. One reader still walked the current stack only (the
  "[no active file]" test of `init_throwable`), found by `new
  Fiber('intdiv')`; a Rust test pins it and backtraces of a fiber resumed
  from deeper stacks. The 50,000-frame guard is per stack now (a fiber's
  is bounded by its native stack long before); the depth markers
  (`including`, `QUIET_AT`, `PENDING_NONVAR_REF`) hold current-stack
  depths and are only compared while their stack is current.
* Measured after step 3 (release, x86 callgrind; base d1d78546, before
  stage 3.6): Laravel route:list 739.92M → 740.08M (+0.02%), PHPUnit
  1,318.63M → 1,318.99M (+0.03%); JIT-off micros `f2` 685 → 667 and
  `$o->m` 812 → 793 (1cbd4226's all-variable arguments), `global $x`
  1,156 → 1,180 (+24: choosing the root stack, `resumers.first()` or
  `frames`, costs registers across `bind_global_cached`; a const-generic
  split for the no-fiber case won only 2 and was dropped).
* 742e5f50: `QUIET_AT`, `PENDING_NONVAR_REF` and `including` hold
  `Vm::frame_key()` (the running frame's address) instead of a depth, which
  could match a frame of another stack after a switch. Gate 0 of 12,630
  changed.

## Where Laravel's PHPUnit run goes, against C (2 Dec 2026, after 3.6)

Callgrind, x86, release, `appcg.sh` setup; C 8.5 with the same INI scan
dir plus its own conf.d (opcache off in the CLI: both compile every file).

| | ours | C 8.5 |
|---|---|---|
| total | 1,318.9M | 982.9M (ours 1.34x) |
| startup (`-r ''`) | 21.4M | 56.3M |
| lexer, exclusive | 243M | 247M (`lex_scan`) |
| parser, exclusive | 313M (+ validator ~39M incl.) | 188M (`zendparse`) |
| compiler, exclusive | 226M | (in unnamed statics; `pass_two` 23M) |
| allocator + memcpy | 183M | ~90M (`_emalloc`/`_efree`/memcpy) |
| executing (`run_tape` and the call ops) | ~79M | (`execute_ex` 9.6M excl.) |

`compile_source` is 74% of our run. The frame work (3.4/3.5) acts on
the ~15% that executes; the parser (+125M against C, spread thinly: no
source line above ~6M) and allocation (+90M) are the larger gaps. The
lexer is at parity. First cut: indentation skipped eight bytes at a time
(`skip_spaces`, SWAR), lexing 263.9M -> 260.6M on the 1,889 files,
token and AST hashes unchanged.

Outside compiling, the same run (callgrind `--toggle-collect` on
`compile_source_default` / `compile_file`): ours 342M, C 136M (startup
included: 21M vs 56M). Executing and calling is ~141M of ours; class
linking ~29M, name hashing ~25M, allocation ~22M, tape lowering ~12M,
path resolution ~11M, a long tail after. So the frame work (3.4/3.5)
does have a ~100M target in the apps; the parser has a similar one.

Validator trims (parse of the 1,889 files, with the lexer cut above:
622.9M -> 615.6M, hashes unchanged, gate 0 of 12,630 changed): a
method's context records constructor/destructor as a flag instead of a
lower-cased copy of its name (one allocation per method), and literal
leaves are answered before `expr_full`'s large prologue (its entry and
exit were the validator's two costliest lines).

Class-linking trims (Laravel PHPUnit, the 1,453 classes it links):
`variance::check_class` 10.95M -> 8.68M. `interface_method_protos` walked
every method of `method_order`, inherited ones included, with a name
lookup each, to find methods taken from interfaces; a walk over the
table's values now finds that most classes have none. The hook check
skips a parent's unhooked properties before looking them up, and
`#[\Override]` validation walks the methods by name only when one is
marked (its constant and property checks still run: a first version
returned early and failed 26 override tests, caught by the gate).
Totals with the lexer and validator cuts, against 3.6's d598f9b9 base
build: route:list 740.08M -> 733.35M (-0.91%), PHPUnit 1,318.99M ->
1,307.76M (-0.85%). Gate 0 of 12,630 changed.

Name tables hashed with the strings' own hash (`ZStrHasher`): `ZStr`
feeds `ZSTR_HASH` (cached in a block, a multiplication in a word) to
the hasher, and every `ZStr`-keyed map in php-vm (`NameMap`, `NameSet`,
`cv_index`, the side tables) uses `ZStrBuildHasher`, which hashes a
`&[u8]` probe to the same value. Laravel route:list 733.35M -> 732.81M,
PHPUnit 1,307.76M -> 1,306.24M (-0.12%, less than the 12.6M the byte
hashing cost: probes by bytes still hash them, and fresh strings
compute their hash once). Gate 0 of 12,630 changed; per-call micros
unchanged. A `ZStr`-keyed map under any other hasher must not be
probed by `&[u8]` (the doc of `impl Hash for ZStr`).

Boxed errors in the front end: `PResult<T>` (parser, validator) and
`CResult<T>` (compiler) carry `Box<ParseError>` / `Box<CompileError>`.
Inline, the 56-64-byte error made every result larger than two
registers, so each `Ok(())` and `?` went through memory. Parse of the
1,889 files 615.6M -> 610.6M (hashes unchanged); Laravel route:list
732.81M -> 727.54M, PHPUnit 1,306.24M -> 1,297.10M (-0.70%). Gate 0 of
12,630 changed.

Tried and dropped (2 Dec 2026): the lexer's `next_kind` inlined into the
parser's token fetch (`front_slow`), to save the call's register spills
(~13 instructions a token at its entry and exit): parse 610.6M -> 632.3M
(+3.5%), the scanner's register allocation is worse inside the bigger
function. Raising the parser's scratch-list keep limit (64 -> 4096):
no change. Runtime profile after the boxed errors: no single item above
the interpreter's own (`run_tape` 16.6M); the ZStr->ZStr `get` that
shows 8.4M is the method tables' lookup folded with it (identical code).

## The profile-guided build, measured (2 Dec 2026, on 15432a1b)

`scripts/pgo-build.sh` (training: Zend/bench.php, micro_bench, perf/bench/suite,
and the php-src test folders; nothing of Laravel), against the plain release
build of the same commit, x86 callgrind:

| | plain | PGO | C 8.5 |
|---|---|---|---|
| Laravel route:list | 727.54M | 689.44M (-5.2%) | |
| Laravel PHPUnit | 1,297.10M | 1,232.84M (-5.0%) | 982.9M |
| acceptance, 82 workloads, geomean vs C | 0.353x | 0.348x | 1 |
| acceptance, worst workload | | zend:ary2 0.98x | |

The apps gain most (the front end and the cold paths are laid out for
the paths taken); the benchmark workloads, mostly JIT-compiled, 1.5% on
the geomean. A handful of per-op `ops:` rows read 1-2 instructions more
(abs 12 -> 13, userfunc 14 -> 15). PHPT gate with the PGO binary: 0 of
12,630 changed. Acceptance passes either way.

## Runtime outside compiling, by subsystem against C (2 Dec 2026)

Inclusive costs outside `compile_source_default` / `compile_file`
(Laravel PHPUnit, plain release 521934a2). C: `execute_ex` 76.5M of
which class binding (`do_bind_class`) 7.4M, `tsrm_realpath` 9.4M,
startup with its `dlopen`s ~56M. Ours: `run_tape` 119.8M, class
declaration and linking ~32M of own work for 1,453 classes
(`build_class` 17.3M: hash-map building spread over hashbrown and the
string code, no `classlink.rs` line above 0.15M; `check_class` 8.6M;
override and inheritance checks 4M), path resolution 10M (C 9.4M).
The JIT changes nothing here (`BUZZS_JIT=0`: 1,294.4M vs 1,295.5M):
this is cold code, run a few times each. Class linking is a contained
~20M target (one subsystem, one crate); the interpreter's cold-path
cost (tape lowering 12.9M, plan building, first-call caches) is the
other.

Class linking, first attempt (dropped): methods' lower-cased names made
once at compile time (`MethodDecl::lc_name`) instead of at each link:
Laravel PHPUnit 1,295.43M -> 1,295.11M (-0.02%). In these apps every
class is compiled once and linked once, so moving work from link to
compile saves nothing; only removing it does. The ~32M of own linking
work splits into trait binding 5.2M (`trait_method_copy` per used trait
method), method/property/constant table building ~6M (hashbrown inserts
and the parent's entries re-probed one by one), `check_class` 8.6M
(3,068 obligations at ~1,150 each, 40k method-table probes), property
declaration clones 1M. The structural cut is to start a child's tables
from the parent's (a hashbrown clone: control bytes copied, entries
refcounted) instead of re-inserting each inherited member, which needs
the own-before-inherited override logic and the trait binder to tell
inherited entries apart (today they rely on the table holding only own
and trait members while they run).

Class linking, inherited tables copied: a child's method table and its
constant list/map start as a clone of the parent's (when the parent has
no private constants); the trait binder treats an entry whose scope is
not the class as absent until inheritance runs, and the declaration
order gets only the names that are new. Laravel PHPUnit 1,295.43M ->
1,293.83M (-0.12%), route:list 727.04M -> 725.18M (-0.26%); PHPT gate
0 of 12,630 changed.

Signature checks (`check_class`, 8.65M for 3,068 obligations): types
without class-like members are compared by mask alone (no `Ty` built,
no allocation); the child's class is looked up only when a prototype
member needs it (a return type naming the parent's class needs none,
as in C); display names are made only for a message; the interfaces a
method is checked against are filtered once per class. Laravel PHPUnit
1,293.83M -> 1,292.23M (-0.12%), route:list 725.18M -> 724.13M; PHPT
gate 0 of 12,630 changed.

Trait method copies share their parameter list: `UserFunction::params`
is an `Rc<Vec<ParamInfo>>`, so `trait_method_copy` (once per class and
trait method) bumps a count instead of cloning every `ParamInfo` with
its types, defaults and attributes (1.6M in PHPUnit). `Rc<[ParamInfo]>`
was tried first: converting each compiled function's Vec into it
copies the elements again (+1.3M at compile time), cancelling the gain.
Laravel PHPUnit 1,292.25M -> 1,291.46M (-0.06%), route:list 724.13M ->
723.24M; PHPT gate 0 of 12,630 changed.

Link-time checks that walked the whole method table: the abstract-method
check probes it per name only when a walk over its values finds an
abstract method (−1.85M); `check_override` looks for `#[\Override]` in the
declaration's and the used traits' methods, not the inherited ones;
`check_interface_methods` makes display names only for an error; own
property declarations are borrowed (`Cow`), not cloned, in `build_class`
(together −2.66M). Laravel PHPUnit 1,291.46M -> 1,286.96M (−0.35%),
route:list 723.24M -> 720.27M; PHPT gate 0 of 12,630 changed (all but
the `Cow` change; that one: 2,372 class/trait/property/reflection tests).

Property tables: the parent's property map is cloned whole when it has
no private entry, and each declaration looks up the property and static
maps once (it probed them up to six times). PHPUnit 1,286.96M ->
1,286.53M, route:list 720.27M -> 719.91M; gate 0 of 12,630 changed.

Where the rest is (PHPUnit, 2 Dec 2026): C spends 847M in `compile_file`
(zendparse 523M of it, lex_scan 292M inclusive) and 136M on everything
else. Ours: compiling 967M (parsing 608M, +85M; lowering 346M, +22M),
everything else 320M (+184M). Our lexer (`next_kind` 167M +
`scan_label` 40M) is below C's `lex_scan`: the front-end gap is in the
parser and the AST, and the largest single gap is now outside compiling.

Runtime outside compiling, by area (PHPUnit; full profile minus one
with `--toggle-collect='*compile_source_default*'`): 323M, against C's
136M (`--toggle-collect=compile_file`; C's execute_ex itself 11M,
malloc+emalloc ~20M, dynamic linking 21M). Ours: interpreter and calls
120M, allocation and drops 41M, uncategorised VM helpers 66M (builtin
call glue, `discard`, `read`, `place_fetch`, ...), class linking 18M,
string/memory primitives 16M, builtin registration and signatures 15M
(`sig_head`, `ClassBuilder::register`, php_dom `is_subclass_uncached`
2.2M), include path resolution 13.6M (`vcwd::Walk::resolve` 6.4M),
tape lowering 11.5M, hashing 9M. Startup alone is close (empty script:
22.8M vs 20.0M). No single item dominates: the gap is spread over the
cold-code paths of the interpreter.

ext/dom's subclass matrix (built on the first `is_subclass` question,
which Laravel's PHPUnit run asks): each class's row is now itself plus
its parent's and interfaces' rows, instead of ~2,400 pairwise walks with
a linear name search per step. PHPUnit 1,286.53M -> 1,284.28M; a test
checks every pair against the old walk.

Looked at and left: include path resolution (`tsrm_realpath` 10.0M,
C 13.2M), startup (empty script 22.8M vs C 19.9M, spread over class
registration and dynamic linking), parser token buffer (`front_slow`
~77 instructions per token, already field-by-field; prologue/epilogue
~12M) and compiler Vec growth (~20M over a dozen vectors, 1-3M each).

Parser token handoff (`front_slow`, 77 instructions a token, 67M in
PHPUnit): a token scanned into the empty buffer is noted as the front
token straight away (its kind known, no doc comment possible) instead
of being re-read from the ring; it is written to the head slot without
the room check and ring arithmetic; the lexer's value is taken only
when there is one (`Lexer::has_value`), not copied out on every token.
Parsing the 1,889 Laravel files: 610.68M -> 597.33M; tokens and ASTs
identical (`parse_files check`). Laravel PHPUnit 1,284.28M ->
1,270.85M (-1.05%), route:list 719.92M -> 712.23M; gate 0 of 12,630
changed. Left: function entry/exit 14 a token, lexer state tests ~9.

`front_slow` saved six registers a token for its rare paths: those are
now out of line (`push_lexed_slow`, `front_apply`, both cold), and the
source slice is read again after the scan, so only `self` is live across
it. Parsing the Laravel files 597.33M -> 593.43M (identical output);
PHPUnit 1,270.85M -> 1,266.95M, route:list 712.23M -> 710.01M; gate 0
of 12,630 changed.

The lookahead ring's head index is masked where it is used (it always
is below the ring size), so reading the current token has no bounds
check: parsing 593.43M -> 589.51M; PHPUnit 1,266.95M -> 1,263.10M,
route:list 710.01M -> 707.81M; gate 0 of 12,630 changed. Tried and
dropped: one `plain_lexing` flag for the two tests before each scan
(+0.8M); growing the parse region's last block in place on realloc
(-0.03M: the growing vector is rarely the last block).
Also dropped: `memchr` for phar's include-time filename probe
(`has_marker_in_filename`, `util::find`): PHPUnit +0.05M, the paths are
too short for it to pay.

Interned-string table: first size 8,192 slots (was 1,024), skipping
three early rehashes (the table grew 7 times compiling Laravel's
PHPUnit run, 2.9M): PHPUnit 1,263.10M -> 1,262.78M, route:list
707.81M -> 707.60M, empty script +3.8K. Measured and dropped: a tape
built after twice as many untaped ops as the function has (PHPUnit
-0.5M, route:list 0; 4x: +0.3M/+0.7M), so the threshold stays.

`Compiler::lit_str` interns the bytes directly (`ZStr::intern`) instead
of building a counted string that `lit_idx` then interns (and frees,
when the string was interned already): PHPUnit 1,262.78M -> 1,259.89M,
route:list 707.60M -> 705.35M; gate 0 of 12,630 changed. The same for
string literals in expressions (`ExprKind::String`) changed nothing
(±0.03M) and was dropped.

Lexer: `next_kind` cleared the last token's value and error by
assignment every token, running their drop glue (~9 instructions a
token); both are tested first (almost always empty already). Parsing
the Laravel files 589.51M -> 585.04M (identical output); PHPUnit
1,259.89M -> 1,255.43M, route:list 705.35M -> 702.75M; gate 0 of
12,630 changed.

Compile-side line profile (release with line tables, compiling only,
939M): no line of our own above ~5M. The largest items are library
lines: `?` moving 72-byte `Expr` results up the recursive descent
(result.rs, 24M, all in the parser), drop glue (19M, half of it the
lexer's, now fixed), the counting allocator's accounting (atomics
11M, relaxed loads/stores). The `?` cost is the case for a smaller
`Expr` (boxed rare kinds, 72 -> 32-40 bytes).

Parser: skip the calls that would do nothing. A primary is passed to
`parse_postfix` only when it is parenthesized or a postfix token
follows, and to `finish_variable` only when it is a variable; an
operand goes to `parse_binary_loop` only when an operator, `?`,
`instanceof` or `|>` follows. Each skipped call moved the 72-byte
`Expr` in and out. Parsing the Laravel files 585.04M -> 575.42M
(identical output); PHPUnit 1,255.43M -> 1,245.83M (-0.77%),
route:list 702.75M -> 696.57M; gate 0 of 12,630 changed. The two
helpers must be `inline(always)` (as plain `inline` they stay calls:
+6.6M). `#[inline]` on `parse_unary` changed nothing.

`parse_expr_bp` returns the operand's result as it came when nothing
follows (no `?` unwrapping it and `Ok` re-wrapping it, two copies of
the 72-byte `Expr`): parsing 575.42M -> 573.78M; PHPUnit 1,245.83M ->
1,244.13M, route:list 696.57M -> 695.53M; gate 0 of 12,630 changed.

Positional arguments and array items built in place (php-parser `parse_args_into` skips `parse_argument` for an argument that cannot be named, spread or `?`; `parse_array_pair` pushes its `ArrayItem` into the list instead of returning it): parsing the 1,889 Laravel files 573.78M → 571.93M; Laravel route:list 695.53M → 694.35M, PHPUnit 1,244.13M → 1,242.31M. Token/AST hash unchanged, PHPT gate unchanged.

### Runtime profile after c703ebab (2 Dec 2026, profiling build, Laravel PHPUnit)

Full run 1,376.0M, inside `compile_source_default` 1,025.1M, outside 351.3M (C: 136M).
Self costs outside compiling: no function above 9.3M (`run_tape`), `memcpy` 9.0M from
hundreds of callers (none above 0.9M), then a long tail of 1–4M items. Inclusive:
interpreter + calls ~120M, class declare/link ~50M, builtin calls ~43M, includes 39M
(path resolution 10M, at or below C's), tape building 12.9M (`lower_op` 32,802 ops at
~245 each; hottest line 1.4M), SPL iterator method calls ~15M, DOM methods ~6M, dynamic
linking at startup ~6M. PHP's `realpath()` is 1,248 calls at ~3,800 each through
`tsrm_realpath`, the same path C takes. Nothing here is a single fix; the gap is the
per-op and per-call cost of code that runs a few times.

### Where the gap to C is, profile-guided build at 9a354500 (3 Dec 2026, Laravel PHPUnit)

Total 1,165.2M vs C 982.9M. **Compiling is at C's level**: inside
`compile_source_default` 861.0M vs C's `compile_file` 846.5M (+1.7%). The gap is
running the code: 304.2M vs C's 136.3M.

C's runtime is mostly fixed costs we do not pay (dynamic linking of its shared
extensions ~25M, allocation ~20M); its whole interpreter, `execute_ex`, costs
~11M of its own. Ours, runtime only: `run_tape` 17.6M, `Vm::run` 16.5M (code
without a tape), `return_plain` 7.4M, `step_ext` 7.2M, `run_call` 6.6M,
`call_plain` 5.7M, `push_simple_ucall` 4.6M, `op_send` 3.8M, `run_steps` 3.7M:
about 75M. About 45,000 user calls (34,108 `return_plain` + 10,661
`return_simple`) at ~690 instructions of call-path code each. Then class
linking ~30M (C ~7M), tape building ~12M, include paths ~14M.

Line profiles of these are flat (no line above ~1M): the cost is the layering
(`Vm::run` -> `hot::run_steps` -> `step_ext`, entries into `run_tape`, call
plans, frame set-up and release) rather than any one step. Closing it needs
the interpreter loop and call path restructured (one dispatch loop over one
instruction form, frames in one stack block), not further trims; the
`target/perfwork/buckets.py` and `rtdiff.py` scripts reproduce the split.

#### Op counts (temporary counters, not committed; Laravel PHPUnit, 3 Dec 2026)

About 380,000 dispatches: 98,000 iterations of `Vm::run`'s op loop and 281,000
tape instructions (the same with the JIT off). At ~75M of interpreter and call
path self cost that is ~200 instructions per dispatch; C's `execute_ex` runs
the same code in ~11M.

The tape hands control back ~79,000 times: `TOp::Exit` 51,800 (an op it has no
instruction for), `Ext` 19,600, `VmOp` 7,900, each a round trip through
`run_tape`'s exit, `Vm::run`'s checks and a later re-entry. Ops in the general
loop: `FramelessICall` 13,977, `Nop` 13,833, `Send` 8,549, `ArrayAdd` 8,318,
`Bin` 7,622, `DoCall` 6,644, `Return` 5,199, `InitStaticCall` 3,179, `AssignCv`
2,683, `InitMethodCall` 2,663, `FetchObjProp` 2,553, `AssignObjProp` 2,349,
`InitFCall` 2,204, `Free` 2,024, `Include` 1,998, `DeclareClass` 1,809. Tape:
`CallInit` 36,548, `JmpZT` 22,153, `Jmp` 14,621, `FeFetchV` 13,696, `FramelessQ`
13,293, `AssignT` 8,767, `FetchObjProp` 8,557, `StaticProp` 7,747.

Plan, in measurable steps: (1) tape rows for the general-loop ops above
(builtin calls not yet taken, `ArrayAdd`, `Send`, `Bin`, `AssignCv`), so a
function's ops stay on the tape instead of exiting; (2) `Nop`s skipped when the
tape is built (and by the general loop's jump targets); (3) then the call path
on the tape (`DoCall`/`Return` rows that make the frame switch in place), and
only after that the frame layout.

#### The remaining builtin-call exits (73b70322, 3 Dec 2026)

After 73b70322 the frameless calls no longer decline, but 13,254 still leave
the tape: 13,138 of them are the two `str_starts_with()` of one loop,
PHPUnit's `TextUI\Application::preload()`, which walks Composer's class map
(about 7,000 entries) and does `require_once` inside the loop. A `require`
in a function attaches a symbol table to its frame (the included file runs
in that scope), and a frame with a symbol table is not `usable()` by the
tape: the whole loop runs in `hot::run_steps`, which hands every op it has
no step for back to `Vm::run`. So one such loop costs ~10M.

C keeps one copy of each variable (the symbol table holds `INDIRECT`
pointers to the CV slots), so attaching a table changes nothing for its
handlers. Ours keeps the value in both places and syncs on every write,
which is why the tape refuses such frames. Letting the tape run in them
means making its CV-writing rows sync (or making the table point at the
slots, as C does): the next structural step on this path.

#### After the symbol-table fixes (29c2e824, 5c0952bb, 3 Dec 2026)

Laravel PHPUnit, profile-guided build: 1,154.5M -> **1,143.6M** (C 982.9M,
1.16x); route:list 649.1M. A function that includes a file now gets its
variables back into its slots when the include returns, so PHPUnit's
preload loop stays on the tape.

Runtime only (profiling build, compile excluded): 326M. Call counts from
callgrind: `run_tape` entered 19,004 times (the ~79,000 tape exits above
are gone but for these), `step_ext` 27,476, `run_steps` 1,992;
`return_plain` 33,751 (~200 instructions of its own each), tape
`call_plain` 22,199, general-loop `push_simple_ucall` 16,230, `op_do_call`
5,725, `op_init_method_call_op` 3,698, `op_send` 3,402.

Measured and set aside (small or already at C's shape):
- class linking: 1,453 classes, ~28M (`build_class` 13.8M inclusive, mostly
  method/property table inserts inlined from hashbrown; `check_class` 7.5M;
  trait binding 6M): ~19k instructions a class. A 2x gain here is ~1%.
- include paths: 3,202 `tsrm_realpath` calls, ~3,100 instructions each
  (FNV key of the full path, one `lstat` for the file, cache hits for its
  directories), the same walk as php-src's.
- tape building: 32,802 ops lowered, ~11M.

The remaining gap is still the call path and dispatch (step 3 of the plan
above): `return_plain` + `call_plain` + `push_simple_ucall` + `run_call`
self costs are ~20M for ~56,000 calls and returns, against ~120
instructions a call in C's handlers.

Also measured (3 Dec 2026): opcache's `ensure_system_id` hashed every
builtin name once a request although opcache is off for the CLI (1.5M,
fixed in 9792b84a: PHPUnit and route:list -1.5M each). openssl's cipher
calls cost ~3M more than C's per request, all of it OpenSSL's one-time
initialisation, which C pays at startup instead. `array_literal_add`
(run-once config arrays, 8,174 elements) costs ~360 instructions an
element against C's few dozen: `array_key`'s numeric test of literal keys
(~106) and the generic operand reads; ~1M in all. `obj_walk`'s large
inclusive cost in callgrind is recursion through `__set`, not its own.

#### Cold code and when to build a tape (3 Dec 2026)

A reproducible cold-code workload: `target/perfwork/interp/cold.php`
(generated: 1,500 classes with a constructor, a static factory and two
small methods, and 1,500 functions with a two-element `foreach`, each
called twice). Runtime with compiling excluded: ours 127.5M, C 30.5M
(compiling 238.7M vs 194.5M; our empty script's startup is ~23M of the
127.5M). Its largest item is tape building: 19.1M (~340 instructions an
op lowered).

`Tape::ready` tapes any op array with a backward jump at once. Making
loops wait for 2-3x their op count in hot ops instead: cold.php runtime
127.5M -> 118.8M (-7%), Laravel PHPUnit -3.9M, acceptance unchanged (like
for like, within 0.03%). But then seven php-vm tests fail, because loops
run in the general loop longer, and it differs from the tape in what PHP
can observe: `debug_zval_refcount` (refcount 1 where php-src says 2,
`possible_roots_are_php_srcs`), object handle reuse (`spl_object_id`,
the `object_reuse` tests) and `memory_get_usage` (`literal_memory_is_returned`).
Those differences also exist today in loop-free code run once. Fixing
them comes first; the threshold change then follows (keeping loops taped
at once and raising only the loop-free threshold gains nothing: Laravel
-0.2M, cold.php worse).

Correction (same day): the seven failures were not differences PHP code can
see. Five `object_reuse` tests and one tape unit test assert counters of
the tape's own fast paths (objects made in a block at hand, call plans),
whose loops of 3-8 iterations no longer get a tape; their PHP output was
php-src's. The seventh, `literal_memory_is_returned`, was debug-build
bookkeeping (`vm::note_borrow`'s table of borrowed op arrays) counted as
request memory, now persistent. Those tests now opt into the old rule
(`php_vm::set_loops_at_once`), and the threshold change is in: loops wait
for twice their op count in hot ops, loop-free op arrays three times.

#### The first run of code (3 Dec 2026)

Where the cold-code gap comes from, measured per first call: 2,000
functions or classes, each run once, minus a baseline that compiles the
same and calls an empty function instead (`target/perfwork/interp/firstcall/`,
`k_X.php` minus `k0_X.php`, divided by 2,000; release build vs php8.5 -n):

| first run of                                   | ours  | C     |
|------------------------------------------------|-------|-------|
| a function of ~15 arithmetic/assignment ops    | 4,776 | 1,272 |
| a function building and reading a small array  | 5,797 | 1,533 |
| a function calling three builtins              | 4,601 | 1,535 |
| `new P(1, 2)` + `->sum()` (two declared props) | 7,531 | 1,164 |
| a function setting two stdClass dynamic props  | 12,388| 2,010 |

Hot loops are far below C (a two-call loop: 71 instructions an iteration
vs C's 420); the first run is 3.5-6x C. php-src pays almost nothing extra
the first time: its handlers fill a run-time cache slot on a miss with a
pointer store. Ours, per first property access: `prop_cache_fill` ~640
(a ~100-byte `PropCacheEntry` built, moved four times, the site's cache
vector allocated on the op array's first fill, weak handles taken) plus
the generic place walk the miss falls back to (~2,900 for a dynamic
property: `place_assign` -> `resolve_place_ex` -> `write_place` ->
`obj_walk` -> `write_property_ex`); per first instantiation
`class_defaults` ~660 (C builds the default table when linking); per op
in `Vm::run` ~200 instructions of dispatch.

So the remaining gap is a first-run problem, not a hot-path one. The
large step this asks for: misses that fill and retry in one pass (no
generic place walk after a cache miss on a plain object), a compact cache
entry (class pointer, slot, flags: what `CACHE_POLYMORPHIC_PTR` holds),
class defaults built at link time, and a general loop with less per-op
overhead.

`check_class` returned early only after walking a class's methods; for a
class with no parent and no interface it now stops before (1,000
instructions a class).

#### C's runtime by function (debug symbols, 3 Dec 2026)

With php8.5-cli's debug symbols, Laravel PHPUnit outside compiling splits
as: C `php_module_startup` 46.0M (26M of it `dlopen` of the shared
extensions), `zend_execute` of the script **76.5M**, shutdown ~3M; ours:
startup ~23M, `Vm::execute` **268.2M**. The script's execution is 3.5x C.
Inside C's 76.5M: the VM's own handlers ~18M self (`zend_vm_execute.h`,
`zend_execute.c/.h`), class linking ~9.6M (`zend_do_link_class`),
`realpath` caching ~9M (`tsrm_realpath`, the same as ours), allocation
~12M, hashing and strings ~10M. Builtins cost the same on both sides
(`realpath()` 5.5M vs 6.2M, `openssl_encrypt` 4.3M vs 4.3M). Ours spreads
over the call path (`call.rs` 11.8M, `tape/calls.rs` 10.2M self), the
tape (16.2M), frames (`vm.rs` 13.9M), strings (12.4M: lowercasing names,
interning, hashing at run time where php-src keeps lowercased literals),
class linking (~28M): no single item is above 2% of the gap.

#### Untaped code ran every second hot op generically (31622135)

Before an op array has its tape, `Vm::run` still handed a hot op followed
by another hot op to `run_tape`, which returned at once (no tape), and
`Vm::run` took the returned op for a declined one: it ran as the generic
op (`bin_slow` for `$d = $c * 2`). Every pair also cost a `run_tape` round
trip and was counted twice towards the tape threshold. Fixed: Laravel
PHPUnit -4.2M (plain), cold.php -12.8M, the first call of a 15-op
arithmetic function 4,776 -> 3,571 instructions (C 1,272).

Note on the per-call figures (`firstcall/k_X.php` minus `k0_X.php`): they
move when the baseline (an empty function called 2,000 times) moves; check
the absolute count of `k_X.php` too before calling a change a regression.

#### New dynamic properties from the property cache (d41e9acf)

`$o->name = v` for a property the object does not have yet missed the
cache and walked the generic place path (~2,900 instructions). For classes
that allow dynamic properties without `__set`, hooks, enum or readonly
flags, the cache entry now inserts into the dynamic table itself.
First-call props: 14,575 -> 8,731 instructions per call (C 2,010).

What the 8,731 still is (per call of `$o = new stdClass; $o->x = $a;
$o->y = $b; return $o->x + $o->y;`): ~1,000 per first write of a site
(entry built by `cache_entry_for`, stored by `store_entry`, the dynamic
table created), ~680 per first read, `new stdClass` ~1,035 (of which the
class-cache slot vector allocation ~280 and the name lookup ~245), return
~730, call setup and the rest ~1,300.

Laravel PHPUnit runtime (outside compiling, plain profiling build): 314M.
Class linking proper: `build_class` 13.8M (1,453 classes, ~9,500 each),
`variance::check_class` 7.0M (~4,800 each; 3,068 signature obligations at
~880), trait binding ~6M; C's `zend_do_inheritance_ex` +
`do_interface_implementation` are ~6M together. The 797 property writes
that still reach `write_property_ex` are mostly property hooks running
user code (3.5M of 4.8M).

PGO, d41e9acf: Laravel PHPUnit 1,131.5M (31622135: 1,131.6M), route:list
644.4M (644.5M). Laravel hardly creates dynamic properties; the change
helps code building `stdClass` objects, not this app.

#### Compiling is level with C under PGO; the gap is execution (3 Dec 2026)

Laravel PHPUnit, PGO d41e9acf, collected inside `compile_source_default`:
861M (C `compile_file` 847M). Outside it: ~270M against C's 136M. Of
that, our interpreter loops (`Vm::run`, `run_tape`, `step_ext`) ~40M and
the call/return functions (`push_simple_ucall`, `call_plain`, `run_call`,
`return_plain`, `return_simple`) ~26M (~500 instructions a call and
return), against ~18M for C's whole executor (handlers + `execute_ex`).
Class linking ~15M (C ~6M); path resolution even (ours 7M, C 7M).

Tried: tape threshold 6x the op count instead of 3x: Laravel +1.3M,
cold.php unchanged; kept 3x.

c28b5cb1 (variance shortcut for repeated class names, compile-time
lower-case method names): Laravel -1.4M. 2be2449c (one-walk
`compute_call_shape`, address hasher for `bound_decls`, no `TypeDecl`
clone in `coerce_prop_with`): Laravel -1.3M, cold.php -2.2M.

#### Exit without dropping classes (ac67ded8)

`Vm::discard` (the CLI's fast shutdown) dropped every user class one by
one after emptying its values (~3,000 instructions a class), and the
kept links of `classlink` dropped them again at thread exit: 7M of
Laravel PHPUnit's runtime profile, against 2.2M for C's
`destroy_zend_class`. Both are leaked now, as the internal entries were
already. Laravel PHPUnit -4.1M, route:list -2.2M, cold.php -2.0M.
Startup without an ini (`php -n` of an empty script) is level with C:
18.45M (PGO) vs 18.63M.

PGO, ac67ded8 (with c28b5cb1 and 2be2449c): Laravel PHPUnit 1,125.4M
(d41e9acf: 1,131.5M; C 982.9M), route:list 641.1M (644.4M).

#### The interpreted call is the target: ~650 vs C's 169 per call (3 Dec 2026)

`target/perfwork/micro.sh BIN fcall` (JIT off, `$r = f2($x, $y)` in a
loop, per iteration): ours 641 (PGO) / 667 (plain), C 169. Unchanged for
many commits (php-keys, php-tape3, php-pgo-73b7 ... php-pgo-c4 all give
641/667). The JIT hides it in hot loops; Laravel's calls (~50k per
PHPUnit run) mostly take this path. Profile of the loop (profiling
build, per iteration):

| part | instructions |
|---|---|
| `calls::call_plain` (planned call: plan slot `RefCell` borrow, observer/depth/getter tests, argument checks and copies, frame readying, ~12 frame field stores) | ~245 |
| `Vm::return_plain` (frame-stack split, return-type test, value move, `release_plain`: tmps in fours, cvs, ~10 field resets, `pop_cleared_top`) | ~173 |
| `$r = <result>` (`scalar::assign_cv_any`, a string) | ~46 |
| `run_tape` dispatch, `$i++`, `$i < N`, the call/return glue (`usable`, safe point, `ops.get(at)` re-checks) | ~150 |

No single line costs more than ~9; it is the number of steps. Halving it
needs the redesign, not tuning: a call site whose plan was checked once
binding straight into a frame laid out by the plan (no per-call
re-validation of what cannot change while the plan stands: `observer`,
`getter`, `fetches`, `typed`, `uf_addr`), the call state packed into one
word set by the call and cleared by the return in one store each, and the
return of a plain frame handled inside `run_tape` without going back
through `ops.get(at)`/`f.plain()`/`Op::Return` decoding.

Tried this round, no gain: phar's include filter probe with `memchr`
(Laravel +0.1M); reverted.

#### Per-op comparison with C, JIT off (3 Dec 2026, `cmp.sh`, plain build)

Worst ratios: func_get_args 3,007 vs 508 (after the extra-arguments commit: extra arguments
now take the plain call; the rest is `func_get_args` itself), compact/
extract 7,817 vs 1,151, global 1,180 vs 251, ret_false 593 vs 144, the
call family (fcall/scall/mcall/closure) 3.4-3.9x. Below C: concat,
concat_assign, dim_read, substr, strtolower. 9d57b905 (string
assignments inline on the tape): fcall 667 -> 624, concat 519 -> 476.
Next by ratio: `global`, `compact`/`extract`, `static_var` (3.5x).

#### Name lookups by cached hash, compiler place lines (3 Dec 2026)

491f2a77: `global` binding compares names as `ZStr` (global 1,180 ->
1,135). cccc05aa: `compact`/`extract` find the caller's compiled
variables with `OpArray::cv_named_str` (cached hash, handle compare)
and `extract` assigns in one lookup: compact_extract 7,817 -> 6,834 (C
1,151; the rest is the native call and the symbol-table protocol;
neither function shows in the Laravel profile). The compiler's
`take_place_lines` allocates room for the next segment's line instead
of growing from empty: Laravel PHPUnit 1,195.98M -> 1,194.90M (plain).

Where Laravel's runtime goes, against C (runtime = all - compile):
path resolution is below C (`vcwd` 10.1M vs `tsrm_realpath` 13.2M);
class linking is ~2x (`build_class` 13.8M + `check_class` 7.0M + trait
binding ~6M for 1,453 classes, against ~12M of zend_inheritance.c),
spread over hash lookups, `Rc` handles and allocations with no line
above 0.15M. The variance check already takes its shortcuts
(`builtin_only`, `named_in_proto`); the 1,208 `class_subtype_of_type`
calls left need real lookups. Vector growth (`finish_grow`, 152k calls)
is mostly compiling outside `compile_source_default` (lazy bodies).

PGO, ae224579: Laravel PHPUnit 1,124.5M (ac67ded8: 1,125.4M; C 982.9M),
route:list 640.7M (641.1M). Binary `target/perfwork/php-pgo-c5`.

Tried, not kept: the planned call testing its variable arguments as it
copies them (one pass instead of a check pass then a copy pass), for a
frame the same function's last return released (undone by
`unbind_planned` on an undefined or reference argument): fcall 624 ->
611, but Laravel PHPUnit 1,194.90M -> 1,195.07M (plain): most of its
calls ready a frame another function released, which pays the extra
tests without the gain. Patch kept in `target/perfwork/fused-args.patch`
(with its test) should the readying change.

Tape::ready inlined (count inline, first-count loop test out of line):
Laravel PHPUnit 1,194.90M -> 1,193.30M, route:list -1.0M, cold.php
-1.8M (plain). Note on comparing runtime with C: C links a class whose
parent is already known while compiling (`zend_try_early_bind` inside
`compile_file`), so its "runtime" (total minus `compile_file`) leaves
out linking that ours does at run time; compare inclusive totals
(e.g. `php_array_walk` 131.1M vs our `array_walk` 139.6M, profiling
build) rather than runtime splits.

b88f7ef3: untaped returns (`Vm::return_simple`) test `: static`/`: self`
with the frame's scope and called class, as `return_plain` does; before,
`return $this` / `new static` from a `: static` method took
`return_generic` (~370 instructions). cold.php -1.25M, Laravel +0.1M
(its such returns are taped already).

Leads not yet taken (Laravel PHPUnit profile, 3 Dec): memcpy is 48.8M
in total (4%), most of it compiling: `region_realloc` from vector growth
(4.8M, 7.7k large reallocs), the lexer's `scan_label` (2.5M, 170k
copies), `finish_fn`/`compile_body` boxing (3.4M). The untaped call
(`push_simple_ucall`, ~380 a call in cold.php) and return are tuned
line by line already: what is left is the number of fields a call
touches.

#### Lower-casing without memcpy (3 Dec 2026)

4db2984e: the lexer's keyword lookup lower-cases while copying (a
variable-length `copy_from_slice` was a `memcpy` call per label, 170k
in Laravel PHPUnit): Laravel -3.2M, route:list -1.6M. e3654935: the
same for php-vm's name helpers (`with_lc`, `with_lower`,
`class_declared`, now `compiler::lower_into`): Laravel -1.3M,
route:list -0.8M (plain). Look for more of this: a short copy of
variable length into a stack buffer is an out-of-line `memcpy`.

PGO, e3654935: Laravel PHPUnit 1,119.7M (ae224579: 1,124.5M; C 982.9M),
route:list 638.0M (640.7M); acceptance passes (82 workloads).
Binary `target/perfwork/php-pgo-c6`.

Next lead (compiling, ~3M of Laravel PHPUnit): `memcpy` calls for
moves of large values out of the compiler's functions:
`compile_body` returns a whole `UserFunction` that `Rc::new` then moves
again (decl.rs:570 and :2231, 13.8k + 13.2k copies), the parameter
tuple of the body compile (:955, 27.6k) and `resolve_type`'s
`CResult<TypeDecl>` (:977, 20.5k). Building the `Rc<UserFunction>` in
its final place, and making `CResult`'s error small (boxed) so a
`Result<TypeDecl>` is no bigger than a `TypeDecl`, should remove most
of them. Check `size_of` of `TypeDecl`, `CompileError` and
`UserFunction` first.

fceae4c1: `TypeDecl`'s lazily built `ClassRefs` boxed, 144 -> 104 bytes
(LLVM copies up to 128 bytes inline; past that each move is a `memcpy`
call): Laravel PHPUnit 1,188.93M -> 1,185.26M, route:list -1.9M,
cold.php -1.9M (plain); typed-call micros unchanged. Sizes measured
(3 Dec): parser `ArrayItem` 160 (an inline `Option<Expr>` key; boxing
it would add an allocation per keyed element, not tried), `Param` 256,
`ClassMember` 224, php-vm `UserFunction` 336 (moved twice per compiled
function), `PendingCall` 216 (its pushes show only 0.17M of memcpy),
`Frame` 312, `Op` 32, `Expr` 72, `Stmt` 96.

#### PGO builds vary from build to build (3 Dec 2026)

Two PGO builds of the same commit (9a4b32e5) differ: Laravel PHPUnit
1,125.1M and 1,115.9M, route:list 641.1M and 636.1M; the binaries
differ. Laravel is not in the training set, so its code layout and
inlining follow profile counts that change from run to run (parallel
training, timing). A single PGO build is not a measurement of a change
to within ~1%: judge changes on plain builds (reproducible to ~0.05M)
and report PGO numbers as a range or the best of two builds. Binaries:
`target/perfwork/php-pgo-c7` (1,125.1M), `php-pgo-c7b` (1,115.9M).

#### Compiler lookups (3 Dec 2026, plain builds)

92596c16: `lit_idx` finds an existing string literal by handle and
cached hash (`LitStrs::get_str`; 170k lookups in Laravel PHPUnit):
1,185.26M -> 1,181.03M, route:list -2.9M. f3291c96: `try_fold` inline,
its folder called only for kinds it folds (the stack check, which is
the compiler's stack limit, still runs for every expression):
-> 1,179.43M, route:list -0.7M.

Seen and left: vector growth is 29M of the run in total (2.5%), but
the bodies' op/line/literal vectors are already sized from the source,
and what is left is first allocations (`Place::segs`, 18k) and a few
huge array literals; `specialise` (14M) and `thread_short_circuits`
(7.4M) are linear scans at a few instructions an op (merging passes
is the way to cut them); `Compiler::cv` scans at most 16 names.

Tried, not kept: `FnCtx::find_cv` comparing a per-variable key (length
and first eight bytes as a word, in a parallel vector) before the bytes:
Laravel PHPUnit +3.1M (1,179.43M -> 1,182.49M), the key vector's
allocation per function costing more than the `memcmp` calls it saved.
`Compiler::cv` (143k calls, 15.8M inclusive) is 6.5M of its own; the
rest is the new variables' names and the comparisons.

Compiling against C, profiling build (no PGO): parse+validate 564M vs
`zendparse` 523M (lexing included in both); the rest of compiling 343M
vs C's 324M (`zend_compile_top_stmt` 288M, `pass_two` 44M,
`zend_ast_destroy` 26M). The parse region (bump allocator) serves 740k
allocations at ~28 instructions (21M): fewer AST allocations, not a
faster bump, is what would cut it.

2786795d: `FnCtx::places` reserved from the body's source length (one
per 40 bytes), like ops/lines/literals: Laravel PHPUnit 1,179.43M ->
1,178.39M. Doc comments are most of `lex_from`'s copies (owned, as C's
are). Left: `Place::segs` first allocations (18k; plain-variable places
have none, so reserving up front would waste).

#### Runtime profile at 82073b5e: nothing left that a small change fixes (3 Dec 2026)

Laravel PHPUnit, profiling build, runtime (all minus compiling) 280.3M.
Checked, and each is near its floor or already below C:

- Dynamic linking: our whole `php -r ''` start is 21.2M (ld.so 6.3M),
  C's 56.3M (ld.so 25.7M). Lazy binding would not pay: the libraries
  (ICU, OpenSSL, libxml2) are BIND_NOW themselves.
- Parse region: `alloc_while_region` is ~24 instructions per block
  including the call (owner test, bump, store); inlining it at every
  allocation site would save ~5 of them (~3.7M) for a lot of code.
- Class linking, 1,453 classes: `build_class` 12.7M (8.7k a class),
  `check_class` 6.1M (one `Obligation::check` ~460 per method checked,
  the signature comparison itself), trait binding 5.6M. The method-table
  lookups (`HashMap<ZStr,_>::get`, 31k from `check_class`, 26k from
  `build_class`) cost ~56 each.
- Planned calls: `return_plain` 31.5k returns at ~307 inclusive,
  `call_plain` 20.4k; untaped `push_simple_ucall` 22.7k, `return_simple`
  14.4k at ~430 inclusive. Together ~25M of their own.
- `global $v; return $v['x'];` (micro `global`, 1,180 vs C 251): the
  bind is the cached one (~135), the read through the reference the
  ref-lean path (~120 with a literal key), the rest the call.

So the gap (ours ~280M vs C's ~136M at runtime) is the number of steps
per call and per op, not any one hot function: the call-path redesign
described under "The interpreted call is the target" is what is left.

#### What the call-path redesign could gain on Laravel (3 Dec 2026)

The `fcall` micro (one function called 200k times) overstates the call
path for applications. Laravel PHPUnit makes ~52k user calls per run;
the call and return functions' own cost there (runtime, profiling
build) is `return_plain` 7.1M, `call_plain` 5.6M, `push_simple_ucall`
4.7M, `run_call` 3.9M, `return_simple` 3.3M: ~25M, 2% of the run.
Readying a pooled frame for another function (`ready_frame_slow`) is
only 3.4M of it. Halving the whole path would gain ~1%: worth doing for
the micro benchmarks and hot loops the JIT does not take, but it does
not close Laravel's gap (~280M vs C's ~136M at runtime), which has no
part larger than a few percent.

`call_plain` in the micro, instruction by instruction (245 per call):
no dead work; ~20 for the plan slot `RefCell` borrow and the
prologue/epilogue (6 saved registers), ~40 for the argument checks and
copies of two variables, ~30 frame field stores, the rest tests of the
plan's kind, `$this`, `typed`, `defaults`, `bound` and the observer.

Method-table lookups (`HashMap<ZStr, _>::get`, one instantiation by
identical code folding): ~45 instructions on a first-probe hit with a
cached hash, of which 14 are the saved-register prologue/epilogue the
miss path needs; a hand-inlined first-probe check before the call would
save ~1.5M on Laravel.

#### Includes: path check by word, frame readied in the pool (3 Dec 2026)

aeeb86c1: `is_normalized_absolute` (every include) scans eight bytes at
a time for a `/` followed by `/` or `.`, where it split the path into
segments: Laravel PHPUnit 1,178.39M -> 1,177.23M (plain).

`FrameStack::push_with_vars`: an included file's (or `eval()`'s) frame
is readied in the released frame pooled at its depth
(`Frame::reinit_with_vars`, `with_vars`'s work on the kept buffers),
where `push` dropped that frame (~690 instructions) and `with_vars`
built a new one (~600); the next call at that depth then also finds a
frame. -> 1,174.87M, route:list -0.76M; PHPT gate unchanged.

Class linking against C (Laravel PHPUnit): C links 754 classes at run
time for ~3.8M (the rest bound while compiling); we link 1,453 at
~16k each (`build_class` 12.7M, `check_class` 6.1M). The per-class
work is spread over clones and inserts building the class from its
declaration, which C does while compiling: no single fix.

c852cb25, 5af7c8d3: the linking checks walked each class's whole method
table (inherited methods included) three times: `check_class`'s own
count, `interface_method_protos`' test, `link_class`'s abstract test.
`variance::scan_methods` walks it once (the abstract flag tested before
a scope upgrade): -> 1,174.26M (plain), route:list 670.27M.

Builtin calls' own overhead (Laravel PHPUnit, runtime): `call_native`
(tape) ~500 instructions a call (3.3k calls), `call_builtin_pooled`
~350 (5.6k), `call_builtin_impl` ~690 (2.2k): ~5M, spread over ~100
lines each (no line above ~17 a call), like the user call path.
`realpath()` (1,228 calls, 6.2M) is level with C's `zif_realpath`.

#### Execution outside includes against C; two dead ends (3 Dec 2026)

Laravel PHPUnit, inclusive totals compiling included (profiling build,
`rtfn.py ALL /tmp/empty.cg N --incl`, an empty profile as the second
argument): our `run_top_level` 1,150M against C's
`php_execute_script` 923M; of it the includes (file handling plus
compiling) are 939M (`op_include`) against 858M
(`zend_include_or_eval`), compiling alone 910M against 847M. So what
runs outside includes is ours ~211M against C's ~65M (3.2x); C's lower
total "runtime" figure (136M) also holds 46M of module startup
(dlopen) we do not pay. C's `execute_ex` costs only ~11M of its own at
runtime: its calls, returns and dispatch together cost less than our call/return
functions alone (~25M for ~52k calls: `return_plain` ~223 a return
on Laravel, `call_plain`, `push_simple_ucall`, `run_call`,
`return_simple`). Linking stays ~1.2x C inclusive (`link_class` 272M
against `zend_do_link_class` 231M, parents' autoloading included).

Tried, no gain (plain builds, reverted):
- `concat_in` building results of up to 48 bytes on the stack, then
  one exact allocation, where `ZStrBuilder` grows a 64-byte block and
  frees or shrinks it: Laravel -0.03M, the first-run arithmetic micro
  -0.2%.
- The parse region resizing a realloc'd block in place when it is the
  last block carved: Laravel +0.03M. The parser allocates child nodes
  between a vector's pushes, so the vector being grown is almost never
  the last block (`region_realloc`'s 30.7k calls, 5.3M).

#### One-time setup costs (3 Dec 2026)

Setup done once per process hides in the runtime profile among the
per-call costs; `rtfn.py ALL /tmp/empty.cg N --incl | grep -E
"OnceLock|call_once|lazy"` lists it (the Laravel PHPUnit profile covers
two processes, so it shows twice).

- e76e851e: the strtotime scanner was compiled from its re2c rules into
  an NFA and determinised lazily on the first date parse (~2M
  instructions; C's re2c scanner is code). The DFA is now built ahead
  of time into `crates/php-date/src/parse/*.dfa` (1,688 states, 80 byte
  classes): `new DateTime(str)` 2.0M -> 50k (C 26k); Laravel PHPUnit
  1,173.59M -> 1,172.08M (plain).
- 14774af6: `php_xsl::class::constants` initialised libxslt (EXSLT,
  module functions) at registration, ~0.76M per process; it now waits
  for the first processor: -> 1,171.29M, an empty script 21.11M ->
  20.35M. PHPT gate unchanged (new113.json).
- Left: builtin signatures parsed from stub strings on first use
  (`OnceCell<Signature>` 3.25M over the run, `sig_head` 1.39M at
  startup; C's arginfo is static data); `zend_test` registered in every
  process (0.57M; C loads it only when asked, and
  `extension_loaded("zend_test")` differs, but the PHPT runner relies
  on it); OpenSSL's library init on first use (~2.5M per process, C
  pays ~1.6M at module startup).

#### Literals without a reuse table (3 Dec 2026)

3f858bf1: the compiler looked every string literal up in a table of
its op array's strings to reuse an equal one's slot (`LitStrs`, then a
`NameMap` insert per new string): ~24M of Laravel PHPUnit's compiling
(`lit_idx` ~300 instructions a call from `compile_expr_body`). php-src's
`zend_add_literal` appends every literal; only opcache's optimizer
shares equal ones (our optimizer's `compact` pass does too). Laravel
PHPUnit 1,171.29M -> 1,154.71M, route:list 667.70M -> 659.03M (plain);
PHPT gate unchanged (new114.json); acceptance passes, 82/82. Call
sites naming the same function no longer share a run-time cache slot
(neither do php-src's per-opline caches).

Compiling against C (profiling build, self): the lexer is level
(`lex_scan` 247M against `next_kind` 163M + `scan_label` 39M + comments,
strings, `memchr` ~30M), the parser too. Left on our side: `memcpy`
33M against 18M, `specialise` 14M + `thread_short_circuits` 7M (C has
no such pass without opcache), `finish_fn` 14M.

Not taken: builtin signatures are parsed from stub text on first use
(~3.3k instructions each, 487 in a Laravel run: ~1.6M); a faster parse
would save under 1M, prebuilt data needs every extension's stubs at
build time.

#### Reused function buffers; compiling after (3 Dec 2026)

dc5453b4: each function's ops, lines and literals started small, grew
by reallocation and were shrunk to their length at the end (`trim`,
`pass_two`'s `erealloc`): ~11M of Laravel PHPUnit's compiling. The
compiler keeps the emptied vectors of finished functions for the next
one of the file and copies a finished function's out at their length:
1,154.71M -> 1,150.75M, route:list 659.03M -> 655.65M (plain); PHPT gate
unchanged (new115.json). The allocator already keeps a block when a
resize stays in its size class (`raw_realloc`), so the shrinks were
real moves.

Fresh compile-only profile (`/tmp/cp/lv9-{all,comp}.cg`, profiling
build at dc5453b4): no item left above ~1% besides the lexer and the
parser, which are level with C's (`next_kind` 163M + `scan_label` 39M
+ pieces against `lex_scan` 247M + `zendlex` 16M). `specialise` (14M)
and `thread_short_circuits` (7.4M) are linear passes, ~14 and ~3
instructions an op over ~1M ops; merging `specialise`'s three passes
could save a few M but must keep the third pass reading the
specialised successors. Token drops (`drop_glue::<Tok>`, 4.5M) are ~17
instructions each, spread over the parser.

PGO at dc5453b4 (`target/perfwork/php-pgo-c10`, one build): Laravel
PHPUnit 1,087.82M (b1c215cf's: 1,111.07M; C 982.9M, so 10.7% above),
route:list 618.92M (633.57M).

#### Two more dead ends (3 Dec 2026, plain builds against 1,150.75M)

- `TAPE_AFTER` (how many times its op count a loop-free op array runs
  untaped): 5 gives Laravel PHPUnit +0.5M; 2 gives +0.04M and cold.php
  +6%. 3 stays.
- `specialise`'s three passes fused into one loop (the step and branch
  fusions done as the first pass goes, lagged two ops so they see the
  same ops): output unchanged (PHPT gate identical), but Laravel +6.0M
  with the fusions inlined, +0.5M with them out of line behind two tag
  tests (cold.php compiling +0.3M). The separate passes are tight
  loops; the profiling build's per-line figures for them (~3M) were
  mostly the iterator's attribution, not removable work.

#### Where the gap is now, and the workloads still above C (3 Dec 2026)

Laravel PHPUnit under PGO (php-pgo-c10), compiling only
(`--toggle-collect=*compile_source_default*`): 831.4M against C's
`compile_file` 847M: compiling is below C. The whole gap is execution:
1,087.8M - 831.4M = 256M against C's 136M (of which 46M is C's module
startup, which we don't pay). It is the interpreter core (`run_tape`
13.9M + `Vm::run` 10.2M + `step_ext` 5.6M, against `execute_ex` ~11M
with C's calls and returns inside it) plus the call path (~25M), then
class linking: the frame redesign.

On Laravel 73% of planned calls ready a frame another function released
(`ready_frame_slow`, ~88 instructions each: cheap); `call_plain`'s own
cost is ~273 a call (method plans' class and scope checks), against the
micro's 245. OpenSSL's init is the same call as C's
(`OPENSSL_init_ssl(OPENSSL_INIT_LOAD_CONFIG)`), only done on first use.

Acceptance workloads above 1.0x C (3f858bf1, plain): `zend:matrix` 1.06,
`micro:x_eq_str_0` 1.05, `ops:new_obj` 1.03, `suite:builtins` 1.02.
`x_eq_str_0` (`$x = $str[1]` in a loop): the JIT refuses the loop
("array row not inlinable": its plan inlines array reads only), so it
runs on the tape at 122 instructions an iteration against C's 117:
`fetch_dim_int` 76 (offset decode, the string arm of
`fetch_packed_into_cv`, `ZStr::from_byte`, `store_plain_into`'s slot
tests, each 4-9) and dispatch 46. Either the JIT learns string offsets
or the tape path loses ~10 instructions.

#### zend:matrix below C (3 Dec 2026)

c64693ab: the trace's two-offset read (`jit_row_fetch_dims`, called
twice an iteration of `mmult`'s inner loop) decoded its place on every
call; the plan now passes the two offset variables' slots in the
helper's word. A multiplication: 9.29M -> 8.25M (C 8.82M); acceptance
`zend:matrix` 1.06 -> 0.94. Left above 1.0x C: `micro:x_eq_str_0`
1.05 (`$str[1]`: the JIT's plan refuses string offsets), `ops:new_obj`
1.03, `suite:builtins` 1.02.

#### Doctrine DBAL `tests/Platforms`: what left the tape (5 Dec 2026)

A PHPUnit run of 1,644 tests (`app-tests/apps/doctrine-dbal`, profiling
build under callgrind): ours 7,846M, C 2,583M. Five commits took it to
7,235M (-7.8%), WordPress unchanged (2,278.8M -> 2,277.9M):

| commit | what | DBAL |
|---|---|---|
| aeb25b78 | `<`/`<=` of two strings (`rel_strings_in`): 753k character-class tests of a SQL tokenizer went through `bin_slow` | -383M |
| 51a3626e | a one-argument frameless builtin as a callback (`array_map('strtoupper', ...)`) answered by `frameless_inline`: ~1,270 -> ~150 a callback | -77M |
| b2713128 | `new self(...)` prepared on the tape (`new_self_object`); `declined_vm_step` may now enter a frame (`ENTERED`, tested inside the rare `CALL_THREW` branch: a separate branch cost WordPress +1.5M by layout alone) | -53M |
| 8b6454dd | constructors of up to 16 arguments prepared (`MAX_CTOR_ARGS`; `materialize` puts more than 6 in `call.args`): PHPUnit's 12-argument `GarbageCollectorStatus` on every test event | -80M |
| b34f3d17 | the calling scope's own private/protected constructor in the pending-call path too (`new_with_ctor_in`): `new self(...$m)` into a variadic constructor | -18M |

How they were found: an `eprintln!` probe (behind an environment
variable) at the entry of `declined_vm_step` and `step_slow` printing the
op's `Debug` and the frame's scope class, counted with `sort | uniq -c`
over a native (not valgrind) run. The same probe on WordPress (after
b34f3d17) finds ~135k declined or slow steps per measured round, spread
over dozens of shapes (nested `isset` ~5k, `Send` of a dimension ~4k,
`===`/`!==` of temporaries ~3k each): ~1.8% of the run if every one were
removed. Small fixes are exhausted there too; what remains of DBAL's gap
is the call path itself (see "The interpreted call is the target"), plus
autoloading and compiling.

#### Light frames for static and instance methods; the non-leaf call (6 Dec 2026)

d6286858 and 429313aa run leaf static methods (`C::name()`) and leaf
methods of a variable's object or `$this` on light frames, as leaf
functions were (`light_call` repeats `call_planned`'s receiver/scope
tests; `light_materialize` gives a real frame `$this`, scope and called
class). JIT off, per call: fcall 519 -> 500, scall 673 -> 460, mcall
765 -> 535. Applications barely move (WordPress -1.4M): their callees
are rarely leaves.

The non-leaf call is the next target. `target/perfwork/interp/mcallp.php`
(`$r = $d->mp($y, $x)`, `mp` returning `$this->p + $a`): ours 933 per
call, C 262. Split: `call_plain` (with `call_planned` inlined) 336,
`run_tape` 285 (dispatch of the loop and the callee's three ops),
`return_plain` 231, `fetch_prop` 93. Line by line nothing costs more
than ~10; the field resets of `release_plain` are one instruction each
(packing them into one word saves ~5 a return, not worth it alone).

Why a light frame cannot take `mp`: the property read (`fetch_prop` and
the other frame-taking rows) reads `$this`, the op array's places and the
property cache through the `Frame`, and a light run's `St::f` is the
caller's. Letting such rows run light means giving them `$this` and the
code through `St` instead of the frame: the frame-layout part of the
redesign. In WordPress the call path is large (`return_plain` inclusive
~660 per return over 355k returns, `run_call` 281M), so that is where a
real gain is.

Tried and reverted (6 Dec 2026): "frame leaves". A body of leaf rows plus
the frame-only property rows (`FetchObjProp`, `AssignObjProp`, ... which
take `(frame, inst)` alone) made its planned call as usual and then ran
at once in a core of its own on the entered frame (`frame_leaf_run`:
`St` from the frame, `vm`/`prep` null), returning through
`return_plain`. mcallp 933 -> 913 (`run_tape` 285 -> 152, the new run
104, `return_plain` unchanged at 231), but WordPress +1.6M and MediaWiki
+1.5M: application methods leave such a body early often enough that the
extra core setup is paid on top of the tape's own switch. What would pay
is the return: 231 of the 913 go to `return_plain` and `release_plain`
for a frame the call itself just readied.

#### Design: the call frame split into a hot header and a cold rest (6 Dec 2026)

State: `Frame` (vm.rs) is one pooled `Box<Frame>` per depth with ~30
fields: the slots (`FrameSlots`, raw pointers into the frame's own
buffers), `this`/`closure`/`scope`/`called`/`func`/`ufn`/`code`, nine
flags (`direct`, `plain`, `released_direct`, `is_ctor`, `caller_strict`,
`called_from_internal`, `scopes_borrowed`, `code_borrowed`, `observed`,
...), and the rarely used parts (`iters`, `fins`, `calls`, `args`,
`vars_store`, `statics`, `cold`, `builtin_name`, `magic_name`). Every
call readies it field by field and every return checks and resets it
field by field (`release_plain`, `plain_releasable`, `clear_scopes`,
`pop_cleared_top`), and every row takes `&Frame` for `$this`, the op
array and the slots. Measured: no step costs more than ~10, the call
path is ~800 instructions of a non-leaf method call against C's ~260,
and in WordPress returns alone average ~660 inclusive.

Target, in phases, each measured on its own (micro `fcall`, `mcall`,
`mcallp`; WordPress, MediaWiki, DBAL; acceptance), each kept only if the
applications do not get slower:

1. **Call state in one word.** `direct`, `plain`, `released_direct`,
   `is_ctor`, `caller_strict`, `called_from_internal`, `scopes_borrowed`
   and `direct_argc` packed into a `u64` with accessors of the same names:
   the planned call sets it with one store, `release_plain` clears it
   with one, `plain_releasable` tests one mask. Alone ~5-10 per call;
   it is the base for 3.
2. **Rows read `$this` and the op array through `St`.** Add `this:
   *const Obj` and `code: *const Code` to `St`, filled where `St` is
   built (`run_tape`'s reload, `light_run`); change the property rows'
   lean paths (`plain_key_lean`, `plain_obj`, `fetch_prop_lean`,
   `assign_plain`) to take them instead of `&Frame`. Then the light
   frame can take methods that touch `$this`'s properties (the reverted
   "frame leaf" without its extra core setup): `mcallp`-shaped methods
   (getters with arithmetic, setters, `$this->n++`) skip the frame
   entirely.
3. **The planned return inside `run_tape`.** For a frame entered by a
   planned call (state word says so) whose `Return` the tape reaches:
   the result moved, the slots released by the frame's own counts, the
   handles released, the state word cleared, `live -= 1`, `St` reloaded
   for the caller, without `return_plain`'s re-derivation of what the
   call already established (`placed`, `plain_releasable`, the result
   slot test, `return_parts_mut`).
4. **Check each call site once.** The plan already records the callee;
   the per-call tests that cannot change while the plan stands
   (`observer` is a VM-wide switch: invalidate plans when it flips;
   `getter`, `fetches`, `typed`, `uf_addr`) move to plan validation.

Dead ends so far: the frame-leaf nested core (above), packing alone
without 3, a hand-inlined method-table probe (~1.5M on Laravel).

#### Phase 1 landed: the call state word (6 Dec 2026)

`Frame::call_state: u64` holds `is_ctor`, `caller_strict`,
`called_from_internal`, `direct`, `plain` and `released_direct` as the
`CS_*` bits and `direct_argc` in the high 32 bits (`scopes_borrowed`
stays apart: its release has its own logic). Every release group is one
store (`= 0`, `= CS_RELEASED`, or `&= CS_PLAIN` where `plain` was kept),
and the entries that matter (`call_plain`, `light_materialize`, the
prepared call `enter`, the native call of a plain declaration) set the
whole word once through `Frame::set_entered`.

Measured on the profiling build against 7848e4ca (/tmp/{wp,mw,dbal}186.cg):
the packing with the old per-flag setters made the applications
*slower* (WordPress +0.7M, MediaWiki +0.7M, DBAL +3.8M: each setter
became a read-modify-write of the word). With `set_entered`: WordPress
2,276.5M -> 2,276.4M, MediaWiki 1,646.3M -> 1,644.8M, DBAL Platforms
7,234.8M -> 7,230.5M; micro benchmarks unchanged (fcall 500, mcall 535,
getter 370). Small, as expected: it is the base for phase 3, whose
return reads and clears the word in one go.

#### Where a planned return goes in WordPress (6 Dec 2026, /tmp/wp186.cg)

357,768 `return_plain` calls, 236.6M inclusive (~660 each), but most of
that is the values the return releases: `release_rooted_cv` 516k calls
(123M, of which `release_rooted_value` 97.7M freeing 74,782 arrays).
`return_plain`'s own instructions, its inlined pieces summed across
files, are ~104M, ~290 a return: the compiled-variable loop
(`release_cv_in_place`'s tag dispatch, ~27 a return: application
functions have many variables), the temporaries in fours (~6), the slot
slices (~20M across call and return), the caller's result slot and the
return-type test, `pop_cleared_top`. No piece is above ~30 a return; the
loops over the slots are what C's `i_free_compiled_variables` does too
(C frees temporaries at their last use instead, which needs the
compiler's live ranges). So phase 3 as designed (skip re-deriving what
the call knew) can save tens of instructions a return, not hundreds:
~10M on WordPress at best. The larger part of the gap is the number of
steps a call and a return take through generic code, i.e. a different
frame layout (one contiguous VM stack, as C's), not this one tuned.

Tried and not kept: `call_plain` and `light_materialize` leaving the
clear of `released_direct` (a read-modify-write of the word) to
`set_entered`'s store. mcallp 935 -> 924, WordPress -1.0M, but MediaWiki
+0.5M and DBAL +0.2M (code layout): not a gain the applications show.

#### Census: what phase 2 would reach (6 Dec 2026, WordPress, probe build)

Every planned call that is not run on a light frame, classified by
why (a probe in `light_settle`/`leaf_of`, one measured request round
of the four pages, 265k planned calls):

- 133k are refused before the body is looked at (`defaults` 34.6k,
  `Relative` 29.5k, argument not bound 18.1k, `fetches` 17.8k, a method
  of a non-variable object 14.6k, ...), and every one of those bodies
  makes a call or runs a row that needs the VM: none would be a leaf
  if the refusal were lifted. The getters among them (2.2k) have their
  own path.
- Of the bodies `leaf_of` looks at, those that fail only on property
  rows of `$this` or a variable (the rows phase 2 would admit) take
  3.9k calls, 1.5% (MediaWiki: ~2.8%). Everything else calls something
  (`CallInit`/`CallSend`/`DoCall`), binds globals or statics, or runs a
  VM step.

So phase 2 would save ~300 instructions on ~4k calls, ~1M on WordPress
and ~2M on MediaWiki: not worth the rows' second frame view and the
risk the frame-leaf attempt showed. Not pursued. The calls that cost
are non-leaf calls; their price is the generic frame (`call_plain`
~230 and `return_plain` ~290 own instructions a call in WordPress,
against C's ~150 for the pair), which only a different frame layout
changes.

## WordPress against C, item by item (6 Dec 2026, after 603654ad)

Profiling build, one measured round of `/`, `/?p=1`, `/?s=hello`,
`/?feed=rss2` (wpprof.sh): ours 2,274.5M (/tmp/wp189.cg), C 731.9M
(/tmp/wpc.cg, php8.5 with opcache). Same work where it can be counted:
array duplications 138.4k (`ZArray::separate`) against C's 135.6k
`zend_array_dup`, so copy-on-write is not separating more than C.
What each costs instead:

| item | calls | ours | C | per call, ours / C |
|---|---|---|---|---|
| array duplication | 138k | 48.2M | 30.4M | 348 / 224 |
| alloc + free (counting allocator over its heap) | 872k pairs | 85.5M | (not separated in C's profile) | ~98 / ~40 (estimate) |
| `global $x` bind (`bind_global_row`) | 173k | ~48M | ~7M (micro) | 280 / ~38 |
| planned call + return (own code) | 285k / 358k | ~175M | | ~520 / ~150 a pair |

Each of these was already tuned at the instruction level (the comments
in `HashTable::clone`, `ThreadAlloc`, `bind_global_cached`, the
`fe_fetch_*` steps record the rounds); what is left in each is
structural:

- the allocator: a thread-local lookup (`ATTACHED`) and the owner and
  layout tests on every allocation and free, where `emalloc` reads one
  global heap pointer and a size-class bin;
- `global`: the bind proves on every call that the main script's own
  variable of the name has not diverged from the global table's slot
  (php-src has no such copy: its main frame's variables *are* the
  table's slots, `zend_attach_symbol_table`);
- calls: the pooled frame's per-call readying and per-return release
  (see the phase notes above).

No single remaining function is above ~2% of the request outside these;
small fixes now gain well under 0.1% each (the last ones: include_path
scan, -8.5M on MediaWiki; return of a reference CV, -1.1M on WordPress).

## Nested calls go the generic way (6 Dec 2026)

`BUZZS_CALL_STATS=1` on WordPress (one request round of the four
pages): 178k `Send`s and 63k `InitFCall`s run as declined steps
(`hot::step_ext`), the generic call protocol: a `PendingCall` pushed on
the frame, each argument sent by its own step out of the core, then
`push_simple_ucall`. The functions: `array_merge` 10.3k, `array_all`
7.3k, `apply_filters` 4.0k, `__` 2.1k, `add_action`/`add_filter` 3.5k,
`preg_replace` 1.6k, `implode`, `sprintf`, ... Their sites are not
lowered as prepared calls because `stays_prepared` refuses a call with
another call between its start and its `DoCall`: the tape has one
prepared-call slot, so `f(g($x))`'s outer call cannot stay prepared
while the inner one runs.

Micro `target/perfwork/interp/nested.php` (`$r = f2(f1($x), $y)`, JIT
off): ours 1,607 instructions an iteration against C's 291; the same
loop with one call (`fcall`) is 500. Profile per iteration: `step_ext`
322 (three steps: the init and two sends, ~107 each), `run_tape` 494
(its exits and re-entries among them), `push_simple_ucall` 254,
`PendingCall` push 39, `return_plain` 169, the inner call on a light
frame ~570.

Next step, designed but not started: defer the outer call of a nest.
php-src's `INIT_FCALL` of a function already resolved has no effect a
program can see before the arguments are evaluated, so the outer call
can be made at its `DoCall` with the plan's machinery when:
- a row at the outer `InitFCall` only checks that the name resolves (the
  site's cache hit; a miss is the generic start, as now: an undefined
  function must fail before the inner calls run);
- every argument sent before the last inner `DoCall` is a literal or a
  temporary (a compiled variable sent early must be read early: the
  inner call may change it through a reference or `global`);
- the plan's own conditions hold (no named or unpacked arguments, ...).
A decline at the `DoCall` then starts the generic call there and sends
the arguments from where the plan reads them, which is what the steps
would have done, in the same order. Expected: the outer call costs a
planned call (~500 with its arguments) instead of ~1,100; WordPress has
~63k such calls a request round (~35M, 1.5%).

Tried on the generic protocol itself (6 Dec 2026, not kept, nested
micro 1,607 before):
- `TOp::Ext` rows run in the core (`hot::step_ext` called there when no
  prepared call is pending, instead of the way out to `run_tape` and
  back): 1,591. The exits are cheap; the steps are not (~107 each:
  `step_ext`'s dispatch, `init_fcall_in`/`send_in` on the
  `PendingCall`).
- `push_simple_ucall` setting the call state with one store
  (`Frame::set_entered`) instead of six read-modify-writes: 1,603.
Neither changes the picture: the outer call's ~1,100 is spread over the
pending call's machinery. Only putting the outer call on the planned
path (the deferral above) removes it.

### Landed instead: the arguments first, in the compiler (02d42425, 0405d179)

Rather than deferring the outer call in the tape, the compiler computes a
known function's arguments up to its last call argument before the outer
`InitFCall` (`Compiler::early_call_args`): a variable among them is copied
into a temporary, so a later argument's call cannot change what is sent.
It applies only when every one of those arguments is positional, by value,
and a literal, a variable, a dimension/property read or a call. A known
function cannot be undefined when the call runs, so its `InitFCall` cannot
throw. A pending call shows in no backtrace, and deprecations and
argument-count errors come with the `DoCall`. Checked against 8.5: argument
order, destructors when a later argument throws, warnings, by-reference
notices (`crates/php-vm/tests/early_call_args.php`). Compilations that
opcache dumps keep php-src's order (`CompileOptions::dumped`).

| | before | after | C |
|---|---|---|---|
| `f2(f1($x), $y)` /iteration | 1,607 | 906 | 291 |
| `strrev(f1($x))` | 2,044 | 958 | 384 |
| `str_repeat($x, f1($y))` | 2,739 | 1,542 | 556 |
| WordPress | 2,270.6M | 2,258.0M | 731.9M |
| MediaWiki | 1,632.4M | 1,631.6M | |
| DBAL Platforms | 7,230.7M | 7,212.5M | |

Extending it to user functions (0405d179) left the applications unchanged:
their nested calls are mostly builtins around a call.

Then closures and array literals (ca68e2c9): `InitArray` and `MakeClosure`
run with the VM, so `array_all($a, function () {...})` and
`implode(',', [...])` were refused the same way. WordPress 2,258.0M ->
2,251.1M, DBAL Platforms 7,212.5M -> 7,154.7M, MediaWiki 1,631.6M ->
1,633.4M (spread over many functions, none above 0.2M: noise). Generic
`InitFCall`s in a WordPress round: 62.0k -> 42.7k. Of the rest, ~32.7k
reach their `DoCall` with nothing in between: cold code, run before its
tape is ready, which always takes the generic protocol. The others call
user functions of other files, which the compiler does not know under
opcache (`ZEND_COMPILE_IGNORE_OTHER_FILES`, as php-src): only the
deferral at run time described above would cover those.

## Cold code: execution against C's `execute_ex` (6 Dec 2026, on 800bec8a)

`target/perfwork/interp/cold.php`: 1,500 classes and functions, each
function run twice (3,000 runs; 18,000 user calls, 3,000 `new`, each
call site met once or twice). Profiling build, callgrind:

| | ours | C |
|---|---|---|
| whole run | 366.1M | |
| inside compiling (`--toggle-collect=*compile_source_default*`) | 266.2M | |
| executing (`Vm::execute` / `--toggle-collect=execute_ex`) | 62.7M | 11.3M |
| per function run | ~20.9k | ~3.8k |

The 5.5x is execution, not declarations or startup. Ours, inclusive,
per event:

| item | count | ours | per event |
|---|---|---|---|
| `step_ext` (generic steps: init, sends) | 72,000 | 10.5M | ~145 |
| `return_simple` | 18,000 | 9.3M | ~518 |
| `push_simple_ucall` | 18,000 | 7.4M | ~410 |
| `assign_obj_prop_dim_fast` (`$this->items[$k] = $v`) | | 5.3M | |
| `op_init_static_call` (`C0::make`, half misses) | 3,000 | 4.4M | ~1,470 |
| `op_init_method_call_op` (first calls of `$o->add`/`get`) | 3,000 | 4.4M | ~1,460 |
| `op_new` | 3,000 | 3.6M | ~1,200 |
| `Vm::run`'s own dispatch | | 11.8M | |

C's `ZEND_INIT_STATIC_METHOD_CALL` costs 517k for the same 3,000 calls
(misses included: ~250 a miss). Ours a miss: `static_call_fill` ~850
(`put_member` ~620: a member slot vector allocated per site),
`resolve_class_spec` ~690 (~290 of it growing the class cache),
`cache_static_site` ~476 (growing `fcall_cache` to literals + ops,
`Option<CachedFunc>` filled one by one), `static_method_call_ex` ~330.
php-src allocates a function's whole run-time cache once
(`init_func_run_time_cache`, sized at compile time) and a miss only
fills a slot. Our caches are separate vectors (`fcall_cache`,
`method_cache`, the class cache, member slots), each grown and filled
element by element at its first miss in every function.

Candidates, in order:
1. One run-time cache per op array, sized by the compiler (slot counts
   per kind known at compile time), allocated once at the first call:
   the per-site misses then cost a lookup and a store, as in C.
2. The generic call's per-call cost (`step_ext` ~145 a step,
   `push_simple_ucall` ~410, `return_simple` ~518, against C's whole
   function run of ~3.8k with seven calls in it): the frame layout.

Where the generic protocol's cost is, and two tries (6 Dec 2026, on
1843861b, profiling builds):
- On WordPress, the cache-miss path is small: every call-starting op
  together (`op_init_fcall`, `op_init_method_call_op`,
  `op_init_static_call`, `op_new`) is ~15M inclusive; one run-time cache
  per op array would gain under 0.5% there. The generic protocol is the
  larger item: `step_ext` 53.4M, `return_simple` 22.0M,
  `push_simple_ucall` 14.7M (~4% of the request), mostly in code run
  before its tape is ready.
- `step_ext`'s own entry, dispatch and exit cost ~25 instructions a
  step (a large function); its sends are cheap. `return_simple`'s own
  code is ~270 a return; the rest is freeing the frame's objects, which
  C pays as well.
- `TAPE_AFTER` (loop-free op arrays taped after this many times their
  op count in hot ops), against 3 (WordPress 2,251.1M, MediaWiki
  1,633.4M, cold.php 366.1M):
  - 2: WordPress 2,257.3M (+6.2M), MediaWiki 1,628.8M (-4.6M), cold.php
    398.7M (+32.6M). Not kept.
  - 4: WordPress 2,249.6M (-1.5M), MediaWiki 1,630.5M (-2.9M), cold.php
    366.1M (unchanged: its functions run twice). At the noise level, and
    Laravel, which the threshold was tuned for, not measured. Not kept.

## Temporaries: 14 per function where php-src has 2 (6 Dec 2026)

The planned call and return are now WordPress's largest call items
(profile wp194: `return_plain` ~82M of its own code, ~230 a return;
`call_plain` 36.9M). A return sweeps every temporary of the frame
(`Frame::release_direct_tmps`, four at a time): `is_counted` 6.1M, the
loop over the slice ~7.4M, `release_tmp_in_place` 3.0M, ~16M a request
round (~0.7%).

php-src keeps few temporaries: opcache's `zend_optimize_temporary_variables`
gives each one a slot for the interval from its first definition to its
last use (a backward scan), so slots are shared. Ours only drops unused
ones (`optimizer::compact::compact_tmps`, pass 9) and runs only with
opcache; the compiler numbers every temporary afresh (`Compiler::tmp`).
Measured on 520 functions of seven WordPress files (formatting, plugin,
class-wp-hook, l10n, post, general-template, option), through the dump
path's own port of the php-src pass (`dump::passes::compact_tmps`):
ours 14.0 temporaries a function on average (max 262), php-src's 2.0.

Plan: interval-based slot reuse in pass 9 (and in plain compiles, where
no optimizer runs), as php-src does. Expected: the return's sweep from
~4 chunks to ~1 (~10-12M on WordPress, ~0.5%), smaller frames to ready,
less memory. What it needs first, and why it was not done in passing:
- one exact definition/use enumeration for every op (today pass 9 marks
  uses through `for_each_operand`/`def_tmp`/`array_build_tmp`/`FeFetch`/
  places/live ranges but remaps definitions through a hand-written list
  of op kinds; gh24577 was a miss there). Reuse makes any miss a wrong
  value instead of a wasted slot;
- multi-slot temporaries (ropes: `rope_slots`), `TmpKeep` operands, the
  finally/`FAST_CALL` rule php-src has, live ranges remapped;
- handlers that store into a temporary assuming it is empty (a forgotten
  old value would leak once slots are shared); a debug assertion on every
  temporary store would find them;
- the whole gate, opcache's dump tests (which already print php-src's
  numbering), and the apps.

### Landed: shared temporary slots (fd0e2079)

`optimizer::compact::share_tmps`, php-src's `zend_optimize_temporary_variables`:
each temporary gets a slot for the span from its first to its last
occurrence, and spans that do not overlap share one. It runs after every
optimizer pass (they read a temporary as written once) and before
specialisation (whose ops the remapping does not know), so only where
the optimizer runs (opcache). Not where opcache dumps the ops (they
renumber the compiler's temporaries themselves). Three rules
came from failures:
- a sent temporary is read when the call is made (prepared and direct
  calls take their arguments from the slots at the `DoCall`), so it
  lives to the op that ends its call (two stream-wrapper tests);
- a value live into a loop lives to the loop's back edge;
- a function with a `try` keeps its slots: after a caught exception a
  temporary the throwing op was to consume still holds its value (php-src
  frees it while unwinding, `cleanup_live_vars`; ours keeps it until the
  frame is released), and a later temporary in the slot would free it at
  another point (the order of freed object handles changed in
  zend_object_init_with_constructor_classes_without_constructor).

WordPress (opcache on) 2,251.1M -> 2,228.3M (-1.0%), MediaWiki
1,633.4M -> 1,617.1M (-1.0%). Found on the way, fixed apart (ac47323b):
a builtin a JIT trace called had no frame, so its warnings lost their
`name(): ` origin. The gate never compiles a trace (1,000 back edges);
`--env BUZZS_JIT_HOT=2` does.

Tried and dropped: the same sharing in a compile without the optimizer
(after jump threading, before specialisation). Correct (gate 0 changed,
JIT at 2 back edges clean) but slower: DBAL Platforms 7,154.6M ->
7,180.1M (+0.36%), MediaWiki 1,617.1M -> 1,624.1M.

Measured apart afterwards, the guess at the time (the tape's fast stores
into a temporary, which require it to hold a scalar, declining more
often into a shared slot) was wrong: counting the declines and the stale
values `put_tmp`/`set_tmp` overwrite gave the same numbers with sharing
on and off. The cost is the pass itself. DBAL's suite compiles every
file on each run, without the optimizer. The first version's `HashMap`
remaps (SipHash), per-op `Vec`s and a forward search per send cost
~30M, against the runtime it saves: `return_plain` -10.3M and small
gains elsewhere. Rewritten with vectors indexed by temporary, closures
instead of per-op buffers, and the calls paired in the same scan, the
pass costs ~17M (allocation included) for those 1,672 functions. That is
still more than the ~11M it saves, so the plain-compile variant stays
dropped. Under opcache a function is compiled once and runs on every
request, and the cheaper pass makes that compile cheaper too.

## `global $x` on WordPress: what the warm bind pays, and why only the table model removes it (6 Dec 2026, c451a40b)

Profiling build, /tmp/wp197.cg: 172.6k binds, nearly all on the warm path
(`bind_global_row` -> `Vm::bind_global_cached`; the generic
`attach_globals_symbol_table` runs 6.5k times, 1.3M). The warm bind's own
code, its inlined pieces summed across files, is 40.6M: ~235 instructions
a bind (the glob.php micro: ~107, its main frame is not attached). C: ~38.

Where the 235 go: no line above ~4 a bind. About a third is the
cache and the table slot (literal, `global_slot_cache`, the borrow, the
name compare, the reference). The rest proves that the main frame's copy
has not diverged: `global_scope_top` (the hint, the root stack),
`vars_store`/`symtab_slots_of` identity, the main frame's variable of the
name (`global_main_cv`, then its name compare, then its value against
the reference), and finally the store into the function's variable. In
WordPress the global scope's newest frame is an attached `include` frame
with recorded slots, which is the longest of these paths.

A cheaper proof does not exist in the current model. A "nothing changed
since the last proof" generation counter would need every write to a
main-frame compiled variable to bump it. Those writes go through the
tape's unchecked CV stores, and one ordinary case breaks the proof:
`$x = 5` in the main script while its `$x` is undefined and the table
holds the function's reference.

What removes it is php-src's model (`zend_attach_symbol_table`,
`IS_INDIRECT`). Note the direction: the *table's* entries point at the
running frame's compiled variables, not the frame's slots into the
table. The other direction (a global-scope frame's `FrameSlots::cv_ptr`
into the store's slots) only works for a frame whose variables are in
the table's order: the main script's. WordPress's global-scope code runs
in `include` frames with their own variable order, and those frames are
the ones that take the longest proof. Hence:
1. a `VarStore` slot can be an indirection to a frame's `CvSlot`
   (attach writes them, detach turns them back into values, in
   `zend_detach_symbol_table`'s order). The frames' slot buffers do not
   move while they run, so the pointers stay valid between attach and
   detach;
2. every read and write of a store slot follows the indirection: ~84
   direct `.slots` accesses in php-vm (60 in place.rs) and
   php-ext-stdarr's `symtab.rs` go through accessors first (a
   mechanical step, measurable on its own: it must cost nothing);
   `global_slot_addr`/`jit::C_GREAD` and the run-time caches of
   global slots (`global_slot_cache`, `rtcache::GlobalSlot`) resolve it;
3. `sync_cvs_to_symtab`, `sync_from_symbol_table` and the attach copy
   become no-ops for attached frames;
4. `bind_global_cached` reduces to cache, slot (following the
   indirection), make-reference, store. `global_main_cv` and the
   `global_scope_top` walk go away from it;
5. checks: everything that lists or deletes variables
   (`VarStore::defined`, `delete_undefined`, the include/eval
   detach/reattach order), `$GLOBALS` writes, `extract`, the GC's
   traversal of the store (an indirection is not a second root), and
   the `memory_get_usage` constraints (bug79881) that shaped `FrameCold`.

Expected: ~150 a bind on WordPress (~25M, ~1.1%), the same on MediaWiki
in proportion to its binds, plus the generic syncs that remain. Step 2
alone is a large mechanical change; the whole goes on a branch of its
own, measured at each step.

Allocator, looked at in the same round (/tmp/wp197.cg, server build): the
fast paths are ~38 instructions a small allocation and ~40 a free
(`objdump` of `__rust_alloc`/`__rust_dealloc`), 871k of each per round.
What is left above `emalloc`/`efree`: the attached-thread test and TLS
heap load (~6), the layout's size/align arithmetic (~8, C gets a size
only), the limit and peak tests (~8), the statistics counters (~2). At
most ~10-15M on WordPress; not started.

### Step 2 landed: `VarSlots` (9240cc17, branch `perf/globals-table`)

`VarStore::slots` is a `VarSlots`: 125 uses in php-vm (55 in vm.rs, 41 in
place.rs), all through `get`/`get_mut`/`Index`/`iter`/`len`/`resize`/
`push`/`clear`, plus `buffer_mut` for the store's own recycling. Each is
the `Vec`'s own method, inlined.

Step 3, what it has to do (php-src: `zend_attach_symbol_table`,
`zend_detach_symbol_table`, the include/eval leave helper):
- a slot is `Val(Option<Value>)` or `Ind(NonNull<CvSlot>)` (the size of
  an `Option<Value>` if `Value`'s tag leaves a niche). `get`/`get_mut`
  follow `Ind`; `iter` maps it;
- attach (a global-scope frame starts: the main script, an `include`,
  an `eval` at top level): for each compiled variable, the table's value
  (or the caller's CV through its `Ind`) moves into the frame's CV, and
  the slot becomes `Ind` to it. Leave (return from the include/eval, the
  main script's end, `exit`, an uncaught exception's unwinding): each
  `Ind` slot of the frame takes its CV's value back (detach), then the
  caller re-attaches. A frame's CV buffer must not be freed or reused
  while a slot points into it: every exit path of a global-scope frame
  detaches first (the unsafe invariant of the change);
- the ~70 call sites of `attach_symbol_table`/`sync_cvs_to_symtab`/
  `sync_from_symbol_table`/`detach_symbol_table`/
  `attach_globals_symbol_table` (place.rs 24, vm.rs 24, exec.rs 10,
  include.rs 5, core.rs 5) become no-ops for an attached frame or go;
- the GC traverses a `VarStore` without its `Ind` slots (the frame's CVs
  are its roots already); `get_defined_vars`/`$GLOBALS` listing order
  (`SlotOrder`) is unchanged, since the slots keep their places;
- then `bind_global_cached` without the main-frame proof.

### Before step 3: what the warm bind's proof is guarding (6 Dec 2026)

Micro `/tmp/gi` (globals defined in an included file, as in WordPress;
a function with `global $ga, $gb, $gc` called 200k times): ours 382.0M,
C 124.0M for the whole run, ~185 instructions a bind in
`bind_global_cached`.

The cold bind (`Vm::global_slot_lazy_ref`) already leaves php-src's end
state: the global slot and the global-scope frame's variable hold the one
reference. What the warm bind pays for is finding that variable again
(`global_scope_top`, the frame's identity checks, `global_main_cv`) and
the two name compares. Neither compare can be dropped on its own:
`global_slot_cache` and `global_main_cv` are keyed by the address of the
*function's* name literal, which a later literal can reuse once that
code is freed, and the compare is what catches it. Keying them by
something that cannot be reused (the code's generation plus the literal
index) would let both compares go (~25 a bind, ~4M on WordPress), a
small step that does not depend on step 3.

### Step 3, first cut (branch `perf/globals-ind-wip`, work in progress)

`VarSlots` slots are `Slot::Val` or `Slot::Ind` (a pointer to a frame's
`CvSlot`). `attach_symbol_table` points the table at the frame's
variables (`point_cv`, the variable's value kept), `sync_from_symbol_table`
re-points with the table's value winning, the CV-to-table syncs claim a
slot that still names another frame's variable (include frames are
attached by `with_vars`, not by `attach_symbol_table`), and
`Frame::leave_symtab` moves the values back before any release
(`clear_for_pool`, `clear_slots_for_reuse`, `release_returning`,
`reinit_same_call`, `Drop`). The GC visits only `VarSlots::owned`.

Gate (debug build) against new195: 12,630 tests, 4 changed, all
PASS -> FAIL:
- `Zend/tests/bug79784.phpt`, `ext/opcache/tests/jit/assign_dim_005.phpt`,
  `assign_dim_014.phpt`: an error handler's `$GLOBALS['a'] = null` during
  `$a[$c] = 'x'` must win. The handler now writes the variable itself, and
  the element write in progress stores its result over it afterwards;
  the copy model got this right through the order of its syncs. The
  write path of an attached frame's variable has to notice the change
  (php-src re-reads the container after the warning).
- `Zend/tests/bug76383.phpt`: `array_map(fn () use (&$lastval) ..., $GLOBALS)`:
  the `$GLOBALS` copy no longer shares `$lastval`'s reference with the
  variable (expected `int(1)`, got `NULL`).
A smoke test of includes sharing variables both ways, `global`,
`extract()`, `$GLOBALS` writes, `unset` in an include and
`get_defined_vars()` order matches php8.5. Not yet done: the bind fast
path that uses the indirection (the point of the change), clippy,
measurements.

### Step 3 measured: correct, and slower (b4477683)

With the reference-count fixes (`symtab_mirrors`/`global_ref_mirrors` skip
a slot that is the variable) and include frames claiming their slots at
creation (`claim_symtab`), the gate has 0 of 12,630 changed. The
indirection also fixes one difference from php-src the copy model had:
an error handler called during `$a[$c] = ...` now sees the array the
write created (`array(0)`), as php8.5 shows it.

Profiling build, against chain198 (the same branch without the
indirection): WordPress 2,228.4M -> 2,231.9M (+3.5M), MediaWiki
1,614.7M -> 1,627.1M (+12.4M), DBAL 7,154.8M -> 7,166.8M (+12.0M).
`bind_global_cached` itself went only from 18.5M to 18.0M on WordPress.
WordPress's globals (`$wpdb`, `$wp_query`, ...) are defined by included
files that have returned by the time functions bind them, so their slots
are values of the table's own again, and the bind still takes the proof
path. Meanwhile every include pays `claim_symtab`/`point_cv` and
`leave_symtab`, and every table access pays the `Val`/`Ind` test. Removing
the proof for those slots too would need to know that the newest
global-scope frame is attached (then a value slot means it has no
variable of that name), which is the frame lookup the proof spends its
time on. Not merged: the branch stays as the record.
