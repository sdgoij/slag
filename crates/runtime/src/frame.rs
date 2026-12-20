//! Indexed description of an active frame's slot segment on `Vm::stack`.
//!
//! `base` is the first stack slot of the frame, `len` is the frame's slot count,
//! and `offset` is the `CallerSlots` offset within that segment (zero for every
//! other frame kind). The slot segment lives in the Vm's value stack; the
//! frame's only GC edge is its recorded `new.target`.
//!
//! `args` records where the activation's call arguments live. Every recorded
//! location is a range of slots in `Vm::stack` — either the caller's argument
//! region below the frame segment (the fast stack lanes) or a copy placed
//! immediately before the frame segment when the lane's source was an external
//! slice — so arguments are traced by the value stack and a suspended or nested
//! activation keeps its original argument values without a separate `Vec`.
//! `None` means the activation recorded no arguments (the body has no
//! `arguments` binding or the legacy frame setup was not reached yet).
//!
//! The activation also carries its `new.target` (`Some` for a construct frame,
//! `None` for a call) and whether a derived constructor's `this` binding is
//! still uninitialized. These are the only GC edges a frame holds; `Trace`
//! visits them and `Vm::trace` walks the frame stack.

use crux::heap::{GcAny, Trace};
use crux::value::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameArgsLoc {
    /// No argument range recorded; readers see an empty slice.
    None,
    /// `Vm::stack[base .. base + count]` holds the call's original arguments.
    Stack { base: u32, count: u32 },
}

impl FrameArgsLoc {
    /// The `[start, end)` stack range for a recorded argument block.
    #[inline]
    pub const fn range(self) -> Option<(usize, usize)> {
        match self {
            FrameArgsLoc::None => None,
            FrameArgsLoc::Stack { base, count } => {
                let start = base as usize;
                Some((start, start + count as usize))
            }
        }
    }

    /// The number of recorded arguments (zero when none are recorded).
    #[inline]
    pub const fn count(self) -> usize {
        match self {
            FrameArgsLoc::None => 0,
            FrameArgsLoc::Stack { count, .. } => count as usize,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub base: u32,
    pub len: u32,
    pub offset: u32,
    pub args: FrameArgsLoc,
    /// The activation's `new.target` (`Some` for a construct activation,
    /// `None` for an ordinary call read as `undefined`). The innermost frame
    /// supplies the value, so nested call/construct lanes need no save/restore
    /// of a Vm field.
    pub new_target: Option<Value>,
    /// True while a derived constructor activation's `this` binding is still
    /// uninitialized (its `this` slot holds the TDZ marker until `super()`
    /// binds it). False for base constructors, ordinary calls, and after
    /// `super()` has bound the receiver.
    pub derived_this: bool,
    /// True for an uncertified (environment-path) activation installed by a
    /// tail-call frame replacement inside a nested activation: its slots live
    /// in the Vm's legacy `SlotFrame` buffer, not in `vm.stack`. The marker
    /// keeps the frame stack balanced (the outer activation's pop removes this
    /// entry) while `frame_get` falls back to the legacy buffer instead of
    /// aliasing the suspended outer frame's stack segment.
    pub legacy: bool,
}

impl Frame {
    /// The number of call arguments recorded for this activation.
    #[inline]
    pub const fn arg_count(&self) -> usize {
        self.args.count()
    }
}

impl Trace for Frame {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(new_target) = &self.new_target {
            new_target.trace(visit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_indexes_slots_from_base_plus_offset() {
        let frame = Frame {
            base: 3,
            len: 4,
            offset: 1,
            args: FrameArgsLoc::Stack { base: 1, count: 2 },
            new_target: None,
            derived_this: false,
            legacy: false,
        };
        let copied = frame;
        assert_eq!(copied, frame);
        assert_eq!(frame.base + frame.offset + 2, 6);
        assert_eq!(frame.args.range(), Some((1, 3)));
        assert_eq!(frame.args.count(), 2);
        assert_eq!(frame.arg_count(), 2);
    }

    #[test]
    fn frame_args_location_none_is_empty() {
        let args = FrameArgsLoc::None;
        assert_eq!(args.range(), None);
        assert_eq!(args.count(), 0);
    }
}
