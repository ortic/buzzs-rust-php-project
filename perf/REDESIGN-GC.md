# The cycle collector: measurements and a cheaper structure (issue #45, step 3)

Branch `perf/redesign-gc` on be87fb3f. aarch64, instruction counts
(`instructions:u`), release builds with line tables
(`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`).

## What the collector does on the MediaWiki Api ruler

`mwmeasure.sh <bin> includes --filter 'MediaWiki\\Tests\\Api'` (1,634
tests), with a pass trace (`BUZZS_GC_TRACE`, a local patch, not committed)
and `gcstat2.php` prepended:

| | |
|---|---:|
| collections (`gc_status()['runs']`) | 129 |
| passes traced (2 are full: the prepend's final `gc_collect_cycles()` and one test) | 131 |
| object roots per pass, mean / median / max | 9,334 / 5,767 / 63,365 |
| array and reference roots per pass, mean / median | 5,593 / 3,086 |
| nodes visited, total | 38.85M |
| nodes visited per pass, mean / median / max | 296,582 / 203,550 / 1,609,420 |
| edges recorded, total | 109.7M (2.8 per node) |
| garbage found, total | 2.76M (7.1% of the nodes) |
| threshold at the end | 99,790 |

So 93% of what a run visits is live: the cost of a run is the live graph
reachable from the roots (the service container, caches, the test case
objects), and the threshold (master's `gc_adjust_threshold`, live/8)
keeps the number of runs down as that graph grows. php-src visits the
same nodes (its `gc_mark_roots` walks everything reachable from the
roots); what differs is the constant per node.

At 12% of the run (perf: `gc_run` 6.9%, `intern_obj` 2.3%, `intern_arr`
1.9%, `buffer_obj_data` 1.0%, `released_array` 0.3%), the collector costs
~32G instructions for 38.85M nodes: ~840 instructions per node visited,
or ~290 per edge.

## Per node on the synthetic graph (`mwbench/gcb.php 100000`)

One explicit `gc_collect_cycles()` over 100,000 objects with arrays
(337,505 nodes, 475,002 edges; per run = (runs 4 - runs 1) / 3):

| | per run | per node |
|---|---:|---:|
| C 8.5 (`perf-docker.sh`) | 35.3M | 105 |
| ours, be87fb3f | 155.1M | 460 |

callgrind, by function, per run (be87fb3f):

| Part | Instructions |
|---|---:|
| `gc_run` body (build loop, `expand`, `analyze`, the free/forget loops, all inlined) | 93.8M |
| `Graph::push_node` (chunked node list, `flags` and `internal` pushes) | 23.6M |
| `drop_glue::<Handle>` (releasing the graph's handle of every node) | 9.5M |
| `Graph::intern_obj` (downcast, index lookup, handle clone) | 8.6M |
| `Graph::set_obj_node` | 5.2M |
| drop of the upgraded roots / live-object handles | 5.1M |
| `Graph::intern_arr` | 3.7M |
| `object::live_objects` (full runs only) | 2.7M |
| drop of the node list | 2.0M |

By source line the largest are the per-value `match` of `intern` (18 per
node: each property and element visited, scalars included), the pushes
(`raw_vec` growth tests, ~25), the slice index checks of the per-node
side tables (~25) and the handle clones/drops (~40).

perf's sampled attribution (`perf record -e instructions:u`) puts much of
`gc_run` on the array iteration lines; that is skid after cache-missing
loads, not instructions — use callgrind for the breakdown.

## Design

The graph is the right shape for the analysis (php-src's trial deletion
becomes an edge count per node, then liveness spread along recorded
edges, without decrementing counts the `Rc` model cannot decrement), and
the order it gives (BFS) is what the destructor, object-id and
`gc_status()` emulation depends on. So the structure stays; what goes is
the per-node overhead around it, in this order:

1. **Unowned nodes** (commit 1). The graph holds no handle: a node is a
   bitwise copy of the handle it was found through (`ManuallyDrop`, never
   dropped), valid because a pass runs no PHP code while the graph is
   used. The handles the pass itself takes (roots upgraded from the weak
   buffers, the live objects of a full run, zombies of the re-run) are
   kept until the analysis is over and counted in `internal` as edges, so
   `external = strong - internal` as before. The garbage nodes (7% on MW)
   are turned into owned handles before the pass releases its own and
   before any destructor runs. Removes a clone and a release per node
   (and the drop glue walk over live nodes). Expected ~40/node.
2. **One mark word per node.** `flags` (u8) and `internal` (u32) become
   one `u32` (three flag bits, the count above them): one push and one
   bounds check fewer per node, one fewer per edge counted. Expected
   ~15/node.
3. **Object nodes found from the object.** A `gc_node` word in
   `ObjectData` (php-src's `GC_INFO`/colour bits) holding the node index
   with the run's stamp, instead of `obj_index` by handle (a resize to
   the largest handle on each run and a random access into a second
   table). Expected ~10/node on object-heavy graphs.
4. **Leaf arrays without a node.** A refcount-1 array whose elements are
   all scalars and strings has no outgoing edge and exactly one holder:
   it is live exactly when its holder is, and garbage exactly when its
   holder is. It needs no node, no edge and no liveness step, only to be
   counted: in `visited` (the threshold) and, when its holder turns out
   garbage, in the collected count (php-src counts arrays). A per-node
   "leaf arrays held" counter carries both. The order of the remaining
   nodes changes, but the order of objects (destructors, ids, buffer
   slots) does not, as arrays take no root buffer slot except as garbage
   placeholders, whose count would also be kept. The riskiest step; it
   needs its own PHPT and probe-script check. Expected the largest
   saving on MW, where most arrays are small option and config tables.
5. **Skipping live subgraphs** (php-src does not) would change `visited`
   and so the run count; out of bounds while the threshold must match
   master.

Behaviour that must not move: node order (BFS from the roots in slot
order), `visited` (the threshold), the destructor order (`white_order`,
`remove_nested`), the free order, and the counts in `gc_status()`.

## Results

| Step | gcb per run | MW Api (2 rounds) | Laravel unit (2 rounds) |
|---|---:|---:|---:|
| be87fb3f | 155.1M | 262.229G / 262.233G | 129.288G / 129.287G |
| 1. unowned nodes (b2bb2ab2) | 144.4M (-6.9%) | 260.565G / 260.591G (-0.63%) | 129.189G / 129.189G (-0.08%) |
| 87b113e6 (step 1 + the frame header view) | 144.4M | 260.578G / 260.563G | 129.194G / 129.193G |
| 2. one mark word (e1208216) | 140.75M (-2.5%) | 260.214G / 260.162G (-0.15%) | 129.172G / 129.143G (-0.03%) |
| 3. object node index in the header | not done | | |
| 4. leaf arrays without a node (37571551) | 125.5M (-10.8%) | 258.936G / 259.011G (-0.47%) | 129.173G / 129.170G (0) |
| A. only unowned handles in the nodes (08b4f97b) | 114.8M (-8.5%) | 257.688G / 257.717G (-0.48%) | 129.121G / 129.121G (-0.04%) |
| d2b0d332 (steps 1-4, A integrated) | 114.8M | 257.564G / 257.589G | 129.089G / 129.089G |
| B1. exact "in the root buffer" mark | 114.8M (0) | 255.411G / 255.386G (-0.85%) | 128.794G / 128.794G (-0.23%) |

C 8.5 on gcb: 35.3M a collection. After step A we are at 3.25x (from 4.4x).

Step 1 first measured *worse* (165.1M): with the graph's `intern` no
longer inlined into the expansion, every scalar property paid a call.
`Graph::edge` now tests the tag inline and calls out only for objects,
arrays and references.

Checks for step 1: PHPT on the 17 directories (Zend/tests with its gc
tests, tests/lang, tests/classes, ext/standard's general_functions,
array, strings, class_object, serialize, ext/spl, simplexml, dom, date,
reflection, zend_test, pcre, mbstring, json): 0 of 12,636 results
changed against be87fb3f; `mwbench/gc2.php`..`gc7.php`, every case 1-20:
output identical; `cargo test -p php-vm`: only the known
`float_math_matches_the_handlers` failure; no new clippy warning in the
gc modules.

The same checks passed for steps 2 and 4 (step 4's PHPT run covers
Zend/tests/gc_*, Zend/tests/gc/ and ext/standard/tests/general_functions/gc_*),
plus `gcwork/probe/leaf.php`: `gc_collect_cycles()` results, `gc_status()`
without the times, destructor order and object ids, over leaf arrays
under plain and destructor objects, in automatic and full runs.

Step 3 was dropped. It saves about nothing: a header read in place of one
bounds-checked load per object edge, paid back by a pass clearing the
header after each run. `ObjectData` is at its 104-byte budget, so the
index would live in `oflags`' 23 free bits, and a pass that unwinds
without clearing them leaves indexes a later pass would trust (a memory
safety risk unless every lookup is checked again, which costs the saving).

Step 4's first version rebuilt the graph with a node per array whenever
garbage had a pending destructor (the destructor phase walks garbage
arrays for their buffer slots). On MW that is most runs: +4.5% on the
ruler. The version committed gives each leaf an id after the nodes,
used only by those walks, and needs no rebuild.

## What is left (after step 4)

perf on the MW Api ruler (`php-gc-4b`, `instructions:u` sampled; per-symbol
shares, so skid within a function does not matter):

| Symbol | Share |
|---|---:|
| `gc_run` (collection, everything inlined: build, analyze, free) | 7.05% |
| `buffer_obj_data` (buffering an object root, mutator side) | 1.41% |
| `released_array` + `ref_roots::array_released` | 0.40% |
| `Graph::intern_arr` | 0.39% |
| `root_shared_obj` + `RootBuffer::insert_new` + `RootBuffer::remove` | 0.56% |

gcb per collection (callgrind): `gc_run` body 85.4M, `push_node` 17.5M,
`RawVec<u32>::grow_one` 9.2M (callgrind's label for pushes inlined into
the analysis), `intern_arr` 6.5M, `live_objects` 2.7M (full runs only).

Step A dropped the node handle's owned and placeholder variants (no drop
glue in the node list; the expansion copies the unowned handle instead
of moving it out and back). The free phase takes its owned handles into
a list of its own, in node order, releasing the node chunks as it walks
them. Reserving the vectors from the previous pass's size was left out:
it would move `memory_get_peak_usage()` for little.

The root buffer (option B) keeps its `Weak` handles. A raw entry would
dangle: during an automatic run the roots buffered since it became due
(`late` in `gc_safe_point`) are held outside `GcState`, and an object
freed during the run (destructors, the free phase) removes its entry
only from `s.roots` and `s.frozen`; `append` then skips the dead entry
by its weak count. A free while the state is borrowed is another "freed
without notice" path (`drop_dead`).

### B1: the root buffer's "already buffered" test

callgrind on the `ApiParseTest` slice (73 tests, 44.7G): 11.95M releases
of shared object handles reached `root_shared_obj`, and 94% of them found
the object buffered already, at ~74 instructions each (the state's TLS
and `RefCell`, the `by_handle` lookup and slot compare); php-src's
`GC_INFO` test is ~5. `oflags::GC_ROOTED` marks exactly the objects of
`GcState::roots`: set by `insert_new` and `append`, cleared by `release`,
and moved with the buffer by `RootBuffer::set_current` (freeze, thaw, the
due run's swap, request startup). A release of a marked object is a flag
test inline. The mark mirrors what `contains` answered, so an object in
the frozen or late buffer is buffered again exactly as before; MW's run,
threshold and root counts are unchanged (129 runs, threshold 99,815,
18,397 roots at the end, both binaries). A debug assertion compares the
mark with the buffer at every buffering: no mismatch in the php-vm tests
or under a debug build over Zend/tests, tests/classes and
general_functions (6,374 tests, results identical to the release build).

The entries keep a pointer to their object's data for the mark (read only
while the weak handle says the object is alive): a first version upgraded
the weak handle for each mark change and cost +32.6M on a synthetic build
of 100,000 objects with 40,000 roots (`gcwork/st.php`); with the pointer it
is +5.4M there (the marks moved with the buffer at each due run), against
-2.2G on MW Api.

## Design note: php-src's scheme (marks in place, no edge list)

Status: proposal, nothing built. Numbers are estimates unless marked
measured.

### What php-src does and what we do

php-src (`zend_gc.c`) keeps no graph. `gc_mark_roots` walks from each
root, colours what it reaches grey and decrements the reference count of
everything it reaches (trial deletion, in the count itself);
`gc_scan_roots` walks again: a grey node with a count above zero is live
and `gc_scan_black` walks its subgraph a third time restoring the counts
(colour black, the default); the rest turns white; `gc_collect_roots`
walks the white nodes once more, adding them to the root buffer in its
order, and they are freed in buffer order. The colours and the buffer
slot live in the node's own `GC_INFO`, the counter is the refcount.

We build a graph per pass: a node per object/array/reference reached
(24-byte nodes in chunks, a mark word each), the edges in one flat list,
objects found by handle (`obj_index`), shared arrays and references by
address (`FxHashMap`). `internal` (edges in) replaces the decrement,
because an `Rc` count cannot be lowered without freeing.

What the graph and the edge list buy today:

1. **Liveness without touching counts.** `analyze` compares `strong` with
   `internal` per node, then spreads "live" along the recorded edges. No
   second walk of any object's contents.
2. **The destructor phase.** `white_order` (php-src's buffer order for
   garbage added by `gc_collect_white`) and `remove_nested`
   (`gc_remove_nested_data_from_buffer`) walk the garbage through
   `children()`, in the order the contents were enumerated, and give
   every garbage array or object a buffer slot or placeholder; leaf arrays
   take ids after the nodes (step 4).
3. **The free order.** The free phase empties the garbage nodes in node
   order: breadth first from the roots in slot order, then the provider
   roots, the zombies, the self-containing arrays, then (full runs) the
   object store's order. That order decides which handles are freed first,
   so the ids the next objects get.
4. **`GC_G(visited)`** is the node count plus the leaves.

### What would change

Marks in place for objects, none for arrays and references with one
handle, a side table for shared ones:

* **Objects**: the 22 free bits of `oflags` (10-31) hold a 2-bit colour
  and a 20-bit trial-deletion count (`internal`), which return to zero as
  php-src's return to black (`scan_black` re-increments). `ObjectData`
  stays at its 104-byte budget; a count that would pass 2^20 saturates and
  makes the object live (the restore then zeroes instead of subtracting).
* **Arrays and references with one handle** need no state at all: they
  are reached exactly once (their holder is the only one), so their count
  is trivially their one handle; they are live exactly when the holder is
  (the reasoning of step 4, generalised to arrays that hold collectables:
  their contents are walked, they themselves need no mark).
* **Shared arrays and references** (`refcount > 1`) keep a side table by
  address, as today (`FxHashMap<usize, (colour, count)>`), but no node.
* **Walks**: mark (decrement = count up, colour grey), scan (per root:
  `strong > count` -> scan black, else white), as php-src. No node list,
  no edge list, no `obj_index`.
* **Garbage**: after the scan, an explicit graph is built for the white
  part only (7% of the nodes on the MW Api ruler, 3 nodes in gcb): a BFS
  over white nodes seeded with the pass's roots in the order the graph is
  seeded today. Every phase after the analysis (`white_order`,
  `remove_nested`, the placeholder slots, the destructor calls, the free
  phase, leaf ids) then runs unchanged on that small graph.
* **WeakMap entries** (`CondEdge`): php-src's `GC_FROM_WEAKMAP` /
  `GC_FROM_WEAKMAP_KEY` flags. The value of an entry is decremented in the
  mark walk and only restored in the scan when both the map and the key
  end black; with in-place colours that is a second look at each entry
  after the scan of the map and of the key (php-src does the same).
* **Native state** (`GcTraverse`) is called two or three times per object
  instead of once; the contract (no mutation, deterministic) already
  allows it.

### Keeping the orders identical

* **Free order and object ids.** The garbage graph is built breadth first
  from the same seed sequence. Garbage is reachable only from garbage
  (a live parent would make it live), and every seed that is garbage keeps
  its position among the garbage seeds, so the discovery order of the
  white nodes in a BFS of the white subgraph is their relative order in
  today's BFS of the whole graph (by induction over the queue: a white
  node is discovered when its first white parent in queue order is
  expanded, and the white parents keep their relative order). The free
  phase walks that graph in node order: the same free order.
* **Destructor order, buffer slots.** `white_order` and `remove_nested`
  depend only on the roots' slot order, on node order (for garbage only
  found through the object store) and on the order of each node's
  children: all three are the same in the white graph.
* **`visited`** is counted by the mark walk (each object, array and
  reference reached once, leaves included): the same number.
* **Where it cannot be identical**: nowhere in observable behaviour if
  the above holds. Internally the mark walk is depth first (php-src's
  stack); nothing observable reads its order. A pass that unwinds in the
  middle (a Rust panic, not a PHP exception: no PHP code runs in the
  walks) leaves colours and counts in objects; a guard has to clear them
  (a walk from the roots again), or a later pass would read stale counts.

### Estimate (gcb, 100,000 objects)

Measured today: 114.8M a collection (C 8.5: 35.3M); 337,505 visited, of
which ~75,000 leaf arrays, ~262,500 nodes; 475,002 edges; ~950,000 values
enumerated (6 property slots an object plus array elements).

Today, by callgrind line attribution (before step A, scaled): building
the graph ~70% (the per-value dispatch ~10 instructions a value, a node
push ~65 a node, an edge push and count ~8 an edge), the analysis ~20%
(the per-node `strong`/`internal` test and the spread along the edges),
the rest ~10% (taking the garbage, dropping the graph).

In place:

| Part | Per | Count | Instructions |
|---|---:|---:|---:|
| values enumerated, mark walk + scan-black walk | ~10 | 2 x 950k | 19M |
| count up/down in place (object edges), lookups for shared arrays | ~6 | 2 x 475k | 5.7M |
| colour test/set and the walk's stack, per node | ~10 | 2 x 337k | 6.7M |
| slot borrows and the native-state lookups | ~10 | 2 x 100k | 2M |
| roots, garbage graph (3 nodes here), overhead | | | ~5M |
| **total** | | | **~38M (range 35-55M)** |

So a collection would go from 114.8M to ~40-55M: -50% to -65%, from 3.25x
to ~1.2-1.5x C. The scan-black walk is the price of having no edge list:
it costs about what the edge pushes, the node pushes and the spread cost
today together, minus the node table.

**MW Api**: `gc_run` was 7.05% of the ruler at step 4; after step A
(-8.5% of a collection) it is ~6.5% of 255.4G, ~16.6G. MW's graphs have
2.8 edges a node (gcb 1.4) and more native state, so take the low end of
the saving: -45% to -60% of the collection, **-7.5G to -10G, -3% to -4%
of the MW Api ruler**. Laravel collects rarely: little change expected.

### Risk

* **Behaviour (medium)**: the free order argument above, WeakMap
  conditional liveness, the destructor phase's inputs (`removed`, the
  slots) all rebuilt on the white graph. Checks: PHPT (17 dirs, the gc
  ones first), the probes, and a cross-check mode that runs both analyses
  on every pass and compares the white sets and their order (debug
  builds), over PHPT and an MW slice.
* **State in objects (medium)**: colours and counts left behind by an
  interrupted pass corrupt later passes (not memory safety: the Rc counts
  are never touched, so no premature free, but wrong liveness could free
  a live cycle's contents, which the free phase empties: a use of an
  emptied object, PHP-visible). Needs the unwind guard and the debug
  cross-check.
* **Count saturation (low)**: 2^20 internal references to one object.
* **Cost (low-medium)**: the estimate rests on ~10 instructions a value
  enumerated; the per-value dispatch measured neutral to rewrite (step
  B-dispatch), so the walk cost is roughly what it is today, paid twice.

### Staged plan (each stage measured alone, same checks as before)

1. **Phase split, measurement only.** Split build / analyze / tail into
   non-inlined functions in a local build, callgrind on gcb and the
   `ApiParseTest` slice: the real shares behind the estimate. Gate: the
   analysis plus edge pushes and node pushes must be at least ~40% of a
   collection, or the saving cannot be had.
2. **Garbage graph after the analysis**, with the current analysis kept:
   build the white-only graph and run the destructor and free phases on
   it, the full graph dropped right after `analyze`. Behaviour identical
   by the argument above; checks it in isolation (probes, PHPT, the debug
   cross-check of the order). Cost: slightly more (a second small build);
   it is the enabler.
3. **Marks in place for objects** (oflags colour + count), one-handle
   arrays and references stateless, shared ones in the side table, mark
   and scan walks; the full graph gone. The big step: -50% to -65% of a
   collection expected. Debug cross-check against the old analysis.
4. **WeakMap entries in place** (until then a pass that meets a WeakMap
   falls back to the graph analysis: rare on both apps).
5. **Cleanup**: drop the leaf ids and `Graph` parts only the old analysis
   used, keep the white graph.

### Stage 1 result: no-go

Measured, release build with line tables, `Graph::build`,
`Graph::analyze`, `Graph::push_node` and `Held::graph` kept out of line
(a local patch, not committed; three or four calls a pass, so no cost of
its own), callgrind, exclusive costs by function with inlined code
counted in the function it was inlined into.

| Part | gcb, per collection | MW `ApiParseTest` slice |
|---|---:|---:|
| the walk: `build` (expansion, per-value dispatch, edge pushes and counts) | 46.8M | 448.3M |
| interning: `intern_obj`, `intern_arr`, `Held::graph` (roots) | 15.6M | 251.1M |
| node pushes (`push_node`) | 18.6M | 85.0M |
| analysis (`analyze`: the strong/internal test and the spread) | 13.0M | 102.3M |
| the rest of the pass (`gc_run` body: garbage, free; `live_objects`) | 8.0M | 67.2M |
| attributed | 101.9M of 114.8M | 954M |

The edge pushes and counts inside `build` are ~1.5 per node at ~8
instructions (gcb ~6M; MW ~40M). The rest of gcb's 114.8M (~13M) is the
vectors' growth (allocation, `memcpy`) and drops.

What the in-place scheme removes: the node pushes, the analysis, the edge
pushes and the vectors' growth: gcb ~45M (39%), MW slice ~230M (24%). What
it adds: a second walk (scan black) over every live node's contents,
which is the walk part of `build`: gcb ~40M, MW ~400M (MW's nodes carry
more values and native state). Interning becomes an in-place mark for
objects, but shared arrays keep their side table, which on MW is most of
`intern_arr` (169M).

So the gate fails on both rulers (39% and 24%, under the 40% asked), and
the net is about zero on gcb and a loss on MW. The note's estimate
assumed the walk is a small part of `build`; it is most of it. The
scheme stays a non-goal while the walk costs what it does. What the split
points at instead:

* **Shared arrays' hash lookups** (`intern_arr`, 169M on the MW slice,
  18% of a collection there): a node id in the table header, stamped with
  the pass, instead of the `FxHashMap` (`HashTable` is 72 bytes against an
  80-byte budget: +8 bytes an array), or a cheaper map.
* **The release walk of arrays** (`released_array`, 304M on the slice,
  0.7%): it walks the elements to buffer roots, then the drop walks them
  again; one walk that offers and drops each element needs an owning
  release in php-runtime and its callers (`release_rooted_cv`, vm.rs).
* **`root_obj`'s inline test** (167M on the slice for ~12M calls, ~14
  each against php-src's ~5).

### The immutable empty array (20cfd5a9)

What the split's `intern_arr` was on MW: the shared empty array
(`zend_empty_array`, `HashTable::GC_IMMUTABLE`), the default `[]` of every
array property and parameter, hashed by address at each edge to it. It is
always live and holds nothing: it now gets no node and no edge, and is
counted once in `visited`, as the one node it was (threshold unchanged;
the order of the other nodes, garbage's included, is the same).

| | MW Api (2 rounds) | Laravel unit (2 rounds) |
|---|---:|---:|
| 3b331842 | 255.022G / 254.960G | 128.587G / 128.587G |
| 20cfd5a9 | 252.200G / 252.206G (-1.1%) | 128.563G / 128.563G (-0.02%) |

A cheaper map for the remaining shared arrays was not tried: what is left
of `intern_arr` after this is small next to the property access work.

## Beyond the collector: property and array access

Measured the same way (two alternating rounds of each app against the
previous step's binary, PHPT on the 17 directories with 0 results
changed, an oracle-checked test for what each step leaves to the general
path). Per-access counts are with the JIT off, loop subtracted
(`props/pr.php`, `pw.php`, `pa.php` in the scratch directory; C 8.5 via
`perf-docker.sh`).

| Step | What | MW Api | Laravel unit |
|---|---|---:|---:|
| P3 | the plain property read peeks at the slots (no borrow count) | -0.19% | -0.06% |
| P1 | the plain write's scalar leaf case first | +0.22% (dropped) | +0.13% (dropped) |
| P2 | `object::data` compares a `TypeId` read from memory (`OnceLock::get`) | -0.57% | -0.54% |
| P2' | the same with a volatile static (needs MSRV 1.91, not taken) | -1.1% | -0.9% |
| P4 | "lazy object" as an `oflags` bit | -0.13% | -0.06% |
| W1 | class-typed writes on the plain hit (the class last accepted) | -0.12% | -0.04% |
| W2 | a consumed temporary moves into a slot holding nothing to release | -0.02% | -0.03% |
| W3 | `copy_value` clones string/array/object handles inline | -0.04% | -0.03% |
| A1 | `foreach` by value: a second plain step for objects and arrays | -0.10% | -0.26% |
| A2 | the same for `foreach` key=>value | -0.07% | -0.10% |
| A3 | `get_zstr` finds a key whose hash is known without a call | -0.10% | -0.04% |
| (dropped) | `gc::is_rooted` through the `OnceLock` type test | +0.11% | +0.10% |

Per access now (C 8.5): `$this->p` read 113 (44), `$this->p = $i` 191
(64), a class-typed write 321 (from 426), `foreach` over objects 160 a
element (32; from 234), key=>value over objects 228 (from 301).

The write census (17.4M writes on MW Api, 5.9M on Laravel): 77% take the
plain hit, mostly constructor-style (objects, strings and arrays into
null or uninitialized slots), 20-27% from temporaries; class-typed
properties were the largest slow-path share (11.6% + 2.0% on MW). The
array census (39.5M events on MW, 20.1M on Laravel): `foreach` by value
37.5% / 53.4% (packed arrays of strings and objects first), reads 17.6% /
16.4%, `foreach` key=>value 16.1% / 13.9%, `isset` 11.7% / 6.6%, writes
9.1% / 9.1%; keys are interned strings or ints, reads and `isset` on hash
tables.

What P1 showed: a micro shape is not the app shape. The leaf write path
cut a scalar-over-scalar write by 22 instructions and cost both apps,
whose writes are mostly not that shape and paid the extra test and call.
A1's first form (widening the plain step) slowed the scalar and string
step it shared by 13 a element; the second step behind it costs nothing
there.

A3's breakdown (`$x = $cfg['type']`, 163 before): `fetch_dim_str` 74,
`get_zstr` 52 (12 of them register saves for the inline byte compare and
the first-hash call an interned key never takes, the bucket bounds-checked
twice), the old value's drop 19, dispatch 18; `isset` miss 122 (lean
handler 88, dispatch 34), hit 142. C 8.5: 128, 73, 123 with its loop.

All of the above was measured on the runtime before upstream's merge of
#43 and #44 (53428ddc: inline short strings, CRC-32C hashes in `ZStr`, a
rewritten `array.rs` with raw bucket chains). P2 through A1 were rebased
onto it (perf/call-plans-3); A2 is rebased and measured again below.

A3 does not carry over: the new `array.rs` has no `get_zstr` (the string
lookup is `get_str` over `find_key` and the `StrKey` trait, the buckets a
raw chain), and `ZStr`'s hash is a CRC-32C with a top-bit marker, cached
in the block (short strings are inline and hashed from their bits). What
A3 found should be checked there first: whether the hit of an interned key
still saves registers for a byte compare or a first-hash call it never
takes, and whether the bucket is checked twice. The breakdown method
(`props/pa.php read_istr`, callgrind with `--dump-instr`, attribution by
ELF symbol) applies unchanged.

### A2 on the new runtime (831fcf38 + fbd22f30)

The cherry-pick applied unchanged. Per element, loop subtracted, JIT off:
`foreach ($a as $k => $o)` over objects 252 -> 184, over arrays 248 -> 182,
over strings 115 -> 116 (unchanged; the plain step still comes first).
Apps, two rounds alternating with 831fcf38:

| | 831fcf38 | + A2 | |
|---|---|---|---|
| MW Api | 238.501G / 238.539G | 238.451G / 238.415G | -0.02% / -0.05% |
| Laravel unit | 122.312G / 122.312G | 122.201G / 122.201G | -0.09% / -0.09% |

PHPT (the 18 directories, 12,636 tests): 0 results changed. The GC probes
gc2..gc7 (20 modes each) print the same. The A1 and A2 oracle scripts match
php85 with the JIT off and on. Clippy reports nothing on the changed lines.
`cargo test -p php-vm` fails `float_math` (known) and four tests that
fail the same way on 831fcf38 without A2 (checked with A2's two files
reverted): `concat_with_number_allocates_once`,
`concat_with_empty_operand_shares_only_for_non_literals`,
`a_finished_request_leaves_no_interned_literals_behind` and
`literals_of_released_eval_units_leave_the_intern_table`. They count
allocations and interned strings, which the inline-string runtime changed.

### A3 on the new runtime: a sketch (read only, nothing built)

`$x = $cfg['type']` with a literal key is `TOp::FetchDimSC`:
`tape/dims.rs` `fetch_dim_str` -> `fetch_str_into_cv` ->
`HashTable::get_str(&ZStr)` -> `find_key` -> `find_str(s, str_h(s))`. A
variable or temporary key goes through `fetch_key` / `fetch_key_missing`
-> `get_sym`, which first runs `numeric_key` (the first byte settles
almost every key, as `ZEND_HANDLE_NUMERIC_STR` does).

What A3 changed on the old runtime is already in the new one:

* The cached hash: `ZStr::hash_value` reads the block's hash (top bit set
  means present) and computes it only for a counted block that has none.
  An in-word string (7 bytes or fewer, so `'type'`) has no hash field, and
  its hash is the value bits folded by one 128-bit multiplication, on
  every lookup. That is the old `get_zstr_first_hash` path's job done
  inline with no call.
* Identity before content: `find_str` compares the bucket's key word, then
  the handles under `identity()`'s mask. A long block that differs by
  handle goes to `string::eq_quick`, or out of line to
  `find_str_by_content`, so the hit of an interned key saves no registers
  for a byte compare.
* Buckets are raw pointers (`head`, `bucket`, `b_kw`, `b_bits`), so the
  double bounds check A3 removed does not exist.

The port is therefore measure-first, with no runtime change planned. Take
the breakdown of `props/pa.php read_istr`, `isset` miss and hit (old:
163 / 122 / 142; C 8.5: 128 / 73 / 123), using callgrind with
`--dump-instr=yes` and attribution by ELF symbol as before. Then look at,
in this order:

1. Whether `fetch_str_into_cv` inlines `get_str` -> `find_str` down to
   one loop. `find_key` and `find_str` are `inline(always)`, and
   `fetch_dim_str` is `inline(never)`, so the cost should sit in one
   symbol.
2. The in-word key's multiply: if it shows up, the literal's `str_h` could
   be computed once at compile time and kept next to the literal (a VM
   change; `find_str` would need a variant taking `h`, which is the
   private `find_str(s, h)` made reachable, a php-runtime API change that
   needs approval).
3. The `isset` miss (122 against 73 before): find which handler runs it on
   the new tape and whether it reaches `get_sym`'s `numeric_key` for a
   literal key that the compiler already knows is not numeric
   (`FetchDimSC` keys are "no integer key" by construction).
   `get_str` would then do.
4. Tests to add with whatever changes. The old test
   `get_zstr_finds_keys_whatever_their_hash_state` covered fresh and hashed
   keys, a deleted and reinserted key, and numeric strings ("123" and "-5"
   as integer keys only through the symbol-table lookup, "0123" and "1e3"
   staying strings); carry the numeric cases
   over as VM-level oracle tests (php85 output) for literal, variable and
   temporary keys, both read and `isset`, so that a literal-key shortcut
   cannot change how a numeric string key resolves.

### Session of 29-30 Nov 2026: foreach, writes and A3 on the new runtime

Base a7fdf782 (perf/call-plans-3, the new runtime with A1 and A2). Per
element or access, JIT off, loop subtracted, C 8.5 in brackets; apps two
rounds alternating with the commit before:

| commit | what | micro | MW Api | Laravel |
|---|---|---|---|---|
| 898c7587 | by-value `foreach`: the counted step in the plain step's handler; old object's root mark tested inline (`gc::possible_root_held_obj`); old key released inline | over objects 138 -> 108 (32), kv over objects 184 -> 167 (78) | -0.10% | -0.18% |
| 5e7959ab | `assign_plain`: no `(old, result)` pair moved through the stack; an old value that owns nothing is not handed on | `$this->p = $i` 207 -> 192 (64) | -0.10% | -0.07% |
| f598e98e | lean array read releases the old string inline; `isset` of a literal skips the digits test | `$x = $cfg['type']` 129 -> 116 (128), `isset` miss 142 -> 132 (73), hit 147 -> 137 (122) | -0.01% | -0.01% |
| 0ac80dfa | `plain_write_key` without the borrow count; the result tested alone | `$this->p = $i` 193 -> 183, typed object 301 -> 292 | -0.07% | -0.04% |
| dd6b0c2b | counted `foreach` step swaps an object handle in place | over objects 108 -> 99, kv over objects 167 -> 163, kv over arrays 172 -> 176 | -0.01% / -0.00% | -0.04% |

Tried and left out:

* The counted step in the key=>value handler too, as in the by-value one:
  six more saved registers, which kv over strings paid (116 -> 121).
* An array arm in the in-place swap: the objects' step went 99 -> 113.

A3's finding on the new runtime: the string lookup itself (`find_str`
over the cached hash, handles compared before bytes) is about 25
instructions and needs no change; the waste was around it (the drop glue
of the old value, a digits test on literals). No php-runtime API changed.

Checks for each commit: PHPT (the 18 directories, 12,636 tests) 0
changed; GC probes gc2..gc7 identical; oracle scripts `props/a1`, `a2`,
`a3`, `w4` identical with the JIT off and on; `cargo test -p php-vm`
fails only `float_math` and the four string tests that fail on the base;
no new clippy warning. New tests: `property_writes_over_scalars_match_php`
and `string_offsets_in_digits_match_php` (php85 output).

Where the remaining cost is (callgrind with `--dump-instr`, attribution
by ELF symbol and instruction, `props/asmcnt.py`):

* By-value `foreach` over objects, 99 against 32: the handler's prologue
  and epilogue (12), the iterator's checks (tag, immutable-empty table,
  position, hole, ~20), the 128-bit `TypeId` test of the root check (14
  on aarch64), the clone and release.
* `$this->p = $i`, 183 against 64: prologue and epilogue (16), the op
  fetch (10), the cache key (~25), `object::data`'s type test (~12), the
  slots' mutable borrow (~8), `copy_value`'s tag dispatch (~8).
* `isset($a['k'])` miss, 132 against 73: prologue and epilogue (12), the
  key kind dispatch (~8), the in-word key's hash multiply (~9), the
  result's store into a temporary and its assignment in `run_tape`
  (~12), two dispatches.

### Next session

* The 128-bit `TypeId` test (14 instructions on aarch64) is in the root
  check, `object::data` and the writes: P2's volatile-static form if the
  user takes MSRV 1.91, or a VM-object bit in the runtime's object header
  (a php-runtime API change: ask first).
* The write's cache key and slot borrow (~33 of 183).
* `isset` into a variable: the temporary and the separate assignment.
