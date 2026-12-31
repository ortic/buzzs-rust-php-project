// buzzs-rust-php-project - Copyright (c) 2026 git001 (Aleks)
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Functions whose op array is still in the script cache's shared segment.
//!
//! php-src runs a cached script from the segment, one copy for all
//! processes. Here a process reads the image of a script into memory of its
//! own; of the functions of an application's scripts most are never called,
//! so [`super::decode_in_place`] reads what declaring them takes and leaves
//! each op array ([`crate::zend_execute::OpArray`]: ops, literals,
//! variables, run-time cache) where it is, to be read when something first
//! asks for it.
//!
//! Nothing can see a function without its ops by mistake: [`OpArraySlot`]
//! is the only way to the op array, and its `get` reads it first.
//!
//! The process that compiled a script has the op arrays already. It runs those
//! for the rest of the request (reading them back at once made a request that
//! compiles an application a tenth slower), and leaves the ones nothing asked
//! for to the segment when the request ends ([`Bodies::leave_unasked`]).
//!
//! **Why the bytes are good whenever they are read.** The segment hands out
//! each place once and writes it before the script is published; discarding
//! a script (`opcache_invalidate()`, a changed file) leaves its bytes alone.
//! Only a restart of the segment lets places be written again. It waits for
//! every request that reads the segment, and a request that starts after it
//! drops the units it kept before any code runs, so a running script's
//! functions are never older than the segment. A child of `pcntl_fork()`
//! does not inherit the reader lock and may outlive its parent's request: it
//! gets a copy of the images it may still need ([`copy_images`]). Should
//! anything else read without the lock, it is caught here: the generation of
//! the segment is compared before the bytes are read and again afterwards,
//! as in a sequence lock, and nothing read under another generation is used.
//!
//! **What a late read can find wrong.** When a script is taken from the
//! segment, its declarations are read and checked, the op arrays are not: a
//! defect in one shows when it is first needed, too late to compile the
//! script instead. So the encoder makes the checks on an op array that the
//! reader makes, and stores no image of a script that fails them; the rest of
//! the format says all the reader needs (an array's layout, say, which it
//! once guessed from the keys, wrongly for some jump tables). A build with
//! debug assertions reads every image back whole when it is made. What is
//! left is an encoder and a reader that disagree after all, or a segment
//! something wrote over: php-src would run what is there, this ends the
//! process ([`lost`]).

use super::codec::{CountedStrings, DResult, DecodeError, Reader, StringTable};
use super::for_all::InImage;
use super::graph;
use super::lists::Lists;
use crate::few::{Few, One};
use crate::func::UserFunction;
use crate::opcode::{Code, DeclTable, ParamInfo};
use crate::types::TypeDecl;
use crate::zend_execute::OpArray;
use crate::zend_opcode::{Blocks, OpBlock};
use std::cell::{Cell, OnceCell, RefCell};
use std::num::NonZeroUsize;
use std::ptr::NonNull;
use std::rc::{Rc, Weak};

/// The bytes of an image in memory that is written again after a restart of
/// the cache it belongs to.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    /// The image ([`super::encode`]'s).
    pub image: NonNull<[u8]>,
    /// The generation of the memory while `image` is what it was.
    pub generation: i64,
    /// Where its readers share what they make of it, if they do.
    pub blocks: Option<Blocks>,
    /// Whether that generation is still the memory's: from before the first
    /// of the bytes is written again it answers `false`.
    pub is_current: fn(i64) -> bool,
}

/// An image read in parts, by all functions of its unit not read yet.
#[derive(Debug)]
pub(super) struct SharedImage {
    place: Place,
    /// A copy of the image, which is read instead ([`copy_images`]).
    own: OnceCell<Box<[u8]>>,
    /// The strings read so far that are not interned.
    counted: CountedStrings,
}

thread_local! {
    /// The images the thread's units may still read from.
    static IMAGES: RefCell<Vec<Weak<SharedImage>>> = const { RefCell::new(Vec::new()) };
}

/// Copies of the images this thread's units have functions in that were not
/// read yet, for a child process about to be made.
#[derive(Debug)]
pub struct ImageCopies(Vec<(Rc<SharedImage>, Box<[u8]>)>);

/// Told of the child processes of requests.
static FORKED: std::sync::OnceLock<fn(i32)> = std::sync::OnceLock::new();

/// Has the owner of the images' memory know of each child process a request
/// makes ([`ImageCopies::discard`]): the code it runs lies there
/// ([`Place::blocks`]).
pub fn set_forked_hook(told: fn(i32)) {
    let _ = FORKED.set(told);
}

/// Copies the images still needed: called before a `fork()`, while the
/// request holds the segment's reader lock, which the child will not have.
#[must_use]
pub fn copy_images() -> ImageCopies {
    php_memlimit::persistent(|| {
        let images = IMAGES.with(|i| i.borrow().iter().filter_map(Weak::upgrade).collect());
        let images: Vec<Rc<SharedImage>> = images;
        let copy = |i: Rc<SharedImage>| {
            let bytes = i.own.get().is_none().then(|| i.bytes(<[u8]>::to_vec))?;
            Some((i, bytes.ok()?.into_boxed_slice()))
        };
        ImageCopies(images.into_iter().filter_map(copy).collect())
    })
}

/// Forgets the images no unit reads from any more.
pub(crate) fn forget_images() {
    IMAGES.with(|i| i.borrow_mut().retain(|i| i.strong_count() != 0));
}

impl ImageCopies {
    /// In the child: its units read from the copies from now on.
    pub fn adopt(self) {
        for (image, bytes) in self.0 {
            let _ = image.own.set(bytes);
        }
    }

    /// In the parent, of the child `pid` if there is one.
    pub fn discard(self, pid: Option<i64>) {
        php_memlimit::persistent(|| drop(self));
        if let (Some(pid), Some(told)) = (pid, FORKED.get()) {
            told(i32::try_from(pid).unwrap_or(0));
        }
    }
}

impl SharedImage {
    /// # Safety
    /// `place.image` can be read, and is not written, while
    /// `place.is_current` answers `true` for the generation; it stays mapped
    /// after that.
    pub(super) unsafe fn new(place: Place) -> Rc<Self> {
        let image = Rc::new(SharedImage {
            place,
            own: OnceCell::new(),
            counted: CountedStrings::default(),
        });
        IMAGES.with(|i| {
            let mut images = i.borrow_mut();
            if images.len() == images.capacity() {
                images.retain(|i| i.strong_count() != 0);
            }
            php_memlimit::lasting(|| images.push(Rc::downgrade(&image)));
        });
        image
    }

    /// The memory its readers share, unless a copy is read, which outlives
    /// the generation.
    pub(super) fn blocks(&self) -> Option<Blocks> {
        self.place.blocks.filter(|_| self.own.get().is_none())
    }

    /// The lists of its unit that a reader shared.
    pub(super) fn lists(&self) -> Option<Lists> {
        // (The functions among them need one.)
        if !crate::fun::has_table() {
            return None;
        }
        let block = (self.blocks()?.find)(self.key())?;
        // SAFETY: `find` gives what `share_lists` made of the same image,
        // which stays as the image does.
        Some(unsafe { Lists::at(block) })
    }

    /// Shares the lists of its unit, if there is room.
    pub(super) fn share_lists(&self, lists: &Lists) -> Option<Lists> {
        lists.share(self.place.generation, self.key(), self.blocks()?)
    }

    /// What the lists are found by: the address of the image. (An op array's
    /// is that of its bytes, which are not the first.)
    pub(super) fn key(&self) -> usize {
        self.place.image.cast::<u8>().addr().get()
    }

    /// Runs `f` on the string table and the body of the image; an error when
    /// the memory was given up before `f` was done.
    pub(super) fn read<R>(
        &self,
        f: impl FnOnce(StringTable<'_>, &[u8], &CountedStrings) -> DResult<R>,
    ) -> DResult<R> {
        self.bytes(|image| {
            let (table, body) = super::unframe(image)?;
            let mut table = StringTable::new(table)?;
            if self.own.get().is_none() {
                // SAFETY: the segment's bytes, as `new`'s contract has it:
                // they are written again only after a restart, and no string
                // of a request, or of a unit kept from one, is looked at
                // after that (the units are dropped first, and dropping an
                // uncounted string does not touch it). It is not a permanent
                // string, so no cache keeps its address. (A child of
                // `pcntl_fork()` that lives on past a restart has the same
                // strings changed under it with php-src.)
                table = unsafe { table.in_place() };
            }
            f(table, body, &self.counted)
        })?
    }

    /// Runs `f` on the bytes of the image; an error when the memory was
    /// given up before `f` was done.
    fn bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> DResult<R> {
        const GONE: DecodeError = DecodeError("the cache was restarted under its reader");
        if let Some(own) = self.own.get() {
            return Ok(f(own));
        }
        let current = || (self.place.is_current)(self.place.generation);
        if !current() {
            return Err(GONE);
        }
        // SAFETY: `new`'s contract: the image is what it was, and stays so
        // while the generation does. (A process without the reader lock can
        // see it change in between: every access is checked against the
        // bounds taken here, and the result is not used, see below.)
        let image = unsafe { self.place.image.as_ref() };
        let r = f(image);
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        if current() {
            Ok(r)
        } else {
            Err(GONE)
        }
    }
}

/// What an op array shares with the rest of its unit, which its encoded form
/// leaves out.
#[derive(Debug)]
pub(super) struct Shared {
    /// The functions and classes its code declares.
    pub(super) decls: Option<crate::func::Handle<DeclTable>>,
    /// Its function's parameters and return type.
    pub(super) arg_info: Few<ParamInfo>,
    pub(super) return_type: Option<One<TypeDecl>>,
}

/// An op array not read yet.
#[derive(Debug)]
pub(super) struct Stored {
    pub(super) image: Rc<SharedImage>,
    /// Its bytes within the image's body.
    pub(super) at: u32,
    pub(super) len: u32,
    pub(super) shared: Shared,
    /// The function whose static variables it binds, or null.
    pub(super) statics_of: *const UserFunction,
}

impl Stored {
    pub(super) fn read(self) -> DResult<Box<OpArray>> {
        let Stored {
            image,
            at,
            len,
            shared,
            statics_of,
        } = self;
        image.read(|table, body, counted| {
            let (at, len) = (at as usize, len as usize);
            let bytes = body
                .get(at..at.saturating_add(len))
                .ok_or(DecodeError("truncated"))?;
            let mut r = Reader::asking(table, bytes, counted, false);
            let blocks = image.blocks();
            let key = bytes.as_ptr().addr();
            let block = blocks.and_then(|b| (b.find)(key));
            // SAFETY: `find` gives what `share` made of the same bytes, which
            // stays as the image does.
            let block = block.and_then(|b| unsafe { OpBlock::shared(b) });
            let kept = php_runtime::kept_array_count();
            let mut oa = graph::decode_op_array(&mut r, shared, block)?;
            r.expect_end()?;
            if let Some(memory) = blocks.filter(|_| !oa.block.is_shared()) {
                if let Some(shared) = oa.block.share(image.place.generation, key, memory) {
                    let own = std::mem::replace(&mut oa.block, shared);
                    // SAFETY: nothing has seen the op array yet.
                    unsafe { own.free(kept) };
                }
            }
            oa.statics_of = statics_of;
            Ok(oa)
        })
    }
}

/// An op array read back, or left in the image.
pub(super) enum Body {
    Made(Box<OpArray>),
    Stored(Stored),
}

impl Body {
    /// Its static variables are those of the function `owner`.
    pub(super) fn belongs_to(&mut self, owner: *const UserFunction) {
        match self {
            Body::Made(oa) => oa.statics_of = owner,
            Body::Stored(s) => s.statics_of = owner,
        }
    }

    pub(super) fn into_slot(self) -> OpArraySlot {
        let slot = OpArraySlot::default();
        match self {
            Body::Made(oa) => slot.unasked.put(Unasked::Made(oa)),
            Body::Stored(s) => slot.unasked.put(Unasked::Stored(Box::new(s))),
        }
        slot
    }
}

/// An address without its `BIT`.
fn without<const BIT: usize>(at: NonZeroUsize) -> NonZeroUsize {
    NonZeroUsize::new(at.get() & !BIT).unwrap_or(at)
}

/// An op array nothing has asked for: nothing has its address.
enum Unasked {
    /// Compiled in this process, or read with its unit.
    Made(Box<OpArray>),
    /// Still in the script cache's segment.
    Stored(Box<Stored>),
}

/// [`Unasked`] or nothing, in one word: the address of either, a multiple of 8,
/// and in its lowest bit which one it is ([`UnaskedCell::MADE`]). Or, in memory
/// all processes read, that of an [`InImage`], with [`UnaskedCell::FOR_ALL`]:
/// then the word stays as it is. (A process has one for every function it
/// knows, tens of thousands.)
#[derive(Default)]
struct UnaskedCell(Cell<Option<NonNull<u8>>>);

impl UnaskedCell {
    const MADE: usize = 1;
    const FOR_ALL: usize = 2;

    fn is_for_all(&self) -> bool {
        self.0
            .get()
            .is_some_and(|p| p.addr().get() & Self::FOR_ALL != 0)
    }

    fn in_image(&self) -> Option<&InImage> {
        let p = self.0.get().filter(|_| self.is_for_all())?;
        // SAFETY: with the bit, that of one in the block this lies in.
        Some(unsafe { p.map_addr(without::<{ Self::FOR_ALL }>).cast().as_ref() })
    }

    fn is_some(&self) -> bool {
        self.0.get().is_some()
    }

    fn put(&self, unasked: Unasked) {
        const { assert!(align_of::<OpArray>() > 3 && align_of::<Stored>() > 3) };
        drop(self.take());
        self.0.set(Some(match unasked {
            Unasked::Made(oa) => NonNull::from(Box::leak(oa))
                .cast::<u8>()
                .map_addr(|a| a | Self::MADE),
            Unasked::Stored(s) => NonNull::from(Box::leak(s)).cast(),
        }));
    }

    fn take(&self) -> Option<Unasked> {
        // (Memory all processes read has empty ones too: those of functions
        // without a body. Not even that is written there again.)
        let p = self.0.get()?;
        if self.is_for_all() {
            return None;
        }
        self.0.set(None);
        Some(match NonZeroUsize::new(p.addr().get() & !Self::MADE) {
            Some(at) if at != p.addr() => {
                // SAFETY: with the bit, the box `put` was given of an `OpArray`,
                // whose address is `at`; the word owned it and is empty now.
                Unasked::Made(unsafe { Box::from_raw(p.with_addr(at).cast().as_ptr()) })
            }
            // SAFETY: as above, without the bit: that of a `Stored`.
            _ => Unasked::Stored(unsafe { Box::from_raw(p.cast().as_ptr()) }),
        })
    }
}

impl Drop for UnaskedCell {
    fn drop(&mut self) {
        drop(self.take());
    }
}

/// The op array of a function on C's ops: there is none (an abstract method,
/// a function compiled for the old ops), it is here, or it is still in the
/// script cache's segment and read when it is asked for.
#[derive(Default)]
pub struct OpArraySlot {
    /// The op array once it was asked for: it stays where it is as long as
    /// the slot, for those who have its address.
    made: OnceCell<Box<OpArray>>,
    /// Until then.
    unasked: UnaskedCell,
}

impl std::fmt::Debug for OpArraySlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.made.get() {
            Some(oa) => oa.fmt(f),
            None if self.is_set() => f.write_str("(not asked for)"),
            None => f.write_str("(none)"),
        }
    }
}

impl OpArraySlot {
    /// Makes an empty slot what `other` is.
    pub(super) fn fill(&self, other: OpArraySlot) {
        debug_assert!(!self.is_set(), "a function has one op array");
        if let Some(unasked) = other.unasked.take() {
            self.unasked.put(unasked);
        }
        if let Some(oa) = other.made.into_inner() {
            let _ = self.made.set(oa);
        }
    }

    /// The op array, if the function has one.
    #[inline]
    pub(crate) fn get(&self) -> Option<&OpArray> {
        match self.made.get() {
            Some(oa) => Some(oa),
            None => self.first(),
        }
    }

    /// [`OpArraySlot::get`] the first time.
    #[cold]
    #[inline(never)]
    fn first(&self) -> Option<&OpArray> {
        if let Some(there) = self.unasked.in_image() {
            return there.op_array();
        }
        let oa = match self.unasked.take()? {
            Unasked::Made(oa) => oa,
            // (Not the request's memory: it stays with the kept unit.)
            Unasked::Stored(stored) => {
                debug_assert!(!crate::Vm::is_preloading(), "preloading reads all");
                crate::kept_heap::of_a_script(|| {
                    php_memlimit::persistent(|| stored.read().unwrap_or_else(|e| lost(&e)))
                })
            }
        };
        Some(&**self.made.get_or_init(|| oa))
    }

    /// The slot of a function all processes read.
    ///
    /// # Safety
    /// `there` stays as long as the slot is looked at.
    pub(super) unsafe fn for_all(there: NonNull<InImage>) -> Self {
        const { assert!(align_of::<InImage>() > 3) };
        let slot = OpArraySlot::default();
        let there = there.cast::<u8>().map_addr(|a| a | UnaskedCell::FOR_ALL);
        slot.unasked.0.set(Some(there));
        slot
    }

    /// Where the op array of a function all processes read is read from.
    pub(super) fn in_image(&self) -> Option<&InImage> {
        self.unasked.in_image()
    }

    /// `f` of where the op array is in an image, while nothing asked for it.
    pub(super) fn stored<R>(&self, f: impl FnOnce(&Stored) -> R) -> Option<R> {
        let unasked = self.unasked.take()?;
        let r = match &unasked {
            Unasked::Stored(stored) => Some(f(stored)),
            Unasked::Made(_) => None,
        };
        self.unasked.put(unasked);
        r
    }

    /// `f` of the op array, if the function has one. It counts as not asked
    /// for afterwards, if it did before: `f` keeps no address of it.
    pub(super) fn look<R>(&self, f: impl FnOnce(&OpArray) -> R) -> Option<R> {
        if self.made.get().is_none() && !self.unasked.is_for_all() {
            match self.unasked.take()? {
                Unasked::Made(oa) => {
                    let r = f(&oa);
                    self.unasked.put(Unasked::Made(oa));
                    return Some(r);
                }
                stored @ Unasked::Stored(_) => self.unasked.put(stored),
            }
        }
        self.get().map(f)
    }

    /// Whether the function has an op array, without reading it.
    pub(crate) fn is_set(&self) -> bool {
        self.made.get().is_some() || self.unasked.is_some()
    }

    /// Whether the op array is in an image, to be read when it is asked for.
    #[cfg(test)]
    pub(super) fn is_left(&self) -> bool {
        let unasked = self.unasked.take();
        let is = matches!(unasked, Some(Unasked::Stored(_)));
        if let Some(u) = unasked {
            self.unasked.put(u);
        }
        is
    }

    /// Drops the op array if it is here and nothing asked for it, to be read
    /// from the `len` bytes at `at` of the body of `image`.
    fn leave_unasked(&self, image: &Rc<SharedImage>, at: u32, len: u32) {
        let left = match self.unasked.take() {
            Some(Unasked::Made(oa)) => Unasked::Stored(Box::new(Stored {
                image: image.clone(),
                at,
                len,
                shared: Shared {
                    decls: oa.decls.clone(),
                    arg_info: oa.arg_info.clone(),
                    return_type: oa.return_type.clone(),
                },
                statics_of: oa.statics_of,
            })),
            Some(stored) => stored,
            None => return,
        };
        self.unasked.put(left);
    }

    /// Gives the function its op array; `oa` back when it has one.
    pub(crate) fn set(&self, oa: Box<OpArray>) -> Result<(), Box<OpArray>> {
        if self.is_set() {
            return Err(oa);
        }
        self.unasked.put(Unasked::Made(oa));
        Ok(())
    }
}

/// Where the op arrays of a unit are in the image it was encoded to.
#[derive(Debug, Default)]
pub struct Bodies(Vec<(crate::func::Handle<Code>, u32, u32)>);

impl Bodies {
    /// Notes that the op array of `code` is the `len` bytes at `at` of the
    /// image's body. (Past what `u32` holds it is not noted: it stays.)
    pub(super) fn note(&mut self, code: &crate::func::Handle<Code>, at: usize, len: usize) {
        if let (Ok(at), Ok(len)) = (u32::try_from(at), u32::try_from(len)) {
            self.0.push((code.clone(), at, len));
        }
    }

    /// Leaves the op arrays nothing asked for since the unit was compiled to
    /// the image, `place`: a process needs a third of an application's.
    ///
    /// # Safety
    /// As [`super::decode_in_place`], and `place.image` is the image these
    /// are the places of ([`super::encode_in_two`]).
    pub unsafe fn leave_unasked(self, place: Place) {
        // (They are the script cache's, not the request's.)
        crate::kept_heap::of_a_script(|| {
            php_memlimit::persistent(|| {
                // SAFETY: the caller's.
                let image = unsafe { SharedImage::new(place) };
                for (code, at, len) in self.0 {
                    code.zend.leave_unasked(&image, at, len);
                }
            });
        });
    }
}

/// An op array that cannot be read when it is needed: see the module's text.
/// (`php -S` collects what a request writes to this descriptor, so the message
/// shows in the other SAPIs only.)
#[cold]
pub(super) fn lost(e: &DecodeError) -> ! {
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "Fatal Error Opcache: a cached function cannot be read ({e})"
    );
    std::process::abort()
}
