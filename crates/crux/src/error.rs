//! ECMAScript error types (spec ch. 17, 20).

use std::fmt;
use std::ops::{Deref, DerefMut};

use crate::span::Span;

/// The error constructors a `JsError` builds its thrown value from: the six
/// ECMAScript native error types (spec ch. 17, 20) and the base `Error` they all
/// derive from, which is the one V8's termination exception is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Error,
    EvalError,
    RangeError,
    ReferenceError,
    SyntaxError,
    TypeError,
    UriError,
}

/// An ECMAScript error before it is wrapped in a spec `Error` object.
///
/// A single-pointer handle to a [`JsErrorInner`]: errors cross the Rust
/// `Result` frames on the interpreter's per-step paths, so keeping the handle
/// one word lets `Result<_, JsError>` stay register-sized instead of paying an
/// sret round-trip on every fallible step. Field access goes through `Deref` /
/// `DerefMut`.
pub struct JsError(Box<JsErrorInner>);

/// The payload behind a [`JsError`]'s handle.
#[derive(Debug, PartialEq)]
pub struct JsErrorInner {
    pub kind: ErrorKind,
    pub message: String,
    /// The thrown language value, when the error came from a user `throw`
    /// (promise rejections and `try`/`catch` of async throws need it).
    ///
    /// While this error (or any clone) is alive the value is registered as a
    /// precise root: it crosses Rust `Result` frames that allocate, so a
    /// precise-root collection would otherwise recycle it before the host reads
    /// it. See [`crate::heap::root_throw_value`].
    pub value: Option<crate::value::Value>,
    /// The source span the error refers to, when known.
    pub span: Option<Span>,
}

impl Deref for JsError {
    type Target = JsErrorInner;

    fn deref(&self) -> &JsErrorInner {
        &self.0
    }
}

impl DerefMut for JsError {
    fn deref_mut(&mut self) -> &mut JsErrorInner {
        &mut self.0
    }
}

impl Clone for JsError {
    fn clone(&self) -> Self {
        if let Some(value) = &self.value {
            crate::heap::root_throw_value(*value);
        }
        Self(Box::new(JsErrorInner {
            kind: self.kind,
            message: self.message.clone(),
            value: self.value,
            span: self.span,
        }))
    }
}

impl Drop for JsError {
    fn drop(&mut self) {
        if let Some(value) = &self.value {
            crate::heap::unroot_throw_value(*value);
        }
    }
}

impl PartialEq for JsError {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl fmt::Debug for JsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JsError")
            .field("kind", &self.kind)
            .field("message", &self.message)
            .field("value", &self.value)
            .field("span", &self.span)
            .finish()
    }
}

impl JsError {
    pub fn new(kind: ErrorKind, message: String) -> Self {
        Self(Box::new(JsErrorInner {
            kind,
            message,
            value: None,
            span: None,
        }))
    }

    /// Attach the thrown language value (a user `throw` crossing a Rust
    /// boundary).
    pub fn with_value(mut self, value: crate::value::Value) -> Self {
        if let Some(previous) = self.value {
            crate::heap::unroot_throw_value(previous);
        }
        crate::heap::root_throw_value(value);
        self.value = Some(value);
        self
    }

    pub fn with_span(mut self, span: Span) -> Self {
        self.span = Some(span);
        self
    }
}

impl fmt::Display for JsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for JsError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_error_displays_kind_and_message() {
        let err = JsError::new(ErrorKind::TypeError, "boom".into());
        assert_eq!(err.to_string(), "TypeError: boom");
    }

    #[test]
    fn js_error_stays_one_pointer_wide() {
        assert_eq!(std::mem::size_of::<JsError>(), 8);
    }

    #[test]
    fn js_error_is_a_std_error() {
        let err = JsError::new(ErrorKind::SyntaxError, "oops".into());
        let boxed: Box<dyn std::error::Error> = Box::new(err.clone());
        assert_eq!(boxed.to_string(), "SyntaxError: oops");
    }

    #[test]
    fn js_error_carries_optional_span() {
        let span = Span::new(10, 20);
        let err = JsError::new(ErrorKind::SyntaxError, "oops".into()).with_span(span);
        assert_eq!(err.span, Some(span));
        assert_eq!(JsError::new(ErrorKind::SyntaxError, "x".into()).span, None);
    }

    #[test]
    fn error_kind_covers_the_base_error_and_all_native_errors() {
        let kinds = [
            ErrorKind::Error,
            ErrorKind::EvalError,
            ErrorKind::RangeError,
            ErrorKind::ReferenceError,
            ErrorKind::SyntaxError,
            ErrorKind::TypeError,
            ErrorKind::UriError,
        ];
        assert_eq!(kinds.len(), 7);
    }
}
