// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
// Follows SQLite 3.45.1 src/wal.c (`walTryBeginRead()`, `walFrames()`,
// `walIndexAppend()`, `walIndexRecover()`, `walCheckpoint()`,
// `sqlite3WalClose()`) and src/os_unix.c (`unixLockSharedMemory()`), and
// `walformat.html`, whose authors dedicated them to the public domain.
//! The write-ahead log of a database in WAL mode, as every program that has
//! the database open uses it: transactions are appended to the `-wal` file, and
//! its index, the `-shm` file, says how much of it is committed and where each
//! page is.
//!
//! Who reads holds one of five locks, which say how far into the log it reads:
//! nobody moves later pages into the database file meanwhile, or begins the
//! log anew. So a writer needs nobody to go away. It holds one lock
//! (`WAL_WRITE_LOCK`) and waits for nothing while it does.
//!
//! The index is in the memory of all of them ([`crate::index`]).

use crate::disk::{number, Refusal};
use crate::ffi::{match_mode, sibling};
use crate::files::{read_all, read_some, remove, set_len, sync_directory, sync_file, write_at};
use crate::index::{Index, BLOCK};
use crate::journal::{beside, give_to_owner, lock_page, Pages};
use crate::locks::{self, Kind, LockError, Own};
use std::collections::BTreeMap;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{fence, Ordering};
use std::time::Duration;

/// `WAL_MAGIC`; with 1 added, the checksums are over big-endian words.
const MAGIC: u32 = 0x377f_0682;
/// `WAL_MAX_VERSION` and `WALINDEX_MAX_VERSION`
const VERSION: u32 = 3_007_000;
/// `WAL_HDRSIZE` and `WAL_FRAME_HDRSIZE`
const LOG_HEADER: usize = 32;
const FRAME_HEADER: usize = 24;

/// The bytes of the index that are locked: `WAL_WRITE_LOCK`, `WAL_CKPT_LOCK`
/// with `WAL_RECOVER_LOCK` after it, `WAL_READ_LOCK(0)` and
/// `UNIX_SHM_DMS`, which everybody who has the index open shares.
const WRITE: i64 = 120;
const CHECKPOINT: i64 = 121;
const RECOVER: i64 = 122;
const READ: i64 = 123;
const USED: i64 = 128;

/// `WalCkptInfo`: `nBackfill`, `aReadMark` and `nBackfillAttempted`.
const BACKFILL: usize = 96;
const MARKS: usize = 100;
const ATTEMPTED: usize = 128;
/// `READMARK_NOT_USED`
const UNUSED: u32 = u32::MAX;

/// `HASHTABLE_NPAGE`, `HASHTABLE_NSLOT` and where the slots are in a block. The first block begins with `WALINDEX_HDR_SIZE` bytes for
/// the header and has so many fewer pages.
const IN_BLOCK: u32 = 4096;
const SLOTS: usize = 8192;
const SLOTS_AT: usize = 16384;
const INDEX_HEADER: usize = 136;
const IN_FIRST: u32 = 4062;

/// After so many frames their pages are moved into the database file
/// (`SQLITE_DEFAULT_WAL_AUTOCHECKPOINT`), unless `PRAGMA wal_autocheckpoint` says
/// another number.
pub(crate) const LONG: u32 = 1000;

const NATIVE_BIG: bool = cfg!(target_endian = "big");

type Locked<T = ()> = Result<T, LockError>;

/// How far a checkpoint is to go (`SQLITE_CHECKPOINT_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// As far as nobody is in the way.
    Passive,
    /// All pages are to be in the database file,
    Full,
    /// nobody is to need the log any more,
    Restart,
    /// and it is to be empty.
    Truncate,
}

/// `walChecksumBytes()`: over the words of `bytes` in the byte order the log
/// was written in.
fn log_sum(mut sum: [u32; 2], bytes: &[u8], big: bool) -> [u32; 2] {
    let mut add = |words: &[u8; 8]| {
        let word = |at| match number(words, at) {
            n if big => n,
            n => n.swap_bytes(),
        };
        sum[0] = sum[0].wrapping_add(word(0)).wrapping_add(sum[1]);
        sum[1] = sum[1].wrapping_add(word(4)).wrapping_add(sum[0]);
    };
    // Eight at a time, without a look at the end between them: a page has many.
    let (blocks, rest) = bytes.as_chunks::<64>();
    for block in blocks {
        for words in block.as_chunks().0 {
            add(words);
        }
    }
    for words in rest.as_chunks().0 {
        add(words);
    }
    sum
}

/// The block of the index a frame is in, and its place there. Frames count
/// from 0 here (`walFramePage()`).
fn place(frame: u32) -> (u32, u32) {
    match frame.checked_sub(IN_FIRST) {
        None => (0, frame),
        Some(rest) => (rest / IN_BLOCK + 1, rest % IN_BLOCK),
    }
}

/// How many frames a block has, and where they begin in it.
fn block_of(block: u32) -> (u32, usize) {
    if block == 0 {
        (IN_FIRST, INDEX_HEADER)
    } else {
        (IN_BLOCK, 0)
    }
}

fn random() -> [u8; 8] {
    std::hash::RandomState::new()
        .build_hasher()
        .finish()
        .to_ne_bytes()
}

fn bad(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// The header of the index (`WalIndexHdr`), which is there twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Header([u8; 48]);

impl Header {
    fn word(&self, at: usize) -> u32 {
        let b = &self.0;
        u32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
    }

    fn set(&mut self, at: usize, word: u32) {
        self.0[at..at + 4].copy_from_slice(&word.to_ne_bytes());
    }

    /// How many frames are committed (`mxFrame`).
    fn frames(&self) -> u32 {
        self.word(16)
    }

    /// The number of pages of the database (`nPage`).
    fn pages(&self) -> u32 {
        self.word(20)
    }

    fn page(&self) -> usize {
        let size = usize::from(u16::from_ne_bytes([self.0[14], self.0[15]]));
        (size & 0xfe00) + ((size & 1) << 16)
    }

    fn set_page(&mut self, page: usize) {
        let size = u16::try_from((page & 0xff00) | (page >> 16)).unwrap_or(0);
        self.0[14..16].copy_from_slice(&size.to_ne_bytes());
    }

    /// The checksum of the last frame.
    fn sum(&self) -> [u32; 2] {
        [self.word(24), self.word(28)]
    }

    fn set_sum(&mut self, sum: [u32; 2]) {
        self.set(24, sum[0]);
        self.set(28, sum[1]);
    }

    fn big(&self) -> bool {
        self.0[13] != 0
    }

    /// As the log has it (`aSalt`).
    fn salt(&self) -> &[u8] {
        &self.0[32..40]
    }

    fn own_sum(&self) -> [u32; 2] {
        log_sum([0; 2], &self.0[..40], NATIVE_BIG)
    }

    /// `walIndexTryHdr()`
    fn valid(&self) -> bool {
        self.0[12] != 0 && self.own_sum() == [self.word(40), self.word(44)]
    }

    /// Writes it to the `index` (`walIndexWriteHdr()`): who reads one copy
    /// before the other sees that they differ.
    fn publish(&mut self, index: &Index) -> io::Result<()> {
        self.set(0, VERSION);
        self.0[12] = 1;
        let sum = self.own_sum();
        self.set(40, sum[0]);
        self.set(44, sum[1]);
        let words: [u32; 12] = std::array::from_fn(|n| self.word(4 * n));
        for copy in [48, 0] {
            fence(Ordering::SeqCst);
            index.write(copy, &words)?;
        }
        fence(Ordering::SeqCst);
        Ok(())
    }

    /// Reads the copy at the byte `from` of the `index`.
    fn copy(index: &Index, from: usize) -> io::Result<Self> {
        let mut head = Header([0; 48]);
        for (at, word) in (0..).step_by(4).zip(index.read::<12>(from)?) {
            head.set(at, word);
        }
        Ok(head)
    }
}

/// What is committed in a log file: the header its index has to have, the
/// `nCkpt` of the log, and the page of each frame.
struct Scan {
    head: Header,
    restarts: u32,
    numbers: Vec<u32>,
}

/// Reads the `log` up to the last transaction that is whole
/// (`walIndexRecover()`).
fn scan(log: &File) -> io::Result<Option<Scan>> {
    let mut start = [0; LOG_HEADER];
    if read_some(log, 0, &mut start)? < LOG_HEADER {
        return Ok(None);
    }
    let magic = number(&start, 0);
    let big = magic & 1 == 1;
    let size = number(&start, 8);
    let mut sum = log_sum([0; 2], &start[..24], big);
    let valid = magic & !1 == MAGIC
        && size.is_power_of_two()
        && (512..=65536).contains(&size)
        && sum == [number(&start, 24), number(&start, 28)];
    if !valid {
        return Ok(None);
    }
    if number(&start, 4) != VERSION {
        return Err(bad("a log of another version"));
    }
    let mut head = Header([0; 48]);
    head.0[13] = u8::from(big);
    head.0[32..40].copy_from_slice(&start[16..24]);
    let mut numbers = Vec::new();
    let mut frame = vec![0; FRAME_HEADER + size as usize];
    let mut at = LOG_HEADER as u64;
    while read_some(log, at, &mut frame)? == frame.len() {
        sum = log_sum(log_sum(sum, &frame[..8], big), &frame[FRAME_HEADER..], big);
        let n = number(&frame, 0);
        if n == 0
            || frame[8..16] != start[16..24]
            || sum != [number(&frame, 16), number(&frame, 20)]
        {
            break;
        }
        numbers.push(n);
        let count = number(&frame, 4);
        if count > 0 {
            head.set(16, u32::try_from(numbers.len()).map_err(io::Error::other)?);
            head.set(20, count);
            head.set_page(size as usize);
            head.set_sum(sum);
        }
        at += frame.len() as u64;
    }
    numbers.truncate(head.frames() as usize);
    Ok(Some(Scan {
        head,
        restarts: number(&start, 12),
        numbers,
    }))
}

/// The log of a database in WAL mode and its index, for all connections of
/// this process. They read the same state of the database while one of them
/// reads: what this process itself writes meanwhile the engine knows.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct SharedLog {
    /// The process that opened the files (see `FileLock`).
    process: u32,
    /// Before `index`, by which the locks are: it is dropped first.
    _own: Own,
    index: Index,
    log: File,
    /// Whether the index, and both files, can be written.
    index_writable: bool,
    writable: bool,
    /// Whether the lock is held that says that the index is in use.
    attached: bool,
    /// The database file.
    path: PathBuf,
    /// Whether the directory has not been synced since the log was opened: its
    /// name may not be on the disk, whoever made it (`UNIXFILE_DIRSYNC`).
    unnamed: bool,
    /// How often the log was begun anew (`nCkpt`).
    restarts: u32,
    /// The newest state this process knows, and whether the one who asked took
    /// note of it.
    last: Option<Header>,
    accepted: bool,
    /// The state that is read, and the lock on it.
    view: Header,
    slot: Option<i64>,
    /// Whether the index is not used, but the log read as a whole.
    bare: bool,
    /// The last frame of each page, up to the frame `mapped` of the log with
    /// this `salt`.
    at: BTreeMap<u32, u32>,
    mapped: u32,
    salt: [u8; 8],
    /// The same for what this process has written since `view`.
    tail: BTreeMap<u32, u32>,
    writing: bool,
    /// Whether the log is long enough to move its pages into the database.
    due: bool,
    /// After how many frames that is; never at 0.
    long: u32,
}

/// See [`SharedLog::glance`].
struct Glance {
    head: Option<Header>,
    /// `nBackfill`
    moved: u32,
    /// `aReadMark`, without that of those who read the database file alone.
    marks: [u32; 4],
}

impl SharedLog {
    /// Opens the log and the index of the database at `path`. As for
    /// `SQLite`, a database in WAL mode cannot be read where they are missing
    /// and cannot be made.
    pub fn open(path: &Path) -> Result<Self, Refusal> {
        let open = |suffix: &str| {
            let name = sibling(path, suffix);
            let both = beside()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&name);
            match both {
                Ok(file) => {
                    match_mode(path, suffix);
                    if let Ok(database) = std::fs::metadata(path) {
                        give_to_owner(&file, &database);
                    }
                    Ok((file, true))
                }
                Err(_) => beside()
                    .open(&name)
                    .map(|file| (file, false))
                    .map_err(|_| Refusal::CannotOpen),
            }
        };
        let (log, log_writable) = open("-wal")?;
        let (index, index_writable) = open("-shm")?;
        Ok(SharedLog {
            process: locks::process(),
            _own: Own::new(&index),
            index: Index::new(index, index_writable),
            log,
            index_writable,
            writable: index_writable && log_writable,
            attached: false,
            path: path.to_path_buf(),
            unnamed: true,
            restarts: 0,
            last: None,
            accepted: false,
            view: Header([0; 48]),
            slot: None,
            bare: false,
            at: BTreeMap::new(),
            mapped: 0,
            salt: [0; 8],
            tail: BTreeMap::new(),
            writing: false,
            due: false,
            long: LONG,
        })
    }

    /// The state that was read, for [`Self::known`] in a child.
    pub fn seen(&self) -> Option<Header> {
        self.last.filter(|_| self.accepted)
    }

    /// Notes that the state `seen` is known already: the child of a process
    /// opens the log again, but has what its parent read of it.
    pub fn known(&mut self, seen: Header) {
        self.last = Some(seen);
        self.accepted = true;
    }

    /// Whether this process opened it, and not the one it was forked from,
    /// whose locks these are.
    pub fn ours(&self) -> bool {
        self.process == locks::process()
    }

    fn set(&self, kind: Kind, start: i64, len: i64) -> Locked {
        locks::set_bytes(&self.index.file, kind, start, len)
    }

    /// Takes a share of the lock of those who use the index. The first one
    /// empties it, for nobody knows whether it is whole. False when that is
    /// not possible.
    fn attach(&mut self) -> Locked<bool> {
        if !locks::in_the_way(&self.index.file, Kind::Write, USED)? {
            if !self.index_writable {
                return Ok(false);
            }
            self.set(Kind::Write, USED, 1)?;
            // `SQLite` leaves 3 bytes too, to tell it from a new file.
            self.index.file.set_len(3).map_err(LockError::Io)?;
        } else if locks::in_the_way(&self.index.file, Kind::Read, USED)? {
            return Err(LockError::Busy);
        }
        self.set(Kind::Read, USED, 1)?;
        self.attached = true;
        Ok(true)
    }

    /// A word of the index that is not in its header.
    fn word(&self, at: usize) -> io::Result<u32> {
        self.index.word(at)
    }

    fn set_word(&self, at: usize, word: u32) -> io::Result<()> {
        self.index.set_word(at, word)
    }

    /// Where the mark of the read lock `slot` is.
    fn mark_of(slot: i64) -> usize {
        MARKS + 4 * usize::try_from(slot - READ).unwrap_or(0)
    }

    /// What the index begins with. The parts may be of different moments: who
    /// relies on it takes a lock and looks again.
    fn glance(&mut self) -> io::Result<Glance> {
        let head = self.header()?;
        fence(Ordering::SeqCst);
        let mut glance = Glance {
            head,
            moved: 0,
            marks: [0; 4],
        };
        if head.is_some() {
            // One after the other: `nBackfill`, and `aReadMark` with the mark of
            // those who read the database file alone.
            let [moved, _, marks @ ..] = self.index.read::<6>(BACKFILL)?;
            (glance.moved, glance.marks) = (moved, marks);
        }
        Ok(glance)
    }

    /// The header of the index, if it is whole (`walIndexTryHdr()`).
    fn header(&mut self) -> io::Result<Option<Header>> {
        if self.attached && self.index.reach(1, false)? {
            self.known_header()
        } else {
            Ok(None)
        }
    }

    /// [`Self::header`] for who has had it before.
    fn known_header(&self) -> io::Result<Option<Header>> {
        fence(Ordering::SeqCst);
        let one = Header::copy(&self.index, 0)?;
        fence(Ordering::SeqCst);
        let two = Header::copy(&self.index, 48)?;
        // The last one was valid when it was read.
        let valid = |head: &Header| self.last.as_ref() == Some(head) || head.valid();
        Ok((one == two && valid(&one)).then_some(one))
    }

    /// The header of the index, which is made from the log when it is not
    /// whole (`walIndexReadHdr()`). `None`: to be tried again.
    fn header_or_made(&mut self) -> Locked<Option<Header>> {
        if let Some(head) = self.header().map_err(LockError::Io)? {
            return Ok(Some(head));
        }
        if !self.index_writable {
            return Ok(None);
        }
        match self.set(Kind::Write, WRITE, 1) {
            Ok(()) => {}
            Err(LockError::Busy) => {
                return if locks::in_the_way(&self.index.file, Kind::Read, RECOVER)? {
                    Err(LockError::Busy)
                } else {
                    Ok(None)
                };
            }
            Err(e) => return Err(e),
        }
        let made = match self.header().map_err(LockError::Io) {
            Ok(None) => self
                .recover()
                .and_then(|()| self.header().map_err(LockError::Io)),
            there => there,
        };
        self.set(Kind::Free, WRITE, 1)?;
        match made {
            Err(LockError::Busy) => Ok(None),
            made => made,
        }
    }

    fn recover(&mut self) -> Locked {
        self.set(Kind::Write, CHECKPOINT, READ - CHECKPOINT)?;
        let made = self.make_index();
        self.set(Kind::Free, CHECKPOINT, READ - CHECKPOINT)?;
        made
    }

    /// Makes the index of what the log has.
    fn make_index(&mut self) -> Locked {
        let io = LockError::Io;
        let there = scan(&self.log).map_err(io)?;
        let (mut head, numbers) = match there {
            Some(there) => {
                self.restarts = there.restarts;
                (there.head, there.numbers)
            }
            None => (Header([0; 48]), Vec::new()),
        };
        // It only grows: others have it in their memory.
        self.index.reach(1, true).map_err(io)?;
        self.enter(0, &numbers).map_err(io)?;
        // The header is the last, as in `restart()`.
        self.set_word(BACKFILL, 0).map_err(io)?;
        self.set_word(ATTEMPTED, head.frames()).map_err(io)?;
        self.set_word(MARKS, 0).map_err(io)?;
        for slot in READ + 1..READ + 5 {
            let first = slot == READ + 1 && head.frames() > 0;
            let mark = if first { head.frames() } else { UNUSED };
            self.mark(slot, mark)?;
        }
        head.publish(&self.index).map_err(io)
    }

    /// Sets the mark of a read lock nobody holds. False when somebody does.
    fn mark(&self, slot: i64, mark: u32) -> Locked<bool> {
        match self.set(Kind::Write, slot, 1) {
            Ok(()) => {
                let set = self.set_word(Self::mark_of(slot), mark);
                self.set(Kind::Free, slot, 1)?;
                set.map(|()| true).map_err(LockError::Io)
            }
            Err(LockError::Busy) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Notes the pages of the frames after the first `frame` ones
    /// (`walIndexAppend()`).
    fn enter(&mut self, frame: u32, numbers: &[u32]) -> io::Result<()> {
        for (frame, number) in (frame..).zip(numbers) {
            let (block, place) = place(frame);
            let (_, base) = block_of(block);
            self.index.reach(block + 1, true)?;
            let start = block as usize * BLOCK;
            let (page, slots) = (start + base + 4 * place as usize, start + SLOTS_AT);
            if place == 0 {
                // The block may have been used before.
                self.index.clear(start + base..start + BLOCK)?;
            } else if self.word(page)? != 0 {
                self.forget(page, slots, place)?;
            }
            let slot = number.wrapping_mul(383) as usize % SLOTS;
            let free = self.index.free(slots, SLOTS, slot, place as usize + 1)?;
            let slot = free.ok_or_else(|| bad("an index with too many entries"))?;
            let entry = u16::try_from(place + 1).map_err(io::Error::other)?;
            self.set_word(page, *number)?;
            // Who finds the slot finds the page.
            fence(Ordering::SeqCst);
            self.index.set_half(slots + 2 * slot, entry)?;
        }
        Ok(())
    }

    /// Takes what a transaction left that was not committed out of a block: the
    /// pages from the byte `page` to that where the `slots` begin, and the slots
    /// of all but the first `keep` pages (`walCleanupHash()`).
    fn forget(&self, page: usize, slots: usize, keep: u32) -> io::Result<()> {
        for at in (slots..slots + 2 * SLOTS).step_by(2) {
            if u32::from(self.index.half(at)?) > keep {
                self.index.set_half(at, 0)?;
            }
        }
        self.index.clear(page..slots)
    }

    /// Learns where the pages are up to the end of `head`.
    fn catch_up(&mut self, head: &Header) -> io::Result<()> {
        if self.salt != head.salt() || self.mapped > head.frames() {
            self.at.clear();
            self.mapped = 0;
            self.salt.copy_from_slice(head.salt());
        }
        while self.mapped < head.frames() {
            let (block, from) = place(self.mapped);
            let (most, base) = block_of(block);
            let n = (most - from).min(head.frames() - self.mapped);
            if !self.index.reach(block + 1, false)? {
                return Err(bad("a frame without a page"));
            }
            let start = block as usize * BLOCK + base + 4 * from as usize;
            for at in (start..).step_by(4).take(n as usize) {
                let number = self.word(at)?;
                if number == 0 {
                    return Err(bad("a frame without a page"));
                }
                self.mapped += 1;
                self.at.insert(number, self.mapped);
            }
        }
        Ok(())
    }

    /// Begins to read the newest state (`sqlite3WalBeginReadTransaction()`).
    /// True when it is not the one [`Self::accept`] was last called for.
    pub fn begin_read(&mut self) -> Result<bool, Refusal> {
        self.end_read()?;
        self.tail.clear();
        for turn in 0..100_u64 {
            if turn > 5 {
                // `walTryBeginRead()` waits 10 seconds in all.
                let more = turn.saturating_sub(9);
                std::thread::sleep(Duration::from_micros((more * more * 39).max(1)));
            }
            if !self.attached {
                match self.attach() {
                    Ok(true) => self.bare = false,
                    Ok(false) => match self.read_without_index() {
                        Err(LockError::Busy) => continue,
                        read => return Ok(read?),
                    },
                    Err(LockError::Busy) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            let Some((head, slot)) = self.try_read()? else {
                let now = self.glance()?;
                let marked = |head: Header| now.marks.iter().any(|m| *m <= head.frames());
                if !self.index_writable && now.head.is_some_and(|head| !marked(head)) {
                    // It cannot note what it reads (`SQLITE_READONLY_CANTINIT`).
                    return Err(Refusal::ReadOnly);
                }
                continue;
            };
            self.slot = Some(slot);
            self.view = head;
            if slot != READ {
                if let Err(e) = self.catch_up(&head) {
                    self.end_read()?;
                    return Err(e.into());
                }
            }
            self.accepted &= self.last == Some(head);
            self.last = Some(head);
            return Ok(!self.accepted);
        }
        Err(LockError::Busy.into())
    }

    /// [`Self::begin_read`] when nobody uses the index and this process cannot
    /// make it, for want of permission or room: it learns from the log itself
    /// where the pages are (`walBeginShmUnreliable()`).
    fn read_without_index(&mut self) -> Locked<bool> {
        // As long as somebody has this lock, nobody moves pages out of the log,
        // so nobody begins it anew.
        self.set(Kind::Read, READ, 1)?;
        self.slot = Some(READ);
        let read = self.read_log();
        if !matches!(read, Ok(Some(_))) {
            self.end_read()?;
        }
        // Somebody uses the index now: this process can too.
        read?.ok_or(LockError::Busy)
    }

    fn read_log(&mut self) -> Locked<Option<bool>> {
        let io = LockError::Io;
        if locks::in_the_way(&self.index.file, Kind::Write, USED)? {
            return Ok(None);
        }
        let known = self.last.filter(|last| self.bare && last.frames() > 0);
        let mut salt = [0; 8];
        let same = read_some(&self.log, 16, &mut salt).map_err(io)? == salt.len()
            && known.is_some_and(|last| last.salt() == salt);
        let end = known.map_or(0, |last| Self::frame_at(last.frames() + 1, last.page()));
        if !same || self.log.metadata().map_err(io)?.len() > end {
            let there = scan(&self.log).map_err(io)?;
            let (head, numbers) = there.map_or((Header([0; 48]), Vec::new()), |there| {
                (there.head, there.numbers)
            });
            self.accepted &= self.bare && self.last == Some(head);
            self.last = Some(head);
            self.at = numbers.into_iter().zip(1..).collect();
            self.mapped = head.frames();
            self.salt.copy_from_slice(head.salt());
            self.view = head;
            self.bare = true;
        }
        Ok(Some(!self.accepted))
    }

    /// The caller knows the state that is read.
    pub fn accept(&mut self) {
        self.accepted = true;
    }

    /// Locks the newest state for reading (`walTryBeginRead()`). `None`: to be
    /// tried again.
    fn try_read(&mut self) -> Locked<Option<(Header, i64)>> {
        let io = LockError::Io;
        let first = self.glance().map_err(io)?;
        let Some(head) = first.head else {
            self.header_or_made()?;
            return Ok(None);
        };
        if first.moved == head.frames() {
            // All of the log is in the database file.
            match self.set(Kind::Read, READ, 1) {
                Ok(()) => {
                    fence(Ordering::SeqCst);
                    // One copy is enough to see that another state is there now.
                    let now = Header::copy(&self.index, 0).map_err(io)?;
                    let [moved] = self.index.read(BACKFILL).map_err(io)?;
                    if now == head && moved == first.moved {
                        return Ok(Some((head, READ)));
                    }
                    self.set(Kind::Free, READ, 1)?;
                    return Ok(None);
                }
                Err(LockError::Busy) => {}
                Err(e) => return Err(e),
            }
        }
        let mut best: Option<(i64, u32)> = None;
        for (slot, mark) in (READ + 1..).zip(first.marks) {
            if mark <= head.frames() && best.is_none_or(|(_, other)| other <= mark) {
                best = Some((slot, mark));
            }
        }
        if self.index_writable && best.is_none_or(|(_, mark)| mark < head.frames()) {
            for slot in READ + 1..READ + 5 {
                if self.mark(slot, head.frames())? {
                    best = Some((slot, head.frames()));
                    break;
                }
            }
        }
        let Some((slot, mark)) = best else {
            return Ok(None);
        };
        match self.set(Kind::Read, slot, 1) {
            Ok(()) => {}
            Err(LockError::Busy) => return Ok(None),
            Err(e) => return Err(e),
        }
        fence(Ordering::SeqCst);
        let now = self.glance().map_err(io)?;
        let marked = (READ + 1..).zip(now.marks).any(|m| m == (slot, mark));
        if marked && now.head == Some(head) {
            return Ok(Some((head, slot)));
        }
        self.set(Kind::Free, slot, 1)?;
        Ok(None)
    }

    /// Gives up the lock on the state that was read.
    pub fn end_read(&mut self) -> Locked {
        match self.slot.take() {
            Some(slot) if self.ours() => self.set(Kind::Free, slot, 1),
            _ => Ok(()),
        }
    }

    /// Whether the database file has everything that is read.
    fn all_in_file(&self) -> bool {
        let file = self.slot.is_none_or(|slot| slot == READ) && !self.bare;
        file || self.view.frames() == 0
    }

    fn frame_at(frame: u32, page: usize) -> u64 {
        LOG_HEADER as u64 + u64::from(frame - 1) * (FRAME_HEADER + page) as u64
    }

    /// Reads what the database file `db` would have at `pos` if the log were
    /// in it.
    pub fn read(&self, db: &File, pos: u64, to: &mut [u8]) -> io::Result<usize> {
        if self.all_in_file() {
            return read_some(db, pos, to);
        }
        let page = self.view.page();
        let mut n = 0;
        while n < to.len() {
            let at = pos + n as u64;
            let number = u32::try_from(at / page as u64 + 1).map_err(io::Error::other)?;
            if number > self.view.pages() {
                break;
            }
            let from = usize::try_from(at % page as u64).map_err(io::Error::other)?;
            let end = to.len().min(n + page - from);
            let part = &mut to[n..end];
            if let Some(frame) = self.at.get(&number) {
                let start = Self::frame_at(*frame, page) + (FRAME_HEADER + from) as u64;
                read_all(&self.log, start, part)?;
            } else if read_some(db, at, part)? < part.len() {
                return Err(bad("a page that is nowhere"));
            }
            n = end;
        }
        Ok(n)
    }

    /// The frame this process has written the page `number` to since it began to
    /// read, if it has `image`. It stays there for as long as it reads: the log
    /// is not begun anew before.
    pub fn frame_of(&self, number: u32, image: &[u8]) -> Option<u32> {
        let frame = *self.tail.get(&number)?;
        let mut there = vec![0; image.len()];
        self.read_frame(frame, 0, &mut there).ok()?;
        (there == image).then_some(frame)
    }

    /// Fills `to` with the page of a frame [`Self::frame_of`] gave, from the
    /// byte `from` on.
    pub fn read_frame(&self, frame: u32, from: usize, to: &mut [u8]) -> io::Result<()> {
        let page = self.last.map_or(0, |last| last.page());
        let start = Self::frame_at(frame, page) + (FRAME_HEADER + from) as u64;
        read_all(&self.log, start, to)
    }

    /// Reads the start of the first page as it is after what this process
    /// wrote.
    pub fn newest_first(&self, db: &File, to: &mut [u8]) -> io::Result<usize> {
        match (self.tail.get(&1), &self.last) {
            (Some(frame), Some(last)) => {
                let start = Self::frame_at(*frame, last.page()) + FRAME_HEADER as u64;
                read_all(&self.log, start, to)?;
                Ok(to.len())
            }
            _ => self.read(db, 0, to),
        }
    }

    /// The size the database file `db` would have if the log were in it, after
    /// what this process wrote.
    pub fn size(&self, db: &File) -> io::Result<u64> {
        match &self.last {
            Some(last) if last.frames() > 0 => Ok(u64::from(last.pages()) * last.page() as u64),
            _ => Ok(db.metadata()?.len()),
        }
    }

    /// The size of the pages, when this process has written something that is
    /// not in what is read.
    pub fn ahead(&self) -> Option<usize> {
        let last = self.last.as_ref().filter(|_| !self.tail.is_empty())?;
        Some(last.page())
    }

    /// Begins to write, unless somebody else does or has done so since this
    /// process last looked (`sqlite3WalBeginWriteTransaction()`).
    pub fn begin_write(&mut self) -> Result<(), Refusal> {
        if !self.writable || !self.attached {
            return Err(Refusal::ReadOnly);
        }
        self.set(Kind::Write, WRITE, 1)?;
        let now = self.header();
        if matches!(&now, Ok(now) if now.is_some() && *now == self.last) {
            self.writing = true;
            return Ok(());
        }
        self.set(Kind::Free, WRITE, 1)?;
        now?;
        Err(LockError::Busy.into())
    }

    pub fn end_write(&mut self) -> Locked {
        if std::mem::take(&mut self.writing) && self.ours() {
            return self.set(Kind::Free, WRITE, 1);
        }
        Ok(())
    }

    fn sync_log(&mut self) -> io::Result<()> {
        sync_file(&self.log)?;
        if std::mem::take(&mut self.unnamed) {
            sync_directory(&self.path);
        }
        Ok(())
    }

    /// Writes a transaction, after which the database has `count` pages of
    /// `page` bytes (`walFrames()`). When that fails, there is nothing of it in
    /// the log.
    pub fn append(&mut self, page: usize, count: u32, pages: &dyn Pages, sync: u8) -> Locked {
        let io = LockError::Io;
        let Some(mut head) = self.last.filter(|_| self.writing) else {
            return Err(io(io::Error::other("the log is written without a lock")));
        };
        if head.frames() > 0 && head.page() != page {
            return Err(io(bad("another page size")));
        }
        let mut numbers = pages.numbers();
        numbers.retain(|n| *n != lock_page(page) && *n <= count);
        let Some(end) = numbers.last().copied() else {
            return Ok(());
        };
        if head.frames() > 0
            && self.slot == Some(READ)
            && self.word(BACKFILL).map_err(io)? == head.frames()
        {
            // Not while somebody moves pages: he may have read the header, and
            // would take the frames of the new log for those of the old one.
            match self.set(Kind::Write, CHECKPOINT, 1) {
                Ok(()) => {
                    let begun = self.restart(&mut head, false);
                    self.set(Kind::Free, CHECKPOINT, 1)?;
                    begun?;
                }
                Err(LockError::Busy) => {}
                Err(e) => return Err(e),
            }
        }
        if head.frames() == 0 {
            self.start(&mut head, page, sync > 0).map_err(io)?;
        }
        let first = head.frames();
        let start = Self::frame_at(first + 1, page);
        let written = self
            .write_frames(&mut head, page, count, pages, (&numbers, end))
            .and_then(|()| {
                if sync > 1 {
                    self.sync_log()?;
                }
                self.enter(first, &numbers)?;
                head.publish(&self.index)
            });
        if let Err(e) = written {
            // Whoever makes the index again must not find it.
            let _ = write_at(&self.log, start, &[0; FRAME_HEADER]);
            return Err(io(e));
        }
        self.tail.extend(numbers.into_iter().zip(first + 1..));
        self.due |= self.long > 0 && head.frames() >= self.long;
        self.last = Some(head);
        Ok(())
    }

    /// Begins the log anew, if nobody reads from it (`walRestartLog()`), and
    /// may `cut` the file too. The caller has the locks to write and to move
    /// pages.
    fn restart(&mut self, head: &mut Header, cut: bool) -> Locked<bool> {
        match self.set(Kind::Write, READ + 1, 4) {
            Ok(()) => {}
            Err(LockError::Busy) => return Ok(false),
            Err(e) => return Err(e),
        }
        let old = *head;
        let mut begun = || -> io::Result<()> {
            let salt = number(head.salt(), 0).wrapping_add(1);
            head.set(16, 0);
            head.0[32..36].copy_from_slice(&salt.to_be_bytes());
            head.0[36..40].copy_from_slice(&random()[..4]);
            // Before the header: if this breaks off, the log has not been moved
            // into the database yet as far as others know. The other way round
            // they would take what is written next for moved.
            self.set_word(BACKFILL, 0)?;
            self.set_word(ATTEMPTED, 0)?;
            for slot in READ + 1..READ + 5 {
                let mark = if slot == READ + 1 { 0 } else { UNUSED };
                self.set_word(Self::mark_of(slot), mark)?;
            }
            head.publish(&self.index)?;
            if cut {
                set_len(&self.log, 0)?;
            }
            Ok(())
        };
        let begun = begun().map_err(LockError::Io);
        self.set(Kind::Free, READ + 1, 4)?;
        begun?;
        self.restarts = self.restarts.wrapping_add(1);
        // Only who knew the newest state knows this one, which is the same.
        self.accepted &= self.last == Some(old);
        self.last = Some(*head);
        Ok(true)
    }

    /// Writes the header of a log with nothing in it, and may `sync` it.
    fn start(&mut self, head: &mut Header, page: usize, sync: bool) -> io::Result<()> {
        if self.restarts == 0 {
            head.0[32..40].copy_from_slice(&random());
        }
        let size = u32::try_from(page).map_err(io::Error::other)?;
        let mut start = Vec::with_capacity(LOG_HEADER);
        for word in [MAGIC | u32::from(NATIVE_BIG), VERSION, size, self.restarts] {
            start.extend(word.to_be_bytes());
        }
        start.extend(head.salt());
        let sum = log_sum([0; 2], &start, NATIVE_BIG);
        start.extend(sum.map(u32::to_be_bytes).concat());
        head.0[13] = u8::from(NATIVE_BIG);
        head.set_sum(sum);
        write_at(&self.log, 0, &start)?;
        if sync {
            self.sync_log()?;
        }
        Ok(())
    }

    /// Writes the pages of a transaction, the last of which ends it, and notes
    /// in `head` what there is then.
    fn write_frames(
        &self,
        head: &mut Header,
        page: usize,
        count: u32,
        pages: &dyn Pages,
        (numbers, end): (&[u32], u32),
    ) -> io::Result<()> {
        const AT_ONCE: usize = 1 << 20;
        let mut at = Self::frame_at(head.frames() + 1, page);
        let (big, mut sum) = (head.big(), head.sum());
        let frame = FRAME_HEADER + page;
        let mut out = Vec::with_capacity(frame * numbers.len().min(AT_ONCE.div_ceil(frame)));
        for n in numbers {
            let ends = if *n == end { count } else { 0 };
            let start = out.len();
            out.extend_from_slice([*n, ends].map(u32::to_be_bytes).as_flattened());
            out.extend_from_slice(head.salt());
            // Its checksum is that of the page too.
            out.extend_from_slice(&[0; 8]);
            pages.add_image(*n, &mut out)?;
            if out.len() - start != frame {
                return Err(bad("part of a page"));
            }
            let (header, image) = out[start..].split_at_mut(FRAME_HEADER);
            sum = log_sum(log_sum(sum, &header[..8], big), image, big);
            header[16..].copy_from_slice(sum.map(u32::to_be_bytes).as_flattened());
            if out.len() >= AT_ONCE {
                write_at(&self.log, at, &out)?;
                at += out.len() as u64;
                out.clear();
            }
        }
        write_at(&self.log, at, &out)?;
        let more = u32::try_from(numbers.len()).map_err(io::Error::other)?;
        head.set(8, head.word(8).wrapping_add(1));
        head.set_page(page);
        head.set(16, head.frames() + more);
        head.set(20, count);
        head.set_sum(sum);
        Ok(())
    }

    /// After how many frames a transaction leaves the log to be moved into the
    /// database file; never at 0.
    pub fn set_long(&mut self, frames: u32) {
        self.long = frames;
    }

    /// Whether [`Self::checkpoint`] is to be called when nobody reads.
    pub fn is_due(&mut self) -> bool {
        std::mem::take(&mut self.due)
    }

    /// Moves pages from the log into the database file `db`, as far as nobody
    /// reads an older state (`walCheckpoint()`). Unless `PRAGMA synchronous` is
    /// off now, whatever it was when the log was written, both are synced
    /// (`sync`). True when all are there.
    pub fn checkpoint(&mut self, db: &File, sync: bool) -> Locked<bool> {
        self.checkpoint_to(db, Mode::Passive, sync)
    }

    fn checkpoint_to(&mut self, db: &File, mode: Mode, sync: bool) -> Locked<bool> {
        if !self.attached || !self.writable || !self.ours() {
            return Ok(false);
        }
        self.set(Kind::Write, CHECKPOINT, 1)?;
        let done =
            self.back_fill(db, sync)
                .and_then(|all| if all { self.clear(mode) } else { Ok(false) });
        self.set(Kind::Free, CHECKPOINT, 1)?;
        done
    }

    /// [`Self::checkpoint`] as `mode` says (`sqlite3WalCheckpoint()`). When
    /// somebody is in the way, it holds nothing and can be tried again.
    pub fn checkpoint_as(&mut self, db: &File, mode: Mode, sync: bool) -> Locked {
        if mode == Mode::Passive {
            return self.checkpoint(db, sync).map(|_| ());
        }
        if self.writing {
            // Another connection of this process: the lock would be had, and
            // to give it up would take it from that one.
            return Err(LockError::Busy);
        }
        self.set(Kind::Write, WRITE, 1)?;
        let done = self.checkpoint_to(db, mode, sync);
        self.set(Kind::Free, WRITE, 1)?;
        if done? {
            Ok(())
        } else {
            Err(LockError::Busy)
        }
    }

    /// Whether the log, all of which is in the database file, is as `mode`
    /// wants it.
    fn clear(&mut self, mode: Mode) -> Locked<bool> {
        if matches!(mode, Mode::Passive | Mode::Full) {
            return Ok(true);
        }
        if self.slot.is_some_and(|slot| slot != READ) {
            // This process needs it: to ask for the lock would give it up.
            return Ok(false);
        }
        if mode == Mode::Truncate {
            let len = self.log.metadata().map_err(LockError::Io)?.len();
            let head = self.header().map_err(LockError::Io)?;
            return match head {
                _ if len == 0 => Ok(true),
                Some(mut head) => self.restart(&mut head, true),
                None => Ok(false),
            };
        }
        match self.set(Kind::Write, READ + 1, 4) {
            Ok(()) => self.set(Kind::Free, READ + 1, 4).map(|()| true),
            Err(LockError::Busy) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// How many frames the log has, and how many of them are in the database
    /// file.
    pub fn counts(&self) -> io::Result<(u32, u32)> {
        match self.known_header()? {
            Some(head) => Ok((head.frames(), self.word(BACKFILL)?)),
            None => Ok((0, 0)),
        }
    }

    fn back_fill(&mut self, db: &File, sync: bool) -> Locked<bool> {
        let io = LockError::Io;
        let Some(head) = self.header().map_err(io)? else {
            return Ok(false);
        };
        if self.word(BACKFILL).map_err(io)? >= head.frames() {
            return Ok(true);
        }
        if self.slot.is_some() && head != self.view {
            // The one that reads here has the places of the pages in the state
            // it reads.
            return Ok(false);
        }
        let mut safe = head.frames();
        for slot in READ + 1..READ + 5 {
            let mark = self.word(Self::mark_of(slot)).map_err(io)?;
            let new = if slot == READ + 1 { safe } else { UNUSED };
            if safe > mark && (self.slot == Some(slot) || !self.mark(slot, new)?) {
                safe = mark;
            }
        }
        let done = self.word(BACKFILL).map_err(io)?;
        if done >= safe {
            return Ok(false);
        }
        if self.slot == Some(READ) {
            return Ok(false);
        }
        // Who reads the database file alone must not see half of it.
        match self.set(Kind::Write, READ, 1) {
            Ok(()) => {}
            Err(LockError::Busy) => return Ok(false),
            Err(e) => return Err(e),
        }
        // Who begins the log anew reads the file alone, so from here on it stays
        // the one it is. It may have become another one since the header was
        // read.
        let same = self.header();
        let same = same.map(|now| now.is_some_and(|now| now.salt() == head.salt()));
        let moved = same.and_then(|same| {
            if same {
                self.move_pages(db, &head, (done, safe), sync)?;
            }
            Ok(same && safe == head.frames())
        });
        self.set(Kind::Free, READ, 1)?;
        moved.map_err(io)
    }

    /// Moves the pages of the frames after `done` up to `safe`.
    fn move_pages(
        &mut self,
        db: &File,
        head: &Header,
        (done, safe): (u32, u32),
        sync: bool,
    ) -> io::Result<()> {
        self.set_word(ATTEMPTED, safe)?;
        if sync {
            self.sync_log()?;
        }
        self.catch_up(head)?;
        let page = head.page();
        let mut image = vec![0; page];
        for (number, frame) in &self.at {
            // A page with a later frame has to be read from the log anyway.
            if *frame > done && *frame <= safe && *number <= head.pages() {
                let start = Self::frame_at(*frame, page) + FRAME_HEADER as u64;
                read_all(&self.log, start, &mut image)?;
                write_at(db, u64::from(*number - 1) * page as u64, &image)?;
            }
        }
        // Unless somebody has written more meanwhile.
        if self.header()?.is_some_and(|now| now.frames() == safe) {
            set_len(db, u64::from(head.pages()) * page as u64)?;
            if sync {
                sync_file(db)?;
            }
        }
        self.set_word(BACKFILL, safe)
    }

    /// Moves everything into the database file `db` and deletes the
    /// log and its index, for the one that has the file alone
    /// (`sqlite3WalClose()`). False when they have to stay.
    pub fn finish(&mut self, db: &File, sync: bool) -> Locked<bool> {
        let ended = self.end_write().and(self.end_read());
        let done = ended.and_then(|()| self.checkpoint(db, sync))?;
        if done {
            let _ = remove(&sibling(&self.path, "-wal"));
            let _ = remove(&sibling(&self.path, "-shm"));
        }
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::faults;
    use std::os::unix::fs::FileExt;

    /// Pages of 512 bytes filled with a byte.
    struct Filled<'a>(&'a [(u32, u8)]);

    impl Pages for Filled<'_> {
        fn numbers(&self) -> Vec<u32> {
            self.0.iter().map(|(n, _)| *n).collect()
        }

        fn add_image(&self, number: u32, to: &mut Vec<u8>) -> io::Result<()> {
            let page = self.0.iter().find(|(n, _)| *n == number);
            match page {
                Some((_, b)) if *b > 0 => {
                    to.extend([*b; 512]);
                    Ok(())
                }
                _ => Err(io::ErrorKind::InvalidData.into()),
            }
        }
    }

    fn database(name: &str, pages: &[u8]) -> (PathBuf, File) {
        let path = std::env::temp_dir().join(format!("ferric-wal-{}-{name}", std::process::id()));
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(sibling(&path, suffix));
        }
        let bytes: Vec<u8> = pages.iter().flat_map(|b| [*b; 512]).collect();
        std::fs::write(&path, bytes).expect("a file");
        let file = File::options().read(true).write(true).open(&path);
        (path, file.expect("open"))
    }

    /// The first byte of each page that is read.
    fn seen(log: &SharedLog, db: &File) -> Vec<u8> {
        let mut bytes = vec![0; 512 * 6000];
        let n = log.read(db, 0, &mut bytes).expect("read");
        bytes[..n].chunks(512).map(|page| page[0]).collect()
    }

    fn write(log: &mut SharedLog, count: u32, pages: &[(u32, u8)]) {
        log.begin_write().expect("the lock");
        log.append(512, count, &Filled(pages), 2).expect("written");
        log.end_write().expect("given up");
    }

    #[test]
    fn frames_have_sqlites_places() {
        // `HASHTABLE_NPAGE_ONE` is 4096 - 136 / 4.
        assert_eq!([place(0), place(4061)], [(0, 0), (0, 4061)]);
        assert_eq!([place(4062), place(8157)], [(1, 0), (1, 4095)]);
        assert_eq!(place(8158), (2, 0));
        assert_eq!(SharedLog::frame_at(2, 512), 32 + 536);
        let mut head = Header([0; 48]);
        for page in [512, 4096, 32768, 65536] {
            head.set_page(page);
            assert_eq!(head.page(), page);
        }
    }

    #[test]
    fn a_log_has_sqlites_checksums() {
        // The header of a log SQLite wrote.
        #[rustfmt::skip]
        let header: [u8; 32] = [
            0x37, 0x7f, 0x06, 0x82, 0x00, 0x2d, 0xe2, 0x18,
            0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00,
            0xb7, 0x42, 0x2b, 0x6c, 0x39, 0x2a, 0x5e, 0xcc,
            0x40, 0xf6, 0x45, 0xca, 0xc5, 0x2e, 0x47, 0xa8,
        ];
        let sum = log_sum([0; 2], &header[..24], false);
        assert_eq!(sum, [number(&header, 24), number(&header, 28)]);
        let (path, _) = database("sums", &[1]);
        let mut bytes = header.to_vec();
        let mut sum = sum;
        // Two transactions, the second without its end.
        for (page, count, fill) in [(1u32, 0u32, 1), (2, 2, 2), (1, 0, 3)] {
            let head = [page.to_be_bytes(), count.to_be_bytes()].concat();
            sum = log_sum(log_sum(sum, &head, false), &[fill; 512], false);
            bytes.extend(head);
            bytes.extend(&header[16..24]);
            bytes.extend(sum.map(u32::to_be_bytes).concat());
            bytes.extend([fill; 512]);
        }
        let file = |bytes: &[u8]| {
            std::fs::write(&path, bytes).expect("written");
            File::open(&path).expect("open")
        };
        let there = scan(&file(&bytes)).expect("read").expect("a log");
        assert_eq!(there.numbers, [1, 2]);
        assert_eq!((there.head.frames(), there.head.pages()), (2, 2));
        bytes[60] ^= 1;
        let there = scan(&file(&bytes)).expect("read").expect("a log");
        assert_eq!((there.head.frames(), there.numbers.len()), (0, 0));
        bytes[17] ^= 1;
        assert!(scan(&file(&bytes)).expect("read").is_none());
    }

    /// The header after `n` transactions. Some of its numbers are new each time,
    /// others come again, as the length of a log that is begun anew does.
    fn header_after(n: u32) -> Header {
        let mut head = Header([0; 48]);
        head.set(8, n);
        head.set_page(512);
        head.set(16, n % 3);
        head.set(20, n % 2);
        head.set_sum([n.wrapping_mul(0x9e37_79b9), n % 5]);
        head.set(32, n / 7);
        head.set(36, !n);
        head
    }

    /// A header is written word by word while others read it. Who reads the copies
    /// in the other order, with a barrier between, gets a first one that is never
    /// newer than the second. So they are equal only when both are of one moment,
    /// or when the number of frames or of pages has got its old value back
    /// meanwhile, and then the checksum is another one.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_header_is_not_taken_while_it_is_written() {
        const LAST: u32 = 100_000;
        let (path, _) = database("header", &[1]);
        let open = || {
            let mut log = SharedLog::open(&path).expect("open");
            assert!(log.begin_read().expect("read"));
            log
        };
        // Each has the index at a place of its own in memory, as two processes do.
        let (ours, theirs) = (open(), open());
        let taken = || {
            let head = theirs.known_header().expect("read")?;
            let n = head.word(8);
            assert!(n == 0 || head.0[13..40] == header_after(n).0[13..40], "{n}");
            Some(n)
        };
        std::thread::scope(|scope| {
            let writer = scope.spawn(move || {
                for n in 1..=LAST {
                    header_after(n).publish(&ours.index).expect("written");
                }
            });
            let mut last = 0;
            while !writer.is_finished() {
                if let Some(n) = taken() {
                    assert!(n >= last, "{n} after {last}");
                    last = n;
                }
            }
        });
        assert_eq!(taken(), Some(LAST));
        // The checksum alone does not do. This is a header with the counter of the
        // transaction before it, and with the two frames and the page of the next.
        let mut mixed = header_after(7);
        mixed.0[12] = 1;
        let sum = mixed.own_sum();
        mixed.set(40, sum[0]);
        mixed.set(44, sum[1]);
        for (at, more) in [(8, u32::MAX), (16, 2), (20, 1)] {
            mixed.set(at, mixed.word(at).wrapping_add(more));
        }
        assert!(mixed.valid());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn who_reads_keeps_its_state_beside_a_writer() {
        let (path, db) = database("beside", &[1, 2]);
        let open = || SharedLog::open(&path).expect("open");
        let (mut ours, mut theirs) = (open(), open());
        assert!(ours.begin_read().expect("read"));
        ours.accept();
        assert!(theirs.begin_read().expect("read"));
        theirs.accept();
        write(&mut ours, 3, &[(2, 7), (3, 8)]);
        // Neither the other one nor the one that wrote reads something else.
        assert_eq!(
            (seen(&ours, &db), seen(&theirs, &db)),
            (vec![1, 2], vec![1, 2])
        );
        assert_eq!((ours.ahead(), theirs.ahead()), (Some(512), None));
        // Who has not seen the last transaction cannot write.
        let refused = theirs.begin_write();
        assert!(matches!(refused, Err(Refusal::Lock(LockError::Busy))));
        assert!(theirs.begin_read().expect("read"));
        theirs.accept();
        assert!(!ours.begin_read().expect("read"));
        assert_eq!(
            (seen(&ours, &db), seen(&theirs, &db)),
            (vec![1, 7, 8], vec![1, 7, 8])
        );
        // One writes at a time.
        theirs.begin_write().expect("the lock");
        assert!(ours.begin_write().is_err());
        theirs
            .append(512, 1, &Filled(&[(1, 9)]), 0)
            .expect("written");
        theirs.end_write().expect("given up");
        theirs.end_read().expect("given up");
        // Only what nobody needs in the log goes into the file.
        assert!(!theirs.checkpoint(&db, true).expect("tried"));
        assert_eq!(db.metadata().expect("a size").len(), 2 * 512);
        assert_eq!(seen(&ours, &db), [1, 7, 8]);
        assert!(ours.begin_read().expect("read"));
        ours.accept();
        assert_eq!(seen(&ours, &db), [9]);
        ours.end_read().expect("given up");
        assert!(ours.checkpoint(&db, true).expect("tried"));
        assert_eq!(db.metadata().expect("a size").len(), 512);
        // Then the log begins anew.
        assert!(!ours.begin_read().expect("read"));
        write(&mut ours, 2, &[(2, 4)]);
        assert_eq!(ours.last.map(|head| head.frames()), Some(1));
        assert!(theirs.begin_read().expect("read"));
        assert_eq!(seen(&theirs, &db), [9, 4]);
        theirs.end_read().expect("given up");
        assert!(ours.finish(&db, true).expect("asked"));
        assert_eq!(std::fs::read(&path).expect("read").len(), 1024);
        assert!(!sibling(&path, "-wal").exists() && !sibling(&path, "-shm").exists());
    }

    /// Another process made the log and did not sync the directory: the first
    /// one that syncs the log does it, once.
    #[test]
    fn the_name_of_a_log_is_on_the_disk_before_who_syncs_relies_on_it() {
        for checkpoint in [false, true] {
            let (path, db) = database("named", &[1, 2]);
            let mut other = SharedLog::open(&path).expect("open");
            assert!(other.begin_read().expect("read"));
            other.begin_write().expect("the lock");
            let new = Filled(&[(1, 5)]);
            other.append(512, 2, &new, 0).expect("written");
            other.end_write().expect("given up");
            other.end_read().expect("given up");
            let mut log = SharedLog::open(&path).expect("open");
            let before = faults::NAMES.get();
            for _ in 0..2 {
                assert!(log.begin_read().is_ok());
                if checkpoint {
                    log.end_read().expect("given up");
                    log.checkpoint(&db, true).expect("tried");
                } else {
                    write(&mut log, 2, &[(2, 6)]);
                }
            }
            assert_eq!(faults::NAMES.get() - before, 1);
        }
    }

    /// The one that wrote died, and who reads now may not write to the index, or
    /// has no room for it.
    #[test]
    fn a_log_is_read_without_its_index() {
        let (path, db) = database("bare", &[1, 2]);
        let mut writer = SharedLog::open(&path).expect("open");
        writer.begin_read().expect("read");
        write(&mut writer, 3, &[(2, 5), (3, 6)]);
        let open = || {
            let mut log = SharedLog::open(&path).expect("open");
            (log.index_writable, log.writable) = (false, false);
            log
        };
        // The index is whole as long as somebody uses it, but only that one can
        // note there what is read.
        let mut log = open();
        assert!(matches!(log.begin_read(), Err(Refusal::ReadOnly)));
        writer.begin_read().expect("read");
        assert!(log.begin_read().expect("read") && !log.bare);
        assert_eq!(seen(&log, &db), [1, 5, 6]);
        drop(log);
        writer.end_read().expect("given up");
        drop(writer);
        let index = File::options().write(true).open(sibling(&path, "-shm"));
        index.expect("open").set_len(3).expect("cut");
        let mut log = open();
        for changed in [true, false] {
            assert_eq!(log.begin_read().expect("read"), changed);
            assert!(log.bare);
            log.accept();
            assert_eq!(seen(&log, &db), [1, 5, 6]);
            assert!(matches!(log.begin_write(), Err(Refusal::ReadOnly)));
        }
        // Another process comes. It cannot move the pages while this one reads.
        let mut other = SharedLog::open(&path).expect("open");
        assert!(other.begin_read().expect("read"));
        write(&mut other, 3, &[(1, 7)]);
        other.end_read().expect("given up");
        assert!(!matches!(
            other.checkpoint_as(&db, Mode::Truncate, false),
            Ok(())
        ));
        assert_eq!(seen(&log, &db), [1, 5, 6]);
        assert!(log.begin_read().expect("read") && !log.bare);
        log.accept();
        assert_eq!(seen(&log, &db), [7, 5, 6]);
        log.end_read().expect("given up");
        assert!(matches!(
            other.checkpoint_as(&db, Mode::Truncate, false),
            Ok(())
        ));
        assert!(!log.finish(&db, false).expect("asked"));
    }

    #[test]
    fn an_index_is_made_from_the_log() {
        let (path, db) = database("index", &[1]);
        let mut log = SharedLog::open(&path).expect("open");
        assert!(log.begin_read().expect("read"));
        log.accept();
        // More pages than two blocks have places.
        let many: Vec<(u32, u8)> = (1..=5000).map(|n| (n, 1 + (n % 200) as u8)).collect();
        write(&mut log, 5000, &many);
        assert!(!log.begin_read().expect("read"));
        write(&mut log, 5000, &many[..4000]);
        write(&mut log, 5000, &[(4999, 255)]);
        // A transaction that breaks off leaves nothing.
        log.begin_write().expect("the lock");
        let broken = log.append(512, 5000, &Filled(&[(1, 3), (2, 0)]), 0);
        assert!(broken.is_err());
        log.end_write().expect("given up");
        assert!(log.is_due() && !log.is_due());
        assert!(!log.begin_read().expect("read"));
        let mut want: Vec<u8> = many.iter().map(|(_, b)| *b).collect();
        want[4998] = 255;
        assert_eq!(seen(&log, &db), want);
        let index = std::fs::read(sibling(&path, "-shm")).expect("read");
        assert_eq!(index.len(), 3 * BLOCK);
        // The last one that had it open died.
        drop(log);
        let file = File::options().write(true).open(sibling(&path, "-shm"));
        file.expect("open")
            .write_all_at(&[1; 60], 20)
            .expect("written");
        let mut log = SharedLog::open(&path).expect("open");
        assert!(log.begin_read().expect("read"));
        log.accept();
        assert_eq!(seen(&log, &db), want);
        let made = std::fs::read(sibling(&path, "-shm")).expect("read");
        assert!(made[INDEX_HEADER..] == index[INDEX_HEADER..]);
        write(&mut log, 2, &[(1, 5), (2, 6)]);
        assert!(!log.begin_read().expect("read"));
        assert_eq!(seen(&log, &db), [5, 6]);
        assert!(log.finish(&db, true).expect("asked"));
        assert_eq!(std::fs::read(&path).expect("read").len(), 1024);
    }

    /// Writes page 1 and moves all into the file, as another process does that
    /// had the log open all the time, and gives what the file has then.
    fn goes_on(other: &mut SharedLog, path: &Path, db: &File) -> [u8; 2] {
        other.begin_read().expect("read");
        write(other, 2, &[(1, 8)]);
        other.end_read().expect("given up");
        assert!(other.checkpoint(db, false).expect("tried"));
        let bytes = std::fs::read(path).expect("read");
        [bytes[0], bytes[512]]
    }

    /// The device fails while the log is begun anew, or the process is killed.
    #[test]
    #[cfg(target_os = "linux")]
    fn what_is_written_after_a_failure_is_not_taken_for_moved() {
        for fault in (0..60).flat_map(faults::Fault::at) {
            let (path, db) = database("anew", &[1, 2]);
            let open = || SharedLog::open(&path).expect("open");
            let (mut log, mut other) = (open(), open());
            other.begin_read().expect("read");
            other.end_read().expect("given up");
            log.begin_read().expect("read");
            write(&mut log, 2, &[(1, 5), (2, 6)]);
            log.end_read().expect("given up");
            assert!(log.checkpoint(&db, false).expect("tried"));
            log.begin_read().expect("read");
            log.begin_write().expect("the lock");
            let new = Filled(&[(2, 7)]);
            let (done, hit) = fault.on(|| log.append(512, 2, &new, 0));
            assert_eq!(done.is_err(), hit);
            drop(log);
            let [one, two] = goes_on(&mut other, &path, &db);
            assert_eq!(one, 8, "{fault:?}");
            let either = hit && fault.lasts();
            assert!(two == if hit { 6 } else { 7 } || either, "{fault:?} {two}");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn an_index_that_was_half_made_is_made_again() {
        let mut all_done = false;
        for fault in (0..60).flat_map(faults::Fault::at) {
            let (path, db) = database("again", &[1, 2]);
            let open = || SharedLog::open(&path).expect("open");
            let (mut log, mut other) = (open(), open());
            for log in [&mut other, &mut log] {
                log.begin_read().expect("read");
                log.end_read().expect("given up");
            }
            log.begin_read().expect("read");
            write(&mut log, 2, &[(1, 5), (2, 6)]);
            log.end_read().expect("given up");
            assert!(log.checkpoint(&db, false).expect("tried"));
            // Half a header, as a writer leaves it that is killed, and more
            // frames that were moved than there are.
            log.set_word(8, 9).expect("written");
            log.set_word(BACKFILL, 50).expect("written");
            let (_, hit) = fault.on(|| log.begin_read().map(|_| ()));
            drop(log);
            assert_eq!(goes_on(&mut other, &path, &db), [8, 6], "{fault:?}");
            all_done = matches!(fault, faults::Fault::Killed(_)) && !hit;
        }
        assert!(all_done, "it never came to its end");
    }

    #[test]
    fn an_index_has_its_room_from_the_start() {
        use std::os::unix::fs::MetadataExt;
        let (path, _db) = database("room", &[1, 2]);
        let mut log = SharedLog::open(&path).expect("open");
        log.begin_read().expect("read");
        let index = std::fs::metadata(sibling(&path, "-shm")).expect("there");
        assert_eq!(index.len(), BLOCK as u64);
        assert!(index.blocks() * 512 >= BLOCK as u64);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_checkpoint_goes_as_far_as_it_is_told() {
        let (path, db) = database("modes", &[1, 2]);
        let open = || SharedLog::open(&path).expect("open");
        let (mut ours, mut theirs) = (open(), open());
        let bytes = || std::fs::read(&path).expect("read");
        let len = || {
            std::fs::metadata(sibling(&path, "-wal"))
                .expect("a log")
                .len()
        };
        let busy = |done: Locked| matches!(done, Err(LockError::Busy));
        assert!(theirs.begin_read().expect("read"));
        theirs.accept();
        assert!(ours.begin_read().expect("read"));
        ours.accept();
        write(&mut ours, 2, &[(2, 7)]);
        // This process still reads what was there before, and so does the
        // other one.
        ours.checkpoint_as(&db, Mode::Passive, true).expect("tried");
        assert_eq!(ours.counts().expect("counted"), (1, 0));
        assert!(busy(ours.checkpoint_as(&db, Mode::Full, true)));
        assert!(ours.begin_read().is_ok_and(|changed| !changed));
        assert!(busy(ours.checkpoint_as(&db, Mode::Full, true)));
        theirs.end_read().expect("given up");
        // One that reads the newest state is in nobody's way until the log is to
        // go.
        ours.checkpoint_as(&db, Mode::Full, true).expect("all");
        assert_eq!((ours.counts().expect("counted"), bytes()[512]), ((1, 1), 7));
        assert!(busy(ours.checkpoint_as(&db, Mode::Restart, true)));
        assert!(busy(theirs.checkpoint_as(&db, Mode::Truncate, true)));
        assert_eq!(seen(&ours, &db), [1, 7]);
        ours.end_read().expect("given up");
        ours.checkpoint_as(&db, Mode::Restart, true).expect("free");
        assert!(len() > 0);
        theirs
            .checkpoint_as(&db, Mode::Truncate, true)
            .expect("cut");
        assert_eq!((theirs.counts().expect("counted"), len()), ((0, 0), 0));
        // Who had not seen the last transaction still has to be told of it.
        assert!(theirs.begin_read().expect("read"));
        theirs.accept();
        assert_eq!(seen(&theirs, &db), [1, 7]);
        write(&mut theirs, 2, &[(1, 5)]);
        theirs.begin_write().expect("the lock");
        assert!(busy(ours.checkpoint_as(&db, Mode::Full, true)));
        // Nor is the lock of a writer in the same process given up.
        assert!(busy(theirs.checkpoint_as(&db, Mode::Truncate, true)));
        assert!(busy(ours.checkpoint_as(&db, Mode::Full, true)));
        theirs.end_write().expect("given up");
        theirs.end_read().expect("given up");
        assert!(ours.begin_read().expect("read"));
        assert_eq!(seen(&ours, &db), [5, 7]);
        ours.end_read().expect("given up");
        assert!(ours.finish(&db, true).expect("asked"));
        assert_eq!((bytes()[0], bytes()[512]), (5, 7));
    }

    #[test]
    fn the_index_is_the_same_whether_written_in_parts_or_not() {
        let numbers: Vec<u32> = (0..90).map(|n| n * 7919 % 50 + 1).collect();
        let index = |name: &str, parts: &[usize], left: bool| {
            let (path, _db) = database(name, &[1]);
            let mut log = SharedLog::open(&path).expect("open");
            let mut frame = 0;
            for part in parts {
                let first = u32::try_from(frame).expect("small");
                if left {
                    // By a writer that died before it had published them.
                    log.enter(first, &[33; 20]).expect("written");
                }
                log.enter(first, &numbers[frame..frame + part])
                    .expect("written");
                frame += part;
            }
            let bytes = std::fs::read(sibling(&path, "-shm")).expect("read");
            bytes[INDEX_HEADER..].to_vec()
        };
        let whole = index("whole", &[90], false);
        assert_eq!(whole.len(), BLOCK - INDEX_HEADER);
        assert!(whole == index("parts", &[1, 1, 3, 40, 2, 16, 27], false));
        assert!(whole == index("left", &[1, 1, 3, 40, 2, 16, 27], true));
    }
}
