//! GC-owned value slots for shape-owned property storage (core redesign M1).
//!
//! A [`ValueSlots`] box owns a `len`-entry prefix of `Value`s in its trailing
//! storage. The shape owns the property keys and attributes; this box holds
//! only the values, so a spilled property array no longer repeats a
//! `PropertyKey`/`Property` pair per entry.

use std::cell::Cell;

use crate::handle::Handle;
use crate::heap::{GcAny, Trace};
use crate::value::Value;

#[repr(C)]
pub struct ValueSlots {
    len: Cell<u32>,
    cap: u32,
    data: [Value; 0],
}

impl ValueSlots {
    /// Byte offset of the first value from this header's address. Matches
    /// `with_tail`'s placement: `align_up(payload_offset + size_of::<Self>(),
    /// align_of::<Value>())` equals this offset because the header is one
    /// word plus the zero-length array marker.
    const DATA_OFFSET: usize = std::mem::offset_of!(ValueSlots, data);

    /// Allocate an empty slot array with room for `cap` values in the GC
    /// arena, values in the same box.
    pub fn new_box(cap: usize) -> Handle<Self> {
        assert!(
            Self::DATA_OFFSET == std::mem::size_of::<usize>(),
            "the value offset must match the tail placement"
        );
        assert!(
            std::mem::align_of::<Value>() <= std::mem::align_of::<usize>(),
            "a value must not out-align a word"
        );
        let cap = u32::try_from(cap).expect("a value slot capacity must fit in u32");
        let bytes = (cap as usize).saturating_mul(std::mem::size_of::<Value>());
        let tail_align = std::mem::align_of::<Value>().max(Self::DATA_OFFSET);
        // SAFETY: the tail is `cap` Values at `DATA_OFFSET` from the payload;
        // `len` starts at 0 so `trace` visits only initialized slots.
        unsafe {
            Handle::<ValueSlots>::with_tail(bytes, tail_align, |payload, _tail| {
                payload.write(ValueSlots {
                    len: Cell::new(0),
                    cap,
                    data: [],
                });
            })
        }
    }

    #[inline]
    fn data_ptr(&self) -> *mut Value {
        (self as *const Self as *mut u8).wrapping_add(Self::DATA_OFFSET) as *mut Value
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len.get() as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.cap as usize
    }

    #[inline]
    pub fn as_slice(&self) -> &[Value] {
        // SAFETY: `[0, len)` slots are initialized in the box's trailing
        // storage, which the box owns.
        unsafe { std::slice::from_raw_parts(self.data_ptr(), self.len()) }
    }

    #[inline]
    pub fn get(&self, index: usize) -> Option<Value> {
        self.as_slice().get(index).copied()
    }

    /// Write `value` into `index` (which must be `< len`).
    pub fn set(&self, index: usize, value: Value) {
        assert!(index < self.len(), "a slot write must be in bounds");
        // SAFETY: `index < len <= cap`; the slot is initialized and owned by
        // this box. `Value` is `Copy`, so overwriting drops nothing.
        unsafe { self.data_ptr().add(index).write(value) };
    }

    /// Move `value` into the next slot; false when the box is full.
    pub fn try_push(&self, value: Value) -> bool {
        let len = self.len();
        if len == self.capacity() {
            return false;
        }
        // SAFETY: `len < cap` is inside the trailing storage.
        unsafe { self.data_ptr().add(len).write(value) };
        self.len.set((len + 1) as u32);
        true
    }

    /// Drop the tail beyond `len`. `Value` is `Copy`, so no destructor runs;
    /// the slots simply become unvisited again.
    pub fn truncate(&self, len: usize) {
        if len < self.len() {
            self.len.set(len as u32);
        }
    }

    /// Remove and return the value at `index`, shifting the tail left.
    pub fn remove(&self, index: usize) -> Value {
        let len = self.len();
        assert!(index < len, "a slot removal must be in bounds");
        // SAFETY: `index < len <= cap`; the trailing slots are initialized
        // and owned by this box.
        unsafe {
            let ptr = self.data_ptr();
            let value = ptr.add(index).read();
            std::ptr::copy(ptr.add(index + 1), ptr.add(index), len - index - 1);
            self.len.set((len - 1) as u32);
            value
        }
    }
}

impl Trace for ValueSlots {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for value in self.as_slice() {
            value.trace(visit);
        }
    }

    const DROP_MAY_RELEASE: bool = false;

    fn drop_releases_heap(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Value;

    #[test]
    fn slots_hold_values() {
        let slots = ValueSlots::new_box(4);
        assert!(slots.try_push(Value::Number(1.0)));
        assert!(slots.try_push(Value::Number(2.0)));
        assert!(slots.try_push(Value::Number(3.0)));
        assert_eq!(slots.len(), 3);
        assert_eq!(slots.get(1), Some(Value::Number(2.0)));

        slots.set(1, Value::Number(20.0));
        assert_eq!(slots.get(1), Some(Value::Number(20.0)));

        assert_eq!(slots.remove(0), Value::Number(1.0));
        assert_eq!(slots.as_slice(), &[Value::Number(20.0), Value::Number(3.0)]);

        slots.truncate(1);
        assert_eq!(slots.as_slice(), &[Value::Number(20.0)]);
        assert!(slots.try_push(Value::Boolean(true)));
        assert!(slots.try_push(Value::Undefined));
        assert!(slots.try_push(Value::Null));
        assert!(!slots.try_push(Value::Number(0.0)));
    }
}
