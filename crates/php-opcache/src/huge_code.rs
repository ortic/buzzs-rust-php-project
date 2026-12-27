// Derived from php-src ext/opcache/ZendAccelerator.c.
//   Copyright © The PHP Group and Contributors.
//   Authors: Andi Gutmans <andi@php.net>
//            Zeev Suraski <zeev@php.net>
//            Stanislav Malyshev <stas@zend.com>
//            Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! `opcache.huge_code_pages`: moves the program's own code to 2 MiB pages at
//! startup, so that it takes a few entries of the processor's instruction
//! TLB instead of one for every 4 KiB.
//!
//! What is moved is what php-src moves: the whole 2 MiB pages inside the
//! section `.text` of the running executable. (A build laid out by BOLT has
//! its hot code there, on a 2 MiB boundary; the rest is in
//! `.bolt.org.text` and stays.)
//!
//! How it is moved differs. php-src maps memory that is writable *and*
//! executable over the code and copies the code back into it. Here no
//! memory is ever both: the copy is made elsewhere, in memory that is
//! writable only, then made executable and no longer writable, then moved
//! over the code by one `mremap()`, which takes the huge pages along. The
//! code keeps its addresses, so symbols, unwind tables and debuggers go on
//! working.
//!
//! ref: ext/opcache/ZendAccelerator.c (`accel_move_code_to_huge_pages`,
//! `accel_find_program_section`, `accel_remap_huge_pages`)

use std::sync::atomic::{AtomicBool, Ordering};

/// `accel_move_code_to_huge_pages()`: moves the code, once a process (and
/// the processes it forks). Returns the warnings php-src raises
/// (`E_WARNING`, in its words) when that is not possible: the program then
/// runs on as it was loaded.
#[must_use]
pub fn move_code_to_huge_pages() -> Vec<String> {
    static ASKED: AtomicBool = AtomicBool::new(false);
    if ASKED.swap(true, Ordering::Relaxed) {
        return Vec::new();
    }
    imp::move_code().err().unwrap_or_default()
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
mod imp {
    pub(super) fn move_code() -> Result<(), Vec<String>> {
        Err(vec![
            "Zend OPcache: opcache.huge_code_pages has no affect as huge page is not supported"
                .to_owned(),
        ])
    }
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod imp {
    use crate::shm::strerror;
    use libc::{c_int, c_void};
    use std::io;
    use std::ops::Range;
    use std::os::unix::fs::FileExt;

    /// `ZEND_HUGE_PAGE_SIZE`.
    const HUGE_PAGE_SIZE: usize = 2 * 1024 * 1024;

    /// `sizeof(Elf64_Ehdr)`, `sizeof(Elf64_Phdr)`, `sizeof(Elf64_Shdr)`.
    const EHDR_SIZE: usize = 64;
    const PHDR_SIZE: usize = 56;
    const SHDR_SIZE: usize = 64;

    pub(super) fn move_code() -> Result<(), Vec<String>> {
        let not_found =
            "Zend OPcache: opcache.huge_code_pages: program section not found".to_owned();
        let text = match find_program_section() {
            Ok(Some(text)) => text,
            Ok(None) => return Err(vec![not_found]),
            Err(why) => {
                return Err(vec![
                    format!("Zend OPcache: opcache.huge_code_pages: {why}"),
                    not_found,
                ])
            }
        };
        let pages = whole_huge_pages(&text);
        if pages.is_empty() {
            return Ok(());
        }
        remap(&pages).map_err(|why| vec![format!("Zend OPcache huge_code_pages: {why}")])
    }

    /// The whole huge pages inside `section`; empty when it has none.
    fn whole_huge_pages(section: &Range<usize>) -> Range<usize> {
        let start = section
            .start
            .checked_next_multiple_of(HUGE_PAGE_SIZE)
            .unwrap_or(usize::MAX);
        let end = section.end - section.end % HUGE_PAGE_SIZE;
        start..end.max(start)
    }

    /// `strerror(errno) (errno)`, as php-src ends its messages.
    fn reason(what: &str, error: &io::Error) -> String {
        let errno = error.raw_os_error().unwrap_or(0);
        format!("{what} failed: {} ({errno})", strerror(errno))
    }

    /// The executable as the loader placed it.
    struct Program {
        /// What was added to the addresses in the file (0 without PIE).
        base: usize,
        /// Its program headers, byte for byte.
        headers: Vec<u8>,
    }

    /// `accel_dl_iterate_phdr_callback()`: keeps the first object, which is
    /// the executable (`dl_iterate_phdr(3)`), in the `Option<Program>` that
    /// `data` points to.
    unsafe extern "C" fn first_object(
        info: *mut libc::dl_phdr_info,
        _size: libc::size_t,
        data: *mut c_void,
    ) -> c_int {
        // SAFETY: the loader passes a valid description of a loaded object;
        // `data` is what `loaded_program` passed, and nothing else uses it
        // meanwhile.
        let (info, program) = unsafe { (&*info, &mut *data.cast::<Option<Program>>()) };
        let size = usize::from(info.dlpi_phnum) * PHDR_SIZE;
        // SAFETY: `dlpi_phdr` points to the object's `dlpi_phnum` program
        // headers in memory, plain integers without padding that nobody
        // writes to.
        let headers = unsafe { std::slice::from_raw_parts(info.dlpi_phdr.cast::<u8>(), size) };
        *program = usize::try_from(info.dlpi_addr).ok().map(|base| Program {
            base,
            headers: headers.to_vec(),
        });
        1
    }

    fn loaded_program() -> Option<Program> {
        let mut program: Option<Program> = None;
        // SAFETY: the callback has the type the function asks for and does
        // not unwind; `program` outlives the call.
        unsafe { libc::dl_iterate_phdr(Some(first_object), (&raw mut program).cast()) };
        program
    }

    /// `N` bytes of an ELF structure at `at` (in the machine's byte order, as
    /// the program runs on it); zeros past its end.
    fn field<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
        bytes
            .get(at..at + N)
            .and_then(|b| b.try_into().ok())
            .unwrap_or([0; N])
    }

    fn half(bytes: &[u8], at: usize) -> usize {
        usize::from(u16::from_ne_bytes(field(bytes, at)))
    }

    fn word(bytes: &[u8], at: usize) -> u32 {
        u32::from_ne_bytes(field(bytes, at))
    }

    fn xword(bytes: &[u8], at: usize) -> u64 {
        u64::from_ne_bytes(field(bytes, at))
    }

    /// `accel_find_program_section()`: where the section `.text` of the
    /// executable lies in memory. php-src takes the section its own function
    /// is in, which is always `.text`; here that function may be among the
    /// cold ones BOLT leaves behind, so the section is found by its name.
    /// `None` when there is none, or when `/proc/self/exe` is not what runs
    /// (the program was started through `ld.so`); an error in php-src's
    /// words when it cannot be read.
    fn find_program_section() -> Result<Option<Range<usize>>, String> {
        let program = loaded_program().ok_or("executable base address not found")?;
        let file = std::fs::File::open("/proc/self/exe")
            .map_err(|e| reason("fopen(/proc/self/exe)", &e))?;
        let read = |at: u64, size: usize| -> Result<Vec<u8>, String> {
            let mut bytes = vec![0; size];
            file.read_exact_at(&mut bytes, at)
                .map_err(|e| reason("fread()", &e))?;
            Ok(bytes)
        };
        let elf = read(0, EHDR_SIZE)?;
        // `e_phoff`, `e_phentsize`, `e_phnum`: the headers in memory must be
        // those of this file, or its addresses say nothing about them.
        if half(&elf, 54) != PHDR_SIZE
            || half(&elf, 56) * PHDR_SIZE != program.headers.len()
            || read(xword(&elf, 32), program.headers.len())? != program.headers
        {
            return Ok(None);
        }
        // `e_shoff`, `e_shentsize`, `e_shnum`, `e_shstrndx`.
        let count = half(&elf, 60);
        if half(&elf, 58) != SHDR_SIZE || count == 0 {
            return Ok(None);
        }
        let sections = read(xword(&elf, 40), count * SHDR_SIZE)?;
        let Some(names) = sections.chunks_exact(SHDR_SIZE).nth(half(&elf, 62)) else {
            return Ok(None);
        };
        let names = read(
            xword(names, 24),
            usize::try_from(xword(names, 32)).unwrap_or(0),
        )?;
        for section in sections.chunks_exact(SHDR_SIZE) {
            let name = names
                .get(word(section, 0) as usize..)
                .and_then(|n| n.split(|&b| b == 0).next());
            if name == Some(&b".text"[..]) {
                return Ok(in_memory(&program, xword(section, 16), xword(section, 32)));
            }
        }
        Ok(None)
    }

    /// The addresses of `size` bytes at `address` of the file's own
    /// numbering, when one executable segment of `program` holds them all.
    fn in_memory(program: &Program, address: u64, size: u64) -> Option<Range<usize>> {
        let end = address.checked_add(size)?;
        let held = program.headers.chunks_exact(PHDR_SIZE).any(|h| {
            // `p_type`, `p_flags`, `p_vaddr`, `p_memsz`.
            let start = xword(h, 16);
            word(h, 0) == libc::PT_LOAD
                && word(h, 4) & libc::PF_X != 0
                && start <= address
                && end <= start.saturating_add(xword(h, 40))
        });
        if !held {
            return None;
        }
        let start = program.base.checked_add(usize::try_from(address).ok()?)?;
        Some(start..program.base.checked_add(usize::try_from(end).ok()?)?)
    }

    /// Private anonymous memory of this module's own, unmapped on drop.
    struct Mapping {
        start: *mut c_void,
        size: usize,
    }

    impl Mapping {
        /// `size` writable bytes, or the reason why not.
        fn new(size: usize, flags: c_int) -> Result<Mapping, String> {
            // SAFETY: a new private anonymous mapping, placed by the kernel.
            let start = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | flags,
                    -1,
                    0,
                )
            };
            if start == libc::MAP_FAILED {
                return Err(reason("mmap", &io::Error::last_os_error()));
            }
            Ok(Mapping { start, size })
        }

        /// `size` bytes of huge pages the administrator reserved
        /// (`vm.nr_hugepages`).
        fn reserved(size: usize) -> Result<Mapping, String> {
            Mapping::new(size, libc::MAP_HUGETLB | libc::MAP_HUGE_2MB)
        }

        /// `size` bytes the kernel is asked to back with transparent huge
        /// pages, at an address where it can.
        fn transparent(size: usize) -> Result<Mapping, String> {
            let mut mapping = Mapping::new(size + HUGE_PAGE_SIZE, 0)?;
            let before = mapping.start.align_offset(HUGE_PAGE_SIZE);
            mapping.cut_front(before);
            mapping.cut_back(size);
            // SAFETY: advice about memory of our own, which stays as it is.
            if unsafe { libc::madvise(mapping.start, size, libc::MADV_HUGEPAGE) } != 0 {
                return Err(reason("madvise(HUGEPAGE)", &io::Error::last_os_error()));
            }
            Ok(mapping)
        }

        /// Gives back the first `n` bytes, whole small pages.
        fn cut_front(&mut self, n: usize) {
            if n == 0 || n >= self.size {
                return;
            }
            // SAFETY: the pages are ours and nothing points into them.
            unsafe { libc::munmap(self.start, n) };
            // SAFETY: `n` is less than the size of the mapping.
            self.start = unsafe { self.start.byte_add(n) };
            self.size -= n;
        }

        /// Gives back everything after the first `size` bytes, whole small
        /// pages.
        fn cut_back(&mut self, size: usize) {
            if size >= self.size {
                return;
            }
            // SAFETY: the pages are ours and nothing points into them.
            unsafe { libc::munmap(self.start.byte_add(size), self.size - size) };
            self.size = size;
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: the mapping is ours and nothing points into it.
            unsafe { libc::munmap(self.start, self.size) };
        }
    }

    /// `accel_remap_huge_pages()`: puts the code at `code`, whole huge pages
    /// inside one executable segment of this program, on huge pages: on
    /// reserved ones when there are enough, else on transparent ones.
    fn remap(code: &Range<usize>) -> Result<(), String> {
        let size = code.len();
        if Mapping::reserved(size)
            .and_then(|copy| replace(code, copy))
            .is_err()
        {
            replace(code, Mapping::transparent(size)?)?;
        }
        // `zend_mmap_set_name()`: the name in `/proc/self/maps`, where the
        // kernel can give one.
        // SAFETY: names the memory just moved there; the name is a constant
        // string, and nothing else changes.
        unsafe {
            libc::prctl(
                libc::PR_SET_VMA,
                libc::PR_SET_VMA_ANON_NAME,
                code.start,
                size,
                c"zend_huge_code_pages".as_ptr(),
            )
        };
        Ok(())
    }

    /// Copies the code at `code` into `copy`, which is as large, and puts
    /// that in its place.
    fn replace(code: &Range<usize>, copy: Mapping) -> Result<(), String> {
        let at: *mut c_void = std::ptr::with_exposed_provenance_mut(code.start);
        // SAFETY: `code` lies inside one executable segment of this program,
        // which is mapped readable and which nobody writes to; `copy` is
        // writable memory of the same size, just made.
        unsafe { std::ptr::copy_nonoverlapping(at.cast_const(), copy.start, copy.size) };
        // SAFETY: memory of our own, which nobody writes to any more. (On
        // processors that need it, the kernel makes the instruction cache
        // see the new bytes when it makes a page executable.)
        if unsafe { libc::mprotect(copy.start, copy.size, libc::PROT_READ | libc::PROT_EXEC) } != 0
        {
            return Err(reason("mprotect", &io::Error::last_os_error()));
        }
        // SAFETY: replaces the code, among it this very function, by the
        // same bytes at the same addresses, readable and executable as
        // before; so nothing that points there changes its meaning. The
        // kernel does it in one system call: it checks first (a refusal
        // leaves everything as it was), then unmaps the code and moves the
        // copy there while it holds the lock on the address space for
        // writing. This thread is in the kernel meanwhile. Another thread
        // that runs in this code sees the old page, the new one, or none and
        // then faults; the fault waits for that lock and finds the new page.
        let moved = unsafe {
            libc::mremap(
                copy.start,
                copy.size,
                copy.size,
                libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
                at,
            )
        };
        if moved == libc::MAP_FAILED {
            return Err(reason("mremap", &io::Error::last_os_error()));
        }
        // The memory lies at `code` now, for as long as the program runs.
        std::mem::forget(copy);
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const M2: usize = HUGE_PAGE_SIZE;

        #[test]
        fn only_whole_huge_pages_are_taken() {
            assert_eq!(whole_huge_pages(&(M2..3 * M2)), M2..3 * M2);
            assert_eq!(whole_huge_pages(&(M2 + 1..4 * M2 - 1)), 2 * M2..3 * M2);
            assert!(whole_huge_pages(&(M2 + 1..3 * M2 - 1)).is_empty());
            assert!(whole_huge_pages(&(10..20)).is_empty());
        }

        #[test]
        fn a_mapping_for_transparent_pages_is_aligned() {
            let m = Mapping::new(3 * M2, 0).unwrap();
            assert_eq!(m.size, 3 * M2);
            drop(m);
            match Mapping::transparent(2 * M2) {
                Ok(m) => {
                    assert_eq!(m.start.addr() % M2, 0);
                    assert_eq!(m.size, 2 * M2);
                }
                Err(why) => eprintln!("SKIPPED: {why}"),
            }
        }

        #[test]
        fn messages_are_those_of_php_src() {
            assert_eq!(
                reason("mmap", &io::Error::from_raw_os_error(libc::ENOMEM)),
                "mmap failed: Cannot allocate memory (12)"
            );
        }

        #[test]
        fn the_program_section_holds_this_function() {
            let text = find_program_section().unwrap().unwrap();
            let here = only_whole_huge_pages_are_taken as fn() as usize;
            assert!(text.contains(&here), "{here:x} is not in {text:x?}");
        }

        #[test]
        fn a_section_outside_the_executable_segment_is_refused() {
            let program = loaded_program().unwrap();
            assert!(in_memory(&program, u64::MAX - 10, 100).is_none());
            assert!(in_memory(&program, 0, u64::MAX).is_none());
        }
    }
}
