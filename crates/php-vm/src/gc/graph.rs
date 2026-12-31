// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The candidate subgraph and its analysis: php-src's `gc_mark_roots`
//! (trial deletion), `gc_scan_roots` (scan black/white) and
//! `gc_collect_roots` (collect white), restated over `Rc` counts.
//!
//! The graph owns no handle of its nodes (see [`Node`]): building and
//! analysing it changes no count, which php-src's in-place marking does
//! not either. The handles the pass itself holds while the graph is built
//! (the roots it took from the buffers) are counted with the edges
//! ([`Graph::held`]). Edges are recorded with multiplicity while each
//! node's contents are enumerated (each owned handle once), giving
//! `internal`: the references coming from candidate nodes and from the
//! pass. `external = strong - internal > 0` makes a node live; liveness
//! then propagates along edges.

use super::traverse::{traverse, GcVisitor};
use crate::object::{self, oflags, ObjectData};
use php_runtime::ref_roots::{Root, GC_NODE};
use php_runtime::Kind;
use php_runtime::{Obj, ObjWeak, PhpRef, Value, ZArray};
use rustc_hash::FxHashMap;
use std::mem::ManuallyDrop;
use std::ptr::NonNull;

/// No node.
pub(super) const NONE: u32 = u32::MAX;
/// Tags an edge to a leaf array that has no node (see [`Graph::leaves`]):
/// the edge holds `LEAF | k` for the `k`-th leaf array reached. No node
/// has an index this large (leaves are elided only while that holds).
const LEAF: u32 = 1 << 31;

/// A candidate node: the address of its block, the kind of the block in
/// the two low bits (blocks are aligned to four bytes at least).
///
/// It is a handle the graph does not own: it never changes the count (no
/// clone when a node is made, no release when the graph is dropped). A
/// graph of them is valid while nothing can release a value: a pass builds
/// and analyses it without running PHP code (traversals may not mutate,
/// see [`super::GcTraverse`]), so every node stays held by what held it
/// when it was found, and the pass takes handles of its own of the garbage
/// nodes before it drops the graph and runs a destructor.
#[derive(Clone, Copy)]
struct Node(NonNull<()>);

/// [`Node`]'s kinds.
const OBJ: usize = 0;
const ARR: usize = 1;
const REF: usize = 2;
const KIND: usize = 3;

/// A node's block, by its kind.
pub(super) enum Handle {
    /// An object.
    Obj(ManuallyDrop<Obj>),
    /// An array table.
    Arr(ManuallyDrop<ZArray>),
    /// A PHP reference.
    Ref(ManuallyDrop<PhpRef>),
}

impl Node {
    /// The node of the block `p` of the kind `kind`.
    #[inline]
    fn new(p: NonNull<()>, kind: usize) -> Node {
        Node(p.map_addr(|a| a | kind))
    }

    /// The node's block, to be read while the graph is valid.
    #[inline]
    fn handle(self) -> Handle {
        let kind = self.0.addr().get() & KIND;
        // SAFETY: the address without its kind is that of the block the
        // node was made of (`Obj::as_raw` and the like), so not null, and a
        // handle of that kind is this one pointer (`repr(transparent)`).
        // The copy is never dropped (`ManuallyDrop`), so the count it does
        // not hold is never released, and it is used only while the block
        // is alive (the type's contract).
        unsafe {
            let p = self.0.as_ptr().map_addr(|a| a & !KIND);
            let p = NonNull::new_unchecked(p);
            // (`Node::new` was given one of the three.)
            std::hint::assert_unchecked(kind <= REF);
            match kind {
                OBJ => Handle::Obj(std::mem::transmute::<NonNull<()>, ManuallyDrop<Obj>>(p)),
                ARR => Handle::Arr(std::mem::transmute::<NonNull<()>, ManuallyDrop<ZArray>>(p)),
                _ => Handle::Ref(std::mem::transmute::<NonNull<()>, ManuallyDrop<PhpRef>>(p)),
            }
        }
    }

    /// Whether this is an object.
    #[inline]
    fn is_obj(self) -> bool {
        self.0.addr().get() & KIND == OBJ
    }

    /// Whether this is a reference.
    #[inline]
    fn is_ref(self) -> bool {
        self.0.addr().get() & KIND == REF
    }
}

/// [`Entry::mark`]: must be considered live whatever the counts say
/// (contents could not be enumerated).
const PINNED: u32 = 2;
/// [`Entry::mark`] of garbage, once the graph is analysed: visited by
/// [`Graph::white_order`].
const SEEN: u32 = 1;
/// [`Entry::mark`] of garbage, once the graph is analysed: a root in the
/// buffer (a pinned node is live).
const ROOT: u32 = PINNED;
/// [`Entry::mark`]: scanned black.
const LIVE: u32 = 4;
/// [`Entry::mark`]: one reference; the count of them is the mark word above
/// the three flags.
const EDGE: u32 = 8;
/// A node with this many references is not counted down, but live (that many
/// handles are 2 GB).
const MANY: u32 = 1 << 28;

/// A node with what the analysis keeps of it: two words.
struct Entry {
    node: Node,
    /// `PINNED`, `LIVE`, and above them, in units of `EDGE`, the node's
    /// references less those found from candidate nodes and from the pass
    /// (`GC_REFCOUNT` as `gc_mark_grey` counts it down). An edge may be
    /// found before the node is expanded, which adds its references: the
    /// count wraps. Once the graph is built the references from outside are
    /// left, so 0 is a node that nothing keeps, unless a live node is found
    /// to hold it.
    mark: u32,
    /// Where the node's children begin in `edges`: they end where the next
    /// node's begin (nodes are expanded in order).
    start: u32,
}

/// A `WeakMap` entry: `value` is reachable only while both the map and
/// the key are (`GC_FROM_WEAKMAP` / `GC_FROM_WEAKMAP_KEY`).
struct CondEdge {
    map: u32,
    /// The key object's handle, if it is alive (resolved to a node by
    /// `analyze`).
    key_handle: Option<u32>,
    key: u32,
    value: u32,
}

/// The candidate subgraph: 16 bytes a node, one word an edge.
#[derive(Default)]
pub(super) struct Graph {
    nodes: Vec<Entry>,
    edges: Vec<u32>,
    /// The number + 1 of the object node with each handle (0: not in the
    /// graph). Handles are dense and cannot be reused while the graph is
    /// used; this costs 4 bytes a handle of the part of the store that the
    /// graph reaches (zeroed memory takes no page before it is written).
    obj_index: Vec<u32>,
    /// The array and reference nodes whose number is in their block's
    /// `GC_INFO` ([`GC_NODE`]), which is cleared with the graph: those with
    /// more than one handle, one load per edge to them.
    numbered: Vec<u32>,
    /// The other ones by address: arrays that are roots, but came late for this
    /// run, whose `GC_INFO` says so.
    index: FxHashMap<usize, u32>,
    /// The first so many nodes are the roots: the one in slot `i` of the
    /// buffer is node `i - 1`, which its `GC_INFO` says.
    roots: u32,
    cond: Vec<CondEdge>,
    /// `(node, value)` of each [`CondEdge`], under its map and under its
    /// key, sorted by the node, once the graph is analysed.
    cond_values: Vec<(u32, u32)>,
    /// Leaf arrays reached: an array with one handle whose elements are
    /// all scalars and strings, found among a node's contents. It has no
    /// edge and that node is its only holder, so it is live exactly when
    /// the node is and garbage exactly when the node is: it gets no node,
    /// only an edge tagged [`LEAF`] in the holder's list. It is counted in
    /// [`Graph::visited`] and, when the holder is garbage, in
    /// [`Graph::leaves_of`]; the destructor phase sees it as the node
    /// `len() + k` ([`Graph::ids`], [`Graph::children`]), with no
    /// children, never live, counted, and no object.
    leaves: usize,
    /// The shared empty array (`zend_empty_array`, the only immutable one:
    /// [`ZArray::GC_IMMUTABLE`]) was reached. It is always live and
    /// holds nothing, so it gets no node and no edge, and is counted in
    /// [`Graph::visited`] once, as the one node it was: the default `[]` of
    /// every array property and parameter, so most of the shared arrays a
    /// pass meets.
    immutable_seen: bool,
}

/// A handle of a node's block of its own (one word, where a `Value` is
/// two).
pub(super) struct Owned(Node);

impl Owned {
    fn new(n: Node) -> Owned {
        match n.handle() {
            Handle::Obj(o) => std::mem::forget(Obj::clone(&o)),
            Handle::Arr(a) => std::mem::forget(ZArray::clone(&a)),
            Handle::Ref(r) => std::mem::forget(PhpRef::clone(&r)),
        }
        Owned(n)
    }

    /// The block, by its kind.
    #[inline]
    pub fn handle(&self) -> Handle {
        self.0.handle()
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // The count taken in `new`.
        match self.0.handle() {
            Handle::Obj(o) => drop(ManuallyDrop::into_inner(o)),
            Handle::Arr(a) => drop(ManuallyDrop::into_inner(a)),
            Handle::Ref(r) => drop(ManuallyDrop::into_inner(r)),
        }
    }
}

impl Drop for Graph {
    /// The graph goes before anything it is made of does.
    fn drop(&mut self) {
        self.clear_numbers();
    }
}

impl Graph {
    /// Gives the nodes' `GC_INFO` back.
    fn clear_numbers(&mut self) {
        for i in std::mem::take(&mut self.numbered) {
            match self.nodes[i as usize].node.handle() {
                Handle::Arr(a) => a.set_gc_info(0),
                Handle::Ref(r) => r.set_gc_info(0),
                Handle::Obj(_) => {}
            }
        }
    }
}

impl Graph {
    /// The empty graph of a pass over a store of `objects` handles that
    /// starts from `others` references and arrays. It has room for about as
    /// many nodes as those may lead to: a vector that grows is copied, pages
    /// that stay untouched cost nothing.
    pub fn new(objects: usize, others: usize) -> Graph {
        let room = objects + objects / 8 + 2 * others;
        let mut g = Graph::default();
        g.nodes.reserve_exact(room);
        g.edges.reserve_exact(2 * room);
        g.obj_index = vec![0; objects + 1];
        g
    }

    /// The number of nodes.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// `GC_G(visited)`: the nodes php-src reaches, leaf arrays included.
    pub fn visited(&self) -> usize {
        self.nodes.len() + self.leaves + usize::from(self.immutable_seen)
    }

    /// The number of node ids: the nodes, then the leaf arrays (see
    /// [`Graph::leaves`]).
    pub fn ids(&self) -> usize {
        self.nodes.len() + self.leaves
    }

    /// The block of node `i`.
    #[inline]
    pub fn handle(&self, i: usize) -> Handle {
        self.nodes[i].node.handle()
    }

    /// The object of node `i`, if it is one (a leaf array's id is none).
    #[inline]
    pub fn obj(&self, i: usize) -> Option<ManuallyDrop<Obj>> {
        match self.nodes.get(i)?.node.handle() {
            Handle::Obj(o) => Some(o),
            _ => None,
        }
    }

    /// Whether php-src counts node or leaf `i` in `gc_collect_cycles()`'s
    /// result (objects and arrays; "don't count references for
    /// compatibility"; a leaf array is counted).
    #[inline]
    pub fn counted(&self, i: usize) -> bool {
        self.nodes.get(i).is_none_or(|e| !e.node.is_ref())
    }

    /// The edges of node `i` (none once they are dropped).
    #[inline]
    fn edges_of(&self, i: usize) -> &[u32] {
        let range = edge_range(&self.nodes, self.edges.len(), i);
        self.edges.get(range).unwrap_or_default()
    }

    /// The leaf arrays node `i` holds (none once the edges are dropped).
    #[inline]
    pub fn leaves_of(&self, i: usize) -> usize {
        if self.leaves == 0 {
            return 0;
        }
        self.edges_of(i).iter().filter(|&&t| t & LEAF != 0).count()
    }

    /// Adds a candidate root, a handle the pass holds while the graph is
    /// used; its node (none for a value that holds nothing collectable).
    /// The handle is counted like an edge, so that only the program's others
    /// are external.
    pub fn add_root(&mut self, v: &Value) -> Option<u32> {
        self.reach(v)
    }

    /// Adds what is in the root buffer, which has no unused slot, to the empty
    /// graph: the root in slot `i` is node `i - 1`. The buffer counts none of
    /// them and the pass takes no handle, so all their references are the
    /// program's.
    pub fn add_listed_roots(&mut self) {
        php_runtime::ref_roots::for_each(&mut |root| {
            match root {
                Root::Object(o) => {
                    // SAFETY: only the VM's own objects are buffered.
                    let h = unsafe { object::data_unchecked(&o) }.handle.get();
                    self.push_obj(o.as_raw(), h, 0);
                }
                Root::Array(a) => {
                    self.push_node(Node::new(a.as_raw(), ARR), 0);
                }
            }
            self.roots += 1;
        });
    }

    /// The node of the array whose `GC_INFO` is `info`, if it is in the root
    /// buffer (as it was when the graph was begun).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a test, for every array reached
    fn root_node(&self, info: u32) -> Option<u32> {
        // (0 is past every root here.)
        let i = info.wrapping_sub(1);
        (i < self.roots).then_some(i)
    }

    /// [`Graph::add_root`] of an array handle the pass holds.
    pub fn add_root_arr(&mut self, a: &ZArray) -> u32 {
        // (A registered self-containing array is never the empty one.)
        self.reach_arr_node(a)
    }

    /// Adds the node of the object at `p`, whose handle is `h`, reached by
    /// `edges` (in units of `EDGE`), and indexes it.
    #[inline]
    fn push_obj(&mut self, p: NonNull<()>, h: u32, edges: u32) -> u32 {
        let i = self.push_node(Node::new(p, OBJ), edges);
        let h = h as usize;
        if self.obj_index.len() <= h {
            self.grow_index(h);
        }
        if let Some(e) = self.obj_index.get_mut(h) {
            *e = i + 1;
        }
        i
    }

    /// Makes room in the object index for handle `h` (past the end of the
    /// store: an object that an aborted shutdown left behind).
    #[cold]
    #[inline(never)]
    fn grow_index(&mut self, h: usize) {
        self.obj_index.resize(h + 1, 0);
    }

    /// Adds node `node`, reached by `edges` (in units of `EDGE`).
    #[inline]
    fn push_node(&mut self, node: Node, edges: u32) -> u32 {
        let i = u32::try_from(self.nodes.len()).unwrap_or(NONE - 1);
        self.nodes.push(Entry {
            node,
            mark: 0u32.wrapping_sub(edges),
            start: 0,
        });
        i
    }

    /// Node `i` is reached by `edges` more (in units of `EDGE`).
    #[inline]
    fn count(&mut self, i: u32, edges: u32) {
        if let Some(e) = self.nodes.get_mut(i as usize) {
            e.mark = e.mark.wrapping_sub(edges);
        }
    }

    /// The node a reference to a collectable value leads to (creating it);
    /// the reference is counted. `None` for scalars, strings and resources.
    fn reach(&mut self, v: &Value) -> Option<u32> {
        match v.kind() {
            Kind::Object(o) => self.reach_obj(o, EDGE),
            Kind::Array(a) => self.reach_arr(a),
            Kind::Reference(r) => Some(self.reach_ref(r)),
            _ => None,
        }
    }

    /// The node of an object, reached by `edges` (in units of `EDGE`).
    #[inline]
    fn reach_obj(&mut self, o: &Obj, edges: u32) -> Option<u32> {
        // Objects of other `PhpObject` implementations hold nothing the
        // collector knows about: leaves.
        let h = o.downcast_ref::<ObjectData>()?.handle.get();
        match self.obj_index.get(h as usize) {
            Some(&i) if i != 0 => {
                self.count(i - 1, edges);
                Some(i - 1)
            }
            _ => Some(self.push_obj(o.as_raw(), h, edges)),
        }
    }

    /// The node of an array table. A table with one handle (the array a
    /// property or an element holds for itself: most of a heap's arrays)
    /// is reached through that handle and no other, so it is neither
    /// looked up nor numbered, unless it is a root: the node is made at once.
    /// (The graph holds no handle, and nothing makes one while it is built.)
    /// `None` for the immutable empty array.
    #[inline]
    fn reach_arr(&mut self, a: &ZArray) -> Option<u32> {
        if a.gc_root_mark() == ZArray::GC_IMMUTABLE {
            // No node (see `immutable_seen`).
            self.immutable_seen = true;
            return None;
        }
        Some(self.reach_arr_node(a))
    }

    /// [`Graph::reach_arr`] of an array that is not the immutable one.
    #[inline]
    fn reach_arr_node(&mut self, a: &ZArray) -> u32 {
        let info = a.gc_root_mark();
        if let Some(i) = self.root_node(info) {
            self.count(i, EDGE);
            return i;
        }
        let n = Node::new(a.as_raw(), ARR);
        if a.refcount() == 1 {
            return self.push_node(n, EDGE);
        }
        self.numbered_node(info, a.addr())
            .unwrap_or_else(|| self.push_shared(n, info, a.addr()))
    }

    /// The node of a reference; one with a single handle is not numbered
    /// ([`Graph::reach_arr`]).
    #[inline]
    fn reach_ref(&mut self, r: &PhpRef) -> u32 {
        let n = Node::new(r.as_raw(), REF);
        if r.refcount() == 1 {
            return self.push_node(n, EDGE);
        }
        let info = r.gc_mark();
        self.numbered_node(info, r.addr())
            .unwrap_or_else(|| self.push_shared(n, info, r.addr()))
    }

    /// An edge to an object from the node being expanded.
    #[inline]
    pub(super) fn edge_obj(&mut self, o: &Obj) {
        if let Some(t) = self.reach_obj(o, EDGE) {
            self.edges.push(t);
        }
    }

    /// An edge to an array.
    #[inline]
    pub(super) fn edge_arr(&mut self, a: &ZArray) {
        if let Some(t) = self.reach_arr(a) {
            self.edges.push(t);
        }
    }

    /// An edge to a reference.
    #[inline]
    pub(super) fn edge_ref(&mut self, r: &PhpRef) {
        let t = self.reach_ref(r);
        self.edges.push(t);
    }

    /// The node of the array or reference at `addr` whose `GC_INFO` is
    /// `info`, if it has one, reached once more.
    #[inline]
    fn numbered_node(&mut self, info: u32, addr: usize) -> Option<u32> {
        let i = if info & GC_NODE != 0 {
            info & !GC_NODE
        } else if info == 0 {
            return None;
        } else {
            self.index.get(&addr).copied()?
        };
        self.count(i, EDGE);
        Some(i)
    }

    /// Adds node `n`, an array or a reference at `addr` with several
    /// handles, whose `GC_INFO` is `info`: its number goes there.
    fn push_shared(&mut self, n: Node, info: u32, addr: usize) -> u32 {
        let i = self.push_node(n, EDGE);
        if info != 0 || i >= GC_NODE {
            self.index.insert(addr, i);
            return i;
        }
        match n.handle() {
            Handle::Arr(a) => a.set_gc_info(GC_NODE | i),
            Handle::Ref(r) => r.set_gc_info(GC_NODE | i),
            Handle::Obj(_) => {}
        }
        self.numbered.push(i);
        i
    }

    /// Records an edge from the node being expanded to `v`. Inline: the
    /// tag test is all a scalar or a string costs.
    #[inline(always)]
    #[allow(clippy::inline_always)] // every value of every node expanded
    pub(super) fn edge(&mut self, v: &Value) {
        if v.ty_in(
            php_runtime::tymask::ARRAY
                | php_runtime::tymask::OBJECT
                | php_runtime::tymask::REFERENCE,
        ) {
            self.edge_to(v);
        }
    }

    /// [`Graph::edge`] of an array, an object or a reference.
    fn edge_to(&mut self, v: &Value) {
        match v.kind() {
            Kind::Object(o) => self.edge_obj(o),
            Kind::Array(a) => {
                if a.refcount() == 1 && self.root_node(a.gc_root_mark()).is_none() && is_leaf(a) {
                    if let Some(k) = self.next_leaf() {
                        self.leaves += 1;
                        self.edges.push(LEAF | k);
                        return;
                    }
                }
                self.edge_arr(a);
            }
            Kind::Reference(r) => self.edge_ref(r),
            _ => {}
        }
    }

    /// The number of the next leaf array, while it and the nodes' numbers
    /// stay below the tag.
    #[inline]
    fn next_leaf(&self) -> Option<u32> {
        let fits = self.leaves.max(self.nodes.len()) < LEAF as usize;
        fits.then(|| u32::try_from(self.leaves).ok()).flatten()
    }

    /// Whether node `i` was scanned black (after [`Graph::analyze`]). A
    /// leaf array's id reads as not live: it is only reached from its
    /// holder, in walks over garbage.
    #[inline]
    pub fn live(&self, i: usize) -> bool {
        self.nodes.get(i).is_some_and(|e| e.mark & LIVE != 0)
    }

    /// Records a `WeakMap` entry of the map being expanded.
    pub(super) fn cond_edge(&mut self, map: u32, key: &ObjWeak, v: &Value) {
        if let Some(t) = self.reach(v) {
            self.cond.push(CondEdge {
                map,
                key_handle: key.upgrade().map(|o| object::data(&o).handle.get()),
                key: NONE,
                value: t,
            });
        }
    }

    /// Marks the node being expanded as live.
    pub(super) fn pin(&mut self, i: u32) {
        if let Some(e) = self.nodes.get_mut(i as usize) {
            e.mark |= PINNED;
        }
    }

    /// Enumerates the contents of every node reachable from the roots.
    pub fn build(&mut self) {
        let mut i = 0;
        while i < self.nodes.len() {
            self.expand(i);
            i += 1;
        }
    }

    /// Enumerates the contents of node `i`, whose children come next in
    /// `edges`, and counts its references. (Here and not when the node is
    /// made: a traversal may hold a handle of what it reports for a moment.)
    #[inline]
    fn expand(&mut self, i: usize) {
        // (That many edges are 64 GB of values.)
        let start = u32::try_from(self.edges.len()).unwrap_or(u32::MAX);
        let Some(e) = self.nodes.get_mut(i) else {
            return;
        };
        e.start = start;
        let node = e.node;
        let mut counted = |refcount: u32| {
            if refcount < MANY {
                e.mark = e.mark.wrapping_add(refcount * EDGE);
            } else {
                e.mark |= PINNED;
            }
        };
        match node.handle() {
            Handle::Obj(o) => {
                counted(o.refcount());
                // SAFETY: only the VM's own objects are nodes
                // (`Graph::reach_obj`, `Graph::add_listed_roots`).
                let d = unsafe { object::data_unchecked(&o) };
                self.expand_object(i, d);
            }
            Handle::Arr(a) => {
                counted(a.refcount());
                for v in a.values() {
                    self.edge(v);
                }
            }
            Handle::Ref(r) => {
                counted(r.refcount());
                match r.try_borrow() {
                    Some(v) => self.edge(&v),
                    None => self.pin(number(i)),
                }
            }
        }
    }

    #[inline]
    fn expand_object(&mut self, i: usize, d: &ObjectData) {
        /// What an object may hold beside its properties.
        const STATE: u32 =
            oflags::INLINE_NATIVE | oflags::TAIL_STATE | oflags::EXTRA | oflags::WEAKLY_REF;
        // SAFETY: recording an edge reads the values and writes the graph
        // (and the `GC_INFO` of arrays and references): it borrows no
        // object's slots and releases nothing.
        match unsafe { d.slots.peek() } {
            Some(slots) => {
                for v in slots {
                    self.edge(v);
                }
            }
            None => self.pin(number(i)),
        }
        // SAFETY: as above, of the dynamic property table.
        match unsafe { d.dynamic.try_borrow_unguarded() } {
            Ok(None) => {}
            Ok(Some(t)) => self.expand_dynamic(t),
            Err(_) => self.pin(number(i)),
        }
        if d.flags.get() & STATE != 0 {
            self.expand_state(number(i), d);
        }
    }

    /// [`Graph::expand_object`]'s part of the dynamic property table.
    #[inline(never)]
    fn expand_dynamic(&mut self, t: &ZArray) {
        if t.refcount() == 1 && self.root_node(t.gc_root_mark()).is_none() {
            // The object's own table: its values are the object's edges. (One
            // in the root buffer, as an array it was shared with left it, has
            // its node already, which this handle is counted for.)
            for v in t.values() {
                self.edge(v);
            }
        } else {
            // A table shared with arrays (`get_object_vars()`, `clone`,
            // `(object) $array`) is a node of its own, as C's `get_gc`
            // hands `zobj->properties` over: a holder outside the graph
            // keeps it, and what it holds, alive.
            self.edge_arr(t);
        }
    }

    /// [`Graph::expand_object`]'s part of what is not a property: native
    /// state, and the `WeakMap`s the object is a key of.
    #[inline(never)]
    fn expand_state(&mut self, me: u32, d: &ObjectData) {
        if !object::visit_inline_native(d, &mut |state| {
            traverse(state, &mut GcVisitor::new(self, me));
        }) {
            self.pin(me);
        }
        if let Some(cell) = d.state_cell() {
            match cell.try_borrow() {
                Ok(state) => {
                    if let Some(state) = state.as_ref() {
                        traverse(&**state, &mut GcVisitor::new(self, me));
                    }
                }
                // Native code is working on the state right now.
                Err(_) => self.pin(me),
            }
        }
        if d.flags.get() & oflags::WEAKLY_REF != 0 {
            // `zend_weakmap_get_object_key_entry_gc`: the maps holding an
            // entry keyed by this object join the graph (no edge: the key
            // holds no count of its map), and their expansion records the
            // entries, each value counted once.
            for m in crate::weakref::maps_keyed_by(d.handle.get()) {
                let _ = self.reach_obj(&m, 0);
            }
        }
    }

    /// Scan: decides which nodes are live. Returns the number of garbage
    /// nodes.
    pub fn analyze(&mut self) -> usize {
        for c in &mut self.cond {
            let node = |h| self.obj_index.get(h as usize)?.checked_sub(1);
            c.key = c.key_handle.and_then(node).unwrap_or(NONE);
        }
        // Nodes behind the sweep found live: what they hold is still to be
        // marked. A node's first holder comes before it (nodes are expanded
        // in order), so most marks go ahead, where the sweep meets them.
        let mut work: Vec<u32> = Vec::new();
        let mut live_nodes = 0;
        for i in 0..self.nodes.len() {
            let mark = &mut self.nodes[i].mark;
            // All its references are edges, and nothing pins it. (More edges
            // than references would mean that one was enumerated twice: live
            // too.)
            if *mark == 0 {
                continue;
            }
            *mark |= LIVE;
            live_nodes += 1;
            self.spread(i, i, &mut work);
            live_nodes += self.spread_all(i, &mut work);
        }
        let end = self.nodes.len();
        // A `WeakMap` value is live when both its map and its key are.
        while !self.cond.is_empty() {
            for c in &self.cond {
                let key_live = c.key == NONE || self.live(c.key as usize);
                if key_live && self.live(c.map as usize) && !self.live(c.value as usize) {
                    if let Some(e) = self.nodes.get_mut(c.value as usize) {
                        e.mark |= LIVE;
                    }
                    work.push(c.value);
                }
            }
            if work.is_empty() {
                break;
            }
            live_nodes += self.spread_all(end, &mut work);
        }
        for c in &self.cond {
            self.cond_values.push((c.map, c.value));
            if c.key != NONE && c.key != c.map {
                self.cond_values.push((c.key, c.value));
            }
        }
        // (Stable: a node's values stay in the entries' order.)
        self.cond_values.sort_by_key(|&(node, _)| node);
        self.nodes.len() - live_nodes
    }

    /// Scans black what the live node `i` holds: a node before `at` goes to
    /// `work`, the sweep comes to the others.
    #[inline]
    fn spread(&mut self, i: usize, at: usize, work: &mut Vec<u32>) {
        let range = edge_range(&self.nodes, self.edges.len(), i);
        for &t in self.edges.get(range).unwrap_or_default() {
            // (A leaf's number is past every node.)
            let Some(e) = self.nodes.get_mut(t as usize) else {
                continue;
            };
            if e.mark & LIVE == 0 {
                e.mark |= LIVE;
                if (t as usize) < at {
                    work.push(t);
                }
            }
        }
    }

    /// [`Graph::spread`] of the nodes of `work`, until it is empty; how many
    /// they were.
    #[inline]
    fn spread_all(&mut self, at: usize, work: &mut Vec<u32>) -> usize {
        let mut n = 0;
        while let Some(i) = work.pop() {
            n += 1;
            self.spread(i as usize, at, work);
        }
        n
    }

    /// Appends handles of the garbage nodes that `keep` names to `out`, in
    /// node order.
    pub fn own(&self, keep: impl Fn(usize, &Handle) -> bool, out: &mut Vec<Owned>) {
        for (i, e) in self.nodes.iter().enumerate() {
            if e.mark & LIVE == 0 && keep(i, &e.node.handle()) {
                out.push(Owned::new(e.node));
            }
        }
    }

    /// Which nodes the collector has to empty itself: the garbage arrays and
    /// references on a cycle without an object, and those only such a cycle
    /// leads to. Each other one goes with its last holder, once the objects
    /// are emptied.
    pub fn without_objects(&self) -> Vec<bool> {
        let shared = |i: usize| self.nodes[i].mark & LIVE == 0 && !self.nodes[i].node.is_obj();
        let next = |i: usize| {
            let nodes = self.edges_of(i).iter().filter(|&&t| t & LEAF == 0);
            nodes.map(|&t| t as usize).filter(|&t| shared(t))
        };
        let mut holders = vec![0_u32; self.nodes.len()];
        for i in (0..self.nodes.len()).filter(|&i| shared(i)) {
            next(i).for_each(|t| holders[t] += 1);
        }
        let mut left: Vec<bool> = (0..self.nodes.len()).map(shared).collect();
        let mut work: Vec<usize> = (0..left.len())
            .filter(|&i| left[i] && holders[i] == 0)
            .collect();
        while let Some(i) = work.pop() {
            left[i] = false;
            for t in next(i) {
                holders[t] -= 1;
                if holders[t] == 0 {
                    work.push(t);
                }
            }
        }
        left
    }

    /// Releases the edges and the object index once the analysis and the
    /// nested-data removal are done ([`Graph::children`] is empty
    /// afterwards), so that what the free phase needs takes no more than
    /// they did. The nodes and the marks stay.
    pub fn drop_edges(&mut self) {
        self.edges = Vec::new();
        self.cond = Vec::new();
        self.cond_values = Vec::new();
        self.obj_index = Vec::new();
        self.index = FxHashMap::default();
    }

    /// Children of `i` (edges plus the `WeakMap` values it holds or keys);
    /// a leaf array (an id past the nodes) has none.
    pub fn children(&self, i: u32) -> impl Iterator<Item = u32> + '_ {
        let base = u32::try_from(self.nodes.len()).unwrap_or(LEAF);
        self.edges_of(i as usize)
            .iter()
            .map(move |&t| if t & LEAF != 0 { base + (t & !LEAF) } else { t })
            .chain(values_in(&self.cond_values, i).iter().map(|&(_, v)| v))
    }

    /// The order in which `gc_collect_white` adds garbage to the root
    /// buffer after the garbage roots (`roots`, in the buffer's order): walking
    /// from each root in turn, a node is added when visited, its first unvisited
    /// garbage child is visited next and the others are stacked (popped last
    /// first); references take no slot. Garbage no root reaches follows,
    /// walked the same way.
    ///
    /// Only the objects of it unless `all`: the arrays' places matter to
    /// the destructor phase alone.
    pub fn white_order(&mut self, roots: impl Iterator<Item = u32> + Clone, all: bool) -> Vec<u32> {
        let nodes = u32::try_from(self.nodes.len()).unwrap_or(LEAF);
        for r in roots.clone() {
            self.nodes[r as usize].mark |= ROOT;
        }
        let mut added = Vec::new();
        let mut stack: Vec<u32> = Vec::new();
        for start in roots.chain(0..nodes) {
            let mark = &mut self.nodes[start as usize].mark;
            if *mark & (LIVE | SEEN) != 0 {
                continue;
            }
            *mark |= SEEN;
            let mut x = start;
            loop {
                let i = x as usize;
                let adds = match self.nodes.get(i) {
                    Some(e) if e.mark & ROOT != 0 => false,
                    Some(e) if all => !e.node.is_ref(),
                    Some(e) => e.node.is_obj(),
                    None => true,
                };
                if adds {
                    added.push(x);
                }
                let (mut next, mut first) = (None, true);
                let values = values_in(&self.cond_values, x).iter().map(|&(_, v)| v);
                let range = edge_range(&self.nodes, self.edges.len(), i);
                let edges = self.edges.get(range).unwrap_or_default().iter().copied();
                for t in edges.chain(values) {
                    let child = if t & LEAF == 0 {
                        let mark = &mut self.nodes[t as usize].mark;
                        if *mark & (LIVE | SEEN) != 0 {
                            continue;
                        }
                        *mark |= SEEN;
                        t
                    } else if all {
                        nodes + (t & !LEAF)
                    } else {
                        // Visited next if it is the first (the others are
                        // stacked then), it leads nowhere.
                        first = false;
                        continue;
                    };
                    if first {
                        next = Some(child);
                        first = false;
                    } else {
                        stack.push(child);
                    }
                }
                match next.or_else(|| stack.pop()) {
                    Some(c) => x = c,
                    None => break,
                }
            }
        }
        added
    }
}

/// Where the edges of node `i` are among `edges` of them: nowhere for a
/// leaf's id (past them once they are dropped).
#[inline]
fn edge_range(nodes: &[Entry], edges: usize, i: usize) -> std::ops::Range<usize> {
    let Some(e) = nodes.get(i) else {
        return 0..0;
    };
    let end = nodes.get(i + 1).map_or(edges, |next| next.start as usize);
    e.start as usize..end
}

/// Node `i` as a number (there are fewer than [`NONE`]).
#[inline]
fn number(i: usize) -> u32 {
    u32::try_from(i).unwrap_or(NONE - 1)
}

/// The entries of node `i` in [`Graph::cond_values`]: the `WeakMap` values
/// it holds or keys.
#[inline]
fn values_in(cond_values: &[(u32, u32)], i: u32) -> &[(u32, u32)] {
    if cond_values.is_empty() {
        return &[];
    }
    let from = cond_values.partition_point(|&(node, _)| node < i);
    let past = cond_values.partition_point(|&(node, _)| node <= i);
    &cond_values[from..past]
}

/// Whether `a`'s elements are all scalars and strings (see
/// [`Graph::leaves`]). Stops at the first that is not.
fn is_leaf(a: &ZArray) -> bool {
    a.values().all(|v| {
        !v.ty_in(
            php_runtime::tymask::ARRAY
                | php_runtime::tymask::OBJECT
                | php_runtime::tymask::REFERENCE,
        )
    })
}
