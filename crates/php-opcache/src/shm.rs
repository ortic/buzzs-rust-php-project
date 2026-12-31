// Derived from php-src ext/opcache/zend_shared_alloc.c, ext/opcache/shared_alloc_mmap.c,
// ext/opcache/zend_accelerator_hash.c, ext/opcache/ZendAccelerator.c.
//   Copyright © The PHP Group and Contributors.
//   Authors: Andi Gutmans <andi@php.net>
//            Zeev Suraski <zeev@php.net>
//            Stanislav Malyshev <stas@zend.com>
//            Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! opcache's shared memory: one anonymous `MAP_SHARED` segment of
//! `opcache.memory_consumption` bytes, mapped once a process at module
//! startup, so that every process forked afterwards (a pre-forking
//! server's workers, `pcntl_fork()`) and every thread uses the same one.
//! It holds what `zend_accel_shared_globals` and `zend_smm_shared_globals`
//! hold in php-src: the counters, the restart state, the memory accounting
//! and the script hash table (`zend_accelerator_hash.c`).
//!
//! The segment lives as long as a process maps it; the kernel frees it
//! when the last one exits. A restart empties it in place.
//!
//! Changes take the lock file's write lock on byte 0
//! (`zend_shared_alloc_lock`). A request becomes a reader of the segment
//! only at its startup, holding a read lock on byte 1 until its shutdown
//! (`accel_reader_enter`); a restart takes the write lock on that byte
//! (`accel_restart_begin`), so it waits for the readers, and requests wait
//! at their startup while it runs. The lock file is a memfd, else
//! an `O_TMPFILE` or an unlinked `.ZendSem.XXXXXX` in
//! `opcache.lockfile_path` (`zend_shared_alloc_create_lock`).
//!
//! # Memory accounting
//!
//! `opcache_get_status()` reports the memory as php-src counts it, so the
//! segment charges every allocation at php-src's size:
//!
//! * at startup, the shared globals (`SHARED_GLOBALS_SIZE`), the interned
//!   strings buffer (`opcache.interned_strings_buffer` MiB, or one table
//!   slot without one) and the script hash table (`HASH_SLOT_SIZE` bytes a
//!   slot: an 8-byte bucket pointer and a 32-byte `zend_accel_hash_entry`);
//! * each cached script, the size its persisted copy takes.
//!
//! The records this module keeps for those objects are smaller than
//! php-src's; they are placed in the same segment, so what is charged
//! always covers them.
//!
//! # Bytecode payloads
//!
//! A script may also carry a *payload*: its compiled form, serialized by
//! the caller, so another process (or thread) decodes it instead of
//! compiling the source again (`zend_persist_script` stands in the same
//! place in php-src). Payloads live in a region mapped after the accounted
//! part of the segment and are never charged: every figure that
//! `opcache_get_status()` reports is the same with or without them. A
//! restart empties the region with the rest. A payload that does not fit is
//! simply not stored; the script is then compiled by each process, as
//! before.
//!
//! The same region holds the *preload image* (`ZCSG(preload_script)`): the
//! serialized declarations an `opcache.preload` script made, stored once by
//! the process that ran the script and decoded by the others. Unlike a
//! payload a restart keeps it, as php-src keeps the preloaded scripts.
//!
//! ref: ext/opcache/zend_shared_alloc.c, ext/opcache/shared_alloc_mmap.c,
//! ext/opcache/zend_accelerator_hash.c, ext/opcache/ZendAccelerator.c
//! (`zend_accel_init_shm`, `zend_accel_schedule_restart`,
//! `accel_is_inactive`, `zend_reset_cache_vars`, `zend_accel_discard_script`)

use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};
use std::sync::Mutex;

#[cfg(not(target_os = "emscripten"))]
use libc::{F_RDLCK, F_UNLCK, F_WRLCK};
#[cfg(target_os = "emscripten")]
const F_RDLCK: libc::c_int = 0;
#[cfg(target_os = "emscripten")]
const F_WRLCK: libc::c_int = 1;
#[cfg(target_os = "emscripten")]
const F_UNLCK: libc::c_int = 2;

/// What php-src charges at startup besides the interned strings buffer and
/// the hash table, each allocation rounded up to 8 bytes:
/// `sizeof(zend_smm_shared_globals)` (80), the segment list (a 32-byte
/// `zend_shared_segment` and the pointer to it), the saved position of the
/// one segment (8) and `sizeof(zend_accel_shared_globals)` (224). With
/// `opcache.interned_strings_buffer=8` and a 16229-slot hash table an empty
/// cache uses 8388608 + 40 × 16229 + 352 = 9038120 bytes.
///
/// PHP 8.5.12 reports 9167944 for the same settings, 8388608 + 48 × 16229 +
/// 344: its shared globals have no `jit_dirty_func_infos` yet, and its hash
/// entry still has the `indirect` member (see [`HASH_SLOT_SIZE`]).
pub const SHARED_GLOBALS_SIZE: usize = 352;

/// The bytes one hash table slot takes: the bucket head (an
/// `atomic_uintptr_t`) and a `zend_accel_hash_entry` (`hash_value`, `key`,
/// `next` and the tagged `data`: 32 bytes since GH-24319 merged `indirect`
/// into `data`).
pub const HASH_SLOT_SIZE: usize = 40;

/// `sizeof(zend_string_table_pos_t)` rounded up to 8: the one interned
/// strings slot `zend_accel_init_shm` allocates without a buffer.
const EMPTY_INTERNED_SLOT: usize = 8;

/// The most bytes the payload region takes, however large
/// `opcache.memory_consumption` is. It is address space only: the pages
/// are committed when a payload is written.
const MAX_PAYLOAD_REGION: usize = 1024 * 1024 * 1024;

/// `MIN_FREE_MEMORY`.
pub const MIN_FREE_MEMORY: usize = 64 * 1024;

/// `ZEND_ALIGNED_SIZE`: allocations are made in multiples of 8 bytes.
#[must_use]
pub const fn aligned(size: usize) -> usize {
    (size + 7) & !7
}

/// `zend_accel_restart_reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RestartReason {
    /// `ACCEL_RESTART_OOM`.
    Oom = 0,
    /// `ACCEL_RESTART_HASH`.
    Hash = 1,
    /// `ACCEL_RESTART_USER`.
    User = 2,
}

impl RestartReason {
    /// The text `zend_accel_schedule_restart` logs.
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            RestartReason::Oom => "out of memory",
            RestartReason::Hash => "hash overflow",
            RestartReason::User => "user",
        }
    }

    fn from_u8(v: u8) -> RestartReason {
        match v {
            1 => RestartReason::Hash,
            2 => RestartReason::User,
            _ => RestartReason::Oom,
        }
    }
}

/// The settings the segment is created with (`ZCG(accel_directives)` at
/// startup).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// `opcache.memory_consumption`, in bytes.
    pub memory_consumption: usize,
    /// `opcache.interned_strings_buffer`, in MiB.
    pub interned_strings_buffer: usize,
    /// `opcache.max_accelerated_files`.
    pub max_accelerated_files: usize,
    /// `opcache.lockfile_path`.
    pub lockfile_path: String,
}

/// A cached script's shared record (`zend_persistent_script`'s
/// `timestamp`, `corrupted` and `dynamic_members`).
#[repr(C)]
#[derive(Debug)]
pub struct SharedScript {
    /// Unique for the life of the segment: a process keeps its compiled
    /// copy under this id, so a script cached again after a restart or an
    /// invalidation is never mistaken for the old one.
    pub id: u64,
    // (What every include of the script reads and writes, side by side.)
    corrupted: AtomicBool,
    timestamp: AtomicI64,
    revalidate: AtomicI64,
    last_used: AtomicI64,
    hits: AtomicU64,
    path: *const u8,
    path_len: usize,
    memory_consumption: usize,
    /// Address of the serialized compiled script in the payload region, or
    /// 0 while there is none. Set once, after `payload_len`.
    payload: AtomicUsize,
    payload_len: AtomicUsize,
}

// SAFETY: the record lives in the shared segment and is only changed
// through atomics, or under the segment lock while no reader holds it
// (a restart); `path` points into the same segment and is never written
// after the record is published.
unsafe impl Sync for SharedScript {}
// SAFETY: as above.
unsafe impl Send for SharedScript {}

impl SharedScript {
    /// The script's full path (`script.filename`).
    #[must_use]
    pub fn path(&self) -> &[u8] {
        // SAFETY: `path` and `path_len` describe bytes copied into the
        // segment when the record was made, never changed afterwards.
        unsafe { std::slice::from_raw_parts(self.path, self.path_len) }
    }

    /// `timestamp` (0 once discarded, and for preloaded scripts: who reads
    /// the 0 of a discarded script finds it [`SharedScript::corrupted`]).
    #[must_use]
    pub fn timestamp(&self) -> i64 {
        self.timestamp.load(Ordering::Acquire)
    }

    /// `corrupted`: discarded, waiting for the next restart.
    #[must_use]
    pub fn corrupted(&self) -> bool {
        self.corrupted.load(Ordering::Acquire)
    }

    /// `dynamic_members.memory_consumption`.
    #[must_use]
    pub fn memory_consumption(&self) -> usize {
        self.memory_consumption
    }

    /// `dynamic_members.hits`.
    #[must_use]
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    /// `dynamic_members.last_used`.
    #[must_use]
    pub fn last_used(&self) -> i64 {
        self.last_used.load(Ordering::Relaxed)
    }

    /// `dynamic_members.revalidate`: when the timestamp is next checked.
    #[must_use]
    pub fn revalidate(&self) -> i64 {
        self.revalidate.load(Ordering::Relaxed)
    }

    /// Sets `dynamic_members.revalidate`.
    pub fn set_revalidate(&self, at: i64) {
        self.revalidate.store(at, Ordering::Relaxed);
    }

    /// Counts a hit at `now` (`dynamic_members.hits++` and `last_used`; as
    /// there, one of two hits counted at the same moment may be lost).
    pub fn record_hit(&self, now: i64) {
        self.last_used.store(now, Ordering::Relaxed);
        count_one(&self.hits);
    }

    /// Sets `last_used` without counting a hit.
    pub fn touch(&self, now: i64) {
        self.last_used.store(now, Ordering::Relaxed);
    }

    /// The serialized compiled script stored with [`Shm::set_payload`],
    /// if any process stored one.
    #[must_use]
    pub fn payload(&self) -> Option<&[u8]> {
        let ptr = self.payload.load(Ordering::Acquire);
        if ptr == 0 {
            return None;
        }
        // SAFETY: `set_payload` copied `payload_len` bytes to `ptr` inside
        // the payload region and published the address last; the bytes are
        // never changed until a restart, which no reader overlaps.
        Some(unsafe {
            std::slice::from_raw_parts(ptr as *const u8, self.payload_len.load(Ordering::Relaxed))
        })
    }
}

/// Adds one to a count, as `persistent_compile_file` counts hits: without
/// a locked instruction, which waits for every load before it. One counted
/// by another process at the same moment may be lost.
fn count_one(n: &AtomicU64) {
    n.store(n.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
}

/// `ZEND_ACCEL_HASH_INDIRECT`: bit 0 of an entry's data marks an indirect
/// entry. A script record is 8-aligned, so the bit is clear in its address.
const INDIRECT: usize = 1;

/// The data of an indirect entry that stands for entry `target`.
const fn indirect_data(target: u32) -> usize {
    ((target as usize) << 1) | INDIRECT
}

/// `zend_accel_hash_indirect_target`: the entry an indirect entry's `data`
/// names.
const fn indirect_target(data: usize) -> u32 {
    // The data of an indirect entry is `indirect_data` of a `u32`.
    #[allow(clippy::cast_possible_truncation)]
    {
        (data >> 1) as u32
    }
}

/// `zend_accel_hash_entry`, with links as indexes into the entry array
/// (1-based; 0 ends a chain).
///
/// Everything but `data` is immutable once the entry is published, until a
/// restart reuses all entries (when no reader is left).
#[repr(C)]
struct Entry {
    hash_value: u64,
    key: *const u8,
    key_len: u32,
    next: u32,
    /// The script's address (a direct entry) or, with [`INDIRECT`] set, the
    /// entry this key stands for (an indirect one). The kind and the value
    /// are one word, published by one store: a reader, which does not take
    /// the lock, never sees one without the other (GH-24319).
    data: AtomicUsize,
}

// The segment charges php-src's 40 bytes a slot; a 4-byte head and this
// record must fit in them.
const _: () = assert!(std::mem::size_of::<Entry>() + 4 <= HASH_SLOT_SIZE);

impl Entry {
    /// `zend_accel_hash_load_data`.
    fn load_data(&self) -> usize {
        self.data.load(Ordering::Acquire)
    }

    /// `zend_accel_hash_store_data`.
    fn store_data(&self, data: usize) {
        self.data.store(data, Ordering::Release);
    }

    fn key(&self) -> &[u8] {
        // SAFETY: an entry's key was copied into the segment before the
        // entry was linked, and stays there until a restart.
        unsafe { std::slice::from_raw_parts(self.key, self.key_len as usize) }
    }
}

/// What [`Shm::hash_update`] makes a key stand for.
#[derive(Debug, Clone, Copy)]
enum Target {
    /// A script record: the key's entry is, or leads to, a direct one.
    Script(*const SharedScript),
    /// The entry with this index: the key's entry becomes an indirect one.
    Entry(u32),
}

/// Why [`Shm::hash_update`] could not add a new key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateRefused {
    /// No more entries (`zend_accel_hash_update` returns `NULL`).
    Full,
    /// No room for the key's bytes (`accel_new_interned_key` returns
    /// `NULL`).
    NoMemory,
}

/// Header placed directly before each uncounted `ZStr` block inside the
/// shared interned-strings buffer (`ZCSG(interned_strings)`).
#[repr(C)]
struct InternHeader {
    /// Byte offset from `istr_buf_start` of the next entry in the hash chain
    /// (`0` ends the chain).
    next: u32,
    /// Total 8-aligned byte length of this record (header + `ZStr` block),
    /// used to walk permanent entries linearly during a restart rehash.
    size: u32,
}

/// The segment's header: `zend_accel_shared_globals` and
/// `zend_smm_shared_globals`.
#[repr(C)]
struct Globals {
    hits: AtomicU64,
    misses: AtomicU64,
    blacklist_misses: AtomicU64,
    oom_restarts: AtomicU64,
    hash_restarts: AtomicU64,
    manual_restarts: AtomicU64,
    start_time: AtomicI64,
    last_restart_time: AtomicI64,
    force_restart_time: AtomicI64,
    accelerator_enabled: AtomicBool,
    restart_pending: AtomicBool,
    restart_reason: AtomicU8,
    cache_status_before_restart: AtomicBool,
    restart_in_progress: AtomicBool,
    /// `ZSMMG(memory_exhausted)`.
    memory_exhausted: AtomicBool,
    /// `ZSMMG(wasted_shared_memory)`.
    wasted: AtomicU64,
    /// The memory charged so far, at php-src's sizes.
    charged: AtomicU64,
    /// [`Globals::charged`] after startup: what a restart goes back to
    /// (`zend_shared_alloc_restore_state`).
    charged_at_startup: u64,
    /// The next free byte of the segment, as an offset.
    top: AtomicU64,
    /// [`Globals::top`] after startup.
    top_at_startup: u64,
    /// Shared interned-strings buffer (`ZCSG(interned_strings)`).
    istr_buf_start: u64,
    istr_buf_end: u64,
    istr_data_start: u64,
    istr_buckets: u32,
    istr_top: AtomicU64,
    istr_saved_top: AtomicU64,
    istr_count: AtomicU32,
    /// The hash table (`ZCSG(hash)`).
    num_entries: AtomicU32,
    num_direct_entries: AtomicU32,
    max_num_entries: u32,
    /// Offsets of the bucket heads and the entries.
    table: u64,
    entries: u64,
    /// The id the next cached script gets.
    next_id: AtomicU64,
    /// The next free byte of the payload region, as an offset from the
    /// segment's start; the region is `payload_start..payload_end`.
    payload_top: AtomicU64,
    payload_start: u64,
    payload_end: u64,
    /// What a restart sets [`Globals::payload_top`] back to: the end of the
    /// preload image (`ZCSG(preload_script)` survives a restart), or
    /// `payload_start` without one.
    payload_keep: AtomicU64,
    /// The table of the shared blocks ([`Shm::share_block`]): where it is and
    /// its places, 0 or [`BLOCK_SLOTS`]; how many are taken.
    blocks: u64,
    block_slots: u32,
    num_blocks: AtomicU32,
    /// The next of [`Shm::numbers`]; a restart does not set it back.
    next_number: AtomicU32,
    /// The next of [`Shm::function_numbers`]; 1 again once the blocks that
    /// have the functions are given up.
    next_function: AtomicU32,
    /// The processes [`Shm::forked`] was told of, or 0.
    children: [AtomicI32; 64],
    /// Counts the changes of what a key leads to ([`Shm::changes`]).
    changes: AtomicU64,
    /// Address and length of the preload image in the payload region, or
    /// address 0 while there is none. The address is set last.
    preload: AtomicUsize,
    preload_len: AtomicUsize,
}

/// Whether there is a process `pid` (0: none).
fn process_is_there(pid: i32) -> bool {
    // SAFETY: signal 0 is none; it only asks.
    pid != 0 && (unsafe { libc::kill(pid, 0) } == 0 || last_errno() == libc::EPERM)
}

/// The places of the table of shared blocks: more than the functions a
/// large application runs.
const BLOCK_SLOTS: u32 = 1 << 16;

/// A place of the table of shared blocks: what the block is for (0: free;
/// set last) and its address.
#[repr(C)]
struct BlockSlot {
    key: AtomicU64,
    block: AtomicU64,
}

/// opcache's shared segment.
#[derive(Debug)]
pub struct Shm {
    base: *mut u8,
    /// The accounted part of the mapping: `opcache.memory_consumption`.
    size: usize,
    /// `size` plus the payload region.
    map_size: usize,
    lock_fd: i32,
    /// `ZCG(accel_directives).memory_consumption`.
    memory_consumption: usize,
    /// The threads of one process take the file lock one at a time
    /// (`zts_lock`): `fcntl` locks belong to the process.
    thread_lock: Mutex<()>,
    /// The threads of this process that use the segment
    /// (`accel_zts_readers`): the process holds the reader lock (byte 1)
    /// whenever the count is not zero.
    readers: AtomicI32,
    /// `accel_zts_readers_mutex`: serializes the count's 0 <-> 1
    /// transitions and a restart.
    readers_lock: Mutex<()>,
    /// `accel_zts_next_warning`: when the next "Restart delayed" warning
    /// is due.
    next_warning: AtomicI64,
    /// Whether the payload region is kept from being written
    /// ([`Shm::protect`]).
    protected: AtomicBool,
}

// SAFETY: the segment is shared memory meant to be used by every thread
// and process at once: its header is atomics, and everything else is
// written under the segment lock (see the module docs).
unsafe impl Send for Shm {}
// SAFETY: as above.
unsafe impl Sync for Shm {}

/// Why the segment could not be set up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupError {
    /// `mmap` failed (`no_memory_bailout`).
    Map(String),
    /// The lock file could not be created.
    Lock(String),
    /// The shared globals and interned strings buffer do not fit
    /// ("Insufficient shared memory for interned strings buffer!").
    InternedStrings(usize),
    /// The hash table does not fit ("Insufficient shared memory!").
    Hash,
}

/// Why [`Shm::add_script`] did not store a script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddRefused {
    /// No more entries in the hash table.
    HashFull,
    /// The script does not fit (`SHARED_ALLOC_FAILED`).
    OutOfMemory {
        /// The script's size.
        size: usize,
        /// The memory left.
        free: usize,
    },
}

/// What [`Shm::add_script`] did.
#[derive(Debug)]
pub enum Added<'a> {
    /// The script is now cached.
    Stored(&'a SharedScript),
    /// Another process stored it first; that copy is kept
    /// ("prefer the script already stored in SHM").
    Existing(&'a SharedScript),
}

/// Holds the segment lock (`zend_shared_alloc_lock`) until dropped.
pub struct Locked<'a> {
    shm: &'a Shm,
    _thread: std::sync::MutexGuard<'a, ()>,
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        self.shm.fcntl(libc::F_SETLK, F_UNLCK, 0);
    }
}

/// Holds what `accel_restart_begin` took until dropped
/// (`accel_restart_end`): the write lock on the reader byte, then the
/// readers mutex.
struct RestartGuard<'a> {
    shm: &'a Shm,
    _serial: std::sync::MutexGuard<'a, ()>,
}

impl Drop for RestartGuard<'_> {
    fn drop(&mut self) {
        let _ = self.shm.fcntl_once(libc::F_SETLK, F_UNLCK, 1);
        self.shm.next_warning.store(0, Ordering::Relaxed);
    }
}

/// An error php-src reports with `ACCEL_LOG_ERROR`: once logged
/// ([`LogEvent::Error`]) it leaves the request's startup (`zend_bailout()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bailout;

/// A `struct flock` for lock type `kind` on byte `start` of the lock file.
fn flock_byte(kind: i32, start: i64) -> libc::flock {
    // SAFETY: `struct flock` is plain integers, for which all zeroes is a
    // value.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    // The lock types and `SEEK_SET` are 0, 1 and 2.
    #[allow(clippy::cast_possible_truncation)]
    {
        fl.l_type = kind as libc::c_short;
        fl.l_whence = libc::SEEK_SET as libc::c_short;
    }
    fl.l_start = start;
    fl.l_len = 1;
    fl
}

/// `errno` after a failed system call.
fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// `strerror(errno)`.
fn strerror(errno: i32) -> String {
    // SAFETY: `strerror` returns a NUL-terminated string for any number.
    unsafe { std::ffi::CStr::from_ptr(libc::strerror(errno)) }
        .to_string_lossy()
        .into_owned()
}

/// `tsrm_thread_id()`: the calling thread, as the "Stuck count" warning
/// of a thread-safe build names it.
#[must_use]
pub fn thread_id() -> u64 {
    // SAFETY: `pthread_self` has no preconditions.
    let id = unsafe { libc::pthread_self() };
    id as u64
}

/// `time(NULL)`.
fn wall_clock() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

impl std::fmt::Debug for Locked<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Locked")
    }
}

/// The first of `count` numbers in a row from `numbers`, the next one to give.
fn in_a_row(numbers: &AtomicU32, count: u32) -> Option<u32> {
    let next = |at: u32| at.checked_add(count).filter(|&end| end < u32::MAX);
    let mut at = numbers.load(Ordering::Relaxed);
    loop {
        match numbers.compare_exchange_weak(at, next(at)?, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(first) => return Some(first),
            Err(now) => at = now,
        }
    }
}

impl Shm {
    /// `zend_shared_alloc_startup` and `zend_accel_init_shm`: maps the
    /// segment and sets up the shared globals and the hash table, at
    /// `now` (`ZCSG(start_time)`).
    ///
    /// # Errors
    /// Why it could not be set up; php-src treats each as fatal.
    pub fn startup(config: &Config, now: i64) -> Result<Shm, StartupError> {
        let size = config.memory_consumption;
        let mut map_size = size.saturating_add(size.min(MAX_PAYLOAD_REGION));
        // SAFETY: an anonymous shared mapping; the arguments are valid and
        // the result is checked.
        let mut base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            // Without room for payloads: scripts are compiled per process.
            map_size = size;
            // SAFETY: as above.
            base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    map_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                    -1,
                    0,
                )
            };
        }
        if base == libc::MAP_FAILED {
            return Err(StartupError::Map(
                std::io::Error::last_os_error().to_string(),
            ));
        }
        let lock_fd = match create_lock(&config.lockfile_path) {
            Ok(fd) => fd,
            Err(e) => {
                // SAFETY: the mapping made above, not yet shared.
                unsafe { libc::munmap(base, map_size) };
                return Err(StartupError::Lock(e));
            }
        };
        let shm = Shm {
            base: base.cast(),
            size,
            map_size,
            lock_fd,
            memory_consumption: size,
            thread_lock: Mutex::new(()),
            readers: AtomicI32::new(0),
            readers_lock: Mutex::new(()),
            next_warning: AtomicI64::new(0),
            protected: AtomicBool::new(false),
        };
        shm.init(config, now)?;
        Ok(shm)
    }

    fn init(&self, config: &Config, now: i64) -> Result<(), StartupError> {
        let globals_size = if config.interned_strings_buffer > 0 {
            SHARED_GLOBALS_SIZE + config.interned_strings_buffer * 1024 * 1024
        } else {
            SHARED_GLOBALS_SIZE + EMPTY_INTERNED_SLOT
        };
        if globals_size > self.memory_consumption {
            return Err(StartupError::InternedStrings(globals_size));
        }
        let hash_size = crate::accel_hash_size(config.max_accelerated_files);
        let max = u32::try_from(hash_size).map_err(|_| StartupError::Hash)?;
        let charged = globals_size + hash_size * HASH_SLOT_SIZE;
        if charged > self.memory_consumption {
            return Err(StartupError::Hash);
        }
        // The records: header, optional interned-strings buffer, then script
        // hash bucket heads and entries.
        let header = aligned(std::mem::size_of::<Globals>());
        let istr_buf_start = header;
        let (istr_buf_end, istr_data_start, istr_buckets) = if config.interned_strings_buffer > 0 {
            let buf_bytes = config.interned_strings_buffer * 1024 * 1024;
            // `zend_hash_next_power_of_2` (decrement first, so an exact
            // power of two keeps its size).
            let mask = config
                .interned_strings_buffer
                .saturating_mul(32 * 1024)
                .next_power_of_two();
            let buckets = u32::try_from(mask).unwrap_or(1 << 20);
            let table_bytes = aligned((buckets as usize) * 4);
            if table_bytes >= buf_bytes {
                return Err(StartupError::InternedStrings(globals_size));
            }
            (
                istr_buf_start + buf_bytes,
                istr_buf_start + table_bytes,
                buckets,
            )
        } else {
            (istr_buf_start, istr_buf_start, 0)
        };
        let table = istr_buf_end;
        let entries = aligned(table + hash_size * 4);
        let top = aligned(entries + hash_size * std::mem::size_of::<Entry>());
        if top > self.size {
            return Err(StartupError::Hash);
        }
        let region = self.map_size - self.size;
        let blocks = aligned(self.size);
        let table_bytes = BLOCK_SLOTS as usize * std::mem::size_of::<BlockSlot>();
        let (block_slots, payload_start) = if region >= 16 * table_bytes {
            (BLOCK_SLOTS, blocks + table_bytes)
        } else {
            (0, self.size)
        };
        // SAFETY: the segment is at least `top` bytes, freshly mapped
        // (zeroed) and not yet shared: nothing else reads it.
        unsafe {
            self.base.cast::<Globals>().write(Globals {
                hits: AtomicU64::new(0),
                misses: AtomicU64::new(0),
                blacklist_misses: AtomicU64::new(0),
                oom_restarts: AtomicU64::new(0),
                hash_restarts: AtomicU64::new(0),
                manual_restarts: AtomicU64::new(0),
                start_time: AtomicI64::new(now),
                last_restart_time: AtomicI64::new(0),
                force_restart_time: AtomicI64::new(0),
                accelerator_enabled: AtomicBool::new(true),
                restart_pending: AtomicBool::new(false),
                restart_reason: AtomicU8::new(0),
                cache_status_before_restart: AtomicBool::new(false),
                restart_in_progress: AtomicBool::new(false),
                memory_exhausted: AtomicBool::new(false),
                wasted: AtomicU64::new(0),
                charged: AtomicU64::new(charged as u64),
                charged_at_startup: charged as u64,
                top: AtomicU64::new(top as u64),
                top_at_startup: top as u64,
                istr_buf_start: istr_buf_start as u64,
                istr_buf_end: istr_buf_end as u64,
                istr_data_start: istr_data_start as u64,
                istr_buckets,
                istr_top: AtomicU64::new(istr_data_start as u64),
                istr_saved_top: AtomicU64::new(istr_data_start as u64),
                istr_count: AtomicU32::new(0),
                num_entries: AtomicU32::new(0),
                num_direct_entries: AtomicU32::new(0),
                max_num_entries: max,
                table: table as u64,
                entries: entries as u64,
                next_id: AtomicU64::new(1),
                payload_top: AtomicU64::new(payload_start as u64),
                payload_start: payload_start as u64,
                payload_end: self.map_size as u64,
                payload_keep: AtomicU64::new(payload_start as u64),
                blocks: blocks as u64,
                block_slots,
                num_blocks: AtomicU32::new(0),
                next_number: AtomicU32::new(1 << 31),
                next_function: AtomicU32::new(1),
                children: [const { AtomicI32::new(0) }; 64],
                changes: AtomicU64::new(0),
                preload: AtomicUsize::new(0),
                preload_len: AtomicUsize::new(0),
            });
        }
        Ok(())
    }

    fn g(&self) -> &Globals {
        // SAFETY: `init` wrote the header at the segment's start; it lives
        // as long as the mapping, and is only changed through atomics.
        unsafe { &*self.base.cast::<Globals>() }
    }

    fn heads(&self) -> &[AtomicU32] {
        let g = self.g();
        // SAFETY: `init` reserved `max_num_entries` zeroed `u32` heads at
        // `table`; `AtomicU32` has `u32`'s layout.
        unsafe {
            std::slice::from_raw_parts(
                self.base.add(g.table as usize).cast::<AtomicU32>(),
                g.max_num_entries as usize,
            )
        }
    }

    fn entry(&self, idx: u32) -> &Entry {
        // SAFETY: `idx` is 1-based and below `num_entries`, set up by
        // `hash_update` under the lock before it was linked.
        unsafe {
            &*self
                .base
                .add(self.g().entries as usize)
                .cast::<Entry>()
                .add(idx as usize - 1)
        }
    }

    /// # Safety
    /// The caller holds the segment lock, and `idx` is a free or owned
    /// entry slot.
    unsafe fn entry_mut(&self, idx: u32) -> *mut Entry {
        // SAFETY: see the function's contract.
        unsafe {
            self.base
                .add(self.g().entries as usize)
                .cast::<Entry>()
                .add(idx as usize - 1)
        }
    }

    fn fcntl(&self, cmd: i32, kind: i32, start: i64) -> bool {
        loop {
            match self.fcntl_once(cmd, kind, start) {
                Ok(()) => return true,
                Err(libc::EINTR) => {}
                Err(_) => return false,
            }
        }
    }

    /// One `fcntl` lock operation on byte `start` of the lock file, not
    /// repeated when a signal interrupts it; the error number when it
    /// fails.
    fn fcntl_once(&self, cmd: i32, kind: i32, start: i64) -> Result<(), i32> {
        let mut fl = flock_byte(kind, start);
        // SAFETY: a plain `struct flock` on the lock file descriptor.
        if unsafe { libc::fcntl(self.lock_fd, cmd, &raw mut fl) } == -1 {
            Err(last_errno())
        } else {
            Ok(())
        }
    }

    /// `F_GETLK` for a write lock on byte `start`: the lock that would
    /// stop it (`l_type` is `F_UNLCK` when none would), or the error
    /// number. A process's own locks are never reported.
    fn conflicting_lock(&self, start: i64) -> Result<libc::flock, i32> {
        let mut fl = flock_byte(F_WRLCK, start);
        fl.l_pid = -1;
        // SAFETY: a plain `struct flock` query on the lock file descriptor.
        if unsafe { libc::fcntl(self.lock_fd, libc::F_GETLK, &raw mut fl) } == -1 {
            Err(last_errno())
        } else {
            Ok(fl)
        }
    }

    /// `zend_shared_alloc_lock`: the exclusive lock every change takes.
    pub fn lock(&self) -> Locked<'_> {
        let guard = self
            .thread_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.fcntl(libc::F_SETLKW, F_WRLCK, 0);
        Locked {
            shm: self,
            _thread: guard,
        }
    }

    /// `accel_reader_enter`: makes the calling thread a reader of the
    /// segment until [`Shm::reader_leave`]. Only a request's startup calls
    /// it: a request that was not admitted there does not start to use the
    /// segment later (`accel_activate_add` fails). The first reader of a
    /// process takes the read lock on byte 1, and waits for it while
    /// another process restarts the cache (it holds the write lock).
    #[must_use]
    pub fn reader_enter(&self, log: &mut dyn FnMut(LogEvent<'_>)) -> bool {
        self.readers_add(1, log)
    }

    /// `accel_deactivate_sub`: releases the reference
    /// [`Shm::reader_enter`] took.
    pub fn reader_leave(&self) {
        self.readers_add(-1, &mut |_| {});
    }

    /// `accel_zts_readers_add`: adds (+1) or releases (-1) a reference of
    /// the calling thread. `fcntl` locks belong to the process, so they
    /// cannot tell which of its threads use the segment (GH-8739): the
    /// threads are counted, and the process holds the reader lock (byte 1)
    /// whenever the count is not zero. The 0 <-> 1 transitions and a
    /// restart are serialized by `readers_lock`; other changes of the count
    /// are lock-free.
    fn readers_add(&self, delta: i32, log: &mut dyn FnMut(LogEvent<'_>)) -> bool {
        let mut count = self.readers.load(Ordering::SeqCst);
        while count > 0 && count + delta > 0 {
            match self.readers.compare_exchange(
                count,
                count + delta,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(current) => count = current,
            }
        }
        let _serial = self
            .readers_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        count = self.readers.load(Ordering::SeqCst);
        if count == 0 {
            if delta < 0 {
                // Nothing to release: php-src's callers hold `ZCG(counted)`.
                return true;
            }
            // Waits while another process restarts the cache.
            if let Err(errno) = self.fcntl_once(libc::F_SETLKW, F_RDLCK, 1) {
                log(LogEvent::Debug(&format!(
                    "UpdateC(+1):  {} ({errno})",
                    strerror(errno)
                )));
                return false;
            }
        }
        while let Err(current) =
            self.readers
                .compare_exchange(count, count + delta, Ordering::SeqCst, Ordering::SeqCst)
        {
            count = current;
        }
        if count + delta == 0 {
            // The last reader of this process: unlock before another
            // thread may lock again.
            let _ = self.fcntl_once(libc::F_SETLK, F_UNLCK, 1);
        }
        true
    }

    /// `accel_restart_begin`: called under the segment lock. On success
    /// the write lock on byte 1 and `readers_lock` are held until the guard
    /// is dropped (`accel_restart_end`): no process can hold the reader
    /// lock or take it, and no thread of this process can become a reader
    /// (the count is zero and may only grow from zero under the mutex).
    fn restart_begin(
        &self,
        now: i64,
        force_restart_timeout: i64,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) -> Result<Option<RestartGuard<'_>>, Bailout> {
        let serial = self
            .readers_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let readers = self.readers.load(Ordering::SeqCst);
        if readers == 0 && self.fcntl_once(libc::F_SETLK, F_WRLCK, 1).is_ok() {
            return Ok(Some(RestartGuard {
                shm: self,
                _serial: serial,
            }));
        }
        drop(serial);
        if readers == 0 {
            // Readers in other processes: `opcache.force_restart_timeout`
            // kills them, with all their threads.
            self.is_inactive(now, force_restart_timeout, log)?;
        } else {
            let force_at = self.g().force_restart_time.load(Ordering::Relaxed);
            if force_restart_timeout != 0
                && force_at != 0
                && now >= force_at
                && now >= self.next_warning.load(Ordering::Relaxed)
            {
                // Threads cannot be killed and this process must not kill
                // itself: the restart waits for the running requests, new
                // ones run uncached meanwhile.
                log(LogEvent::Warning(&format!(
                    "Restart delayed for {} seconds by {readers} threads of process {} still using the cache",
                    now - force_at + force_restart_timeout,
                    std::process::id()
                )));
                self.next_warning
                    .store(now + force_restart_timeout, Ordering::Relaxed);
            }
        }
        Ok(None)
    }

    /// `accel_is_inactive`: whether no other process holds the reader lock.
    /// Past `opcache.force_restart_timeout` the processes that do are
    /// killed; the next request should then be able to restart the cache.
    fn is_inactive(
        &self,
        now: i64,
        force_restart_timeout: i64,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) -> Result<bool, Bailout> {
        let mut fl = match self.conflicting_lock(1) {
            Ok(fl) => fl,
            Err(errno) => {
                log(LogEvent::Debug(&format!(
                    "UpdateC:  {} ({errno})",
                    strerror(errno)
                )));
                return Ok(false);
            }
        };
        if i32::from(fl.l_type) == F_UNLCK {
            return Ok(true);
        }
        let force_at = self.g().force_restart_time.load(Ordering::Relaxed);
        if force_restart_timeout != 0 && force_at != 0 && now >= force_at {
            log(LogEvent::Warning(&format!(
                "Forced restart at {now} (after {force_restart_timeout} seconds), locked by {}",
                fl.l_pid
            )));
            self.kill_all_lockers(&mut fl, log)?;
        }
        Ok(false)
    }

    /// `kill_all_lockers`: ends each process that holds the reader lock,
    /// with `SIGTERM` first and `SIGKILL` if that was not enough, until
    /// none is left. A process that cannot be ended is an error that leaves
    /// the request's startup.
    fn kill_all_lockers(
        &self,
        fl: &mut libc::flock,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) -> Result<(), Bailout> {
        let g = self.g();
        // So that other processes won't try to force while this one is
        // busy cleaning up.
        g.force_restart_time.store(0, Ordering::Relaxed);
        while fl.l_pid > 0 {
            let pid = fl.l_pid;
            let mut signal = libc::SIGTERM;
            let mut success = false;
            for _ in 0..10 {
                log(LogEvent::Warning(&format!(
                    "Attempting to kill locker {pid}"
                )));
                if php_support::process::kill(pid, signal) != 0 {
                    let errno = last_errno();
                    if errno == libc::ESRCH {
                        // The process died before the signal was sent.
                        success = true;
                        log(LogEvent::Warning(&format!(
                            "Process {pid} died before SIGKILL was sent"
                        )));
                    } else if errno != 0 {
                        log(LogEvent::Warning(&format!(
                            "Failed to send SIGKILL to locker {pid}: {}",
                            strerror(errno)
                        )));
                    }
                    break;
                }
                // Give it a chance to die.
                std::thread::sleep(std::time::Duration::from_millis(20));
                if php_support::process::kill(pid, 0) != 0 {
                    let errno = last_errno();
                    if errno == libc::ESRCH {
                        // The locker no longer exists.
                        success = true;
                        log(LogEvent::Warning(&format!("Killed locker {pid}")));
                    } else if errno != 0 {
                        log(LogEvent::Warning(&format!(
                            "Failed to check locker {pid}: {}",
                            strerror(errno)
                        )));
                    }
                    break;
                }
                std::thread::sleep(std::time::Duration::from_micros(10_000));
                // `SIGTERM` was not enough.
                signal = libc::SIGKILL;
            }
            if !success {
                // Restore the forced restart request.
                g.force_restart_time.store(wall_clock(), Ordering::Relaxed);
                log(LogEvent::Error(&format!("Cannot kill process {pid}!")));
                return Err(Bailout);
            }
            match self.conflicting_lock(1) {
                Ok(next) => *fl = next,
                Err(errno) => {
                    log(LogEvent::Debug(&format!(
                        "KLockers:  {} ({errno})",
                        strerror(errno)
                    )));
                    break;
                }
            }
            if i32::from(fl.l_type) == F_UNLCK || fl.l_pid <= 0 {
                break;
            }
        }
        Ok(())
    }

    /// `accel_restart_enter`: takes the restart lock (byte 2) and marks
    /// the restart as running.
    fn restart_enter(&self, log: &mut dyn FnMut(LogEvent<'_>)) {
        if let Err(errno) = self.fcntl_once(libc::F_SETLK, F_WRLCK, 2) {
            log(LogEvent::Debug(&format!(
                "RestartC(+1):  {} ({errno})",
                strerror(errno)
            )));
        }
        self.g().restart_in_progress.store(true, Ordering::Release);
    }

    /// `accel_restart_leave`.
    fn restart_leave(&self, log: &mut dyn FnMut(LogEvent<'_>)) {
        self.g().restart_in_progress.store(false, Ordering::Release);
        if let Err(errno) = self.fcntl_once(libc::F_SETLK, F_UNLCK, 2) {
            log(LogEvent::Debug(&format!(
                "RestartC(-1):  {} ({errno})",
                strerror(errno)
            )));
        }
    }

    /// `ZCSG(restart_in_progress) && accel_restart_is_active()`: whether a
    /// restart is running. A process killed inside one leaves the mark set
    /// with the restart lock (byte 2) free; the mark is removed then.
    pub fn restart_is_active(&self, log: &mut dyn FnMut(LogEvent<'_>)) -> bool {
        let g = self.g();
        if !g.restart_in_progress.load(Ordering::Acquire) {
            return false;
        }
        match self.conflicting_lock(2) {
            Err(errno) => {
                log(LogEvent::Debug(&format!(
                    "RestartC:  {} ({errno})",
                    strerror(errno)
                )));
                true
            }
            Ok(fl) if i32::from(fl.l_type) == F_UNLCK => {
                g.restart_in_progress.store(false, Ordering::Release);
                false
            }
            Ok(_) => true,
        }
    }

    // ---- counters and state (`ZCSG`, `ZSMMG`) ----

    /// `ZCSG(hits)`.
    #[must_use]
    pub fn hits(&self) -> u64 {
        self.g().hits.load(Ordering::Relaxed)
    }
    /// `ZCSG(misses)`.
    #[must_use]
    pub fn misses(&self) -> u64 {
        self.g().misses.load(Ordering::Relaxed)
    }
    /// `ZCSG(blacklist_misses)`.
    #[must_use]
    pub fn blacklist_misses(&self) -> u64 {
        self.g().blacklist_misses.load(Ordering::Relaxed)
    }
    /// `ZCSG(oom_restarts)`.
    #[must_use]
    pub fn oom_restarts(&self) -> u64 {
        self.g().oom_restarts.load(Ordering::Relaxed)
    }
    /// `ZCSG(hash_restarts)`.
    #[must_use]
    pub fn hash_restarts(&self) -> u64 {
        self.g().hash_restarts.load(Ordering::Relaxed)
    }
    /// `ZCSG(manual_restarts)`.
    #[must_use]
    pub fn manual_restarts(&self) -> u64 {
        self.g().manual_restarts.load(Ordering::Relaxed)
    }
    /// Counts a hit (`ZCSG(hits)++`: "may lose one hit").
    pub fn count_hit(&self) {
        count_one(&self.g().hits);
    }
    /// Counts a miss (`ZCSG(misses)++`).
    pub fn count_miss(&self) {
        self.g().misses.fetch_add(1, Ordering::Relaxed);
    }
    /// Counts a blacklisted script (`ZCSG(blacklist_misses)++`).
    pub fn count_blacklist_miss(&self) {
        self.g().blacklist_misses.fetch_add(1, Ordering::Relaxed);
    }
    /// `ZCSG(start_time)`.
    #[must_use]
    pub fn start_time(&self) -> i64 {
        self.g().start_time.load(Ordering::Relaxed)
    }
    /// `ZCSG(last_restart_time)`.
    #[must_use]
    pub fn last_restart_time(&self) -> i64 {
        self.g().last_restart_time.load(Ordering::Relaxed)
    }
    /// A number that moves when a key of the hash table leads to another
    /// script than before, not when a key is added. While it and
    /// [`Shm::last_restart_time`] stand still, a script found by a key is
    /// what the key leads to, discarded or not. (Read before the lookup:
    /// the entry is changed first.)
    #[must_use]
    pub fn changes(&self) -> u64 {
        self.g().changes.load(Ordering::Acquire)
    }
    /// `ZCSG(force_restart_time)`.
    #[must_use]
    pub fn force_restart_time(&self) -> i64 {
        self.g().force_restart_time.load(Ordering::Relaxed)
    }
    /// `ZCSG(accelerator_enabled)`.
    #[must_use]
    pub fn accelerator_enabled(&self) -> bool {
        self.g().accelerator_enabled.load(Ordering::Acquire)
    }
    /// `ZCSG(restart_pending)`.
    #[must_use]
    pub fn restart_pending(&self) -> bool {
        self.g().restart_pending.load(Ordering::Acquire)
    }
    /// `ZCSG(restart_in_progress)`.
    #[must_use]
    pub fn restart_in_progress(&self) -> bool {
        self.g().restart_in_progress.load(Ordering::Acquire)
    }
    /// `ZSMMG(memory_exhausted)` (`cache_full`).
    #[must_use]
    pub fn memory_exhausted(&self) -> bool {
        self.g().memory_exhausted.load(Ordering::Relaxed)
    }
    /// `ZSMMG(wasted_shared_memory)`.
    #[must_use]
    pub fn wasted_memory(&self) -> usize {
        self.g().wasted.load(Ordering::Relaxed) as usize
    }
    /// `zend_shared_alloc_get_free_memory()`.
    #[must_use]
    pub fn free_memory(&self) -> usize {
        self.memory_consumption
            .saturating_sub(self.g().charged.load(Ordering::Relaxed) as usize)
    }
    /// `memory_consumption - free - wasted`: `used_memory`.
    #[must_use]
    pub fn used_memory(&self) -> usize {
        self.memory_consumption
            .saturating_sub(self.free_memory())
            .saturating_sub(self.wasted_memory())
    }
    /// `ZCG(accel_directives).memory_consumption`.
    #[must_use]
    pub fn memory_consumption(&self) -> usize {
        self.memory_consumption
    }
    /// `ZCSG(hash).num_direct_entries` (`num_cached_scripts`).
    #[must_use]
    pub fn num_direct_entries(&self) -> u32 {
        self.g().num_direct_entries.load(Ordering::Relaxed)
    }
    /// `ZCSG(hash).num_entries` (`num_cached_keys`).
    #[must_use]
    pub fn num_entries(&self) -> u32 {
        self.g().num_entries.load(Ordering::Relaxed)
    }
    /// `ZCSG(hash).max_num_entries` (`max_cached_keys`).
    #[must_use]
    pub fn max_num_entries(&self) -> u32 {
        self.g().max_num_entries
    }
    /// `zend_accel_hash_is_full`.
    #[must_use]
    pub fn hash_is_full(&self) -> bool {
        self.num_entries() >= self.max_num_entries()
    }

    // ---- shared interned strings (`ZCSG(interned_strings)`) ----

    /// `interned_strings_usage.buffer_size` (0 when disabled).
    #[must_use]
    pub fn interned_buffer_size(&self) -> usize {
        let g = self.g();
        (g.istr_buf_end - g.istr_buf_start) as usize
    }

    /// `interned_strings_usage.used_memory`.
    #[must_use]
    pub fn interned_used_memory(&self) -> usize {
        let g = self.g();
        let top = g.istr_top.load(Ordering::Acquire);
        top.saturating_sub(g.istr_buf_start) as usize
    }

    /// `interned_strings_usage.free_memory`.
    #[must_use]
    pub fn interned_free_memory(&self) -> usize {
        let g = self.g();
        let top = g.istr_top.load(Ordering::Acquire);
        g.istr_buf_end.saturating_sub(top) as usize
    }

    /// `interned_strings_usage.number_of_strings`.
    #[must_use]
    pub fn interned_string_count(&self) -> u32 {
        self.g().istr_count.load(Ordering::Relaxed)
    }

    /// Virtual address range `[start, end)` of non-permanent interned strings
    /// cleared on SHM restart, so local caches can drop stale pointers.
    #[must_use]
    pub fn interned_volatile_addr_range(&self) -> (usize, usize) {
        let g = self.g();
        if g.istr_buckets == 0 {
            return (0, 0);
        }
        let saved = g.istr_saved_top.load(Ordering::Acquire) as usize;
        let end = g.istr_buf_end as usize;
        // SAFETY: both offsets lie within the mapped segment.
        let base = self.base as usize;
        (base + saved, base + end)
    }

    fn istr_heads(&self) -> &[AtomicU32] {
        let g = self.g();
        if g.istr_buckets == 0 {
            return &[];
        }
        // SAFETY: `init` reserved `istr_buckets` zeroed `u32` heads at
        // `istr_buf_start`.
        unsafe {
            std::slice::from_raw_parts(
                self.base.add(g.istr_buf_start as usize).cast::<AtomicU32>(),
                g.istr_buckets as usize,
            )
        }
    }

    /// Lockless lookup in the shared interned-strings table
    /// (`accel_find_interned_string`).
    #[must_use]
    pub fn find_interned(&self, hash: u64, bytes: &[u8]) -> Option<*mut u8> {
        let g = self.g();
        if g.istr_buckets == 0 {
            return None;
        }
        let mask = (g.istr_buckets - 1) as usize;
        let heads = self.istr_heads();
        let mut off = heads[(hash as usize) & mask].load(Ordering::Acquire);
        let buf_base = g.istr_buf_start as usize;
        let hdr_size = std::mem::size_of::<InternHeader>();
        while off != 0 {
            // SAFETY: `off` was published after writing `InternHeader` and its
            // uncounted `ZStr` block inside `[istr_data_start..istr_buf_end)`.
            unsafe {
                let rec = self.base.add(buf_base + off as usize);
                let hdr = &*rec.cast::<InternHeader>();
                let block = rec.add(hdr_size + 1);
                if php_runtime::string::uncounted_block_hash(block) == hash
                    && php_runtime::string::uncounted_block_bytes(block) == bytes
                {
                    return Some(block);
                }
                off = hdr.next;
            }
        }
        None
    }

    /// `accel_new_interned_string`: finds or inserts `bytes` (with `ZStr`
    /// hash `hash`) in the shared interned-strings buffer, returning its
    /// odd uncounted block pointer. Returns `None` if the buffer is disabled
    /// or full.
    pub fn intern_string(
        &self,
        hash: u64,
        bytes: &[u8],
        log: &mut dyn FnMut(LogEvent<'_>),
    ) -> Option<*mut u8> {
        let g = self.g();
        if g.istr_buckets == 0 {
            return None;
        }
        if let Some(p) = self.find_interned(hash, bytes) {
            return Some(p);
        }
        let _lock = self.lock();
        if let Some(p) = self.find_interned(hash, bytes) {
            return Some(p);
        }
        let hdr_size = std::mem::size_of::<InternHeader>();
        let block_size = php_runtime::string::uncounted_block_size(bytes.len());
        let rec_size = aligned(hdr_size.checked_add(block_size)?);
        let top = g.istr_top.load(Ordering::Relaxed) as usize;
        let end = top.checked_add(rec_size)?;
        if end > g.istr_buf_end as usize {
            log(LogEvent::Warning("Interned string buffer overflow"));
            return None;
        }
        let buf_base = g.istr_buf_start as usize;
        let rel_off = u32::try_from(top - buf_base).ok()?;
        let rec_size_u32 = u32::try_from(rec_size).ok()?;
        let mask = (g.istr_buckets - 1) as usize;
        let bucket = &self.istr_heads()[(hash as usize) & mask];
        let prev = bucket.load(Ordering::Relaxed);
        // SAFETY: `top..end` lies within the interned-strings buffer, 8-aligned,
        // and the segment lock is held.
        let block = unsafe {
            let rec = self.base.add(top);
            rec.cast::<InternHeader>().write(InternHeader {
                next: prev,
                size: rec_size_u32,
            });
            php_runtime::string::write_uncounted_block(rec.add(hdr_size), bytes, hash)
        };
        g.istr_top.store(end as u64, Ordering::Release);
        g.istr_count.fetch_add(1, Ordering::Relaxed);
        bucket.store(rel_off, Ordering::Release);
        Some(block)
    }

    /// `accel_interned_strings_save_state`: records the end of permanent
    /// startup strings so restarts preserve them.
    pub fn save_interned_strings_state(&self) {
        let _lock = self.lock();
        let g = self.g();
        let top = g.istr_top.load(Ordering::Relaxed);
        g.istr_saved_top.store(top, Ordering::Release);
    }

    /// `accel_interned_strings_restore_state`: wipes strings added after
    /// startup and rehashes only the permanent startup strings. Caller holds
    /// the segment lock and the restart's write lock on the reader byte.
    fn restore_interned_strings_state(&self) {
        let g = self.g();
        if g.istr_buckets == 0 {
            return;
        }
        let saved_top = g.istr_saved_top.load(Ordering::Relaxed) as usize;
        let top = g.istr_top.load(Ordering::Relaxed) as usize;
        if top > saved_top {
            // SAFETY: no readers are active; `saved_top..top` is inside the segment.
            unsafe {
                std::ptr::write_bytes(self.base.add(saved_top), 0, top - saved_top);
            }
        }
        g.istr_top.store(saved_top as u64, Ordering::Relaxed);
        let heads = self.istr_heads();
        for h in heads {
            h.store(0, Ordering::Relaxed);
        }
        let buf_base = g.istr_buf_start as usize;
        let hdr_size = std::mem::size_of::<InternHeader>();
        let mask = (g.istr_buckets - 1) as usize;
        let mut cur = g.istr_data_start as usize;
        let mut count = 0u32;
        while cur < saved_top {
            // SAFETY: `cur` walks permanent records written before `saved_top`.
            unsafe {
                let rec = self.base.add(cur);
                let hdr = &mut *rec.cast::<InternHeader>();
                let block = rec.add(hdr_size + 1);
                let hash = php_runtime::string::uncounted_block_hash(block);
                let bucket = &heads[(hash as usize) & mask];
                hdr.next = bucket.load(Ordering::Relaxed);
                bucket.store((cur - buf_base) as u32, Ordering::Relaxed);
                cur += hdr.size as usize;
                count += 1;
            }
        }
        g.istr_count.store(count, Ordering::Relaxed);
    }

    // ---- the hash table ----

    /// `zend_accel_hash_find`: the script under `key`, following an
    /// indirect key, through every key it leads to, to its script.
    #[must_use]
    pub fn find(&self, key: &[u8], root_hash: u64) -> Option<&SharedScript> {
        let (_, data) = self.find_entry(key, Self::hash(key, root_hash))?;
        // SAFETY: a direct entry's data is a script record in the segment,
        // published before the entry was linked.
        Some(unsafe { &*(data as *const SharedScript) })
    }

    /// Whether `key` is an extra key standing for another one's script.
    #[must_use]
    pub fn is_indirect(&self, key: &[u8], root_hash: u64) -> bool {
        self.find_key(key, root_hash)
            .is_some_and(|idx| self.entry(idx).load_data() & INDIRECT != 0)
    }

    /// The table's hash of `key` with `root_hash` mixed in: the hash a
    /// [`php_runtime::ZStr`] of the key caches ([`php_runtime::string::hash_of`]),
    /// so a caller holding the path as a string passes it with
    /// [`find_hashed`](Self::find_hashed) instead of hashing the path
    /// again. C's order of the scripts, which `opcache_get_status()` shows,
    /// follows from `zend_inline_hash_func` instead: [`scripts`](Self::scripts)
    /// works it out when asked.
    fn hash(key: &[u8], root_hash: u64) -> u64 {
        php_runtime::string::hash_of(key) ^ root_hash
    }

    /// [`find`](Self::find) for a key whose [`hash_of`] the caller has
    /// (`ZSTR_H` of the path), so the path is not hashed again.
    ///
    /// [`hash_of`]: php_runtime::string::hash_of
    pub fn find_hashed(&self, key: &[u8], key_hash: u64, root_hash: u64) -> Option<&SharedScript> {
        debug_assert_eq!(key_hash, php_runtime::string::hash_of(key));
        let (_, data) = self.find_entry(key, key_hash ^ root_hash)?;
        // SAFETY: as in `find`.
        Some(unsafe { &*(data as *const SharedScript) })
    }

    /// The entry `key` itself has, direct or not.
    fn find_key(&self, key: &[u8], root_hash: u64) -> Option<u32> {
        self.find_key_by(key, Self::hash(key, root_hash))
    }

    /// [`Self::find_key`] by the key's [`Self::hash`].
    fn find_key_by(&self, key: &[u8], hash: u64) -> Option<u32> {
        let heads = self.heads();
        let mut idx =
            heads[(hash % u64::from(self.max_num_entries())) as usize].load(Ordering::Acquire);
        while idx != 0 {
            let e = self.entry(idx);
            if e.hash_value == hash && e.key() == key {
                return Some(idx);
            }
            idx = e.next;
        }
        None
    }

    /// `zend_accel_hash_find_entry`: the direct entry `key` leads to, found
    /// by the key's [`Self::hash`], and
    /// the data loaded from it (the script's address).
    fn find_entry(&self, key: &[u8], hash: u64) -> Option<(u32, usize)> {
        self.find_key_by(key, hash).map(|idx| self.resolve(idx))
    }

    /// `zend_accel_hash_entry_data`: follows entry `idx` to the direct
    /// entry it leads to. Each step uses one load of the data, so a chain
    /// formed meanwhile is followed too. No chain has a cycle:
    /// [`Shm::hash_update`] only ever points an entry at a direct one, and
    /// never at itself.
    fn resolve(&self, mut idx: u32) -> (u32, usize) {
        loop {
            let data = self.entry(idx).load_data();
            if data & INDIRECT == 0 {
                return (idx, data);
            }
            idx = indirect_target(data);
        }
    }

    /// Every script with the key of its entry, in php-src's order
    /// (`accelerator_get_scripts`): by bucket, newest first within one.
    /// Indirect entries are left out; the kind and the script come from one
    /// load of the data (`zend_accel_hash_direct_data`).
    ///
    /// The key is not always the script's own path: a path that was an
    /// extra key when its script was stored keeps its entry, and the script
    /// is put in the entry the key led to.
    pub fn scripts(&self) -> Vec<(&[u8], &SharedScript)> {
        // C's bucket of each entry, `(zend_inline_hash_func(key) ^
        // root_hash) % max_num_entries` (the root hash recovered from the
        // table's own hash), newest (highest index) first within one.
        let max = u64::from(self.max_num_entries());
        let mut order: Vec<(u64, std::cmp::Reverse<u32>, usize)> = Vec::new();
        for head in self.heads() {
            let mut idx = head.load(Ordering::Acquire);
            while idx != 0 {
                let e = self.entry(idx);
                let data = e.load_data();
                if data & INDIRECT == 0 {
                    let key = e.key();
                    let root_hash = e.hash_value ^ php_runtime::string::hash_of(key);
                    let c_hash = php_runtime::string::zend_hash_bytes(key) ^ root_hash;
                    order.push((c_hash % max, std::cmp::Reverse(idx), data));
                }
                idx = e.next;
            }
        }
        order.sort_unstable();
        order
            .into_iter()
            .map(|(_, std::cmp::Reverse(idx), data)| {
                // SAFETY: as in `find`.
                (self.entry(idx).key(), unsafe {
                    &*(data as *const SharedScript)
                })
            })
            .collect()
    }

    /// Copies `bytes` into the segment, without charging them.
    fn copy_in(&self, lock: &Locked<'_>, bytes: &[u8]) -> Option<*const u8> {
        let p = self.reserve(lock, bytes.len().max(1))?;
        // SAFETY: `reserve` handed out `bytes.len()` free bytes.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len()) };
        Some(p)
    }

    /// Takes `size` bytes for this module's own records.
    fn reserve(&self, _lock: &Locked<'_>, size: usize) -> Option<*mut u8> {
        let g = self.g();
        let top = g.top.load(Ordering::Relaxed) as usize;
        let end = top.checked_add(aligned(size))?;
        if end > self.size {
            return None;
        }
        g.top.store(end as u64, Ordering::Relaxed);
        // SAFETY: `top..end` is inside the mapping.
        Some(unsafe { self.base.add(top) })
    }

    /// `zend_shared_alloc`: charges `size` bytes. On failure, logs as
    /// `SHARED_ALLOC_FAILED` does and marks the memory exhausted when less
    /// than [`MIN_FREE_MEMORY`] is left.
    fn charge(&self, _lock: &Locked<'_>, size: usize) -> Result<(), AddRefused> {
        let g = self.g();
        let size = aligned(size);
        let free = self.free_memory();
        if size > free {
            if free < MIN_FREE_MEMORY {
                g.memory_exhausted.store(true, Ordering::Relaxed);
            }
            return Err(AddRefused::OutOfMemory { size, free });
        }
        g.charged.fetch_add(size as u64, Ordering::Relaxed);
        Ok(())
    }

    /// Stores `bytes`, the serialized compiled form of `script`, for the
    /// processes that find the script later ([`SharedScript::payload`]).
    /// The first payload stays. Returns whether the script has a payload
    /// afterwards: `false` when it does not fit in the payload region (or
    /// the script was discarded), which leaves the script cached as it was.
    /// The bytes are not charged to the accounted memory.
    pub fn set_payload(&self, script: &SharedScript, bytes: &[u8]) -> bool {
        self.set_payload_parts(script, &[bytes])
    }

    /// [`Shm::set_payload`] of `parts`, one after the other.
    pub fn set_payload_parts(&self, script: &SharedScript, parts: &[&[u8]]) -> bool {
        let len = parts.iter().map(|p| p.len()).sum::<usize>();
        let lock = self.lock();
        if script.payload.load(Ordering::Acquire) != 0 {
            return true;
        }
        if script.corrupted() {
            return false;
        }
        let g = self.g();
        let top = g.payload_top.load(Ordering::Relaxed) as usize;
        let Some(end) = top.checked_add(aligned(len.max(1))) else {
            return false;
        };
        if end > g.payload_end as usize {
            return false;
        }
        // SAFETY: `top..end` is inside the payload region of the mapping,
        // handed out once under the lock.
        let dst = unsafe { self.base.add(top) };
        self.write_payload(&lock, || {
            let mut at = 0;
            for p in parts {
                // SAFETY: `dst` has room for `len` bytes, all parts' (see above).
                unsafe { std::ptr::copy_nonoverlapping(p.as_ptr(), dst.add(at), p.len()) };
                at += p.len();
            }
        });
        g.payload_top.store(end as u64, Ordering::Relaxed);
        script.payload_len.store(len, Ordering::Relaxed);
        script.payload.store(dst as usize, Ordering::Release);
        true
    }

    /// `opcache.protect_memory` (`zend_accel_shared_protect`): what the
    /// scripts' images and the shared blocks lie on can only be read from now
    /// on, but by who adds to it, under the lock.
    pub fn protect(&self) {
        let _lock = self.lock();
        self.protected.store(true, Ordering::Relaxed);
        self.set_payload_access(libc::PROT_READ);
    }

    /// Runs `f`, which writes to the payload region.
    fn write_payload<R>(&self, _lock: &Locked<'_>, f: impl FnOnce() -> R) -> R {
        let protected = self.protected.load(Ordering::Relaxed);
        if protected {
            self.set_payload_access(libc::PROT_READ | libc::PROT_WRITE);
        }
        let r = f();
        if protected {
            self.set_payload_access(libc::PROT_READ);
        }
        r
    }

    fn set_payload_access(&self, access: i32) {
        const PAGE: usize = 4096;
        let start = (self.g().payload_start as usize).next_multiple_of(PAGE);
        if start < self.map_size {
            // SAFETY: whole pages of the segment's own mapping, which hold
            // nothing but payloads; they are written under the lock only
            // (`write_payload`).
            unsafe { libc::mprotect(self.base.add(start).cast(), self.map_size - start, access) };
        }
    }

    /// The block some process made for `key` ([`share_block`](Self::share_block)).
    pub fn find_block(&self, key: usize) -> Option<std::ptr::NonNull<u8>> {
        for slot in self.block_places(key) {
            // (Read once: a free place can become another key's meanwhile.)
            match slot.key.load(Ordering::Acquire) {
                0 => return None,
                k if k == key as u64 => {
                    let at = slot.block.load(Ordering::Relaxed) as usize;
                    return std::ptr::NonNull::new(std::ptr::with_exposed_provenance_mut(at));
                }
                _ => {}
            }
        }
        None
    }

    /// Memory for `len` bytes that all processes read from then on
    /// (`zend_shared_alloc`), 16-byte aligned, written by `write` before
    /// anyone finds it by `key`, an address in the segment; it lasts until
    /// the next restart. The first block of a key stays: that is the one
    /// returned. `None` when there is no room (a quarter of the region is
    /// left to the scripts' images, without which each process compiles), or
    /// when `key` is of before the last restart, whose time is no longer
    /// `generation`.
    pub fn share_block(
        &self,
        generation: i64,
        key: usize,
        len: usize,
        write: &mut dyn FnMut(std::ptr::NonNull<u8>),
    ) -> Option<std::ptr::NonNull<u8>> {
        let lock = self.lock();
        if self.last_restart_time() != generation {
            return None;
        }
        if let Some(there) = self.find_block(key) {
            return Some(there);
        }
        let slot = self
            .block_places(key)
            .find(|s| s.key.load(Ordering::Relaxed) == 0)?;
        let g = self.g();
        let top = (g.payload_top.load(Ordering::Relaxed) as usize).next_multiple_of(16);
        let end = top.checked_add(aligned(len))?;
        let spare = (g.payload_end - g.payload_start) as usize / 4;
        if end.checked_add(spare)? > g.payload_end as usize {
            return None;
        }
        // SAFETY: `top..end` is inside the payload region of the mapping,
        // handed out once under the lock.
        let block = std::ptr::NonNull::new(unsafe { self.base.add(top) })?;
        self.write_payload(&lock, || write(block));
        g.payload_top.store(end as u64, Ordering::Relaxed);
        g.num_blocks.fetch_add(1, Ordering::Relaxed);
        slot.block
            .store(block.as_ptr().expose_provenance() as u64, Ordering::Relaxed);
        slot.key.store(key as u64, Ordering::Release);
        Some(block)
    }

    /// The first of `count` numbers in a row, from 2^31 on, none of which any
    /// process is ever given again; `None` when they are used up.
    pub fn numbers(&self, count: u32) -> Option<u32> {
        in_a_row(&self.g().next_number, count)
    }

    /// The same from 1 on, for the functions in the segment's blocks: none is
    /// given again as long as these stay.
    pub fn function_numbers(&self, count: u32) -> Option<u32> {
        in_a_row(&self.g().next_function, count)
    }

    /// Debug builds: nothing may read what a restart gives up, so it is no
    /// longer what it was.
    #[cfg(debug_assertions)]
    fn overwrite_payloads(&self, lock: &Locked<'_>) {
        let g = self.g();
        let from = g.payload_keep.load(Ordering::Relaxed) as usize;
        let to = g.payload_top.load(Ordering::Relaxed) as usize;
        self.write_payload(lock, || {
            // SAFETY: a part of the payload region that no reader has, as the
            // restart waited for them.
            unsafe { self.base.add(from).write_bytes(0xa5, to - from) };
        });
    }

    /// Debug builds: while the answer lives, this process can not read what a
    /// restart gives up, the strings interned since the start and the
    /// payloads. What it still has of them, names of units and code, is
    /// dropped without a look at them, or it ends there. (`None` when it has
    /// other threads, which may be readers.)
    #[cfg(all(debug_assertions, target_os = "linux"))]
    pub fn hide_given_up(&self) -> Option<Hidden<'_>> {
        let alone = std::fs::read_dir("/proc/self/task").is_ok_and(|t| t.count() == 1);
        alone.then(|| {
            self.set_given_up_access(libc::PROT_NONE, libc::PROT_NONE);
            Hidden(self)
        })
    }

    #[cfg(all(debug_assertions, target_os = "linux"))]
    fn set_given_up_access(&self, strings: i32, payloads: i32) {
        const PAGE: usize = 4096;
        let base = self.base.addr();
        let (from, to) = self.interned_volatile_addr_range();
        let kept = self.g().payload_keep.load(Ordering::Relaxed) as usize;
        for (from, to, access) in [
            (from, to, strings),
            (base + kept, base + self.map_size, payloads),
        ] {
            let (from, to) = (from.next_multiple_of(PAGE), to & !(PAGE - 1));
            if from < to {
                // SAFETY: whole pages of the segment's own mapping, for this
                // process, which has no other thread.
                unsafe { libc::mprotect(self.base.with_addr(from).cast(), to - from, access) };
            }
        }
    }

    /// The process `pid` was forked in the middle of a request, by a reader of
    /// the segment, which it is not itself: no restart waits for it. What it
    /// runs lies in the payload region, so that [stays](Self::read_by_children).
    pub fn forked(&self, pid: i32) {
        let _lock = self.lock();
        let children = &self.g().children;
        let free = |c: &&AtomicI32| !process_is_there(c.load(Ordering::Relaxed));
        // (No place: it takes its chance, as with php-src.)
        if let Some(place) = children.iter().find(free) {
            place.store(pid, Ordering::Relaxed);
        }
    }

    /// Whether a restart leaves the payloads where they are, and new ones
    /// follow them: a process of [`forked`](Self::forked) is still there, and
    /// they take up no more than half of the region.
    fn read_by_children(&self) -> bool {
        let g = self.g();
        let used = g.payload_top.load(Ordering::Relaxed) - g.payload_start;
        let mut children = g.children.iter().map(|c| c.load(Ordering::Relaxed));
        used <= (g.payload_end - g.payload_start) / 2 && children.any(process_is_there)
    }

    /// The blocks shared since the last restart.
    pub fn num_blocks(&self) -> u32 {
        self.g().num_blocks.load(Ordering::Relaxed)
    }

    /// Whether `addr` lies in the segment.
    pub fn contains(&self, addr: usize) -> bool {
        addr.wrapping_sub(self.base.addr()) < self.map_size
    }

    fn block_slots(&self) -> &[BlockSlot] {
        let g = self.g();
        // SAFETY: `init` left `block_slots` zeroed places at `blocks`, only
        // changed through atomics.
        unsafe {
            std::slice::from_raw_parts(
                self.base.add(g.blocks as usize).cast::<BlockSlot>(),
                g.block_slots as usize,
            )
        }
    }

    /// The places `key` may have, in the order they are tried.
    fn block_places(&self, key: usize) -> impl Iterator<Item = &BlockSlot> {
        let slots = self.block_slots();
        let first = (key as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 48;
        (0..slots.len().min(64)).map(move |i| &slots[(first as usize + i) % slots.len()])
    }

    /// Stores the preload image (`ZCSG(preload_script)`): the serialized
    /// declarations the preload script made, for every process and thread
    /// that starts after it ([`Shm::preload`]). Like a payload it is not
    /// charged, but a restart keeps it, as php-src keeps the preloaded
    /// scripts. The first image stays; returns whether there is an image
    /// afterwards. It is refused (`false`) when it does not fit in the
    /// payload region. The payloads of the scripts the preload cached
    /// before it are below the image: a restart keeps that space too (their
    /// entries are cleared, so it is dead), once, as the preload runs
    /// before the first request.
    pub fn set_preload(&self, bytes: &[u8]) -> bool {
        let lock = self.lock();
        let g = self.g();
        if g.preload.load(Ordering::Acquire) != 0 {
            return true;
        }
        let top = g.payload_top.load(Ordering::Relaxed) as usize;
        let Some(end) = top.checked_add(aligned(bytes.len().max(1))) else {
            return false;
        };
        if end > g.payload_end as usize {
            return false;
        }
        // SAFETY: `top..end` is inside the payload region of the mapping,
        // handed out once under the lock.
        let dst = unsafe { self.base.add(top) };
        self.write_payload(&lock, || {
            // SAFETY: `dst` has room for `bytes.len()` bytes (see above).
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len()) };
        });
        g.payload_top.store(end as u64, Ordering::Relaxed);
        g.payload_keep.store(end as u64, Ordering::Relaxed);
        g.preload_len.store(bytes.len(), Ordering::Relaxed);
        g.preload.store(dst as usize, Ordering::Release);
        true
    }

    /// The preload image stored with [`Shm::set_preload`], if any.
    #[must_use]
    pub fn preload(&self) -> Option<&[u8]> {
        let g = self.g();
        let ptr = g.preload.load(Ordering::Acquire);
        if ptr == 0 {
            return None;
        }
        // SAFETY: `set_preload` copied `preload_len` bytes to `ptr` inside
        // the payload region and published the address last; a restart
        // keeps that part of the region, so the bytes never change.
        Some(unsafe {
            std::slice::from_raw_parts(ptr as *const u8, g.preload_len.load(Ordering::Relaxed))
        })
    }

    /// The bytes of the payload region in use.
    #[must_use]
    pub fn payload_used(&self) -> usize {
        let g = self.g();
        (g.payload_top.load(Ordering::Relaxed) - g.payload_start) as usize
    }

    /// `zend_accel_hash_update`: makes `key` stand for `target`, and
    /// returns the index of the key's own entry.
    ///
    /// An entry the key already has is changed in place. Given a script,
    /// the script takes the place of the one at the end of the entry's
    /// chain, so every key that leads there follows. Given another entry,
    /// the key's entry becomes an indirect one that names the direct entry
    /// the target leads to; when that is the key's own entry nothing is
    /// changed, as an alias that leads back to an entry must not make the
    /// entry refer to itself.
    ///
    /// # Errors
    /// For a new key only: why it was not added.
    fn hash_update(
        &self,
        lock: &Locked<'_>,
        key: &[u8],
        root_hash: u64,
        target: Target,
    ) -> Result<u32, UpdateRefused> {
        let g = self.g();
        // The target is resolved under the writer lock.
        let data = match target {
            Target::Script(script) => script as usize,
            Target::Entry(idx) => indirect_data(self.resolve(idx).0),
        };
        debug_assert!(data != 0 && (matches!(target, Target::Entry(_)) || data & INDIRECT == 0));
        if let Some(idx) = self.find_key(key, root_hash) {
            if data & INDIRECT == 0 {
                let (direct, _) = self.resolve(idx);
                self.entry(direct).store_data(data);
                g.changes.fetch_add(1, Ordering::Release);
            } else if indirect_target(data) != idx {
                let entry = self.entry(idx);
                let was = entry.load_data();
                if was & INDIRECT == 0 {
                    g.num_direct_entries.fetch_sub(1, Ordering::Relaxed);
                }
                entry.store_data(data);
                if was != data {
                    g.changes.fetch_add(1, Ordering::Release);
                }
            }
            return Ok(idx);
        }
        let n = g.num_entries.load(Ordering::Relaxed);
        if n >= g.max_num_entries {
            return Err(UpdateRefused::Full);
        }
        let key_len = u32::try_from(key.len()).map_err(|_| UpdateRefused::NoMemory)?;
        let key_ptr = self.copy_in(lock, key).ok_or(UpdateRefused::NoMemory)?;
        let hash = Self::hash(key, root_hash);
        let bucket = &self.heads()[(hash % u64::from(g.max_num_entries)) as usize];
        let idx = n + 1;
        // SAFETY: slot `idx` is the next unused entry, and the lock is held.
        unsafe {
            self.entry_mut(idx).write(Entry {
                hash_value: hash,
                key: key_ptr,
                key_len,
                next: bucket.load(Ordering::Relaxed),
                data: AtomicUsize::new(data),
            });
        }
        g.num_entries.store(idx, Ordering::Relaxed);
        if data & INDIRECT == 0 {
            g.num_direct_entries.fetch_add(1, Ordering::Relaxed);
        }
        // Published last, once the entry and what it names are complete:
        // readers follow the head without the lock.
        bucket.store(idx, Ordering::Release);
        Ok(idx)
    }

    /// `cache_script_in_shared_memory`'s storing, under the lock: a script
    /// another process stored first (and did not discard) is kept; a full
    /// hash table refuses the script and marks the memory exhausted; else
    /// `memory` bytes are charged (refused when they do not fit) and the
    /// script is linked under its path, and under `key` too when that
    /// differs (`zend_accel_add_key`).
    ///
    /// A refusal schedules a restart when enough memory is wasted
    /// (`zend_accel_schedule_restart_if_necessary`), as the caller's
    /// `restart` callback reports; it is called with the lock held.
    ///
    /// # Errors
    /// Why the script was not stored.
    #[allow(clippy::too_many_arguments)]
    pub fn add_script(
        &self,
        path: &[u8],
        key: Option<&[u8]>,
        timestamp: i64,
        validate_timestamps: bool,
        memory: usize,
        now: i64,
        root_hash: u64,
        max_wasted_percentage: f64,
        force_restart_timeout: i64,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) -> Result<Added<'_>, AddRefused> {
        let lock = self.lock();
        if let Some((bucket, data)) = self.find_entry(path, Self::hash(path, root_hash)) {
            // SAFETY: a direct entry's data is a published `SharedScript`.
            let existing = unsafe { &*(data as *const SharedScript) };
            if !existing.corrupted() {
                if let Some(key) = key {
                    if !key.starts_with(b"phar://")
                        && key != path
                        && (!validate_timestamps || timestamp == existing.timestamp())
                    {
                        self.add_key_locked(
                            &lock,
                            key,
                            bucket,
                            root_hash,
                            max_wasted_percentage,
                            force_restart_timeout,
                            now,
                            log,
                        );
                    }
                }
                return Ok(Added::Existing(existing));
            }
        }
        if self.hash_is_full() {
            log(LogEvent::HashFull);
            self.g().memory_exhausted.store(true, Ordering::Relaxed);
            self.schedule_restart_if_necessary(
                &lock,
                RestartReason::Hash,
                max_wasted_percentage,
                force_restart_timeout,
                now,
                log,
            );
            return Err(AddRefused::HashFull);
        }
        if let Err(e) = self.charge(&lock, memory) {
            if let AddRefused::OutOfMemory { size, free } = e {
                log(LogEvent::OutOfMemory { size, free });
            }
            self.schedule_restart_if_necessary(
                &lock,
                RestartReason::Oom,
                max_wasted_percentage,
                force_restart_timeout,
                now,
                log,
            );
            return Err(e);
        }
        let Some(path_ptr) = self.copy_in(&lock, path) else {
            return Err(AddRefused::OutOfMemory {
                size: memory,
                free: 0,
            });
        };
        let Some(rec) = self.reserve(&lock, std::mem::size_of::<SharedScript>()) else {
            return Err(AddRefused::OutOfMemory {
                size: memory,
                free: 0,
            });
        };
        let rec = rec.cast::<SharedScript>();
        let id = self.g().next_id.fetch_add(1, Ordering::Relaxed);
        // SAFETY: `reserve` handed out room for one record, 8-aligned.
        unsafe {
            rec.write(SharedScript {
                id,
                path: path_ptr,
                path_len: path.len(),
                timestamp: AtomicI64::new(timestamp),
                corrupted: AtomicBool::new(false),
                memory_consumption: aligned(memory),
                hits: AtomicU64::new(0),
                last_used: AtomicI64::new(now),
                revalidate: AtomicI64::new(0),
                payload: AtomicUsize::new(0),
                payload_len: AtomicUsize::new(0),
            });
        }
        // The path may have an entry already: its script was discarded, or
        // the path was an extra key of another script. The record is put
        // where that entry leads, so every key that got there follows.
        let Ok(bucket) = self.hash_update(&lock, path, root_hash, Target::Script(rec)) else {
            return Err(AddRefused::HashFull);
        };
        log(LogEvent::Cached(path));
        if let Some(key) = key {
            // "key may contain non-persistent PHAR aliases (see issues #115
            // and #149)"
            if !key.starts_with(b"phar://") && key != path {
                // The key is linked to the script whatever it stood for
                // before: a key of a discarded script becomes an alias.
                match self.hash_update(&lock, key, root_hash, Target::Entry(bucket)) {
                    Ok(_) => log(LogEvent::AddedKey(key)),
                    Err(UpdateRefused::Full) => {
                        log(LogEvent::HashFull);
                        self.g().memory_exhausted.store(true, Ordering::Relaxed);
                        self.schedule_restart_if_necessary(
                            &lock,
                            RestartReason::Hash,
                            max_wasted_percentage,
                            force_restart_timeout,
                            now,
                            log,
                        );
                    }
                    Err(UpdateRefused::NoMemory) => self.schedule_restart_if_necessary(
                        &lock,
                        RestartReason::Oom,
                        max_wasted_percentage,
                        force_restart_timeout,
                        now,
                        log,
                    ),
                }
            }
        }
        // SAFETY: the record was just written.
        Ok(Added::Stored(unsafe { &*rec }))
    }

    /// `zend_accel_add_key` under the lock: makes `key` one more key of the
    /// script entry `bucket` leads to, unless it is a key already.
    #[allow(clippy::too_many_arguments)]
    fn add_key_locked(
        &self,
        lock: &Locked<'_>,
        key: &[u8],
        bucket: u32,
        root_hash: u64,
        max_wasted_percentage: f64,
        force_restart_timeout: i64,
        now: i64,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) {
        if self.find_key(key, root_hash).is_some() {
            return;
        }
        if self.hash_is_full() {
            log(LogEvent::HashFull);
            self.g().memory_exhausted.store(true, Ordering::Relaxed);
            self.schedule_restart_if_necessary(
                lock,
                RestartReason::Hash,
                max_wasted_percentage,
                force_restart_timeout,
                now,
                log,
            );
            return;
        }
        match self.hash_update(lock, key, root_hash, Target::Entry(bucket)) {
            Ok(_) => log(LogEvent::AddedKey(key)),
            Err(_) => self.schedule_restart_if_necessary(
                lock,
                RestartReason::Oom,
                max_wasted_percentage,
                force_restart_timeout,
                now,
                log,
            ),
        }
    }

    /// `zend_accel_add_key`: links `key` to the script cached under
    /// `path`, unless it is already a key.
    #[allow(clippy::too_many_arguments)]
    pub fn add_key(
        &self,
        key: &[u8],
        path: &[u8],
        root_hash: u64,
        max_wasted_percentage: f64,
        force_restart_timeout: i64,
        now: i64,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) {
        if key.starts_with(b"phar://") || key == path {
            return;
        }
        let lock = self.lock();
        let Some((bucket, _)) = self.find_entry(path, Self::hash(path, root_hash)) else {
            return;
        };
        self.add_key_locked(
            &lock,
            key,
            bucket,
            root_hash,
            max_wasted_percentage,
            force_restart_timeout,
            now,
            log,
        );
    }

    /// `zend_accel_discard_script` under the lock: marks the script
    /// discarded, its memory wasted until the next restart; with the
    /// memory exhausted, schedules a restart when enough is wasted.
    pub fn discard(
        &self,
        script: &SharedScript,
        max_wasted_percentage: f64,
        force_restart_timeout: i64,
        now: i64,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) {
        let lock = self.lock();
        if script.corrupted() {
            return;
        }
        script.corrupted.store(true, Ordering::Release);
        script.timestamp.store(0, Ordering::Release);
        self.g()
            .wasted
            .fetch_add(script.memory_consumption as u64, Ordering::Relaxed);
        if self.memory_exhausted() {
            let reason = if self.hash_is_full() {
                RestartReason::Hash
            } else {
                RestartReason::Oom
            };
            self.schedule_restart_if_necessary(
                &lock,
                reason,
                max_wasted_percentage,
                force_restart_timeout,
                now,
                log,
            );
        }
    }

    /// `zend_accel_schedule_restart_if_necessary`: when the wasted memory
    /// reaches `max_wasted_percentage` (a fraction) of the segment.
    fn schedule_restart_if_necessary(
        &self,
        lock: &Locked<'_>,
        reason: RestartReason,
        max_wasted_percentage: f64,
        force_restart_timeout: i64,
        now: i64,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) {
        #[allow(clippy::cast_precision_loss)]
        let wasted = self.wasted_memory() as f64 / self.memory_consumption as f64;
        if wasted >= max_wasted_percentage {
            self.schedule_restart_locked(lock, reason, now, force_restart_timeout, log);
        }
    }

    /// `zend_accel_schedule_restart`: the cache is turned off in every
    /// process until a later request restarts it (`force_restart_timeout`
    /// seconds from `now` at the latest, when positive). Scheduled once.
    pub fn schedule_restart(
        &self,
        reason: RestartReason,
        now: i64,
        force_restart_timeout: i64,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) {
        let lock = self.lock();
        self.schedule_restart_locked(&lock, reason, now, force_restart_timeout, log);
    }

    fn schedule_restart_locked(
        &self,
        _lock: &Locked<'_>,
        reason: RestartReason,
        now: i64,
        force_restart_timeout: i64,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) {
        let g = self.g();
        if g.restart_pending.load(Ordering::Acquire) {
            return;
        }
        log(LogEvent::RestartScheduled(reason));
        g.restart_reason.store(reason as u8, Ordering::Relaxed);
        g.cache_status_before_restart.store(
            g.accelerator_enabled.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        g.force_restart_time.store(
            if force_restart_timeout == 0 {
                0
            } else {
                now + force_restart_timeout
            },
            Ordering::Relaxed,
        );
        // Pending only once the state the restart restores is saved: a
        // process killed before this line scheduled nothing, and one
        // killed after it leaves a restart the next request performs
        // (requests do not use the cache while one is pending, even with
        // the cache still marked enabled).
        g.restart_pending.store(true, Ordering::Release);
        g.accelerator_enabled.store(false, Ordering::Release);
    }

    /// The restart `accel_activate` performs at a request's start when one
    /// is pending and no other thread or process uses the segment: the
    /// counters are reset (`zend_reset_cache_vars`), the hash table and the
    /// memory emptied, `last_restart_time` set to the request time (one
    /// more than before when that is not later) and the reason counted.
    /// `now` is the time `opcache.force_restart_timeout` is measured
    /// against. Returns the reason when it restarted.
    ///
    /// `restart_pending` is cleared last, so the next request redoes a
    /// restart whose process was killed midway: every step can run again
    /// on a partially reset cache.
    ///
    /// # Errors
    ///
    /// [`Bailout`] when a process that holds the reader lock past
    /// `opcache.force_restart_timeout` could not be ended.
    pub fn restart_if_pending(
        &self,
        request_time: i64,
        now: i64,
        force_restart_timeout: i64,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) -> Result<Option<RestartReason>, Bailout> {
        let g = self.g();
        if !g.restart_pending.load(Ordering::Acquire) {
            return Ok(None);
        }
        #[cfg_attr(not(debug_assertions), allow(unused_variables))] // held all the same
        let lock = self.lock();
        // Checked again: another process may have cleaned the cache.
        if !g.restart_pending.load(Ordering::Acquire) {
            return Ok(None);
        }
        let Some(_restart) = self.restart_begin(now, force_restart_timeout, log)? else {
            return Ok(None);
        };
        log(LogEvent::Restarting);
        self.restart_enter(log);
        // `zend_reset_cache_vars`.
        g.memory_exhausted.store(false, Ordering::Relaxed);
        g.hits.store(0, Ordering::Relaxed);
        g.misses.store(0, Ordering::Relaxed);
        g.blacklist_misses.store(0, Ordering::Relaxed);
        g.wasted.store(0, Ordering::Relaxed);
        g.force_restart_time.store(0, Ordering::Relaxed);
        // `zend_accel_hash_clean`, `accel_interned_strings_restore_state`,
        // `zend_shared_alloc_restore_state`.
        for head in self.heads() {
            head.store(0, Ordering::Relaxed);
        }
        g.num_entries.store(0, Ordering::Relaxed);
        g.num_direct_entries.store(0, Ordering::Relaxed);
        self.restore_interned_strings_state();
        g.charged.store(g.charged_at_startup, Ordering::Relaxed);
        g.top.store(g.top_at_startup, Ordering::Relaxed);
        if !self.read_by_children() {
            #[cfg(debug_assertions)]
            self.overwrite_payloads(&lock);
            g.payload_top
                .store(g.payload_keep.load(Ordering::Relaxed), Ordering::Relaxed);
            g.next_function.store(1, Ordering::Relaxed);
        }
        if g.num_blocks.swap(0, Ordering::Relaxed) != 0 {
            for slot in self.block_slots() {
                slot.key.store(0, Ordering::Relaxed);
            }
        }
        g.accelerator_enabled.store(
            g.cache_status_before_restart.load(Ordering::Relaxed),
            Ordering::Release,
        );
        let last = g.last_restart_time.load(Ordering::Relaxed);
        g.last_restart_time.store(
            if last < request_time {
                request_time
            } else {
                last + 1
            },
            Ordering::Relaxed,
        );
        // Counted right before the restart stops being pending: a redone
        // restart is counted again only if the kill falls between the two.
        let reason = RestartReason::from_u8(g.restart_reason.load(Ordering::Relaxed));
        match reason {
            RestartReason::Oom => g.oom_restarts.fetch_add(1, Ordering::Relaxed),
            RestartReason::Hash => g.hash_restarts.fetch_add(1, Ordering::Relaxed),
            RestartReason::User => g.manual_restarts.fetch_add(1, Ordering::Relaxed),
        };
        g.restart_pending.store(false, Ordering::Release);
        self.restart_leave(log);
        Ok(Some(reason))
    }
}

/// What a restart gave up is hidden from the process ([`Shm::hide_given_up`]).
#[cfg(all(debug_assertions, target_os = "linux"))]
#[derive(Debug)]
pub struct Hidden<'a>(&'a Shm);

#[cfg(all(debug_assertions, target_os = "linux"))]
impl Drop for Hidden<'_> {
    fn drop(&mut self) {
        let both = libc::PROT_READ | libc::PROT_WRITE;
        let protected = self.0.protected.load(Ordering::Relaxed);
        let payloads = if protected { libc::PROT_READ } else { both };
        self.0.set_given_up_access(both, payloads);
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        // SAFETY: the mapping and descriptor made by `startup`, released
        // once; another process's mapping is not affected.
        unsafe {
            libc::munmap(self.base.cast(), self.map_size);
            libc::close(self.lock_fd);
        }
    }
}

/// What the segment reports for the caller to log (`zend_accel_error`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogEvent<'a> {
    /// Debug: "No more entries in hash table!".
    HashFull,
    /// Warning: "Not enough free shared space to allocate %zu bytes (%zu
    /// bytes free)".
    OutOfMemory {
        /// The size asked for.
        size: usize,
        /// What was free.
        free: usize,
    },
    /// Info: "Cached script '%s'".
    Cached(&'a [u8]),
    /// Info: "Added key '%s'".
    AddedKey(&'a [u8]),
    /// Debug: "Restart Scheduled! Reason: %s".
    RestartScheduled(RestartReason),
    /// Debug: "Restarting!".
    Restarting,
    /// Warning: a message as is.
    Warning(&'a str),
    /// Debug: a message as is.
    Debug(&'a str),
    /// Error: a message as is. php-src leaves the request's startup after
    /// it ([`Bailout`]).
    Error(&'a str),
}

/// `zend_shared_alloc_create_lock`.
fn create_lock(lockfile_path: &str) -> Result<i32, String> {
    // SAFETY: plain system calls; every result is checked.
    unsafe {
        #[cfg(not(target_os = "emscripten"))]
        {
            let fd = libc::memfd_create(c"opcache_lock".as_ptr(), libc::MFD_CLOEXEC);
            if fd >= 0 {
                return Ok(fd);
            }
        }
        let dir = std::ffi::CString::new(lockfile_path).map_err(|e| e.to_string())?;
        let fd = libc::open(
            dir.as_ptr(),
            libc::O_RDWR | libc::O_TMPFILE | libc::O_EXCL | libc::O_CLOEXEC,
            0o666,
        );
        if fd >= 0 {
            return Ok(fd);
        }
        let template = format!("{lockfile_path}/.ZendSem.XXXXXX");
        let mut name = std::ffi::CString::new(template)
            .map_err(|e| e.to_string())?
            .into_bytes_with_nul();
        let fd = libc::mkstemp(name.as_mut_ptr().cast());
        if fd == -1 {
            let e = std::io::Error::last_os_error();
            return Err(format!(
                "Unable to create opcache lock file in {lockfile_path}: {e} ({})",
                e.raw_os_error().unwrap_or(0)
            ));
        }
        libc::fchmod(fd, 0o666);
        let flags = libc::fcntl(fd, libc::F_GETFD, 0);
        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        libc::unlink(name.as_ptr().cast());
        Ok(fd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(mib: usize, interned: usize, files: usize) -> Config {
        Config {
            memory_consumption: mib * 1024 * 1024,
            interned_strings_buffer: interned,
            max_accelerated_files: files,
            lockfile_path: "/tmp".into(),
        }
    }

    fn quiet() -> impl FnMut(LogEvent<'_>) {
        |_| {}
    }

    #[test]
    fn what_a_forked_child_runs_stays_while_it_lives() {
        let config = Config {
            memory_consumption: 32 * 1024 * 1024,
            interned_strings_buffer: 4,
            max_accelerated_files: 200,
            lockfile_path: "/tmp".to_owned(),
        };
        let Ok(shm) = Shm::startup(&config, 1000) else {
            panic!("no segment")
        };
        let mut now = 1000;
        let mut restart = || {
            now += 1;
            shm.schedule_restart(RestartReason::User, now, 0, &mut |_| {});
            assert!(shm.restart_if_pending(now, now, 0, &mut |_| {}).is_ok());
        };
        let share = |len: usize| {
            let block = shm.share_block(shm.last_restart_time(), 4096, len, &mut |p| {
                // SAFETY: the block's own bytes.
                unsafe { p.write_bytes(7, len) };
            });
            block.expect("room for a block")
        };
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("a process");
        let first = share(100);
        shm.forked(i32::try_from(child.id()).expect("a pid"));
        restart();
        let second = share(100);
        assert!(second > first);
        // SAFETY: still the block of before.
        assert_eq!(unsafe { first.add(99).read() }, 7);
        // Not at the price of the region.
        let region = shm.map_size - shm.size;
        share_more(&shm, region / 2);
        restart();
        assert_eq!(share(100), first);
        restart();
        assert!(share(100) > first);
        child.kill().and_then(|()| child.wait()).expect("its end");
        restart();
        assert_eq!(share(100), first);
    }

    /// A block of `len` bytes nothing is written to.
    fn share_more(shm: &Shm, len: usize) {
        let block = shm.share_block(shm.last_restart_time(), 8192, len, &mut |_| {});
        assert!(block.is_some());
    }

    #[test]
    fn a_shared_block_is_made_once_and_lasts_until_a_restart() {
        let config = Config {
            memory_consumption: 32 * 1024 * 1024,
            interned_strings_buffer: 4,
            max_accelerated_files: 200,
            lockfile_path: "/tmp".to_owned(),
        };
        let Ok(shm) = Shm::startup(&config, 1000) else {
            panic!("no segment")
        };
        let key = shm.base.addr() + 4096;
        assert!(shm.find_block(key).is_none());
        shm.protect();
        let block = shm.share_block(0, key, 100, &mut |p| {
            // SAFETY: 100 bytes from `p` on are this block's.
            unsafe { p.write_bytes(7, 100) };
        });
        let block = block.expect("room for a block");
        assert_eq!(block.addr().get() % 16, 0);
        assert!(shm.contains(block.addr().get()));
        assert_eq!(shm.find_block(key), Some(block));
        // The first one stays.
        let again = shm.share_block(0, key, 100, &mut |_| panic!("made twice"));
        assert_eq!(again, Some(block));
        // SAFETY: written above.
        assert_eq!(unsafe { block.add(99).read() }, 7);
        // A quarter of the region is for the images.
        let region = shm.map_size - shm.size;
        assert!(shm
            .share_block(0, key + 1, region / 4 * 3, &mut |_| panic!("no room"))
            .is_none());
        assert_eq!(shm.num_blocks(), 1);
        assert_eq!(shm.numbers(5), Some(1 << 31));
        shm.schedule_restart(RestartReason::User, 1000, 0, &mut |_| {});
        assert!(matches!(
            shm.restart_if_pending(1001, 1001, 0, &mut |_| {}),
            Ok(Some(RestartReason::User))
        ));
        assert_eq!(shm.numbers(0), Some((1 << 31) + 5));
        assert_eq!(shm.numbers(u32::MAX / 2), None);
        assert!(shm.find_block(key).is_none());
        assert_eq!(shm.num_blocks(), 0);
        // One who still reads what the restart gave up shares nothing.
        assert!(shm
            .share_block(0, key, 100, &mut |_| panic!("of before"))
            .is_none());
        assert_eq!(shm.num_blocks(), 0);
    }

    /// The empty cache's figures for these settings: what
    /// `/usr/bin/php8.5 -d opcache.enable_cli=1` (8.5.12) reports, less the 8
    /// bytes a hash slot that php-src master's `zend_accel_hash_entry` no
    /// longer takes (GH-24319), plus the 8 of master's
    /// `ZCSG(jit_dirty_func_infos)`.
    #[test]
    fn startup_charges_what_php_src_reports() {
        for (interned, files, slots, php85) in [
            (8, 10000, 16229, 9_167_944),
            (8, 4000, 7963, 8_771_176),
            (16, 4000, 7963, 17_159_784),
            (0, 4000, 7963, 382_576),
            (0, 10000, 16229, 779_344),
        ] {
            let used = php85 - 8 * slots + 8;
            let shm = Shm::startup(&config(128, interned, files), 1).unwrap();
            assert_eq!(shm.max_num_entries() as usize, slots);
            assert_eq!(shm.used_memory(), used, "interned={interned} files={files}");
            assert_eq!(shm.free_memory(), 128 * 1024 * 1024 - used);
            assert_eq!(shm.wasted_memory(), 0);
        }
    }

    #[test]
    fn scripts_are_found_under_their_path_and_extra_keys() {
        let shm = Shm::startup(&config(32, 0, 200), 1).unwrap();
        let mut log = quiet();
        let s = shm
            .add_script(
                b"/a/b.php",
                Some(b"b.php:/a"),
                7,
                true,
                1000,
                5,
                0,
                0.05,
                180,
                &mut log,
            )
            .unwrap();
        let Added::Stored(s) = s else { panic!() };
        assert_eq!(s.path(), b"/a/b.php");
        assert_eq!(s.memory_consumption(), 1000);
        assert_eq!(shm.num_direct_entries(), 1);
        assert_eq!(shm.num_entries(), 2);
        assert_eq!(shm.find(b"b.php:/a", 0).map(|s| s.id), Some(s.id));
        assert!(shm.is_indirect(b"b.php:/a", 0));
        let again = shm
            .add_script(
                b"/a/b.php",
                Some(b"b.php:/other"),
                7,
                true,
                1000,
                5,
                0,
                0.05,
                180,
                &mut log,
            )
            .unwrap();
        assert!(matches!(again, Added::Existing(e) if e.id == s.id));
        assert_eq!(shm.num_entries(), 3);
        assert_eq!(shm.find(b"b.php:/other", 0).map(|s| s.id), Some(s.id));
    }

    /// Stores a script that is not cached yet.
    fn store<'a>(shm: &'a Shm, path: &[u8], key: Option<&[u8]>) -> &'a SharedScript {
        let mut log = quiet();
        match shm
            .add_script(path, key, 1, false, 64, 1, 0, 0.05, 180, &mut log)
            .unwrap()
        {
            Added::Stored(s) => s,
            Added::Existing(_) => panic!("{} is cached", String::from_utf8_lossy(path)),
        }
    }

    /// The scripts `opcache_get_status()` lists: entry key and script path.
    fn listed(shm: &Shm) -> Vec<(String, String)> {
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        let mut all: Vec<_> = shm
            .scripts()
            .iter()
            .map(|(key, script)| (text(key), text(script.path())))
            .collect();
        all.sort();
        all
    }

    fn found(shm: &Shm, key: &str) -> Option<u64> {
        shm.find(key.as_bytes(), 0).map(|s| s.id)
    }

    /// GH-24319 (`ext/opcache/tests/gh24319_002.phpt`): the key of a
    /// discarded script becomes an alias when the script it now names is
    /// stored with it, and the keys that led to it follow the chain.
    #[test]
    fn keys_follow_a_chain_of_aliases() {
        let shm = Shm::startup(&config(32, 0, 200), 1).unwrap();
        let mut log = quiet();
        let a = store(&shm, b"/a", None);
        shm.add_key(b"/alias", b"/a", 0, 0.05, 180, 1, &mut log);
        assert_eq!(found(&shm, "/alias"), Some(a.id));
        assert_eq!((shm.num_direct_entries(), shm.num_entries()), (1, 2));
        // (New keys are no change of what a key leads to.)
        let changes = shm.changes();
        assert_eq!(changes, 0);

        // "/a" now names "/b": its entry stops being a direct one.
        shm.discard(a, 0.05, 180, 1, &mut log);
        let b = store(&shm, b"/b", Some(b"/a"));
        assert_ne!(shm.changes(), changes);
        assert!(shm.is_indirect(b"/a", 0));
        assert_eq!((shm.num_direct_entries(), shm.num_entries()), (1, 3));
        for key in ["/a", "/alias", "/b"] {
            assert_eq!(found(&shm, key), Some(b.id), "{key}");
        }

        // "/b" now names "/c": "/alias" -> "/a" -> "/b" -> "/c".
        shm.discard(b, 0.05, 180, 1, &mut log);
        let c = store(&shm, b"/c", Some(b"/b"));
        assert_eq!((shm.num_direct_entries(), shm.num_entries()), (1, 4));
        for key in ["/a", "/alias", "/b", "/c"] {
            assert_eq!(found(&shm, key), Some(c.id), "{key}");
        }
        assert_eq!(listed(&shm), [("/c".to_string(), "/c".to_string())]);

        // A new copy of the last script is seen through every key.
        shm.discard(c, 0.05, 180, 1, &mut log);
        let changes = shm.changes();
        let c2 = store(&shm, b"/c", Some(b"/alias"));
        assert_ne!(c2.id, c.id);
        assert_ne!(shm.changes(), changes);
        assert_eq!((shm.num_direct_entries(), shm.num_entries()), (1, 4));
        for key in ["/a", "/alias", "/b", "/c"] {
            assert_eq!(found(&shm, key), Some(c2.id), "{key}");
        }
        assert_eq!(listed(&shm), [("/c".to_string(), "/c".to_string())]);
    }

    /// GH-24319: "/y" is an extra key of "/x"; then "/y" becomes a script of
    /// its own, stored with "/x" as its key. The script is put in the entry
    /// "/y" leads to, that of "/x", and "/x" is not made to stand for
    /// itself.
    #[test]
    fn an_alias_that_leads_back_to_an_entry_does_not_make_it_name_itself() {
        let shm = Shm::startup(&config(32, 0, 200), 1).unwrap();
        let mut log = quiet();
        let x = store(&shm, b"/x", None);
        shm.add_key(b"/y", b"/x", 0, 0.05, 180, 1, &mut log);
        shm.discard(x, 0.05, 180, 1, &mut log);
        let y = store(&shm, b"/y", Some(b"/x"));
        assert_eq!(y.path(), b"/y");
        assert_eq!(found(&shm, "/x"), Some(y.id));
        assert_eq!(found(&shm, "/y"), Some(y.id));
        assert!(!shm.is_indirect(b"/x", 0));
        assert!(shm.is_indirect(b"/y", 0));
        assert_eq!((shm.num_direct_entries(), shm.num_entries()), (1, 2));
        // The one direct entry is that of "/x", and it has the script of "/y".
        assert_eq!(listed(&shm), [("/x".to_string(), "/y".to_string())]);
    }

    /// `zend_accel_hash_update` resolves the entry a new key is to stand
    /// for at once: a key added through another key names the script's own
    /// entry, and stays with the script when the other key moves on. A key
    /// that exists is left as it is (`zend_accel_add_key`).
    #[test]
    fn an_extra_key_names_the_direct_entry_and_is_added_once() {
        let shm = Shm::startup(&config(32, 0, 200), 1).unwrap();
        let mut log = quiet();
        let a = store(&shm, b"/a", Some(b"k1"));
        shm.add_key(b"k2", b"k1", 0, 0.05, 180, 1, &mut log);
        assert_eq!(shm.num_entries(), 3);
        let b = store(&shm, b"/b", Some(b"k1"));
        assert_eq!(found(&shm, "k1"), Some(b.id));
        assert_eq!(found(&shm, "k2"), Some(a.id));
        assert_eq!(found(&shm, "/a"), Some(a.id));
        // "k2" is a key of "/a" already: it is not moved to "/b".
        shm.add_key(b"k2", b"/b", 0, 0.05, 180, 1, &mut log);
        assert_eq!(found(&shm, "k2"), Some(a.id));
        assert_eq!((shm.num_direct_entries(), shm.num_entries()), (2, 4));
        assert_eq!(
            listed(&shm),
            [
                ("/a".to_string(), "/a".to_string()),
                ("/b".to_string(), "/b".to_string())
            ]
        );
    }

    /// The script takes the table's last entry: its extra key is refused
    /// ("No more entries in hash table!") and the memory marked exhausted,
    /// while the script stays cached under its path.
    #[test]
    fn a_key_that_does_not_fit_leaves_the_script_cached() {
        let shm = Shm::startup(&config(8, 0, 5), 1).unwrap();
        for i in 0..4 {
            store(&shm, format!("/{i}.php").as_bytes(), None);
        }
        let mut full = 0;
        let mut log = |ev: LogEvent<'_>| {
            if matches!(ev, LogEvent::HashFull) {
                full += 1;
            }
        };
        let stored = shm
            .add_script(
                b"/4.php",
                Some(b"key"),
                1,
                false,
                64,
                1,
                0,
                0.05,
                180,
                &mut log,
            )
            .unwrap();
        let Added::Stored(s) = stored else { panic!() };
        assert_eq!(full, 1);
        assert!(shm.memory_exhausted());
        assert_eq!(found(&shm, "/4.php"), Some(s.id));
        assert_eq!(found(&shm, "key"), None);
        assert_eq!((shm.num_direct_entries(), shm.num_entries()), (5, 5));
    }

    #[test]
    fn a_discarded_script_wastes_its_memory_until_a_restart() {
        let shm = Shm::startup(&config(32, 0, 200), 1).unwrap();
        let mut log = quiet();
        let used = shm.used_memory();
        let Added::Stored(s) = shm
            .add_script(b"/x.php", None, 7, true, 4096, 5, 0, 0.05, 180, &mut log)
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(shm.used_memory(), used + 4096);
        shm.discard(s, 0.05, 180, 6, &mut log);
        assert!(s.corrupted());
        assert_eq!(s.timestamp(), 0);
        assert_eq!(shm.wasted_memory(), 4096);
        assert_eq!(shm.used_memory(), used);
        // Still listed and keyed: a new copy replaces it in place.
        assert_eq!(shm.num_direct_entries(), 1);
        let Added::Stored(t) = shm
            .add_script(b"/x.php", None, 8, true, 4096, 6, 0, 0.05, 180, &mut log)
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(t.id, s.id);
        assert_eq!(shm.num_direct_entries(), 1);
        assert_eq!(shm.find(b"/x.php", 0).map(|x| x.id), Some(t.id));
    }

    #[test]
    fn a_payload_is_shared_uncharged_and_emptied_by_a_restart() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let mut log = quiet();
        let Added::Stored(s) = shm
            .add_script(b"/p.php", None, 7, true, 4096, 5, 0, 0.05, 180, &mut log)
            .unwrap()
        else {
            panic!()
        };
        let used = shm.used_memory();
        assert!(s.payload().is_none());
        assert!(shm.set_payload_parts(s, &[b"compiled", b"", b" bytes"]));
        assert_eq!(s.payload(), Some(&b"compiled bytes"[..]));
        assert_eq!(shm.used_memory(), used);
        assert_eq!(shm.payload_used(), 16);
        // The first payload stays.
        assert!(shm.set_payload(s, b"other"));
        assert_eq!(s.payload(), Some(&b"compiled bytes"[..]));
        // An empty payload is still a payload.
        let Added::Stored(e) = shm
            .add_script(b"/e.php", None, 7, true, 64, 5, 0, 0.05, 180, &mut log)
            .unwrap()
        else {
            panic!()
        };
        assert!(shm.set_payload(e, b""));
        assert_eq!(e.payload(), Some(&b""[..]));
        // A discarded script takes no payload.
        let Added::Stored(d) = shm
            .add_script(b"/d.php", None, 7, true, 64, 5, 0, 0.05, 180, &mut log)
            .unwrap()
        else {
            panic!()
        };
        shm.discard(d, 0.05, 180, 6, &mut log);
        assert!(!shm.set_payload(d, b"x"));
        // One too large for the region is refused, the script stays cached.
        let Added::Stored(b) = shm
            .add_script(b"/b.php", None, 7, true, 64, 5, 0, 0.05, 180, &mut log)
            .unwrap()
        else {
            panic!()
        };
        assert!(!shm.set_payload(b, &vec![0u8; 9 * 1024 * 1024]));
        assert!(b.payload().is_none());
        shm.schedule_restart(RestartReason::User, 10, 180, &mut log);
        shm.restart_if_pending(11, 11, 180, &mut log).unwrap();
        assert_eq!(shm.payload_used(), 0);
    }

    #[test]
    fn a_preload_image_survives_a_restart_and_is_read_by_a_forked_child() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let mut log = quiet();
        assert!(shm.preload().is_none());
        let Added::Stored(s) = shm
            .add_script(b"/p.php", None, 7, true, 64, 5, 0, 0.05, 180, &mut log)
            .unwrap()
        else {
            panic!()
        };
        // The preload script's own scripts were cached before the image.
        assert!(shm.set_payload(s, b"script"));
        let used = shm.used_memory();
        assert!(shm.set_preload(b"preloaded declarations"));
        let with_image = shm.payload_used();
        assert_eq!(shm.preload(), Some(&b"preloaded declarations"[..]));
        assert_eq!(shm.used_memory(), used, "not charged");
        // The first image stays.
        assert!(shm.set_preload(b"other"));
        assert_eq!(shm.preload(), Some(&b"preloaded declarations"[..]));
        // SAFETY: the child only reads the segment and exits at once.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let ok = shm.preload() == Some(&b"preloaded declarations"[..]);
            // SAFETY: leaves the forked test process at once.
            unsafe { libc::_exit(i32::from(!ok)) };
        }
        let mut status = 0;
        // SAFETY: waits for the child forked above.
        unsafe { libc::waitpid(pid, &raw mut status, 0) };
        assert_eq!(status, 0);

        // A restart empties the script payloads but keeps the image, and
        // new payloads go after it.
        let Added::Stored(t) = shm
            .add_script(b"/t.php", None, 7, true, 64, 5, 0, 0.05, 180, &mut log)
            .unwrap()
        else {
            panic!()
        };
        assert!(shm.set_payload(t, b"later"));
        let kept = shm.payload_used();
        shm.schedule_restart(RestartReason::User, 20, 180, &mut log);
        shm.restart_if_pending(21, 21, 180, &mut log).unwrap();
        assert_eq!(shm.preload(), Some(&b"preloaded declarations"[..]));
        assert_eq!(shm.payload_used(), with_image);
        assert!(kept > with_image);
    }

    #[test]
    fn a_forked_child_reads_a_payload_the_parent_stored() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let mut log = quiet();
        let Added::Stored(s) = shm
            .add_script(b"/p.php", None, 7, true, 64, 5, 0, 0.05, 180, &mut log)
            .unwrap()
        else {
            panic!()
        };
        assert!(shm.set_payload(s, b"from the parent"));
        // SAFETY: the child only reads the segment and exits at once.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let ok = shm
                .find(b"/p.php", 0)
                .and_then(SharedScript::payload)
                .is_some_and(|p| p == b"from the parent");
            // SAFETY: leaves the forked test process at once.
            unsafe { libc::_exit(i32::from(!ok)) };
        }
        let mut status = 0;
        // SAFETY: waits for the child forked above.
        unsafe { libc::waitpid(pid, &raw mut status, 0) };
        assert_eq!(status, 0);
    }

    #[test]
    fn a_restart_waits_for_a_request_and_resets_the_counters() {
        let shm = Shm::startup(&config(32, 0, 200), 1).unwrap();
        let mut log = quiet();
        shm.add_script(b"/x.php", None, 7, true, 4096, 5, 0, 0.05, 180, &mut log)
            .unwrap();
        shm.count_hit();
        shm.count_miss();
        assert_eq!(shm.restart_if_pending(10, 10, 180, &mut log), Ok(None));
        shm.schedule_restart(RestartReason::User, 10, 180, &mut log);
        assert!(shm.restart_pending());
        assert!(!shm.accelerator_enabled());
        assert_eq!(shm.force_restart_time(), 190);
        assert_eq!(
            shm.restart_if_pending(11, 11, 180, &mut log),
            Ok(Some(RestartReason::User))
        );
        assert!(!shm.restart_pending());
        assert!(shm.accelerator_enabled());
        assert_eq!(shm.manual_restarts(), 1);
        assert_eq!((shm.hits(), shm.misses()), (0, 0));
        assert_eq!(shm.num_entries(), 0);
        assert!(shm.find(b"/x.php", 0).is_none());
        assert_eq!(shm.last_restart_time(), 11);
        // A second restart in the same second still moves the time on.
        shm.schedule_restart(RestartReason::User, 11, 0, &mut log);
        assert_eq!(shm.force_restart_time(), 0);
        shm.restart_if_pending(11, 11, 0, &mut log).unwrap();
        assert_eq!(shm.last_restart_time(), 12);
    }

    #[test]
    fn a_full_table_or_segment_refuses_scripts() {
        let shm = Shm::startup(&config(8, 0, 5), 1).unwrap();
        let mut log = quiet();
        for i in 0..5 {
            shm.add_script(
                format!("/{i}.php").as_bytes(),
                None,
                1,
                true,
                100,
                1,
                0,
                0.05,
                180,
                &mut log,
            )
            .unwrap();
        }
        assert_eq!(
            shm.add_script(b"/5.php", None, 1, true, 100, 1, 0, 0.05, 180, &mut log)
                .unwrap_err(),
            AddRefused::HashFull
        );
        assert!(shm.memory_exhausted());
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let free = shm.free_memory();
        let err = shm
            .add_script(
                b"/big.php",
                None,
                1,
                true,
                free + 8,
                1,
                0,
                0.05,
                180,
                &mut log,
            )
            .unwrap_err();
        assert_eq!(
            err,
            AddRefused::OutOfMemory {
                size: free + 8,
                free
            }
        );
        assert!(!shm.memory_exhausted(), "more than MIN_FREE_MEMORY is left");
    }

    #[test]
    fn scripts_are_listed_by_bucket_newest_first() {
        let shm = Shm::startup(&config(8, 0, 5), 1).unwrap();
        let mut log = quiet();
        for p in ["/a", "/b", "/c", "/d"] {
            shm.add_script(p.as_bytes(), None, 1, true, 8, 1, 0, 0.05, 180, &mut log)
                .unwrap();
        }
        let mut expected: Vec<(u64, usize, &str)> = ["/a", "/b", "/c", "/d"]
            .iter()
            .enumerate()
            .map(|(i, p)| {
                (
                    php_runtime::string::zend_hash_bytes(p.as_bytes()) % 5,
                    usize::MAX - i,
                    *p,
                )
            })
            .collect();
        expected.sort_unstable();
        let got: Vec<&[u8]> = shm.scripts().iter().map(|(_, s)| s.path()).collect();
        let want: Vec<&[u8]> = expected.iter().map(|e| e.2.as_bytes()).collect();
        assert_eq!(got, want);
        let keys: Vec<&[u8]> = shm.scripts().iter().map(|(key, _)| *key).collect();
        assert_eq!(keys, want);
    }

    #[test]
    fn scripts_keep_c_order_under_a_root_hash_and_are_found_by_cached_hash() {
        let shm = Shm::startup(&config(8, 0, 5), 1).unwrap();
        let mut log = quiet();
        let root = 0x5a5a_1234_u64;
        let paths: [&[u8]; 5] = [
            b"/var/www/w/includes/libs/objectcache/BagOStuff.php",
            b"/x",
            b"/var/www/w/vendor/wikimedia/\xc3\xa9t\xc3\xa9/Lib.php",
            b"/var/www/w/includes/a.php",
            b"/srv/abcdefgh",
        ];
        for p in paths {
            shm.add_script(p, None, 1, true, 8, 1, root, 0.05, 180, &mut log)
                .unwrap();
        }
        let mut expected: Vec<(u64, usize, &[u8])> = paths
            .iter()
            .enumerate()
            .map(|(i, p)| {
                (
                    (php_runtime::string::zend_hash_bytes(p) ^ root) % 5,
                    usize::MAX - i,
                    *p,
                )
            })
            .collect();
        expected.sort_unstable();
        let got: Vec<&[u8]> = shm.scripts().iter().map(|(_, s)| s.path()).collect();
        let want: Vec<&[u8]> = expected.iter().map(|e| e.2).collect();
        assert_eq!(got, want);
        for p in paths {
            let z = php_runtime::ZStr::new(p);
            let by_hash = shm
                .find_hashed(p, z.hash_value(), root)
                .map(SharedScript::path);
            assert_eq!(by_hash, Some(p));
            assert_eq!(shm.find(p, root).map(SharedScript::path), Some(p));
            assert!(shm.find_hashed(p, z.hash_value(), root ^ 1).is_none());
        }
        assert!(shm.find(b"/var/www/w/includes/b.php", root).is_none());
    }

    #[test]
    fn a_forked_child_shares_the_segment() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let mut log = quiet();
        // SAFETY: the child only touches the segment and exits at once.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let mut log = |_: LogEvent<'_>| {};
            let ok = shm
                .add_script(b"/child.php", None, 1, true, 64, 1, 0, 0.05, 180, &mut log)
                .is_ok();
            shm.count_hit();
            // SAFETY: leaves the forked test process at once.
            unsafe { libc::_exit(i32::from(!ok)) };
        }
        let mut status = 0;
        // SAFETY: waits for the child forked above.
        unsafe { libc::waitpid(pid, &raw mut status, 0) };
        assert_eq!(status, 0);
        assert!(shm.find(b"/child.php", 0).is_some());
        assert_eq!(shm.hits(), 1);
        shm.add_script(b"/parent.php", None, 1, true, 64, 1, 0, 0.05, 180, &mut log)
            .unwrap();
        assert_eq!(shm.num_direct_entries(), 2);
    }

    #[test]
    fn a_reader_of_this_process_blocks_a_restart_until_it_leaves() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let mut log = quiet();
        shm.add_script(b"/a.php", None, 1, true, 64, 1, 0, 0.05, 180, &mut log)
            .unwrap();
        assert!(shm.reader_enter(&mut log));
        assert!(shm.reader_enter(&mut log));
        shm.schedule_restart(RestartReason::User, 10, 180, &mut log);
        // Two active readers block restart.
        assert_eq!(shm.restart_if_pending(11, 11, 180, &mut log), Ok(None));
        // First reader leaves: one reader still blocks restart.
        shm.reader_leave();
        assert_eq!(shm.restart_if_pending(11, 11, 180, &mut log), Ok(None));
        // Last reader leaves: restart now completes.
        shm.reader_leave();
        assert_eq!(
            shm.restart_if_pending(11, 11, 180, &mut log),
            Ok(Some(RestartReason::User))
        );
        assert_eq!(shm.manual_restarts(), 1);
    }

    #[test]
    fn interned_strings_buffer_shares_across_fork_and_restores_on_restart() {
        let shm = Shm::startup(&config(32, 2, 200), 1).unwrap();
        let mut log = quiet();
        assert_eq!(shm.interned_buffer_size(), 2 * 1024 * 1024);
        assert_eq!(
            shm.interned_used_memory() + shm.interned_free_memory(),
            shm.interned_buffer_size()
        );
        // Permanent startup string.
        let perm_bytes = b"permanent_startup_identifier";
        let perm_hash = php_runtime::string::hash_bytes_fast(perm_bytes);
        let p_perm = shm.intern_string(perm_hash, perm_bytes, &mut log).unwrap();
        assert_eq!(shm.interned_string_count(), 1);
        shm.save_interned_strings_state();

        // Child interns a post-startup string across fork().
        let dyn_bytes = b"child_post_startup_identifier";
        let dyn_hash = php_runtime::string::hash_bytes_fast(dyn_bytes);
        // SAFETY: child only interns into SHM and exits immediately.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let mut log = |_: LogEvent<'_>| {};
            let ok = shm.intern_string(dyn_hash, dyn_bytes, &mut log).is_some();
            // SAFETY: exit child immediately.
            unsafe { libc::_exit(i32::from(!ok)) };
        }
        let mut status = 0;
        // SAFETY: wait for child.
        unsafe { libc::waitpid(pid, &raw mut status, 0) };
        assert_eq!(status, 0);
        assert_eq!(shm.interned_string_count(), 2);
        let p_dyn = shm.find_interned(dyn_hash, dyn_bytes).unwrap();
        // SAFETY: block lives in SHM until restart.
        let zs = unsafe { php_runtime::string::zstr_from_uncounted(p_dyn) };
        assert_eq!(zs.as_bytes(), dyn_bytes);
        assert!(zs.is_interned());
        drop(zs);

        // Restart wipes post-startup string but keeps permanent string.
        shm.schedule_restart(RestartReason::User, 10, 180, &mut log);
        assert_eq!(
            shm.restart_if_pending(11, 11, 180, &mut log),
            Ok(Some(RestartReason::User))
        );
        assert_eq!(shm.interned_string_count(), 1);
        assert_eq!(shm.find_interned(perm_hash, perm_bytes), Some(p_perm));
        assert!(shm.find_interned(dyn_hash, dyn_bytes).is_none());
    }

    /// The lines a segment asked to log, with their levels.
    fn collect(lines: &mut Vec<String>) -> impl FnMut(LogEvent<'_>) + '_ {
        |ev| {
            lines.push(match ev {
                LogEvent::Warning(m) => format!("W {m}"),
                LogEvent::Debug(m) => format!("D {m}"),
                LogEvent::Error(m) => format!("E {m}"),
                LogEvent::RestartScheduled(r) => {
                    format!("D Restart Scheduled! Reason: {}", r.text())
                }
                LogEvent::Restarting => "D Restarting!".to_owned(),
                other => format!("{other:?}"),
            });
        }
    }

    /// Runs `child` in a forked process and returns the pid; the child
    /// leaves with what `child` returns.
    fn fork_child(child: impl FnOnce() -> i32) -> libc::pid_t {
        // SAFETY: the child only uses the segment and system calls, and
        // leaves through `_exit`.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            let status = child();
            // SAFETY: leaves the forked test process at once.
            unsafe { libc::_exit(status) };
        }
        pid
    }

    fn wait_for(pid: libc::pid_t) -> i32 {
        let mut status = 0;
        // SAFETY: waits for a child forked by this test.
        unsafe { libc::waitpid(pid, &raw mut status, 0) };
        status
    }

    /// A pipe: (read end, write end).
    fn pipe() -> (i32, i32) {
        let mut fds = [0; 2];
        // SAFETY: a plain pipe for the test's own processes.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    fn read_byte(fd: i32) -> Option<u8> {
        let mut b = 0u8;
        // SAFETY: reads one byte into a local.
        let n = unsafe { libc::read(fd, (&raw mut b).cast(), 1) };
        (n == 1).then_some(b)
    }

    fn write_byte(fd: i32, b: u8) {
        // SAFETY: writes one byte from a local.
        unsafe { libc::write(fd, (&raw const b).cast(), 1) };
    }

    fn close(fd: i32) {
        // SAFETY: closes a descriptor this test opened.
        unsafe { libc::close(fd) };
    }

    #[test]
    fn scheduling_a_restart_saves_the_state_before_it_is_pending() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let mut log = quiet();
        // `opcache.force_restart_timeout` is used as C uses it: any value
        // but 0 sets the time.
        shm.schedule_restart(RestartReason::Hash, 100, -5, &mut log);
        assert_eq!(shm.force_restart_time(), 95);
        assert!(shm.restart_pending());
        assert!(!shm.accelerator_enabled());
        // Not scheduled twice: the first reason and time stay.
        shm.schedule_restart(RestartReason::User, 200, 30, &mut log);
        assert_eq!(shm.force_restart_time(), 95);
        assert_eq!(
            shm.restart_if_pending(201, 201, 30, &mut log),
            Ok(Some(RestartReason::Hash))
        );
        assert_eq!((shm.hash_restarts(), shm.manual_restarts()), (1, 0));
        assert!(shm.accelerator_enabled());
    }

    /// What a process killed inside a restart leaves (GH-25785): the
    /// restart still pending, the cache disabled, the restart marked as
    /// running, the tables partly reset. The next request redoes it.
    #[test]
    fn a_restart_killed_midway_is_redone_by_the_next_request() {
        let shm = Shm::startup(&config(32, 4, 200), 1).unwrap();
        let mut log = quiet();
        shm.add_script(b"/x.php", None, 7, true, 4096, 5, 0, 0.05, 180, &mut log)
            .unwrap();
        shm.add_script(b"/y.php", None, 7, true, 4096, 5, 0, 0.05, 180, &mut log)
            .unwrap();
        shm.count_hit();
        shm.schedule_restart(RestartReason::Oom, 10, 0, &mut log);
        // The killed process got as far as emptying the hash table.
        let g = shm.g();
        g.restart_in_progress.store(true, Ordering::Release);
        g.hits.store(0, Ordering::Relaxed);
        for head in shm.heads() {
            head.store(0, Ordering::Relaxed);
        }
        assert!(shm.restart_pending());
        assert!(!shm.accelerator_enabled());
        assert_eq!(shm.oom_restarts(), 0);

        // The mark of a running restart is not believed without its lock.
        let mut lines = Vec::new();
        assert!(!shm.restart_is_active(&mut collect(&mut lines)));
        assert!(!shm.restart_in_progress());
        assert_eq!(lines, Vec::<String>::new());

        assert_eq!(
            shm.restart_if_pending(11, 11, 0, &mut log),
            Ok(Some(RestartReason::Oom))
        );
        assert!(!shm.restart_pending());
        assert!(!shm.restart_in_progress());
        assert!(shm.accelerator_enabled());
        assert_eq!(shm.oom_restarts(), 1);
        assert_eq!(shm.num_entries(), 0);
        assert_eq!(shm.num_direct_entries(), 0);
        assert!(shm.find(b"/x.php", 0).is_none());
        assert_eq!(shm.last_restart_time(), 11);
        // The cache works again.
        assert!(matches!(
            shm.add_script(b"/x.php", None, 7, true, 4096, 12, 0, 0.05, 180, &mut log),
            Ok(Added::Stored(_))
        ));
    }

    /// A process killed while scheduling leaves the restart pending with
    /// the cache still marked enabled: the saved status is the right one,
    /// and the restart brings the cache back enabled.
    #[test]
    fn a_restart_left_pending_with_the_cache_enabled_restores_it_enabled() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let mut log = quiet();
        shm.schedule_restart(RestartReason::User, 10, 0, &mut log);
        shm.g().accelerator_enabled.store(true, Ordering::Release);
        assert!(shm.restart_pending() && shm.accelerator_enabled());
        assert_eq!(
            shm.restart_if_pending(11, 11, 0, &mut log),
            Ok(Some(RestartReason::User))
        );
        assert!(shm.accelerator_enabled());
        assert!(!shm.restart_pending());
        assert_eq!(shm.manual_restarts(), 1);
    }

    #[test]
    fn a_running_restart_is_seen_by_another_process_while_it_holds_the_lock() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let mut log = quiet();
        assert!(!shm.restart_is_active(&mut log));
        // This process "restarts": the mark and the restart lock.
        shm.restart_enter(&mut log);
        assert!(shm.restart_in_progress());
        let pid = fork_child(|| {
            let mut log = quiet();
            // Another process sees the lock holder and keeps the mark.
            i32::from(!(shm.restart_is_active(&mut log) && shm.restart_in_progress()))
        });
        assert_eq!(wait_for(pid), 0);
        shm.restart_leave(&mut log);
        assert!(!shm.restart_in_progress());
        assert!(!shm.restart_is_active(&mut log));
    }

    /// A reader in another process stops a restart, without a timeout and
    /// before the timeout is due; once it has left, the restart runs.
    #[test]
    fn a_reader_in_another_process_blocks_a_restart_until_it_leaves() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let (entered_r, entered_w) = pipe();
        let (leave_r, leave_w) = pipe();
        let pid = fork_child(|| {
            let mut log = quiet();
            if !shm.reader_enter(&mut log) {
                return 1;
            }
            write_byte(entered_w, 1);
            let _ = read_byte(leave_r);
            shm.reader_leave();
            write_byte(entered_w, 2);
            let _ = read_byte(leave_r);
            0
        });
        assert_eq!(read_byte(entered_r), Some(1));
        let mut lines = Vec::new();
        {
            let mut log = collect(&mut lines);
            shm.schedule_restart(RestartReason::User, 10, 180, &mut log);
            assert_eq!(shm.restart_if_pending(11, 11, 180, &mut log), Ok(None));
            assert_eq!(shm.restart_if_pending(189, 189, 180, &mut log), Ok(None));
        }
        assert_eq!(lines, ["D Restart Scheduled! Reason: user"]);
        assert!(shm.restart_pending());
        // The reader leaves (its process stays): the restart runs.
        write_byte(leave_w, 1);
        assert_eq!(read_byte(entered_r), Some(2));
        let mut log = quiet();
        assert_eq!(
            shm.restart_if_pending(12, 12, 180, &mut log),
            Ok(Some(RestartReason::User))
        );
        write_byte(leave_w, 1);
        assert_eq!(wait_for(pid), 0);
        for fd in [entered_r, entered_w, leave_r, leave_w] {
            close(fd);
        }
    }

    /// Past `opcache.force_restart_timeout` the readers of other processes
    /// are ended, with `SIGTERM` first; the next request then restarts.
    #[test]
    fn a_forced_restart_ends_the_readers_of_other_processes() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let (entered_r, entered_w) = pipe();
        // The reader is not a child of the process that forces the
        // restart: this test reaps it, as a process manager would.
        let reader = fork_child(|| {
            let mut log = quiet();
            if !shm.reader_enter(&mut log) {
                return 1;
            }
            write_byte(entered_w, 1);
            loop {
                // SAFETY: waits for the signal that ends this child.
                unsafe { libc::pause() };
            }
        });
        assert_eq!(read_byte(entered_r), Some(1));
        let mut log = quiet();
        shm.schedule_restart(RestartReason::User, 10, 5, &mut log);
        assert_eq!(shm.force_restart_time(), 15);
        let (lines_r, lines_w) = pipe();
        let forcer = fork_child(|| {
            let mut lines = Vec::new();
            let result = shm.restart_if_pending(15, 15, 5, &mut collect(&mut lines));
            // One attempt, unless the parent test was slow to reap the
            // reader: the next attempt then finds it gone.
            let attempt = format!("W Attempting to kill locker {reader}");
            let gone = [
                format!("W Killed locker {reader}"),
                format!("W Process {reader} died before SIGKILL was sent"),
            ];
            let said = lines.len() >= 3
                && lines[0]
                    == format!("W Forced restart at 15 (after 5 seconds), locked by {reader}")
                && lines[1..lines.len() - 1].iter().all(|l| *l == attempt)
                && gone.contains(&lines[lines.len() - 1]);
            let ok = result == Ok(None) && said && shm.force_restart_time() == 0;
            if !ok {
                let text = format!("{result:?} {lines:?} {}\n", shm.force_restart_time());
                // SAFETY: reports the mismatch to the parent test.
                unsafe { libc::write(lines_w, text.as_ptr().cast(), text.len()) };
            }
            i32::from(!ok)
        });
        // Reaps the reader as soon as the signal ends it.
        let status = wait_for(reader);
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGTERM);
        let forcer_status = wait_for(forcer);
        close(lines_w);
        let mut report = Vec::new();
        while let Some(b) = read_byte(lines_r) {
            report.push(b);
        }
        assert_eq!(
            (forcer_status, String::from_utf8_lossy(&report).as_ref()),
            (0, "")
        );
        // Nobody is left: the restart runs.
        assert_eq!(
            shm.restart_if_pending(16, 16, 5, &mut log),
            Ok(Some(RestartReason::User))
        );
        for fd in [entered_r, entered_w, lines_r] {
            close(fd);
        }
    }

    /// Threads cannot be killed: past the timeout a restart that this
    /// process's own readers hold up is reported, once a timeout.
    #[test]
    fn a_restart_delayed_by_this_process_is_reported_once_a_timeout() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let mut lines = Vec::new();
        {
            let mut log = collect(&mut lines);
            assert!(shm.reader_enter(&mut log));
            assert!(shm.reader_enter(&mut log));
            shm.schedule_restart(RestartReason::User, 100, 30, &mut log);
            assert_eq!(shm.restart_if_pending(129, 129, 30, &mut log), Ok(None));
            assert_eq!(shm.restart_if_pending(131, 131, 30, &mut log), Ok(None));
            assert_eq!(shm.restart_if_pending(140, 140, 30, &mut log), Ok(None));
            assert_eq!(shm.restart_if_pending(161, 161, 30, &mut log), Ok(None));
            shm.reader_leave();
            shm.reader_leave();
            assert_eq!(
                shm.restart_if_pending(162, 162, 30, &mut log),
                Ok(Some(RestartReason::User))
            );
        }
        let pid = std::process::id();
        assert_eq!(
            lines,
            [
                "D Restart Scheduled! Reason: user".to_owned(),
                format!("W Restart delayed for 31 seconds by 2 threads of process {pid} still using the cache"),
                format!("W Restart delayed for 61 seconds by 2 threads of process {pid} still using the cache"),
                "D Restarting!".to_owned(),
            ]
        );
    }

    /// While a restart runs in another process a request waits at its
    /// startup for the reader lock, instead of running on the cache that
    /// is being emptied.
    #[test]
    fn a_request_waits_at_its_startup_while_another_process_restarts() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let mut log = quiet();
        let (held_r, held_w) = pipe();
        let (release_r, release_w) = pipe();
        // The other process holds what a restart holds: the write lock on
        // the reader byte.
        let restarter = fork_child(|| {
            if shm.fcntl_once(libc::F_SETLK, F_WRLCK, 1).is_err() {
                return 1;
            }
            write_byte(held_w, 1);
            let _ = read_byte(release_r);
            0
        });
        assert_eq!(read_byte(held_r), Some(1));
        let entered = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut log = quiet();
                assert!(shm.reader_enter(&mut log));
                entered.store(true, Ordering::SeqCst);
            });
            std::thread::sleep(std::time::Duration::from_millis(150));
            assert!(!entered.load(Ordering::SeqCst));
            // The restart ends (its process leaves): the request goes on.
            write_byte(release_w, 1);
            assert_eq!(wait_for(restarter), 0);
        });
        assert!(entered.load(Ordering::SeqCst));
        // It is a reader now: it holds up a restart of its own process.
        shm.schedule_restart(RestartReason::User, 10, 0, &mut log);
        assert_eq!(shm.restart_if_pending(11, 11, 0, &mut log), Ok(None));
        shm.reader_leave();
        assert_eq!(
            shm.restart_if_pending(11, 11, 0, &mut log),
            Ok(Some(RestartReason::User))
        );
        for fd in [held_r, held_w, release_r, release_w] {
            close(fd);
        }
    }

    /// A string is linked into its bucket last, once it is written and the
    /// top has moved past it (GH-25785): a process killed in between only
    /// loses the string's space.
    #[test]
    fn a_string_a_killed_process_left_unlinked_only_takes_its_space() {
        let shm = Shm::startup(&config(8, 1, 200), 1).unwrap();
        let mut log = quiet();
        let hash = 0x1234_5678_9abc_def0_u64;
        let first = shm.intern_string(hash, b"first", &mut log).unwrap();
        // What the killed process leaves: the top moved, nothing linked.
        let g = shm.g();
        let top = g.istr_top.load(Ordering::Relaxed);
        g.istr_top.store(top + 64, Ordering::Release);
        // The bucket still ends at the first string, so lookups in it end,
        // and its next string is written past the lost one.
        let other = hash ^ (1 << 63);
        assert!(shm.find_interned(other, b"second").is_none());
        let second = shm.intern_string(other, b"second", &mut log).unwrap();
        let top = usize::try_from(top).unwrap();
        assert!(second as usize >= shm.base as usize + top + 64);
        assert_eq!(shm.intern_string(hash, b"first", &mut log), Some(first));
        assert_eq!(shm.intern_string(other, b"second", &mut log), Some(second));
        assert!(shm.find_interned(hash ^ (1 << 62), b"third").is_none());
    }
}
