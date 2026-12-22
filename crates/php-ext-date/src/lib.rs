// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `ext/date` for the FerricPHP VM: binds the `php-date` timelib port through
//! the `php_vm::ext` extension API.
//!
//! * [`functions`] — `date()`, `strtotime()`, `mktime()`, `date_parse()`,
//!   `strftime()`, the timezone listings and the sun functions.
//! * [`datetime`] — `DateTimeInterface`, `DateTime`, `DateTimeImmutable` and
//!   the procedural `date_*()` aliases.
//! * [`timezone`] — `DateTimeZone` and `timezone_*()`.
//! * [`interval`] — `DateInterval` with its property handlers.
//! * [`period`] — `DatePeriod`, its overloaded constructor and iteration.
//! * [`duration`] — `Time\Duration` (PHP 8.6).
//!
//! Native state lives in the objects (see [`objects`]); the per-request
//! globals (`DATEG(timezone)`, `DATEG(last_errors)`) in [`common`].

// Native handlers and object hooks have signatures fixed by the VM (they
// return `VmResult` even when they cannot fail), and the code keeps
// timelib's one-letter field names (y, m, d, h, i, s).
#![allow(clippy::unnecessary_wraps, clippy::many_single_char_names)]

mod common;
mod datetime;
mod direct;
mod duration;
mod functions;
mod interval;
mod objects;
mod period;
mod timezone;

use php_date::api;
use php_runtime::Value;
use php_support::ini::{Access, IniDirective, ModifyHandler};
use php_vm::ext::{ClassBuilder, Extension, InfoItem, ModuleBuilder, VmResult};
use php_vm::Vm;

/// The `date` extension.
#[derive(Debug, Clone, Copy, Default)]
pub struct Date;

/// What `IntlCalendar::fromDateTime()` reads from a `DateTimeInterface`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateParts {
    /// `getTimestamp()`.
    pub timestamp: i64,
    /// The microsecond part (`format('u')`).
    pub microseconds: i64,
    /// `getTimezone()->getName()`, or `None` when the time has no zone.
    pub zone_name: Option<String>,
}

/// Whether `o` is an instance of a built-in class itself (so none of its
/// methods can have been overridden by user code).
fn is_builtin_object(o: &php_runtime::Obj) -> bool {
    php_vm::object::class_of(o).flags & php_vm::class::cflags::INTERNAL != 0
}

/// The timestamp, microseconds and zone name of an initialised built-in
/// `DateTime`/`DateTimeImmutable`, read natively; `None` for anything else
/// (user subclasses, uninitialised objects), where the caller must go
/// through the PHP-level methods.
#[must_use]
pub fn date_parts(o: &php_runtime::Obj) -> Option<DateParts> {
    if !is_builtin_object(o) {
        return None;
    }
    stored_date_parts(o)
}

/// What an initialised `DateTimeInterface` object holds, also when user code
/// overrides its methods; `None` when it is not initialised.
#[must_use]
pub fn stored_date_parts(o: &php_runtime::Obj) -> Option<DateParts> {
    php_vm::object::internal::<objects::DateObj, _>(o, |d| {
        let t = d.time.as_mut()?;
        let timestamp = api::timestamp(t);
        Some(DateParts {
            timestamp,
            microseconds: t.us,
            zone_name: api::timezone_of(t).map(|z| z.name()),
        })
    })
    .flatten()
}

/// `getName()` of an initialised built-in `DateTimeZone`; `None` for
/// anything else (see [`date_parts`]).
#[must_use]
pub fn timezone_name(o: &php_runtime::Obj) -> Option<String> {
    if !is_builtin_object(o) {
        return None;
    }
    php_vm::object::internal::<objects::TzObj, _>(o, |s| s.tz.as_ref().map(|z| z.name())).flatten()
}

/// The exception hierarchy added in PHP 8.3 (`parent`, `class`).
const EXCEPTIONS: [(&str, &str); 9] = [
    ("Error", "DateError"),
    ("DateError", "DateObjectError"),
    ("DateError", "DateRangeError"),
    ("Exception", "DateException"),
    ("DateException", "DateInvalidTimeZoneException"),
    ("DateException", "DateInvalidOperationException"),
    ("DateException", "DateMalformedStringException"),
    ("DateException", "DateMalformedIntervalStringException"),
    ("DateException", "DateMalformedPeriodStringException"),
];

/// The local UTC offset (seconds east of UTC) and DST flag at `ts`
/// (`date('Z I')`'s answer, without the call: the hook
/// [`php_vm::ext::set_localtime_offset_hook`] installs).
fn localtime_offset(vm: &mut Vm, ts: i64) -> Option<(i64, bool)> {
    let tz = common::default_tz(vm).ok()?;
    let info = tz.time_zone_info(ts);
    Some((i64::from(info.offset), info.is_dst))
}

/// The current `date.timezone` if it is a valid identifier
/// (`DATEG(default_timezone)`), else `UTC`.
fn valid_ini_timezone(vm: &Vm) -> String {
    vm.ini_string("date.timezone")
        .map(|v| String::from_utf8_lossy(&v).into_owned())
        .filter(|s| php_date::tz::is_valid_id(s))
        .unwrap_or_else(|| "UTC".to_string())
}

/// `OnUpdate_date_timezone`: rejects unknown identifiers with a warning.
fn on_update_timezone(vm: &mut Vm, v: &[u8]) -> VmResult<bool> {
    let name = String::from_utf8_lossy(v).into_owned();
    if php_date::tz::is_valid_id(&name) {
        return Ok(true);
    }
    let cur = valid_ini_timezone(vm);
    vm.php_warning(&format!(
        "Invalid date.timezone value '{name}', using '{cur}' instead"
    ))?;
    Ok(false)
}

/// The same check for the startup value (`-d`/php.ini). A value
/// `OnUpdate_date_timezone` rejects at startup is not stored: the
/// directive keeps its default, "UTC" (`zend_register_ini_entries()`
/// falls back to the default value; php8.5 -d date.timezone=Nope/Zone
/// reads back "UTC").
fn check_startup_timezone(vm: &mut Vm) {
    let Some(v) = vm.ini_string("date.timezone") else {
        return;
    };
    let name = String::from_utf8_lossy(&v).into_owned();
    if !php_date::tz::is_valid_id(&name) {
        let _ = vm.raise(
            common::E_WARNING,
            &format!("PHP Startup: Invalid date.timezone value '{name}', using 'UTC' instead"),
        );
        vm.ini.reset_to_default("date.timezone");
    }
}

/// `PHP_MINFO_FUNCTION(date)`.
fn module_info(vm: &mut Vm) -> Vec<InfoItem> {
    let row = |a: &str, b: &str| InfoItem::Row(vec![a.to_string(), b.to_string()]);
    vec![
        InfoItem::TableStart,
        row("date/time support", "enabled"),
        row("timelib version", "2026.02"),
        row(
            "\"Olson\" Timezone Database Version",
            php_date::tz::version(),
        ),
        row("Timezone Database", "internal"),
        row("Default timezone", &common::default_tz_name(vm)),
        InfoItem::TableEnd,
        InfoItem::IniEntries,
    ]
}

impl Extension for Date {
    fn name(&self) -> &'static str {
        "date"
    }

    fn register(&self, m: &mut ModuleBuilder<'_>) {
        m.quick_methods(datetime::quick_method);
        // `time()` is a VM builtin too; Reflection names ext/date.
        m.own_functions(&["time"]);
        for (name, default) in [
            ("date.default_latitude", "31.7667"),
            ("date.default_longitude", "35.2333"),
            ("date.sunset_zenith", "90.833333"),
            ("date.sunrise_zenith", "90.833333"),
        ] {
            // PHP_INI_ENTRY(..., NULL) in ext/date/php_date.c.
            m.ini(
                IniDirective::new(
                    name,
                    Some(default),
                    Access::ALL,
                    ModifyHandler::None,
                    "date",
                )
                .without_on_modify(),
            );
        }
        for (name, v) in [
            ("SUNFUNCS_RET_TIMESTAMP", api::SUNFUNCS_RET_TIMESTAMP),
            ("SUNFUNCS_RET_STRING", api::SUNFUNCS_RET_STRING),
            ("SUNFUNCS_RET_DOUBLE", api::SUNFUNCS_RET_DOUBLE),
        ] {
            m.constant_deprecated(
                name,
                Value::Int(v),
                "8.4",
                "as date_sunrise() and date_sunset() were deprecated in 8.1",
            );
        }

        {
            let vm = m.vm();
            for (parent, name) in EXCEPTIONS {
                ClassBuilder::new(name).extends(vm, parent).register(vm);
            }
        }

        datetime::register(m);
        timezone::register(m);
        interval::register(m);
        period::register(m);
        duration::register(m);
        objects::cache_classes(m.vm());

        // `gettimeofday()`'s (and the log formats') direct ask: the
        // local offset and DST flag, without a framed `date('Z I')`.
        php_vm::ext::set_localtime_offset_hook(localtime_offset);
        // The procedural functions of the date objects, called without a
        // frame (`direct::call`).
        php_vm::ext::set_date_in_place_hook(direct::call);

        functions::register(m);
        datetime::register_functions(m);

        m.ini_on_modify("date.timezone", on_update_timezone);
        m.on_request_startup(check_startup_timezone);
        m.info(module_info);

        m.on_request_shutdown(|_| {
            common::reset_request_state();
            duration::reset_cache();
            timezone::reset_cache();
            php_date::tz::clear_cache();
        });
    }
}
