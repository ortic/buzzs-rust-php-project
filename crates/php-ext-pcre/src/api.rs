// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! What `php_pcre.h` exports to other extensions: the request's
//! compiled-pattern cache, the match limits of the `pcre.*` settings and
//! `PCRE_G(error_code)`. ext/fileinfo's libmagic runs its regular
//! expressions through these, so they share `preg_*`'s cache, limits and
//! `preg_last_error()`.

use php_pcre::{MatchConfig, PregError, Regex};
use php_vm::Vm;

use crate::state;

/// `pcre_get_compiled_regex_cache_ex(regex, locale_aware)`, with the
/// warnings left to the caller: the pattern from the request's cache
/// (compiled into it on a miss), or the compile error's message. Either
/// way, the warnings the compilation queued come second. A failed
/// compilation sets `preg_last_error()` (`PHP_PCRE_INTERNAL_ERROR`).
pub fn compiled_regex_cache(
    pattern: &[u8],
    locale_aware: bool,
) -> (Result<Regex, Vec<u8>>, Vec<Vec<u8>>) {
    let locale = if locale_aware && !state::ctype_is_c() {
        state::ctype_locale()
    } else {
        None
    };
    // The cache outlives the request (`pemalloc` in php-src): what a
    // compilation keeps is not part of `memory_get_usage()`.
    let (result, warnings) = state::with(|p| {
        let r = php_memlimit::cached(|| p.compile_with_locale(pattern, locale.as_deref()));
        (r, p.take_warnings())
    });
    match result {
        Ok(re) => (Ok(re), warnings),
        Err(e) => {
            state::set_last_error(e.last_error());
            (Err(e.message()), warnings)
        }
    }
}

/// `php_pcre_mctx()`: the match limits of the current `pcre.*` settings.
#[must_use]
pub fn match_config(vm: &Vm) -> MatchConfig {
    state::sync_config(vm)
}

/// `PCRE_G(error_code) = error`, the value `preg_last_error()` returns.
pub fn set_last_error(error: PregError) {
    state::set_last_error(error);
}
