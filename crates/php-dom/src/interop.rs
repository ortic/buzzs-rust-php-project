// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Raw interoperability with other libxml2-based extensions
//! (`php_libxml_import_node` / `php_dom_create_object` equivalents), used
//! by the XSL binding's `DomAccess` provider and similar consumers.
//!
//! Pointers are exchanged as `NonNull<c_void>` (`xmlDoc*` / `xmlNode*`)
//! so that crates with their own libxml2 FFI declarations can cast them.

use std::any::Any;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::rc::Rc;

use crate::ffi;
use php_libxml::tree::SharedDocument;

use crate::object::{DocInner, Node};
use crate::raw::{cs, Ns, N};

impl Node {
    /// The `xmlNode*` behind this handle (`None` when unbound).
    pub fn raw_node(&self) -> Option<NonNull<c_void>> {
        self.n().and_then(|n| NonNull::new(n.p().cast()))
    }

    /// Whether the handle wraps a document node.
    pub fn is_document_node(&self) -> bool {
        self.n().is_some_and(N::is_doc)
    }

    /// The owner `xmlDoc*` plus an object that keeps the document alive
    /// while held (`None` for unbound or detached document-less nodes).
    pub fn raw_document(&self) -> Option<(NonNull<c_void>, Rc<dyn Any>)> {
        let n = self.n()?;
        let doc = NonNull::new(n.doc_ptr().cast::<c_void>())?;
        let keep: Rc<dyn Any> = match self.doc_ref() {
            Some(d) => d,
            None => Rc::new(self.clone()),
        };
        Some((doc, keep))
    }

    /// `dom_get_strict_error()` of the node's document.
    pub fn strict_error_checking(&self) -> bool {
        self.doc_ref().is_none_or(|d| d.strict())
    }

    /// Whether the document of this (freshly cloned) document object is
    /// referenced by any other object (`document->refcount > 1`).
    pub fn document_shared(&self) -> bool {
        self.doc_ref().is_some_and(|d| Rc::strong_count(&d) > 2)
    }

    /// The shared-ownership handle of this node's document, switching the
    /// document to shared ownership on first use (`simplexml_import_dom()`
    /// and other cross-model hand-overs). Pin nodes for the other model
    /// with [`SharedDocument::pin`]. `None` for unbound or document-less
    /// nodes.
    pub fn shared_document(&self) -> Option<SharedDocument> {
        if let Some(d) = self.doc_ref() {
            return d.shared_document();
        }
        let n = self.n()?;
        DocInner::lookup(n.doc_ptr()).and_then(|d| d.shared_document())
    }

    /// Keeps `value` alive for as long as this handle exists; it is
    /// released after the node itself (use for nodes of documents owned
    /// by another crate, e.g. an XSLT input copy).
    pub fn attach_keepalive(&self, value: Rc<dyn Any>) {
        self.0.extra.borrow_mut().keepalive.push(value);
    }
}

/// Takes ownership of a libxml2 document (e.g. an XSLT result tree) and
/// returns its document object: `DOMDocument` (or `Dom\XMLDocument` when
/// `modern`), with the PHP class `class` when given (a user subclass; no
/// constructor is run).
///
/// # Safety
/// `doc` must be a valid `xmlDoc*` that nothing else frees.
pub unsafe fn adopt_document(doc: NonNull<c_void>, modern: bool, class: Option<&str>) -> Node {
    let docp = doc.as_ptr().cast::<ffi::xmlDoc>();
    let obj = if modern {
        let (obj, d) = crate::document::instantiate_modern(docp);
        crate::document::convert_to_modern(&d);
        obj
    } else {
        let d = DocInner::new(docp);
        let n = N::from_doc(docp).expect("non-null document");
        Node::wrap_with_doc(n, Some(d))
    };
    if let Some(c) = class {
        obj.set_class_name(c.to_string());
    }
    obj
}

/// The document object for a tree shared by another object model
/// (`dom_import_simplexml()` on a document, an XSLT result handed over as
/// a [`SharedDocument`]): the existing one when php-dom already has a
/// reference object for this `xmlDoc`, otherwise a new one (`DOMDocument`,
/// or `Dom\XMLDocument` when `modern`, with PHP class `class` if given).
pub fn adopt_shared_document(shared: SharedDocument, modern: bool, class: Option<&str>) -> Node {
    let d = DocInner::new_shared(shared);
    let n = d.n();
    if let Some(existing) = Node::existing(n) {
        return existing;
    }
    if modern && !d.is_modern() {
        crate::document::set_xml_class(&d);
        crate::document::convert_to_modern(&d);
    }
    let obj = Node::wrap_with_doc(n, Some(d));
    if let Some(c) = class {
        obj.set_class_name(c.to_string());
    }
    obj
}

/// The object for a node of a tree shared by another object model
/// (`dom_import_simplexml()`): the existing handle if there is one,
/// otherwise a new handle whose document is kept alive through `shared`.
/// `None` when `node` is NULL.
///
/// # Safety
/// `node` must be a live node of `shared`'s document.
pub unsafe fn wrap_shared_node(shared: &SharedDocument, node: *mut c_void) -> Option<Node> {
    let n = N::new(node.cast())?;
    if let Some(existing) = Node::existing(n) {
        return Some(existing);
    }
    let d = DocInner::new_shared(shared.clone());
    Some(Node::wrap_with_doc(n, Some(d)))
}

/// The object for a node of a live document (`php_dom_create_object`):
/// the existing handle if there is one.
///
/// # Safety
/// `node` must be a valid `xmlNode*` (or `xmlAttr*`) that stays alive while
/// the handle exists; for documents not owned by this crate, attach a
/// keep-alive with [`Node::attach_keepalive`].
pub unsafe fn wrap_raw_node(node: NonNull<c_void>) -> Node {
    let n = N::new(node.as_ptr().cast()).expect("non-null node");
    Node::wrap(n)
}

/// A `DOMNameSpaceNode` for the declaration `prefix`/`href` on `parent`
/// (an `XPath` namespace node handed to a callback).
pub fn namespace_node(parent: &Node, prefix: Option<&[u8]>, href: &[u8]) -> Option<Node> {
    let parent_n = parent.n()?;
    let h = cs(href);
    let p = prefix.map(cs);
    // SAFETY: a temporary unlinked namespace record (built by hand, as
    // xmlNewNs() refuses the reserved `xml` prefix), copied by
    // fake_ns_node_ptr and freed right after.
    unsafe {
        let tmp = crate::object::alloc_ns();
        let ns = Ns::new(tmp)?;
        (*tmp).type_ = ffi::XML_LOCAL_NAMESPACE;
        (*tmp).href = ffi::xmlStrdup(h.as_ptr().cast());
        (*tmp).prefix = p
            .as_ref()
            .map_or(ptr::null(), |c| ffi::xmlStrdup(c.as_ptr().cast()));
        let fake = crate::xpath::fake_ns_node_ptr(Some(parent_n), ns, ptr::null_mut());
        ffi::xmlFreeNs(tmp);
        Some(Node::wrap_namespace(fake, Some(parent.clone())))
    }
}
