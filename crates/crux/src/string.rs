//! JavaScript strings: UTF-16 code-unit sequences (spec 6.1.4) and the string
//! interner backing `AtomId`.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::fmt;
use std::hash::BuildHasherDefault;
use std::sync::{Arc, Mutex, OnceLock};

use crate::handle::Handle;
use crate::heap::{FxHasher, GcAny, Trace};

/// A JavaScript string: a sequence of UTF-16 code units (spec 6.1.4).
///
/// A string is either a single contiguous buffer or a rope — a binary tree of
/// concatenation nodes. `concat` appends in O(1) once the accumulated string
/// is large enough that repeated copying would dominate, and the contiguous
/// form is materialized lazily on first access (and cached, since strings are
/// immutable). `len` is O(1) for both forms.
///
/// The rope node IS the box the value points at (`Handle<JsString>`), so an
/// append is a single allocation; the children are the operands' own handles
/// (Rc bumps, no copies). That makes ropes `!Send`, which is fine: the one
/// `Send` consumer — the well-known-symbol table — keeps its symbols
/// thread-locally instead. Flat buffers are `Arc`-shared, so flat clones are
/// O(1). The final drop is amortized: a leaf-leaning chain's boxes are
/// reclaimed one at a time by the collector, never recursively. (A
/// left-leaning append chain is walked iteratively, both when flattening and
/// when dropping.)
/// The JIT's inline `charCodeAt` read (`crates/jit/src/char_code_at.rs`) reads
/// a `Leaf` string's code units straight from the box, so the `JsString`
/// layout is frozen by the `#[repr(C, u8)]` below: a `u8` discriminant at
/// offset 0, the variant payload at [`JsString::PAYLOAD_OFFSET`]. The `Flat`
/// payload is [`FlatString`] whose first two fields are the units pointer and
/// length; `Small`'s `len`/`units` follow at
/// [`JsString::SMALL_LEN_OFFSET`]/[`JsString::SMALL_UNITS_OFFSET`].
/// `jit_layout_contract` in the tests checks every offset and tag against the
/// compiler's actual layout.
#[repr(C, u8)]
pub enum JsString {
    Flat(FlatString) = 0,
    /// Cut 67: a string of at most [`SMALL_STRING_CAP`] code units stored
    /// INLINE in the box — one arena allocation instead of the Vec + Arc +
    /// box the `Flat` path pays for tiny strings (the concat and literal
    /// paths allocate them constantly). `as_slice` borrows the box, which is
    /// stable (the arena never moves boxes), so the slice is valid while the
    /// owning handle is alive. Clones copy the (≤ 32B) units rather than
    /// sharing an Arc.
    Small {
        len: u8,
        units: [u16; SMALL_STRING_CAP],
    } = 1,
    /// Lean append-node for `s += char` patterns. Each node stores a left
    /// and right pointer — like V8's ConsString — but no buffer. This
    /// makes each append a single Gc allocation carrying no copied content.
    /// The accumulated string is materialized lazily on first `as_slice()`
    /// access via iterative traversal of the ConsString chain.
    ConsString {
        left: Handle<JsString>,
        right: Handle<JsString>,
        len: usize,
        flat: OnceCell<Arc<[u16]>>,
    } = 2,
    /// Full binary rope for non-trivial concatenations (both sides large, or
    /// when `ConsString` isn't the better fit): a balanced tree over two
    /// operand handles, so neither side dominates the flatten walk.
    Rope {
        left: Option<Handle<JsString>>,
        right: Option<Handle<JsString>>,
        len: usize,
        /// The materialized contiguous form, computed on first access; immutable
        /// once set (strings are immutable), which is what makes `as_slice`
        /// return a stable reference. (Rope clones get a fresh cache — a rope
        /// flattened through two handles flattens twice.)
        flat: OnceCell<Arc<[u16]>>,
    } = 3,
    /// An O(1) substring view (V8's SlicedString): the code units of `parent`
    /// at `[offset, offset + len)`. `substring`/`slice` return this instead of
    /// copying when the range is large, so a slice whose content is only
    /// measured (`slice(...).length`) or identity-compared never materializes
    /// the parent. `len` is O(1); the first content access (`as_slice`)
    /// materializes the parent once (Arc clone for a `Flat`, else a flatten)
    /// and windows it — no per-node copy of the range.
    Sliced {
        parent: Handle<JsString>,
        offset: usize,
        len: usize,
        flat: OnceCell<Arc<[u16]>>,
    } = 4,
}

/// A `Flat` string's payload: the shared buffer plus the `(ptr, len)` pair the
/// JIT reads inline. `#[repr(C)]` and the deterministic field order are part
/// of the layout contract (`JsString::FLAT_PTR_OFFSET`,
/// `JsString::FLAT_LEN_OFFSET`): `ptr`/`len` mirror `buffer` at construction,
/// and the buffer is immutable, so they stay exact for the box's lifetime.
/// Clones share the buffer and copy the two words.
#[repr(C)]
pub struct FlatString {
    ptr: *const u16,
    len: usize,
    buffer: Arc<[u16]>,
}

impl FlatString {
    fn new(buffer: Arc<[u16]>) -> Self {
        Self {
            ptr: buffer.as_ptr(),
            len: buffer.len(),
            buffer,
        }
    }

    /// The shared backing buffer (an `Arc` bump).
    fn shared(&self) -> Arc<[u16]> {
        self.buffer.clone()
    }
}

impl std::ops::Deref for FlatString {
    type Target = [u16];

    fn deref(&self) -> &[u16] {
        // SAFETY: `ptr`/`len` are set from `buffer` at construction, the
        // `buffer` field keeps the allocation alive, and its content is
        // immutable.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl AsRef<[u16]> for FlatString {
    fn as_ref(&self) -> &[u16] {
        self
    }
}

impl Clone for FlatString {
    fn clone(&self) -> Self {
        Self {
            ptr: self.ptr,
            len: self.len,
            buffer: self.buffer.clone(),
        }
    }
}

impl From<Vec<u16>> for FlatString {
    fn from(units: Vec<u16>) -> Self {
        Self::new(units.into())
    }
}

impl From<&[u16]> for FlatString {
    fn from(units: &[u16]) -> Self {
        Self::new(units.into())
    }
}

impl From<Arc<[u16]>> for FlatString {
    fn from(units: Arc<[u16]>) -> Self {
        Self::new(units)
    }
}

impl JsString {
    /// Discriminant of the `Flat` variant (frozen for the JIT's inline read).
    pub const TAG_FLAT: u8 = 0;
    /// Discriminant of the `Small` variant (frozen for the JIT's inline read).
    pub const TAG_SMALL: u8 = 1;
    /// Offset of the `u8` discriminant from the `JsString` start.
    pub const TAG_OFFSET: usize = 0;
    /// Offset of the variant payload from the `JsString` start.
    pub const PAYLOAD_OFFSET: usize = 8;
    /// Offset of the `FlatString` units pointer from the `JsString` start.
    pub const FLAT_PTR_OFFSET: usize = Self::PAYLOAD_OFFSET;
    /// Offset of the `FlatString` length from the `JsString` start.
    pub const FLAT_LEN_OFFSET: usize = Self::PAYLOAD_OFFSET + 8;
    /// Offset of `Small`'s `len: u8` from the `JsString` start.
    pub const SMALL_LEN_OFFSET: usize = Self::PAYLOAD_OFFSET;
    /// Offset of `Small`'s `units` array from the `JsString` start.
    pub const SMALL_UNITS_OFFSET: usize = Self::PAYLOAD_OFFSET + 2;
}

/// A flattened-node worklist element: either a JsString node to process.
enum FlattenLeaf<'a> {
    String(&'a JsString),
}

/// The flatten cache of a rope node, if `s` is one.
fn rope_cache(s: &JsString) -> Option<&OnceCell<Arc<[u16]>>> {
    match s {
        JsString::ConsString { flat, .. }
        | JsString::Rope { flat, .. }
        | JsString::Sliced { flat, .. } => Some(flat),
        _ => None,
    }
}

/// Concatenations whose total length is at or below this stay flat: the rope
/// machinery (a node allocation plus a later flatten) only pays off once the
/// string is large enough that repeated copies would dominate.
const CONCAT_FLAT_THRESHOLD: usize = 16;

/// The inline-buffer capacity of the [`JsString::Small`] variant — the same
/// 16 units as `CONCAT_FLAT_THRESHOLD`, so every flat concat result and every
/// small literal fits the single-allocation form.
pub const SMALL_STRING_CAP: usize = 16;

/// The maximum length, in UTF-16 code units, of a string the builders will
/// produce. The spec permits up to 2^53-1 code units (6.1.4), but no
/// implementation allocates that; a result past this throws `RangeError` (as
/// V8 and SpiderMonkey do) instead of letting a `Vec` grow until the
/// allocation fails — an allocation failure aborts the process and cannot be
/// caught by script. 1 GiB-1 is SpiderMonkey's `JSString::MAX_LENGTH`.
pub const MAX_STRING_LENGTH: usize = (1 << 30) - 1;

/// The `RangeError` for a string result past [`MAX_STRING_LENGTH`] (V8's
/// message).
pub fn invalid_string_length() -> crate::JsError {
    crate::JsError::new(crate::ErrorKind::RangeError, "Invalid string length".into())
}

/// Append `addition` to a code-unit builder, failing with
/// [`invalid_string_length`] if the result would exceed
/// [`MAX_STRING_LENGTH`]. Every builder that assembles a string from a
/// caller-unbounded number of pieces (replace/join/repeat/pad) must use this:
/// a `Vec<u16>` grown past available memory aborts the process rather than
/// raising a catchable error. `try_reserve` maps an allocator refusal below
/// the cap into the same `RangeError`.
pub fn append_units(buffer: &mut Vec<u16>, addition: &[u16]) -> Result<(), crate::JsError> {
    match buffer.len().checked_add(addition.len()) {
        Some(total) if total <= MAX_STRING_LENGTH => {}
        _ => return Err(invalid_string_length()),
    }
    buffer
        .try_reserve(addition.len())
        .map_err(|_| invalid_string_length())?;
    buffer.extend_from_slice(addition);
    Ok(())
}

impl Trace for JsString {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            JsString::Flat(_) => {}
            JsString::Small { .. } => {}
            JsString::ConsString { left, right, .. } => {
                left.trace(visit);
                right.trace(visit);
            }
            JsString::Rope { left, right, .. } => {
                if let Some(l) = left {
                    l.trace(visit);
                }
                if let Some(r) = right {
                    r.trace(visit);
                }
            }
            JsString::Sliced { parent, .. } => {
                parent.trace(visit);
            }
        }
    }

    fn heap_size(&self) -> usize {
        // `Flat` owns its units (an `Arc<[u16]>` outside the arena); a rope's
        // cached flatten buffer is the same. A shared buffer is counted per
        // owner, which can over-report but never under-reports.
        match self {
            JsString::Flat(units) => units.len() * std::mem::size_of::<u16>(),
            JsString::Small { .. } => 0,
            JsString::ConsString { flat, .. } | JsString::Rope { flat, .. } => flat
                .get()
                .map_or(0, |units| units.len() * std::mem::size_of::<u16>()),
            // A `Sliced` over a `Flat` parent shares the parent's buffer (the
            // parent box reports it), so it owns no extra bytes; over any other
            // parent the cache is a copy of just the window.
            JsString::Sliced { parent, flat, .. } => match &**parent {
                JsString::Flat(_) => 0,
                _ => flat
                    .get()
                    .map_or(0, |units| units.len() * std::mem::size_of::<u16>()),
            },
        }
    }
}

impl JsString {
    /// `left ++ right` where `right` is a short spelling already in a
    /// caller-owned stack buffer (a number's or a keyword's units). Building
    /// the result directly is one allocation instead of boxing the spelling
    /// and then the concat, which is what `"..." + n` pays otherwise. Same
    /// shape as [`Self::concat`]: inline `Small` when the result fits, else a
    /// flat `Flat`.
    pub fn concat_units(left: &Handle<JsString>, right: &[u16]) -> Handle<JsString> {
        if right.is_empty() {
            return *left;
        }
        let l = left.as_slice();
        let len = l.len() + right.len();
        if len <= CONCAT_FLAT_THRESHOLD {
            let mut buf = [0u16; SMALL_STRING_CAP];
            buf[..l.len()].copy_from_slice(l);
            buf[l.len()..len].copy_from_slice(right);
            return Handle::new(JsString::Small {
                len: len as u8,
                units: buf,
            });
        }
        let mut units = Vec::with_capacity(len);
        units.extend_from_slice(l);
        units.extend_from_slice(right);
        Handle::new(JsString::Flat(units.into()))
    }

    /// `left ++ right` for a short spelling on the LEFT (`n + "..."`).
    pub fn concat_units_left(left: &[u16], right: &Handle<JsString>) -> Handle<JsString> {
        if left.is_empty() {
            return *right;
        }
        let r = right.as_slice();
        let len = left.len() + r.len();
        if len <= CONCAT_FLAT_THRESHOLD {
            let mut buf = [0u16; SMALL_STRING_CAP];
            buf[..left.len()].copy_from_slice(left);
            buf[left.len()..len].copy_from_slice(r);
            return Handle::new(JsString::Small {
                len: len as u8,
                units: buf,
            });
        }
        let mut units = Vec::with_capacity(len);
        units.extend_from_slice(left);
        units.extend_from_slice(r);
        Handle::new(JsString::Flat(units.into()))
    }

    pub fn from_utf16(units: &[u16]) -> Self {
        // Cut 67: a small input's units live inline in the box — one
        // allocation instead of the Arc's own. Larger inputs keep the
        // Arc-backed flat (shared across clones).
        if units.len() <= SMALL_STRING_CAP {
            let mut buf = [0u16; SMALL_STRING_CAP];
            buf[..units.len()].copy_from_slice(units);
            return JsString::Small {
                len: units.len() as u8,
                units: buf,
            };
        }
        JsString::Flat(units.into())
    }

    /// Like [`Self::from_utf16`], but takes ownership of a builder's code-unit
    /// buffer. A result that fits the inline form copies into the box; a longer
    /// result becomes one `Flat` `Arc` without re-copying through a borrowed
    /// slice first.
    pub fn from_utf16_vec(units: Vec<u16>) -> Self {
        if units.len() <= SMALL_STRING_CAP {
            let mut buf = [0u16; SMALL_STRING_CAP];
            buf[..units.len()].copy_from_slice(&units);
            return JsString::Small {
                len: units.len() as u8,
                units: buf,
            };
        }
        JsString::Flat(units.into())
    }

    /// A string over units the caller already holds as an `Arc<[u16]>`.
    ///
    /// The `Flat` form is exactly that `Arc`, so a large text is *shared* rather
    /// than copied — which is what lets an AST that stores literal text as
    /// `Arc<[u16]>` hand it to the GC heap without duplicating it. A text short
    /// enough for the inline form still copies, because that form is cheaper than
    /// the `Arc` it would otherwise share.
    pub fn from_arc(units: Arc<[u16]>) -> Self {
        if units.len() <= SMALL_STRING_CAP {
            return Self::from_utf16(&units);
        }
        JsString::Flat(units.into())
    }

    pub fn from_utf8(text: &str) -> Self {
        // Cut 67's Small form exists so tiny strings avoid a heap buffer, but
        // this constructor still built a `Vec<u16>` FIRST (a malloc/free per
        // call) even when the result fit the 16-unit inline form — the tail of
        // every number->string coercion (`String(i)`, `i + ""`, template
        // substitution), measured ~60ns of per-call allocation above the
        // equivalent slice path. Encode into the inline buffer directly;
        // only an input longer than the Small cap falls back to the Vec
        // (whose buffer the `Flat` path adopts, `Arc::from(Vec)` moves it).
        let mut buf = [0u16; SMALL_STRING_CAP];
        let mut len = 0usize;
        for unit in text.encode_utf16() {
            if len >= SMALL_STRING_CAP {
                let units: Vec<u16> = text.encode_utf16().collect();
                return JsString::Flat(units.into());
            }
            buf[len] = unit;
            len += 1;
        }
        JsString::Small {
            len: len as u8,
            units: buf,
        }
    }

    /// Concatenate without copying when the result is large enough: a rope
    /// node that IS the result box — one allocation per append. Small results
    /// (and empty operands) stay flat or reuse an operand. The operands' own
    /// boxes become the node's children (refcount bumps, no copies).
    ///
    /// For `s += 'x'` loops: Flat appends stay Flat up to CONCAT_FLAT_THRESHOLD.
    /// Beyond that, a lean ConsString node is created — just a left pointer
    /// and total length, no buffer/Vec/Arc. The accumulated string is
    /// materialized lazily on first `as_slice()` access.
    pub fn concat(left: &Handle<JsString>, right: &Handle<JsString>) -> Handle<JsString> {
        if right.is_empty() {
            return *left;
        }
        if left.is_empty() {
            return *right;
        }
        let len = left.len() + right.len();
        if len <= CONCAT_FLAT_THRESHOLD {
            // Cut 67: the result fits the inline buffer — copy both operand
            // slices into one `Small` box (a single allocation; the previous
            // `Flat` path paid a Vec + an Arc + the box for tiny strings).
            let mut buf = [0u16; SMALL_STRING_CAP];
            let l = left.as_slice();
            buf[..l.len()].copy_from_slice(l);
            let r = right.as_slice();
            buf[l.len()..len].copy_from_slice(r);
            return Handle::new(JsString::Small {
                len: len as u8,
                units: buf,
            });
        }
        // Both leaf (Flat or Small) → merge into Flat (17-128 units), or a
        // balanced Rope for two large Flats (Small operands cannot reach
        // len > 128). The in-place Rope construction writes straight into
        // the arena slot, skipping the stack-temp copy `Gc::new` pays for a
        // large enum.
        if left.is_leaf() && right.is_leaf() {
            if len <= 128 {
                let mut units = Vec::with_capacity(len);
                units.extend_from_slice(left.as_slice());
                units.extend_from_slice(right.as_slice());
                return Handle::new(JsString::Flat(units.into()));
            }
            return Handle::new_in_place(|ptr: *mut JsString| {
                // SAFETY: `new_in_place` hands back the fresh slot; this
                // closure writes every field before returning.
                unsafe {
                    ptr.write(JsString::Rope {
                        left: Some(*left),
                        right: Some(*right),
                        len,
                        flat: OnceCell::new(),
                    });
                }
            });
        }
        // Default: create a lean ConsString append-node (like V8).
        // Each append = one Gc allocation, written in place. No buffer, no
        // Arc, no Vec clone.
        Handle::new_in_place(|ptr: *mut JsString| {
            // SAFETY: `new_in_place` hands back the fresh slot; this
            // closure writes every field before returning.
            unsafe {
                ptr.write(JsString::ConsString {
                    left: *left,
                    right: *right,
                    len,
                    flat: OnceCell::new(),
                });
            }
        })
    }

    /// An O(1) substring view over `parent`'s code units at `[from, to)`
    /// (V8's SlicedString), so `slice`/`substring` don't copy the range.
    /// The result is a [`JsString::Sliced`] node holding the parent handle;
    /// `len` and `as_slice` serve from the parent, and the parent is only
    /// materialized on a content read (never for `len`/equality of lengths).
    /// A content read over a `Flat` parent shares its buffer (the window is an
    /// index); over any other parent it copies only the window, never the whole
    /// parent — a large rope sliced N times must not cost N parent buffers.
    /// Windows of at most [`SMALL_STRING_CAP`] units stay eager inline copies:
    /// a view that small would pay a node allocation plus a later parent
    /// materialization to serve content an inline copy already covers. `to`
    /// must be within `parent.len()`.
    pub fn slice_view(parent: &Handle<JsString>, from: usize, to: usize) -> Handle<JsString> {
        debug_assert!(to <= parent.len() && from <= to);
        if to - from <= SMALL_STRING_CAP {
            return Handle::new(JsString::from_utf16(&parent.as_slice()[from..to]));
        }
        Handle::new_in_place(|ptr: *mut JsString| {
            // SAFETY: `new_in_place` hands back the fresh slot; this
            // closure writes every field before returning.
            unsafe {
                ptr.write(JsString::Sliced {
                    parent: *parent,
                    offset: from,
                    len: to - from,
                    flat: OnceCell::new(),
                });
            }
        })
    }

    /// Whether the string is a leaf (`Flat` or `Small`): `as_slice` returns
    /// the units directly with no flatten cost.
    fn is_leaf(&self) -> bool {
        matches!(self, JsString::Flat(_) | JsString::Small { .. })
    }

    /// The number of code units (spec 6.1.4.1 StringLength).
    pub fn len(&self) -> usize {
        match self {
            JsString::Flat(units) => units.len(),
            JsString::Small { len, .. } => *len as usize,
            JsString::ConsString { len, .. }
            | JsString::Rope { len, .. }
            | JsString::Sliced { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn as_slice(&self) -> &[u16] {
        match self {
            JsString::Flat(units) => units,
            JsString::Small { len, units } => &units[..*len as usize],
            JsString::ConsString { flat, .. } | JsString::Rope { flat, .. } => {
                flat.get_or_init(|| self.flatten()).as_ref()
            }
            // A window is cached as either the whole parent buffer (a `Flat`
            // parent's `Arc`, shared, so the window is just an index — no
            // bytes) or the copied window itself (any other parent). It must
            // never cache the whole non-Flat parent: a large rope sliced into N
            // windows would copy the whole parent N times — Octane `typescript`
            // sliced a ~2.4 MB rope ~12 000 times and held ~30 GB that way.
            JsString::Sliced {
                parent,
                offset,
                len,
                flat,
            } => {
                let arc = flat.get_or_init(|| match &**parent {
                    JsString::Flat(units) => units.shared(),
                    other => Arc::from(&other.as_slice()[*offset..*offset + *len]),
                });
                match &**parent {
                    JsString::Flat(_) => &arc[*offset..*offset + *len],
                    _ => &arc[..],
                }
            }
        }
    }

    pub fn code_unit(&self, index: usize) -> Option<u16> {
        self.as_slice().get(index).copied()
    }

    /// An owned copy of `handle`'s string. Leaves clone O(1) (Arc bump /
    /// inline copy); a rope's owned copy shares the box's children, and the
    /// box's flatten cache is materialized HERE and seeded into the copy —
    /// the value `to_string` hands a string builtin for a rope `this` would
    /// otherwise re-flatten the rope on every use (each owned clone carries a
    /// fresh cache). Content is immutable, so seeding the copy with the box's
    /// buffer is exact, and the box flattens only once for its lifetime.
    pub fn owned_of(handle: &Handle<JsString>) -> JsString {
        match &**handle {
            JsString::Flat(units) => JsString::Flat(units.clone()),
            JsString::Small { len, units } => JsString::Small {
                len: *len,
                units: *units,
            },
            // A non-leaf node (`ConsString`/`Rope`/`Sliced`) whose box cache may
            // be unseeded: flatten + cache in the box (once), clone (fresh
            // cache), then seed the copy from the boxed buffer so owned reads
            // don't re-flatten. For a `Sliced` the boxed buffer is the window
            // (or a `Flat` parent's shared buffer); the copy reads it the same
            // way.
            JsString::ConsString { .. } | JsString::Rope { .. } | JsString::Sliced { .. } => {
                handle.as_slice();
                let copy = (**handle).clone();
                if let Some(boxed) = rope_cache(handle).and_then(|cache| cache.get())
                    && let Some(fresh) = rope_cache(&copy)
                {
                    // `copy` is a fresh clone, so its cache is empty; give it
                    // the box's already-materialized buffer so owned reads
                    // don't re-flatten it. Content is immutable, so sharing
                    // the buffer is exact.
                    fresh.get_or_init(|| boxed.clone());
                }
                copy
            }
        }
    }

    /// spec 6.1.4.3 CodePointAt: `(code point, is unpaired surrogate, code units consumed)`.
    pub fn code_point_at(&self, index: usize) -> Option<(u32, bool, usize)> {
        let units = self.as_slice();
        let hi = *units.get(index)?;
        if (0xD800..=0xDBFF).contains(&hi) {
            if let Some(&lo) = units.get(index + 1)
                && (0xDC00..=0xDFFF).contains(&lo)
            {
                let cp = 0x10000 + (((hi as u32 - 0xD800) << 10) | (lo as u32 - 0xDC00));
                return Some((cp, false, 2));
            }
            Some((hi as u32, true, 1))
        } else if (0xDC00..=0xDFFF).contains(&hi) {
            Some((hi as u32, true, 1))
        } else {
            Some((hi as u32, false, 1))
        }
    }

    /// Iterate the code points (spec 6.1.4 StringToCodePoints), preserving
    /// lone surrogates as their own code point.
    pub fn code_points(&self) -> impl Iterator<Item = u32> + '_ {
        CodePointIter { s: self, pos: 0 }
    }

    pub fn to_code_points(&self) -> Vec<u32> {
        self.code_points().collect()
    }

    /// Lossy UTF-8 rendering for diagnostics; lone surrogates become U+FFFD.
    pub fn to_string_lossy(&self) -> String {
        String::from_utf16_lossy(self.as_slice())
    }

    /// The concatenation of the leaves, in order. Iterative (an explicit
    /// stack) so a deep left-leaning chain of small appends cannot overflow
    /// the call stack.
    fn flatten(&self) -> Arc<[u16]> {
        let mut units = Vec::with_capacity(self.len());
        self.flatten_into(&mut units);
        Arc::from(units)
    }

    /// Iterative leaf-order materialization of self into `units`.
    ///
    /// For ConsString, the tree is left-leaning: `left + right`. We traverse
    /// left-first by pushing the right child before left.
    fn flatten_into(&self, units: &mut Vec<u16>) {
        let mut stack: Vec<FlattenLeaf> = vec![FlattenLeaf::String(self)];
        while let Some(item) = stack.pop() {
            match item {
                FlattenLeaf::String(string) => match string {
                    JsString::Flat(flat) => units.extend_from_slice(flat.as_ref()),
                    JsString::Small { len, units: buf } => {
                        units.extend_from_slice(&buf[..*len as usize])
                    }
                    JsString::ConsString { left, right, .. } => {
                        // Push right first (so it's processed after left).
                        stack.push(FlattenLeaf::String(right));
                        stack.push(FlattenLeaf::String(left));
                    }
                    JsString::Rope { left, right, .. } => {
                        if let Some(r) = right {
                            stack.push(FlattenLeaf::String(r));
                        }
                        if let Some(l) = left {
                            stack.push(FlattenLeaf::String(l));
                        }
                    }
                    // A Sliced child materializes its parent (cached per box)
                    // and contributes its window; the flatten walk then ends.
                    JsString::Sliced {
                        parent,
                        offset,
                        len,
                        ..
                    } => {
                        units.extend_from_slice(&parent.as_slice()[*offset..*offset + *len]);
                    }
                },
            }
        }
    }
}

impl Clone for JsString {
    fn clone(&self) -> Self {
        match self {
            JsString::Flat(units) => JsString::Flat(units.clone()),
            JsString::Small { len, units } => JsString::Small {
                len: *len,
                units: *units,
            },
            JsString::ConsString {
                left, right, len, ..
            } => JsString::ConsString {
                left: *left,
                right: *right,
                len: *len,
                flat: OnceCell::new(),
            },
            JsString::Rope {
                left, right, len, ..
            } => JsString::Rope {
                left: *left,
                right: *right,
                len: *len,
                flat: OnceCell::new(),
            },
            JsString::Sliced {
                parent,
                offset,
                len,
                ..
            } => JsString::Sliced {
                parent: *parent,
                offset: *offset,
                len: *len,
                flat: OnceCell::new(),
            },
        }
    }
}

impl PartialEq for JsString {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}
impl Eq for JsString {}

impl std::hash::Hash for JsString {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

impl fmt::Debug for JsString {
    /// Diagnostics show the text (not the unit numbers or the rope shape);
    /// the rope derive would recurse the tree and overflow on deep chains.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_string_lossy())
    }
}

struct CodePointIter<'a> {
    s: &'a JsString,
    pos: usize,
}

impl Iterator for CodePointIter<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        let (cp, _, count) = self.s.code_point_at(self.pos)?;
        self.pos += count;
        Some(cp)
    }
}

impl fmt::Display for JsString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_string_lossy())
    }
}

/// spec 6.1.4.5 CodePointsToString.
pub fn code_points_to_string(code_points: &[u32]) -> Result<JsString, crate::JsError> {
    let mut units = Vec::with_capacity(code_points.len());
    for &cp in code_points {
        if cp <= 0xFFFF {
            units.push(cp as u16);
        } else if cp <= 0x10FFFF {
            let x = cp - 0x10000;
            units.push(0xD800 + (x >> 10) as u16);
            units.push(0xDC00 + (x & 0x3FF) as u16);
        } else {
            return Err(crate::JsError::new(
                crate::ErrorKind::RangeError,
                "Invalid code point".into(),
            ));
        }
    }
    Ok(JsString::from_utf16(&units))
}

/// An interned string identifier; property keys use these for O(1) equality.
pub type AtomId = u32;

#[derive(Default)]
struct Interner {
    map: HashMap<Arc<[u16]>, AtomId>,
    atoms: Vec<Arc<[u16]>>,
}

impl Interner {
    /// Interns `units`, also handing back the stored key so a caller's cache can
    /// share it instead of building a second copy of the text.
    fn intern(&mut self, units: &[u16]) -> (AtomId, Arc<[u16]>) {
        if let Some(&id) = self.map.get(units) {
            return (id, self.atoms[id as usize].clone());
        }
        let id = self.atoms.len() as AtomId;
        let key: Arc<[u16]> = units.into();
        self.atoms.push(key.clone());
        self.map.insert(key.clone(), id);
        (id, key)
    }

    fn lookup(&self, id: AtomId) -> &[u16] {
        &self.atoms[id as usize]
    }
}

static INTERNER: OnceLock<Mutex<Interner>> = OnceLock::new();

fn with_interner<R>(f: impl FnOnce(&mut Interner) -> R) -> R {
    let mut guard = INTERNER
        .get_or_init(|| Mutex::new(Interner::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

/// The identifier hot path converts `AtomId`→`JsString` (lookup) and
/// `JsString`→`AtomId` (intern) several times per identifier read. Both take
/// the global interner lock and re-hash/copy the units every call; the
/// interpreter does this for the same handful of names in a loop, so a small
/// per-thread memo turns those into cached entries. The memo is a pure cache of
/// the append-only interner: entries can never go stale, so eviction only ever
/// costs a re-lookup.
///
/// A scan over the cache does not work here, because the two callers want
/// opposite things. A running interpreter interns one name (or a handful) over
/// and over, which a scan serves in a single compare; a parser interns a stream
/// of *distinct* names and literals, which a scan pays in full before the
/// interner is even reached — 64 slots of that cost ~110 ns per new literal —
/// and a bounded scan cannot hold a stream at all. So the memo has two tiers: the
/// most recent key is compared directly, so a tight loop's hot name never pays
/// for a hash, and everything else sits in a direct-mapped table probed by a
/// length-independent fingerprint. Measured per call (same binary, interleaved):
/// one repeated name 5.3 ns, where the scan read 5.1; an eight-name cycle 7.4,
/// where it read 6.5; sixteen names 7.4, where it read 10.0; and a stream of new
/// literals 55 ns, where it read 118.
const RECENT_CAP: usize = 1;
const MEMO_SLOTS: usize = 256;

/// `lookup`'s memo is a different shape from `intern`'s: it is read with the
/// same handful of ids in a loop, so a scan suits it, and it caps by clearing.
const LOOKUP_MEMO_CAP: usize = 64;

/// One table slot. `fingerprint` is compared first and `key` decides: a
/// collision that returned another atom's id would silently rename a program's
/// identifier.
struct InternSlot {
    fingerprint: u64,
    key: Arc<[u16]>,
    id: AtomId,
}

struct InternMemo {
    recent: Vec<(Arc<[u16]>, AtomId)>,
    slots: Vec<Option<InternSlot>>,
}

impl InternMemo {
    fn new() -> Self {
        Self {
            recent: Vec::with_capacity(RECENT_CAP),
            slots: (0..MEMO_SLOTS).map(|_| None).collect(),
        }
    }

    fn find_recent(&self, units: &[u16]) -> Option<AtomId> {
        self.recent
            .iter()
            .find(|(key, _)| key.as_ref() == units)
            .map(|(_, id)| *id)
    }

    fn find_table(&self, units: &[u16], fingerprint: u64) -> Option<AtomId> {
        let slot = self.slots[(fingerprint as usize) & (MEMO_SLOTS - 1)].as_ref()?;
        (slot.fingerprint == fingerprint && slot.key.as_ref() == units).then_some(slot.id)
    }

    fn insert(&mut self, units_fingerprint: u64, key: Arc<[u16]>, id: AtomId) {
        if self.recent.len() == RECENT_CAP {
            self.recent.pop();
        }
        self.recent.insert(0, (key.clone(), id));
        self.slots[(units_fingerprint as usize) & (MEMO_SLOTS - 1)] = Some(InternSlot {
            fingerprint: units_fingerprint,
            key,
            id,
        });
    }
}

thread_local! {
    static LOOKUP_MEMO: std::cell::RefCell<Vec<(AtomId, JsString)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static INTERN_MEMO: std::cell::RefCell<InternMemo> =
        std::cell::RefCell::new(InternMemo::new());
}

/// The table's fingerprint: the length, the first two units, and the last two,
/// avalanched. It deliberately does not read the whole string — an intern should
/// cost the same for a 4-unit name and a 4,000-unit literal, and the content is
/// compared on a fingerprint match, so a weak fingerprint costs a fall-through
/// to the interner, never a wrong answer.
fn memo_fingerprint(units: &[u16]) -> u64 {
    const SEED: u64 = 0x517c_c1b7_2722_0a95;
    let head = units.first().copied().unwrap_or(0) as u64
        | (units.get(1).copied().unwrap_or(0) as u64) << 16;
    let tail = units.last().copied().unwrap_or(0) as u64
        | (units.get(units.len().wrapping_sub(2)).copied().unwrap_or(0) as u64) << 16;
    let mut hash = (units.len() as u64)
        .wrapping_mul(SEED)
        .wrapping_add(head.rotate_left(17))
        .wrapping_add(tail.rotate_left(41));
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(SEED);
    hash ^ (hash >> 32)
}

/// Interns `units`, returning a stable id for it.
pub fn intern(units: &[u16]) -> AtomId {
    INTERN_MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        if let Some(id) = memo.find_recent(units) {
            return id;
        }
        let fingerprint = memo_fingerprint(units);
        if let Some(id) = memo.find_table(units, fingerprint) {
            return id;
        }
        let (id, key) = with_interner(|i| i.intern(units));
        memo.insert(fingerprint, key, id);
        id
    })
}

/// Interns a UTF-8 property name.
///
/// Every name the engine's own paths build is short — a builtin's `length` and
/// `name`, `prototype`, `then`, the promise capability's record keys — and
/// `PropertyKey::from_utf8` is on enough hot paths (several calls per promise
/// capability alone) that the `Vec<u16>` this used to build for every call
/// showed up in a capability's profile as `Vec::spec_extend`. `encode_utf16`
/// never yields more units than the string has UTF-8 bytes, so a stack buffer
/// of `INLINE_UNITS` covers any string that fits in one.
pub fn intern_utf8(text: &str) -> AtomId {
    const INLINE_UNITS: usize = 32;
    if text.len() <= INLINE_UNITS {
        let mut units = [0u16; INLINE_UNITS];
        let mut len = 0;
        for unit in text.encode_utf16() {
            // `encode_utf16` yields at most one unit per UTF-8 byte, so the
            // buffer covers every string the branch admits.
            debug_assert!(len < INLINE_UNITS);
            units[len] = unit;
            len += 1;
        }
        return intern(&units[..len]);
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    intern(&units)
}

// The atom for the canonical decimal string of an array index, memoized per
// thread. The interner is a process-wide mutex and array hot loops (`a[i] =
// v` filling a dense array, arguments objects) re-intern the same handful of
// index strings over and over — each miss pays the lock. The interner is
// append-only, so the index → atom mapping is stable and the memo can never
// go stale.
//
// Indices below the bound — the only ones arguments objects and small arrays
// hit — sit in a fixed array so the hot path never hashes. The bound is 128
// rather than 64 because the profile's arguments/array loops reach into the
// double digits, and a larger table costs only 512 bytes per thread.
// `INDEX_ATOM_UNSET` (`u32::MAX`) is the unset sentinel: the append-only
// interner would need 4,294,967,295 distinct atoms to hand it out.
const INDEX_ATOM_SMALL_BOUND: usize = 128;
const INDEX_ATOM_UNSET: AtomId = u32::MAX;

// Bound the fallback memo's memory (the distinct indices per program are
// usually a few hundred; the property-escape fixtures' chunked `buildString`
// reuses ~10k).
const INDEX_ATOM_MEMO_CAP: usize = 65536;

struct IndexAtomMemo {
    small: [AtomId; INDEX_ATOM_SMALL_BOUND],
    large: HashMap<u64, AtomId, BuildHasherDefault<FxHasher>>,
}

impl IndexAtomMemo {
    fn new() -> Self {
        Self {
            small: [INDEX_ATOM_UNSET; INDEX_ATOM_SMALL_BOUND],
            large: HashMap::default(),
        }
    }
}

thread_local! {
    static INDEX_ATOM_MEMO: std::cell::RefCell<IndexAtomMemo> =
        std::cell::RefCell::new(IndexAtomMemo::new());
}

pub fn index_atom(index: u64) -> AtomId {
    INDEX_ATOM_MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        if index < INDEX_ATOM_SMALL_BOUND as u64 {
            let slot = index as usize;
            let cached = memo.small[slot];
            if cached != INDEX_ATOM_UNSET {
                return cached;
            }
            let id = intern_utf8(&index.to_string());
            debug_assert_ne!(id, INDEX_ATOM_UNSET);
            memo.small[slot] = id;
            return id;
        }
        if let Some(&id) = memo.large.get(&index) {
            return id;
        }
        let id = intern_utf8(&index.to_string());
        if memo.large.len() >= INDEX_ATOM_MEMO_CAP {
            memo.large.clear();
        }
        memo.large.insert(index, id);
        id
    })
}

/// The canonical atom for `"__proto__"` (the object-literal prototype
/// setter). Cached: the interner is a global (not thread-local), so the id
/// is process-stable, and the object-literal hot path compares against it
/// without paying `intern_utf8`'s per-call UTF-16 allocation.
pub fn proto_atom() -> AtomId {
    static PROTO: OnceLock<AtomId> = OnceLock::new();
    *PROTO.get_or_init(|| intern_utf8("__proto__"))
}

/// The canonical atom for `"length"`. Cached for the same reason as
/// [`proto_atom`]: `intern_utf8` collects a fresh `Vec<u16>` and takes the
/// interner's process-wide lock on every call, and the engine needs this key
/// far more often than it needs `"__proto__"` — once per array created, per
/// array `length` write, and per define on an array, plus every comparison a
/// write path makes against it.
pub fn length_atom() -> AtomId {
    static LENGTH: OnceLock<AtomId> = OnceLock::new();
    *LENGTH.get_or_init(|| intern_utf8("length"))
}

/// The interned `"callee"` atom: every mapped arguments object created defines
/// this name, so a per-call `PropertyKey::from_utf8("callee")` interning is a
/// per-call fixed cost on the arguments path.
pub fn callee_atom() -> AtomId {
    static CALLEE: OnceLock<AtomId> = OnceLock::new();
    *CALLEE.get_or_init(|| intern_utf8("callee"))
}

/// The interned `lastIndex` atom: the regexp match protocol reads and writes
/// that name on every `test`/`exec`, so a per-call `JsString` encode for it is
/// a per-call allocation in the hottest builtin loop there is.
pub fn last_index_atom() -> AtomId {
    static LAST_INDEX: OnceLock<AtomId> = OnceLock::new();
    *LAST_INDEX.get_or_init(|| intern_utf8("lastIndex"))
}

/// The interned `exec` atom: `RegExp.prototype.test` resolves the `exec`
/// property on every call (spec 22.2.7.1 step 1), so a per-call
/// `JsString` encode/inter for it is avoidable fixed cost in the same hot
/// loop as [`last_index_atom`].
pub fn exec_atom() -> AtomId {
    static EXEC: OnceLock<AtomId> = OnceLock::new();
    *EXEC.get_or_init(|| intern_utf8("exec"))
}

/// Returns the interned text for `id`.
pub fn lookup(id: AtomId) -> JsString {
    LOOKUP_MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        if let Some((_, text)) = memo.iter().rev().find(|(cached, _)| *cached == id) {
            return text.clone();
        }
        let text = {
            let units = with_interner(|i| i.lookup(id).to_vec());
            JsString::from_utf16(&units)
        };
        memo.push((id, text.clone()));
        if memo.len() > LOOKUP_MEMO_CAP {
            memo.clear();
        }
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The JIT's inline `charCodeAt` read (crates/jit/src/char_code_at.rs)
    /// addresses the box by the offsets frozen on `JsString`; read a live
    /// `Flat` and `Small` by those offsets and require the real layout to
    /// match.
    #[test]
    fn jit_layout_contract() {
        assert_eq!(JsString::TAG_OFFSET, 0);
        assert_eq!(JsString::TAG_FLAT, 0);
        assert_eq!(JsString::TAG_SMALL, 1);
        assert_eq!(std::mem::offset_of!(FlatString, ptr), 0);
        assert_eq!(std::mem::offset_of!(FlatString, len), 8);
        assert_eq!(JsString::FLAT_PTR_OFFSET, JsString::PAYLOAD_OFFSET);
        assert_eq!(JsString::FLAT_LEN_OFFSET, JsString::PAYLOAD_OFFSET + 8);
        assert_eq!(JsString::SMALL_LEN_OFFSET, JsString::PAYLOAD_OFFSET);
        assert_eq!(JsString::SMALL_UNITS_OFFSET, JsString::PAYLOAD_OFFSET + 2);

        let flat_units: Vec<u16> = (0..40u16).collect();
        let flat = JsString::from_utf16(&flat_units);
        assert!(matches!(flat, JsString::Flat(_)));
        let base = &flat as *const JsString as *const u8;
        // SAFETY: the reads stay inside the live box's `JsString` payload and
        // the pointer/length come from the laid-out fields the JIT reads.
        unsafe {
            assert_eq!(*base.add(JsString::TAG_OFFSET), JsString::TAG_FLAT);
            let ptr = *(base.add(JsString::FLAT_PTR_OFFSET) as *const *const u16);
            let len = *(base.add(JsString::FLAT_LEN_OFFSET) as *const usize);
            assert_eq!(len, flat_units.len());
            assert_eq!(std::slice::from_raw_parts(ptr, len), &flat_units[..]);
        }

        let small_units = [0x61u16, 0xD83D, 0xDE00, 0x62];
        let small = JsString::from_utf16(&small_units);
        assert!(matches!(small, JsString::Small { .. }));
        let base = &small as *const JsString as *const u8;
        // SAFETY: as above; `units` holds `SMALL_STRING_CAP` `u16`s inline.
        unsafe {
            assert_eq!(*base.add(JsString::TAG_OFFSET), JsString::TAG_SMALL);
            let len = *base.add(JsString::SMALL_LEN_OFFSET) as usize;
            assert_eq!(len, small_units.len());
            let units = base.add(JsString::SMALL_UNITS_OFFSET) as *const u16;
            assert_eq!(std::slice::from_raw_parts(units, len), &small_units[..]);
        }
    }

    fn reset_index_atom_memo() {
        INDEX_ATOM_MEMO.with(|memo| {
            let mut memo = memo.borrow_mut();
            memo.small.fill(INDEX_ATOM_UNSET);
            memo.large.clear();
        });
    }

    #[test]
    fn index_atom_matches_intern_and_is_stable() {
        reset_index_atom_memo();
        // The memoized canonical-index atom must agree with the general
        // interner (a numeric key on the array's map and a string key from
        // elsewhere must collide) and stay stable across calls.
        for index in [0u64, 1, 9, 10, 99, 999_999, 0xFFFF_FFFE, 1 << 40] {
            let memoized = index_atom(index);
            assert_eq!(memoized, index_atom(index));
            assert_eq!(memoized, intern_utf8(&index.to_string()));
        }
        // The `length` key is not a canonical index string.
        assert_ne!(index_atom(0), intern_utf8("length"));
    }

    #[test]
    fn index_atom_small_cache_boundaries_and_fallback() {
        reset_index_atom_memo();
        // Small indices fill the fixed cache; the bound itself falls through
        // to the Fx-hashed fallback memo. Both must agree with the interner
        // and be stable on repeat.
        let bound = INDEX_ATOM_SMALL_BOUND as u64;
        for index in [0u64, bound - 1, bound, 1_000_000_000_000] {
            let id = index_atom(index);
            assert_eq!(id, index_atom(index));
            assert_eq!(id, intern_utf8(&index.to_string()));
            assert_ne!(id, INDEX_ATOM_UNSET);
        }
        INDEX_ATOM_MEMO.with(|memo| {
            let memo = memo.borrow();
            assert_ne!(memo.small[0], INDEX_ATOM_UNSET);
            assert_ne!(memo.small[INDEX_ATOM_SMALL_BOUND - 1], INDEX_ATOM_UNSET);
            assert!(!memo.large.contains_key(&(bound - 1)));
            assert!(memo.large.contains_key(&bound));
            assert!(memo.large.contains_key(&1_000_000_000_000));
        });
    }

    #[test]
    fn index_atom_fallback_memo_clears_at_cap() {
        reset_index_atom_memo();
        let index = 2_000_000_000_002u64;
        INDEX_ATOM_MEMO.with(|memo| {
            let mut memo = memo.borrow_mut();
            for offset in 0..INDEX_ATOM_MEMO_CAP as u64 {
                memo.large.insert(1_000_000_000_000 + offset, 0);
            }
            assert_eq!(memo.large.len(), INDEX_ATOM_MEMO_CAP);
        });
        let id = index_atom(index);
        assert_eq!(id, intern_utf8(&index.to_string()));
        INDEX_ATOM_MEMO.with(|memo| {
            let memo = memo.borrow();
            assert_eq!(memo.large.len(), 1);
            assert!(!memo.large.contains_key(&1_000_000_000_000));
            assert_eq!(memo.large.get(&index), Some(&id));
        });
    }

    #[test]
    fn property_key_from_index_agrees_with_index_atom() {
        reset_index_atom_memo();
        let bound = INDEX_ATOM_SMALL_BOUND as u64;
        for index in [0u64, 7, bound - 1, bound, 1_000_000_000_000] {
            assert_eq!(
                crate::property::PropertyKey::from_index(index),
                crate::property::PropertyKey::String(index_atom(index))
            );
            assert_eq!(index_atom(index), intern_utf8(&index.to_string()));
        }
    }

    #[test]
    fn from_utf8_and_utf16_agree() {
        let a = JsString::from_utf8("hello");
        let b = JsString::from_utf16(&[
            b'h' as u16,
            b'e' as u16,
            b'l' as u16,
            b'l' as u16,
            b'o' as u16,
        ]);
        assert_eq!(a, b);
        assert_eq!(a.len(), 5);
        assert!(!a.is_empty());
        assert!(JsString::from_utf8("").is_empty());
    }

    #[test]
    fn code_unit_indexing() {
        let s = JsString::from_utf8("abc");
        assert_eq!(s.code_unit(0), Some(b'a' as u16));
        assert_eq!(s.code_unit(3), None);
    }

    #[test]
    fn code_point_at_bmp() {
        let s = JsString::from_utf8("A");
        assert_eq!(s.code_point_at(0), Some((0x41, false, 1)));
        assert_eq!(s.code_point_at(1), None);
    }

    #[test]
    fn code_point_at_surrogate_pair() {
        // U+1F600 as a surrogate pair.
        let s = JsString::from_utf16(&[0xD83D, 0xDE00]);
        assert_eq!(s.code_point_at(0), Some((0x1F600, false, 2)));
        assert_eq!(s.len(), 2);
    }

    #[test]
    fn code_point_at_lone_surrogates() {
        let hi = JsString::from_utf16(&[0xD83D]);
        assert_eq!(hi.code_point_at(0), Some((0xD83D, true, 1)));
        let lo = JsString::from_utf16(&[0xDE00]);
        assert_eq!(lo.code_point_at(0), Some((0xDE00, true, 1)));
    }

    #[test]
    fn code_points_iterate_including_surrogates() {
        let s = JsString::from_utf16(&[b'a' as u16, 0xD83D, 0xDE00, 0xD800]);
        assert_eq!(s.to_code_points(), vec![0x61, 0x1F600, 0xD800]);
    }

    #[test]
    fn code_points_to_string_round_trips() {
        let s = JsString::from_utf16(&[b'a' as u16, 0xD83D, 0xDE00]);
        let cps = s.to_code_points();
        let back = code_points_to_string(&cps).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn code_points_to_string_rejects_out_of_range() {
        let err = code_points_to_string(&[0x110000]).unwrap_err();
        assert_eq!(err.kind, crate::ErrorKind::RangeError);
    }

    #[test]
    fn to_string_lossy_replaces_lone_surrogates() {
        let s = JsString::from_utf16(&[b'a' as u16, 0xD800]);
        assert_eq!(s.to_string_lossy(), "a\u{FFFD}");
        assert_eq!(s.to_string(), "a\u{FFFD}");
    }

    #[test]
    fn interning_is_stable_and_identity_based() {
        let a = intern_utf8("length");
        let b = intern_utf8("length");
        let c = intern_utf8("width");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(lookup(a).to_string_lossy(), "length");
        assert_eq!(lookup(c).to_string_lossy(), "width");
    }

    #[test]
    fn interning_preserves_utf16_content() {
        let s = JsString::from_utf16(&[0xD83D, 0xDE00]);
        let id = intern(s.as_slice());
        assert_eq!(lookup(id), s);
    }

    #[test]
    fn small_strings_are_the_inline_form_and_read_correctly() {
        // Cut 67: a small input's units live inline in the box — the read
        // paths (`len`/`as_slice`) serve them from the box, and a concat
        // whose result fits the inline buffer stays in the single-allocation
        // form.
        let s = JsString::from_utf8("hello");
        assert!(matches!(s, JsString::Small { .. }));
        assert_eq!(s.len(), 5);
        assert_eq!(
            s.as_slice(),
            &"hello".encode_utf16().collect::<Vec<u16>>()[..]
        );
        // The boundary: 16 units fit, 17 spill to the Arc-backed `Flat`.
        assert!(matches!(
            JsString::from_utf16(&[0x61; 16]),
            JsString::Small { .. }
        ));
        assert!(matches!(
            JsString::from_utf16(&[0x61; 17]),
            JsString::Flat(_)
        ));
        // A small concat result is Small too; a 17-unit result is Flat.
        let a = Handle::new(JsString::from_utf8("abcdefgh"));
        let b = Handle::new(JsString::from_utf8("ijklmnop"));
        let s = JsString::concat(&a, &b);
        assert!(matches!(*s, JsString::Small { .. }));
        assert_eq!(s.len(), 16);
        assert_eq!(
            s.as_slice(),
            &"abcdefghijklmnop".encode_utf16().collect::<Vec<u16>>()[..]
        );
        let c = Handle::new(JsString::from_utf8("q"));
        let s = JsString::concat(&s, &c);
        assert!(matches!(*s, JsString::Flat(_)));
        assert_eq!(s.len(), 17);
    }

    #[test]
    fn concat_small_stays_flat_and_equals_the_units() {
        let a = Handle::new(JsString::from_utf8("ab"));
        let b = Handle::new(JsString::from_utf8("cd"));
        let s = JsString::concat(&a, &b);
        // Cut 67: a small result is the single-allocation `Small` form (a
        // leaf, like `Flat`).
        assert!(matches!(*s, JsString::Flat(_) | JsString::Small { .. }));
        assert_eq!(s.len(), 4);
        assert_eq!(
            s.as_slice(),
            &[b'a' as u16, b'b' as u16, b'c' as u16, b'd' as u16]
        );
    }

    #[test]
    fn concat_large_builds_a_rope_with_correct_content() {
        // Cross the flat threshold by accumulating a long string.
        // Single-unit right operands produce `ConsString` (the append-heavy
        // fast path); two-unit chunks produce `Rope`.
        let mut s = Handle::new(JsString::from_utf8(""));
        let leaf = Handle::new(JsString::from_utf8("x"));
        for _ in 0..200 {
            s = JsString::concat(&s, &leaf);
        }
        // 64 single-unit appends → ConsString, not Rope.
        assert!(matches!(
            *s,
            JsString::ConsString { .. } | JsString::Rope { .. }
        ));
        assert_eq!(s.len(), 200);
        let units = s.as_slice();
        assert_eq!(units.len(), 200);
        assert!(units.iter().all(|&u| u == b'x' as u16));
        // The materialized form is cached: a second view is the same buffer.
        let again = s.as_slice();
        assert_eq!(units.as_ptr(), again.as_ptr());
    }

    #[test]
    fn rope_indexing_and_code_points() {
        let mut s = Handle::new(JsString::from_utf8("a"));
        let x = Handle::new(JsString::from_utf8("x"));
        for _ in 0..20 {
            s = JsString::concat(&s, &x);
        }
        let emoji = Handle::new(JsString::from_utf16(&[0xD83D, 0xDE00]));
        s = JsString::concat(&s, &emoji);
        assert_eq!(s.len(), 23); // 21 units + the surrogate pair
        assert_eq!(s.code_unit(0), Some(b'a' as u16));
        assert_eq!(s.code_unit(20), Some(b'x' as u16));
        assert_eq!(s.code_point_at(21), Some((0x1F600, false, 2)));
    }

    #[test]
    fn from_utf8_inline_encode_boundary_and_content() {
        // The small-encode rewrite: from_utf8 must produce the SAME Small/
        // Flat split and content as from_utf16 — 16 code units (incl. a
        // surrogate pair counting as 2) stay inline Small, 17 go Flat, and a
        // longer string's content round-trips.
        let expect = |text: &str| {
            let from8 = JsString::from_utf8(text);
            let from16 = JsString::from_utf16(&text.encode_utf16().collect::<Vec<u16>>());
            assert_eq!(from8.len(), from16.len());
            assert_eq!(from8.as_slice(), from16.as_slice());
            (from8, from16)
        };
        // 16 ASCII units fit the inline form.
        let (eight, sixteen) = expect(&"x".repeat(16));
        assert!(matches!(eight, JsString::Small { .. }));
        assert!(matches!(sixteen, JsString::Small { .. }));
        // An astral character is 2 code units: 8 emoji = 16 units = Small.
        let emoji16 = expect(&"\u{1F600}".repeat(8));
        assert!(matches!(emoji16.0, JsString::Small { .. }));
        // 17 units spill to the Arc-backed Flat.
        let (seventeen, seventeen16) = expect(&"x".repeat(17));
        assert!(matches!(seventeen, JsString::Flat(_)));
        assert!(matches!(seventeen16, JsString::Flat(_)));
        // A long mixed string round-trips content.
        let long = "héllo wörld ".repeat(20);
        let (a, b) = expect(&long);
        assert_eq!(a.len(), long.encode_utf16().count());
        assert_eq!(a.to_string_lossy(), long);
        assert_eq!(a, b);
        // The empty string stays the inline empty Small.
        assert_eq!(JsString::from_utf8("").len(), 0);
    }

    #[test]
    fn rope_equality_and_clone_correctness() {
        let mut left = Handle::new(JsString::from_utf8(""));
        let chunk = Handle::new(JsString::from_utf8("ab"));
        for _ in 0..32 {
            left = JsString::concat(&left, &chunk);
        }
        let mut right = Handle::new(JsString::from_utf8(""));
        for _ in 0..32 {
            right = JsString::concat(&right, &chunk);
        }
        assert_eq!(left.len(), 64);
        assert_eq!(left, right);
        assert_eq!(left.to_code_points(), right.to_code_points());
        // Clones share the rope's children (not its flat cache — each box has
        // its own), and materialize the same content.
        let cloned = left;
        assert_eq!(cloned.as_slice(), left.as_slice());
        assert_eq!(cloned.as_slice().len(), left.as_slice().len());
    }

    #[test]
    fn owned_of_seeds_the_owned_copy_from_the_box_flatten_cache() {
        // Must also pass under `cargo test -p crux --release`: a seed guarded
        // by `debug_assert!` would pass here (debug) and fail there, because
        // the assert — and the `set` inside it — compiles out in release.
        //
        // `to_string` on a String primitive hands a string builtin an OWNED
        // copy of the rope box (`JsString::owned_of`). The copy must not
        // re-flatten the rope on every use: owned_of materializes the box once
        // and seeds the copy's fresh cache with the same buffer, so a per-call
        // `this` conversion reads the rope at leaf cost after the first call.
        let mut s = Handle::new(JsString::from_utf8(""));
        let x = Handle::new(JsString::from_utf8("x"));
        for _ in 0..200 {
            s = JsString::concat(&s, &x);
        }
        assert!(matches!(
            *s,
            JsString::ConsString { .. } | JsString::Rope { .. }
        ));
        assert!(rope_cache(&s).is_some_and(|c| c.get().is_none()));
        // The owned copy a builtin would receive for `this`.
        let owned = JsString::owned_of(&s);
        // `owned_of` must have seeded the copy itself. Assert BEFORE any
        // content read on `owned`: `len`/`code_unit`/`as_slice` seed the cache
        // lazily, which would mask a missing seed. This is the release-mode
        // regression guard — a seed gated by `debug_assert!` fails only here.
        assert!(
            rope_cache(&owned).is_some_and(|c| c.get().is_some()),
            "owned_of must seed the owned copy's flatten cache"
        );
        assert_eq!(owned.len(), 200);
        assert_eq!(owned.code_unit(0), Some(b'x' as u16));
        // The materialization happened in the box's cache (once), not per copy.
        assert!(rope_cache(&s).is_some_and(|c| c.get().is_some()));
        assert_eq!(
            rope_cache(&owned).and_then(|c| c.get().map(|a| a.len())),
            Some(200)
        );
        // A second owned copy sees the box already flat and reads at leaf cost.
        let again = JsString::owned_of(&s);
        assert_eq!(again.as_slice(), owned.as_slice());
    }

    #[test]
    fn concat_with_empty_operand_reuses_the_other_side() {
        let s = Handle::new(JsString::from_utf8("hello"));
        let empty = Handle::new(JsString::from_utf8(""));
        assert_eq!(JsString::concat(&s, &empty).as_slice(), s.as_slice());
        assert_eq!(JsString::concat(&empty, &s).as_slice(), s.as_slice());
        assert_eq!(JsString::concat(&empty, &empty).len(), 0);
    }

    #[test]
    fn deep_append_chain_drops_and_flattens_iteratively() {
        // Left-leaning appends: a 200k-deep chain — flatten and drop must
        // both stay iterative (the chain is never folded).
        let mut s = Handle::new(JsString::from_utf8(""));
        let leaf = Handle::new(JsString::from_utf8("x"));
        for i in 0..200_000 {
            s = JsString::concat(&s, &leaf);
            if !(3..199_998).contains(&i) {
                eprintln!("iter {}: len={}", i, s.len());
            }
        }
        let total = s.as_slice().len();
        eprintln!("total_len={}", total);
        assert_eq!(total, 200_000);
        let units = s.as_slice();
        assert!(units.iter().all(|&u| u == b'x' as u16));

        // Right-leaning prepends: the chain grows unbounded to the right —
        // drop and flatten must still be iterative.
        let mut p = Handle::new(JsString::from_utf8(""));
        for _ in 0..200_000 {
            p = JsString::concat(&leaf, &p);
        }
        let plen = p.len();
        let punits = p.as_slice();
        eprintln!("prepend: len={} as_slice_len={}", plen, punits.len());
        assert_eq!(plen, 200_000);
        let units = p.as_slice();
        assert_eq!(units.len(), 200_000);
        assert!(units.iter().all(|&u| u == b'x' as u16));
    }

    #[test]
    fn cons_string_flattens_correctly() {
        // Verify that nested ConsString (single-unit right operands) flatten
        // in left-to-right order, not reversed.
        let mut s = Handle::new(JsString::from_utf16(&[b'a' as u16]));
        let x = Handle::new(JsString::from_utf8("x"));
        for _ in 0..20 {
            s = JsString::concat(&s, &x);
        }
        eprintln!(
            "after 20 appends: len={} starts_with_a={}",
            s.len(),
            s.code_unit(0) == Some(b'a' as u16)
        );
        let emoji = Handle::new(JsString::from_utf16(&[0xD83D, 0xDE00]));
        s = JsString::concat(&s, &emoji);
        eprintln!(
            "after emoji: len={} slice_len={}",
            s.len(),
            s.as_slice().len()
        );
        assert_eq!(s.len(), 23); // 21 units + the surrogate pair
        assert_eq!(s.code_unit(0), Some(b'a' as u16));
        assert_eq!(s.code_unit(20), Some(b'x' as u16));
        assert_eq!(s.code_point_at(21), Some((0x1F600, false, 2)));
        // Content is correct (Flat after emoji merge).
        assert_eq!(s.as_slice().len(), 23);
    }

    #[test]
    fn slice_view_windows_the_parent_without_copying() {
        // A Flat parent > SMALL_STRING_CAP: the view is a `Sliced` node, its
        // `len` is O(1), and a content read windows the parent's Arc buffer
        // (no range copy).
        let units: Vec<u16> = (0..100).map(|i| b'a' as u16 + (i % 26) as u16).collect();
        let parent = Handle::new(JsString::from_utf16(&units));
        let view = JsString::slice_view(&parent, 10, 90);
        assert!(matches!(*view, JsString::Sliced { .. }));
        assert_eq!(view.len(), 80);
        assert_eq!(view.as_slice(), &units[10..90]);
        // Small windows stay eager inline copies.
        let small = JsString::slice_view(&parent, 0, 16);
        assert!(matches!(*small, JsString::Small { .. }));
        assert_eq!(small.as_slice(), &units[..16]);
        // A full-range view is not a node at all.
        let full = JsString::slice_view(&parent, 0, 100);
        assert_eq!(full.as_slice(), units.as_slice());
    }

    #[test]
    fn slice_view_len_never_materializes_an_unflattened_parent() {
        // The corpus pattern `hay.slice(0, k).length` reads only `.length` of
        // the view: on an unflattened ConsString parent, that must NOT
        // materialize the parent (the whole point of the lazy view).
        let mut s = Handle::new(JsString::from_utf8(""));
        let x = Handle::new(JsString::from_utf8("x"));
        for _ in 0..200 {
            s = JsString::concat(&s, &x);
        }
        assert!(rope_cache(&s).is_some_and(|c| c.get().is_none()));
        let view = JsString::slice_view(&s, 3, 97);
        assert_eq!(view.len(), 94);
        assert!(rope_cache(&s).is_some_and(|c| c.get().is_none()));
        // A content read materializes the parent once and windows it.
        assert_eq!(view.as_slice(), &[b'x' as u16; 94][..]);
        assert!(rope_cache(&s).is_some_and(|c| c.get().is_some()));
        // A second view over the now-flat parent shares the buffer.
        let again = JsString::slice_view(&s, 0, 100);
        assert_eq!(again.len(), 100);
    }

    #[test]
    fn slice_view_of_a_view_and_concat_content_parity() {
        // Views nest (offsets are relative to the immediate parent) and a
        // concat that walks into a Sliced child flattens the window.
        let units: Vec<u16> = (0..200).map(|i| b'a' as u16 + (i % 26) as u16).collect();
        let parent = Handle::new(JsString::from_utf16(&units));
        let outer = JsString::slice_view(&parent, 40, 160);
        let inner = JsString::slice_view(&outer, 20, 80);
        assert_eq!(inner.len(), 60);
        assert_eq!(inner.as_slice(), &units[60..120]);
        // A concat whose left child is a Sliced flatten-walks the window.
        let tail = Handle::new(JsString::from_utf16(&units[120..130]));
        let joined = JsString::concat(&inner, &tail);
        assert_eq!(joined.as_slice(), &units[60..130]);
    }

    #[test]
    fn slicing_a_large_rope_many_times_charges_the_window_not_the_parent() {
        // A `Sliced` over a non-Flat parent must cache only its own window. The
        // old behaviour materialized the whole parent into each slice's cache,
        // so N windows over one large rope cost N x parent size (Octane
        // `typescript` held ~30 GB from ~12 000 slices of a ~2.4 MB rope).
        let chunk = Handle::new(JsString::from_utf16(&[b'x' as u16; 64]));
        let mut parent = Handle::new(JsString::from_utf8(""));
        for _ in 0..16 {
            parent = JsString::concat(&parent, &chunk);
        }
        assert!(parent.len() >= 1024, "parent is large: {}", parent.len());
        // Ensure the parent is a non-Flat rope (concat builds one) so the
        // non-Flat branch is exercised.
        assert!(
            matches!(
                &*parent,
                JsString::ConsString { .. } | JsString::Rope { .. }
            ),
            "parent must be a rope, not a leaf"
        );

        let window = 40usize;
        let mut total = 0usize;
        for i in 0..50 {
            let view = JsString::slice_view(&parent, i * 8, i * 8 + window);
            assert!(
                matches!(&*view, JsString::Sliced { .. }),
                "window > cap is a view"
            );
            view.as_slice(); // materialize the slice's cache
            total += crate::heap::Trace::heap_size(&*view);
        }
        // Each window charges ~window units, never the ~1024-unit parent.
        assert!(
            total <= 50 * window * std::mem::size_of::<u16>() * 2,
            "windows must not each copy the parent: total={total} bytes"
        );
    }

    #[test]
    fn owned_of_a_view_seeds_the_copy_cache() {
        // Must also pass under `cargo test -p crux --release` (see the note on
        // `owned_of_seeds_the_owned_copy_from_the_box_flatten_cache`).
        let units: Vec<u16> = (0..100).map(|i| b'a' as u16 + (i % 26) as u16).collect();
        let parent = Handle::new(JsString::from_utf16(&units));
        let view = JsString::slice_view(&parent, 10, 90);
        let owned = JsString::owned_of(&view);
        // Assert before the content read below (which would seed lazily).
        assert!(
            rope_cache(&owned).is_some_and(|c| c.get().is_some()),
            "owned_of must seed the owned copy's cache"
        );
        assert_eq!(owned.len(), 80);
        assert_eq!(owned.as_slice(), &units[10..90]);
        // The box materialized once and the copy's cache carries the buffer.
        assert_eq!(
            rope_cache(&owned).and_then(|c| c.get().map(|a| a.len())),
            Some(100)
        );
    }
}
