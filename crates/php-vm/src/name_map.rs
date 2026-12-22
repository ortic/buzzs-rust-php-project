// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! [`NameMap`]: a table keyed by declared names.
#![allow(clippy::inline_always)] // a few instructions each, in every lookup

use php_runtime::ZStr;
use std::collections::hash_map::{self, HashMap};
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::ops::Deref;

/// A key of a [`NameMap`]: hashed with the hash its string holds.
#[derive(Clone, PartialEq, Eq)]
#[repr(transparent)]
pub struct NameKey(ZStr);

impl NameKey {
    fn of(name: &ZStr) -> &NameKey {
        // SAFETY: `NameKey` is a transparent `ZStr`.
        unsafe { &*std::ptr::from_ref(name).cast::<NameKey>() }
    }
}

impl Hash for NameKey {
    #[inline(always)]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.0.hash_value());
    }
}

impl std::borrow::Borrow<NameBytes> for NameKey {
    #[inline(always)]
    fn borrow(&self) -> &NameBytes {
        NameBytes::of(self.0.as_bytes())
    }
}

impl Deref for NameKey {
    type Target = ZStr;
    #[inline(always)]
    fn deref(&self) -> &ZStr {
        &self.0
    }
}

impl std::fmt::Debug for NameKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A name asked for by its bytes: the hash a string of them has.
#[derive(PartialEq, Eq)]
#[repr(transparent)]
struct NameBytes([u8]);

impl NameBytes {
    #[inline(always)]
    fn of(bytes: &[u8]) -> &NameBytes {
        // SAFETY: `NameBytes` is a transparent `[u8]`.
        unsafe { &*(std::ptr::from_ref(bytes) as *const NameBytes) }
    }
}

impl Hash for NameBytes {
    #[inline(always)]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(php_runtime::string::hash_of(&self.0));
    }
}

/// Spreads a string's hash (a checksum with its top bit always set) over
/// the bits the table looks at: the low ones and the top seven.
#[derive(Debug, Default, Clone, Copy)]
pub struct NameHasher(u64);

impl Hasher for NameHasher {
    #[inline(always)]
    fn write_u64(&mut self, h: u64) {
        self.0 = h.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    fn write(&mut self, bytes: &[u8]) {
        self.write_u64(php_runtime::string::hash_of(bytes));
    }
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }
}

/// What a [`NameMap`] is asked with: a string (its own hash, the same
/// string found without comparing bytes) or bytes.
pub trait NameQuery {
    #[doc(hidden)]
    fn get_in<'m, V>(&self, m: &'m Table<V>) -> Option<(&'m NameKey, &'m V)>;
    #[doc(hidden)]
    fn get_mut_in<'m, V>(&self, m: &'m mut Table<V>) -> Option<&'m mut V>;
    #[doc(hidden)]
    fn remove_in<V>(&self, m: &mut Table<V>) -> Option<V>;
}

type Table<V> = HashMap<NameKey, V, BuildHasherDefault<NameHasher>>;

impl NameQuery for ZStr {
    #[inline]
    fn get_in<'m, V>(&self, m: &'m Table<V>) -> Option<(&'m NameKey, &'m V)> {
        m.get_key_value(NameKey::of(self))
    }
    #[inline]
    fn get_mut_in<'m, V>(&self, m: &'m mut Table<V>) -> Option<&'m mut V> {
        m.get_mut(NameKey::of(self))
    }
    fn remove_in<V>(&self, m: &mut Table<V>) -> Option<V> {
        m.remove(NameKey::of(self))
    }
}

impl NameQuery for [u8] {
    #[inline]
    fn get_in<'m, V>(&self, m: &'m Table<V>) -> Option<(&'m NameKey, &'m V)> {
        m.get_key_value(NameBytes::of(self))
    }
    #[inline]
    fn get_mut_in<'m, V>(&self, m: &'m mut Table<V>) -> Option<&'m mut V> {
        m.get_mut(NameBytes::of(self))
    }
    fn remove_in<V>(&self, m: &mut Table<V>) -> Option<V> {
        m.remove(NameBytes::of(self))
    }
}

impl<Q: NameQuery + ?Sized> NameQuery for &Q {
    #[inline]
    fn get_in<'m, V>(&self, m: &'m Table<V>) -> Option<(&'m NameKey, &'m V)> {
        (**self).get_in(m)
    }
    #[inline]
    fn get_mut_in<'m, V>(&self, m: &'m mut Table<V>) -> Option<&'m mut V> {
        (**self).get_mut_in(m)
    }
    fn remove_in<V>(&self, m: &mut Table<V>) -> Option<V> {
        (**self).remove_in(m)
    }
}

impl<const N: usize> NameQuery for [u8; N] {
    fn get_in<'m, V>(&self, m: &'m Table<V>) -> Option<(&'m NameKey, &'m V)> {
        self.as_slice().get_in(m)
    }
    fn get_mut_in<'m, V>(&self, m: &'m mut Table<V>) -> Option<&'m mut V> {
        self.as_slice().get_mut_in(m)
    }
    fn remove_in<V>(&self, m: &mut Table<V>) -> Option<V> {
        self.as_slice().remove_in(m)
    }
}

/// A table keyed by name: php-src's `zend_hash` of `function_table`,
/// `class_table`, `properties_info` and `constants_table`, asked with the
/// hash cached in the `zend_string`. The keys are declared names, not
/// request data, so the unseeded hash needs no protection against
/// chosen-key collisions. Iteration order is fixed per build and, as with
/// any hash map, means nothing: declaration order lives in
/// `Class::consts`, `Class::props`, `Class::static_props` and
/// `Class::method_order`.
#[derive(Clone)]
pub struct NameMap<V>(Table<V>);

impl<V> Default for NameMap<V> {
    fn default() -> Self {
        NameMap(Table::default())
    }
}

impl<V: std::fmt::Debug> std::fmt::Debug for NameMap<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// The entries of a [`NameMap`], in no order.
#[derive(Debug)]
pub struct Iter<'m, V>(hash_map::Iter<'m, NameKey, V>);

impl<V> Clone for Iter<'_, V> {
    fn clone(&self) -> Self {
        Iter(self.0.clone())
    }
}

impl<'m, V> Iterator for Iter<'m, V> {
    type Item = (&'m ZStr, &'m V);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (&k.0, v))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<V> ExactSizeIterator for Iter<'_, V> {}

impl<V> NameMap<V> {
    /// An empty table that holds `capacity` entries without regrowing.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        NameMap(Table::with_capacity_and_hasher(
            capacity,
            BuildHasherDefault::default(),
        ))
    }
    /// The value of `name`.
    #[inline]
    pub fn get<Q: NameQuery + ?Sized>(&self, name: &Q) -> Option<&V> {
        name.get_in(&self.0).map(|(_, v)| v)
    }
    /// The key equal to `name`, as it was declared, and its value.
    pub fn get_key_value<Q: NameQuery + ?Sized>(&self, name: &Q) -> Option<(&ZStr, &V)> {
        name.get_in(&self.0).map(|(k, v)| (&k.0, v))
    }
    /// The value of `name`, to change.
    pub fn get_mut<Q: NameQuery + ?Sized>(&mut self, name: &Q) -> Option<&mut V> {
        name.get_mut_in(&mut self.0)
    }
    /// Whether `name` is in the table.
    #[inline]
    pub fn contains_key<Q: NameQuery + ?Sized>(&self, name: &Q) -> bool {
        name.get_in(&self.0).is_some()
    }
    /// Sets `name`; the value it had.
    pub fn insert(&mut self, name: ZStr, value: V) -> Option<V> {
        self.0.insert(NameKey(name), value)
    }
    /// Takes `name` out.
    pub fn remove<Q: NameQuery + ?Sized>(&mut self, name: &Q) -> Option<V> {
        name.remove_in(&mut self.0)
    }
    /// `name`'s place in the table.
    pub fn entry(&mut self, name: ZStr) -> hash_map::Entry<'_, NameKey, V> {
        self.0.entry(NameKey(name))
    }
    /// The entries, in no order.
    pub fn iter(&self) -> Iter<'_, V> {
        Iter(self.0.iter())
    }
    /// The entries, their values to change.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&ZStr, &mut V)> {
        self.0.iter_mut().map(|(k, v)| (&k.0, v))
    }
    /// The names, in no order.
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &ZStr> + Clone {
        self.0.keys().map(|k| &k.0)
    }
    /// The values, in no order.
    pub fn values(&self) -> hash_map::Values<'_, NameKey, V> {
        self.0.values()
    }
    /// The values, to change.
    pub fn values_mut(&mut self) -> hash_map::ValuesMut<'_, NameKey, V> {
        self.0.values_mut()
    }
    /// The number of names.
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }
    /// Whether the table has no name.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// The entries the table holds without regrowing.
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }
    /// Makes room for `additional` more entries.
    pub fn reserve(&mut self, additional: usize) {
        self.0.reserve(additional);
    }
    /// Takes every name out, the room kept.
    pub fn clear(&mut self) {
        self.0.clear();
    }
    /// Keeps the entries `keep` answers true for.
    pub fn retain(&mut self, mut keep: impl FnMut(&ZStr, &mut V) -> bool) {
        self.0.retain(|k, v| keep(&k.0, v));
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
#[derive(Debug)]
pub struct IntoIter<V>(hash_map::IntoIter<NameKey, V>);

impl<V> Iterator for IntoIter<V> {
    type Item = (ZStr, V);
    fn next(&mut self) -> Option<(ZStr, V)> {
        self.0.next().map(|(k, v)| (k.0, v))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<V> IntoIterator for NameMap<V> {
    type Item = (ZStr, V);
    type IntoIter = IntoIter<V>;
    fn into_iter(self) -> IntoIter<V> {
        IntoIter(self.0.into_iter())
    }
}

impl<V> Extend<(ZStr, V)> for NameMap<V> {
    fn extend<I: IntoIterator<Item = (ZStr, V)>>(&mut self, entries: I) {
        self.0
            .extend(entries.into_iter().map(|(k, v)| (NameKey(k), v)));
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
