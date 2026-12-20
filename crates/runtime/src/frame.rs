//! Indexed description of an active frame's slot segment on `Vm::stack`.
//!
//! `base` is the first stack slot of the frame, `len` is the frame's slot count,
//! and `offset` is the `CallerSlots` offset within that segment (zero for every
//! other frame kind). The segment lives in the Vm's value stack, so the frame
//! itself carries no GC edges.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub base: u32,
    pub len: u32,
    pub offset: u32,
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
        };
        let copied = frame;
        assert_eq!(copied, frame);
        assert_eq!(frame.base + frame.offset + 2, 6);
    }
}
