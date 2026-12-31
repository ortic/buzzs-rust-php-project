// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! [`NameMap`]: a table keyed by declared names.
#![allow(clippy::inline_always)] // a few instructions each, in every lookup

use php_runtime::ZStr;

/// No slot: the end of a chain, an empty place of the index.
const NONE: u32 = u32::MAX;

/// What a [`NameMap`] is asked with: a string (its own hash, the same
/// string found without comparing bytes) or bytes.
pub trait NameQuery {
    #[doc(hidden)]
    fn name_hash(&self) -> u64;
    #[doc(hidden)]
    fn is_name(&self, name: &ZStr) -> bool;
    /// Whether it is the very string `name`, by its handle alone.
    #[doc(hidden)]
    #[inline(always)]
    fn is_same(&self, _name: &ZStr) -> bool {
        false
    }
}

impl NameQuery for ZStr {
    #[inline(always)]
    fn name_hash(&self) -> u64 {
        self.hash_value()
    }
    #[inline(always)]
    fn is_name(&self, name: &ZStr) -> bool {
        self == name
    }
    #[inline(always)]
    fn is_same(&self, name: &ZStr) -> bool {
        ZStr::ptr_eq(self, name)
    }
}

impl NameQuery for [u8] {
    #[inline(always)]
    fn name_hash(&self) -> u64 {
        php_runtime::string::hash_of(self)
    }
    #[inline(always)]
    fn is_name(&self, name: &ZStr) -> bool {
        name.as_bytes() == self
    }
}

impl<Q: NameQuery + ?Sized> NameQuery for &Q {
    #[inline(always)]
    fn name_hash(&self) -> u64 {
        (**self).name_hash()
    }
    #[inline(always)]
    fn is_name(&self, name: &ZStr) -> bool {
        (**self).is_name(name)
    }
    #[inline(always)]
    fn is_same(&self, name: &ZStr) -> bool {
        (**self).is_same(name)
    }
}

impl<const N: usize> NameQuery for [u8; N] {
    #[inline(always)]
    fn name_hash(&self) -> u64 {
        self.as_slice().name_hash()
    }
    #[inline(always)]
    fn is_name(&self, name: &ZStr) -> bool {
        self.as_slice().is_name(name)
    }
}

/// A `Bucket`: the name, its value and the next slot of its chain.
#[derive(Clone, Debug)]
pub(crate) struct Slot<V> {
    key: ZStr,
    value: V,
    next: u32,
    /// The low half of the name's hash (`Bucket.h`), in what was padding: a
    /// name of another hash is told apart without reading its string, a
    /// cache line of its own.
    tag: u32,
}

/// What a [`Slot`] keeps of its name's hash, and all of it the index uses.
#[inline(always)]
#[allow(clippy::cast_possible_truncation)] // the low half is meant
pub(crate) fn tag_of(hash: u64) -> u32 {
    hash as u32
}

/// A table keyed by name: php-src's `zend_hash` of `function_table`,
/// `class_table`, `properties_info` and `constants_table`, asked with the
/// hash cached in the `zend_string`, and laid out as one: the slots in the
/// order they were added, chained from an index of the hash's low bits.
/// (A probe is a load of the index and, for a name that is the declared
/// string itself, a pointer compared: ~20 instructions, where one of
/// `std`'s table took ~70.) The keys are declared names, not request data,
/// so the unseeded hash needs no protection against chosen-key collisions.
/// The iteration order means nothing (a removal moves the last slot):
/// declaration order lives in `Class::consts`, `Class::props`,
/// `Class::static_props` and `Class::method_order`.
#[derive(Clone)]
pub struct NameMap<V> {
    slots: Vec<Slot<V>>,
    /// The first slot of each chain; a power of two of them, at least
    /// twice the slots, or none while the table never held a name.
    index: Box<[u32]>,
}

impl<V> Default for NameMap<V> {
    fn default() -> Self {
        NameMap {
            slots: Vec::new(),
            index: Box::default(),
        }
    }
}

impl<V: std::fmt::Debug> std::fmt::Debug for NameMap<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<V> NameMap<V> {
    /// An empty table that holds `capacity` entries without regrowing.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let mut m = NameMap::default();
        m.reserve(capacity);
        m
    }

    /// The place in the index of the names with `tag`.
    #[inline(always)]
    fn place(&self, tag: u32) -> usize {
        tag as usize & self.index.len().wrapping_sub(1)
    }

    /// The slot of `name`.
    #[inline(always)]
    fn find<Q: NameQuery + ?Sized>(&self, name: &Q, hash: u64) -> Option<usize> {
        let tag = tag_of(hash);
        // (An empty index has no first place.)
        let mut at = *self.index.get(self.place(tag))?;
        while let Some(slot) = self.slots.get(at as usize) {
            if slot.tag == tag && name.is_name(&slot.key) {
                return Some(at as usize);
            }
            at = slot.next;
        }
        None
    }

    #[inline]
    fn slot<Q: NameQuery + ?Sized>(&self, name: &Q) -> Option<&Slot<V>> {
        let hash = name.name_hash();
        // Most names asked for are the declared string, first of its chain.
        let first = self
            .slots
            .get(*self.index.get(self.place(tag_of(hash)))? as usize)?;
        if name.is_same(&first.key) {
            return Some(first);
        }
        self.slot_by_bytes(name, hash)
    }

    /// [`NameMap::slot`] by comparing the names of the chain.
    #[inline(never)]
    fn slot_by_bytes<Q: NameQuery + ?Sized>(&self, name: &Q, hash: u64) -> Option<&Slot<V>> {
        self.find(name, hash).map(|i| &self.slots[i])
    }

    /// Whether no name of the table has the tag `tag` ([`tag_of`] its
    /// hash): then no name with that tag is in it, which is known without
    /// the name.
    #[inline]
    pub(crate) fn lacks(&self, tag: u32) -> bool {
        let Some(&first) = self.index.get(self.place(tag)) else {
            return true;
        };
        let mut at = first;
        while let Some(slot) = self.slots.get(at as usize) {
            if slot.tag == tag {
                return false;
            }
            at = slot.next;
        }
        true
    }

    /// Adds `key`, which is not in the table.
    fn push(&mut self, hash: u64, key: ZStr, value: V) -> &mut V {
        if self.slots.len() == self.capacity() {
            self.grow(self.slots.len() + 1);
        }
        let tag = tag_of(hash);
        let place = self.place(tag);
        let at = self.slots.len();
        let next = self.index[place];
        self.index[place] = slot_number(at);
        self.slots.push(Slot {
            key,
            value,
            next,
            tag,
        });
        &mut self.slots[at].value
    }

    /// Room for `len` names, chained anew.
    #[cold]
    fn grow(&mut self, len: usize) {
        let capacity = len.next_power_of_two().max(4);
        self.slots.reserve_exact(capacity - self.slots.len());
        self.index = vec![NONE; capacity * 2].into_boxed_slice();
        for at in 0..self.slots.len() {
            let place = self.place(self.slots[at].tag);
            self.slots[at].next = std::mem::replace(&mut self.index[place], slot_number(at));
        }
    }

    /// The link that leads to slot `at`, made to lead to `to`.
    #[inline]
    fn relink(&mut self, at: usize, to: u32) {
        let place = self.place(self.slots[at].tag);
        let at = slot_number(at);
        let mut from = self.index[place];
        if from == at {
            self.index[place] = to;
            return;
        }
        while self.slots[from as usize].next != at {
            from = self.slots[from as usize].next;
        }
        self.slots[from as usize].next = to;
    }

    /// Takes slot `at` out; the last one takes its place.
    fn remove_slot(&mut self, at: usize) -> Slot<V> {
        self.relink(at, self.slots[at].next);
        let last = self.slots.len() - 1;
        if at != last {
            self.relink(last, slot_number(at));
        }
        self.slots.swap_remove(at)
    }

    /// The value of `name`.
    #[inline]
    pub fn get<Q: NameQuery + ?Sized>(&self, name: &Q) -> Option<&V> {
        self.slot(name).map(|s| &s.value)
    }
    /// [`NameMap::get`] of a name whose hash the caller has.
    #[inline]
    pub(crate) fn get_hashed<Q: NameQuery + ?Sized>(&self, name: &Q, hash: u64) -> Option<&V> {
        debug_assert_eq!(name.name_hash(), hash);
        self.find(name, hash).map(|i| &self.slots[i].value)
    }
    /// The key equal to `name`, as it was declared, and its value.
    pub fn get_key_value<Q: NameQuery + ?Sized>(&self, name: &Q) -> Option<(&ZStr, &V)> {
        self.slot(name).map(|s| (&s.key, &s.value))
    }
    /// The value of `name`, to change.
    pub fn get_mut<Q: NameQuery + ?Sized>(&mut self, name: &Q) -> Option<&mut V> {
        self.find(name, name.name_hash())
            .map(|i| &mut self.slots[i].value)
    }
    /// Whether `name` is in the table.
    #[inline]
    pub fn contains_key<Q: NameQuery + ?Sized>(&self, name: &Q) -> bool {
        self.find(name, name.name_hash()).is_some()
    }
    /// Sets `name`; the value it had.
    pub fn insert(&mut self, name: ZStr, value: V) -> Option<V> {
        let hash = name.hash_value();
        if let Some(i) = self.find(&name, hash) {
            return Some(std::mem::replace(&mut self.slots[i].value, value));
        }
        self.push(hash, name, value);
        None
    }
    /// Adds `name`, which the caller knows is not there.
    pub fn insert_new(&mut self, name: ZStr, value: V) {
        let hash = name.hash_value();
        debug_assert!(self.find(&name, hash).is_none());
        self.push(hash, name, value);
    }
    /// Adds `name`, whose hash the caller has, unless it is there
    /// (`zend_hash_add`); whether it was added. The string itself is read
    /// only to compare it with another one of its chain.
    pub(crate) fn insert_vacant(&mut self, name: &ZStr, hash: u64, value: V) -> bool {
        debug_assert_eq!(name.hash_value(), hash);
        let vacant = self.find(name, hash).is_none();
        if vacant {
            self.push(hash, name.clone(), value);
        }
        vacant
    }
    /// Takes the last entry out whole, for [`NameMap::put_back`].
    #[inline]
    pub(crate) fn pop(&mut self) -> Option<Slot<V>> {
        let at = self.slots.len().checked_sub(1)?;
        self.relink(at, self.slots[at].next);
        self.slots.pop()
    }
    /// [`NameMap::pop`] of every entry after the first `len`; the last one
    /// comes first in `out`.
    pub(crate) fn pop_after(&mut self, len: usize, out: &mut Vec<Slot<V>>) {
        self.unlink_after(len);
        out.extend(self.slots.drain(len.min(self.slots.len())..).rev());
    }
    /// Drops every entry after the first `len`, the last one first
    /// (`zend_hash_discard`).
    pub(crate) fn discard_after(&mut self, len: usize) {
        self.unlink_after(len);
        while self.slots.len() > len {
            self.slots.pop();
        }
    }
    /// The entries after the first `len` leave their chains.
    fn unlink_after(&mut self, len: usize) {
        for at in (len..self.slots.len()).rev() {
            self.relink(at, self.slots[at].next);
        }
    }
    /// Adds an entry [`NameMap::pop`] took out, without a look at its name
    /// or its value, unless there is one of its name (then it is handed
    /// back).
    #[inline]
    pub(crate) fn put_back(&mut self, mut slot: Slot<V>) -> Result<(), Slot<V>> {
        if self.slots.len() == self.capacity() {
            self.grow(self.slots.len() + 1);
        }
        let place = self.place(slot.tag);
        let first = self.index[place];
        let mut at = first;
        while let Some(other) = self.slots.get(at as usize) {
            if other.tag == slot.tag && other.key == slot.key {
                return Err(slot);
            }
            at = other.next;
        }
        slot.next = first;
        self.index[place] = slot_number(self.slots.len());
        self.slots.push(slot);
        Ok(())
    }
    /// Where the entry of `name` is, for [`NameMap::at`].
    #[inline]
    pub(crate) fn position<Q: NameQuery + ?Sized>(&self, name: &Q) -> Option<usize> {
        self.find(name, name.name_hash())
    }
    /// The value of the entry at `position`, whatever its name.
    #[inline(always)]
    pub(crate) fn at(&self, position: usize) -> Option<&V> {
        self.slots.get(position).map(|s| &s.value)
    }
    /// The value added last.
    #[inline]
    pub(crate) fn last(&self) -> Option<&V> {
        self.slots.last().map(|s| &s.value)
    }
    /// Takes `name` out.
    pub fn remove<Q: NameQuery + ?Sized>(&mut self, name: &Q) -> Option<V> {
        let i = self.find(name, name.name_hash())?;
        Some(self.remove_slot(i).value)
    }
    /// `name`'s place in the table.
    pub fn entry(&mut self, name: ZStr) -> Entry<'_, V> {
        let hash = name.hash_value();
        match self.find(&name, hash) {
            Some(at) => Entry::Occupied(OccupiedEntry { map: self, at }),
            None => Entry::Vacant(VacantEntry {
                map: self,
                hash,
                name,
            }),
        }
    }
    /// The entries, in no order.
    #[inline]
    pub fn iter(&self) -> Iter<'_, V> {
        Iter(self.slots.iter())
    }
    /// The entries, their values to change.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&ZStr, &mut V)> {
        self.slots.iter_mut().map(|s| (&s.key, &mut s.value))
    }
    /// The names, in no order.
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &ZStr> + Clone {
        self.slots.iter().map(|s| &s.key)
    }
    /// The values, in no order.
    pub fn values(&self) -> impl ExactSizeIterator<Item = &V> {
        self.slots.iter().map(|s| &s.value)
    }
    /// The values, to change.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.slots.iter_mut().map(|s| &mut s.value)
    }
    /// The number of names.
    #[inline]
    pub fn len(&self) -> usize {
        self.slots.len()
    }
    /// Whether the table has no name.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
    /// The entries the table holds without regrowing.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.index.len() / 2
    }
    /// Makes room for `additional` more entries.
    pub fn reserve(&mut self, additional: usize) {
        let len = self.slots.len() + additional;
        if len > self.capacity() {
            self.grow(len);
        }
    }
    /// Takes every name out, the room kept.
    pub fn clear(&mut self) {
        if self.slots.is_empty() {
            return;
        }
        if !self.index.is_empty() {
            if self.slots.len() * 8 < self.index.len() {
                let mask = self.index.len() - 1;
                for s in &self.slots {
                    self.index[s.tag as usize & mask] = NONE;
                }
            } else {
                self.index.fill(NONE);
            }
        }
        self.slots.clear();
    }
    /// Keeps the entries `keep` answers true for, asked from the last one
    /// back (`zend_hash_reverse_apply`): what a request added goes from
    /// the end.
    pub fn retain(&mut self, keep: impl FnMut(&ZStr, &mut V) -> bool) {
        self.retain_from(0, keep);
    }
    /// [`NameMap::retain`] of the entries after the first `first`, which
    /// stay unasked (`zend_hash_discard`): what was added since the table
    /// had that length, as long as none of the first was taken out.
    pub fn retain_from(&mut self, first: usize, mut keep: impl FnMut(&ZStr, &mut V) -> bool) {
        for at in (first..self.slots.len()).rev() {
            let slot = &mut self.slots[at];
            if !keep(&slot.key, &mut slot.value) {
                self.remove_slot(at);
            }
        }
    }
}

/// `at` as the index holds it.
#[inline(always)]
fn slot_number(at: usize) -> u32 {
    u32::try_from(at).expect("fewer names than 4 billion")
}

/// The entries of a [`NameMap`], in no order.
pub struct Iter<'m, V>(std::slice::Iter<'m, Slot<V>>);

impl<V> std::fmt::Debug for Iter<'_, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.clone().map(|s| &s.key))
            .finish()
    }
}

impl<V> Clone for Iter<'_, V> {
    fn clone(&self) -> Self {
        Iter(self.0.clone())
    }
}

impl<'m, V> Iterator for Iter<'m, V> {
    type Item = (&'m ZStr, &'m V);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|s| (&s.key, &s.value))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<V> ExactSizeIterator for Iter<'_, V> {}

/// A name's place in a [`NameMap`] ([`NameMap::entry`]).
#[allow(missing_debug_implementations)]
pub enum Entry<'m, V> {
    /// The name is in the table.
    Occupied(OccupiedEntry<'m, V>),
    /// It is not.
    Vacant(VacantEntry<'m, V>),
}

impl<'m, V> Entry<'m, V> {
    /// The value, `make`'s when there was none.
    pub fn or_insert_with(self, make: impl FnOnce() -> V) -> &'m mut V {
        match self {
            Entry::Occupied(e) => &mut e.map.slots[e.at].value,
            Entry::Vacant(e) => e.insert(make()),
        }
    }
}

/// The place of a name that is in the table.
#[allow(missing_debug_implementations)]
pub struct OccupiedEntry<'m, V> {
    map: &'m mut NameMap<V>,
    at: usize,
}

impl<V> OccupiedEntry<'_, V> {
    /// The value.
    #[must_use]
    pub fn get(&self) -> &V {
        &self.map.slots[self.at].value
    }
}

/// The place of a name that is not in the table.
#[allow(missing_debug_implementations)]
pub struct VacantEntry<'m, V> {
    map: &'m mut NameMap<V>,
    hash: u64,
    name: ZStr,
}

impl<'m, V> VacantEntry<'m, V> {
    /// The name asked for.
    #[must_use]
    pub fn key(&self) -> &ZStr {
        &self.name
    }
    /// Adds the name.
    pub fn insert(self, value: V) -> &'m mut V {
        self.map.push(self.hash, self.name, value)
    }
}

impl<'m, V> IntoIterator for &'m NameMap<V> {
    type Item = (&'m ZStr, &'m V);
    type IntoIter = Iter<'m, V>;
    fn into_iter(self) -> Iter<'m, V> {
        self.iter()
    }
}

/// The entries taken out of a [`NameMap`].
#[allow(missing_debug_implementations)]
pub struct IntoIter<V>(std::vec::IntoIter<Slot<V>>);

impl<V> Iterator for IntoIter<V> {
    type Item = (ZStr, V);
    fn next(&mut self) -> Option<(ZStr, V)> {
        self.0.next().map(|s| (s.key, s.value))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<V> IntoIterator for NameMap<V> {
    type Item = (ZStr, V);
    type IntoIter = IntoIter<V>;
    fn into_iter(self) -> IntoIter<V> {
        IntoIter(self.slots.into_iter())
    }
}

impl<V> Extend<(ZStr, V)> for NameMap<V> {
    fn extend<I: IntoIterator<Item = (ZStr, V)>>(&mut self, entries: I) {
        let entries = entries.into_iter();
        self.reserve(entries.size_hint().0);
        for (k, v) in entries {
            self.insert(k, v);
        }
    }
}

impl<V> FromIterator<(ZStr, V)> for NameMap<V> {
    fn from_iter<I: IntoIterator<Item = (ZStr, V)>>(entries: I) -> Self {
        let mut m = NameMap::default();
        m.extend(entries);
        m
    }
}

impl<V, Q: NameQuery + ?Sized> std::ops::Index<&Q> for NameMap<V> {
    type Output = V;
    fn index(&self, name: &Q) -> &V {
        self.get(name).expect("a name of the table")
    }
}

/// A set of names (`EG(included_files)`'s full paths): asked with the hash
/// each string holds.
#[derive(Debug, Clone, Default)]
pub struct NameSet(NameMap<()>);

impl NameSet {
    /// Whether `name` is in the set.
    #[inline]
    pub fn contains<Q: NameQuery + ?Sized>(&self, name: &Q) -> bool {
        self.0.contains_key(name)
    }
    /// Adds `name`; whether it was new.
    pub fn insert(&mut self, name: ZStr) -> bool {
        self.0.insert(name, ()).is_none()
    }
    /// [`NameSet::insert`] of a name whose hash the caller has.
    pub(crate) fn insert_hashed(&mut self, name: &ZStr, hash: u64) -> bool {
        self.0.insert_vacant(name, hash, ())
    }
    /// Takes `name` out; whether it was there.
    pub fn remove<Q: NameQuery + ?Sized>(&mut self, name: &Q) -> bool {
        self.0.remove(name).is_some()
    }
    /// Takes every name out.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Entries taken out from the end and put back in the other order make
    /// the table they were, chains included; one whose name came back
    /// another way is not added.
    #[test]
    fn popped_entries_are_put_back() {
        let name = |i: usize| ZStr::from(format!("function_number_{i}").as_str());
        let mut m: NameMap<usize> = (0..200).map(|i| (name(i), i)).collect();
        let mut out = Vec::new();
        while m.len() > 120 {
            assert_eq!(m.last(), Some(&(m.len() - 1)));
            out.extend(m.pop());
        }
        m.pop_after(50, &mut out);
        m.pop_after(50, &mut out);
        assert_eq!((m.len(), out.len()), (50, 150));
        assert!((0..200).all(|i| m.get(&name(i)).copied() == (i < 50).then_some(i)));
        while let Some(slot) = out.pop() {
            assert!(m.put_back(slot).is_ok());
        }
        assert!((0..200).all(|i| m.get(&name(i)) == Some(&i)));
        assert!(m.iter().map(|(_, &i)| i).eq(0..200));
        let slot = m.pop().expect("an entry");
        m.insert(name(199), 7);
        assert!(m.put_back(slot).is_err());
        assert_eq!((m.len(), m.get(&name(199))), (200, Some(&7)));
        assert!(NameMap::<usize>::default().pop().is_none());
    }

    /// A string and its bytes find the same entry, whatever the length and
    /// however the string was made.
    #[test]
    fn strings_and_bytes_find_the_same_entry() {
        let names: Vec<String> = (0..300)
            .map(|i| format!("{}{i}", "name_".repeat(i % 9)))
            .chain([String::new()])
            .collect();
        let mut m: NameMap<usize> = names
            .iter()
            .enumerate()
            .map(|(i, n)| (ZStr::from(n.as_str()), i))
            .collect();
        assert_eq!(m.len(), names.len());
        for (i, n) in names.iter().enumerate() {
            assert_eq!(m.get(n.as_bytes()), Some(&i));
            assert_eq!(m.get(&ZStr::from(n.as_str())), Some(&i));
            assert_eq!(
                m.get(&ZStr::new(n.as_bytes()).to_ascii_lowercase()),
                Some(&i)
            );
            assert!(!m.contains_key(format!("{n}!").as_bytes()));
        }
        *m.get_mut(b"name_1").expect("there") = 7;
        assert_eq!(m[b"name_1"], 7);
        assert_eq!(m.remove(b"name_1"), Some(7));
        assert!(!m.contains_key(&ZStr::from("name_1")));
        m.retain(|k, _| k.as_bytes().is_empty());
        assert_eq!(m.keys().count(), 1);
    }

    /// A tag is lacking only when no name has it.
    #[test]
    fn lacks_the_tags_of_no_name() {
        let tag = |n: &str| tag_of(ZStr::from(n).hash_value());
        let mut m: NameMap<usize> = NameMap::default();
        assert!(m.lacks(tag("strlen")));
        for (i, n) in ["strlen", "count", "a_name_in_a_block"].iter().enumerate() {
            m.insert(ZStr::from(*n), i);
        }
        assert!(!m.lacks(tag("strlen")) && !m.lacks(tag("a_name_in_a_block")));
        assert!(m.lacks(tag("app\\strlen")));
        m.remove(b"strlen");
        assert!(m.lacks(tag("strlen")) && !m.lacks(tag("count")));
    }

    /// Any mix of additions, removals, sweeps and clears leaves what
    /// `std`'s table holds after the same.
    #[test]
    fn changes_match_a_std_table() {
        let mut m: NameMap<u64> = NameMap::default();
        let mut std = std::collections::HashMap::<Vec<u8>, u64>::new();
        let mut x: u64 = 42;
        for step in 0..20_000u64 {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let r = x >> 33;
            let name = format!("{}{}", "n".repeat((r % 20) as usize), r % 97);
            let key = name.as_bytes();
            match r / 7919 % 10 {
                0..=4 => {
                    let old = m.insert(ZStr::from(name.as_str()), step);
                    assert_eq!(old, std.insert(key.to_vec(), step));
                }
                5..=6 => assert_eq!(m.remove(key), std.remove(key)),
                7 => {
                    let v = *m.entry(ZStr::from(name.as_str())).or_insert_with(|| step);
                    assert_eq!(v, *std.entry(key.to_vec()).or_insert(step));
                }
                8 => assert_eq!(m.get(key), std.get(key)),
                _ if r % 50 == 0 => {
                    m.clear();
                    std.clear();
                }
                _ if r % 11 == 0 => {
                    m.retain(|_, v| *v % 3 != 0);
                    std.retain(|_, v| *v % 3 != 0);
                }
                _ => assert!(m
                    .clone()
                    .iter()
                    .all(|(k, v)| std.get(k.as_bytes()) == Some(v))),
            }
            assert_eq!(m.len(), std.len());
            if step % 64 == 0 {
                assert!(std.iter().all(|(k, v)| m.get(k.as_slice()) == Some(v)));
            }
        }
    }
}
