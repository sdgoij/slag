//! Helpers shared by the crate's own tests.
//!
//! Compiled only for tests (`#[cfg(test)] mod test_support` in `lib.rs`).

/// Overwrite the stack region below this frame.
///
/// A test that needs an object *unreachable* needs this, and the reason is
/// the collector's contract rather than a trick: the conservative scan reads
/// the words of `[sp, high)`, so a returned helper's words are inside the
/// window whenever a collection is called from deep enough below the frame
/// the helper was called from — which a collection running inside an eval
/// always is, and one called straight from a test frame is not. That makes
/// "an id-only helper is enough" true or false by call depth, which is not a
/// property a test should rest on. Writing junk over the region removes the
/// question: the junk is not a box address, whatever the window covers.
#[inline(never)]
pub(crate) fn scrub_stack(depth: usize) {
    let mut sink = [0usize; 1024];
    for (index, slot) in sink.iter_mut().enumerate() {
        *slot = 0x0BAD_0BAD_0000_0000usize.wrapping_add(index);
    }
    std::hint::black_box(&sink);
    if depth > 0 {
        scrub_stack(depth - 1);
    }
}
