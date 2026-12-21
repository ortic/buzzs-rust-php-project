// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Error propagation inside the extension.
//!
//! `php_error_docref(…, E_ERROR, …)` aborts
//! the current operation; the SOAP error handler of `soap.c` then turns
//! the message into a `SoapFault` (client with exceptions), a fault
//! response (server) or a plain fatal error. [`SoapError::Fatal`] carries
//! such a message up to the entry point that applies those rules;
//! [`SoapError::Runtime`] carries exceptions and other engine errors
//! raised by user code or the host.

use php_runtime::RuntimeError;

/// An aborted operation.
#[derive(Debug, Clone)]
pub enum SoapError {
    /// An `E_ERROR` with its full message (e.g. `"SoapClient::__call(): Encoding: …"`);
    /// the SOAP error handler uses the fault code of the active context.
    Fatal(String),
    /// An `E_ERROR` raised while `SOAP_GLOBAL(error_code)` was set to a
    /// specific code (e.g. `"WSDL"` while loading a service description).
    Coded(&'static str, String),
    /// `soap_server_fault(code, string)`: a fault response written directly
    /// by the server (no output capture), followed by a bailout.
    ServerFault(String, String),
    /// An exception or engine error to propagate unchanged.
    Runtime(RuntimeError),
}

impl From<RuntimeError> for SoapError {
    fn from(e: RuntimeError) -> Self {
        match e {
            RuntimeError::Fatal(m) => SoapError::Fatal(m),
            other => SoapError::Runtime(other),
        }
    }
}

impl std::fmt::Display for SoapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SoapError::Fatal(m) | SoapError::Coded(_, m) => f.write_str(m),
            SoapError::ServerFault(c, m) => write!(f, "[{c}] {m}"),
            SoapError::Runtime(e) => write!(f, "{e:?}"),
        }
    }
}

impl std::error::Error for SoapError {}

/// Result alias.
pub type SoapResult<T> = Result<T, SoapError>;

/// `php_error_docref(NULL, E_ERROR, fmt…)`: a fatal error prefixed with the
/// `SoapClient` or `SoapServer` method that runs.
#[must_use]
pub fn soap_fatal(msg: impl std::fmt::Display) -> SoapError {
    SoapError::Fatal(match crate::globals::active_method() {
        Some(method) => format!("{method}(): {msg}"),
        None => msg.to_string(),
    })
}

/// `soap_error` returning `Err` directly.
#[macro_export]
#[doc(hidden)]
macro_rules! bail {
    ($($arg:tt)*) => {
        return Err($crate::error::soap_fatal(format_args!($($arg)*)))
    };
}

/// `soap_server_fault_en(code, string)`.
#[must_use]
pub fn server_fault(code: &str, msg: &str) -> SoapError {
    SoapError::ServerFault(code.to_owned(), msg.to_owned())
}
