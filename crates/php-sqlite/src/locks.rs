// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
// Follows SQLite 3.45.1 src/os_unix.c (`unixLock()`, `posixUnlock()`,
// `unixCheckReservedLock()`) and src/main.c (`sqliteDefaultBusyCallback()`),
// whose authors dedicated them to the public domain.
//! `SQLite`'s locks on a database file, by which this process and every other
//! program that uses the file keep out of each other's way.
//!
//! They are locks on bytes no page is stored at. Readers share a range of
//! 510 bytes; one writer at a time holds the reserved byte beside them while
//! it prepares its transaction; to put it into the file it takes the pending
//! byte, which keeps new readers out, and then the readers' range for itself.
//!
//! On Linux they belong to our open file (`F_OFD_SETLK`), not to the process:
//! closing another descriptor of the same file does not give them up, and
//! they exclude the locks of other programs just the same.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, Ordering};
#[cfg(not(target_os = "emscripten"))]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// `PENDING_BYTE`, `RESERVED_BYTE`, `SHARED_FIRST` and `SHARED_SIZE`.
const PENDING: i64 = 0x4000_0000;
const RESERVED: i64 = PENDING + 1;
const SHARED: i64 = PENDING + 2;
const SHARED_SIZE: i64 = 510;

/// Why a lock was not given.
#[derive(Debug)]
pub(crate) enum LockError {
    /// Somebody else holds one that excludes it (`SQLITE_BUSY`).
    Busy,
    /// The system does not lock this file (`SQLITE_IOERR_LOCK`).
    Io(io::Error),
}

type Locked = Result<(), LockError>;

/// How far the lock of the process goes (`eFileLock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    None,
    Shared,
    Reserved,
    Pending,
    Exclusive,
}

/// What a system call asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Read,
    Write,
    Free,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod sys {
    /// Set when the system knows no locks of open files (Linux before 3.15).
    static OF_PROCESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    pub fn commands() -> (libc::c_int, libc::c_int) {
        if OF_PROCESS.load(std::sync::atomic::Ordering::Relaxed) {
            (libc::F_SETLK, libc::F_GETLK)
        } else {
            (libc::F_OFD_SETLK, libc::F_OFD_GETLK)
        }
    }

    /// Whether to try again with locks of the process.
    pub fn fall_back(error: &std::io::Error) -> bool {
        error.raw_os_error() == Some(libc::EINVAL)
            && !OF_PROCESS.swap(true, std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "emscripten")))]
mod sys {
    pub fn commands() -> (libc::c_int, libc::c_int) {
        (libc::F_SETLK, libc::F_GETLK)
    }

    pub fn fall_back(_: &std::io::Error) -> bool {
        false
    }
}

/// Whether the locks are those of an open file, as far as `path` can tell:
/// then two uses of a file in this process keep out of each other's way like
/// two processes. The locks of a process do not, and the first file that is
/// closed gives up those of all others.
#[cfg(not(target_os = "emscripten"))]
pub(crate) fn of_open_files(path: &str) -> bool {
    static KNOWN: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    if as_elsewhere::is() {
        return false;
    }
    let known = KNOWN.get_or_init(|| {
        File::open(path).is_ok_and(|file| fcntl(&file, Kind::Write, PENDING, 1, true).is_ok())
    });
    *known && sys::commands().0 != libc::F_SETLK
}

/// Tests of what other systems have, in one thread.
#[cfg(test)]
pub(crate) mod as_elsewhere {
    use std::cell::Cell;

    thread_local! {
        static ELSEWHERE: Cell<bool> = const { Cell::new(false) };
    }

    /// Whether this thread is to have no locks of open files, and an engine
    /// without a `VACUUM` in place, as in WebAssembly.
    pub fn is() -> bool {
        ELSEWHERE.get()
    }

    pub fn run<T>(test: impl FnOnce() -> T) -> T {
        ELSEWHERE.set(true);
        let done = test();
        ELSEWHERE.set(false);
        done
    }
}

/// In WebAssembly (Emscripten) files have no locks.
#[cfg(target_os = "emscripten")]
pub(crate) fn of_open_files(_: &str) -> bool {
    false
}

/// Nobody else has the files there.
#[cfg(target_os = "emscripten")]
#[allow(clippy::unnecessary_wraps)] // as the other one
fn fcntl(_: &File, _: Kind, _: i64, _: i64, _: bool) -> io::Result<bool> {
    Ok(false)
}

/// One `fcntl()` on `len` bytes from `start` on; with `ask`, whether somebody
/// else's lock is in the way (`F_GETLK`), and else always false.
#[cfg(not(target_os = "emscripten"))]
#[allow(clippy::unnecessary_cast)] // `F_UNLCK` is a short on other systems
fn fcntl(file: &File, kind: Kind, start: i64, len: i64, ask: bool) -> io::Result<bool> {
    loop {
        // SAFETY: `flock` is a plain C structure, for which zeros are valid
        // (`l_pid` has to be 0 for the locks of open files).
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        #[allow(clippy::cast_possible_truncation)] // the constants are small
        {
            lock.l_type = match kind {
                Kind::Read => libc::F_RDLCK,
                Kind::Write => libc::F_WRLCK,
                Kind::Free => libc::F_UNLCK,
            } as _;
            lock.l_whence = libc::SEEK_SET as _;
        }
        lock.l_start = start as _;
        lock.l_len = len as _;
        let (set, get) = sys::commands();
        let command = if ask { get } else { set };
        // SAFETY: the descriptor is open for as long as `file` is borrowed,
        // and `lock` lives through the call, which writes only to it.
        if unsafe { libc::fcntl(file.as_raw_fd(), command, &raw mut lock) } != -1 {
            return Ok(ask && i32::from(lock.l_type) != libc::F_UNLCK as i32);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted && !sys::fall_back(&error) {
            return Err(error);
        }
    }
}

/// `sqliteErrorFromPosixError()`
fn locked(result: io::Result<bool>) -> Locked {
    let Err(error) = result else {
        return Ok(());
    };
    match error.raw_os_error() {
        Some(libc::EACCES | libc::EAGAIN | libc::ETIMEDOUT | libc::EBUSY | libc::ENOLCK) => {
            Err(LockError::Busy)
        }
        _ => Err(LockError::Io(error)),
    }
}

/// What a connection holds of its file's lock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Hold {
    /// Whether it reads: one of the shares.
    shared: bool,
    /// Whether it is the one that writes.
    writer: bool,
    /// The process the hold belongs to ([`State::process`]).
    process: u32,
}

/// The lock of this process on a file (`unixInodeInfo`).
#[derive(Debug)]
struct State {
    /// Before `file`: it is dropped first.
    _own: Own,
    file: Arc<File>,
    /// Its device and its number there, once somebody asked for them.
    id: Option<(u64, u64)>,
    level: Level,
    /// Whether the byte is locked that says that one writes ([`FileLock::reserve`]).
    reserved: bool,
    /// The connections that read.
    shared: usize,
    /// Whether the share stays when none does ([`FileLock::stay`]).
    stays: bool,
    /// The process that opened `file`: a child made by `fork()` has the same
    /// open file, and would give up the locks of its parent with it.
    process: u32,
}

impl State {
    fn set(&self, kind: Kind, start: i64, len: i64) -> Locked {
        locked(fcntl(&self.file, kind, start, len, false))
    }

    /// Whether `hold` is still one of this process.
    fn has(&self, hold: Hold) -> bool {
        hold.shared && hold.process == self.process
    }
}

/// The number of this process. Each statement asks for it many times, to find
/// out that it runs in a child made by `fork()`, so it is kept in a page the
/// kernel clears in a child (`MADV_WIPEONFORK`), however it was made.
pub(crate) fn process() -> u32 {
    let Some(kept) = kept() else {
        return std::process::id();
    };
    match kept.load(Ordering::Relaxed) {
        0 => {
            let process = std::process::id();
            kept.store(process, Ordering::Relaxed);
            process
        }
        process => process,
    }
}

/// Where [`process`] keeps it, unless the kernel cannot do that.
#[cfg(target_os = "linux")]
fn kept() -> Option<&'static AtomicU32> {
    static PAGE: AtomicPtr<AtomicU32> = AtomicPtr::new(std::ptr::null_mut());
    static REFUSED: AtomicBool = AtomicBool::new(false);
    const LEN: usize = 4096;
    let mut page = PAGE.load(Ordering::Acquire);
    if page.is_null() {
        if REFUSED.load(Ordering::Relaxed) {
            return None;
        }
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
        // SAFETY: a new mapping at a place the kernel chooses.
        let new = unsafe { libc::mmap(std::ptr::null_mut(), LEN, prot, flags, -1, 0) };
        if new == libc::MAP_FAILED {
            return None;
        }
        // SAFETY: only the mapping just made, which nobody else knows.
        if unsafe { libc::madvise(new, LEN, libc::MADV_WIPEONFORK) } != 0 {
            REFUSED.store(true, Ordering::Relaxed);
            // SAFETY: as above.
            unsafe { libc::munmap(new, LEN) };
            return None;
        }
        page = new.cast();
        let first = std::ptr::null_mut();
        if let Err(other) = PAGE.compare_exchange(first, page, Ordering::AcqRel, Ordering::Acquire)
        {
            // Another thread was faster.
            // SAFETY: as above.
            unsafe { libc::munmap(new, LEN) };
            page = other;
        }
    }
    // SAFETY: the page is mapped as long as the process lives, aligned, and
    // zero or what was stored, which is all an `AtomicU32` can be.
    Some(unsafe { &*page })
}

#[cfg(not(target_os = "linux"))]
fn kept() -> Option<&'static AtomicU32> {
    None
}

/// The descriptors this process has locks by. The list only grows, and a place
/// in it is used again, so that who reads it needs no lock.
struct Places {
    /// -1 where there is none.
    here: [AtomicI32; 62],
    more: AtomicPtr<Places>,
}

impl Places {
    const fn new() -> Self {
        Places {
            here: [const { AtomicI32::new(-1) }; 62],
            more: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    fn next(&self) -> Option<&'static Places> {
        // SAFETY: null, or what `Own::new()` has leaked: it stays as it is for
        // as long as the process lives.
        unsafe { self.more.load(Ordering::Acquire).as_ref() }
    }
}

static OWN: Places = Places::new();

/// Notes that this process has locks by a file, until it is closed. A child
/// made by `fork()` has the same open file, and with it the locks: when the
/// parent is killed, they would stay for as long as the child lives, although
/// that never uses the database. With the locks of a process, which `SQLite`
/// has, the child has none. So here it lets go of the file at once
/// ([`in_child`]).
#[derive(Debug)]
pub(crate) struct Own(&'static AtomicI32);

impl Own {
    pub fn new(file: &File) -> Self {
        #[cfg(target_os = "linux")]
        {
            static ASKED: std::sync::Once = std::sync::Once::new();
            ASKED.call_once(|| {
                // SAFETY: `in_child` takes nothing, as is wanted, and is there
                // for as long as this library: the C library forgets it when
                // the library is unloaded.
                unsafe { libc::pthread_atfork(None, None, Some(in_child)) };
            });
        }
        let descriptor = file.as_raw_fd();
        let mut places = &OWN;
        loop {
            for place in &places.here {
                let (order, other) = (Ordering::AcqRel, Ordering::Relaxed);
                if place.compare_exchange(-1, descriptor, order, other).is_ok() {
                    return Own(place);
                }
            }
            places = places.next().unwrap_or_else(|| {
                let new = Box::into_raw(Box::new(Places::new()));
                let (order, other) = (Ordering::AcqRel, Ordering::Acquire);
                let first = std::ptr::null_mut();
                let there = match places.more.compare_exchange(first, new, order, other) {
                    Ok(_) => new,
                    Err(there) => {
                        // Another thread was faster.
                        // SAFETY: made above, and nobody else has seen it.
                        drop(unsafe { Box::from_raw(new) });
                        there
                    }
                };
                // SAFETY: as in `next()`.
                unsafe { &*there }
            });
        }
    }
}

impl Drop for Own {
    /// Before the file is closed: its number may be another file's then.
    fn drop(&mut self) {
        self.0.store(-1, Ordering::Release);
    }
}

/// Closes, in a child made by `fork()`, the files its parent has locks by: in
/// their place it gets a descriptor that can neither be read nor written, as
/// the values that own them are still there. The parent's locks belong to the
/// open file, which it still has, so nothing of them is given up. The child
/// uses none of these files: [`FileLock::state`] opens its own, and
/// [`crate::wal::SharedLog::ours`] says that the log has to be opened again.
///
/// `pcntl_fork()` calls the C library's `fork()`, which calls this in the child
/// before it returns. The children of `proc_open()`, `exec()` and the like
/// run another program at once, for which these descriptors are closed
/// (`O_CLOEXEC`), whether they were made by `fork()`, `vfork()` or
/// `posix_spawn()`. Who makes a child with the bare system call does not get
/// here: that child keeps the locks until it ends.
///
/// Only system calls and atomic numbers: another thread may have had any lock
/// when the process forked.
#[cfg(target_os = "linux")]
extern "C" fn in_child() {
    // SAFETY: the calls take numbers only. A noted descriptor is open, for it is
    // forgotten before it is closed, and stays the property of its `File`.
    unsafe {
        let nothing = libc::epoll_create1(libc::EPOLL_CLOEXEC);
        if nothing < 0 {
            return;
        }
        let mut places = Some(&OWN);
        while let Some(some) = places {
            for place in &some.here {
                let descriptor = place.load(Ordering::Acquire);
                if descriptor >= 0 {
                    libc::dup3(nothing, descriptor, libc::O_CLOEXEC);
                }
            }
            places = some.next();
        }
        libc::close(nothing);
    }
}

/// A database file and its lock.
pub(crate) struct FileLock {
    state: Mutex<State>,
    /// Opens the file again, for a child.
    open: Box<dyn Fn() -> io::Result<File> + Send + Sync>,
}

impl std::fmt::Debug for FileLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileLock").finish_non_exhaustive()
    }
}

impl FileLock {
    /// The lock of `file`, which `open` opens again.
    pub fn new(file: File, open: Box<dyn Fn() -> io::Result<File> + Send + Sync>) -> Self {
        let state = State {
            _own: Own::new(&file),
            file: Arc::new(file),
            id: None,
            level: Level::None,
            reserved: false,
            shared: 0,
            stays: false,
            process: process(),
        };
        FileLock {
            state: Mutex::new(state),
            open,
        }
    }

    fn state(&self) -> Result<MutexGuard<'_, State>, LockError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let process = process();
        if state.process != process {
            let file = (self.open)().map_err(LockError::Io)?;
            *state = State {
                _own: Own::new(&file),
                file: Arc::new(file),
                id: None,
                level: Level::None,
                reserved: false,
                shared: 0,
                stays: false,
                process,
            };
        }
        Ok(state)
    }

    /// The locked file, of which there is one descriptor, as in `SQLite`. Not
    /// to be kept: a child of this process has its own.
    pub fn file(&self) -> io::Result<Arc<File>> {
        self.with_file(|file| Ok(Arc::clone(file)))
    }

    /// What tells the locked file from all others.
    pub fn id(&self) -> io::Result<(u64, u64)> {
        let mut state = match self.state() {
            Ok(state) => state,
            Err(LockError::Io(e)) => return Err(e),
            Err(LockError::Busy) => return Err(io::ErrorKind::ResourceBusy.into()),
        };
        if let Some(id) = state.id {
            return Ok(id);
        }
        let there = state.file.metadata()?;
        Ok(*state.id.insert((there.dev(), there.ino())))
    }

    /// Runs `f` on the locked file.
    pub fn with_file<R>(&self, f: impl FnOnce(&Arc<File>) -> io::Result<R>) -> io::Result<R> {
        match self.state() {
            Ok(state) => f(&state.file),
            Err(LockError::Io(e)) => Err(e),
            Err(LockError::Busy) => Err(io::ErrorKind::ResourceBusy.into()),
        }
    }

    /// Whether `hold` lets its connection read, and write.
    pub fn holds(&self, hold: Hold) -> (bool, bool) {
        // Each statement asks this several times. [`State::has`] compares with
        // the process that [`Self::state`] makes it that of: this one.
        let has = hold.shared && hold.process == process();
        (has, has && hold.writer)
    }

    /// Keeps the share of this process when no connection reads, or not any
    /// more. A database in WAL mode is shared for as long as it is open: who
    /// gets it alone takes its log away.
    pub fn stay(&self, on: bool) -> Locked {
        let mut s = self.state()?;
        s.stays = on && s.level != Level::None;
        if !s.stays && s.shared == 0 && s.level != Level::None {
            s.level = Level::None;
            s.set(Kind::Free, 0, 0)?;
        }
        Ok(())
    }

    /// Takes a share for `hold`. True when it is the first one of this
    /// process: only then can somebody else have written since.
    pub fn share(&self, hold: &mut Hold) -> Result<bool, LockError> {
        let mut s = self.state()?;
        if s.has(*hold) {
            return Ok(false);
        }
        let first = match s.level {
            Level::Pending | Level::Exclusive => return Err(LockError::Busy),
            Level::Shared | Level::Reserved => s.shared == 0,
            Level::None => {
                s.set(Kind::Read, PENDING, 1)?;
                let shared = s.set(Kind::Read, SHARED, SHARED_SIZE);
                let freed = s.set(Kind::Free, PENDING, 1);
                shared.and(freed)?;
                s.level = Level::Shared;
                true
            }
        };
        s.shared += 1;
        *hold = Hold {
            shared: true,
            writer: false,
            process: s.process,
        };
        Ok(first)
    }

    /// Makes the reading `hold` the one that writes. In WAL mode (`logged`) no
    /// other process has to see that: writers keep out of each other's way by a
    /// lock of the log, and nobody leaves the mode while others have the file
    /// open, for which each has its share.
    pub fn reserve(&self, hold: &mut Hold, logged: bool) -> Locked {
        let mut s = self.state()?;
        if s.has(*hold) && hold.writer {
            return Ok(());
        }
        if !s.has(*hold) || s.level != Level::Shared {
            return Err(LockError::Busy);
        }
        if !logged {
            s.set(Kind::Write, RESERVED, 1)?;
            s.reserved = true;
        }
        s.level = Level::Reserved;
        hold.writer = true;
        Ok(())
    }

    /// Takes the file for the writer alone, so that it can write to it. When
    /// somebody still reads, no new reader gets in until it is tried again.
    pub fn exclude(&self) -> Locked {
        let mut s = self.state()?;
        if s.shared > 1 && s.level == Level::Exclusive {
            return Err(LockError::Busy);
        }
        if s.level == Level::Exclusive {
            return Ok(());
        }
        if s.level == Level::Reserved {
            // The two bytes are side by side.
            s.set(Kind::Write, PENDING, if s.reserved { 1 } else { 2 })?;
            s.reserved = true;
            s.level = Level::Pending;
        }
        if s.level != Level::Pending || s.shared > 1 {
            return Err(LockError::Busy);
        }
        s.set(Kind::Write, SHARED, SHARED_SIZE)?;
        s.level = Level::Exclusive;
        Ok(())
    }

    /// Runs `f` with the file for the reading `hold` alone, to repair what a
    /// process left that died. It does not reserve it on the way: who sees it
    /// reserved takes the file for sound.
    pub fn alone<R>(&self, hold: Hold, f: impl FnOnce(&File) -> R) -> Result<R, LockError> {
        let mut s = self.state()?;
        if !s.has(hold) || s.level != Level::Shared || s.shared > 1 {
            return Err(LockError::Busy);
        }
        s.set(Kind::Write, SHARED, SHARED_SIZE)?;
        s.level = Level::Exclusive;
        let result = f(&s.file);
        let back = s.set(Kind::Read, SHARED, SHARED_SIZE);
        s.level = Level::Shared;
        back.map(|()| result)
    }

    /// Whether a connection of this process reads.
    pub fn used(&self) -> bool {
        self.readers() > 0
    }

    /// How many connections of this process read, the writer among them.
    pub fn readers(&self) -> usize {
        self.state().map_or(0, |s| s.shared)
    }

    /// Whether a transaction is being written (`unixCheckReservedLock()`).
    pub fn reserved(&self) -> Result<bool, LockError> {
        let s = self.state()?;
        if s.level > Level::Shared {
            return Ok(true);
        }
        fcntl(&s.file, Kind::Write, RESERVED, 1, true).map_err(LockError::Io)
    }

    /// Gives up what `hold` has, all of it or (`keep`) what goes beyond a
    /// share.
    pub fn release(&self, hold: &mut Hold, keep: bool) -> Locked {
        let mut s = self.state()?;
        if !s.has(*hold) {
            *hold = Hold::default();
            return Ok(());
        }
        if hold.writer {
            hold.writer = false;
            if s.reserved {
                // Others that read come in when they see the range shared, so
                // it is that before the other bytes are free.
                s.set(Kind::Read, SHARED, SHARED_SIZE)?;
                s.set(Kind::Free, PENDING, 2)?;
                s.reserved = false;
            }
            s.level = Level::Shared;
        }
        if !keep {
            *hold = Hold::default();
            s.shared = s.shared.saturating_sub(1);
            if s.shared == 0 && !s.stays {
                s.level = Level::None;
                s.set(Kind::Free, 0, 0)?;
            }
        }
        Ok(())
    }
}

/// Locks `len` bytes of the `index` of a write-ahead log, or gives them up.
pub(crate) fn set_bytes(index: &File, kind: Kind, start: i64, len: i64) -> Locked {
    locked(fcntl(index, kind, start, len, false))
}

/// Whether a lock of somebody else keeps one of `kind` on that byte of the
/// `index` out.
pub(crate) fn in_the_way(index: &File, kind: Kind, start: i64) -> Result<bool, LockError> {
    fcntl(index, kind, start, 1, true).map_err(LockError::Io)
}

/// An error that may be gone when it is tried again.
pub(crate) trait Busy {
    fn busy(&self) -> bool;
}

impl Busy for LockError {
    fn busy(&self) -> bool {
        matches!(self, LockError::Busy)
    }
}

/// Tries `f` until it does not find the file locked, at most for `limit` in
/// all, with the pauses of `sqlite3_busy_timeout()`.
pub(crate) fn wait<R, E: Busy>(
    limit: Duration,
    mut f: impl FnMut() -> Result<R, E>,
) -> Result<R, E> {
    const DELAYS: [u64; 12] = [1, 2, 5, 10, 15, 20, 25, 25, 25, 50, 50, 100];
    let limit = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
    let mut waited = 0;
    let mut delays = DELAYS.into_iter();
    loop {
        match f() {
            Err(e) if e.busy() && waited < limit => {
                let delay = delays.next().unwrap_or(100).min(limit - waited);
                std::thread::sleep(Duration::from_millis(delay));
                waited += delay;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two locks of the same file: on Linux as good as two processes.
    fn two(name: &str) -> (FileLock, FileLock) {
        let path = std::env::temp_dir().join(format!("ferric-lock-{}-{name}", std::process::id()));
        std::fs::write(&path, b"x").expect("a file");
        let one = || {
            let path = path.clone();
            let open = move || File::options().read(true).write(true).open(&path);
            FileLock::new(open().expect("a file"), Box::new(open))
        };
        (one(), one())
    }

    fn busy<R>(result: &Result<R, LockError>) -> bool {
        matches!(result, Err(LockError::Busy))
    }

    /// Who leaves WAL mode locks the bytes all the same.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_writer_in_wal_mode_leaves_the_file_alone() {
        let (a, b) = two("logged");
        let mut writer = Hold::default();
        a.share(&mut writer).expect("shared");
        a.reserve(&mut writer, true).expect("reserved");
        assert!(a.holds(writer).1 && a.reserved().expect("asked"));
        assert!(!b.reserved().expect("asked"));
        a.exclude().expect("alone");
        assert!(b.reserved().expect("asked"));
        assert!(busy(&b.share(&mut Hold::default())));
        a.release(&mut writer, true).expect("released");
        assert!(!b.reserved().expect("asked"));
        b.share(&mut Hold::default()).expect("shared");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_writer_waits_for_readers_and_keeps_new_ones_out() {
        let (a, b) = two("order");
        let [mut writer, mut reader, mut late] = [Hold::default(); 3];
        assert!(a.share(&mut writer).expect("shared"));
        assert!(b.share(&mut reader).expect("shared"));
        assert!(!b.reserved().expect("asked"));
        a.reserve(&mut writer, false).expect("reserved");
        assert!(b.reserved().expect("asked"));
        assert!(busy(&b.reserve(&mut reader, false)));
        // Readers still come in while it is only reserved.
        assert!(!b.share(&mut late).expect("shared"));
        b.release(&mut late, false).expect("released");
        assert!(busy(&a.exclude()));
        b.release(&mut reader, false).expect("released");
        assert!(busy(&b.share(&mut late)));
        a.exclude().expect("alone");
        assert!(busy(&b.share(&mut late)));
        a.release(&mut writer, true).expect("released");
        assert_eq!(a.holds(writer), (true, false));
        assert!(b.share(&mut late).expect("shared"));
        a.release(&mut writer, false).expect("released");
        b.reserve(&mut late, false).expect("reserved");
        b.exclude().expect("alone");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_repair_needs_the_file_alone() {
        let (a, b) = two("repair");
        let [mut one, mut other] = [Hold::default(); 2];
        a.share(&mut one).expect("shared");
        b.share(&mut other).expect("shared");
        assert!(busy(&a.alone(one, |_| ())));
        b.release(&mut other, false).expect("released");
        let inside = a.alone(one, |_| (busy(&b.share(&mut other)), b.reserved()));
        let (kept_out, reserved) = inside.expect("alone");
        assert!(kept_out && !reserved.expect("asked"));
        b.share(&mut other).expect("shared");
    }

    #[test]
    fn connections_of_one_process_exclude_each_other() {
        let (a, _) = two("inside");
        let [mut one, mut other] = [Hold::default(); 2];
        assert!(a.share(&mut one).expect("shared"));
        assert!(!a.share(&mut other).expect("shared"));
        a.reserve(&mut one, false).expect("reserved");
        assert!(busy(&a.reserve(&mut other, false)));
        assert!(busy(&a.exclude()));
        a.release(&mut other, false).expect("released");
        a.exclude().expect("alone");
        assert!(busy(&a.share(&mut other)));
        a.release(&mut one, false).expect("released");
        assert!(a.share(&mut other).expect("shared"));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_share_stays_for_a_log() {
        let (a, b) = two("stay");
        let [mut one, mut other] = [Hold::default(); 2];
        assert!(a.share(&mut one).expect("shared"));
        a.stay(true).expect("kept");
        a.release(&mut one, false).expect("released");
        assert!(!a.used());
        assert!(b.share(&mut other).expect("shared"));
        assert!(busy(&b.alone(other, |_| ())));
        // It is the first one again all the same.
        assert!(a.share(&mut one).expect("shared"));
        a.stay(false).expect("noted");
        assert!(busy(&b.alone(other, |_| ())));
        a.release(&mut one, false).expect("released");
        b.alone(other, |_| ()).expect("alone");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_child_has_another_number() {
        assert_eq!([process(), process()], [std::process::id(); 2]);
        // SAFETY: the child only calls functions that are safe there: no
        // lock and no memory of the allocator, `getpid()`, `getppid()` and
        // `_exit()`.
        let child = unsafe { libc::fork() };
        if child == 0 {
            let right =
                process() == std::process::id() && process() != std::os::unix::process::parent_id();
            // SAFETY: as above.
            unsafe { libc::_exit(if right { 7 } else { 1 }) };
        }
        let mut status = 0;
        // SAFETY: `status` is a place for the result.
        assert_eq!(unsafe { libc::waitpid(child, &raw mut status, 0) }, child);
        assert_eq!(libc::WEXITSTATUS(status), 7);
        assert_eq!(process(), std::process::id());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_locks_of_a_process_that_died_do_not_stay_with_its_child() {
        use std::io::{Read, Write};
        // More files than one part of the list has places for.
        let all: Vec<_> = (0..70).map(|i| two(&format!("child-{i}"))).collect();
        let mut holds = vec![(Hold::default(), Hold::default()); all.len()];
        for ((a, _), (writer, _)) in all.iter().zip(&mut holds) {
            a.share(writer).expect("shared");
            a.reserve(writer, false).expect("reserved");
        }
        let descriptor = all[0].0.file().expect("open").as_raw_fd();
        let (mut told, mut tell) = io::pipe().expect("a pipe");
        // SAFETY: the child makes system calls only, until it is killed.
        let child = unsafe { libc::fork() };
        if child == 0 {
            let mut byte = 0_u8;
            // SAFETY: as above; the byte is a place for one.
            let read = unsafe { libc::pread(descriptor, (&raw mut byte).cast(), 1, 0) };
            let _ = tell.write_all(if read < 0 { b"n" } else { b"y" });
            loop {
                // SAFETY: as above.
                unsafe { libc::pause() };
            }
        }
        let mut can_read = [0];
        told.read_exact(&mut can_read).expect("an answer");
        // The parent still has its locks. Then it is killed: its files are
        // closed, and nothing is unlocked.
        let mut results = Vec::new();
        for ((a, b), (_, other)) in all.into_iter().zip(&mut holds) {
            b.share(other).expect("shared");
            let before = busy(&b.reserve(other, false));
            drop(a);
            results.push((before, b.reserve(other, false).is_ok()));
        }
        // SAFETY: the child made above.
        unsafe {
            libc::kill(child, libc::SIGKILL);
            libc::waitpid(child, std::ptr::null_mut(), 0);
        }
        assert_eq!(can_read, *b"n");
        assert_eq!(results, [(true, true); 70]);
    }

    #[test]
    fn waiting_ends_at_the_limit() {
        let mut tries = 0;
        let start = std::time::Instant::now();
        let end = wait(Duration::from_millis(20), || -> Locked {
            tries += 1;
            Err(LockError::Busy)
        });
        // After 0, 1, 3, 8, 18 and 20 ms.
        assert!(busy(&end));
        assert_eq!(tries, 6);
        assert!(start.elapsed() >= Duration::from_millis(20));
        let once = wait(Duration::ZERO, || Ok::<_, LockError>(1));
        assert!(once.is_ok_and(|n| n == 1));
    }
}
