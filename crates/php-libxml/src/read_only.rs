// Derived from php-src ext/libxml/libxml.c. Similarity metric to original: 1%
//   Copyright © The PHP Group and Contributors.
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! Trees that must not change while libxml2 walks them
//! (`read_only_depth` of `php_libxml_ref_obj` and `php_libxml_node_ptr`):
//! an `XPath` evaluation that calls PHP functions marks what it can reach,
//! and DOM, `SimpleXML` and XSL refuse to modify it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use crate::ffi::{xmlDoc, xmlNode, XML_DOCUMENT_NODE, XML_HTML_DOCUMENT_NODE};

/// `php_dom_throw_read_only_node_error()`.
pub const MESSAGE: &str = "Cannot modify a node while an XPath evaluation or XSLT transformation that uses it is in progress";

thread_local! {
    /// Number of live marks (the fast path of [`is_read_only`]).
    static MARKS: Cell<usize> = const { Cell::new(0) };
    /// Address of a document or of the root of a detached tree → marks.
    static DEPTHS: RefCell<HashMap<usize, u32>> = RefCell::new(HashMap::new());
}

/// Keeps a document or detached tree read-only until it is dropped.
#[derive(Debug)]
pub struct Mark(usize);

impl Mark {
    /// Marks a document's tree.
    pub fn document(doc: *const xmlDoc) -> Mark {
        Self::new(doc as usize)
    }

    /// Marks the detached tree below `root`.
    pub fn tree(root: *const xmlNode) -> Mark {
        Self::new(root as usize)
    }

    fn new(address: usize) -> Mark {
        MARKS.with(|m| m.set(m.get() + 1));
        DEPTHS.with(|d| *d.borrow_mut().entry(address).or_insert(0) += 1);
        Mark(address)
    }

    /// Whether this is the mark of `address`.
    pub fn is_for(&self, address: *const xmlNode) -> bool {
        self.0 == address as usize
    }
}

impl Drop for Mark {
    fn drop(&mut self) {
        MARKS.with(|m| m.set(m.get().saturating_sub(1)));
        DEPTHS.with(|d| {
            let mut d = d.borrow_mut();
            if let Some(n) = d.get_mut(&self.0) {
                *n -= 1;
                if *n == 0 {
                    d.remove(&self.0);
                }
            }
        });
    }
}

/// Whether anything is read-only at all.
pub fn any() -> bool {
    MARKS.with(Cell::get) > 0
}

fn marked(address: usize) -> bool {
    DEPTHS.with(|d| d.borrow().contains_key(&address))
}

/// The node at the top of `node`'s tree.
///
/// # Safety
/// `node` must be a live node.
pub unsafe fn root_of(mut node: *const xmlNode) -> *const xmlNode {
    // SAFETY: parents of a live node are live.
    unsafe {
        while !(*node).parent.is_null() {
            node = (*node).parent;
        }
    }
    node
}

/// `php_libxml_is_node_read_only()`.
///
/// # Safety
/// `node` must be NULL or a live node.
pub unsafe fn is_read_only(node: *const xmlNode) -> bool {
    if node.is_null() || !any() {
        return false;
    }
    // SAFETY: a live node.
    unsafe {
        let doc = (*node).doc as usize;
        if doc != 0 && !marked(doc) {
            return false;
        }
        let root = root_of(node);
        let t = (*root).type_;
        t == XML_DOCUMENT_NODE || t == XML_HTML_DOCUMENT_NODE || marked(root as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi;

    #[test]
    fn marks_cover_the_tree() {
        // SAFETY: a document built and freed here.
        unsafe {
            let doc = ffi::xmlNewDoc(c"1.0".as_ptr().cast());
            let new = |name: &std::ffi::CStr| {
                ffi::xmlNewDocNode(
                    doc,
                    std::ptr::null_mut(),
                    name.as_ptr().cast(),
                    std::ptr::null(),
                )
            };
            let (root, child, detached) = (new(c"a"), new(c"b"), new(c"c"));
            ffi::xmlDocSetRootElement(doc, root);
            (*root).children = child;
            (*root).last = child;
            (*child).parent = root;
            assert!(!is_read_only(child));
            let mark = Mark::document(doc);
            let again = Mark::document(doc);
            assert!(is_read_only(child) && !is_read_only(detached));
            let tree = Mark::tree(detached);
            assert!(is_read_only(detached) && tree.is_for(detached));
            drop(mark);
            assert!(is_read_only(root));
            drop(again);
            assert!(!is_read_only(root) && !is_read_only(detached));
            drop(tree);
            assert!(!any());
            ffi::xmlFreeNode(detached);
            ffi::xmlFreeDoc(doc);
        }
    }
}
