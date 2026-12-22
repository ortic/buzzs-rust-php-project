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
//! (`zend_shared_alloc_lock`); a request that uses the segment holds a read
//! lock on byte 1 (`accel_activate_add`), so a restart waits until no
//! process is inside (`accel_is_inactive`). The lock file is a memfd, else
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
//!   slot: an 8-byte bucket pointer and a 40-byte `zend_accel_hash_entry`);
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
    AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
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
/// the hash table: `sizeof(zend_smm_shared_globals)`, the segment list and
/// `sizeof(zend_accel_shared_globals)`, each rounded up to 8 bytes. With
/// `opcache.interned_strings_buffer=8` and a 16229-slot hash table
/// `/usr/bin/php8.5` reports 9167944 bytes used by an empty cache:
/// 8388608 + 48 × 16229 + 344.
pub const SHARED_GLOBALS_SIZE: usize = 344;

/// The bytes one hash table slot takes: `zend_accel_hash_entry *` and a
/// `zend_accel_hash_entry` (`hash_value`, `key`, `next`, `data`,
/// `indirect`, padded to 40).
pub const HASH_SLOT_SIZE: usize = 48;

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
    path: *const u8,
    path_len: usize,
    timestamp: AtomicI64,
    corrupted: AtomicBool,
    memory_consumption: usize,
    hits: AtomicU64,
    last_used: AtomicI64,
    revalidate: AtomicI64,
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

    /// `timestamp` (0 once discarded, and for preloaded scripts).
    #[must_use]
    pub fn timestamp(&self) -> i64 {
        self.timestamp.load(Ordering::Relaxed)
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

    /// Counts a hit at `now` (`ZCSG(hits)++` and the script's own count,
    /// with `last_used`).
    pub fn record_hit(&self, now: i64) {
        self.last_used.store(now, Ordering::Relaxed);
        self.hits.fetch_add(1, Ordering::Relaxed);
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

/// `zend_accel_hash_entry`, with links as indexes into the entry array
/// (1-based; 0 ends a chain).
#[repr(C)]
struct Entry {
    hash_value: u64,
    key: *const u8,
    key_len: usize,
    next: u32,
    /// The script (a direct entry), or the tagged 1-based index of the
    /// entry this key stands for (an indirect one, [`indirect_data`]): one
    /// word, so that a reader sees kind and data of the same moment.
    data: AtomicUsize,
}

/// The [`Entry::data`] of an indirect entry (`ZEND_ACCEL_HASH_INDIRECT`):
/// the index of the entry it stands for with the low bit set, which a
/// script record's address, 8-aligned, never has.
fn indirect_data(target: u32) -> usize {
    (target as usize) << 1 | 1
}

/// The entry an indirect entry's `data` names, `None` for a direct one's.
#[allow(clippy::cast_possible_truncation)] // `indirect_data` of a `u32`
fn indirect_target(data: usize) -> Option<u32> {
    (data & 1 == 1).then_some((data >> 1) as u32)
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
    /// Address and length of the preload image in the payload region, or
    /// address 0 while there is none. The address is set last.
    preload: AtomicUsize,
    preload_len: AtomicUsize,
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
    /// In-process active reader count (`accel_zts_readers`): `fcntl` byte-1
    /// read locks are per-process, so we take `F_RDLCK` on 0 → 1 and drop it
    /// on 1 → 0, and restarts require both `local_readers == 0` and
    /// `F_GETLK == F_UNLCK`.
    local_readers: Mutex<usize>,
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

impl std::fmt::Debug for Locked<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Locked")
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
            local_readers: Mutex::new(0),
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
                payload_top: AtomicU64::new(self.size as u64),
                payload_start: self.size as u64,
                payload_end: self.map_size as u64,
                payload_keep: AtomicU64::new(self.size as u64),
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
        // SAFETY: a plain `struct flock` on the lock file descriptor.
        unsafe {
            let mut fl: libc::flock = std::mem::zeroed();
            fl.l_type = kind as libc::c_short;
            fl.l_whence = libc::SEEK_SET as libc::c_short;
            fl.l_start = start;
            fl.l_len = 1;
            loop {
                if libc::fcntl(self.lock_fd, cmd, &raw mut fl) == 0 {
                    return true;
                }
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    return false;
                }
            }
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

    /// `accel_activate_add` / `accel_zts_readers_add`: this thread/process
    /// uses the segment until [`Shm::deactivate`].
    #[must_use]
    pub fn activate(&self) -> bool {
        let mut readers = self
            .local_readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *readers == 0 && !self.fcntl(libc::F_SETLK, F_RDLCK, 1) {
            return false;
        }
        *readers += 1;
        true
    }

    /// `accel_deactivate_sub` / `accel_zts_readers_sub`.
    pub fn deactivate(&self) {
        let mut readers = self
            .local_readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *readers == 0 {
            return;
        }
        *readers -= 1;
        if *readers == 0 {
            self.fcntl(libc::F_SETLK, F_UNLCK, 1);
        }
    }

    /// `accel_is_inactive`: whether no other thread or process uses the
    /// segment (`F_GETLK` does not report this process's own read lock).
    pub fn is_inactive(
        &self,
        force_restart_timeout: i64,
        now: i64,
        log: &mut dyn FnMut(&str),
    ) -> bool {
        let readers = self
            .local_readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.is_inactive_with_readers(&readers, force_restart_timeout, now, log)
    }

    fn is_inactive_with_readers(
        &self,
        readers: &usize,
        force_restart_timeout: i64,
        now: i64,
        log: &mut dyn FnMut(&str),
    ) -> bool {
        if *readers > 0 {
            return false;
        }
        // SAFETY: a plain `struct flock` query on the lock file.
        let mut fl: libc::flock = unsafe { std::mem::zeroed() };
        fl.l_type = F_WRLCK as libc::c_short;
        fl.l_whence = libc::SEEK_SET as libc::c_short;
        fl.l_start = 1;
        fl.l_len = 1;
        fl.l_pid = -1;
        // SAFETY: as above.
        if unsafe { libc::fcntl(self.lock_fd, libc::F_GETLK, &raw mut fl) } == -1 {
            return false;
        }
        if i32::from(fl.l_type) == F_UNLCK {
            return true;
        }
        let force_at = self.g().force_restart_time.load(Ordering::Relaxed);
        if force_restart_timeout > 0 && force_at > 0 && now >= force_at {
            log(&format!(
                "Forced restart at {now} (after {force_restart_timeout} seconds), locked by {}",
                fl.l_pid
            ));
            self.kill_all_lockers(fl);
        }
        false
    }

    /// `kill_all_lockers`: kills each process holding the read lock, then
    /// checks the lock again, until none is left (or a kill fails).
    fn kill_all_lockers(&self, mut fl: libc::flock) {
        while i32::from(fl.l_type) != F_UNLCK && fl.l_pid > 0 {
            let pid = fl.l_pid;
            // SAFETY: plain signal sends to the reported lock holder.
            unsafe {
                if libc::kill(pid, libc::SIGKILL) != 0 {
                    return;
                }
            }
            // Wait for it to go (php-src: up to 20 tries of 20 ms).
            for _ in 0..20 {
                // SAFETY: signal 0 only checks that the process exists.
                if unsafe { libc::kill(pid, 0) } != 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            fl.l_type = F_WRLCK as libc::c_short;
            fl.l_whence = libc::SEEK_SET as libc::c_short;
            fl.l_start = 1;
            fl.l_len = 1;
            fl.l_pid = -1;
            // SAFETY: as in `is_inactive`.
            if unsafe { libc::fcntl(self.lock_fd, libc::F_GETLK, &raw mut fl) } == -1 {
                return;
            }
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
    /// Counts a hit (`ZCSG(hits)++`).
    pub fn count_hit(&self) {
        self.g().hits.fetch_add(1, Ordering::Relaxed);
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
    /// the segment lock and `local_readers == 0`.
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

    /// `zend_accel_hash_find`: the script under `key` (following an
    /// indirect key to its script).
    #[must_use]
    pub fn find(&self, key: &[u8], root_hash: u64) -> Option<&SharedScript> {
        let idx = self.find_entry(key, root_hash)?;
        Some(self.script_of(idx))
    }

    /// The script entry `idx` stands for (an indirect entry's target's).
    fn script_of(&self, idx: u32) -> &SharedScript {
        let target = self.entry(self.direct_entry(idx));
        // SAFETY: a direct entry's data is a script record in the segment,
        // published before the entry was linked. (Read again: the entry may
        // have become indirect meanwhile.)
        let mut data = target.data.load(Ordering::Acquire);
        while let Some(i) = indirect_target(data) {
            data = self.entry(i).data.load(Ordering::Acquire);
        }
        // SAFETY: as above.
        unsafe { &*(data as *const SharedScript) }
    }

    /// The direct entry at the end of entry `idx`'s chain of indirect ones.
    fn direct_entry(&self, mut idx: u32) -> u32 {
        while let Some(i) = indirect_target(self.entry(idx).data.load(Ordering::Acquire)) {
            idx = i;
        }
        idx
    }

    /// Whether `key` is an extra key standing for another one's script.
    #[must_use]
    pub fn is_indirect(&self, key: &[u8], root_hash: u64) -> bool {
        self.find_entry(key, root_hash).is_some_and(|idx| {
            indirect_target(self.entry(idx).data.load(Ordering::Acquire)).is_some()
        })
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
        let idx = self.find_entry_by(key, key_hash ^ root_hash)?;
        Some(self.script_of(idx))
    }

    fn find_entry(&self, key: &[u8], root_hash: u64) -> Option<u32> {
        self.find_entry_by(key, Self::hash(key, root_hash))
    }

    fn find_entry_by(&self, key: &[u8], hash: u64) -> Option<u32> {
        let heads = self.heads();
        let mut idx =
            heads[(hash % u64::from(self.max_num_entries())) as usize].load(Ordering::Acquire);
        while idx != 0 {
            let e = self.entry(idx);
            // SAFETY: an entry's key was copied into the segment before
            // the entry was linked.
            if e.hash_value == hash
                && unsafe { std::slice::from_raw_parts(e.key, e.key_len) } == key
            {
                return Some(idx);
            }
            idx = e.next;
        }
        None
    }

    /// Every script, in php-src's order (`accelerator_get_scripts`): by
    /// bucket, newest first within one.
    pub fn scripts(&self) -> Vec<&SharedScript> {
        // C's bucket of each entry, `(zend_inline_hash_func(key) ^
        // root_hash) % max_num_entries` (the root hash recovered from the
        // table's own hash), newest (highest index) first within one.
        let max = u64::from(self.max_num_entries());
        let mut order: Vec<(u64, std::cmp::Reverse<u32>)> = Vec::new();
        for head in self.heads() {
            let mut idx = head.load(Ordering::Acquire);
            while idx != 0 {
                let e = self.entry(idx);
                if indirect_target(e.data.load(Ordering::Acquire)).is_none() {
                    // SAFETY: an entry's key was copied into the segment
                    // before the entry was linked.
                    let key = unsafe { std::slice::from_raw_parts(e.key, e.key_len) };
                    let root_hash = e.hash_value ^ php_runtime::string::hash_of(key);
                    let c_hash = php_runtime::string::zend_hash_bytes(key) ^ root_hash;
                    order.push((c_hash % max, std::cmp::Reverse(idx)));
                }
                idx = e.next;
            }
        }
        order.sort_unstable();
        order
            .into_iter()
            .map(|(_, std::cmp::Reverse(idx))| self.script_of(idx))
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
        let _lock = self.lock();
        if script.payload.load(Ordering::Acquire) != 0 {
            return true;
        }
        if script.corrupted() {
            return false;
        }
        let g = self.g();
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
        // SAFETY: `dst` has room for `bytes.len()` bytes (see above).
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len()) };
        g.payload_top.store(end as u64, Ordering::Relaxed);
        script.payload_len.store(bytes.len(), Ordering::Relaxed);
        script.payload.store(dst as usize, Ordering::Release);
        true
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
        let _lock = self.lock();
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
        // SAFETY: `dst` has room for `bytes.len()` bytes (see above).
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len()) };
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

    /// `zend_accel_hash_update` for a new key; `None` when the table is
    /// full.
    fn hash_insert(
        &self,
        lock: &Locked<'_>,
        key: &[u8],
        root_hash: u64,
        data: usize,
    ) -> Option<u32> {
        let g = self.g();
        let n = g.num_entries.load(Ordering::Relaxed);
        if n >= g.max_num_entries {
            return None;
        }
        let key_ptr = self.copy_in(lock, key)?;
        let hash = Self::hash(key, root_hash);
        let bucket = &self.heads()[(hash % u64::from(g.max_num_entries)) as usize];
        let idx = n + 1;
        // SAFETY: slot `idx` is the next unused entry, and the lock is held.
        unsafe {
            self.entry_mut(idx).write(Entry {
                hash_value: hash,
                key: key_ptr,
                key_len: key.len(),
                next: bucket.load(Ordering::Relaxed),
                data: AtomicUsize::new(data),
            });
        }
        g.num_entries.store(idx, Ordering::Relaxed);
        if indirect_target(data).is_none() {
            g.num_direct_entries.fetch_add(1, Ordering::Relaxed);
        }
        // Published last: readers follow the head without the lock.
        bucket.store(idx, Ordering::Release);
        Some(idx)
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
        if let Some(idx) = self.find_entry(path, root_hash) {
            {
                let existing = self.script_of(idx);
                if !existing.corrupted() {
                    if let Some(key) = key {
                        if !key.starts_with(b"phar://")
                            && key != path
                            && (!validate_timestamps || timestamp == existing.timestamp())
                            && self.find_entry(key, root_hash).is_none()
                        {
                            self.insert_indirect_locked(
                                &lock,
                                key,
                                idx,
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
        // An entry under the path already exists when the script was
        // discarded: it now stands for the new record.
        let target_idx = if let Some(idx) = self.find_entry(path, root_hash) {
            // (An alias' target stands for it.)
            let idx = self.direct_entry(idx);
            self.entry(idx).data.store(rec as usize, Ordering::Release);
            idx
        } else {
            let Some(idx) = self.hash_insert(&lock, path, root_hash, rec as usize) else {
                return Err(AddRefused::HashFull);
            };
            idx
        };
        log(LogEvent::Cached(path));
        if let Some(key) = key {
            if key.starts_with(b"phar://") || key == path {
                // (Not a key, or the script's own.)
            } else if let Some(at) = self.find_entry(key, root_hash) {
                // `zend_accel_hash_update`: a script cached under the key
                // before (its path a symlink to this one now) becomes an
                // alias, unless this script's entry is it.
                let target = self.direct_entry(target_idx);
                if target != at {
                    let old = &self.entry(at).data;
                    if indirect_target(old.load(Ordering::Acquire)).is_none() {
                        self.g().num_direct_entries.fetch_sub(1, Ordering::Relaxed);
                    }
                    old.store(indirect_data(target), Ordering::Release);
                }
            } else {
                self.insert_indirect_locked(
                    &lock,
                    key,
                    target_idx,
                    root_hash,
                    max_wasted_percentage,
                    force_restart_timeout,
                    now,
                    log,
                );
            }
        }
        // SAFETY: the record was just written.
        Ok(Added::Stored(unsafe { &*rec }))
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_indirect_locked(
        &self,
        lock: &Locked<'_>,
        key: &[u8],
        target: u32,
        root_hash: u64,
        max_wasted_percentage: f64,
        force_restart_timeout: i64,
        now: i64,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) {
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
        } else if self
            .hash_insert(
                lock,
                key,
                root_hash,
                indirect_data(self.direct_entry(target)),
            )
            .is_some()
        {
            log(LogEvent::AddedKey(key));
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
        if self.find_entry(key, root_hash).is_some() {
            return;
        }
        let Some(target) = self.find_entry(path, root_hash) else {
            return;
        };
        self.insert_indirect_locked(
            &lock,
            key,
            target,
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
        script.timestamp.store(0, Ordering::Relaxed);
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
        g.accelerator_enabled.store(false, Ordering::Release);
        g.force_restart_time.store(
            if force_restart_timeout > 0 {
                now + force_restart_timeout
            } else {
                0
            },
            Ordering::Relaxed,
        );
        g.restart_pending.store(true, Ordering::Release);
    }

    /// The restart `accel_activate` performs at a request's start when one
    /// is pending and no other process uses the segment: the counters are
    /// reset (`zend_reset_cache_vars`), the hash table and the memory
    /// emptied, the reason counted, and `last_restart_time` set to the
    /// request time (one more than before when that is not later).
    /// Returns the reason when it restarted.
    pub fn restart_if_pending(
        &self,
        request_time: i64,
        force_restart_timeout: i64,
        log: &mut dyn FnMut(LogEvent<'_>),
    ) -> Option<RestartReason> {
        let g = self.g();
        if !g.restart_pending.load(Ordering::Acquire) {
            return None;
        }
        let _lock = self.lock();
        if !g.restart_pending.load(Ordering::Acquire) {
            return None;
        }
        // Hold `local_readers` across the inactivity check and restart so no
        // sibling thread in this process can enter `activate()` mid-restart
        // (`accel_zts_restart_begin` / `accel_zts_restart_end`).
        let readers = self
            .local_readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut msg = |m: &str| log(LogEvent::Warning(m));
        if !self.is_inactive_with_readers(&readers, force_restart_timeout, request_time, &mut msg) {
            return None;
        }
        log(LogEvent::Restarting);
        g.restart_pending.store(false, Ordering::Relaxed);
        let reason = RestartReason::from_u8(g.restart_reason.load(Ordering::Relaxed));
        match reason {
            RestartReason::Oom => g.oom_restarts.fetch_add(1, Ordering::Relaxed),
            RestartReason::Hash => g.hash_restarts.fetch_add(1, Ordering::Relaxed),
            RestartReason::User => g.manual_restarts.fetch_add(1, Ordering::Relaxed),
        };
        g.restart_in_progress.store(true, Ordering::Release);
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
        g.payload_top
            .store(g.payload_keep.load(Ordering::Relaxed), Ordering::Relaxed);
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
        g.restart_in_progress.store(false, Ordering::Release);
        Some(reason)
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

    /// The empty cache's figures `/usr/bin/php8.5 -d opcache.enable_cli=1`
    /// reports for these settings.
    #[test]
    fn startup_charges_what_php_src_reports() {
        for (interned, files, used) in [
            (8, 10000, 9_167_944),
            (8, 4000, 8_771_176),
            (16, 4000, 17_159_784),
            (0, 4000, 382_576),
            (0, 10000, 779_344),
        ] {
            let shm = Shm::startup(&config(128, interned, files), 1).unwrap();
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
        assert!(shm.set_payload(s, b"compiled bytes"));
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
        shm.restart_if_pending(11, 180, &mut log);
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
        shm.restart_if_pending(21, 180, &mut log);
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
        assert_eq!(shm.restart_if_pending(10, 180, &mut log), None);
        shm.schedule_restart(RestartReason::User, 10, 180, &mut log);
        assert!(shm.restart_pending());
        assert!(!shm.accelerator_enabled());
        assert_eq!(shm.force_restart_time(), 190);
        assert_eq!(
            shm.restart_if_pending(11, 180, &mut log),
            Some(RestartReason::User)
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
        shm.restart_if_pending(11, 0, &mut log);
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
        let got: Vec<&[u8]> = shm.scripts().iter().map(|s| s.path()).collect();
        let want: Vec<&[u8]> = expected.iter().map(|e| e.2.as_bytes()).collect();
        assert_eq!(got, want);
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
        let got: Vec<&[u8]> = shm.scripts().iter().map(|s| s.path()).collect();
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
    fn active_reader_thread_blocks_restart_until_deactivate() {
        let shm = Shm::startup(&config(8, 0, 200), 1).unwrap();
        let mut log = quiet();
        shm.add_script(b"/a.php", None, 1, true, 64, 1, 0, 0.05, 180, &mut log)
            .unwrap();
        assert!(shm.activate());
        assert!(shm.activate());
        shm.schedule_restart(RestartReason::User, 10, 180, &mut log);
        // Two active readers block restart.
        assert_eq!(shm.restart_if_pending(11, 180, &mut log), None);
        // First reader leaves: one reader still blocks restart.
        shm.deactivate();
        assert_eq!(shm.restart_if_pending(11, 180, &mut log), None);
        // Last reader leaves: restart now completes.
        shm.deactivate();
        assert_eq!(
            shm.restart_if_pending(11, 180, &mut log),
            Some(RestartReason::User)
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
            shm.restart_if_pending(11, 180, &mut log),
            Some(RestartReason::User)
        );
        assert_eq!(shm.interned_string_count(), 1);
        assert_eq!(shm.find_interned(perm_hash, perm_bytes), Some(p_perm));
        assert!(shm.find_interned(dyn_hash, dyn_bytes).is_none());
    }
}
