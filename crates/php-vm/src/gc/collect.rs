// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! A collection run (`zend_gc_collect_cycles`): analysis, the destructor
//! protocol, freeing, and the single re-run after destructors.

use super::graph::{Graph, Handle, Owned};
use super::traverse::is_traversed;
use super::{take_self_arrays, with_state};
use crate::object::{self, oflags, ObjectData};
use crate::vm::{Throw, Vm, VmResult};
use php_runtime::ref_roots::{self, Root};
use php_runtime::{Obj, Value, ZArray};
use std::any::Any;
use std::collections::HashSet;
use std::time::Instant;

/// Values emptied out of garbage nodes are released this many at a time.
const TRASH_BATCH: usize = 4096;

/// Turns root recording off while alive: the collector's own handles are no
/// roots when they go.
struct Quiet(bool);

impl Quiet {
    fn new() -> Self {
        Quiet(ref_roots::set_recording(false))
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        ref_roots::set_recording(self.0);
    }
}

/// Clears `active` even when a destructor bails out.
struct ActiveGuard;

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        with_state(|s| s.active = false);
    }
}

/// What a single pass leaves for the next one.
#[derive(Default)]
struct PassResult {
    /// Freed objects and arrays.
    count: i64,
    /// Destructors were called (a re-run is due).
    had_dtors: bool,
    /// Objects only the collector still holds after their destructor
    /// (`GC_DELREF` to zero without freeing): freed by the re-run.
    zombies: Vec<Obj>,
    /// Whether the pass had anything to look at (`num_roots != 0`).
    ran: bool,
    /// Whether the pass counted itself in `runs` as it started.
    counted: bool,
}

fn has_pending_dtor(d: &ObjectData) -> bool {
    d.flags.get() & oflags::DESTRUCTED == 0 && d.class.magic.destruct.is_some()
}

/// Whether node `i` is a garbage object whose destructor has to run first.
fn dtor_first(g: &Graph, i: usize) -> bool {
    !g.live(i) && g.obj(i).is_some_and(|o| has_pending_dtor(object::data(&o)))
}

/// What a running frame holds ([`Vm::live_temporaries`]).
enum LiveTemp<'a> {
    Value(&'a Value),
    Object(&'a Obj),
    Array(&'a ZArray),
    Reference(&'a php_runtime::PhpRef),
}

/// The handles a pass takes itself (see `graph::Node`): they are counted in
/// the graph as the pass's own. The roots stay in their buffer, which counts
/// none: nothing is released while the graph is used.
struct Held {
    /// The zombies of the previous pass.
    extra: Vec<Value>,
    /// The registered self-containing arrays.
    self_arrays: Vec<ZArray>,
}

impl Held {
    /// Builds the graph from the compacted root buffer (what is in slot `i` is
    /// node `i - 1`) and these roots; returns it with the nodes of the
    /// self-containing arrays.
    fn graph(&self) -> (Graph, Vec<u32>) {
        let mut g = Graph::new(object::store_len(), ref_roots::listed() as usize);
        g.add_listed_roots();
        for r in &self.extra {
            let _ = g.add_root(r);
        }
        let self_nodes: Vec<u32> = self.self_arrays.iter().map(|a| g.add_root_arr(a)).collect();
        g.build();
        (g, self_nodes)
    }
}

/// The nodes of the garbage roots by their slots in the compacted buffer.
#[derive(Default)]
struct White {
    /// How many they are: they have the first slots.
    len: u32,
    /// The nodes whose slot is another than when the graph was built, which
    /// numbers them; `None` while none is.
    from: Option<Vec<u32>>,
}

impl White {
    /// The black roots leave the buffer, which is compacted, its last roots
    /// moving into the holes (`gc_collect_roots`).
    fn collect(g: &Graph) -> White {
        let roots = ref_roots::listed();
        ref_roots::release_roots(|i| g.live(i as usize - 1));
        let mut from = None;
        ref_roots::compact(&mut |was, is| {
            let from = from.get_or_insert_with(|| (0..roots).collect::<Vec<u32>>());
            from[is as usize - 1] = was - 1;
        });
        White {
            len: ref_roots::listed(),
            from,
        }
    }

    /// The nodes in slot order.
    fn nodes(&self) -> impl Iterator<Item = u32> + Clone + '_ {
        let from = self.from.as_deref().unwrap_or_default();
        let at = move |i: u32| from.get(i as usize).copied().unwrap_or(i);
        (0..self.len).map(at)
    }
}

/// What `gc_collect_white` learns of the garbage as it adds it to the
/// buffer.
#[derive(Default)]
struct Tally {
    /// Objects and arrays (leaf arrays without a node included): the
    /// result, before the destructors' data is left for the re-run.
    count: usize,
    /// The entries it takes in `GC_G(buf)`: every garbage object, array,
    /// and object's materialized or dynamic property table
    /// (`obj->properties`).
    slots: usize,
    /// Objects.
    objects: usize,
    /// References.
    refs: usize,
    /// Some destructor has to run first.
    dtors: bool,
}

impl Tally {
    /// Marks the garbage objects among the first `roots` nodes, the roots
    /// ([`oflags::GC_GARBAGE`]), as it counts. (Other garbage may be buffered
    /// in the free phase, in the slot of a root already freed: its turn is
    /// after the roots.)
    fn of(g: &Graph, roots: usize) -> Tally {
        let mut t = Tally::default();
        for i in 0..g.len() {
            if g.live(i) {
                continue;
            }
            match g.handle(i) {
                Handle::Obj(o) => {
                    let d = object::data(&o);
                    if i < roots {
                        d.flags.set(d.flags.get() | oflags::GC_GARBAGE);
                    }
                    t.count += 1;
                    t.objects += 1;
                    if d.flags.get() & oflags::PROPS_TABLE != 0
                        || d.dynamic.try_borrow().is_ok_and(|t| t.is_some())
                    {
                        t.slots += 1;
                    }
                    t.dtors |= has_pending_dtor(d);
                }
                Handle::Arr(_) => t.count += 1,
                Handle::Ref(_) => t.refs += 1,
            }
            t.count += g.leaves_of(i);
        }
        t.slots += t.count;
        t
    }

    /// Takes the marks back: destructors run first.
    #[cold]
    fn unmark(g: &Graph) {
        for o in (0..g.len()).filter_map(|i| g.obj(i)) {
            let flags = &object::data(&o).flags;
            flags.set(flags.get() & !oflags::GC_GARBAGE);
        }
    }
}

/// What the destructor phase of a pass needs, and leaves to the re-run.
#[derive(Default)]
struct Destructors {
    /// By node: removed from this pass (empty without destructors).
    removed: Vec<bool>,
    /// How many of those are counted in the pass's result.
    count: i64,
    /// The objects to destruct, in buffer order.
    objects: Vec<php_runtime::ObjWeak>,
    /// Slots taken for garbage that is no root (`gc_add_garbage`).
    placeholders: Vec<u32>,
}

impl Destructors {
    /// `white` are the garbage roots by slot and `added` what
    /// `gc_collect_white` appends to them: objects with destructors stay
    /// buffered as roots of the re-run (`GC_DTOR_GARBAGE`), the rest only
    /// holds its slot.
    fn prepare(g: &Graph, white: &White, added: &[u32]) -> Destructors {
        // Nodes and leaf arrays.
        let n = g.ids();
        let mut in_d: Vec<bool> = (0..g.len()).map(|i| dtor_first(g, i)).collect();
        in_d.resize(n, false);
        let mut d = Destructors {
            removed: vec![false; n],
            ..Destructors::default()
        };
        let mut slot_of = vec![0; n];
        for (slot, x) in (1..).zip(white.nodes()) {
            slot_of[x as usize] = slot;
        }
        for &x in added {
            let xi = x as usize;
            slot_of[xi] = match g.obj(xi) {
                // SAFETY: only the VM's own objects are nodes.
                Some(o) if in_d[xi] => unsafe { ref_roots::add_object(&o) },
                _ => {
                    let i = ref_roots::add_garbage();
                    d.placeholders.push(i);
                    i
                }
            };
        }
        // `gc_remove_nested_data_from_buffer`, for each destructor object
        // in buffer order: data reachable from it may be resurrected by it;
        // it is left for the re-run. The destructors are called in the same
        // (buffer) order.
        let mut nested: Vec<u32> = Vec::new();
        for x in white.nodes().chain(added.iter().copied()) {
            if !in_d[x as usize] {
                continue;
            }
            d.count += remove_nested(g, x, &in_d, &mut d.removed, &mut nested);
            if let Some(o) = g.obj(x as usize) {
                d.objects.push(o.downgrade());
            }
        }
        // `GC_REMOVE_FROM_BUFFER` of the nested data, in removal order:
        // roots released by the destructors reuse these slots first.
        for &x in &nested {
            let xi = x as usize;
            if !in_d[xi] {
                ref_roots::release_slot(std::mem::take(&mut slot_of[xi]));
            }
        }
        d
    }

    /// Whether node `i` is left for the re-run.
    #[inline]
    fn removed(&self, i: usize) -> bool {
        self.removed.get(i).copied().unwrap_or(false)
    }
}

/// A list of the free phase, which grows with the garbage: php-src has it in
/// the root buffer, allocated outside the Zend heap (`pemalloc`), so it does
/// not show in `memory_get_usage()`.
struct Uncounted<T>(Vec<T>);

impl<T> Uncounted<T> {
    /// An empty list with room for `n` entries, all it will get.
    fn with_capacity(n: usize) -> Self {
        Uncounted(php_memlimit::persistent(|| Vec::with_capacity(n)))
    }
}

impl<T> Drop for Uncounted<T> {
    fn drop(&mut self) {
        // The entries go first, as ordinary memory.
        self.0.clear();
        let list = std::mem::take(&mut self.0);
        php_memlimit::persistent(|| drop(list));
    }
}

/// What [`scan`] leaves to the later phases of a pass that found garbage.
struct Found {
    /// The zombies of the previous pass and the registered self-containing
    /// arrays: the pass may have their last handles.
    held: (Vec<Value>, Vec<ZArray>),
    /// Some destructor has to run first.
    dtors: bool,
    /// What the destructor phase needs.
    first: Destructors,
    /// The pass's result.
    count: i64,
    /// The garbage roots are in the first slots of the buffer, so many (0
    /// if destructors run first: `order` has them then).
    roots: u32,
    /// The garbage objects, in the buffer's order (the roots in slot order,
    /// then what `gc_collect_white` added), held weakly: the free phase
    /// destroys them in that order, and one whose last holder is destroyed
    /// before its turn is freed there and then (`zend_objects_store_del`
    /// inside the holder's `free_obj`).
    order: Uncounted<php_runtime::ObjWeak>,
    /// Handles of the garbage references, and of the garbage arrays that
    /// contain themselves, in node order.
    to_free: Uncounted<Owned>,
}

/// The mark, scan and collect phases of a pass, with the zombies `extra` of
/// the previous one: whether there was anything to look at, and what is to
/// be freed, if anything is. Nothing is released here.
#[allow(clippy::too_many_lines)] // the phases of zend_gc_collect_cycles
fn scan(extra: Vec<Value>) -> (bool, Option<Found>) {
    // `gc_mark_roots`: the buffer is compacted, then walked in slot order.
    // The roots stay buffered during the pass.
    ref_roots::drop_dead();
    ref_roots::compact(&mut |_, _| {});
    let roots = ref_roots::listed();
    let self_arrays = with_state(take_self_arrays).unwrap_or_default();
    let had_roots = roots != 0 || !extra.is_empty();
    // `GC_G(gc_runs)++` as a pass with roots starts: a destructor it calls
    // sees the run counted in `gc_status()`.
    if had_roots {
        with_state(|s| s.runs += 1);
    }
    let held = Held { extra, self_arrays };
    let (mut g, self_nodes) = held.graph();
    let garbage = g.analyze();
    // `GC_G(visited)`: the nodes `gc_mark_grey` reached in this pass.
    with_state(|s| s.visited = g.visited());
    let white = if garbage == g.len() {
        // Every root is, and has its place.
        White {
            len: roots,
            from: None,
        }
    } else {
        White::collect(&g)
    };
    if garbage == 0 {
        drop(g);
        drop(held);
        return (had_roots, None);
    }
    let tally = Tally::of(&g, roots as usize);
    with_state(|s| super::grow_buffer_to(s, super::FIRST_ROOT + tally.slots));
    // What the garbage roots reach, unless their objects are all there are.
    let objects = || white.nodes().filter(|&x| g.obj(x as usize).is_some());
    let added = if tally.dtors || tally.objects > objects().count() {
        g.white_order(white.nodes(), tally.dtors)
    } else {
        Vec::new()
    };
    let (first, roots) = if tally.dtors {
        Tally::unmark(&g);
        (Destructors::prepare(&g, &white, &added), 0)
    } else {
        (Destructors::default(), white.len)
    };
    let alone = if tally.refs == 0 {
        Vec::new()
    } else {
        g.without_objects()
    };
    // What is left to do needs the nodes alone, and less room than this.
    g.drop_edges();
    let mut order = Uncounted::with_capacity((white.len - roots) as usize + added.len());
    order.0.extend(
        white
            .nodes()
            .skip(roots as usize)
            .chain(added.iter().copied())
            .filter(|&x| !first.removed(x as usize))
            .filter_map(|x| g.obj(x as usize).map(|o| o.downgrade())),
    );
    drop(added);
    drop(white);
    // Garbage arrays that contain themselves are emptied in the free phase
    // (nothing else breaks a cycle of arrays alone).
    let self_garbage: HashSet<usize> = self_nodes
        .iter()
        .map(|&x| x as usize)
        .filter(|&x| !g.live(x) && !first.removed(x))
        .collect();
    // Handles of the references and of those arrays, before the handles the
    // pass held are released and before a destructor runs (nothing here can
    // reach a zero count: every garbage node is still held by its cycle).
    let room = alone.iter().filter(|&&a| a).count() + self_garbage.len();
    let mut to_free = Uncounted::with_capacity(room);
    if room != 0 {
        let keep = |i, h: &Handle| match h {
            Handle::Ref(_) => alone[i] && !first.removed(i),
            // An array is freed by its last holder, as it is outside the
            // collector, and so is a reference; only what contains itself
            // without an object between needs the collector to empty it.
            Handle::Arr(_) => self_garbage.contains(&i),
            Handle::Obj(_) => false,
        };
        g.own(keep, &mut to_free.0);
    }
    drop(g);
    let found = Found {
        held: (held.extra, held.self_arrays),
        dtors: tally.dtors,
        count: i64::try_from(tally.count).unwrap_or(0) - first.count,
        first,
        roots,
        order,
        to_free,
    };
    (had_roots, Some(found))
}

impl Vm {
    /// Runs a collection; returns the number of freed objects and arrays.
    pub(super) fn gc_run(&mut self) -> VmResult<i64> {
        let start = Instant::now();
        let starts = with_state(|s| {
            let starts = !s.active && !s.protected;
            s.active |= starts;
            starts
        });
        if starts != Some(true) {
            return Ok(0);
        }
        let guard = ActiveGuard;
        let mut extra: Vec<Value> = Vec::new();
        let mut total = 0;
        let mut err: Option<Throw> = None;
        let mut rerun = false;
        self.live_temporaries(&mut |t| match t {
            LiveTemp::Value(v) => super::unroot_live_value(v),
            LiveTemp::Object(o) => super::unroot_live_obj(o),
            LiveTemp::Array(a) => ref_roots::unroot_array(a),
            LiveTemp::Reference(_) => {}
        });
        loop {
            let pass = self.gc_pass(std::mem::take(&mut extra), &mut err);
            let pass = match pass {
                Ok(p) => p,
                Err(e) => {
                    drop(guard);
                    with_state(|s| s.collector_time += start.elapsed());
                    return Err(e);
                }
            };
            total += pass.count;
            with_state(|s| {
                // (Not the second pass after destructors when the first freed
                // every object that had one.)
                if pass.ran && !pass.counted {
                    s.runs += 1;
                }
                s.collected += u64::try_from(pass.count).unwrap_or(0);
            });
            if !pass.had_dtors || rerun {
                // No third pass: zombies are released (their destructor
                // has run, so this simply frees them).
                drop(pass.zombies);
                break;
            }
            // Objects with destructors were removed from this pass: run
            // again right away to free them (once). They stayed in the
            // root buffer (`GC_DTOR_GARBAGE` becomes a root again); the
            // zombies are handed over strongly.
            rerun = true;
            extra.extend(pass.zombies.into_iter().map(Value::Object));
        }
        // `zend_gc_check_root_tmpvars` with `gc_active` still set: the
        // live temporaries buffered again cannot make a run due before the
        // threshold is adjusted for this one.
        self.live_temporaries(&mut |t| match t {
            LiveTemp::Value(v) => super::root_live_value(v),
            LiveTemp::Object(o) => super::root_live_obj(o),
            LiveTemp::Array(a) => super::root_live_array(a),
            LiveTemp::Reference(r) => ref_roots::check_possible_root(r),
        });
        drop(guard);
        with_state(|s| s.collector_time += start.elapsed());
        // Values released by freeing (e.g. `WeakMap` entries) may have
        // queued destructors of ordinary objects.
        let r = self.run_pending_destructors();
        match err {
            Some(e) => Err(e),
            None => r.map(|()| total),
        }
    }

    /// Calls `f` for what the running frames' temporaries and `foreach` loops
    /// hold: it leaves the root buffer before a run
    /// (`zend_gc_remove_root_tmpvars`) and is rooted again after it
    /// (`zend_gc_check_root_tmpvars`, see [`super::root_live_value`]).
    fn live_temporaries(&self, f: &mut dyn FnMut(LiveTemp)) {
        use crate::vm::ForeachIter;
        crate::zend_execute::zend_gc_root_tmpvars(self, &mut |v| f(LiveTemp::Value(v)));
        for frame in &self.frames {
            for v in frame.slots.tmps() {
                f(LiveTemp::Value(v));
            }
            for it in frame.iters().iter().flatten() {
                match it {
                    ForeachIter::ArrayRef { r, .. } => f(LiveTemp::Reference(r)),
                    ForeachIter::Props { subject, .. } => f(LiveTemp::Value(subject)),
                    ForeachIter::Iterator { obj, .. } | ForeachIter::Generator { obj, .. } => {
                        f(LiveTemp::Object(obj));
                    }
                    ForeachIter::PropsTable(walk) | ForeachIter::PropsSlots(walk) => {
                        f(LiveTemp::Object(&walk.obj));
                    }
                    ForeachIter::Array { arr, .. } => f(LiveTemp::Array(arr)),
                    ForeachIter::Native(..) | ForeachIter::Empty => {}
                }
            }
        }
    }

    /// One mark/scan/collect pass (`rerun_gc:` of `zend_gc_collect_cycles`)
    /// over the root buffer in slot order. Destructor exceptions are
    /// accumulated in `err` (chained like `zend_objects_destroy_object`);
    /// other unwinds abort the pass.
    #[allow(clippy::too_many_lines)] // the phases of zend_gc_collect_cycles
    fn gc_pass(&mut self, extra: Vec<Value>, err: &mut Option<Throw>) -> VmResult<PassResult> {
        let quiet = Quiet::new();
        // The graph is the collector's own bookkeeping, which php-src keeps
        // in the nodes' headers: built and freed outside the memory limit
        // and the peak (`php_memlimit::scratch`).
        let (had_roots, found) = php_memlimit::scratch(|| scan(extra));
        let mut res = PassResult {
            ran: had_roots || found.is_some(),
            counted: had_roots,
            ..PassResult::default()
        };
        let Some(Found {
            held,
            dtors,
            first,
            count,
            roots,
            mut order,
            to_free,
        }) = found
        else {
            return Ok(res);
        };
        res.had_dtors = dtors;
        drop(held);
        drop(quiet);

        // Destructor phase.
        if !first.objects.is_empty() {
            let t = Instant::now();
            let r = self.gc_call_destructors(&first.objects, err, &mut res.zombies);
            with_state(|s| s.dtor_time += t.elapsed());
            r?;
        }

        // Free phase: break the cycles, then let `Rc` free the nodes (a
        // freed root leaves the buffer: `GC_REMOVE_FROM_BUFFER`). What lives on
        // becomes a root as it does anywhere else.
        let t = Instant::now();
        let mut trash: Vec<Value> = Vec::new();
        // "Destroying zvals": each garbage object still there, in buffer
        // order, under a count of the collector's (`GC_ADDREF` around
        // `free_obj`): what it holds is released in `free_obj`'s order,
        // which frees every object that was its last holder's, then its
        // handle goes on the free list (`ZEND_OBJECTS_STORE_ADD_TO_FREE_LIST`),
        // whoever still points at the emptied object.
        for slot in 1..=roots {
            // (A slot whose object was freed may have another root by now.)
            if let Some(o) = garbage_in_slot(slot) {
                clear_object(object::data(&o), &mut trash);
                object::gc_retire(&o);
            }
        }
        for w in order.0.drain(..) {
            if let Some(o) = w.upgrade() {
                // (The block goes with the object's last handle then.)
                drop(w);
                clear_object(object::data(&o), &mut trash);
                object::gc_retire(&o);
            }
        }
        drop(order);
        for v in &to_free.0 {
            match v.handle() {
                Handle::Ref(r) => {
                    if let Some(mut v) = r.try_borrow_mut() {
                        trash.push(std::mem::take(&mut *v));
                    }
                }
                Handle::Arr(a) => {
                    // SAFETY: the analysis found every handle of this table
                    // owned by garbage (nothing outside the collector can
                    // reach it), and no PHP code runs in this phase: the
                    // nodes, `trash` and `states` hold handles only, no
                    // borrow into the table.
                    let t = unsafe { a.gc_take_contents() };
                    trash.push(Value::Array(php_runtime::ZArray::from_table(t)));
                }
                Handle::Obj(_) => {}
            }
            // Released in batches (bounded memory on large heaps):
            // `to_free` still holds every node being freed, so this only
            // releases values outside it; graphs below the batch size keep
            // the single release after the loop (and its free order).
            if trash.len() >= TRASH_BATCH {
                drop(std::mem::take(&mut trash));
            }
        }
        drop(to_free);
        drop(trash);
        // The garbage slots are released and the buffer compacted (the
        // destructor objects and the roots buffered meanwhile move into
        // the holes): the re-run's order.
        for &i in &first.placeholders {
            ref_roots::release_garbage(i);
        }
        ref_roots::compact(&mut |_, _| {});
        with_state(|s| s.free_time += t.elapsed());
        res.count = count.max(0);
        Ok(res)
    }

    /// Calls the destructors of garbage objects in buffer order
    /// (`gc_call_destructors`), skipping objects freed or destructed in the
    /// meantime. Inside a fiber they run in a dedicated fiber
    /// (`gc_call_destructors_in_fiber`).
    fn gc_call_destructors(
        &mut self,
        dtors: &[php_runtime::ObjWeak],
        err: &mut Option<Throw>,
        zombies: &mut Vec<Obj>,
    ) -> VmResult<()> {
        if !self.fibers.is_empty() {
            return self.gc_call_destructors_in_fiber(dtors, err, zombies);
        }
        for w in dtors {
            if let Some(z) = self.gc_destruct_one(w, err)? {
                zombies.push(z);
            }
        }
        Ok(())
    }

    /// Runs one garbage object's destructor. Exceptions are chained into
    /// `err` (`zend_objects_destroy_object`); returns the object if only the
    /// collector holds it afterwards (`GC_DELREF` to zero without freeing:
    /// the re-run frees it).
    pub(super) fn gc_destruct_one(
        &mut self,
        w: &php_runtime::ObjWeak,
        err: &mut Option<Throw>,
    ) -> VmResult<Option<Obj>> {
        let Some(rc) = w.upgrade() else {
            return Ok(None);
        };
        let o = rc;
        let d = object::data(&o);
        if d.flags.get() & oflags::DESTRUCTED != 0 {
            return Ok(None);
        }
        d.flags.set(d.flags.get() | oflags::DESTRUCTED);
        let r = self
            .call_destructor(&o)
            .and_then(|()| self.run_pending_destructors());
        if let Err(e) = r {
            match e {
                Throw::Exception(new) => {
                    if let Some(Throw::Exception(old)) = err.take() {
                        crate::exceptions::chain_previous(&new, &old);
                    }
                    *err = Some(Throw::Exception(new));
                }
                other => return Err(other),
            }
        }
        Ok((o.refcount() == 1).then_some(o))
    }
}

/// The object in slot `i` of the buffer, if the running collection found it
/// to be garbage ([`oflags::GC_GARBAGE`]).
fn garbage_in_slot(i: u32) -> Option<Obj> {
    let Root::Object(o) = ref_roots::root(i)? else {
        return None;
    };
    let garbage = object::data(&o).flags.get() & oflags::GC_GARBAGE != 0;
    garbage.then(|| Obj::clone(&o))
}

/// `free_obj` for a garbage object: releases its properties and traversed
/// native state and drops the `WeakMap` entries keyed by it (which may hold
/// the object itself). All of it is taken out before any of it is released
/// (`trash`, empty before and after, is the room for the values).
fn clear_object(d: &ObjectData, trash: &mut Vec<Value>) {
    /// What needs more than the release of the declared slots.
    const MORE: u32 =
        oflags::INLINE_NATIVE | oflags::TAIL_STATE | oflags::EXTRA | oflags::WEAKLY_REF;
    if d.flags.get() & MORE == 0 && d.dynamic.try_borrow().is_ok_and(|t| t.is_none()) {
        // Mostly one slot holds something: only others need the room.
        let mut first = None;
        if let Ok(mut slots) = d.slots.try_borrow_mut() {
            for v in slots.iter_mut().filter(|v| v.is_refcounted()) {
                if first.is_none() {
                    first = v.take();
                } else {
                    trash.extend(v.take());
                }
            }
        }
        if let Some(v) = first {
            v.release();
        }
        for v in trash.drain(..) {
            v.release();
        }
        return;
    }
    // `zend_object_std_dtor`: the dynamic property table, then the
    // declared slots in order. What owns nothing can stay: nobody reads
    // the object any more.
    if let Ok(mut dynamic) = d.dynamic.try_borrow_mut() {
        if let Some(t) = dynamic.take() {
            trash.push(Value::Array(t));
        }
    }
    if let Ok(mut slots) = d.slots.try_borrow_mut() {
        for v in slots.iter_mut().filter(|v| v.is_refcounted()) {
            trash.extend(v.take());
        }
    }
    let mut state: Option<Box<dyn Any>> = d.state_cell().and_then(|cell| {
        let mut state = cell.try_borrow_mut().ok()?;
        state.take_if(|s| is_traversed(&**s))
    });
    object::clear_inline_native(d, &mut || {
        if d.flags.get() & oflags::WEAKLY_REF != 0 {
            crate::weakref::object_freed(d.handle.get());
        }
        for v in trash.drain(..) {
            v.release();
        }
        drop(state.take());
    });
}

/// `gc_remove_nested_data_from_buffer`: removes the garbage reachable from
/// destructor object `start` from this pass (stopping at other destructor
/// objects and at data already removed); returns how many counted nodes
/// were removed (`start` included). The removed nodes are appended to
/// `out` in php-src's visiting order (the first child is visited next,
/// the others are stacked).
fn remove_nested(
    g: &Graph,
    start: u32,
    in_d: &[bool],
    removed: &mut [bool],
    out: &mut Vec<u32>,
) -> i64 {
    let mut count = 0;
    let mut stack: Vec<u32> = Vec::new();
    let mut x = start;
    loop {
        let xi = x as usize;
        if !removed[xi] && !g.live(xi) && (x == start || !in_d[xi]) {
            removed[xi] = true;
            if g.counted(xi) {
                count += 1;
            }
            out.push(x);
            let mut children = g.children(x);
            if let Some(first) = children.next() {
                stack.extend(children);
                x = first;
                continue;
            }
        }
        match stack.pop() {
            Some(c) => x = c,
            None => break,
        }
    }
    count
}
