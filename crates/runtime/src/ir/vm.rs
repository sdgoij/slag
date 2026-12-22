use super::*;

use crate::frame::{Frame, FrameArgsLoc};

/// Frame slots for small layouts live in a fixed inline array so a fast call
/// allocates nothing (the bench's simple-param functions are <= 16 slots);
/// larger layouts fall back to the heap. The array is the enum's largest
/// variant, so every `Frame` — and therefore every `Vm` — carries all 16 slots
/// even when it holds a `Vec`; the 8 -> 16 raise buys the leaf lane for call
/// shapes that used to allocate, at ~128 bytes of `Vm` footprint.
const INLINE_FRAME: usize = 16;

/// The value-stack cap: the maximum number of slots one activation may use. A
/// body's per-step stack effect is bounded by its [`CompiledBody::max_stack`],
/// so a single check at activation entry ([`Vm::check_value_stack`], called
/// from `run_inner` and the JIT entries) bounds every push the run makes,
/// throwing the same `RangeError` the native-stack guard throws instead of
/// letting a pathological body grow the stack without limit. It is also the
/// ceiling the JIT's compiled working region sizes itself to: `run_jit_body`
/// reserves `vm.stack` up to this cap, so no helper push can reallocate it and
/// the baked region pointer stays valid (`.notes/archive/perf/call-frame-plan.md` C0a,
/// mechanism 1). 64K slots (512 KB) is far beyond any real body's operand
/// depth and bounds the per-`Vm` reservation.
const MAX_VALUE_STACK: usize = 1 << 16;

/// Array literals above this element count take the incremental
/// `ArrayBegin`/`ArrayElement` lowering instead of the fused `ArrayFast`
/// create. `ArrayFast` needs one value-stack slot per element, so a literal
/// at the cap (the 2^16-entry Unicode tables in `test/staging/sm`) cannot
/// fit; the incremental form holds only the array plus the current element.
pub(crate) const ARRAY_FAST_MAX_ELEMENTS: usize = 1024;

/// The same-stack lane's depth bound (see `run_inner_impl`'s call arm): the
/// lane runs the callee in the driver's loop, so no native frame grows per
/// level and the value-stack guard is the only bound on runaway recursion. A
/// call site used to charge that guard two slots (`this`, `callee`) per level;
/// a shape that pushes only its arguments (a zero-frame, zero-arg call) would
/// otherwise never grow the stack and recurse until the heap is exhausted. This
/// keeps the same budget without the two dead slots.
const MAX_SAME_STACK_DEPTH: usize = MAX_VALUE_STACK / 2;

/// Whether `len + max_stack` exceeds the value-stack `cap` (the guard
/// predicate, extracted so it is testable without a `Vm`).
const fn value_stack_overflows(len: usize, max_stack: usize, cap: usize) -> bool {
    len.saturating_add(max_stack) > cap
}

#[cfg(test)]
mod value_stack_tests {
    use super::{MAX_VALUE_STACK, value_stack_overflows};

    #[test]
    fn guard_bounds_by_the_cap() {
        assert!(!value_stack_overflows(0, MAX_VALUE_STACK, MAX_VALUE_STACK));
        assert!(value_stack_overflows(1, MAX_VALUE_STACK, MAX_VALUE_STACK));
        assert!(!value_stack_overflows(13, 3, 16));
        assert!(value_stack_overflows(14, 3, 16));
    }
}

/// The leaf-inline cache site (Cut 35 slice 12): which per-call-site
/// cache, if any, the resolved leaf entry is written to on the first
/// call. `Global` (a stable global callee, validated by the global
/// object's generation), `Slot` (a frame-slot callee, validated by its
/// heap payload), or none (`CallFast`'s `[this, callee]` stack shape).
#[derive(Clone, Copy)]
pub(crate) enum LeafCacheSite {
    Global { name: crux::AtomId },
    Slot { index: usize, callee: Value },
    None,
}

/// The fast-path frame storage: an inline buffer for small layouts, a `Vec`
/// otherwise. Used by pooled, script, suspended, and top-level activations;
/// stack-carved activations use [`crate::frame::Frame`] instead.
#[derive(Clone, Debug)]
pub(crate) enum SlotFrame {
    Inline([Value; INLINE_FRAME]),
    Heap(Vec<Value>),
}

impl Trace for SlotFrame {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            SlotFrame::Inline(buf) => {
                for value in buf {
                    value.trace(visit);
                }
            }
            SlotFrame::Heap(vec) => vec.trace(visit),
        }
    }
}

impl SlotFrame {
    #[inline]
    fn get(&self, slot: usize) -> &Value {
        match self {
            SlotFrame::Inline(buf) => &buf[slot],
            SlotFrame::Heap(vec) => &vec[slot],
        }
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, slot: usize) -> &mut Value {
        match self {
            SlotFrame::Inline(buf) => &mut buf[slot],
            SlotFrame::Heap(vec) => &mut vec[slot],
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            SlotFrame::Inline(buf) => buf.len(),
            SlotFrame::Heap(vec) => vec.len(),
        }
    }

    #[inline]
    pub(crate) fn as_mut_ptr(&mut self) -> *mut Value {
        match self {
            SlotFrame::Inline(buf) => buf.as_mut_ptr(),
            SlotFrame::Heap(vec) => vec.as_mut_ptr(),
        }
    }
}

/// Where a stack frame carve reads its arguments from. `Stack` names a range
/// of already-live slots below the carve base (read by index as each frame
/// slot is written, so no borrow is held across the push).
#[derive(Clone, Copy)]
enum FrameArgs<'a> {
    Slice(&'a [Value]),
    Stack { start: usize, argc: usize },
}

impl FrameArgs<'_> {
    #[inline]
    fn argc(self) -> usize {
        match self {
            FrameArgs::Slice(args) => args.len(),
            FrameArgs::Stack { argc, .. } => argc,
        }
    }
}

/// Where the construct core reads its arguments from: an external slice (the
/// JIT's fused helper, a vector detached from `Vm::args`) or an existing range
/// on `Vm::stack` (the interpreter's stack-backed fast lanes).
#[derive(Clone, Copy)]
enum ConstructArgs<'a> {
    Slice(&'a [Value]),
    Stack { start: usize, argc: usize },
}

impl<'a> ConstructArgs<'a> {
    #[inline]
    fn len(self) -> usize {
        match self {
            ConstructArgs::Slice(args) => args.len(),
            ConstructArgs::Stack { argc, .. } => argc,
        }
    }

    #[inline]
    fn frame_args(self) -> FrameArgs<'a> {
        match self {
            ConstructArgs::Slice(args) => FrameArgs::Slice(args),
            ConstructArgs::Stack { start, argc } => FrameArgs::Stack { start, argc },
        }
    }

    #[inline]
    fn slice<'v>(self, vm: &'v Vm) -> &'v [Value]
    where
        'a: 'v,
    {
        match self {
            ConstructArgs::Slice(args) => args,
            ConstructArgs::Stack { start, argc } => &vm.stack[start..start + argc],
        }
    }

    #[inline]
    fn get<'v>(self, vm: &'v Vm, index: usize) -> Option<Value>
    where
        'a: 'v,
    {
        match self {
            ConstructArgs::Slice(args) => args.get(index).copied(),
            ConstructArgs::Stack { start, argc } => (index < argc).then(|| vm.stack[start + index]),
        }
    }
}

#[inline]
fn frame_index(index: usize) -> u32 {
    debug_assert!(index <= u32::MAX as usize, "frame index exceeds u32");
    index as u32
}

/// Apply the TDZ markers and the call arguments over a frame whose slots are
/// already `undefined`. Split from [`fill_frame_slots`] so the reuse path can
/// reset only the region the previous activation left behind: it grows its
/// `Vec` with `resize(.., Undefined)`, which already wrote the new tail, and
/// re-filling the whole slice there would write every slot twice.
fn fill_tdz_and_args(slots: &mut [Value], tdz_store: &[bool], arity: usize, args: &[Value]) {
    if tdz_store.iter().take(slots.len()).any(|&tdz| tdz) {
        for (index, &tdz) in tdz_store.iter().enumerate().take(slots.len()) {
            if tdz {
                slots[index] = Value::uninitialized();
            }
        }
    }
    let arity = arity.min(args.len()).min(slots.len());
    slots[..arity].copy_from_slice(&args[..arity]);
}

/// Fill `slots` (already the body's frame length) with the certified body's
/// initial state: `undefined` for params and `var`s, the TDZ marker for a
/// `let`/`const`, then the call arguments over the parameter prefix. Used by
/// the fresh-frame path, whose buffer starts uninitialized or zeroed.
fn fill_frame_slots(slots: &mut [Value], tdz_store: &[bool], arity: usize, args: &[Value]) {
    slots.fill(Value::Undefined);
    fill_tdz_and_args(slots, tdz_store, arity, args);
}

/// Build a certified body's frame: params in slots `0..arity` (source
/// order), `var`s undefined, `let`/`const` slots in the TDZ. Shared by
/// `Vm::setup_frame` and the Cut 25 leaf-inline (which swaps it in for the
/// duration of the leaf's run).
///
/// The no-TDZ case is the common one (params and `var`s), so it is a bulk
/// fill and a slice copy; the per-slot TDZ check only runs when the scope has
/// at least one `let`/`const` slot.
fn leaf_frame(scope: &ScopeInfo, args: &[Value]) -> SlotFrame {
    let arity = scope.arity.min(args.len());
    if scope.frame_size <= INLINE_FRAME {
        let mut buf = [Value::Undefined; INLINE_FRAME];
        fill_frame_slots(&mut buf, &scope.tdz_store, arity, args);
        SlotFrame::Inline(buf)
    } else {
        let mut slots = vec![Value::Undefined; scope.frame_size];
        fill_frame_slots(&mut slots, &scope.tdz_store, arity, args);
        SlotFrame::Heap(slots)
    }
}

/// An active for-of loop's iterator state: the generic iterator protocol,
/// or the fast index path over a plain Array with the stock `@@iterator`
/// (see [`crate::expr::for_of_begin`]). The fast path re-reads the array's
/// `length` and each element on every step — the stock Array iterator's
/// observable behavior (spec %ArrayIteratorPrototype%.next steps 5-7) —
/// without the iterator object, the per-element `next()` call, or the
/// result-object allocation.
#[derive(Debug)]
pub enum ForOfEntry {
    Generic(crate::expr::IteratorRecord),
    Fast { array: Value, index: usize },
}

/// Where the for-of protocol step's element lands (Cut 21): the value
/// stack (the general shape, followed by a separate bind step) or a frame
/// slot directly (the fused bind).
pub(crate) enum ForOfNextTarget {
    Stack,
    Slot(usize),
}

/// The outcome of advancing an active for-of entry: the next element, or
/// exhaustion (the entry and its boundary were popped).
pub(crate) enum ForOfAdvance {
    Element(Value),
    Done,
}

/// The scope-environment stack: a small inline buffer for the common
/// shallow nesting (a body env plus a couple of block/try envs), falling
/// back to a heap `Vec` for deeply nested scopes. The per-call `Vm`
/// previously allocated a one-element `Vec` here — a heap round-trip on
/// every call — so the base env now lands in the inline buffer instead.
#[derive(Debug)]
pub(crate) struct EnvStack {
    inline: [Option<EnvRef>; ENV_INLINE],
    heap: Vec<EnvRef>,
    /// Cut 68: `pub(crate)` so the JIT's eligibility-state offsets can read it.
    pub(crate) len: usize,
}

impl Trace for EnvStack {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for env in &self.inline {
            env.trace(visit);
        }
        self.heap.trace(visit);
    }
}

/// The inline capacity of [`EnvStack`] (the Vm is re-created per call, so
/// this is a direct size/alloc tradeoff; deep scopes spill to the heap).
const ENV_INLINE: usize = 8;

impl EnvStack {
    /// A stack holding only the body environment.
    fn with_base(env: EnvRef) -> Self {
        let mut inline = std::array::from_fn(|_| None);
        inline[0] = Some(env);
        Self {
            inline,
            heap: Vec::new(),
            len: 1,
        }
    }

    /// Re-point the stack at a fresh base, dropping the previous run's
    /// entries (the Vm pool reuses the stack across calls).
    pub(crate) fn reset(&mut self, base: EnvRef) {
        // Only the used inline slots hold a value (the tail is already `None`),
        // so clear just those: this runs on both sides of every nested call's
        // env swap, and clearing the whole array measured on call-dominated
        // workloads. The single-entry case (a body whose environment never
        // grew) needs no clear at all — slot 0 is overwritten below — and
        // spelling it out keeps LLVM from emitting an out-of-line `memset`
        // call for a one-slot store on the hottest call path.
        if self.len > 1 {
            for slot in self.inline.iter_mut().take(self.len.min(ENV_INLINE)) {
                *slot = None;
            }
        }
        self.heap.clear();
        self.inline[0] = Some(base);
        self.len = 1;
    }

    #[inline]
    pub(crate) fn push(&mut self, env: EnvRef) {
        if self.len < ENV_INLINE {
            self.inline[self.len] = Some(env);
        } else {
            self.heap.push(env);
        }
        self.len += 1;
    }

    #[inline]
    pub(crate) fn pop(&mut self) -> Option<EnvRef> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        if self.len < ENV_INLINE {
            self.inline[self.len].take()
        } else {
            self.heap.pop()
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Truncate to `depth` entries from the bottom.
    pub(crate) fn truncate(&mut self, depth: usize) {
        if depth >= self.len {
            return;
        }
        if depth >= ENV_INLINE {
            self.heap.truncate(depth - ENV_INLINE);
        } else {
            self.heap.clear();
            for slot in &mut self.inline[depth..ENV_INLINE] {
                *slot = None;
            }
        }
        self.len = depth;
    }

    /// The entry at `index` from the bottom.
    pub(crate) fn get(&self, index: usize) -> Option<&EnvRef> {
        if index < ENV_INLINE {
            self.inline[index].as_ref()
        } else {
            self.heap.get(index - ENV_INLINE)
        }
    }

    /// Drain every env's disposable resources, innermost first, into
    /// `resources` (spec 9.4.3: an error escaping the body disposes the
    /// active scopes' `using` resources in reverse registration order).
    fn drain_disposables(&self, resources: &mut Vec<crate::env::DisposableResource>) {
        for index in (0..self.len).rev() {
            if let Some(env) = self.get(index) {
                resources.extend(env.drain_disposable_resources().into_iter().rev());
            }
        }
    }
}

/// The binding a fused canonical loop reads, tests, and increments: a frame
/// slot, a declared top-level var, or (Cut 17) the VM accumulator — the
/// counter of a canonical loop whose body only reads it or assigns it in
/// statement position lives in `Vm::acc` for the loop's duration, so the
/// head and body never round-trip the frame/global per iteration (the V8
/// register-counter model).
#[derive(Debug, Clone, Copy)]
pub enum FastLoopVar {
    Slot(usize),
    Global(crux::AtomId),
    /// The dedicated `Vm::loop_counter` field (Cut 17/35 slice 21): the
    /// accumulator-path head's counter lives here, never in the frame or
    /// the register accumulator. The field is a raw `f64` (Cut 35 slice
    /// 22), so the acc-path gates must admit only Number inits and stores.
    Counter,
}

/// The right operand of a fused relational loop test (the `LIMIT` of
/// `for (i = 0; i < LIMIT; i++)`): a literal (the original `imm` shape), a
/// frame slot, or a declared global. The general path evaluates the limit
/// every iteration, so the fused head re-reads the binding each pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RelLimit {
    Imm(f64),
    Slot(usize),
    Global(crux::AtomId),
}

/// The source of a [`Step::FusedCompoundLocal`] loop update — the shapes a
/// certified loop's `counter op= rhs` takes: a literal, a frame slot, a
/// declared global, or the enclosing accumulator-path loop's counter (which
/// lives in `Vm::loop_counter` and never in the frame, so a nested loop's
/// `j += i` reads it from there).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CompoundRhs {
    Imm(f64),
    Slot(usize),
    Global(crux::AtomId),
    Counter,
}

pub(crate) struct FastLoopShape {
    pub(crate) var: FastLoopVar,
    pub(crate) loc: BindingLoc,
    pub(crate) name: crux::AtomId,
    pub(crate) op: BinaryOp,
    pub(crate) limit: RelLimit,
    pub(crate) inc: UpdateOp,
}

// The stack of Vms currently running bodies (GC-2): the active Vm is
// not in the pool, and its heap-buffered value stacks are invisible to
// the conservative native-stack scan, so a mid-execution collection
// must trace them precisely. Each entry also carries the compiled body
// the Vm is running — its steps embed literal `Value`s (script bodies are
// per-evaluation `Rc<CompiledBody>` locals, not `EcmaFunction.ir`).
// Nested calls stack multiple runs.
struct ActiveRun {
    vm: *const Vm,
    body: *const CompiledBody,
}
thread_local! {
    static ACTIVE_RUNS: std::cell::RefCell<Vec<ActiveRun>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// A body is being compiled: the compiler's `steps` Vec is the only
    /// reference to the literal `Value`s it embeds, and it is a heap buffer
    /// the collector cannot see — a mid-compile collection would sweep them.
    /// The compiled body becomes a root once the run starts.
    static COMPILING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The Vm of the innermost active run, when one is registered.
///
/// A host-originated call (a builtin callback, getter, or `apply`) runs while
/// the caller's activation is suspended inside a step or JIT helper, so the
/// caller Vm is alive and its state is quiescent until the helper returns.
/// The returned pointer is the `ACTIVE_RUNS` entry's address; re-entering a
/// nested activation through it mirrors the JIT helpers' `JitCallContext::vm`
/// raw-pointer discipline: the caller's Rust frame does not touch the Vm across
/// the helper call, and the nested lane saves and restores every field it
/// touches before returning to that frame. Callers must keep the re-entry
/// narrow (an idle activation, single realm, no debugger, stack headroom).
pub(crate) fn current_active_vm() -> Option<*mut Vm> {
    ACTIVE_RUNS.with(|stack| stack.borrow().last().map(|run| run.vm as *mut Vm))
}

/// Whether a body is currently being compiled: a collection then skips
/// allocations so the half-built `steps` buffer's literals are not swept.
pub(crate) fn is_compiling() -> bool {
    COMPILING.with(|compiling| compiling.get())
}

/// RAII: suppress collections for the duration of a compile.
pub(crate) struct CompilingGuard;
impl CompilingGuard {
    pub(crate) fn new() -> Self {
        COMPILING.with(|compiling| compiling.set(true));
        CompilingGuard
    }
}
impl Drop for CompilingGuard {
    fn drop(&mut self) {
        COMPILING.with(|compiling| compiling.set(false));
    }
}

/// Trace every Vm currently running a body and its compiled body (GC-2
/// root): the active Vms' heap buffers hold live values the stack scan
/// cannot see, and the compiled steps hold the body's literal `Value`s. A
/// JIT run's working region is on `vm.stack`, traced with the Vm.
pub(crate) fn trace_active_vms(visit: &mut dyn FnMut(crux::heap::GcAny)) {
    ACTIVE_RUNS.with(|stack| {
        for run in &*stack.borrow() {
            // SAFETY: an entry is pushed for the duration of a `run_inner`
            // or JIT call and popped before the Vm is returned to the pool
            // (the owned body is dropped with `current` at the same
            // return), so both are live and immobile while on the stack.
            unsafe {
                (&*run.vm).trace(visit);
                (&*run.body).trace(visit);
            }
        }
    });
}

/// Whether `function` is the callee the innermost active run is executing —
/// which includes an activation that runs inline on its caller's Vm (a
/// certified leaf, or a tail-call frame replacement) and therefore has no
/// execution context of its own.
pub(crate) fn is_running_activation(function: &Value) -> bool {
    ACTIVE_RUNS.with(|stack| {
        stack.borrow().last().is_some_and(|run| {
            // SAFETY: as in `trace_active_vms` — an entry is live and
            // immobile for the duration of its run.
            unsafe { &*run.vm }
                .activation
                .current_function
                .as_ref()
                .is_some_and(|current| crux::ops::same_value(current, function))
        })
    })
}

/// The caller of `function` on the innermost active Vm's activation chain —
/// the current activation plus the caller activations `save_scratch` saved for
/// every nested compiled or interpreter call — or `None` when the chain cannot
/// answer (`function` is not on it, or the innermost activation has no saved
/// caller because it runs on a pooled Vm whose caller lives on another Vm; the
/// caller then reads the execution-context stack). `Some(None)` is a real
/// answer: the caller is a top-level/script frame with no function.
pub(crate) fn active_activation_caller(function: &Value) -> Option<Option<Value>> {
    ACTIVE_RUNS.with(|stack| {
        let vm_ptr = stack.borrow().last().map(|run| run.vm)?;
        // SAFETY: as in `trace_active_vms` — an entry is live and immobile
        // for the duration of its run.
        let vm = unsafe { &*vm_ptr };
        let same = |candidate: Option<&Value>| {
            candidate.is_some_and(|current| crux::ops::same_value(current, function))
        };
        if same(vm.activation.current_function.as_ref()) {
            // The caller is the activation saved directly below the current
            // one; without one, this Vm cannot tell (a pooled activation's
            // caller is on another Vm).
            let caller = vm.saved_activations.last()?;
            return Some(caller.current_function);
        }
        let saved = &vm.saved_activations;
        for index in (0..saved.len()).rev() {
            if same(saved[index].current_function.as_ref()) {
                // The caller of `saved[index]` is the activation saved before
                // it; the outermost saved activation's caller is outside this
                // Vm (fall back to the contexts).
                if index == 0 {
                    return None;
                }
                return Some(saved[index - 1].current_function);
            }
        }
        None
    })
}

/// Root a JIT body running on `vm` (covering the vm's own state — its
/// frame, and its stack, which carries the working region) for the duration
/// of `f`: a helper the compiled code calls can allocate and trigger a
/// collection, and a heap value only that region references must survive
/// until the JIT stores or returns it.
pub(crate) fn with_jit_run<T>(vm: &Vm, body: &CompiledBody, f: impl FnOnce() -> T) -> T {
    ACTIVE_RUNS.with(|stack| {
        stack.borrow_mut().push(ActiveRun {
            vm: vm as *const Vm,
            body: body as *const CompiledBody,
        });
    });
    // A panic escaping `f` must still remove the entry: the host may catch it
    // (`ffi::guard`, the sweep) and collect on a body that was freed.
    let _guard = ActiveRunGuard;
    f()
}

/// An `ACTIVE_RUNS` registration held open for a leaf's window: the builtins'
/// leaf fast path (`apply`/`call`) runs a certified leaf on a Vm taken from
/// the pool — a buffer its `stack` holds that the precise tracer cannot see —
/// so a budget collection inside the body must trace it exactly like
/// `run_inner` would. A callback loop keeps one registration open across its
/// elements (`crate::builtins::function::CallbackVm`): the Vm is the same and
/// its stack is empty between calls, so the per-element push/pop pair (which
/// measured ~14 ns of a ~75 ns callback) is not worth paying.
///
/// The guard must be dropped before its Vm is returned to the pool —
/// `trace_active_vms` follows both pointers.
pub(crate) struct LeafRunGuard {
    vm: *const Vm,
}

impl LeafRunGuard {
    /// Register `vm` as running `body` until the guard drops.
    pub(crate) fn open(vm: *mut Vm, body: *const CompiledBody) -> Self {
        ACTIVE_RUNS.with(|stack| {
            stack.borrow_mut().push(ActiveRun { vm, body });
        });
        Self { vm }
    }

    /// Repoint the registration at another leaf body (the loop's callee
    /// changed). The entry is the top of the stack here: a run this guard
    /// covers has returned, and a nested run has popped its own entry.
    pub(crate) fn retarget(&mut self, body: *const CompiledBody) {
        ACTIVE_RUNS.with(|stack| {
            let mut runs = stack.borrow_mut();
            match runs.last_mut() {
                Some(last) if std::ptr::eq(last.vm, self.vm) => last.body = body,
                _ => debug_assert!(false, "a leaf run guard must be the top ACTIVE_RUNS entry"),
            }
        });
    }
}

impl Drop for LeafRunGuard {
    fn drop(&mut self) {
        ACTIVE_RUNS.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

/// Pops the `ACTIVE_RUNS` entry on every exit path, including unwinding.
struct ActiveRunGuard;

impl Drop for ActiveRunGuard {
    fn drop(&mut self) {
        ACTIVE_RUNS.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

/// The caller's per-activation `Vm` state a nested certified JIT run on the
/// shared `Vm` must neither observe nor clobber (see [`Vm::save_scratch`]): the
/// scratch registers (saved and reset to a fresh activation's values), the
/// caller's activation environment fields, `pause_ok`/`legacy_args`, and
/// class-field-initializer depth, the caller's `globals_unshadowed` verdict, and
/// the shared value/array-index/`var`-reference/class cursors (saved, and
/// truncated back on restore so a nested run's error path cannot leak an entry
/// into the caller).
///
/// The string builder is NOT in here: it is 72 bytes and active across a call
/// only for a `s += f(...)` append loop, so saving it by value put it in every
/// activation's copy. An active builder parks on `Vm::saved_builders` instead,
/// and `builder_saved` records that it did.
#[derive(Debug)]
pub(crate) struct VmScratch {
    /// The caller's `Agent::field_initializer_depth` at save (set by
    /// [`Vm::save_activation`]). A plain scalar with no GC edge, which is why
    /// this struct holds no `Trace` impl: the caller's activation lives on
    /// [`Vm::saved_activations`] (traced) so a collection during the nested run
    /// cannot sweep values reachable only through the saved activation.
    field_initializer_depth: usize,
    stack_len: usize,
    array_index_len: usize,
    var_ref_len: usize,
    class_len: usize,
    /// The caller's `args` vector length at save (the in-flight vector-call
    /// argument builder). A nested run appends entries above it; restore
    /// truncates whatever it left behind.
    args_len: usize,
    /// The caller's `args_base_stack` depth at save.
    args_base_len: usize,
    /// Whether [`Vm::save_scratch`] moved the caller's per-activation control
    /// state onto `Vm::saved_control` (the C1c isolation). When false, restore
    /// resets the shared `env_stack` only if the nested run changed it.
    control_saved: bool,
    /// The `env_stack` depth at save (C1c); restore skips the reset when an
    /// unchanged-depth run left the caller's base in place.
    env_len: usize,
    /// Whether the lane re-pointed `env_stack` at the callee's environment
    /// (`certified_call_inline`); restore must reset it to the caller's base
    /// even when the depth did not change.
    env_swapped: bool,
    /// Whether the caller's active string builder was moved onto
    /// `Vm::saved_builders` for the nested run.
    builder_saved: bool,
}

impl VmScratch {
    /// Mark that the lane re-pointed the shared `env_stack` at the callee's
    /// environment, so [`Vm::restore_scratch`] resets it to the caller's base.
    pub(crate) fn mark_env_swapped(&mut self) {
        self.env_swapped = true;
    }
}

/// C1c: the per-activation control state a nested compiled run (the self-call
/// and certified-callee lanes) takes off the shared `Vm` for its duration, so
/// the nested body observes none of the caller's `try`/for-of/for-in/
/// destructure/completion state and cannot pop or scan the caller's entries.
///
/// It lives on the `Vm` (`Vm::saved_control`), not in the caller's Rust frame:
/// the caller's state can hold live GC values (a `try` frame's env, an iterator
/// record, a thrown value), and a Rust local is invisible to the collector, so
/// a collection during the nested run would sweep them. [`Vm::trace`] walks it.
#[derive(Debug)]
pub(crate) struct SavedControl {
    try_stack: Vec<TryFrame>,
    pending: Vec<PendingControl>,
    /// Snapshots of `pending` taken when a finally body starts, keyed by the
    /// try statement's `handler` index: the stack length and the record this
    /// finally was draining. A nested finally's `restore` is skipped when it
    /// exits abruptly, so the snapshot is looked up by key rather than popped.
    /// `SaveCompletion` overwrites an entry on a re-entry.
    pending_saves: Vec<(usize, usize, Option<PendingControl>)>,
    thrown: Option<Value>,
    resume_abrupt: Option<ResumeAbrupt>,
    for_of_stepping: bool,
    async_for_of_stepping: bool,
    destructure_stepping: bool,
    for_in_stack: Vec<ForInState>,
    for_of_stack: Vec<ForOfEntry>,
    async_for_of_stack: Vec<crate::expr::IteratorRecord>,
    for_of_boundaries: Vec<(usize, usize)>,
    async_for_of_boundaries: Vec<(usize, usize)>,
    destructure_stack: Vec<crate::expr::IteratorRecord>,
    destructure_done: Vec<bool>,
    destructure_obj_stack: Vec<Value>,
    destructure_assign_keys: Vec<Value>,
    destructure_excluded: Vec<Vec<crux::property::PropertyKey>>,
    yield_star_stack: Vec<YieldStarState>,
    completion_stack: Vec<(Value, bool)>,
    list_stack: Vec<(Value, bool)>,
    pending_disposal: Option<PendingDisposal>,
    pending_catch_disposal: Option<(EnvRef, usize)>,
    env_stack: EnvStack,
}

impl Trace for SavedControl {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.try_stack.trace(visit);
        self.pending.trace(visit);
        for (_, _, top) in &self.pending_saves {
            if let Some(control) = top {
                control.trace(visit);
            }
        }
        self.thrown.trace(visit);
        self.resume_abrupt.trace(visit);
        for state in &self.for_in_stack {
            state.base.trace(visit);
            for (_, key) in state.keys.iter() {
                key.trace(visit);
            }
        }
        self.for_of_stack.trace(visit);
        self.async_for_of_stack.trace(visit);
        self.destructure_stack.trace(visit);
        self.destructure_obj_stack.trace(visit);
        self.destructure_assign_keys.trace(visit);
        self.yield_star_stack.trace(visit);
        for (value, _) in &self.completion_stack {
            value.trace(visit);
        }
        for (value, _) in &self.list_stack {
            value.trace(visit);
        }
        self.pending_disposal.trace(visit);
        if let Some((env, _)) = &self.pending_catch_disposal {
            env.trace(visit);
        }
        self.env_stack.trace(visit);
    }
}

/// A same-stack interpreter call frame: the caller's activation state for a
/// callee that the driver runs in the SAME `run_inner_impl` loop instead of a
/// nested `run_inner` activation (and thus a Rust recursion).
///
/// It stores what [`Vm::save_scratch`] holds plus the frame cursors. The
/// caller's activation is owned by [`Vm::saved_activations`] (traced), and the
/// scratch plus cursors here are scalar-only, so this frame has no GC edges of
/// its own.
#[derive(Debug)]
struct InlineCallFrame {
    scratch: VmScratch,
    /// The callee frame this activation pushed onto `Vm::frames`; popped when
    /// the activation returns to its caller.
    frame: Frame,
    arg_start: usize,
    below: usize,
    /// The caller's body when it was a tail-call replacement; `None` means the
    /// activation's original borrowed body.
    caller: Option<std::rc::Rc<CompiledBody>>,
    /// This frame was pushed by the register executor's in-loop self-call
    /// lane, which parks its resume op on [`Vm::reg_self_pcs`] instead of
    /// withdrawing to the driver. `pop_inline_call` pops that entry with it,
    /// so the driver's error unwind stays in step with the pc stack.
    in_loop_self: bool,
}

/// A per-Vm string builder for a planned `s += e` append loop.
/// Live only while the loop runs; holds copied UTF-16 units, so it has no GC
/// edges and needs no tracing. `owner` keys it to the accumulator slot so a
/// nested loop (which finds `builder` occupied and runs generic) cannot
/// disturb it.
#[derive(Debug)]
#[repr(C)]
pub(crate) struct Builder {
    pub(crate) owner: usize,
    pub(crate) enabled: bool,
    /// The compiled 1-unit append fast path's cache: the last 1-unit operand
    /// appended (`rhs_bits` = its handle bits, `rhs_unit` = the code unit,
    /// `rhs_ok` = a valid entry). A loop-invariant `s += x` reuses it with no
    /// string decode. Populated by `builder_try_append`.
    pub(crate) rhs_ok: bool,
    pub(crate) rhs_unit: u16,
    pub(crate) rhs_bits: u64,
    /// The append cursor: `buf` points into `storage`'s allocation, `len`
    /// units are live, `cap` is the allocation's capacity. These explicit
    /// `#[repr(C)]` fields give the compiled fast path stable offsets (the
    /// `Vec`'s own `ptr`/`cap`/`len` order is a compiler-internal detail); the
    /// helpers keep `storage.len` in sync with `len`.
    pub(crate) buf: *mut u16,
    pub(crate) len: usize,
    pub(crate) cap: usize,
    pub(crate) storage: Vec<u16>,
}

impl Builder {
    const fn inactive() -> Builder {
        Builder {
            owner: usize::MAX,
            enabled: false,
            rhs_ok: false,
            rhs_unit: 0,
            rhs_bits: 0,
            buf: std::ptr::null_mut(),
            len: 0,
            cap: 0,
            storage: Vec::new(),
        }
    }

    /// Re-point `buf`/`len`/`cap` at `storage` (after any reserve/realloc).
    fn sync_cursor(&mut self) {
        self.buf = self.storage.as_mut_ptr();
        self.cap = self.storage.capacity();
        self.len = self.storage.len();
    }

    /// Make `storage`'s length match the append cursor: the `len` units were
    /// initialized by the raw appends, and `len <= capacity`.
    fn sync_storage_len(&mut self) {
        // SAFETY: every unit below `len` has been written; the capacity check
        // before each append keeps `len` within the allocation.
        unsafe {
            self.storage.set_len(self.len);
        }
    }
}

/// The live units of a builder (empty when nothing is buffered).
fn builder_slice(builder: &Builder) -> &[u16] {
    if builder.len == 0 {
        &[]
    } else {
        // SAFETY: `buf`/`len` describe initialized units owned by `storage`.
        unsafe { std::slice::from_raw_parts(builder.buf, builder.len) }
    }
}

/// The resolved slot run of a fixed-shape environment, cached on the Vm for
/// the compiled context-slot reads: `key` is the environment the run was
/// resolved from (traced, so the box — and the transparent chain above it that
/// the walk skipped — stays alive), `cursor` the address of that record's
/// `slots` cell, and `len` the run's width.
///
/// The compiled read compares the LIVE environment against `key` and re-loads
/// the cursor, so the cache never needs invalidating: a fresh activation, a
/// `with` block, a non-fixed-shape environment, or a record that materialized
/// back into `bindings` (which nulls the cursor) simply misses and falls back
/// to the helper (which refreshes the cache).
#[derive(Debug, Clone, Copy)]
pub(crate) struct SlotRun {
    pub key: Option<EnvRef>,
    pub cursor: *const std::cell::Cell<*mut Value>,
    pub len: usize,
}

impl SlotRun {
    pub(crate) const EMPTY: SlotRun = SlotRun {
        key: None,
        cursor: std::ptr::null(),
        len: 0,
    };
}

impl Trace for SlotRun {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.key.trace(visit);
    }
}

/// The cold per-activation state, allocated only when a feature that needs it
/// actually runs (destructuring, suspending class evaluation, `yield*`,
/// pending-control snapshots, parked builders/control state, pauses, scope
/// disposal). Keeping the whole set behind one optional box lets [`Vm::reset`]
/// drop it with one store instead of clearing a dozen vectors on every run.
#[derive(Debug, Default)]
pub(crate) struct VmCold {
    pub(crate) pending_saves: Vec<(usize, usize, Option<PendingControl>)>,
    pub(crate) destructure_done: Vec<bool>,
    pub(crate) destructure_obj_stack: Vec<Value>,
    pub(crate) destructure_assign_keys: Vec<Value>,
    pub(crate) destructure_excluded: Vec<Vec<crux::property::PropertyKey>>,
    pub(crate) yield_star_stack: Vec<YieldStarState>,
    pub(crate) class_stack: Vec<ClassEvalState>,
    pub(crate) saved_builders: Vec<Builder>,
    pub(crate) saved_control: Vec<SavedControl>,
    pub(crate) pending_disposal: Option<PendingDisposal>,
    pub(crate) pending_catch_disposal: Option<(EnvRef, usize)>,
    pub(crate) pause_site: Option<PauseSite>,
    pub(crate) pending_throw: Option<JsError>,
}

impl VmCold {
    pub(crate) fn is_empty(&self) -> bool {
        self.pending_saves.is_empty()
            && self.destructure_done.is_empty()
            && self.destructure_obj_stack.is_empty()
            && self.destructure_assign_keys.is_empty()
            && self.destructure_excluded.is_empty()
            && self.yield_star_stack.is_empty()
            && self.class_stack.is_empty()
            && self.saved_builders.is_empty()
            && self.saved_control.is_empty()
            && self.pending_disposal.is_none()
            && self.pending_catch_disposal.is_none()
            && self.pause_site.is_none()
            && self.pending_throw.is_none()
    }
}

impl Trace for VmCold {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for (_, _, top) in &self.pending_saves {
            if let Some(control) = top {
                control.trace(visit);
            }
        }
        self.destructure_obj_stack.trace(visit);
        self.destructure_assign_keys.trace(visit);
        self.yield_star_stack.trace(visit);
        self.class_stack.trace(visit);
        self.saved_control.trace(visit);
        self.pending_disposal.trace(visit);
        if let Some((env, _)) = &self.pending_catch_disposal {
            env.trace(visit);
        }
        if let Some(error) = &self.pending_throw {
            error.value.trace(visit);
        }
    }
}

// Test-only per-thread count of completed nested-construct activations, so a
// test can prove the construct lane ran rather than the pooled funnel (the
// pool length alone cannot tell: a derived `super()` legitimately borrows a
// pooled Vm for the superclass construct).
#[cfg(test)]
thread_local! {
    static TEST_NESTED_CONSTRUCTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn test_nested_construct_count() -> u64 {
    TEST_NESTED_CONSTRUCTS.with(|cell| cell.get())
}

/// The current activation's per-call state: its registers, completion,
/// environment bindings, and run flags. Nested lanes still save and restore it
/// through [`Vm::save_scratch`] and [`Vm::restore_scratch`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct Activation {
    pub(crate) ip: usize,
    /// The register executor's accumulator: the implicit result register of
    /// the leaf ops and the register-loop bodies (`RunRegBody` clobbers it
    /// freely — it is NOT the loop counter since Cut 35 slice 21). Callers
    /// that need a value across a register run save it.
    pub(crate) acc: Value,
    /// The fused canonical loop's counter (Cut 17; dedicated field, Cut 35
    /// slice 21; raw `f64` since Cut 35 slice 22): the loop head and the
    /// body's redirected reads/writes touch only this field, so the counter
    /// never round-trips the frame/global — or the accumulator — per
    /// iteration. Only the `FastLoop*`/`PushAcc`/`PopAcc`/`IncAcc`/`DecAcc`
    /// steps and the `LoadCounter` op read or write it; every other step
    /// uses the value stack or the accumulator, so the counter survives
    /// arbitrary body code between head dispatches without a save/restore.
    /// The raw f64 is sound because the acc-path compile gates admit only
    /// Number values — the loop init (`for_init_counter_number`) and the
    /// body's statement-position `counter = expr` (`expr_is_number`) must
    /// be provably Number — so the head's test and increment are plain
    /// float ops, never the Value round-trip.
    ///
    /// `pub(crate)` because the JIT exposes its offset (`ACT_LOOP_COUNTER_OFFSET`)
    /// and a compiled guard's deopt path restores it.
    pub(crate) loop_counter: f64,
    /// Route B: the loop-carried Number slot (see `LeafOp::BinStoreNum`): a
    /// single f64 scratch, seeded by `Step::FastLoopBind` and written back by
    /// `Step::FastLoopStore`. Raw f64 is sound for the same reason
    /// `loop_counter` is — the compile-time plan admits only proven-Number
    /// slots with proven-Number RMWs.
    pub(crate) loop_num: f64,
    pub(crate) completion: Value,
    /// Whether the statement-completion register holds an empty completion
    /// (spec 6.2.2.3): no value-producing statement has run since the last
    /// reset. Only the top-level script path observes it.
    pub(crate) completion_is_empty: bool,
    /// The pending `switch` discriminant (spec 13.12.11 case-block
    /// evaluation), as a raw `Value` so the compiled `SwitchTest` can read it
    /// with one load; `switch_disc_set` is the presence bit the interpreter and
    /// the helper check (`switch (undefined)` has a real `undefined`
    /// discriminant, so the value cannot carry a sentinel).
    pub(crate) switch_disc: Value,
    /// Whether [`Activation::switch_disc`] holds a pending `switch`'s discriminant (the
    /// compiled `SwitchDisc` sets it in machine code).
    pub(crate) switch_disc_set: bool,
    /// An upstream `?.` short-circuited: the rest of the chain (keys, args,
    /// further links) must not evaluate, and the chain is `undefined` (spec
    /// 13.4.3). Cleared when the outermost chain node finishes.
    pub(crate) chain_short: bool,
    pub(crate) lexical_env: EnvRef,
    /// The certified body's capture context (Cut 3 continuation): the env
    /// holding the body's captured bindings, fixed for the run. The
    /// per-iteration loop machinery copies fresh head bindings from it.
    pub(crate) body_context: Option<EnvRef>,
    /// Cut 47: the closure whose body is running on this Vm, when it is an
    /// ordinary ECMAScript function entered through `run_compiled_body`
    /// (set at entry, and by `tail_prepare_ordinary` on a frame
    /// replacement). The JIT's `TailCallSelfCheck` machine code compares the
    /// resolved callee against this value to recognize a global-name
    /// self-tail-call at runtime (the name could have been reassigned).
    pub(crate) current_function: Option<Value>,
    pub(crate) strict: bool,
    /// Whether this activation may stop at a debug point. Only the starters
    /// that can park and resume the activation set it (a script run, and a
    /// call the pause ticket named); everything else leaves it false, so a
    /// debug point there defers rather than unwinding state no one can
    /// restore (`.notes/chromium-facade.md` section 14.4).
    pub(crate) pause_ok: bool,
    /// Where the active legacy (non-stack-carved) activation's arguments
    /// live. Stack-carved frames record their own location in
    /// [`Frame::args`]; this field only serves pooled and legacy activations
    /// (`setup_certified_frame`, `ordinary_construct`, tail replacement),
    /// whose arguments are copied to the bottom of `vm.stack` and read through
    /// the same stack-range helper as a carved frame.
    pub(crate) legacy_args: FrameArgsLoc,
    /// Cut 36 mirror: whether the running context's env chain is exactly the
    /// global env (no intermediate envs), computed at run entry and valid
    /// only while the body adds no envs mid-run (`CompiledBody::env_constant`
    /// gates the `LoadIdent` fast path on it). Mirrors the JIT's
    /// `JitCallContext::globals_unshadowed`.
    /// Whether every name this body reads through the env chain resolves at
    /// the global environment record for the whole run (`LoadIdent`'s cell
    /// probe and the LICM guard gate on it). Computed once at run entry by
    /// [`Vm::global_reads_are_unshadowed`]. Mirrors the JIT's
    /// `JitCallContext::globals_unshadowed`.
    pub(crate) globals_unshadowed: bool,
    /// Where a register program resumes after a call op withdrew an
    /// activation: the op index to re-enter at, recorded when the run
    /// suspends and consumed by the next entry. It rides a `VmScratch` like
    /// the other per-activation registers, so a nested run on this Vm (the
    /// certified-callee lane) neither observes nor clobbers the caller's
    /// record, and the same-stack frame's pop restores it.
    pub(crate) reg_resume: Option<u32>,
    /// Set when a compiled core-JIT activation guard deopted and restored
    /// `ip`/the operand stack for the core interpreter. The run stays on the
    /// core interpreter for the rest of this activation, bypassing both the
    /// compiled entry and the shared register-program path.
    pub(crate) core_deopt: bool,
}

impl Activation {
    /// The fresh activation a new (or reset) `Vm` starts with.
    pub(crate) fn base(lexical_env: EnvRef, strict: bool) -> Self {
        Self {
            ip: 0,
            acc: Value::Undefined,
            loop_counter: 0.0,
            loop_num: 0.0,
            completion: Value::Undefined,
            completion_is_empty: true,
            switch_disc: Value::Undefined,
            switch_disc_set: false,
            chain_short: false,
            lexical_env,
            body_context: None,
            current_function: None,
            strict,
            pause_ok: false,
            legacy_args: FrameArgsLoc::None,
            globals_unshadowed: false,
            reg_resume: None,
            core_deopt: false,
        }
    }

    /// Reset every register the caller must not leak into a nested run while
    /// keeping the inheritable env/identity fields in place.
    pub(crate) fn reset_for_nested(&mut self) {
        self.ip = 0;
        self.acc = Value::Undefined;
        self.loop_counter = 0.0;
        self.loop_num = 0.0;
        self.completion = Value::Undefined;
        self.completion_is_empty = true;
        self.switch_disc = Value::Undefined;
        self.switch_disc_set = false;
        self.chain_short = false;
        self.reg_resume = None;
        self.core_deopt = false;
    }
}

impl Trace for Activation {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.acc.trace(visit);
        self.completion.trace(visit);
        self.switch_disc.trace(visit);
        self.lexical_env.trace(visit);
        self.body_context.trace(visit);
        self.current_function.trace(visit);
    }
}

#[derive(Debug)]
pub struct Vm {
    pub(crate) activation: Activation,
    /// The caller activations moved aside by [`Vm::save_scratch`], LIFO. They
    /// hold live GC values (`acc`, `completion`, `switch_disc`, the activation
    /// envs, and `current_function`), so they live on the traced `Vm` rather
    /// than in a caller's Rust-local [`VmScratch`].
    pub(crate) saved_activations: Vec<Activation>,
    pub stack: Vec<Value>,
    /// The activation-granularity value-stack cap (see [`MAX_VALUE_STACK`]): an
    /// activation whose `max_stack` would push `stack` past this throws a
    /// `RangeError` before its first slot. A field rather than a bare constant
    /// so a test can lower it.
    pub(crate) stack_cap: usize,
    /// The legacy fast-path frame (Cut 3): named-binding slots for the active
    /// body on pooled, script, suspended, and top-level activations. Empty on
    /// the environment path.
    pub(crate) frame: SlotFrame,
    /// The stack-carved frame stack: each entry indexes the active frame's
    /// slots on [`Vm::stack`]. When non-empty, the top frames `frame_get`/
    /// `frame_get_mut` (the caller's frame is preserved below a nested lane's
    /// frame, so pop restores it exactly). Empty means frame access resolves
    /// against the legacy [`Vm::frame`] buffer.
    pub(crate) frames: Vec<Frame>,
    /// Temporary offset for the legacy [`Vm::frame`] buffer while no
    /// stack-carved frame is installed (the `CallerSlots` offset of a leaf
    /// whose caller is a legacy frame). Zero for every other activation.
    legacy_frame_offset: usize,
    pub args: Vec<Value>,
    pub(crate) env_stack: EnvStack,
    /// The capture-context slot run a compiled `LoadContextSlot` at depth 0
    /// reads (keyed by `body_context.unwrap_or(lexical_env)`), and the
    /// per-iteration run (`LoadPerIteration`, keyed by `lexical_env`). Both are
    /// only consulted on an exact key match; a miss re-resolves through the
    /// helper. See [`SlotRun`].
    pub(crate) ctx_run: SlotRun,
    pub(crate) lex_run: SlotRun,
    /// The running context's realm global object, resolved on first access
    /// and reused for the whole body run (a body's realm cannot change while
    /// its own steps run — nested calls push their own contexts). Avoids the
    /// per-access context-stack walk and handle clone.
    pub(crate) global: Option<Handle<crux::object::JsObject>>,
    pub try_stack: Vec<TryFrame>,
    /// Pending control transfers awaiting their finally (a stack: nested
    /// finallys push their own pending instead of overwriting an outer one).
    pub pending: Vec<PendingControl>,
    pub thrown: Option<Value>,
    pub resume_abrupt: Option<ResumeAbrupt>,
    /// Whether the innermost for-of is stepping its iterator (`ForOfNext`):
    /// a `next()` error propagates without closing the iterator (spec
    /// 14.7.6.2 uses `?`), unlike a body or head-binding error.
    pub for_of_stepping: bool,
    /// Whether the innermost for-await-of is awaiting its `next()` promise
    /// (`AsyncForOfNext`): a rejection propagates without closing the
    /// iterator — the close is only for body abrupt completions (spec
    /// 14.7.5.5), and the AsyncFromSyncIterator continuation already closed
    /// an underlying sync iterator on a rejected value.
    pub async_for_of_stepping: bool,
    /// Whether the innermost destructure is stepping its iterator
    /// (`DestructureNext`): an abrupt step leaves the iterator open.
    pub destructure_stepping: bool,
    /// In-progress for-in enumerations: the (prototype-level, key) pairs and
    /// the enumerated base object, so a key deleted during enumeration can be
    /// re-checked against its own level at visit time (spec
    /// EnumerateObjectProperties).
    pub for_in_stack: Vec<ForInState>,
    pub for_of_stack: Vec<ForOfEntry>,
    pub async_for_of_stack: Vec<crate::expr::IteratorRecord>,
    /// The `(top, end)` step span of each active for-of/for-await-of loop: a
    /// `break`/`continue` whose target lies outside the span leaves the loop,
    /// so its iterator must close (the compiled `ForOfClose` is skipped).
    pub for_of_boundaries: Vec<(usize, usize)>,
    pub async_for_of_boundaries: Vec<(usize, usize)>,
    pub destructure_stack: Vec<crate::expr::IteratorRecord>,
    /// A call step's activation withdrawn by `fast_call_core`'s general path
    /// (see [`PendingCall`]): `run_inner_impl` performs it with the dispatch
    /// frame popped. `None` whenever a step is dispatching, and always `None`
    /// on a Vm that is idle or between bodies.
    pending_call: Option<PendingCall>,
    /// Cut 45: the next body of a JIT tail-call chain — a compiled body's
    /// `tail_call` helper replaced the frame (via `tail_prepare_ordinary`)
    /// and stashed the callee's body here; `run_compiled_body` loops on it
    /// with the same Vm, so a deep TCO chain never grows the native stack.
    /// The Rc is also in `ecma_functions` (the callee is registered), so its
    /// literal `Value`s are already rooted and this field needs no tracing.
    pub(crate) tail_replaced: Option<std::rc::Rc<crate::ir::CompiledBody>>,
    /// The active string builder for a planned `s += e` append loop (see
    /// [`Builder`]). `owner == usize::MAX` outside such a loop.
    pub(crate) builder: Builder,
    /// Completion-register saves for the `finally` blocks currently running
    /// (nested finallys push in order).
    pub(crate) completion_stack: Vec<(Value, bool)>,
    /// Completion-state saves for the statement lists currently running
    /// (nested blocks/try bodies push in order).
    pub(crate) list_stack: Vec<(Value, bool)>,
    /// Pre-resolved `var` declaration references awaiting their initializer's
    /// value (spec 14.3.2 step 2).
    pub(crate) var_ref_stack: Vec<crate::context::Reference>,
    /// The next element index of each in-progress array literal (nested
    /// literals push in order); the length is set once at `ArrayEnd`.
    pub(crate) array_index_stack: Vec<usize>,
    /// The argument-vector boundary of each in-progress call (nested calls
    /// push in order); the call step pops it and takes the appended slice.
    pub(crate) args_base_stack: Vec<usize>,
    /// Same-stack interpreter call frames: the callers of bodies the driver is
    /// currently running in one `run_inner_impl` loop (see
    /// [`InlineCallFrame`]). Empty whenever no such call is open.
    inline_calls: Vec<InlineCallFrame>,
    /// Resume points of the register executor's in-loop self-calls (see
    /// `run_leaf_ops`): each entry is the op a caller continues at when the
    /// matching self-call returns. Plain `u32`s with no GC edges, so no trace.
    /// It persists across a withdrawn (non-self) call for the same reason the
    /// frames do: activations nest LIFO.
    reg_self_pcs: Vec<u32>,
    /// Cold per-activation state (see [`VmCold`]), allocated only when used.
    cold: Option<Box<VmCold>>,
    /// The preserve-floor of the current nested activation (see
    /// [`NestedFloor`]): present while a nested lane runs a body whose steps
    /// include a tail-call frame replacement.
    nested_floor: Option<NestedFloor>,
}

/// The shared-`Vm` state a nested activation's tail-call frame replacement
/// must preserve instead of clearing (the nested counterpart of `Vm::reset`):
/// the outer activations' value-stack and vector prefixes and their parked
/// same-stack frames. Captured when the nested lane starts an activation whose
/// body contains a tail-call step; plain lengths with no GC edges, so nothing
/// here is traced.
#[derive(Debug, Clone, Copy)]
struct NestedFloor {
    stack_floor: u32,
    frames_len: u32,
    array_index_len: u32,
    var_ref_len: u32,
    class_len: u32,
    args_len: u32,
    args_base_len: u32,
    inline_calls_len: u32,
    saved_activations_len: u32,
    reg_self_pcs_len: u32,
}

impl NestedFloor {
    fn capture(vm: &Vm, stack_floor: usize) -> Self {
        let len_u32 = |len: usize| u32::try_from(len).unwrap_or(u32::MAX);
        Self {
            stack_floor: len_u32(stack_floor),
            frames_len: len_u32(vm.frames.len()),
            array_index_len: len_u32(vm.array_index_stack.len()),
            var_ref_len: len_u32(vm.var_ref_stack.len()),
            class_len: len_u32(vm.cold().map_or(0, |cold| cold.class_stack.len())),
            args_len: len_u32(vm.args.len()),
            args_base_len: len_u32(vm.args_base_stack.len()),
            inline_calls_len: len_u32(vm.inline_calls.len()),
            saved_activations_len: len_u32(vm.saved_activations.len()),
            reg_self_pcs_len: len_u32(vm.reg_self_pcs.len()),
        }
    }
}

impl Trace for Vm {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.stack.trace(visit);
        self.frame.trace(visit);
        self.args.trace(visit);
        self.activation.trace(visit);
        for activation in &self.saved_activations {
            activation.trace(visit);
        }
        self.env_stack.trace(visit);
        self.ctx_run.trace(visit);
        self.lex_run.trace(visit);
        self.global.trace(visit);
        self.try_stack.trace(visit);
        self.pending.trace(visit);
        self.thrown.trace(visit);
        self.resume_abrupt.trace(visit);
        // The suspended-loop/iteration stacks hold live values and iterator
        // records across a suspension (a pooled Vm is reset before reuse, so
        // tracing an idle Vm's empty stacks is a no-op).
        for state in &self.for_in_stack {
            state.base.trace(visit);
            for (_, key) in state.keys.iter() {
                key.trace(visit);
            }
        }
        self.for_of_stack.trace(visit);
        self.async_for_of_stack.trace(visit);
        self.destructure_stack.trace(visit);
        for (value, _) in &self.completion_stack {
            value.trace(visit);
        }
        for (value, _) in &self.list_stack {
            value.trace(visit);
        }
        self.var_ref_stack.trace(visit);
        self.pending_call.trace(visit);
        self.frames.trace(visit);
        if let Some(cold) = &self.cold {
            cold.trace(visit);
        }
    }
}

impl Trace for ForOfEntry {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            ForOfEntry::Generic(iterator) => iterator.trace(visit),
            ForOfEntry::Fast { array, .. } => array.trace(visit),
        }
    }
}

impl Trace for YieldStarState {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.iterator.trace(visit);
        self.received.trace(visit);
    }
}

impl Trace for ClassEvalState {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.class_env.trace(visit);
        self.class_private_env.trace(visit);
        self.outer_private_env.trace(visit);
        self.outer_env.trace(visit);
        self.heritage.trace(visit);
    }
}

impl Trace for DisposalResume {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let DisposalResume::DeliverCatch { saved_env, .. } = self {
            saved_env.trace(visit);
        }
    }
}

impl Trace for PendingDisposal {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.resources.trace(visit);
        self.completion.trace(visit);
        self.resume.trace(visit);
    }
}

/// The per-class-definition state while the resumable VM evaluates a
/// suspending heritage or computed element names.
#[derive(Debug)]
pub struct ClassEvalState {
    pub class_env: EnvRef,
    pub class_private_env: crux::handle::Handle<crate::context::PrivateEnvironment>,
    pub outer_private_env: Option<crux::handle::Handle<crate::context::PrivateEnvironment>>,
    pub outer_env: EnvRef,
    pub heritage: Option<Value>,
    /// The enclosing strictness, restored at `ClassFinish`.
    pub saved_strict: bool,
}

/// The per-`yield*` delegation state.
#[derive(Debug)]
pub struct YieldStarState {
    pub iterator: crate::expr::IteratorRecord,
    pub received: Value,
    /// Whether the current delegation pass was resumed with a return
    /// completion: a done result then completes the body with a return
    /// completion of its value instead of continuing (spec 15.5.5 return
    /// case step viii).
    pub resumed_return: bool,
}

/// An in-flight scope disposal (spec 9.4.3 DisposeResources): the remaining
/// resources in disposal order, the completion being folded, and how to
/// resume once the stack drains.
#[derive(Debug)]
pub struct PendingDisposal {
    pub resources: Vec<crate::env::DisposableResource>,
    pub index: usize,
    pub completion: Completion,
    pub resume: DisposalResume,
}

/// How a finished scope disposal delivers its folded completion.
#[derive(Debug)]
pub enum DisposalResume {
    /// Scope-exit style: a normal completion continues at the current ip; a
    /// throw propagates through the handler table.
    ApplyCompletion,
    /// The try-catch path: the folded value is delivered to the catch (the
    /// `CatchBind` step re-runs with `self.thrown` set and the env stack
    /// restored).
    DeliverCatch { saved_env: EnvRef, env_depth: usize },
}

/// Whether a binary/unary step whose operand(s) are Numbers skips the
/// `RootScope`: a Number is not a GC edge, and no numeric op allocates it
/// away, so the scope would preserve nothing. `SLAG_SKIP_NUMERIC_ROOTS=0`
/// restores the unconditional root for a same-binary A/B.
pub(crate) fn skip_numeric_roots() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SLAG_SKIP_NUMERIC_ROOTS").map_or(true, |v| v != "0"))
}

/// Whether `fast_fresh_store` may answer "absent" from a vector-free
/// receiver's shape alone (`SLAG_DEFINE_FAST=0` restores the property-vector
/// re-scan for a same-binary A/B; see `.notes/property-program.md`).
fn define_fast() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SLAG_DEFINE_FAST").map_or(true, |v| v != "0"))
}

impl Vm {
    /// The cold per-activation state, if any feature has created it.
    #[inline]
    pub(crate) fn cold(&self) -> Option<&VmCold> {
        self.cold.as_deref()
    }

    /// Mutable access to the cold state when it exists. Read sites that can
    /// treat an absent state as empty use this; creation sites use
    /// [`ensure_cold`](Self::ensure_cold).
    #[inline]
    pub(crate) fn cold_mut(&mut self) -> Option<&mut VmCold> {
        self.cold.as_deref_mut()
    }

    /// The cold state, allocated on first use.
    #[cold]
    #[inline(never)]
    pub(crate) fn ensure_cold(&mut self) -> &mut VmCold {
        self.cold
            .get_or_insert_with(|| Box::new(VmCold::default()))
            .as_mut()
    }

    pub fn new(lexical_env: EnvRef, strict: bool) -> Self {
        Self {
            activation: Activation::base(lexical_env, strict),
            saved_activations: Vec::new(),
            stack: Vec::new(),
            stack_cap: MAX_VALUE_STACK,
            frame: SlotFrame::Inline(std::array::from_fn(|_| Value::Undefined)),
            frames: Vec::new(),
            legacy_frame_offset: 0,
            args: Vec::new(),
            env_stack: EnvStack::with_base(lexical_env),
            ctx_run: SlotRun::EMPTY,
            lex_run: SlotRun::EMPTY,
            global: None,
            try_stack: Vec::new(),
            pending: Vec::new(),
            thrown: None,
            resume_abrupt: None,
            for_of_stepping: false,
            async_for_of_stepping: false,
            destructure_stepping: false,
            for_in_stack: Vec::new(),
            for_of_stack: Vec::new(),
            async_for_of_stack: Vec::new(),
            for_of_boundaries: Vec::new(),
            async_for_of_boundaries: Vec::new(),
            destructure_stack: Vec::new(),
            builder: Builder::inactive(),
            completion_stack: Vec::new(),
            list_stack: Vec::new(),
            var_ref_stack: Vec::new(),
            array_index_stack: Vec::new(),
            args_base_stack: Vec::new(),
            pending_call: None,
            tail_replaced: None,
            inline_calls: Vec::new(),
            reg_self_pcs: Vec::new(),
            cold: None,
            nested_floor: None,
        }
    }

    /// The per-activation scratch registers a nested certified run on the
    /// shared `Vm` must neither observe nor clobber (the JIT's self-call and
    /// certified-callee lanes): the `ip` span, the register-executor
    /// accumulator and its counter/Numbers, the string builder, the
    /// statement-completion register, and the `switch`/optional-chain control
    /// flags. [`Vm::save_scratch`] saves and resets them; [`Vm::restore_scratch`]
    /// puts the caller's back.
    #[inline]
    pub(crate) fn save_scratch(&mut self) -> VmScratch {
        // Read the caller's control verdict BEFORE swapping: taking it out
        // afterwards would observe the fresh activation.
        let control_saved = self.has_control_state();
        let builder_saved = self.builder.owner != usize::MAX;
        if builder_saved {
            let builder = std::mem::replace(&mut self.builder, Builder::inactive());
            self.ensure_cold().saved_builders.push(builder);
        }
        self.saved_activations.push(self.activation);
        self.activation.reset_for_nested();
        let scratch = VmScratch {
            field_initializer_depth: 0,
            stack_len: self.stack.len(),
            array_index_len: self.array_index_stack.len(),
            var_ref_len: self.var_ref_stack.len(),
            class_len: self.cold().map_or(0, |cold| cold.class_stack.len()),
            args_len: self.args.len(),
            args_base_len: self.args_base_stack.len(),
            control_saved,
            env_len: self.env_stack.len(),
            env_swapped: false,
            builder_saved,
        };
        // C1c: only the caller's `env_stack` can be lost — a lane callee is a
        // compiled body whose list/completion wrappers are no-ops and whose
        // gate excludes every other control-stack producer (see
        // `has_control_state`), so a caller deeper than its body env is the
        // sole case that must be taken off the live stack. The state is stored
        // on the `Vm` (traced), not in a Rust local, because an env holds live
        // GC values and a nested run may allocate. The move is outlined into a
        // cold helper so this hot path stays small enough to inline.
        if control_saved {
            self.save_control_state();
        }
        scratch
    }

    /// A pointer to the live activation block (the JIT reads activation fields
    /// through `JitCallContext::activation`). Stable because the `Vm` does not
    /// move while an activation runs; null is never returned.
    pub fn activation_ptr(&mut self) -> *mut std::os::raw::c_void {
        &mut self.activation as *mut Activation as *mut std::os::raw::c_void
    }

    /// Save the caller's activation state for a nested run: [`Self::save_scratch`]
    /// (or [`Self::save_scratch_full`] when `full`) plus the caller's
    /// class-field-initializer depth, which the nested run resets to 0.
    #[inline]
    pub(crate) fn save_activation(&mut self, agent: &mut Agent, full: bool) -> VmScratch {
        let mut scratch = if full {
            self.save_scratch_full()
        } else {
            self.save_scratch()
        };
        scratch.field_initializer_depth = agent.field_initializer_depth;
        agent.field_initializer_depth = 0;
        scratch
    }

    /// C3a: [`save_scratch`] plus the caller's *full* per-activation control
    /// state. The compiled lanes' `has_control_state` narrowing (only
    /// `env_stack` can be lost, because a lane callee is a compiled body whose
    /// gate excludes every other control-stack producer) does not hold for the
    /// interpreter nested run: its callee may itself contain `try`/for-of/
    /// destructure, so the whole control state must come off the shared stacks.
    #[inline]
    pub(crate) fn save_scratch_full(&mut self) -> VmScratch {
        let mut scratch = self.save_scratch();
        if !scratch.control_saved {
            self.save_control_state();
            scratch.control_saved = true;
        }
        scratch
    }

    /// C3a: whether the caller holds NO per-activation control state — the
    /// common case at a call inside a certified body (no `try`/for-of/
    /// destructure open, no statement-list or finally save running). When true,
    /// the nested interpreter run can share the (empty) stacks and the restore
    /// is [`clear_control_state`](Self::clear_control_state) — dropping
    /// whatever the callee left behind on an abrupt exit — instead of parking
    /// and swapping ~twenty stacks per call, which dominates the fast path.
    /// Every field [`SavedControl`] carries is checked, so a `false` answer
    /// always means the full save captures the caller's state.
    #[inline]
    pub(crate) fn is_control_free(&self) -> bool {
        self.try_stack.is_empty()
            && self.pending.is_empty()
            && self.thrown.is_none()
            && self.resume_abrupt.is_none()
            && !self.for_of_stepping
            && !self.async_for_of_stepping
            && !self.destructure_stepping
            && self.for_in_stack.is_empty()
            && self.for_of_stack.is_empty()
            && self.async_for_of_stack.is_empty()
            && self.for_of_boundaries.is_empty()
            && self.async_for_of_boundaries.is_empty()
            && self.destructure_stack.is_empty()
            && self.completion_stack.is_empty()
            && self.list_stack.is_empty()
            && self.cold().is_none_or(|cold| {
                cold.pending_saves.is_empty()
                    && cold.destructure_done.is_empty()
                    && cold.destructure_obj_stack.is_empty()
                    && cold.destructure_assign_keys.is_empty()
                    && cold.destructure_excluded.is_empty()
                    && cold.yield_star_stack.is_empty()
                    && cold.pending_disposal.is_none()
                    && cold.pending_catch_disposal.is_none()
            })
            && self.env_stack.len() == 1
    }

    /// C3a: drop any control state a nested interpreter run left on the shared
    /// stacks, used on the control-free fast path (the caller's state was empty
    /// at entry, so a clear restores it). `env_stack` is left to
    /// [`restore_scratch`](Self::restore_scratch)'s `env_swapped` reset.
    pub(crate) fn clear_control_state(&mut self) {
        self.try_stack.clear();
        self.pending.clear();
        self.thrown = None;
        self.resume_abrupt = None;
        self.for_of_stepping = false;
        self.async_for_of_stepping = false;
        self.destructure_stepping = false;
        self.for_in_stack.clear();
        self.for_of_stack.clear();
        self.async_for_of_stack.clear();
        self.for_of_boundaries.clear();
        self.async_for_of_boundaries.clear();
        self.destructure_stack.clear();
        self.completion_stack.clear();
        self.list_stack.clear();
        let drop_cold = if let Some(cold) = self.cold.as_deref_mut() {
            cold.pending_saves.clear();
            cold.destructure_done.clear();
            cold.destructure_obj_stack.clear();
            cold.destructure_assign_keys.clear();
            cold.destructure_excluded.clear();
            cold.yield_star_stack.clear();
            cold.pending_disposal = None;
            cold.pending_catch_disposal = None;
            cold.is_empty()
        } else {
            false
        };
        if drop_cold {
            self.cold = None;
        }
    }

    /// Push the caller's per-activation control state onto `saved_control` and
    /// take it off the live stacks (the cold C1c path; see `has_control_state`).
    #[cold]
    #[inline(never)]
    fn save_control_state(&mut self) {
        let mut saved = SavedControl {
            try_stack: std::mem::take(&mut self.try_stack),
            pending: std::mem::take(&mut self.pending),
            pending_saves: Vec::new(),
            thrown: self.thrown.take(),
            resume_abrupt: self.resume_abrupt.take(),
            for_of_stepping: self.for_of_stepping,
            async_for_of_stepping: self.async_for_of_stepping,
            destructure_stepping: self.destructure_stepping,
            for_in_stack: std::mem::take(&mut self.for_in_stack),
            for_of_stack: std::mem::take(&mut self.for_of_stack),
            async_for_of_stack: std::mem::take(&mut self.async_for_of_stack),
            for_of_boundaries: std::mem::take(&mut self.for_of_boundaries),
            async_for_of_boundaries: std::mem::take(&mut self.async_for_of_boundaries),
            destructure_stack: std::mem::take(&mut self.destructure_stack),
            destructure_done: Vec::new(),
            destructure_obj_stack: Vec::new(),
            destructure_assign_keys: Vec::new(),
            destructure_excluded: Vec::new(),
            yield_star_stack: Vec::new(),
            completion_stack: std::mem::take(&mut self.completion_stack),
            list_stack: std::mem::take(&mut self.list_stack),
            pending_disposal: None,
            pending_catch_disposal: None,
            env_stack: std::mem::replace(
                &mut self.env_stack,
                EnvStack::with_base(self.activation.lexical_env),
            ),
        };
        let mut cold = match self.cold.take() {
            Some(cold) => cold,
            None => Box::new(VmCold::default()),
        };
        saved.pending_saves = std::mem::take(&mut cold.pending_saves);
        saved.destructure_done = std::mem::take(&mut cold.destructure_done);
        saved.destructure_obj_stack = std::mem::take(&mut cold.destructure_obj_stack);
        saved.destructure_assign_keys = std::mem::take(&mut cold.destructure_assign_keys);
        saved.destructure_excluded = std::mem::take(&mut cold.destructure_excluded);
        saved.yield_star_stack = std::mem::take(&mut cold.yield_star_stack);
        saved.pending_disposal = cold.pending_disposal.take();
        saved.pending_catch_disposal = cold.pending_catch_disposal.take();
        cold.saved_control.push(saved);
        self.cold = Some(cold);
        self.for_of_stepping = false;
        self.async_for_of_stepping = false;
        self.destructure_stepping = false;
    }

    /// Whether the caller holds per-activation state the nested compiled lanes
    /// (C1c) must take off the shared `Vm`. Only `env_stack` can be lost: a lane
    /// callee is always a compiled body, where the statement-list wrappers
    /// (`ListBegin`/`ListEnd`) and the completion saves are no-ops, and the lane
    /// gate (`has_shared_vm_step_hazard`) excludes every producer of the other
    /// control stacks (`try_stack`, `pending`, the for-in/for-of, destructure
    /// and yield-star stacks, disposal). The lane's env swap
    /// (`certified_call_inline`'s `env_stack.reset(environment)`) is the one
    /// mutation that can drop the caller's block scopes, so a caller deeper than
    /// its body env (`env_stack.len() > 1`) is the case that must be saved.
    /// Checked on every nested call: one length read, not a pointer chase over
    /// twenty stacks.
    #[inline]
    fn has_control_state(&self) -> bool {
        self.env_stack.len() > 1
    }

    /// Restore the scratch registers [`Vm::save_scratch`] saved.
    #[inline]
    pub(crate) fn restore_scratch(&mut self, scratch: VmScratch) {
        let caller = self
            .saved_activations
            .pop()
            .expect("a saved activation is pushed before its restore");
        self.activation = caller;
        if scratch.builder_saved {
            self.builder = self
                .cold_mut()
                .and_then(|cold| cold.saved_builders.pop())
                .expect("an active builder is saved before a nested run");
        } else if self.builder.owner != usize::MAX {
            // The caller had no builder; drop whatever the nested run left.
            self.builder = Builder::inactive();
        }
        // A nested run's pushes above these cursors are dropped (the lane
        // returns its result through the entry's return value, not the shared
        // stack), so an error path inside it cannot leave a stale entry for
        // the caller's next step.
        self.stack.truncate(scratch.stack_len);
        self.array_index_stack.truncate(scratch.array_index_len);
        self.var_ref_stack.truncate(scratch.var_ref_len);
        if let Some(cold) = self.cold.as_deref_mut() {
            cold.class_stack.truncate(scratch.class_len);
        }
        if self.args.len() != scratch.args_len {
            self.args.truncate(scratch.args_len);
        }
        if self.args_base_stack.len() != scratch.args_base_len {
            self.args_base_stack.truncate(scratch.args_base_len);
        }
        // C1c: restore the caller's saved `env_stack` wholesale, else reset the
        // shared one to the caller's base — but only when the nested run can
        // have moved it (the lane swapped in the callee's environment, or the
        // depth drifted from a leak on an abrupt exit). A balanced self-call
        // leaves both untouched and skips the write.
        if scratch.control_saved {
            self.restore_control_state();
        } else if scratch.env_swapped || self.env_stack.len() != scratch.env_len {
            self.env_stack.reset(self.activation.lexical_env);
        }
    }

    /// Restore the caller's activation state saved by [`Self::save_activation`]:
    /// the class-field-initializer depth and [`Self::restore_scratch`].
    #[inline]
    pub(crate) fn restore_activation(&mut self, agent: &mut Agent, scratch: VmScratch) {
        agent.field_initializer_depth = scratch.field_initializer_depth;
        self.restore_scratch(scratch);
    }

    /// Pop the caller's saved control state and put it back on the live stacks
    /// (the cold C1c path; see `save_control_state`).
    #[cold]
    #[inline(never)]
    fn restore_control_state(&mut self) {
        let mut cold = self
            .cold
            .take()
            .expect("a nested run's saved control state is pushed before it runs");
        let control = cold
            .saved_control
            .pop()
            .expect("a nested run's saved control state is pushed before it runs");
        self.try_stack = control.try_stack;
        self.pending = control.pending;
        self.thrown = control.thrown;
        self.resume_abrupt = control.resume_abrupt;
        self.for_of_stepping = control.for_of_stepping;
        self.async_for_of_stepping = control.async_for_of_stepping;
        self.destructure_stepping = control.destructure_stepping;
        self.for_in_stack = control.for_in_stack;
        self.for_of_stack = control.for_of_stack;
        self.async_for_of_stack = control.async_for_of_stack;
        self.for_of_boundaries = control.for_of_boundaries;
        self.async_for_of_boundaries = control.async_for_of_boundaries;
        self.destructure_stack = control.destructure_stack;
        cold.pending_saves = control.pending_saves;
        cold.destructure_done = control.destructure_done;
        cold.destructure_obj_stack = control.destructure_obj_stack;
        cold.destructure_assign_keys = control.destructure_assign_keys;
        cold.destructure_excluded = control.destructure_excluded;
        cold.yield_star_stack = control.yield_star_stack;
        cold.pending_disposal = control.pending_disposal;
        cold.pending_catch_disposal = control.pending_catch_disposal;
        self.completion_stack = control.completion_stack;
        self.list_stack = control.list_stack;
        self.env_stack = control.env_stack;
        self.cold = if cold.is_empty() { None } else { Some(cold) };
    }

    /// Reset a pooled Vm for a new run (the per-call reuse): the Vec
    /// stacks keep their capacity, the inline env stack is re-pointed, and
    /// the frame is left stale — `setup_frame` overwrites every slot below
    /// `frame_size` on the next run, and a `frame_size`-0 body never reads
    /// it (the pool hands a Vm out only after its previous run finished).
    pub fn reset(&mut self, lexical_env: EnvRef, strict: bool) {
        // GC-4: drop the frame's slot values so the pooled Vm (and a tail
        // call's fresh run, which reuses this Vm) does not trace stale
        // frame locals as roots.
        self.clear_frame();
        // One drop instead of clearing every cold vector: a pooled Vm starts
        // with no cold state at all.
        self.cold = None;
        // Every save by a nested run is matched by its restore before the Vm
        // can be pooled, so this stack is empty. Clear it defensively anyway:
        // a stale entry would trace values from the previous agent's dead heap.
        debug_assert!(self.saved_activations.is_empty());
        self.saved_activations.clear();
        self.activation.ip = 0;
        self.frames.clear();
        self.legacy_frame_offset = 0;
        self.stack.clear();
        self.args.clear();
        self.activation.lexical_env = lexical_env;
        self.env_stack.reset(lexical_env);
        self.activation.body_context = None;
        // A pooled Vm outlives the agent that used it, so the slot-run keys
        // must not survive a reset (the handles would name another heap).
        self.ctx_run = SlotRun::EMPTY;
        self.lex_run = SlotRun::EMPTY;
        self.global = None;
        self.activation.globals_unshadowed = false;
        self.activation.completion = Value::Undefined;
        self.try_stack.clear();
        self.pending.clear();
        self.thrown = None;
        self.resume_abrupt = None;
        self.for_of_stepping = false;
        self.async_for_of_stepping = false;
        self.destructure_stepping = false;
        self.for_in_stack.clear();
        self.for_of_stack.clear();
        self.async_for_of_stack.clear();
        self.for_of_boundaries.clear();
        self.async_for_of_boundaries.clear();
        self.destructure_stack.clear();
        self.activation.switch_disc = Value::Undefined;
        self.activation.switch_disc_set = false;
        self.activation.chain_short = false;
        self.activation.strict = strict;
        self.activation.completion_is_empty = true;
        self.activation.acc = Value::Undefined;
        self.activation.loop_counter = 0.0;
        self.builder = Builder::inactive();
        self.completion_stack.clear();
        self.list_stack.clear();
        self.var_ref_stack.clear();
        self.array_index_stack.clear();
        self.args_base_stack.clear();
        self.activation.legacy_args = FrameArgsLoc::None;
        self.pending_call = None;
        self.activation.reg_resume = None;
        self.activation.core_deopt = false;
        self.activation.pause_ok = false;
        self.activation.current_function = None;
        self.inline_calls.clear();
        self.reg_self_pcs.clear();
    }

    /// Record the preserve-floor for the nested activation about to run and
    /// return the previous floor (nested activations nest).
    fn install_nested_floor(&mut self, stack_floor: usize) -> Option<NestedFloor> {
        let floor = NestedFloor::capture(self, stack_floor);
        self.nested_floor.replace(floor)
    }

    /// Reset this Vm for a tail-call frame replacement: the pooled reset when
    /// no nested activation is active, the nested reset (which keeps the
    /// caller's suspended state) when one is.
    fn reset_for_tail_call(&mut self, lexical_env: EnvRef, strict: bool) {
        if let Some(floor) = self.nested_floor {
            self.reset_nested(lexical_env, strict, floor);
        } else {
            self.reset(lexical_env, strict);
        }
    }

    /// The nested-activation counterpart of [`Vm::reset`]: reset the current
    /// activation's per-run fields while preserving the suspended caller's
    /// state below `floor` (its value stack and vector prefixes, its parked
    /// same-stack frames, its `Vm::cold` saved control/builder entries, and
    /// its `Vm::frame`). The frame pointers are cleared here; a certified
    /// tailed callee re-carves its frame on the shared stack afterwards
    /// ([`Self::carve_nested_frame`]), while an env-path callee leaves them
    /// cleared.
    fn reset_nested(&mut self, lexical_env: EnvRef, strict: bool, floor: NestedFloor) {
        if let Some(cold) = self.cold.as_deref_mut() {
            cold.pending_saves.clear();
            cold.destructure_done.clear();
            cold.destructure_obj_stack.clear();
            cold.destructure_assign_keys.clear();
            cold.destructure_excluded.clear();
            cold.yield_star_stack.clear();
            cold.class_stack.truncate(floor.class_len as usize);
            cold.pending_disposal = None;
            cold.pending_catch_disposal = None;
            cold.pause_site = None;
            cold.pending_throw = None;
            let drop_cold = cold.is_empty();
            if drop_cold {
                self.cold = None;
            }
        }
        self.activation.ip = 0;
        let floor_stack = floor.stack_floor as usize;
        // Truncate by frame count, not by base: a zero-slot frame (a closure
        // with no params or locals) has base == the stack top, so a caller
        // frame created at the same stack position before the floor would be
        // popped by a `base >= floor_stack` test.
        self.frames.truncate(floor.frames_len as usize);
        self.stack.truncate(floor_stack);
        self.legacy_frame_offset = 0;
        self.args.truncate(floor.args_len as usize);
        self.activation.lexical_env = lexical_env;
        self.env_stack.reset(lexical_env);
        self.activation.body_context = None;
        self.ctx_run = SlotRun::EMPTY;
        self.lex_run = SlotRun::EMPTY;
        self.global = None;
        self.activation.globals_unshadowed = false;
        self.activation.completion = Value::Undefined;
        self.try_stack.clear();
        self.pending.clear();
        self.thrown = None;
        self.resume_abrupt = None;
        self.for_of_stepping = false;
        self.async_for_of_stepping = false;
        self.destructure_stepping = false;
        self.for_in_stack.clear();
        self.for_of_stack.clear();
        self.async_for_of_stack.clear();
        self.for_of_boundaries.clear();
        self.async_for_of_boundaries.clear();
        self.destructure_stack.clear();
        self.activation.switch_disc = Value::Undefined;
        self.activation.switch_disc_set = false;
        self.activation.chain_short = false;
        self.activation.strict = strict;
        self.activation.completion_is_empty = true;
        self.activation.acc = Value::Undefined;
        self.activation.loop_counter = 0.0;
        self.activation.loop_num = 0.0;
        self.builder = Builder::inactive();
        self.completion_stack.clear();
        self.list_stack.clear();
        self.var_ref_stack.truncate(floor.var_ref_len as usize);
        self.array_index_stack
            .truncate(floor.array_index_len as usize);
        self.args_base_stack.truncate(floor.args_base_len as usize);
        self.activation.legacy_args = FrameArgsLoc::None;
        self.pending_call = None;
        self.activation.reg_resume = None;
        self.activation.core_deopt = false;
        self.activation.pause_ok = false;
        self.activation.current_function = None;
        self.inline_calls.truncate(floor.inline_calls_len as usize);
        self.saved_activations
            .truncate(floor.saved_activations_len as usize);
        self.reg_self_pcs.truncate(floor.reg_self_pcs_len as usize);
    }

    /// Carve a certified tail-replaced callee's frame on the shared value
    /// stack at the nested activation's preserve-floor (mirroring the
    /// certified nested lane's carve), so the outer caller's `vm.frame` is
    /// never touched.
    fn carve_nested_frame(
        &mut self,
        floor: NestedFloor,
        scope: &ScopeInfo,
        args: &[Value],
        this_value: Option<Value>,
    ) -> Result<(), JsError> {
        let base = floor.stack_floor as usize;
        let arg_slots = if scope.arguments_slot.is_some() {
            args.len()
        } else {
            0
        };
        base.checked_add(scope.frame_size.saturating_add(arg_slots))
            .filter(|end| *end <= self.stack_cap)
            .ok_or_else(|| {
                JsError::new(
                    ErrorKind::RangeError,
                    "Maximum call stack size exceeded".into(),
                )
            })?;
        self.stack.truncate(base);
        self.carve_frame(scope, FrameArgs::Slice(args), this_value, false);
        Ok(())
    }

    /// Re-point a pooled Vm at a new run's env and strictness. The pool hands
    /// out only Vms that `reset` already cleared (`return_vm` resets before
    /// pooling), so this is the whole per-take setup.
    pub fn rebind(&mut self, lexical_env: EnvRef, strict: bool) {
        self.activation.lexical_env = lexical_env;
        self.activation.strict = strict;
        self.env_stack.reset(lexical_env);
    }

    /// Drop the state a *successful* leaf run can leave behind.
    ///
    /// The leaf machinery restores every persistent field it touches — the
    /// value stack to the call site, the frame offset, the env fields, and on
    /// the step/JIT paths `ip`, `strict`, `completion`, `chain_short`,
    /// `loop_counter`, the array-index stack and the frame's recorded argument
    /// range — so what remains is the register lane's accumulator and counters, the
    /// frame base, the global cached for the compiled fast path, and the
    /// short-lived stacks. A handful of stores instead of `reset`'s ~45 field
    /// stores and ~25 clears. The pool relies on two things: a pooled Vm must
    /// not trace a finished run's values (hence `acc`), and `take_vm` expects
    /// everything else to already be at `reset`'s values.
    pub(crate) fn clean_after_leaf(&mut self) {
        self.frames.clear();
        self.legacy_frame_offset = 0;
        self.stack.clear();
        self.array_index_stack.clear();
        self.activation.legacy_args = FrameArgsLoc::None;
        self.pending_call = None;
        self.activation.reg_resume = None;
        self.activation.pause_ok = false;
        // A leaf is gated not to touch cold state; clear it defensively in
        // case an error path left one behind.
        self.cold = None;
        self.global = None;
        self.activation.globals_unshadowed = false;
        self.activation.chain_short = false;
        self.activation.acc = Value::Undefined;
        self.activation.loop_counter = 0.0;
        self.activation.loop_num = 0.0;
    }

    /// Reset in place for pooling when no running context is available to
    /// supply an env: keep the Vm's own env and reset everything else.
    pub fn reset_for_pool(&mut self) {
        let env = self.activation.lexical_env;
        let strict = self.activation.strict;
        self.reset(env, strict);
    }

    /// GC-4: clear every frame slot so a Vm's stale values are never traced
    /// as roots (a WeakRef or FinalizationRegistry target that lived in a
    /// frame slot must die when the script/function that held it returns).
    pub(crate) fn clear_frame(&mut self) {
        match &mut self.frame {
            SlotFrame::Inline(buf) => buf.fill(Value::Undefined),
            SlotFrame::Heap(vec) => vec.clear(),
        }
    }

    pub(crate) fn pop(&mut self) -> Value {
        self.stack.pop().unwrap_or(Value::Undefined)
    }

    /// Allocate the fast-path frame and bind the arguments into their slots
    /// (Cut 3). Params are slots `0..arity` in source order; extra arguments
    /// are ignored (spec 10.2.11, ordinary call), missing ones stay
    /// `undefined`, `var` bindings initialize to `undefined`, and
    /// `let`/`const` slots start in the TDZ — matching
    /// `function_declaration_instantiation` for a body whose references the
    /// scope analysis certified.
    pub fn setup_frame(&mut self, scope: &ScopeInfo, args: &[Value]) {
        // A frame over `INLINE_FRAME` slots used to allocate a fresh `Vec` on
        // every call; the pooled Vm's previous frame keeps its capacity across
        // activations (`clear_frame` only clears it), so reuse it when it is
        // large enough. Frame setup was 61% of a zlib run with the allocation.
        //
        // Reuse needs the previous frame to have been a heap frame with enough
        // capacity: a call that alternates a >INLINE_FRAME body with a smaller
        // one resets `self.frame` to `Inline`, and the next large call
        // reallocates. A spare `Vec` in its own `Vm` field would make the reuse
        // unconditional; that is a separate change.
        if scope.frame_size > INLINE_FRAME
            && let SlotFrame::Heap(slots) = &mut self.frame
            && slots.capacity() >= scope.frame_size
        {
            // `resize` writes `Undefined` into a grown tail. A shrunk or reused
            // region still holds the previous activation's values, so reset
            // exactly that prefix — one write per slot either way.
            let stale = slots.len().min(scope.frame_size);
            slots.resize(scope.frame_size, Value::Undefined);
            slots[..stale].fill(Value::Undefined);
            fill_tdz_and_args(slots, &scope.tdz_store, scope.arity.min(args.len()), args);
            return;
        }
        self.frame = leaf_frame(scope, args);
    }

    /// Account one interpreted loop iteration toward the body's JIT tier-up
    /// budget. A loop body used to compile on its first consult; that made a
    /// program built from thousands of short-lived loops pay a Cranelift
    /// compile for each (Octane's `typescript` spent ~62% of its time in
    /// codegen). Work is counted instead, so a body compiles only after the
    /// interpreter has run it long enough for the compile to pay for itself.
    ///
    /// Callers gate this on a local `track_work` (a register, not a `Vm`
    /// field), so `--jitless` pays no memory access at a back edge.
    #[inline]
    pub(crate) fn note_loop_work(&self, body: &CompiledBody, work_limit: u32, work_step: u32) {
        let work = body.jit_work.get();
        if work < work_limit {
            body.jit_work
                .set(work.saturating_add(work_step).min(work_limit));
        }
    }

    /// Push a legacy-slot marker frame for an uncertified (environment-path)
    /// activation installed by a tail-call frame replacement inside a nested
    /// activation. The marker sits at the activation's preserve-floor so the
    /// lane's exit pop removes it (not the suspended caller's frame) and
    /// `reset_nested` drops it on the next tail replacement.
    fn push_legacy_frame(&mut self, base: usize) {
        self.frames.push(Frame {
            base: frame_index(base),
            len: 0,
            offset: 0,
            args: FrameArgsLoc::None,
            new_target: None,
            derived_this: false,
            legacy: true,
        });
    }

    /// Push a stack-carved frame onto the active frame stack.
    #[inline]
    pub(crate) fn push_frame(&mut self, frame: Frame) {
        self.frames.push(frame);
    }

    /// Pop the innermost stack-carved frame. Returns the frame so callers can
    /// check LIFO balance (`debug_assert_eq!`) on the restore path.
    #[inline]
    pub(crate) fn pop_frame(&mut self) -> Option<Frame> {
        self.frames.pop()
    }

    /// The innermost stack-carved frame, if one is installed.
    #[inline]
    pub(crate) fn current_frame(&self) -> Option<&Frame> {
        self.frames.last()
    }

    /// The base index of the innermost stack-carved frame in [`Vm::stack`].
    #[inline]
    pub(crate) fn frame_base(&self) -> Option<usize> {
        self.current_frame()
            .filter(|frame| !frame.legacy)
            .map(|frame| frame.base as usize)
    }

    /// The argument block of the active activation: the top stack-carved
    /// frame's recorded range, else the legacy activation's recorded range.
    /// Stack ranges are clamped defensively so a stale range never indexes
    /// past a truncated or tail-replaced stack.
    #[inline]
    pub(crate) fn current_call_args(&self) -> &[Value] {
        match self.current_args_location() {
            FrameArgsLoc::None => &[],
            FrameArgsLoc::Stack { base, count } => {
                let start = base as usize;
                let end = start.saturating_add(count as usize);
                if start <= end && end <= self.stack.len() {
                    &self.stack[start..end]
                } else {
                    debug_assert!(
                        false,
                        "frame argument range {start}..{end} outside stack of length {}",
                        self.stack.len()
                    );
                    &[]
                }
            }
        }
    }

    /// The recorded argument range of the active activation, if any.
    #[inline]
    pub(crate) fn current_args_location(&self) -> FrameArgsLoc {
        match self.current_frame() {
            Some(frame) if !frame.legacy => frame.args,
            _ => self.activation.legacy_args,
        }
    }

    /// Validate that a raw argument pointer addresses `argc` contiguous values
    /// inside the live `vm.stack` allocation, returning the stack index range.
    /// A compiled caller's working region is a `vm.stack` segment, so the
    /// JIT lanes convert their `args` pointer through this helper instead of
    /// copying; `None` means the pointer names a native/host buffer and the
    /// caller must place a copy on the stack itself.
    #[inline]
    pub(crate) fn stack_args_range(
        &self,
        ptr: *const Value,
        argc: usize,
    ) -> Option<(usize, usize)> {
        let len = self.stack.len();
        if argc == 0 {
            return Some((len, 0));
        }
        let stride = std::mem::size_of::<Value>();
        let base = self.stack.as_ptr() as usize;
        let end = base.checked_add(len.checked_mul(stride)?)?;
        let addr = ptr as usize;
        if addr < base || addr > end {
            return None;
        }
        let offset = addr - base;
        if !offset.is_multiple_of(stride) {
            return None;
        }
        let index = offset / stride;
        index
            .checked_add(argc)
            .filter(|end_index| *end_index <= len)
            .map(|end_index| (index, end_index - index))
    }

    /// Place a legacy (non-stack-carved) activation's original arguments on the
    /// value stack and record the range. Used by pooled/legacy setup paths so
    /// `Step::CreateArguments` reads the same stack-resident block as carved
    /// frames; the copy is traced with `vm.stack` for the activation's life.
    pub(crate) fn set_legacy_call_args(&mut self, args: &[Value]) {
        let base = self.stack.len();
        self.stack.extend_from_slice(args);
        self.activation.legacy_args = FrameArgsLoc::Stack {
            base: frame_index(base),
            count: frame_index(args.len()),
        };
    }

    /// Clear a legacy activation's recorded arguments (no-op for stack-carved
    /// frames, which carry their own location).
    #[inline]
    pub(crate) fn clear_legacy_call_args(&mut self) {
        self.activation.legacy_args = FrameArgsLoc::None;
    }

    /// The slot count of the innermost frame, falling back to the legacy
    /// local-slot buffer's length.
    #[inline]
    pub(crate) fn frame_len(&self) -> usize {
        match self.current_frame() {
            Some(frame) if !frame.legacy => frame.len as usize,
            _ => self.frame.len(),
        }
    }

    /// The address of the active frame's first slot: the stack segment when a
    /// stack frame is installed, else the legacy local-slot buffer. The caller
    /// must keep the backing storage live (and pinned where the JIT requires
    /// it) for as long as the pointer is used.
    #[inline]
    pub(crate) fn frame_ptr(&mut self) -> *mut Value {
        match self.frame_base() {
            // SAFETY: `base` indexes a live frame segment whose allocation is
            // pinned/kept live by the caller for the run's duration.
            Some(base) => unsafe { self.stack.as_mut_ptr().add(base) },
            None => self.frame.as_mut_ptr(),
        }
    }

    /// Write a value into a frame slot, resolving through the active frame
    /// stack or the legacy buffer exactly like [`frame_get_mut`](Self::frame_get_mut).
    #[inline]
    pub(crate) fn frame_set(&mut self, slot: usize, value: Value) {
        *self.frame_get_mut(slot) = value;
    }

    /// The frame's slots, copied out for a debugger evaluation
    /// (`Debugger.evaluateOnCallFrame`). A certified body keeps its locals here
    /// rather than in an environment, so this is the only way an evaluation can
    /// see them.
    pub(crate) fn frame_values(&self) -> Vec<Value> {
        if let Some(frame) = self.current_frame().filter(|frame| !frame.legacy) {
            let base = frame.base as usize;
            let offset = frame.offset as usize;
            let len = (frame.len as usize).min(self.stack.len().saturating_sub(base));
            let start = (base + offset).min(base + len);
            self.stack[start..base + len].to_vec()
        } else {
            let len = self.frame_len();
            let offset = self.legacy_frame_offset.min(len);
            (offset..len).map(|slot| *self.frame.get(slot)).collect()
        }
    }

    /// Write a debugger evaluation's slots back into the frame it ran against,
    /// so an assignment in the evaluated expression reaches the halted body's
    /// local. Both frames belong to the same scope, so the lengths agree; the
    /// shorter of the two bounds a mismatch rather than panicking.
    pub(crate) fn set_frame_values(&mut self, values: &[Value]) {
        let frame = match self.current_frame() {
            Some(frame) if !frame.legacy => Some((
                frame.base as usize,
                frame.offset as usize,
                frame.len as usize,
            )),
            _ => None,
        };
        if let Some((base, offset, frame_len)) = frame {
            let len = frame_len.min(self.stack.len().saturating_sub(base));
            let start = (base + offset).min(base + len);
            let count = (base + len - start).min(values.len());
            self.stack[start..start + count].copy_from_slice(&values[..count]);
        } else {
            let len = self.frame_len();
            let offset = self.legacy_frame_offset.min(len);
            for (slot, value) in values.iter().take(len - offset).enumerate() {
                *self.frame.get_mut(offset + slot) = *value;
            }
        }
    }

    /// Pin the value-stack buffer to `stack_cap` so pushes during this
    /// activation cannot reallocate it. A host frame (a builtin's `args`, or
    /// the active-run trace) may hold slices into `stack` across a re-entrant
    /// host call on this Vm, so the buffer must not move under them — the same
    /// reservation the JIT entries make before baking pointers into the region.
    #[inline]
    pub(crate) fn pin_value_stack(&mut self) {
        if self.stack.capacity() < self.stack_cap {
            self.stack
                .reserve(self.stack_cap.saturating_sub(self.stack.len()));
        }
    }

    /// The activation-granularity value-stack guard: called once when a body
    /// starts, before any of its slots are pushed. A body's per-step stack
    /// effect is bounded by its `max_stack` (see [`max_stack_usage`]), so this
    /// one check bounds every push the run makes — it is the value-stack
    /// analogue of the native-stack guard `crate::stack::enter_js`.
    #[inline]
    pub(crate) fn check_value_stack(&self, max_stack: usize) -> Result<(), JsError> {
        if value_stack_overflows(self.stack.len(), max_stack, self.stack_cap) {
            return Err(JsError::new(
                ErrorKind::RangeError,
                "Maximum call stack size exceeded".into(),
            ));
        }
        Ok(())
    }

    /// Cut 58: carve a certified resumable body's frame as a flat `vm.stack`
    /// segment — params from `args`, the `this` slot, the arguments-object
    /// inputs, and the TDZ markers — the async/generator drivers share
    /// `run_compiled_body`'s certified setup. The suspended frame is the same
    /// layout as the active one, so `Frame::args` and the other frame fields
    /// survive suspension.
    pub(crate) fn setup_certified_frame(
        &mut self,
        scope: &ScopeInfo,
        args: &[Value],
        this_value: Option<Value>,
    ) -> Result<(), JsError> {
        let arg_slots = if scope.arguments_slot.is_some() {
            args.len()
        } else {
            0
        };
        let need = scope.frame_size.saturating_add(arg_slots);
        if self
            .stack
            .len()
            .checked_add(need)
            .is_none_or(|end| end > self.stack_cap)
        {
            return Err(JsError::new(
                ErrorKind::RangeError,
                "Maximum call stack size exceeded".into(),
            ));
        }
        self.carve_frame(scope, FrameArgs::Slice(args), this_value, false);
        Ok(())
    }

    /// Carve a certified resumable body's frame from arguments already on
    /// `vm.stack[base..base + argc]` (the generator call-time argument block).
    /// The block stays at the bottom of the stack when the body observes
    /// `arguments`, so the carved frame records it as `Frame::args`; otherwise
    /// the frame is compacted down over the unobservable block.
    pub(crate) fn setup_certified_frame_from_stack(
        &mut self,
        scope: &ScopeInfo,
        base: usize,
        argc: usize,
        this_value: Option<Value>,
    ) -> Result<(), JsError> {
        debug_assert!(base.saturating_add(argc) <= self.stack.len());
        if self
            .stack
            .len()
            .checked_add(scope.frame_size)
            .is_none_or(|end| end > self.stack_cap)
        {
            return Err(JsError::new(
                ErrorKind::RangeError,
                "Maximum call stack size exceeded".into(),
            ));
        }
        let record_args = scope.arguments_slot.is_some();
        let frame = self.carve_frame_activation(
            scope,
            FrameArgs::Stack { start: base, argc },
            this_value,
            false,
            None,
            record_args,
        );
        if !record_args {
            let frame_base = frame.base as usize;
            let len = frame.len as usize;
            if frame_base != base {
                self.stack.copy_within(frame_base..frame_base + len, base);
                self.stack.truncate(base + len);
                if let Some(last) = self.frames.last_mut() {
                    last.base = frame_index(base);
                }
            }
        }
        self.activation.legacy_args = FrameArgsLoc::None;
        Ok(())
    }

    /// The active frame slot: an installed stack frame addressed through
    /// `Frame` (`base`/`len`/`offset`), else the legacy local-slot buffer with
    /// `legacy_frame_offset`. A `CallerSlots` register leaf sets the offset so
    /// its slots alias the caller's frame segment directly.
    #[inline(always)]
    pub(crate) fn frame_get(&self, slot: usize) -> &Value {
        if let Some(frame) = self.current_frame().filter(|frame| !frame.legacy) {
            let index = frame.base as usize + frame.offset as usize + slot;
            &self.stack[index]
        } else {
            SlotFrame::get(&self.frame, slot + self.legacy_frame_offset)
        }
    }

    #[inline(always)]
    pub(crate) fn frame_get_mut(&mut self, slot: usize) -> &mut Value {
        let index = match self.current_frame() {
            Some(frame) if !frame.legacy => {
                Some(frame.base as usize + frame.offset as usize + slot)
            }
            _ => None,
        };
        match index {
            Some(index) => &mut self.stack[index],
            None => SlotFrame::get_mut(&mut self.frame, slot + self.legacy_frame_offset),
        }
    }

    /// Carve a frame's slots onto the top of `self.stack` in one pass — each
    /// slot (this, arguments per arity, TDZ markers, `undefined` fills) is
    /// written exactly once — then push the `Frame` describing the segment.
    /// The caller has already checked the value-stack bound and, where it
    /// truncates to a floor, done so at the carve base.
    #[inline]
    fn carve_frame(
        &mut self,
        scope: &ScopeInfo,
        args: FrameArgs<'_>,
        this_value: Option<Value>,
        derived: bool,
    ) -> Frame {
        self.carve_frame_activation(scope, args, this_value, derived, None, true)
    }

    /// Carve a frame and record the activation's `new.target` (a construct
    /// frame) and derived-`this` binding state alongside its slot segment.
    #[inline]
    fn carve_frame_activation(
        &mut self,
        scope: &ScopeInfo,
        args: FrameArgs<'_>,
        this_value: Option<Value>,
        derived: bool,
        new_target: Option<Value>,
        record_stack_args: bool,
    ) -> Frame {
        let argc = args.argc();
        // Resolve the argument block before pushing frame slots. A stack-backed
        // source records its existing range when the caller permits it; a
        // slice source is copied onto the stack only when the body observes
        // `arguments` (otherwise there is no reader and the frame records no
        // arguments). Either way the frame carries a stack index range, never
        // a raw pointer or GC edge.
        let (slice_source, args_start, record_args) = match args {
            FrameArgs::Stack { start, .. } => (None, start, record_stack_args),
            FrameArgs::Slice(slice) => {
                if scope.arguments_slot.is_some() && record_stack_args {
                    let start = self.stack.len();
                    self.stack.extend_from_slice(slice);
                    (None, start, true)
                } else {
                    (Some(slice), 0, false)
                }
            }
        };
        let base = self.stack.len();
        let provided = scope.arity.min(argc);
        for slot in 0..scope.frame_size {
            let value = if Some(slot) == scope.this_slot {
                if derived {
                    Value::uninitialized()
                } else {
                    this_value.unwrap_or(Value::Undefined)
                }
            } else if slot < provided {
                match slice_source {
                    Some(args) => args[slot],
                    None => self.stack[args_start + slot],
                }
            } else if slot < scope.arity {
                Value::Undefined
            } else if scope.tdz_store.get(slot).copied().unwrap_or(false) {
                Value::uninitialized()
            } else {
                Value::Undefined
            };
            self.stack.push(value);
        }
        let frame = Frame {
            base: frame_index(base),
            len: frame_index(scope.frame_size),
            offset: 0,
            args: if record_args {
                FrameArgsLoc::Stack {
                    base: frame_index(args_start),
                    count: frame_index(argc),
                }
            } else {
                FrameArgsLoc::None
            },
            new_target,
            derived_this: derived,
            legacy: false,
        };
        self.frames.push(frame);
        frame
    }

    /// Carve a constructor activation's frame from an external argument slice
    /// (the pooled `ordinary_construct` paths). The frame slots and the
    /// recorded argument range are filled in one pass; the constructed `this`
    /// lands in the body's `this` slot and `new.target` travels on the frame
    /// (no Vm field save/restore).
    pub(crate) fn carve_constructor_frame(
        &mut self,
        scope: &ScopeInfo,
        args: &[Value],
        this_value: Option<Value>,
        derived: bool,
        new_target: Value,
    ) -> Result<Frame, JsError> {
        let arg_slots = if scope.arguments_slot.is_some() {
            args.len()
        } else {
            0
        };
        let need = scope.frame_size.saturating_add(arg_slots);
        if self
            .stack
            .len()
            .checked_add(need)
            .is_none_or(|end| end > self.stack_cap)
        {
            return Err(JsError::new(
                ErrorKind::RangeError,
                "Maximum call stack size exceeded".into(),
            ));
        }
        Ok(self.carve_frame_activation(
            scope,
            FrameArgs::Slice(args),
            this_value,
            derived,
            Some(new_target),
            true,
        ))
    }

    /// The active activation's `new.target`: the innermost stack frame's
    /// recorded value, or `undefined` when no frame is installed (or the frame
    /// is an ordinary call). The legacy `FunctionEnv` path reads the binding
    /// from its environment instead, never from here.
    #[inline]
    pub(crate) fn active_new_target(&self) -> Value {
        match self.current_frame() {
            Some(frame) => frame.new_target.unwrap_or(Value::Undefined),
            None => Value::Undefined,
        }
    }

    /// Mark a derived constructor frame's `this` binding initialized after
    /// `super()` binds its receiver.
    #[inline]
    pub(crate) fn mark_derived_this_bound(&mut self) {
        if let Some(frame) = self.frames.last_mut() {
            frame.derived_this = false;
        }
    }

    /// Read a derived constructor frame's bound `this`, failing with the
    /// ReferenceError a still-uninitialized derived binding throws.
    pub(crate) fn initialized_derived_this(
        &self,
        this_slot: Option<usize>,
    ) -> Result<Value, JsError> {
        let uninitialized = || {
            JsError::new(
                ErrorKind::ReferenceError,
                "Cannot access 'this' before initialization".into(),
            )
        };
        let Some(slot) = this_slot else {
            return Err(uninitialized());
        };
        if self.current_frame().is_some_and(|frame| frame.derived_this) {
            return Err(uninitialized());
        }
        let value = *self.frame_get(slot);
        if value.is_uninitialized() {
            Err(uninitialized())
        } else {
            Ok(value)
        }
    }

    /// The fused strict-equality branch (`JumpIfEqImm`/`JumpIfNeqImm`): read
    /// the slot (TDZ-checked like `LoadLocal`), test it against the numeric
    /// literal with STRICT equality — a non-Number value is never strictly
    /// equal to a Number, so no coercion and no general evaluator — and jump
    /// to `target` when `equal == jump_when_equal` (the step's convention:
    /// `JumpIfEqImm` jumps when the `===` test is FALSE, `JumpIfNeqImm`
    /// when the `!==` test is FALSE).
    pub(crate) fn jump_if_strict_eq_imm(
        &mut self,
        slot: usize,
        imm: f64,
        jump_when_equal: bool,
        target: usize,
    ) -> Result<(), JsError> {
        let left = *self.frame_get(slot);
        if left.is_uninitialized() {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                "Cannot access a binding before initialization".into(),
            ));
        }
        let equal = match left.as_number() {
            // Strict equality of two Numbers: NaN compares false, -0 == 0,
            // matching Rust's f64 `==` (the engine has no boxed Numbers).
            Some(num) => num == imm,
            None => false,
        };
        if equal == jump_when_equal {
            self.activation.ip = target;
        }
        Ok(())
    }

    /// The fused relational-imm loop test (Cut 4): read the slot (TDZ-checked
    /// like `LoadLocal`), abstract-compare against the constant with the
    /// general binary evaluator, and jump to `target` when the test is false
    /// — exactly what `LoadLocal; BinaryImm; JumpIfFalse` computes.
    pub(crate) fn jump_if_rel_imm(
        &mut self,
        agent: &mut Agent,
        op: BinaryOp,
        slot: usize,
        imm: f64,
        target: usize,
    ) -> Result<(), JsError> {
        let left = *self.frame_get(slot);
        if left.is_uninitialized() {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                "Cannot access a binding before initialization".into(),
            ));
        }
        if let Some(num) = left.as_number() {
            // JS relational semantics for two numbers: NaN comparisons are
            // false, matching Rust's f64 comparisons.
            let pass = match op {
                BinaryOp::LessThan => num < imm,
                BinaryOp::LessEqual => num <= imm,
                BinaryOp::GreaterThan => num > imm,
                BinaryOp::GreaterEqual => num >= imm,
                _ => unreachable!("JumpIfRelImm with a non-relational op"),
            };
            if !pass {
                self.activation.ip = target;
            }
            return Ok(());
        }
        let right = Value::Number(imm);
        let value = crate::expr::apply_binary(agent, op, &left, &right)?;
        if !crux::convert::to_boolean(&value) {
            self.activation.ip = target;
        }
        Ok(())
    }

    /// The fused relational loop test with a fast-binding limit (Cut 15
    /// extension): read the counter slot (TDZ-checked like `LoadLocal`),
    /// read the limit binding, abstract-compare with the general binary
    /// evaluator, and jump to `target` when the test is false — exactly
    /// what `LoadLocal; LoadLocal/LoadGlobal; Binary; JumpIfFalse`
    /// computes.
    pub(crate) fn jump_if_rel_limit(
        &mut self,
        agent: &mut Agent,
        op: BinaryOp,
        slot: usize,
        limit: RelLimit,
        target: usize,
    ) -> Result<(), JsError> {
        let left = *self.frame_get(slot);
        if left.is_uninitialized() {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                "Cannot access a binding before initialization".into(),
            ));
        }
        let right = match limit {
            RelLimit::Imm(imm) => Value::Number(imm),
            RelLimit::Slot(limit_slot) => {
                let right = *self.frame_get(limit_slot);
                if right.is_uninitialized() {
                    return Err(JsError::new(
                        ErrorKind::ReferenceError,
                        "Cannot access a binding before initialization".into(),
                    ));
                }
                right
            }
            RelLimit::Global(name) => self.load_global_value(agent, name)?,
        };
        if let (Some(num), Some(limit_num)) = (left.as_number(), right.as_number()) {
            // JS relational semantics for two numbers: NaN comparisons are
            // false, matching Rust's f64 comparisons.
            let pass = match op {
                BinaryOp::LessThan => num < limit_num,
                BinaryOp::LessEqual => num <= limit_num,
                BinaryOp::GreaterThan => num > limit_num,
                BinaryOp::GreaterEqual => num >= limit_num,
                _ => unreachable!("JumpIfRelLimit with a non-relational op"),
            };
            if !pass {
                self.activation.ip = target;
            }
            return Ok(());
        }
        let value = crate::expr::apply_binary(agent, op, &left, &right)?;
        if !crux::convert::to_boolean(&value) {
            self.activation.ip = target;
        }
        Ok(())
    }

    /// The running context's realm global object, cached on first access
    /// (see the `Vm::global` field): the top-level fast path's reference
    /// target and the global-cell validation base.
    pub(crate) fn global_object(
        &mut self,
        agent: &mut Agent,
    ) -> Result<Handle<crux::object::JsObject>, JsError> {
        if let Some(global) = &self.global {
            return Ok(*global);
        }
        let global = agent.running_context()?.realm.global_object;
        self.global = Some(global);
        Ok(global)
    }

    /// Whether the current realm's global object matches `(id, generation)`
    /// (the global-leaf-cache validation, Cut 35 slice 25): the cached
    /// handle on this Vm is read in place (no clone — `global_object`
    /// clones its return every call); the first call resolves and caches
    /// it.
    fn global_matches(
        &mut self,
        agent: &mut Agent,
        id: u64,
        generation: u32,
    ) -> Result<bool, JsError> {
        if let Some(global) = &self.global {
            return Ok(global.id() == id && global.generation() == generation);
        }
        let global = agent.running_context()?.realm.global_object;
        let matches = global.id() == id && global.generation() == generation;
        self.global = Some(global);
        Ok(matches)
    }

    /// The top-level fast path's reference for a declared global var: a
    /// value reference against the realm's global object (the global
    /// environment's binding object), so `get_value`/`put_value` run the
    /// exact property machinery the env path uses after its resolve walk.
    fn global_reference(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
    ) -> Result<crate::context::Reference, JsError> {
        let global = self.global_object(agent)?;
        let global_value = Value::Object(global);
        Ok(crate::context::Reference {
            base: crate::context::ReferenceBase::Value(global_value),
            name: PropertyKey::String(name),
            strict: self.activation.strict,
            this_value: Some(global_value),
            private_name: None,
        })
    }

    /// The direct-mapped cache index for a global-var name atom.
    pub(crate) fn global_cell_index(name: crux::AtomId) -> usize {
        name as usize & (GLOBAL_CELLS - 1)
    }

    /// The direct-mapped index for the stack-callee leaf cache. It lives in the
    /// UPPER half of the slot table so a hot fused-slot call (whose index is a
    /// small frame slot) and a hot stack call cannot evict each other; a
    /// collision inside the half only costs a miss, because every hit is
    /// validated by the callee's heap payload.
    fn value_leaf_index(payload: u64) -> usize {
        const HALF: usize = SLOT_LEAF_CELLS / 2;
        HALF + ((payload.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & (HALF - 1))
    }

    /// Whether cache site `index` holds a negative leaf verdict for this exact
    /// callee payload (see [`NotLeafCell`]).
    #[inline]
    fn callee_known_not_leaf(agent: &Agent, index: usize, payload: u64) -> bool {
        matches!(
            agent.roots.not_leaf_cells[index].get(),
            Some(cell) if cell.payload == payload
        )
    }

    /// Resolve and cache the global-object slot for a declared top-level
    /// name (own data property only; the reference path handles the rest).
    /// A miss CLEARS the slot: the cache is indexed by the name atom alone,
    /// so leaving a hit for a name that collides modulo `GLOBAL_CELLS` in
    /// place would hand that slot to an accessor global, which
    /// `warm_global_cell` would then record as a data value and serve from
    /// the global-value cell — caching a getter's result and skipping it on
    /// every later read.
    pub(crate) fn resolve_global_cell(agent: &mut Agent, name: crux::AtomId) {
        let index = Self::global_cell_index(name);
        let key = PropertyKey::String(name);
        let Some(global) = agent
            .running_context()
            .ok()
            .map(|context| context.realm.global_object)
        else {
            return;
        };
        // The global object holds one property per top-level name, so a
        // linear scan here is O(globals) on every cell miss — a row with
        // hundreds of globals pays it per uncached read. `property_slot`
        // serves the same vector position from the lazily built name index;
        // below the crossover a short scan is cheaper than the index's key
        // hash (Crypto's ~30-name global reads ~2% faster on the scan).
        // Re-validating the stored key and the data kind keeps the accessor
        // rule (an accessor or inherited binding must stay on the resolve
        // path).
        // The global's cell fast paths index the dictionary vector directly,
        // and a global property defined on a fresh object is shape-backed.
        // Convert once so the vector scan and slot caches see the property.
        global.ensure_dictionary_storage();
        const INDEX_CROSSOVER: usize = 64;
        let use_index =
            Self::global_index_enabled() && global.own_property_count() > INDEX_CROSSOVER;
        let slot = if use_index {
            global.property_slot(&key)
        } else {
            global.with_own_properties(|props| props.iter().position(|(stored, _)| *stored == key))
        };
        let slot = slot.filter(|&slot| global.data_property_at(slot, &key).is_some());
        agent.global_cells[index] = slot.map(|slot| (name, slot));
    }

    /// Seam for the indexed global-slot lookup (`SLAG_GLOBAL_INDEX=0` restores
    /// the linear scan). Cached once: a per-call `std::env::var` would take the
    /// environment lock inside a hot path.
    fn global_index_enabled() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            std::env::var("SLAG_GLOBAL_INDEX")
                .map(|value| value != "0")
                .unwrap_or(true)
        })
    }

    /// Record the JIT's global-value cell for `name` under the version read
    /// NOW (call after the value is read, so a getter that mutated the
    /// global during the read records a version that will not match it).
    /// `slot` is the binding's property-vector slot when known — the
    /// compiled `StoreGlobal` fast path needs it (a load-only cell with
    /// `None` still validates for reads).
    fn record_global_cell(
        agent: &mut Agent,
        name: crux::AtomId,
        value: Value,
        global: &Handle<crux::object::JsObject>,
        slot: Option<usize>,
    ) {
        agent.roots.global_value_cells[Self::global_cell_index(name)].set(
            crate::jit::GlobalValueCell {
                name,
                global_id: global.id(),
                generation: global.generation(),
                slot: slot.map(|s| s as u32).unwrap_or(u32::MAX),
                declarative: 0,
                value,
            },
        );
    }

    /// Record a declarative binding's cell: `slot` is the index into the
    /// global env's binding vector. The global env bumps the object's
    /// generation on every declarative mutation, so the index stays valid
    /// only while the cell's captured generation matches.
    fn record_declarative_cell(
        agent: &mut Agent,
        name: crux::AtomId,
        value: Value,
        global: &Handle<crux::object::JsObject>,
        index: usize,
    ) {
        agent.roots.global_value_cells[Self::global_cell_index(name)].set(
            crate::jit::GlobalValueCell {
                name,
                global_id: global.id(),
                generation: global.generation(),
                slot: index as u32,
                declarative: 1,
                value,
            },
        );
    }

    /// Best-effort warm of the JIT's global-value cell after an identifier
    /// resolve landed on the global environment record (the compiled
    /// `LoadIdent` probe's miss path). Two shapes record:
    ///
    /// - a DECLARATIVE binding (a top-level `let`/`const`/`class`), when
    ///   `declarative_index` carries its binding-vector index: the cell
    ///   records that index (and `declarative` = 1), so a `StoreIdent` can
    ///   write the binding in place; the global env bumps the object's
    ///   generation on every declarative mutation, which validates it.
    /// - an own DATA property of the global object (var/function/undeclared):
    ///   the original fast path, with the property's slot so a compiled
    ///   `StoreGlobal` can write through it.
    ///
    /// An accessor or absent name stays on the resolve path (an accessor can
    /// run code and an inherited property can change without the global's
    /// generation bumping, so caching either would go stale). The read already
    /// succeeded, so errors are swallowed (the cell is an optimization).
    pub(crate) fn warm_global_cell(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
        value: Value,
        declarative_index: Option<usize>,
    ) {
        let Ok(global) = self.global_object(agent) else {
            return;
        };
        if let Some(index) = declarative_index {
            Self::record_declarative_cell(agent, name, value, &global, index);
            return;
        }
        Self::resolve_global_cell(agent, name);
        let Some((_, slot)) = agent.global_cells[Self::global_cell_index(name)] else {
            return;
        };
        Self::record_global_cell(agent, name, value, &global, Some(slot));
    }

    /// The Cut 36 `LoadIdent` fast path: read the warmed global-value cell
    /// when its captured name and the live global's identity + generation
    /// still match (the same probe the compiled `LoadIdent` runs). The cell is
    /// only ever written by a resolve that landed on the global environment
    /// record — an object-record data property or a declarative binding — and
    /// every change either record can undergo moves the generation, so a hit
    /// is exactly the value the env walk would produce; `None` falls back to
    /// the full resolve.
    pub(crate) fn try_global_cell_read(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
    ) -> Option<Value> {
        let cell = agent.roots.global_value_cells[Self::global_cell_index(name)].get();
        if cell.name != name {
            return None;
        }
        let (global_id, generation) = match &self.global {
            // Read the cached handle in place: `global_object` clones it on
            // every call, and this probe runs on every `LoadIdent`.
            Some(global) => (global.id(), global.generation()),
            None => {
                let global = self.global_object(agent).ok()?;
                (global.id(), global.generation())
            }
        };
        if cell.global_id != global_id || cell.generation != generation {
            return None;
        }
        Some(cell.value)
    }

    /// [`Self::try_global_cell_read`] restricted to a global-object DATA
    /// property (a `var`/function/undeclared binding), refusing a declarative
    /// one. The script-global slot mirror (`ScriptGlobalFlush`/`Reload`) writes
    /// and reads exactly the names a slotified script declared as `var`s, which
    /// only ever bind on the global object — so a declarative cell for the same
    /// name would be a different binding and must not answer.
    pub(crate) fn try_global_var_cell_read(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
    ) -> Option<Value> {
        let cell = agent.roots.global_value_cells[Self::global_cell_index(name)].get();
        if cell.name != name || cell.declarative != 0 {
            return None;
        }
        let (global_id, generation) = match &self.global {
            Some(global) => (global.id(), global.generation()),
            None => {
                let global = self.global_object(agent).ok()?;
                (global.id(), global.generation())
            }
        };
        if cell.global_id != global_id || cell.generation != generation {
            return None;
        }
        Some(cell.value)
    }

    /// Whether EVERY name of [`CompiledBody::ident_names`] resolves at the
    /// global environment record from `env` — the precondition for serving a
    /// body's `LoadIdent` reads from the global-value cell.
    ///
    /// The cell table is shared BY NAME across bodies, so the question is not
    /// whether this body's chain is "clean" but whether the chain can shadow
    /// any name the body reads: another body may have warmed the cell for the
    /// name's GLOBAL binding, and a hit returns that value. One walk at run
    /// entry answers it — a certified body creates no env of its own
    /// (`env_constant`; `with`/`catch`/eval are scanner rejects), and no owner
    /// body of a record in the chain can be running while this one is, so a
    /// binding can only have appeared BEFORE this walk. An OBJECT record (a
    /// `with` scope) is refused outright: its object can gain the property
    /// later without moving the global's generation, which is all the cell's
    /// validation reads.
    pub(crate) fn global_reads_are_unshadowed(env: EnvRef, names: &[crux::AtomId]) -> bool {
        if names.is_empty() {
            return false;
        }
        // The common case: [[Environment]] IS the global record, so nothing can
        // shadow a global read at all.
        if matches!(&*env, EnvRecord::Global(_)) && env.outer().is_none() {
            return true;
        }
        let mut current = env;
        loop {
            match &*current {
                EnvRecord::Global(_) => return true,
                EnvRecord::Object(_) => return false,
                record => {
                    for name in names {
                        if record.has_binding(&crux::lookup(*name)).unwrap_or(true) {
                            return false;
                        }
                    }
                }
            }
            match current.outer() {
                Some(outer) => current = outer,
                None => return false,
            }
        }
    }

    /// Read a declared top-level `var` directly off the global object: the
    /// cached slot when still valid (a direct-mapped probe + key match),
    /// else the reference path (which re-resolves the cache). Every
    /// successful read also records the JIT's global-value cell (Cut 36),
    /// so the compiled `LoadGlobal` fast path warms from the first
    /// interpreter or slow-path read.
    pub(crate) fn load_global_value(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
    ) -> Result<Value, JsError> {
        if let Some((cached_name, slot)) = agent.global_cells[Self::global_cell_index(name)]
            && cached_name == name
        {
            let global = self.global_object(agent)?;
            let key = PropertyKey::String(name);
            if let Some(value) = global.data_property_at(slot, &key).map(|(value, _)| value) {
                Self::record_global_cell(agent, name, value, &global, Some(slot));
                return Ok(value);
            }
        }
        let name_string = crux::lookup(name);
        let reference = match self.global_env_record() {
            // A global identifier read resolves at the global environment: an
            // OBJECT-record binding (var/function) is a global-object property,
            // but a DECLARATIVE-record binding (a top-level let/const/class) is
            // not on the object at all. The old fallback read the object only,
            // so the optimizing tier's env-independent `GlobalLoad` returned
            // `undefined` for a spliced `IdentLoad` of a lexical global.
            Some(env) => {
                crate::context::resolve_binding_from_atom(env, name, self.activation.strict)?
            }
            None => self.global_reference(agent, name)?,
        };
        let value = crate::context::get_value(agent, &reference)?;
        // Warm the JIT's global cell the same way `load_ident` does: an OBJECT
        // binding records its property slot (writable through the cell), a
        // DECLARATIVE binding records its binding index load-only, and the
        // global env's generation bump invalidates it on every mutation.
        if let crate::context::ReferenceBase::Environment(env) = &reference.base
            && let crate::env::EnvRecord::Global(global_env) = &**env
        {
            if env.has_lexical_declaration(&name_string) {
                if let Some(index) = global_env.declarative.index_of(&name_string) {
                    self.warm_global_cell(agent, name, value, Some(index));
                }
            } else {
                self.warm_global_cell(agent, name, value, None);
            }
        } else {
            Self::resolve_global_cell(agent, name);
        }
        Ok(value)
    }

    /// Write a declared top-level `var`: the cached slot's data property
    /// when still valid and writable, else the reference path (which
    /// enforces the strict-mode non-writable error and re-resolves the
    /// cache).
    pub(crate) fn store_global_value(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
        value: Value,
    ) -> Result<(), JsError> {
        if let Some((cached_name, slot)) = agent.global_cells[Self::global_cell_index(name)]
            && cached_name == name
        {
            let global = self.global_object(agent)?;
            if global.write_dictionary_data_property_slot(&PropertyKey::String(name), slot, value) {
                // Mirror the JIT's global-value cell (Cut 36): a plain
                // cached write does not bump the generation, so without the
                // mirror the cell would keep serving the pre-store value to
                // the compiled `LoadGlobal` fast path.
                Self::record_global_cell(agent, name, value, &global, Some(slot));
                // ...and the read-side member cell, so a `globalThis.name`
                // read after this store is not served the old value.
                Self::refresh_member_value_cell(
                    agent,
                    global.id(),
                    global.generation(),
                    name,
                    value,
                );
                return Ok(());
            }
        }
        {
            // The first store of a declared global has no cached slot: resolving
            // the reference and creating the property both allocate, and `value`
            // is held in a Rust local across them. A bare `Value` is not a root
            // under precise roots, so the right-hand side must be registered for
            // the store (the `gl` root-audit probe: an old global object ended up
            // pointing at a recycled young object).
            let mut roots = crux::heap::RootScope::new();
            roots.root_value(value);
            let reference = self.global_reference(agent, name)?;
            crate::context::put_value(agent, &reference, value)?;
        }
        Self::resolve_global_cell(agent, name);
        Ok(())
    }

    /// Write an environment-resolved identifier from a certified body's
    /// `StoreIdent`: the global store cell when the body's globals are
    /// unshadowed and the cached binding is an own writable data property or
    /// a declarative binding with a cached index, otherwise the full
    /// environment resolve. `store_global_value` cannot serve this path: it
    /// writes a global-object property, which for a `let` would be a shadow
    /// property rather than the lexical binding.
    pub(crate) fn store_ident_value(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
        value: Value,
        clean: bool,
    ) -> Result<(), JsError> {
        if clean {
            if self.try_global_cell_store(agent, name, value)? {
                return Ok(());
            }
            if self.try_declarative_cell_store(agent, name, value)? {
                return Ok(());
            }
        }
        let reference = {
            // `value` is held in a Rust local across the resolve and the store,
            // both of which may allocate; see `store_global_value`.
            let mut roots = crux::heap::RootScope::new();
            roots.root_value(value);
            let reference =
                crate::context::resolve_binding_atom(agent, name, self.activation.strict)?;
            crate::context::put_value(agent, &reference, value)?;
            reference
        };
        // Warm the cell for the next read: a DECLARATIVE binding records its
        // binding-vector index (spec 9.1.1.2.5 either stored the value or threw —
        // a const write is a TypeError even in sloppy code — so `value` is what
        // the binding now holds).
        //
        // The object-record case is deliberately NOT warmed here: this is the
        // fallback after `try_global_cell_store` missed, which includes a
        // non-writable property, and a sloppy write to one is a silent no-op —
        // caching the attempted value (`undefined = 5`) would make the next
        // compiled read serve it. The next read re-resolves and warms the cell
        // itself (`load_ident`), which is the value that is actually there.
        if let crate::context::ReferenceBase::Environment(env) = &reference.base
            && let crate::env::EnvRecord::Global(global_env) = &**env
        {
            let name_string = crux::lookup(name);
            if env.has_lexical_declaration(&name_string)
                && let Some(index) = global_env.declarative.index_of(&name_string)
            {
                self.warm_global_cell(agent, name, value, Some(index));
            }
        }
        Ok(())
    }

    /// The `StoreIdent` fast path: write the JIT global-value cell's slot
    /// when the cell is current and names an own writable data property.
    /// Returns `false` when the caller must resolve the binding instead.
    fn try_global_cell_store(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
        value: Value,
    ) -> Result<bool, JsError> {
        let cell = agent.roots.global_value_cells[Self::global_cell_index(name)].get();
        if cell.name != name || cell.declarative != 0 || cell.slot == u32::MAX {
            return Ok(false);
        }
        let global = self.global_object(agent)?;
        if cell.global_id != global.id() || cell.generation != global.generation() {
            return Ok(false);
        }
        let slot = cell.slot as usize;
        if global.write_dictionary_data_property_slot(
            &crux::property::PropertyKey::String(name),
            slot,
            value,
        ) {
            Self::record_global_cell(agent, name, value, &global, Some(slot));
            // The rewrite is in place (the generation stays put), so the
            // read-side member cell must be refreshed or a later
            // `realm.name` read serves the pre-store value.
            Self::refresh_member_value_cell(agent, global.id(), global.generation(), name, value);
            return Ok(true);
        }
        Ok(false)
    }

    /// The declarative half of the `StoreIdent` fast path: write the binding
    /// at the cell's cached index when the cell is current. The global env
    /// bumps the object's generation on every declarative mutation, so the
    /// index can only be stale if some other binding changed, in which case
    /// the generation check misses and the caller resolves.
    fn try_declarative_cell_store(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
        value: Value,
    ) -> Result<bool, JsError> {
        let cell = agent.roots.global_value_cells[Self::global_cell_index(name)].get();
        if cell.name != name || cell.declarative == 0 {
            return Ok(false);
        }
        let global = self.global_object(agent)?;
        if cell.global_id != global.id() || cell.generation != global.generation() {
            return Ok(false);
        }
        let Some(env) = self.global_env_record() else {
            return Ok(false);
        };
        if !matches!(&*env, crate::env::EnvRecord::Global(_)) {
            return Ok(false);
        }
        let index = cell.slot as usize;
        let name_string = crux::lookup(name);
        // The record-level call is what carries the write barrier: a write
        // through `declarative` would name an interior address, so the
        // remembered set would never learn about an old global env gaining a
        // young value (a rope from `consoleInput = consoleInput + ...`).
        let Some(stored) = env.set_value_at(index, &name_string, value, self.activation.strict)?
        else {
            return Ok(false);
        };
        Self::record_declarative_cell(agent, name, stored, &global, index);
        Ok(true)
    }

    /// The global environment record the running chain resolves globals at,
    /// for the declarative cell fast path. The body's `globals_unshadowed`
    /// gate already established that the chain reaches it without a binding
    /// for the stored name.
    fn global_env_record(&self) -> Option<EnvRef> {
        let mut env = self.activation.lexical_env;
        loop {
            if matches!(&*env, crate::env::EnvRecord::Global(_)) {
                return Some(env);
            }
            env = env.outer()?;
        }
    }

    /// The `++`/`--` fast path on a declared top-level `var`: read, update,
    /// and write through one direct-mapped probe and one property-vector
    /// borrow — the composed load/store takes two of each. Returns the
    /// prefix result (the new value) or the postfix result (the ToNumeric
    /// old value). Falls back to the composed path on a stale cell or a
    /// non-writable property (whose strict-mode error the reference path
    /// enforces).
    pub(crate) fn update_global(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
        op: UpdateOp,
        prefix: bool,
    ) -> Result<Value, JsError> {
        if let Some((cached_name, slot)) = agent.global_cells[Self::global_cell_index(name)]
            && cached_name == name
        {
            let global = self.global_object(agent)?;
            let key = PropertyKey::String(name);
            // Read the old value and release the borrow before `to_numeric`:
            // its `ToPrimitive` can run user code (the old code held a
            // mutable borrow across that call). The write below re-validates
            // the key/data/writable state through the slot API.
            if let Some((old, true)) = global.data_property_at(slot, &key) {
                // A Number counter avoids the `to_numeric` call entirely
                // (its result for a Number is the value itself, so the
                // postfix result is `old` unchanged).
                let (new, result) = if let Some(num) = old.as_number() {
                    let delta = if matches!(op, UpdateOp::Increment) {
                        1.0
                    } else {
                        -1.0
                    };
                    (Value::Number(num + delta), old)
                } else {
                    let old_numeric = crux::convert::to_numeric(&old)?;
                    let new = match old_numeric.kind() {
                        ValueKind::Number(n) => {
                            let delta = if matches!(op, UpdateOp::Increment) {
                                1.0
                            } else {
                                -1.0
                            };
                            Value::Number(n + delta)
                        }
                        ValueKind::BigInt(b) => {
                            let one = crux::BigInt::from(1i64);
                            let delta = if matches!(op, UpdateOp::Increment) {
                                one
                            } else {
                                crux::bigint::unary_minus(&one)
                            };
                            Value::BigInt(Handle::new(crux::bigint::add(&b, &delta)))
                        }
                        _ => unreachable!(),
                    };
                    (new, old_numeric)
                };
                if global.write_dictionary_data_property_slot(&key, slot, new) {
                    Self::record_global_cell(agent, name, new, &global, Some(slot));
                    return Ok(if prefix { new } else { result });
                }
                // A valueOf that mutated the global during `to_numeric`
                // invalidated the fast slot; finish through PutValue.
                self.store_global_value(agent, name, new)?;
                return Ok(if prefix { new } else { result });
            }
        }
        let old = self.load_global_value(agent, name)?;
        let (old_numeric, new) = update_value(agent, &op, &old)?;
        self.store_global_value(agent, name, new)?;
        Ok(if prefix { new } else { old_numeric })
    }

    /// The direct-mapped cache index for (object id, name atom).
    pub(crate) fn member_cell_index(object_id: u64, name: crux::AtomId) -> usize {
        (object_id as usize ^ name as usize) & (MEMBER_CELLS - 1)
    }

    /// Refresh the read-side member-value cell after an in-place write of
    /// `object.name`. An in-place value write does not bump the object's
    /// generation, so leaving the cell alone makes a later `obj.name` read
    /// serve the pre-store value; [`crux::object::JsObject::write_data_property_slot`]
    /// keeps its callers honest the same way.
    pub(crate) fn refresh_member_value_cell(
        agent: &mut Agent,
        object_id: u64,
        generation: u32,
        name: crux::AtomId,
        value: Value,
    ) {
        agent.roots.member_value_cells[Self::member_cell_index(object_id, name)].set(
            MemberValueCell {
                id: object_id,
                name,
                generation,
                value,
            },
        );
    }

    /// The direct-mapped cache index for the L1a store cells (a larger
    /// table than the read cells — see [`MEMBER_WRITE_CELLS`]).
    fn member_write_cell_index(object_id: u64, name: crux::AtomId) -> usize {
        (object_id as usize ^ name as usize) & (MEMBER_WRITE_CELLS - 1)
    }

    /// The direct-mapped cache index for the L2 shape-keyed store cells
    /// ([`MEMBER_MAP_WRITE_CELLS`]): hashed on the map id, so every instance
    /// of a shape shares one cell.
    fn member_write_map_cell_index(map_id: u64, name: crux::AtomId) -> usize {
        (map_id as usize ^ name as usize) & (MEMBER_MAP_WRITE_CELLS - 1)
    }

    /// The direct-mapped cache index for (map id, name atom). Part B, B5.2.
    pub(crate) fn member_map_cell_index(map_id: u64, name: crux::AtomId) -> usize {
        (map_id as usize ^ name as usize) & (MEMBER_CELLS - 1)
    }

    /// The direct prototype (id, generation) of `object`, for the map cell's
    /// chain-clean provenance: 0/0 when there is no prototype. The machine
    /// fill gate re-checks the fill-time receiver's own direct prototype
    /// against the pair recorded by the last chain-verified fill.
    fn member_map_proto(object: &Handle<crux::object::JsObject>) -> (u64, u32) {
        match object.get_prototype_of() {
            Ok(Some(proto)) => (proto.id(), proto.generation()),
            _ => (0, 0),
        }
    }

    /// The object part of a value whose own properties the member cells can
    /// serve: plain/array objects and functions (a function's own data
    /// properties — `length`/`name`/`prototype` — live in the ordinary
    /// object's property vector, so `C.prototype` caches like any own data
    /// read), plus a host object whose class declares a read-caching contract
    /// ([`crux::object::JsObject::host_read_caching`]), whose own data reads are
    /// then the ordinary ones. Every other kind (typed arrays, proxies, boxed
    /// primitives, a host object with no contract) stays on the full Get path.
    pub(crate) fn cell_object(value: &Value) -> Option<Handle<crux::object::JsObject>> {
        match value.kind() {
            ValueKind::Object(object)
                if matches!(
                    object.kind,
                    crux::object::ObjectKind::Ordinary | crux::object::ObjectKind::Array(_)
                ) || object.host_read_caching().is_some() =>
            {
                // `kind()` already reconstructed the handle; move it out
                // rather than cloning again (the hot member-read path pays
                // this per read).
                Some(object)
            }
            ValueKind::Function(function) => {
                if matches!(
                    function.object.kind,
                    crux::object::ObjectKind::Ordinary | crux::object::ObjectKind::Array(_)
                ) {
                    Some(function.object_handle())
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// The receiver's object part for the prototype-chain cache. Broader than
    /// [`Self::cell_object`]: an Integer-Indexed receiver is exotic only for
    /// canonical numeric index keys (and `length`, which has its own
    /// shortcut); every other name uses the ordinary own check and prototype
    /// walk. A host object with a read-caching contract is admitted on the same
    /// terms — its chain walk is the ordinary one, and the contract forbids its
    /// hook from shadowing a resolution the walk can find. The own-DATA cells
    /// stay narrower because typed-array elements live outside the property
    /// vector.
    fn chain_object(value: &Value) -> Option<Handle<crux::object::JsObject>> {
        match value.kind() {
            ValueKind::Object(object)
                if matches!(
                    object.kind,
                    crux::object::ObjectKind::Ordinary
                        | crux::object::ObjectKind::Array(_)
                        | crux::object::ObjectKind::IntegerIndexed(_)
                ) || object.host_read_caching().is_some() =>
            {
                Some(object)
            }
            ValueKind::Function(function) => {
                if matches!(
                    function.object.kind,
                    crux::object::ObjectKind::Ordinary | crux::object::ObjectKind::Array(_)
                ) {
                    Some(function.object_handle())
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// The receiver's object map id for the stage-O member-read probe (`0` = a
    /// receiver with no speculatable shape: a primitive or an exotic object).
    pub(crate) fn member_read_map(value: &Value) -> u64 {
        Self::cell_object(value)
            .and_then(|object| object.map.get())
            .map_or(0, |map| map.id())
    }

    /// Record a call site for the I5a probe
    /// (`.notes/archive/perf/optimizing-tier-impl.md`). A no-op unless the probe
    /// wants the record (`feedback::recording`: the diagnostic switch, or a JIT
    /// run whose trial inliner will read the map); `body` is the caller's
    /// compiled body (the record key is `(body, ip)`).
    pub(crate) fn record_call_site(&self, agent: &Agent, body: &CompiledBody, callee: &Value) {
        if !crate::feedback::recording(agent.jit_hook.is_some()) {
            return;
        }
        // A handler runs after the loop's `self.ip += 1`, so the executing step
        // is `self.ip - 1`; the feedback store is keyed by step index (the same
        // index the lift puts in `Op::Call`'s `Imm::Int`).
        let ip = self.activation.ip - 1;
        // A site that is already monomorphically specialized on this callee
        // only records a repeat; skip the callee-body lookup for that steady
        // state.
        if body.record_repeat_call(ip, callee) {
            return;
        }
        let (identity, id, value, certified, steps) = Self::callee_call_info(agent, callee);
        body.record_call(ip, identity, id, value, certified, steps);
    }

    /// The callee's call identity for the I5a/I5c-2a probes:
    /// `(identity, function_id, callee, certified, steps)`. `identity` is the
    /// shared `CompiledBody` pointer (the in-code monomorphism key); the
    /// function id is the splice's resolution key; the `Value` is what
    /// `Op::GuardCallee` compares and what the feedback retains (roots). A
    /// non-function is all-zero (shapeless); a callee with no compiled body (a
    /// builtin) keeps its box identity and a zero id.
    pub(crate) fn callee_call_info(agent: &Agent, callee: &Value) -> (u64, u64, Value, bool, u32) {
        let Some(function) = callee.as_function() else {
            return (0, 0, Value::Undefined, false, 0);
        };
        let id = function.id();
        // The probe only needs the body's pointer and counts; borrow the body
        // rather than cloning the `Rc` out on every call.
        if let Some(data) = agent.ecma_function(&id)
            && let Some(ir) = data.ir.as_deref()
        {
            return (
                ir as *const CompiledBody as u64,
                id,
                *callee,
                ir.scope.is_some(),
                ir.steps.len() as u32,
            );
        }
        (callee.bits(), 0, *callee, false, 0)
    }

    /// Part B, B5.2: map-based read fast path. Check the object's map for
    /// a descriptor of `name`, then read from `in_fields` at the assigned
    /// offset. Returns `None` if not in the map (falls through to
    /// `member_cell_get`'s existing path).
    fn member_cell_get_map(
        agent: &mut Agent,
        object: &Handle<crux::object::JsObject>,
        name: crux::AtomId,
    ) -> Option<Value> {
        let map = object.map.get()?;
        let map_id = map.id();
        // The direct-mapped cache probe: (map_id, name) → field offset. The
        // map's shape is immutable, so a match pins the descriptor; the
        // offset addresses the object's own `in_fields` (shared map,
        // per-object storage).
        let index = Self::member_map_cell_index(map_id, name);
        let cell = agent.member_map_cells[index];
        if cell.map_id == map_id
            && cell.name == name
            && let Some(value) = object.map_field(cell.slot)
        {
            // Warm the JIT's member-value probe too: a map-served read is an
            // own data property like the slot path's, so the compiled
            // `GetMemberName` probe (id + name + generation validation)
            // serves the next read as a native load.
            agent.roots.member_value_cells[Self::member_cell_index(object.id(), name)].set(
                MemberValueCell {
                    id: object.id(),
                    name,
                    generation: object.generation(),
                    value,
                },
            );
            return Some(value);
        }
        // Cache miss (a cold shape or an evicted entry): resolve through the
        // descriptor scan and re-cache the offset. A read-record never
        // validates the prototype chain (the own property shadows it), so
        // `clean` is 0 — the compiled vector-free FILL gate (which needs a
        // chain-verified record) declines on this cell until a fill
        // re-records it.
        let key = PropertyKey::String(name);
        let slot = map.field_offset(&key)?;
        let value = object.map_field(slot)?;
        // Record the descriptor's writability (pinned by the map id): the
        // compiled vector-free update gate inlines a written writable field
        // and declines a non-writable one to the exact helper.
        let writable = map
            .find_ordinal(&key)
            .and_then(|ord| map.descriptor_at(ord))
            .is_some_and(|(_, _, attrs)| attrs.writable());
        let (proto_id, proto_gen) = Self::member_map_proto(object);
        agent.member_map_cells[index] = MemberMapCell {
            map_id,
            name,
            slot,
            clean: 0,
            proto_id,
            proto_gen,
            writable: u32::from(writable),
            count: map.descriptor_count() as u32,
        };
        agent.roots.member_value_cells[Self::member_cell_index(object.id(), name)].set(
            MemberValueCell {
                id: object.id(),
                name,
                generation: object.generation(),
                value,
            },
        );
        Some(value)
    }

    /// The warm member-read probes shared by `member_cell_get` and the
    /// register executor's member-read arms: the generation-validated value
    /// cell first (a pure (id, name, generation) compare — no map read, no
    /// in-fields access, no per-read cache write), then the map live-field
    /// read, which warms the value cell on its hit so the next read — and
    /// the JIT's inline probe, which sees only the value cell — is served
    /// by the pure compare. `#[inline(always)]` so a warm register read
    /// folds into the executor arm with no out-of-line call; `None` means
    /// both probes missed and the caller falls back to the full resolution
    /// (which re-runs these probes, then the slot/vector and chain paths).
    #[inline(always)]
    pub(crate) fn member_cell_warm_probe(
        agent: &mut Agent,
        object: &Handle<crux::object::JsObject>,
        name: crux::AtomId,
    ) -> Option<Value> {
        let index = Self::member_cell_index(object.id(), name);
        let cell = agent.roots.member_value_cells[index].get();
        if cell.id == object.id() && cell.name == name && cell.generation == object.generation() {
            return Some(cell.value);
        }
        Self::member_cell_get_map(agent, object, name)
    }

    /// The cached read of `object.name` — an own data property on a plain
    /// object at the direct-mapped slot, re-validated against the stored key
    /// and property kind. `None` falls back to the full Get (which then
    /// re-resolves the cache). The fronting value cache (Cut 35 slice 11)
    /// returns the value with no property-vector borrow when the object's
    /// generation matches the cached read (every own-property mutation path
    /// bumps the generation, including `set_key`'s in-place value update).
    pub(crate) fn member_cell_get(
        agent: &mut Agent,
        object: &Value,
        name: crux::AtomId,
    ) -> Option<Value> {
        let object = Self::cell_object(object)?;
        // A dense Array's `length` is authoritative in the slots cell, not the
        // `properties[0]` mirror (the compiled dense append updates the cell
        // in machine code and leaves the mirror stale until a spill or a
        // generic length change re-syncs it). Serve the cell.
        if name == Self::length_atom()
            && let crux::object::ObjectKind::Array(slots) = &object.kind
            && slots.dense.get()
        {
            return Some(Value::Number(slots.length.get()));
        }
        if let Some(value) = Self::member_cell_warm_probe(agent, &object, name) {
            return Some(value);
        }
        let index = Self::member_cell_index(object.id(), name);
        let slot = match agent.member_cells[index] {
            Some((cached_id, cached_name, slot))
                if cached_id == object.id() && cached_name == name =>
            {
                slot
            }
            _ => {
                // Cut 23 (proto-keyed fallback): fresh objects (a
                // constructor's new `this`) share their prototype's shape,
                // so the slot cached for the prototype is validated against
                // this object's own vector below — a divergent layout
                // misses and re-resolves.
                let proto_handle = object.get_prototype_of().ok()?;
                let proto = proto_handle.as_ref()?;
                if !matches!(
                    proto.kind,
                    crux::object::ObjectKind::Ordinary | crux::object::ObjectKind::Array(_)
                ) {
                    return None;
                }
                let proto_index = Self::member_cell_index(proto.id(), name);
                let (cached_proto, cached_name, slot) = agent.member_proto_cells[proto_index]?;
                if cached_proto != proto.id() || cached_name != name {
                    return None;
                }
                slot
            }
        };
        let value = object
            .data_property_at(slot, &PropertyKey::String(name))
            .map(|(value, _)| value)?;
        agent.roots.member_value_cells[index].set(MemberValueCell {
            id: object.id(),
            name,
            generation: object.generation(),
            value,
        });
        Some(value)
    }

    /// The direct-mapped cache index for (object id, name) chain reads.
    fn member_chain_index(object_id: u64, name: crux::AtomId) -> usize {
        (object_id as usize ^ name as usize) & (MEMBER_CELLS - 1)
    }

    /// The cached prototype-chain member read: returns the value when a
    /// chain cell validates — either the identity-keyed cell (Cut 23/2026-09-
    /// 01: receiver id/name/generation and every cached link's (id,
    /// generation) still match — an own property appearing on the receiver,
    /// a link's own structural mutation (a define, a delete, a proto
    /// replacement) bumps a generation and misses) or the map-keyed cell
    /// (Cut 75: receiver's CURRENT map matches the recorded map id AND it
    /// does not own `name`, re-checked per hit with `has_own_property_atom`;
    /// the links are then validated the same way). Links below the found
    /// one cannot shadow its own data property, so the probe never walks
    /// past the cached links. The resolved value is re-read LIVE from
    /// the found link (its member value cell when warm, else the recorded
    /// vector slot): the chain cell caches the resolution, not the value, so
    /// a VALUE write to the found link's own property — a warm store that
    /// must not bump the link's generation under the L1c record discipline —
    /// is always observed. `None` falls back to the full Get (which then
    /// re-resolves).
    pub(crate) fn member_chain_get(
        agent: &mut Agent,
        object: &Value,
        name: crux::AtomId,
    ) -> Option<Value> {
        let object = Self::chain_object(object)?;
        // (a) Identity-keyed: the receiver itself re-reads its resolution.
        let index = Self::member_chain_index(object.id(), name);
        let cell = agent.member_chain_cells[index];
        if cell.id == object.id()
            && cell.name == name
            // The receiver generation is the cheap proof that no own `name`
            // appeared since the resolution was recorded — but dense element
            // writes (push/pop/length ops) bump it too, so a stack built with
            // `push` re-resolves its method reads on every iteration even
            // though the writes never touch the vector's string keys. For an
            // Array whose own non-index names live only in the (small)
            // properties vector, absence of the name is authoritative and
            // generation-free, so a mismatched stamp need not miss.
            && (cell.generation == object.generation()
                || Self::chain_shadow_free_without_generation(&object, name))
            && let Some(value) = Self::chain_cell_read(
                agent,
                &object,
                name,
                cell.slot,
                cell.link_count,
                cell.links,
            )
        {
            return Some(value);
        }
        // (b) Map-keyed (Cut 75): a per-iteration-fresh receiver never hits
        // the identity cell, so every read pays the full [[Get]]. Any
        // receiver whose CURRENT map matches the recorded map id SHARES the
        // recorded resolution when it does not own `name` (re-checked per
        // hit with `has_own_property_atom` — authoritative for both the
        // deferred map-field state and the materialized vector state, so a
        // vector-only or accessor-converted own `name` cannot be masked).
        // A structural change since the record either transitions the map
        // (id mismatch), adds an own `name` (the re-check misses), or drops
        // the object to dictionary mode (map None) — all miss.
        let map = object.map.get()?;
        let map_index = Self::member_map_cell_index(map.id(), name);
        let cell = &agent.member_chain_map_cells[map_index];
        if cell.id == map.id()
            && cell.name == name
            && !object.has_own_property_atom(name)
            && let Some(value) =
                Self::chain_cell_read(agent, &object, name, cell.slot, cell.link_count, cell.links)
        {
            // Warm the IDENTITY cell for this receiver as well. A compiled read
            // only probes the identity table, and this arm is the only thing
            // that resolves a receiver whose own identity cell is cold (a fresh
            // instance, or a later run whose map cell is already warm) — so
            // without this record every subsequent read of this receiver pays
            // the full [[Get]] again: the arm serves it, `resolve_chain_cell`
            // is never reached, and the machine probe declines forever. The
            // record is exact: `chain_cell_read` just validated the links
            // against THIS receiver's live chain and re-read the value, and the
            // own-`name` absence was just re-checked.
            //
            // Only written when a compiled tier can use it, and only for a
            // receiver the machine probe will accept:
            //
            // - no JIT hook means no machine reader at all (a `--jitless`
            //   run), where the write is pure cost: the interpreter's own
            //   identity arm saves only a `has_own_property_atom` scan, less
            //   than the 64-byte store (measured: `set_churn` +10%, `push_pop`
            //   +9% in `--jitless` with an unconditional write);
            // - `named_version == 0` is the compiled probe's layout-safe escape
            //   from its generation check, so the record validates even when an
            //   internal-slot mutation bumps the generation between reads (a
            //   Set/Map receiver). A receiver that owns names would need an
            //   unchanged generation, which a receiver this arm had to resolve
            //   — one whose identity cell is cold — has not demonstrated.
            //
            // An Array / TypedArray receiver is skipped for the same reason
            // every compiled probe declines it up front (`array_dense`/
            // `typed_array` set, so an identity record could never validate).
            if agent.jit_hook.is_some()
                && object.named_version.get() == 0
                && !matches!(
                    object.kind,
                    crux::object::ObjectKind::Array(_)
                        | crux::object::ObjectKind::IntegerIndexed(_)
                )
            {
                // Re-read the cell: the hit's own borrow of the map table is
                // dead, and `MemberChainCell` is `Copy`.
                let recorded = agent.member_chain_map_cells[map_index];
                agent.member_chain_cells[Self::member_chain_index(object.id(), name)] =
                    MemberChainCell {
                        id: object.id(),
                        name,
                        generation: object.generation(),
                        slot: recorded.slot,
                        link_count: recorded.link_count,
                        links: recorded.links,
                    };
            }
            return Some(value);
        }
        None
    }

    /// The shared chain-cell hit tail: validate the recorded links against
    /// the receiver's CURRENT prototype chain (walking from the receiver's
    /// prototype and comparing each link's (id, generation) — a mutation
    /// anywhere bumps one and misses), then re-read the found property LIVE
    /// (the found link's member value cell when warm, else the recorded
    /// vector slot — the slot is stable while the link's generation is
    /// unchanged, which the walk just validated). `None` on any validation
    /// miss.
    fn chain_cell_read(
        agent: &mut Agent,
        object: &Handle<crux::object::JsObject>,
        name: crux::AtomId,
        slot: usize,
        link_count: u8,
        links: [(u64, u32); 2],
    ) -> Option<Value> {
        let mut link = object.get_prototype_of().ok().flatten();
        let mut found: Option<Handle<crux::object::JsObject>> = None;
        for (expected_id, expected_gen) in links.iter().take(link_count as usize) {
            let current = link?;
            if current.id() != *expected_id || current.generation() != *expected_gen {
                return None;
            }
            found = Some(current);
            link = current.get_prototype_of().ok().flatten();
        }
        let found_link = found?;
        // The live re-read: the found link's member value cell, when warm,
        // IS the current value (every warm L1a store fronts it, every
        // structural change bumps past it). Otherwise read the recorded
        // vector slot directly — the slot is stable while the link's
        // generation is unchanged, which the walk just validated.
        let vindex = Self::member_cell_index(found_link.id(), name);
        let vcell = agent.roots.member_value_cells[vindex].get();
        if vcell.id == found_link.id()
            && vcell.name == name
            && vcell.generation == found_link.generation()
        {
            return Some(vcell.value);
        }
        let key = PropertyKey::String(name);
        // The found property converted to an accessor: the structural change
        // bumped the link's generation, so the walk above would have missed;
        // this is the exact fallback for a missed bump.
        let value = found_link
            .data_property_at(slot, &key)
            .map(|(value, _)| value)?;
        // Re-warm the derived value cell: a collection clears it
        // (`Agent::clear_derived_caches`), and without this the compiled
        // chain probe would miss on every iteration for the rest of the run
        // (the helper serves the read but never re-fronts the cell).
        agent.roots.member_value_cells[vindex].set(MemberValueCell {
            id: found_link.id(),
            name,
            generation: found_link.generation(),
            value,
        });
        Some(value)
    }

    /// Whether an own `name` on `object` is ruled out WITHOUT the object's
    /// generation stamp: an Array's map never describes keys (Array defines
    /// bypass the map machinery), so an Array owns a non-index name only in
    /// the properties vector — an absent name there is authoritative, and a
    /// dense element write (which bumps the generation but never touches the
    /// vector's names) cannot have introduced it. Index names are excluded: a
    /// dense element is an own property that lives in the buffer, invisible
    /// to the vector scan. A large property set bails to the generation stamp
    /// rather than pay a long scan per read. See `member_chain_get`.
    fn chain_shadow_free_without_generation(
        object: &Handle<crux::object::JsObject>,
        name: crux::AtomId,
    ) -> bool {
        if !matches!(object.kind, crux::object::ObjectKind::Array(_)) {
            return false;
        }
        // The Array map is the canonical empty map by construction; if it
        // ever describes keys the vector scan is not authoritative.
        if object.map.get().is_some_and(|m| m.descriptor_count() != 0) {
            return false;
        }
        let key = PropertyKey::String(name);
        if crux::object::array_index_of(&key).is_some() {
            return false;
        }
        const MAX_OWN_FOR_SCAN: usize = 32;
        if object.own_property_count() > MAX_OWN_FOR_SCAN {
            return false;
        }
        !object.has_own_property_atom(name)
    }

    /// Record a prototype-chain read for `(object, name)` resolved by the
    /// full Get: walk up to two plain prototype links, cache (receiver
    /// generation, the links' (id, generation) up to the link holding the
    /// own DATA property, its vector slot) so a later read re-validates
    /// instead of re-walking, and warm the found link's member value cell
    /// (the oracle chain hits re-read through). An own property on the
    /// RECEIVER (a data own prop would have hit `member_cell_get`; an
    /// accessor must not cache the getter's value), an accessor on a link
    /// (the [[Get]] stops there), a non-plain link, a property deeper than
    /// two links, or a miss records nothing.
    pub(crate) fn resolve_chain_cell(agent: &mut Agent, object: &Value, name: crux::AtomId) {
        let Some(object) = Self::chain_object(object) else {
            return;
        };
        let key = PropertyKey::String(name);
        // An Integer-Indexed exotic intercepts every canonical numeric index
        // key — valid (`"0"`) or invalid (`"1.5"`) — and reads it from the
        // buffer (or *undefined*) without consulting the prototype. Such a
        // key must never be recorded as a chain resolution.
        if matches!(object.kind, crux::object::ObjectKind::IntegerIndexed(_))
            && crux::object::is_canonical_numeric_index(&key)
        {
            return;
        }
        if object.has_own_property_atom(name) {
            return;
        }
        let mut links = [(0u64, 0u32); 2];
        let mut count = 0usize;
        let mut link = object.get_prototype_of().ok().flatten();
        while count < 2 {
            let Some(current) = link else {
                return;
            };
            if !matches!(
                current.kind,
                crux::object::ObjectKind::Ordinary | crux::object::ObjectKind::Array(_)
            ) {
                return;
            }
            links[count] = (current.id(), current.generation());
            count += 1;
            if let Some(slot) = current.property_slot(&key) {
                let resolved = current.with_property_at(slot, |stored, property| {
                    if *stored != key {
                        return Err(());
                    }
                    match &property.kind {
                        crux::object::PropertyKind::Data { value, .. } => Ok(*value),
                        _ => Err(()),
                    }
                });
                match resolved {
                    // The property found on this link: a data prop caches,
                    // an accessor does not (the read runs the getter).
                    Some(Ok(value)) => {
                        let index = Self::member_chain_index(object.id(), name);
                        agent.member_chain_cells[index] = MemberChainCell {
                            id: object.id(),
                            name,
                            generation: object.generation(),
                            slot,
                            link_count: count as u8,
                            links,
                        };
                        // Cut 75: also record the MAP-keyed chain cell so
                        // every OTHER fresh object on the same map shares
                        // this resolution (the identity cell above is
                        // per-receiver and can never serve a fresh
                        // instance). The receiver's map is the sharing key;
                        // each hit re-checks that the CURRENT receiver does
                        // not own `name` (has_own_property_atom), so only
                        // the recording instance's own-absence (the entry
                        // guard above) plus the shared map are baked in.
                        //
                        // Only for a name the map does NOT describe. A
                        // compiled hit cannot re-check own-name absence (that
                        // is a vector scan), so it rules it out structurally:
                        // "the map does not describe `name`" plus "the
                        // receiver's own keys are all map descriptors" (both
                        // gates in the emitters) is the same proof. Without
                        // this guard a described-but-UNWRITTEN hole — absent
                        // on the recording instance, so it resolved up the
                        // chain — would be recorded here, and an instance that
                        // did write that field would read the prototype's
                        // value over its own.
                        if let Some(map) = object.map.get()
                            && map.find(&key).is_none()
                        {
                            let map_index = Self::member_map_cell_index(map.id(), name);
                            agent.member_chain_map_cells[map_index] = MemberChainCell {
                                id: map.id(),
                                name,
                                generation: object.generation(),
                                slot,
                                link_count: count as u8,
                                links,
                            };
                        }
                        // Warm the found link's (link, name) member value
                        // cell: a chain hit re-reads the found property
                        // through that oracle (see `member_chain_get`), so
                        // it must be warm for the next hit to skip the
                        // vector read.
                        let vindex = Self::member_cell_index(current.id(), name);
                        agent.roots.member_value_cells[vindex].set(MemberValueCell {
                            id: current.id(),
                            name,
                            generation: current.generation(),
                            value,
                        });
                        return;
                    }
                    Some(Err(())) => return,
                    None => {}
                }
            }
            link = current.get_prototype_of().ok().flatten();
        }
    }

    /// The direct-mapped cache index for the write-side chain cache.
    pub(crate) fn member_store_cell_index(proto_id: u64, atom: crux::AtomId) -> usize {
        (proto_id as usize ^ atom as usize) & (MEMBER_CELLS - 1)
    }

    /// The write-side chain-cache probe (Cut 22): re-validates a cached
    /// "the chain from this prototype holds no accessor/non-writable for
    /// this key" verdict by walking the chain links and comparing their
    /// generations — a mutation anywhere bumps a generation and misses.
    fn member_store_cell_probe(
        agent: &mut Agent,
        proto: &Handle<crux::object::JsObject>,
        atom: crux::AtomId,
    ) -> bool {
        let index = Self::member_store_cell_index(proto.id(), atom);
        let Some((cached_proto, cached_atom, len, gens)) = agent.member_store_cells[index] else {
            return false;
        };
        if cached_proto != proto.id() || cached_atom != atom {
            return false;
        }
        // The walk starts at the prototype itself (the first recorded link)
        // and compares every link's generation — a mutation anywhere in the
        // chain bumps one and misses.
        let mut link = Some(*proto);
        for &expected in gens.iter().take(len as usize) {
            let Some(current) = link else { return false };
            if current.generation() != expected {
                return false;
            }
            link = current.get_prototype_of().ok().flatten();
        }
        true
    }

    /// Resolve and cache the "chain is safe" verdict for (receiver, key):
    /// walk the chain from the receiver's prototype, recording each
    /// Ordinary/Array link's generation. Safe means every link either lacks
    /// the key or holds a writable data property — where [[Set]] stops and
    /// defines on the receiver (spec 10.1.9.4). `false` = not cacheable (an
    /// exotic link, an accessor, or a non-writable data property) — the
    /// caller falls back to the full [[Set]].
    fn member_store_cell_resolve(
        agent: &mut Agent,
        receiver: &crux::object::JsObject,
        key: &PropertyKey,
        atom: crux::AtomId,
    ) -> bool {
        let Some(proto) = receiver.get_prototype_of().ok().flatten() else {
            // No chain: [[Set]] always defines on the receiver (handled
            // directly by the caller, no cache needed).
            return true;
        };
        if !matches!(
            proto.kind,
            crux::object::ObjectKind::Ordinary | crux::object::ObjectKind::Array(_)
        ) {
            return false;
        }
        let mut gens = [0u32; 4];
        let mut len = 0usize;
        let mut link = Some(proto);
        while let Some(current) = link {
            if len >= 4 {
                return false;
            }
            if !matches!(
                current.kind,
                crux::object::ObjectKind::Ordinary | crux::object::ObjectKind::Array(_)
            ) {
                return false;
            }
            match current.get_own_property_key(key).ok().flatten() {
                Some(prop) => match &prop.kind {
                    crux::object::PropertyKind::Data { writable, .. } if *writable => {
                        // The writable-data stop: [[Set]] defines on the
                        // receiver; the stop link's generation is recorded
                        // so a later accessor conversion invalidates.
                        gens[len] = current.generation();
                        len += 1;
                        break;
                    }
                    _ => return false, // an accessor or non-writable data
                },
                None => {
                    gens[len] = current.generation();
                    len += 1;
                    link = current.get_prototype_of().ok().flatten();
                }
            }
        }
        let index = Self::member_store_cell_index(proto.id(), atom);
        agent.member_store_cells[index] = Some((proto.id(), atom, len as u32, gens));
        true
    }

    /// Resolve the store verdict for a given prototype (no receiver),
    /// returning the cache entry `(proto_id, atom, len, gens)` so the
    /// caller can directly set it (used by construct cache pre-warm).
    pub(crate) fn member_store_cell_resolve_raw(
        _agent: &mut Agent,
        proto: crux::handle::Handle<crux::object::JsObject>,
        atom: crux::AtomId,
    ) -> Option<(u64, crux::AtomId, u32, [u32; 4])> {
        let mut gens = [0u32; 4];
        let mut len = 0usize;
        let mut link: Option<crux::handle::Handle<crux::object::JsObject>> = Some(proto);
        while let Some(current) = link {
            if len >= 4 {
                return None;
            }
            if !matches!(
                current.kind,
                crux::object::ObjectKind::Ordinary | crux::object::ObjectKind::Array(_)
            ) {
                return None;
            }
            let key = PropertyKey::String(atom);
            match current.get_own_property_key(&key).ok().flatten() {
                Some(prop) => match &prop.kind {
                    crux::object::PropertyKind::Data { writable, .. } if *writable => {
                        gens[len] = current.generation();
                        len += 1;
                        break;
                    }
                    _ => return None,
                },
                None => {
                    gens[len] = current.generation();
                    len += 1;
                    link = current.get_prototype_of().ok().flatten();
                }
            }
        }
        Some((proto.id(), atom, len as u32, gens))
    }

    /// The fresh-property write fast path (Cut 22): a plain ordinary
    /// receiver with the key absent and a cache-verified accessor-free
    /// chain defines the new property directly — no [[Set]] chain walk, no
    /// descriptor/validate machinery. Returns false to fall back to the
    /// full [[Set]].
    ///
    /// A computed key whose `ToPropertyKey` produced a string atom takes the
    /// same path: the define depends on the key's identity, not on how the
    /// syntax spelled it, and `o[x] = v` on a fresh object is the same
    /// operation as `o.x = v`.
    fn fast_fresh_store(
        &mut self,
        agent: &mut Agent,
        object: &Value,
        key: &PropertyKeyName,
        value: &Value,
    ) -> Result<bool, JsError> {
        let Some(atom) = name_atom(key) else {
            return Ok(false);
        };
        let receiver = match object.kind() {
            ValueKind::Object(obj) => obj,
            ValueKind::Function(f) => {
                // A structural store is an observation: a deferred function
                // defines its boilerplate own properties first, so the new key
                // lands after them (own-key order is observable).
                crate::function::ensure_function_properties(agent, &f)?;
                f.object_handle()
            }
            _ => return Ok(false),
        };
        if !matches!(receiver.kind, crux::object::ObjectKind::Ordinary) {
            return Ok(false);
        }
        let property_key = PropertyKey::String(atom);
        // Lazy `prototype`: writing a pending function's `prototype`
        // property must materialize it first — the fresh define below would
        // otherwise create a w/e/c property instead of updating the fixed
        // spec descriptor in place (the existing check after this then sees
        // the property and falls back to the in-place update path).
        crate::function::maybe_materialize_deferred_own(agent, &receiver, &property_key)?;
        // An existing property: the in-place update path handles it. For a
        // map-shaped object (the map describes the key) the field state is
        // the authoritative own-property signal — the field is written iff
        // the property vector holds the key (every mapped write mirrors
        // both, and a delete drops the object to dictionary mode), so the
        // property-vector scan is skipped.
        let existing = if let Some(map) = receiver.map.get() {
            match map.field_offset(&property_key) {
                Some(offset) => receiver.map_field(offset).is_some(),
                // A vector-free object's own properties ARE the map's
                // descriptors (Option-3), so a key the map does not describe
                // is absent and the property-vector scan below would repeat
                // the same miss. `SLAG_DEFINE_FAST=0` restores the scan for a
                // same-binary A/B.
                None if define_fast() && receiver.props_deferred.get() => false,
                None => receiver.get_own_property_key(&property_key)?.is_some(),
            }
        } else {
            receiver.get_own_property_key(&property_key)?.is_some()
        };
        if existing {
            return Ok(false);
        }
        let defined = if let Some(proto) = receiver.get_prototype_of()? {
            if !Self::member_store_cell_probe(agent, &proto, atom)
                && !Self::member_store_cell_resolve(agent, &receiver, &property_key, atom)
            {
                return Ok(false);
            }
            receiver.fresh_data_define_at(&property_key, *value)
        } else {
            // No chain: [[Set]] always defines on the receiver.
            receiver.fresh_data_define_at(&property_key, *value)
        };
        let Some((slot, writable)) = defined else {
            return Ok(false);
        };
        // Part B, B5.2/B5.4: `fresh_data_define_at` reported the descriptor
        // the define left (a fresh transition or a boilerplate pre-sized
        // field), so the (map_id, name) → offset cell is recorded without
        // re-finding the descriptor the define just created. A vector-only
        // key reports no ordinal — it has no field to pin.
        if let (Some(slot), Some(map)) = (slot, receiver.map.get()) {
            let map_id = map.id();
            let index = Self::member_map_cell_index(map_id, atom);
            let (proto_id, proto_gen) = Self::member_map_proto(&receiver);
            // `clean` 1: this fill only succeeded because the chain-verified
            // verdict (the probe above) held, so the cell records the
            // receiver's direct prototype for the compiled vector-free fill
            // gate to re-check.
            agent.member_map_cells[index] = crate::ir::MemberMapCell {
                map_id,
                name: atom,
                slot,
                clean: 1,
                proto_id,
                proto_gen,
                writable: u32::from(writable),
                count: map.descriptor_count() as u32,
            };
        }
        // Cut 35 slice 32: the store-then-read pattern (a constructor writing
        // `this.x` and the caller reading `o.x` right after) — front the
        // just-defined property in the read-side value cache so the next
        // `member_cell_get` returns it with no property-vector borrow or
        // proto-keyed fallback.
        let index = Self::member_cell_index(receiver.id(), atom);
        agent.roots.member_value_cells[index].set(MemberValueCell {
            id: receiver.id(),
            name: atom,
            generation: receiver.generation(),
            value: *value,
        });
        Ok(true)
    }

    /// Resolve and cache the slot of `object`'s own data property for
    /// `name` (only plain ordinary/array objects use the linear store).
    pub(crate) fn resolve_member_cell(agent: &mut Agent, object: &Value, name: crux::AtomId) {
        let Some(object) = Self::cell_object(object) else {
            return;
        };
        let key = PropertyKey::String(name);
        if let Some(slot) = object.property_slot(&key)
            && let Some((value, _)) = object.data_property_at(slot, &key)
        {
            let index = Self::member_cell_index(object.id(), name);
            agent.member_cells[index] = Some((object.id(), name, slot));
            agent.roots.member_value_cells[index].set(MemberValueCell {
                id: object.id(),
                name,
                generation: object.generation(),
                value,
            });
            // Cut 23: cache the slot for the prototype too — fresh
            // instances of the same shape hit the proto-keyed fallback
            // in `member_cell_get` (validated per access).
            if let Ok(Some(proto)) = object.get_prototype_of()
                && matches!(
                    proto.kind,
                    crux::object::ObjectKind::Ordinary | crux::object::ObjectKind::Array(_)
                )
            {
                let proto_index = Self::member_cell_index(proto.id(), name);
                agent.member_proto_cells[proto_index] = Some((proto.id(), name, slot));
            }
        }
    }

    /// The direct-mapped cache index for (object id, array index).
    fn array_element_index(object_id: u64, index: u64) -> usize {
        (object_id as usize ^ index as usize) & (MEMBER_CELLS - 1)
    }

    /// The object side of a value whose own properties the L1a store cell
    /// can serve: Ordinary objects and functions with an Ordinary object
    /// part. Arrays are excluded — their `length`/canonical-index writes
    /// are exotic intercepts (ArraySetLength, element defines) the store
    /// cell must never bypass. Every other kind stays on the full [[Set]].
    fn store_cell_object(value: &Value) -> Option<Handle<crux::object::JsObject>> {
        match value.kind() {
            ValueKind::Object(object)
                if matches!(object.kind, crux::object::ObjectKind::Ordinary) =>
            {
                Some(object)
            }
            ValueKind::Function(function) => {
                if matches!(function.object.kind, crux::object::ObjectKind::Ordinary) {
                    Some(function.object_handle())
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// An in-place VALUE write does not bump the receiver's generation (the L1c
    /// discipline), and the name-keyed global-value cell is validated by exactly
    /// that generation — so a write to a global object through a MEMBER store
    /// would otherwise leave a global read (a compiled `LoadIdent`/`LoadGlobal`,
    /// or the interpreter's mirror) serving the pre-write value. Refresh the
    /// cell here, the way the compiled `StoreGlobal` does; the id compare keeps
    /// an ordinary object's write at two compares. Structural changes
    /// (define/delete/accessor conversion/map transition) bump through their own
    /// paths and invalidate the cell normally.
    pub(crate) fn refresh_global_read_cell(
        agent: &mut Agent,
        object: &Handle<crux::object::JsObject>,
        name: crux::AtomId,
        value: Value,
    ) {
        let index = name as usize & (GLOBAL_CELLS - 1);
        let cell = agent.roots.global_value_cells[index].get();
        if cell.name == name && cell.global_id == object.id() {
            agent.roots.global_value_cells[index]
                .set(crate::jit::GlobalValueCell { value, ..cell });
        }
    }

    /// The L1a warm-store fast path (a store-side cell mirroring the read
    /// cells, put_value's hot member-write path): a write to `base.name`
    /// whose cached (id, name, generation) matches stores directly into the
    /// recorded property-vector slot — no namespace/receiver probes, no
    /// primitive boxing, no `find_ecma_accessor` own-property lookup, no
    /// descriptor machinery. Sound because an own writable data property
    /// shadows the whole chain (spec 7.3.3 step 3 consults the chain only
    /// when the own property is absent), so no setter tracking is needed;
    /// a structural change (a redefine, a delete, an accessor conversion)
    /// bumps the generation and misses the cell. VALUE writes take the L1c
    /// no-bump discipline (see `write_data_property_slot`): the read-side
    /// value cell is refreshed here, so the value caches stay exact without
    /// invalidating every other (id, generation)-keyed entry on a value
    /// write. The caller (put_value) has already gated receiver == base on
    /// an Object/Function with a string key. Returns true when the store
    /// happened; false falls back to the full [[Set]].
    pub(crate) fn warm_store_put(
        agent: &mut Agent,
        base: &Value,
        name: crux::AtomId,
        value: Value,
    ) -> bool {
        let Some(object) = Self::store_cell_object(base) else {
            return false;
        };
        // No own properties and no vector-free map fields: there is nothing a
        // (id, name) store cell could name, and the map-field fallback has no
        // descriptor to serve — the caller's fresh-define path owns this case.
        // A fresh object is exactly this state, and it is the common store.
        if !object.props_deferred.get() && object.own_property_count() == 0 {
            return false;
        }
        // A vector-free receiver keeps its own properties in map fields, so the
        // (id, name) cell's vector slot cannot serve it (`write_data_property_slot`
        // declines an empty vector). The shared shape cell pins the descriptor
        // ordinal instead: a hit writes the field with no descriptor scan.
        if object.props_deferred.get() {
            return Self::warm_store_deferred(agent, &object, name, value);
        }
        let index = Self::member_write_cell_index(object.id(), name);
        let Some(cell) = agent.member_write_cells[index] else {
            return Self::warm_store_fallback(agent, &object, name, value);
        };
        if cell.id != object.id() || cell.name != name || cell.generation != object.generation() {
            return Self::warm_store_fallback(agent, &object, name, value);
        }
        // The cell pinned the inline-field mirror (map id + offset) when it
        // was recorded under the same generation gate that pins the slot; a
        // map id pins the descriptor layout, so the mirror writes at the
        // offset with no descriptor re-scan. An unpinned cell (dictionary
        // mode / unmapped property) falls back to the scan.
        let pinned_field =
            (cell.field != MEMBER_WRITE_FIELD_NONE).then_some((cell.map_id, cell.field as usize));
        if !object.write_data_property_slot(
            &PropertyKey::String(name),
            cell.slot,
            value,
            pinned_field,
        ) {
            return false;
        }
        // The L1c record discipline: an in-place VALUE write does not bump
        // the generation (`write_data_property_slot` mirrors the field and
        // writes the vector slot in place) — an own writable data property
        // shadows the whole chain (spec 7.3.3), so no setter/chain
        // tracking is needed, and the store cell stays valid at the
        // UNCHANGED generation (no structural change happened, so its
        // recorded slot/map/field still hold). Only the read-side value
        // cell needs the refresh: front the fresh value at the current
        // generation so the next read — and the compiled `GetMemberName`
        // probe — hits without a property-vector access. Structural
        // changes (define/delete/accessor conversion/map transition) still
        // bump through their own paths.
        let generation = object.generation();
        // The read-side value cell keeps the SMALL table's index (the JIT's
        // compiled probe and every read path mask by MEMBER_CELLS - 1); only
        // the store-cell probe/record use the larger write table.
        let read_index = Self::member_cell_index(object.id(), name);
        agent.roots.member_value_cells[read_index].set(MemberValueCell {
            id: object.id(),
            name,
            generation,
            value,
        });
        Self::refresh_global_read_cell(agent, &object, name, value);
        true
    }

    /// The L2 shape-keyed fallback of [`Self::warm_store_put`]: a store
    /// loop whose object working set exceeds `MEMBER_WRITE_CELLS` thrashes
    /// the (id, name) write table, but every instance of one shape shares
    /// its (map id, name) cell. A hit stores directly at the recorded slot
    /// with the pinned inline-field mirror, exactly like the identity path
    /// (an own writable data property shadows the whole chain, spec 7.3.3;
    /// the map-id compare pins the layout — a structural change transitions
    /// the object off the recorded map, so a miss falls back). Only
    /// map-described inline keys are ever recorded, so the pinned mirror is
    /// always real. Returns true when the store happened; false falls back
    /// to the full [[Set]].
    fn warm_store_map_put(
        agent: &mut Agent,
        object: &Handle<crux::object::JsObject>,
        name: crux::AtomId,
        value: Value,
    ) -> bool {
        let Some(map_id) = object.map.get().map(|m| m.id()) else {
            return false;
        };
        let index = Self::member_write_map_cell_index(map_id, name);
        let Some(cell) = agent.member_write_map_cells[index] else {
            return false;
        };
        if cell.map_id != map_id || cell.name != name {
            return false;
        }
        let pinned_field = Some((cell.map_id, cell.field as usize));
        if !object.write_data_property_slot(
            &PropertyKey::String(name),
            cell.slot,
            value,
            pinned_field,
        ) {
            return false;
        }
        // The L1c record discipline, as on the identity path: an in-place
        // VALUE write does not bump the generation; front the read-side
        // value cell (the SMALL table's index — the compiled probe masks by
        // MEMBER_CELLS - 1) so the next read and the compiled `GetMemberName`
        // hit without a vector access.
        let generation = object.generation();
        let read_index = Self::member_cell_index(object.id(), name);
        agent.roots.member_value_cells[read_index].set(MemberValueCell {
            id: object.id(),
            name,
            generation,
            value,
        });
        Self::refresh_global_read_cell(agent, object, name, value);
        // Re-key the (id, name) cell for this object too, so the next store
        // to the SAME instance takes the cheaper identity probe (the value
        // write kept the generation, so the record is immediately valid).
        let write_index = Self::member_write_cell_index(object.id(), name);
        agent.member_write_cells[write_index] = Some(MemberWriteCell {
            id: object.id(),
            name,
            generation,
            slot: cell.slot,
            map_id: cell.map_id,
            field: cell.field,
        });
        true
    }

    /// The vector-free receiver's warm store: the shared `(map id, name)`
    /// shape cell pins the descriptor ordinal, so a hit writes the inline field
    /// with no `map.find`/descriptor scan. A hole on this instance is an absent
    /// property (the store is a define), so the probe declines to the same
    /// cold path [`Self::warm_store_fallback`] uses.
    fn warm_store_deferred(
        agent: &mut Agent,
        object: &Handle<crux::object::JsObject>,
        name: crux::AtomId,
        value: Value,
    ) -> bool {
        let Some(map) = object.map.get() else {
            return false;
        };
        let map_id = map.id();
        let shape_index = Self::member_map_cell_index(map_id, name);
        let cell = agent.member_map_cells[shape_index];
        if cell.map_id == map_id
            && cell.name == name
            && cell.writable != 0
            && object.deferred_field_write_at(cell.slot, value)
        {
            Self::refresh_written_value_cell(agent, object, name, value);
            return true;
        }
        let key = PropertyKey::String(name);
        let Some(field) = object.deferred_field_write_field(&key, value) else {
            return false;
        };
        let (proto_id, proto_gen) = Self::member_map_proto(object);
        agent.member_map_cells[shape_index] = MemberMapCell {
            map_id,
            name,
            slot: field,
            clean: 0,
            proto_id,
            proto_gen,
            writable: 1,
            count: map.descriptor_count() as u32,
        };
        Self::refresh_written_value_cell(agent, object, name, value);
        true
    }

    /// Front the read-side value cell with a no-bump in-place value write (see
    /// `JsObject::write_data_property_slot`): the write changed no shape, so the
    /// recorded generation stays current, and the next read (and the compiled
    /// probe) must hit without a re-resolve. A global receiver also refreshes
    /// the name-keyed global-value cell.
    fn refresh_written_value_cell(
        agent: &mut Agent,
        object: &Handle<crux::object::JsObject>,
        name: crux::AtomId,
        value: Value,
    ) {
        let read_index = Self::member_cell_index(object.id(), name);
        agent.roots.member_value_cells[read_index].set(MemberValueCell {
            id: object.id(),
            name,
            generation: object.generation(),
            value,
        });
        Self::refresh_global_read_cell(agent, object, name, value);
    }

    /// The cell-miss chain of [`Self::warm_store_put`]: the shape-keyed
    /// cell first (a same-shape working set shares one (map id, name)
    /// entry), then the direct own-data slot write for keys the map does not
    /// pin. Returns true when the store happened; false falls back to the
    /// full [[Set]].
    fn warm_store_fallback(
        agent: &mut Agent,
        object: &Handle<crux::object::JsObject>,
        name: crux::AtomId,
        value: Value,
    ) -> bool {
        // A receiver with NO own properties has no vector slot and no pinned
        // field a store cell could address — the map/direct probes below are
        // doomed. The vector-free (deferred) state is the hot case: its own
        // properties live as written map fields, so an in-place update on a
        // written, writable described field is a direct field write under
        // the L1c no-bump discipline (no vector to touch, nothing to
        // record); a hole (an absent property — the store is a fresh define
        // the fast fresh-define path handles) or a non-writable descriptor
        // falls through to the full [[Set]].
        if object.own_property_count() == 0 {
            let key = PropertyKey::String(name);
            if let Some(field) = object.deferred_field_write_field(&key, value) {
                // Warm the compiled store's map-keyed shape cell too: a hit
                // routes the next write through the inline deferred field
                // update instead of the helper. A map id pins the descriptor
                // layout; `clean` stays 0 (a write never verifies the chain).
                // The field is the descriptor ordinal the write above just
                // resolved — re-resolving it here would be a second
                // `map.find` per store.
                if let Some(map) = object.map.get() {
                    let shape_index = Self::member_map_cell_index(map.id(), name);
                    let (proto_id, proto_gen) = Self::member_map_proto(object);
                    agent.member_map_cells[shape_index] = MemberMapCell {
                        map_id: map.id(),
                        name,
                        slot: field,
                        clean: 0,
                        proto_id,
                        proto_gen,
                        writable: 1,
                        count: map.descriptor_count() as u32,
                    };
                }
                Self::refresh_written_value_cell(agent, object, name, value);
                return true;
            }
            return false;
        }
        Self::warm_store_map_put(agent, object, name, value)
            || Self::warm_store_direct_put(agent, object, name, value)
    }

    /// The direct fallback for a key the map does not pin (a vector-only
    /// spill or a dictionary-mode object): when `name` is ALREADY an own
    /// writable data property, resolve its vector slot and write in place.
    /// Exact — an own writable data property shadows the whole chain (spec
    /// 7.3.3), and an accessor, a non-writable, or an absent own property
    /// falls through to the full [[Set]]. This removes the full-[[Set]] cost
    /// (~180-220ns, the probe's vector-only store rows) from a store loop
    /// whose object working set exceeds `MEMBER_WRITE_CELLS`: the identity
    /// cell cannot hold every object, so without this every store would
    /// re-run `put_value`'s machinery for what is a warm in-place value
    /// write.
    fn warm_store_direct_put(
        agent: &mut Agent,
        object: &Handle<crux::object::JsObject>,
        name: crux::AtomId,
        value: Value,
    ) -> bool {
        let key = PropertyKey::String(name);
        let Some(slot) = object.property_slot(&key) else {
            return false;
        };
        let writable_data = object
            .data_property_at(slot, &key)
            .is_some_and(|(_, writable)| writable);
        if !writable_data {
            return false;
        }
        // Pin the inline mirror when the object's map describes the key (a
        // mapped inline field); a vector-only key mirrors nothing.
        let pinned_field = object.map_store_field(&key);
        if !object.write_data_property_slot(&key, slot, value, pinned_field) {
            return false;
        }
        // The L1c record discipline: an in-place VALUE write does not bump
        // the generation. Front the read-side value cell (the SMALL table's
        // index — the compiled probe masks by MEMBER_CELLS - 1) and re-key
        // the (id, name) cell so the same instance's next store is a primary
        // hit (valid at the unchanged generation).
        let generation = object.generation();
        let read_index = Self::member_cell_index(object.id(), name);
        agent.roots.member_value_cells[read_index].set(MemberValueCell {
            id: object.id(),
            name,
            generation,
            value,
        });
        Self::refresh_global_read_cell(agent, object, name, value);
        let write_index = Self::member_write_cell_index(object.id(), name);
        agent.member_write_cells[write_index] = Some(MemberWriteCell {
            id: object.id(),
            name,
            generation,
            slot,
            map_id: pinned_field.map(|(map_id, _)| map_id).unwrap_or(0),
            field: pinned_field
                .map(|(_, field)| encode_pinned_field(field))
                .unwrap_or(MEMBER_WRITE_FIELD_NONE),
        });
        true
    }

    /// Record the L1a store cell after a full-[[Set]] write completed on
    /// `base.name` (the store cell missed or was cold): when the write left
    /// `name` an own writable data property — an in-place update or a fresh
    /// define, not a setter-invoked accessor — resolve its vector slot and
    /// cache (id, name, generation, slot) so the next write takes
    /// `warm_store_put`. Also fronts the read-side value cell with the
    /// stored value: the full path bumped the generation, so the next read
    /// would otherwise re-resolve. No-op for every other outcome.
    pub(crate) fn warm_store_record(agent: &mut Agent, base: &Value, name: crux::AtomId) {
        let Some(object) = Self::store_cell_object(base) else {
            return;
        };
        let key = PropertyKey::String(name);
        // A vector-free receiver stores its own data properties as written map
        // fields. Resolving the slot through `property_slot` would materialize
        // the vector, which permanently disables the compiled deferred field
        // store: a hot `o.x = v` loop would pay the descriptor-resolving
        // helper on every write. Resolve the descriptor ordinal instead and
        // let the store cell carry it as the slot (the deferred arm of
        // `write_data_property_slot` serves that form).
        let (slot, value) = if let Some((slot, value)) = object.deferred_field_value(&key) {
            (slot, value)
        } else {
            if object.props_deferred.get() {
                return;
            }
            let Some(slot) = object.property_slot(&key) else {
                return;
            };
            let Some((value, true)) = object.data_property_at(slot, &key) else {
                return;
            };
            (slot, value)
        };
        // Pin the map field when the object's map describes the key: the
        // next warm write mirrors the in-object field at the pinned offset
        // (below INLINE_FIELDS) or skips the mirror entirely (the pinned
        // offset equals the vector slot the write already stored) without
        // the descriptor scan. Dictionary-mode and vector-only properties
        // record no pin.
        let mapped = object.map_store_field(&key);
        let (map_id, field) = match mapped {
            Some((map_id, field)) => (map_id, encode_pinned_field(field)),
            None => (0, MEMBER_WRITE_FIELD_NONE),
        };
        let generation = object.generation();
        let write_index = Self::member_write_cell_index(object.id(), name);
        agent.member_write_cells[write_index] = Some(MemberWriteCell {
            id: object.id(),
            name,
            generation,
            slot,
            map_id,
            field,
        });
        // L2: also record the shape-keyed cell when the key is map-described
        // (the layout a map id pins is shared by every instance of the shape,
        // so a store loop over many same-shape objects hits this cell after
        // the (id, name) table thrashes). For a described key the recorded
        // vector slot equals the descriptor ordinal on every instance.
        // Vector-only keys are deliberately not recorded — their slot is
        // per-object, not map-pinned.
        if field != MEMBER_WRITE_FIELD_NONE && map_id != 0 {
            let map_index = Self::member_write_map_cell_index(map_id, name);
            agent.member_write_map_cells[map_index] = Some(MemberMapWriteCell {
                map_id,
                name,
                slot,
                field,
            });
            // The compiled store's shape probe reads the READ-side map cells;
            // warm it here too, so the first compiled store after this cold
            // write hits the shape gate instead of the helper. A map id pins
            // the descriptor layout, so the recorded ordinal and writability
            // are valid for every object on the shape; `clean` stays 0 (a
            // write never verifies the chain for the fill path).
            let read_index = Self::member_map_cell_index(map_id, name);
            let (proto_id, proto_gen) = Self::member_map_proto(&object);
            agent.member_map_cells[read_index] = MemberMapCell {
                map_id,
                name,
                slot,
                clean: 0,
                proto_id,
                proto_gen,
                writable: 1,
                count: object
                    .map
                    .get()
                    .map_or(0, |map| map.descriptor_count() as u32),
            };
        }
        // The read-side value cell keeps the SMALL table's index.
        let read_index = Self::member_cell_index(object.id(), name);
        agent.roots.member_value_cells[read_index].set(MemberValueCell {
            id: object.id(),
            name,
            generation,
            value,
        });
    }

    /// The cached read of `object[index]` — an own data element of a plain
    /// Array at the direct-mapped slot, re-validated against the stored key
    /// atom. `None` falls back to the full Get (which then re-resolves).
    /// The fronting value cache (Cut 35 slice 13) returns the element with
    /// no property-vector borrow when the array's generation matches.
    pub(crate) fn array_element_get(
        agent: &mut Agent,
        object: &Value,
        index: u64,
    ) -> Option<Value> {
        let ValueKind::Object(object) = object.kind() else {
            return None;
        };
        if !matches!(object.kind, crux::object::ObjectKind::Array(_)) {
            return None;
        }
        // Dense fast path: the buffer is authoritative — the element is the
        // slot (a hole reads absent, so the caller's full Get sees the
        // chain). The value cell below stays valid because buffer writes
        // bump the generation.
        if let crux::object::ObjectKind::Array(slots) = &object.kind
            && slots.dense.get()
        {
            let value = slots
                .elements()
                .get(index as usize)
                .filter(|value| !value.is_hole())
                .copied();
            if let Some(value) = value {
                let cache_index = Self::array_element_index(object.id(), index);
                agent.roots.array_element_value_cells[cache_index].set(Some(
                    ArrayElementValueCell {
                        id: object.id(),
                        index,
                        generation: object.generation(),
                        value,
                    },
                ));
            }
            return value;
        }
        let cache_index = Self::array_element_index(object.id(), index);
        if let Some(cell) = agent.roots.array_element_value_cells[cache_index].get()
            && cell.id == object.id()
            && cell.index == index
            && cell.generation == object.generation()
        {
            return Some(cell.value);
        }
        let (cached_id, cached_index, atom, slot) = agent.array_element_cells[cache_index]?;
        if cached_id != object.id() || cached_index != index {
            return None;
        }
        let value = object
            .data_property_at(slot, &PropertyKey::String(atom))
            .map(|(value, _)| value)?;
        agent.roots.array_element_value_cells[cache_index].set(Some(ArrayElementValueCell {
            id: object.id(),
            index,
            generation: object.generation(),
            value,
        }));
        Some(value)
    }

    /// Resolve and cache the slot of `object`'s own data element at `index`.
    fn resolve_array_element(agent: &mut Agent, object: &Value, index: u64) {
        let ValueKind::Object(object) = object.kind() else {
            return;
        };
        if !matches!(object.kind, crux::object::ObjectKind::Array(_)) {
            return;
        }
        // Dense: the value cell is the buffer slot directly (the generation
        // catches a later write or spill); a hole caches nothing.
        if let crux::object::ObjectKind::Array(slots) = &object.kind
            && slots.dense.get()
        {
            let value = slots
                .elements()
                .get(index as usize)
                .filter(|value| !value.is_hole())
                .copied();
            if let Some(value) = value {
                let cache_index = Self::array_element_index(object.id(), index);
                agent.roots.array_element_value_cells[cache_index].set(Some(
                    ArrayElementValueCell {
                        id: object.id(),
                        index,
                        generation: object.generation(),
                        value,
                    },
                ));
            }
            return;
        }
        // Array element keys are the canonical interned index strings, so
        // the lazy property index finds the slot in O(1) (a linear scan of
        // the whole vector would make sequential element fills quadratic).
        let atom = PropertyKey::from_utf8(&index.to_string());
        let PropertyKey::String(atom) = atom else {
            return;
        };
        let key = PropertyKey::String(atom);
        if let Some(slot) = object.property_slot(&key)
            && let Some((value, _)) = object.data_property_at(slot, &key)
        {
            let cache_index = Self::array_element_index(object.id(), index);
            agent.array_element_cells[cache_index] = Some((object.id(), index, atom, slot));
            agent.roots.array_element_value_cells[cache_index].set(Some(ArrayElementValueCell {
                id: object.id(),
                index,
                generation: object.generation(),
                value,
            }));
        }
    }

    /// The direct-mapped cache index for an array's length.
    fn array_length_index(object_id: u64) -> usize {
        object_id as usize & (MEMBER_CELLS - 1)
    }

    /// The length of a plain Array — always the first property-vector entry
    /// (the stock Array iterator re-reads it every step, so this matches).
    /// The fronting length cache (Cut 35 slice 13) skips the borrow and
    /// number conversion when the array's generation matches. Defensively
    /// falls back to the generic read.
    pub(crate) fn array_length(agent: &mut Agent, array: &Value) -> Result<u64, JsError> {
        let ValueKind::Object(obj) = array.kind() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Array length of a non-object".into(),
            ));
        };
        let cache_index = Self::array_length_index(obj.id());
        if let Some(cell) = agent.array_length_cells[cache_index].as_ref()
            && cell.id == obj.id()
            && cell.generation == obj.generation()
        {
            return Ok(cell.length);
        }
        // Dense: the cell is authoritative (the mirror is kept in sync, but
        // the cell skips the borrow and number conversion).
        if let crux::object::ObjectKind::Array(slots) = &obj.kind
            && slots.dense.get()
        {
            let length = crux::convert::to_length(slots.length.get());
            agent.array_length_cells[cache_index] = Some(ArrayLengthCell {
                id: obj.id(),
                generation: obj.generation(),
                length,
            });
            return Ok(length);
        }
        let generation = obj.generation();
        let first_value = obj.with_own_properties(|props| match props.first() {
            Some((_, property)) => match &property.kind {
                crux::object::PropertyKind::Data { value, .. } => Some(*value),
                _ => None,
            },
            None => None,
        });
        if let Some(value) = first_value {
            let number = crate::context::to_number(agent, &value)?;
            let length = crux::convert::to_length(number);
            agent.array_length_cells[cache_index] = Some(ArrayLengthCell {
                id: obj.id(),
                generation,
                length,
            });
            return Ok(length);
        }
        let length_value =
            crate::context::get_property(agent, array, &JsString::from_utf8("length"), *array)?;
        Ok(crux::convert::to_length(crate::context::to_number(
            agent,
            &length_value,
        )?))
    }

    /// The fused relational-imm loop test on a declared top-level var: read
    /// the global binding, abstract-compare against the constant, jump to
    /// `target` when the test is false — exactly what
    /// `LoadGlobal; BinaryImm; JumpIfFalse` computes. The common shape (a
    /// Number counter vs a numeric limit) compares directly off the cell
    /// with no `apply_binary` round-trip.
    pub(crate) fn jump_if_rel_global(
        &mut self,
        agent: &mut Agent,
        op: BinaryOp,
        name: crux::AtomId,
        imm: f64,
        target: usize,
    ) -> Result<(), JsError> {
        if let Some((cached_name, slot)) = agent.global_cells[Self::global_cell_index(name)]
            && cached_name == name
        {
            let global = self.global_object(agent)?;
            let key = PropertyKey::String(name);
            if let Some((value, _)) = global.data_property_at(slot, &key)
                && let Some(num) = value.as_number()
            {
                // JS relational semantics for two numbers: NaN comparisons
                // are false, matching Rust's f64 comparisons.
                let pass = match op {
                    BinaryOp::LessThan => num < imm,
                    BinaryOp::LessEqual => num <= imm,
                    BinaryOp::GreaterThan => num > imm,
                    BinaryOp::GreaterEqual => num >= imm,
                    _ => unreachable!("JumpIfRelGlobalImm with a non-relational op"),
                };
                if !pass {
                    self.activation.ip = target;
                }
                return Ok(());
            }
        }
        let left = self.load_global_value(agent, name)?;
        let right = Value::Number(imm);
        let value = crate::expr::apply_binary(agent, op, &left, &right)?;
        if !crux::convert::to_boolean(&value) {
            self.activation.ip = target;
        }
        Ok(())
    }

    /// The fused canonical loop's test `var <op> LIMIT` (see `Step::FastLoop`):
    /// a Number counter vs a Number limit compares directly (JS relational
    /// semantics for two numbers — NaN is false, matching Rust's f64
    /// comparisons); a non-number falls back to the general `apply_binary`
    /// boolean. The limit is a literal, a frame slot, or a declared global —
    /// the binding forms re-read the limit every iteration, matching the
    /// general path's per-iteration evaluation.
    pub(crate) fn fast_loop_test(
        &mut self,
        agent: &mut Agent,
        var: FastLoopVar,
        op: BinaryOp,
        limit: RelLimit,
    ) -> Result<bool, JsError> {
        // The dedicated field holds the loop's Number counter (the acc-path
        // gates admit only Number inits/stores) — compare the raw f64
        // directly against an immediate limit (JS relational semantics for
        // two numbers: NaN compares false, matching Rust's f64
        // comparisons); a binding limit goes through the shared value
        // comparison below.
        if matches!(var, FastLoopVar::Counter)
            && let RelLimit::Imm(imm) = limit
        {
            return Ok(match op {
                BinaryOp::LessThan => self.activation.loop_counter < imm,
                BinaryOp::LessEqual => self.activation.loop_counter <= imm,
                BinaryOp::GreaterThan => self.activation.loop_counter > imm,
                BinaryOp::GreaterEqual => self.activation.loop_counter >= imm,
                _ => unreachable!("FastLoop with a non-relational op"),
            });
        }
        let value = match var {
            FastLoopVar::Slot(slot) => {
                let value = *self.frame_get(slot);
                if value.is_uninitialized() {
                    return Err(JsError::new(
                        ErrorKind::ReferenceError,
                        "Cannot access a binding before initialization".into(),
                    ));
                }
                value
            }
            FastLoopVar::Global(name) => self.load_global_value(agent, name)?,
            FastLoopVar::Counter => Value::Number(self.activation.loop_counter),
        };
        let right = match limit {
            RelLimit::Imm(imm) => Value::Number(imm),
            RelLimit::Slot(slot) => {
                let right = *self.frame_get(slot);
                if right.is_uninitialized() {
                    return Err(JsError::new(
                        ErrorKind::ReferenceError,
                        "Cannot access a binding before initialization".into(),
                    ));
                }
                right
            }
            // The warmed value cell first (the Cut 36 probe — a script
            // global's own data value, re-validated by name + generation;
            // `store_global_value` mirrors it, so a body that writes the
            // limit is observed), else the full resolve.
            RelLimit::Global(name) => match self.try_global_cell_read(agent, name) {
                Some(value) => value,
                None => self.load_global_value(agent, name)?,
            },
        };
        if let (Some(num), Some(limit_num)) = (value.as_number(), right.as_number()) {
            return Ok(match op {
                BinaryOp::LessThan => num < limit_num,
                BinaryOp::LessEqual => num <= limit_num,
                BinaryOp::GreaterThan => num > limit_num,
                BinaryOp::GreaterEqual => num >= limit_num,
                _ => unreachable!("FastLoop with a non-relational op"),
            });
        }
        Ok(crux::convert::to_boolean(&crate::expr::apply_binary(
            agent, op, &value, &right,
        )?))
    }

    /// The fused canonical loop's increment `var++`/`var--` (see
    /// `Step::FastLoop`): a Number counter updates in place; other values go
    /// through the general `++`/`--` machinery.
    pub(crate) fn fast_loop_inc(
        &mut self,
        agent: &mut Agent,
        var: FastLoopVar,
        inc: UpdateOp,
    ) -> Result<(), JsError> {
        match var {
            FastLoopVar::Slot(slot) => {
                let old = *self.frame_get(slot);
                if old.is_uninitialized() {
                    return Err(JsError::new(
                        ErrorKind::ReferenceError,
                        "Cannot access a binding before initialization".into(),
                    ));
                }
                let new = if let Some(num) = old.as_number() {
                    let delta = if matches!(inc, UpdateOp::Increment) {
                        1.0
                    } else {
                        -1.0
                    };
                    Value::Number(num + delta)
                } else {
                    update_value(agent, &inc, &old)?.1
                };
                *self.frame_get_mut(slot) = new;
            }
            FastLoopVar::Global(name) => {
                self.update_global(agent, name, inc, true)?;
            }
            // Cut 17: the counter lives in the dedicated `loop_counter`
            // field — a raw f64 (Cut 35 slice 22) that only ever holds
            // Numbers, so the increment is a plain float op.
            FastLoopVar::Counter => {
                let delta = if matches!(inc, UpdateOp::Increment) {
                    1.0
                } else {
                    -1.0
                };
                self.activation.loop_counter += delta;
            }
        }
        Ok(())
    }

    /// The fused canonical loop's counter prologue (Cut 17): load the
    /// binding's current value into the `loop_counter` field
    /// (`Step::FastLoopBind`). The acc-path gate requires the init to be a
    /// Number, so the field takes the value's numeric form.
    pub(crate) fn fast_loop_bind(
        &mut self,
        agent: &mut Agent,
        var: FastLoopVar,
        num: Option<usize>,
    ) -> Result<(), JsError> {
        let value = match var {
            FastLoopVar::Slot(slot) => *self.frame_get(slot),
            FastLoopVar::Global(name) => self.load_global_value(agent, name)?,
            FastLoopVar::Counter => unreachable!("FastLoopBind on the counter field itself"),
        };
        debug_assert!(
            value.is_number(),
            "the acc-path loop init is gated to a Number"
        );
        self.activation.loop_counter = value.as_number().unwrap_or(0.0);
        if let Some(slot) = num {
            let value = *self.frame_get(slot);
            debug_assert!(value.is_number(), "the num-slot plan proves a Number");
            self.activation.loop_num = value.as_number().unwrap_or(0.0);
        }
        Ok(())
    }

    /// The fused canonical loop's counter epilogue (Cut 17): write the
    /// `loop_counter` field back to the binding (`Step::FastLoopStore`).
    pub(crate) fn fast_loop_store(
        &mut self,
        agent: &mut Agent,
        var: FastLoopVar,
        num: Option<usize>,
    ) -> Result<(), JsError> {
        if let Some(slot) = num {
            *self.frame_get_mut(slot) = Value::Number(self.activation.loop_num);
        }
        let value = Value::Number(self.activation.loop_counter);
        match var {
            FastLoopVar::Slot(slot) => *self.frame_get_mut(slot) = value,
            FastLoopVar::Global(name) => self.store_global_value(agent, name, value)?,
            FastLoopVar::Counter => unreachable!("FastLoopStore on the counter field itself"),
        }
        Ok(())
    }

    /// Seed the string builder from `slot` at loop entry. If the
    /// seed is not a string the builder is left disabled and every append
    /// falls back to the generic `+`. A nested builder loop finds the field
    /// occupied and runs generic (its store then no-ops on the owner check).
    pub(crate) fn builder_bind(&mut self, slot: usize) {
        if self.builder.owner != usize::MAX {
            return;
        }
        let value = *self.frame_get(slot);
        let mut storage = Vec::new();
        let enabled = if let Some(text) = value.as_string() {
            storage.extend_from_slice(text.as_slice());
            true
        } else {
            false
        };
        self.builder = Builder {
            owner: slot,
            enabled,
            storage,
            ..Builder::inactive()
        };
        self.builder.sync_cursor();
    }

    /// Materialize the builder back into `slot` at loop exit.
    pub(crate) fn builder_store(&mut self, slot: usize) {
        if self.builder.owner != slot {
            return;
        }
        let enabled = self.builder.enabled;
        let built = if enabled {
            let units = builder_slice(&self.builder);
            Some(Value::String(Handle::new(JsString::from_utf16(units))))
        } else {
            None
        };
        self.builder = Builder::inactive();
        if let Some(text) = built {
            *self.frame_get_mut(slot) = text;
        }
    }

    /// Append the accumulator's value to the builder owning `slot`,
    /// or fall back to the exact generic `slot = slot + acc`. If the builder
    /// is enabled but the accumulator is not a string, materialize what was
    /// built so far and continue generically.
    fn builder_append(&mut self, agent: &mut Agent, slot: usize) -> Result<(), JsError> {
        let right = self.activation.acc;
        if !self.builder_try_append(slot, &right) {
            self.activation.acc = self.builder_generic_add(agent, slot, &right)?;
        }
        Ok(())
    }

    /// Flush the active append-loop builder on an exception unwinding out of the
    /// loop body (see `run_leaf_ops` and the compiled tiers' error path): the
    /// accumulator slot must hold the string built so far, not the
    /// unmaterialized seed, when a `catch` observes it. A no-op when no builder
    /// is active. Parked nested builders are dropped (their loops are abandoned
    /// with the exception; their frames are not the one this Vm addresses).
    pub(crate) fn builder_unwind(&mut self) {
        if self.builder.owner != usize::MAX {
            let owner = self.builder.owner;
            self.builder_store(owner);
        }
        // Do NOT touch `saved_builders`: a nested run's `restore_scratch` pops
        // from it, and clearing here would make that pop fail. Parked builders
        // belong to outer frames; the unwind cleanup (`clean_after_leaf`) drops
        // them, and their loops are abandoned with the exception anyway.
    }

    /// The code-unit length the builder owning `slot` is accumulating (see
    /// [`LeafOp::BuilderLength`]). While the builder is enabled the frame slot
    /// still holds the unmaterialized seed, so its own `.length` would read the
    /// seed's length; this serves the live cursor instead. When the builder is
    /// not owning the slot (disabled, or a nested loop), it falls back to the
    /// exact `slot.length`.
    pub(crate) fn builder_length(&self, agent: &mut Agent, slot: usize) -> Result<Value, JsError> {
        if self.builder.owner == slot && self.builder.enabled {
            return Ok(Value::Number(self.builder.len as f64));
        }
        let value = *self.frame_get(slot);
        self.get_member_name(agent, value, crux::string::length_atom())
    }

    /// Try to append `right` to the builder owning `slot`. Returns
    /// true when appended; otherwise (no builder, or a non-string operand) it
    /// materializes any partial build into `slot` and returns false so the
    /// caller runs the generic `+`. Needs no agent.
    pub(crate) fn builder_try_append(&mut self, slot: usize, right: &Value) -> bool {
        let bits = right.bits();
        let mut appended = false;
        let mut materialized: Option<Vec<u16>> = None;
        {
            let builder = &mut self.builder;
            if builder.owner == slot && builder.enabled {
                // The 1-unit fast path: a cached loop-invariant operand needs
                // no string decode.
                if builder.rhs_ok && builder.rhs_bits == bits && builder.len < builder.cap {
                    // SAFETY: the capacity check guarantees `len` is in
                    // bounds; the element is initialized by this store.
                    unsafe {
                        *builder.buf.add(builder.len) = builder.rhs_unit;
                    }
                    builder.len += 1;
                    builder.sync_storage_len();
                    appended = true;
                } else if let Some(text) = right.as_string() {
                    let units = text.as_slice();
                    if units.len() == 1 {
                        builder.rhs_bits = bits;
                        builder.rhs_unit = units[0];
                        builder.rhs_ok = true;
                    } else {
                        builder.rhs_ok = false;
                    }
                    builder.sync_storage_len();
                    if builder.len + units.len() > builder.cap {
                        builder.storage.reserve(units.len());
                        builder.sync_cursor();
                    }
                    // SAFETY: capacity ensured above; `buf` is valid for
                    // `len + units.len()` units.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            units.as_ptr(),
                            builder.buf.add(builder.len),
                            units.len(),
                        );
                    }
                    builder.len += units.len();
                    builder.sync_storage_len();
                    appended = true;
                } else {
                    materialized = Some(builder_slice(builder).to_vec());
                    builder.storage.clear();
                    builder.enabled = false;
                    builder.rhs_ok = false;
                }
            }
        }
        if let Some(units) = materialized {
            let text = Value::String(Handle::new(JsString::from_utf16(&units)));
            *self.frame_get_mut(slot) = text;
        }
        appended
    }

    /// The exact generic `slot = slot + right` — the builder's
    /// fallback and the plain string-append path.
    pub(crate) fn builder_generic_add(
        &mut self,
        agent: &mut Agent,
        slot: usize,
        right: &Value,
    ) -> Result<Value, JsError> {
        let left = *self.frame_get(slot);
        let result = Self::binary_inline(agent, BinaryOp::Add, &left, right)?;
        *self.frame_get_mut(slot) = result;
        Ok(result)
    }

    pub(crate) fn array_index(&mut self) -> Result<&mut usize, JsError> {
        self.array_index_stack.last_mut().ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                "Array step without an array literal".into(),
            )
        })
    }

    /// The statement-list completion saves (see `list_stack`), exposed for the
    /// core interpreter's `Op::Completion` list sub-cases.
    pub(crate) fn list_stack_mut(&mut self) -> &mut Vec<(Value, bool)> {
        &mut self.list_stack
    }

    pub(crate) fn restore_env(&mut self, env: EnvRef, depth: usize) {
        // A control transfer's leave_scopes may have pre-popped envs a
        // finally's frame restore must re-establish: the finally body runs
        // with the try-entry environment stack intact so its own abrupt
        // control (a `break`/`continue` inside the finally) unwinds against
        // the same levels.
        while self.env_stack.len() < depth {
            self.env_stack.push(env);
        }
        self.env_stack.truncate(depth);
        self.activation.lexical_env = env;
    }

    /// Run until suspension or completion. `resume` delivers the value of the
    /// last suspension: a normal value for `yield`/`await` continuations, or
    /// an abrupt completion that the driver has decided reaches this VM (the
    /// `yield*` delegate case; plain `yield`/`await` abrupts are handled by
    /// the driver).
    pub fn run(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        resume: Resume,
    ) -> Result<VmOutcome, JsError> {
        if matches!(resume, Resume::Normal(_))
            && self
                .cold()
                .is_some_and(|cold| cold.pending_disposal.is_some())
        {
            let Resume::Normal(value) = resume else {
                unreachable!()
            };
            // The awaited async-dispose settled: keep driving the scope
            // disposal. Root the Vm for the duration because disposal calls
            // user code and allocates before `run_inner` would register it,
            // and the async-generator driver takes its Vm out of the state.
            ACTIVE_RUNS.with(|stack| {
                stack.borrow_mut().push(ActiveRun {
                    vm: self as *const Vm,
                    body: body as *const CompiledBody,
                });
            });
            let result = self.resume_pending_disposal(agent, body, Ok(value));
            ACTIVE_RUNS.with(|stack| {
                stack.borrow_mut().pop();
            });
            return result;
        }
        match resume {
            Resume::Normal(value) => self.stack.push(value),
            Resume::Throw(value) => {
                self.resume_abrupt = Some(ResumeAbrupt::Throw(value));
                self.stack.push(value);
            }
            Resume::Return(value) => {
                self.resume_abrupt = Some(ResumeAbrupt::Return(value));
                self.stack.push(value);
            }
        }
        self.run_inner(agent, body)
    }

    /// Run from the start of the body (no resume value).
    pub fn start(&mut self, agent: &mut Agent, body: &CompiledBody) -> Result<VmOutcome, JsError> {
        self.run_inner(agent, body)
    }

    /// The throw machinery entry used by await-rejection resumes: run the
    /// throw through the handler table. The abrupt-completion handling
    /// (closing a suspended destructure's iterators, `throw_machinery`)
    /// allocates before `run_inner` registers this Vm, so the Vm is rooted
    /// for the whole call (GC-2: its heap-buffered stacks would otherwise be
    /// unrooted while those closes fire stress collections).
    pub fn run_abrupt(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        resume: Resume,
    ) -> Result<VmOutcome, JsError> {
        ACTIVE_RUNS.with(|stack| {
            stack.borrow_mut().push(ActiveRun {
                vm: self as *const Vm,
                body: body as *const CompiledBody,
            });
        });
        let result = self.run_abrupt_inner(agent, body, resume);
        ACTIVE_RUNS.with(|stack| {
            stack.borrow_mut().pop();
        });
        result
    }

    fn run_abrupt_inner(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        resume: Resume,
    ) -> Result<VmOutcome, JsError> {
        match resume {
            Resume::Normal(value) => {
                if self
                    .cold()
                    .is_some_and(|cold| cold.pending_disposal.is_some())
                {
                    // The awaited async-dispose settled: keep driving the
                    // scope disposal.
                    return self.resume_pending_disposal(agent, body, Ok(value));
                }
                self.stack.push(value);
                self.run_inner(agent, body)
            }
            Resume::Throw(value) => {
                if self
                    .cold()
                    .is_some_and(|cold| cold.pending_disposal.is_some())
                {
                    // A rejected async-dispose is a throwing disposal, folded
                    // into the disposal completion — never routed through the
                    // body's handler table.
                    return self.resume_pending_disposal(agent, body, Err(value));
                }
                // The destructure closes below run user code and allocate
                // before `throw_machinery` roots the value.
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(value);
                // A rejected for-await-of `next()` promise leaves the iterator
                // open (spec 14.7.5.5 — only body abrupt completions close):
                // drop the record without closing it.
                if self.async_for_of_stepping {
                    self.async_for_of_stack.pop();
                    self.async_for_of_boundaries.pop();
                    self.async_for_of_stepping = false;
                }
                // A resumed `yield`/`await` inside a destructure propagates
                // the abrupt completion through the pattern, closing its
                // iterators (spec 13.15.5.2 step 5 + 7.4.11).
                self.close_destructures_abrupt(agent, false)?;
                // The core lane's ip indexes its instruction stream, so the
                // handler table it routes through must be the translated one.
                let carrier;
                let route = if super::core_body::core_selected() {
                    carrier = super::exec::carrier_for(body);
                    &*carrier
                } else {
                    body
                };
                match self.throw_machinery(agent, route, value)? {
                    CtlResult::Continue => self.run_inner(agent, body),
                    CtlResult::Done(outcome) => Ok(outcome),
                }
            }
            Resume::Return(value) => {
                match self.close_destructures_abrupt(agent, true) {
                    Ok(()) => {
                        // The core lane's ip indexes its instruction stream, so
                        // the handler table it routes through must be the
                        // translated one.
                        let carrier;
                        let route = if super::core_body::core_selected() {
                            carrier = super::exec::carrier_for(body);
                            &*carrier
                        } else {
                            body
                        };
                        match self.control_transfer(agent, route, Ctl::Return { value })? {
                            CtlResult::Continue => self.run_inner(agent, body),
                            CtlResult::Done(outcome) => Ok(outcome),
                        }
                    }
                    // A throwing or non-object `return` replaces the return
                    // completion with that error (spec 7.4.11 steps 6-8).
                    Err(error) => self.throw_error(agent, body, error),
                }
            }
        }
    }

    /// Close every active destructure iterator when a suspended `yield`/
    /// `await` inside a pattern is aborted (spec 13.15.5.2/13.15.5.5: an
    /// abrupt element or rest evaluation closes the not-done iterator with
    /// the abrupt completion). With a return completion the innermost close
    /// runs first and a throwing or non-object `return` becomes the new
    /// completion, so the remaining iterators close with the throw flavor
    /// (spec 7.4.11 steps 4-8); with a throw completion all closes swallow.
    pub(crate) fn close_destructures_abrupt(
        &mut self,
        agent: &mut Agent,
        completion_is_return: bool,
    ) -> Result<(), JsError> {
        let mut first_error: Option<JsError> = None;
        while let Some(index) = self.destructure_stack.len().checked_sub(1) {
            let iterator = self.destructure_stack[index].clone();
            let done = self
                .cold()
                .and_then(|cold| cold.destructure_done.get(index))
                .copied()
                .unwrap_or(false);
            if !done {
                if completion_is_return && first_error.is_none() {
                    if let Err(error) = iterator_close(agent, &iterator) {
                        first_error = Some(error);
                    }
                } else {
                    crate::expr::iterator_close_throw(agent, &iterator)?;
                }
            }
            self.destructure_stack.pop();
            if let Some(cold) = self.cold_mut() {
                cold.destructure_done.pop();
            }
        }
        if let Some(cold) = self.cold_mut() {
            cold.destructure_obj_stack.clear();
            cold.destructure_assign_keys.clear();
            cold.destructure_excluded.clear();
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Close every active destructure iterator when a step error escapes a
    /// destructuring pattern (spec 13.15.5.2 step 5): the first throwing
    /// `return` replaces the error (spec 7.4.11). The caller gates on
    /// `!destructure_stepping` (a `next()` error leaves the iterator open).
    /// Shared by `run_inner`'s Err arm and the JIT's error path (Cut 59);
    /// also clears the object-pattern stacks.
    pub(crate) fn close_destructures_throw(&mut self, agent: &mut Agent) -> Result<(), JsError> {
        let mut close_error: Option<JsError> = None;
        while let Some(index) = self.destructure_stack.len().checked_sub(1) {
            let iterator = self.destructure_stack[index].clone();
            let done = self
                .cold()
                .and_then(|cold| cold.destructure_done.get(index))
                .copied()
                .unwrap_or(false);
            if !done
                && let Err(e) = crate::expr::iterator_close_throw(agent, &iterator)
                && close_error.is_none()
            {
                close_error = Some(e);
            }
            self.destructure_stack.pop();
            if let Some(cold) = self.cold_mut() {
                cold.destructure_done.pop();
            }
        }
        if let Some(cold) = self.cold_mut() {
            cold.destructure_obj_stack.clear();
            cold.destructure_assign_keys.clear();
            cold.destructure_excluded.clear();
        }
        match close_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Close the active for-of iterators with a throw completion: the
    /// original error wins, a throwing `return` (or `return` lookup) is
    /// swallowed (spec 7.4.11 steps 6-7, mirroring the tree-walker's
    /// eval_for_of error paths).
    pub(crate) fn close_for_of_throw(&mut self, agent: &mut Agent) {
        while let Some(entry) = self.for_of_stack.pop() {
            if let ForOfEntry::Generic(iterator) = entry {
                let _ = crate::expr::iterator_close_throw(agent, &iterator);
            }
        }
        self.for_of_boundaries.clear();
        while let Some(iterator) = self.async_for_of_stack.pop() {
            let _ = crate::expr::iterator_close_throw(agent, &iterator);
        }
        self.async_for_of_boundaries.clear();
    }

    /// Close the active for-of iterators with a return completion: a throwing
    /// `return` replaces the return (spec 7.4.6), later closes swallow.
    fn close_for_of_return(&mut self, agent: &mut Agent) -> Result<(), JsError> {
        let mut first_error: Option<JsError> = None;
        while let Some(entry) = self.for_of_stack.pop() {
            if let ForOfEntry::Generic(iterator) = entry {
                if first_error.is_none() {
                    if let Err(e) = crate::expr::iterator_close(agent, &iterator) {
                        first_error = Some(e);
                    }
                } else {
                    let _ = crate::expr::iterator_close_throw(agent, &iterator);
                }
            }
        }
        let close = |agent: &mut Agent,
                     stack: &mut Vec<crate::expr::IteratorRecord>,
                     first_error: &mut Option<JsError>|
         -> Result<(), JsError> {
            while let Some(iterator) = stack.pop() {
                if first_error.is_none() {
                    if let Err(e) = crate::expr::iterator_close(agent, &iterator) {
                        *first_error = Some(e);
                    }
                } else {
                    let _ = crate::expr::iterator_close_throw(agent, &iterator);
                }
            }
            Ok(())
        };
        close(agent, &mut self.async_for_of_stack, &mut first_error)?;
        self.for_of_boundaries.clear();
        self.async_for_of_boundaries.clear();
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Drop the for-in states of loops a `break`/`continue` exits: the
    /// enumeration is popped only on exhaustion, so a loop abandoned
    /// mid-iteration would otherwise leave its state on top, where the
    /// enclosing loop's `ForInNext` would consume it — yielding the inner
    /// loop's remaining keys as the outer loop's and never draining either.
    ///
    /// The span is `top..end` with `end` EXCLUSIVE: `end` is the loop's own
    /// break target, and a `break` to it does leave the loop (the exhausted
    /// path pops in `ForInNext` and jumps past `end`, so it never gets here).
    fn close_for_in_upto(&mut self, target: usize) {
        while let Some(state) = self.for_in_stack.last()
            && !(state.top <= target && target < state.end)
        {
            self.for_in_stack.pop();
        }
    }

    /// Close the iterators of for-of loops a `break`/`continue` exits (the
    /// compiled `ForOfClose` at each loop's end was skipped): a loop whose
    /// `(top, end)` span does not contain the transfer target.
    fn close_for_of_upto(&mut self, agent: &mut Agent, target: usize) -> Result<(), JsError> {
        while let Some(&(top, end)) = self.for_of_boundaries.last()
            && (target < top || target > end)
        {
            self.for_of_boundaries.pop();
            if let Some(ForOfEntry::Generic(iterator)) = self.for_of_stack.pop() {
                iterator_close(agent, &iterator)?;
            }
        }
        while let Some(&(top, end)) = self.async_for_of_boundaries.last()
            && (target < top || target > end)
        {
            self.async_for_of_boundaries.pop();
            if let Some(iterator) = self.async_for_of_stack.pop() {
                iterator_close(agent, &iterator)?;
            }
        }
        Ok(())
    }

    fn run_inner(&mut self, agent: &mut Agent, body: &CompiledBody) -> Result<VmOutcome, JsError> {
        // Every JS body activation funnels through here (start/run/run_abrupt
        // all call it once per activation), so this is the interpreter side of
        // the stack-exhaustion guard: refuse to start an activation whose
        // entry would descend into the reserved bottom margin, surfacing a
        // catchable RangeError instead of overflowing the native stack (the
        // JIT side checks in `run_jit_body`).
        crate::stack::enter_js()?;
        // The value-stack side of the same guard: a body's `max_stack` bounds
        // every slot it can push, so one check at entry bounds the run.
        self.check_value_stack(body.max_stack)?;
        self.pin_value_stack();
        // The pause protocol's depth: only the outermost activation can be
        // parked (see `Agent::vm_depth`), so a point above it defers a request
        // rather than unwinding frames that have nowhere to go.
        agent.vm_depth.set(agent.vm_depth.get() + 1);
        // Cut 36 mirror: whether every name this body reads through the env
        // chain resolves at the global env for the whole run — the read can
        // then serve the warmed global-value cell instead of walking the env
        // chain per step (the same flag the JIT bakes into `JitCallContext`).
        // Computed at run entry: only an `env_constant` body skips the
        // per-step context sync, so the flag stays valid for the whole run
        // there (the `LoadIdent` fast path gates on `body.env_constant`).
        self.activation.globals_unshadowed = agent
            .running_context()
            .map(|context| {
                Self::global_reads_are_unshadowed(context.lexical_environment, &body.ident_names)
            })
            .unwrap_or(false);
        // GC-2: root this Vm and its compiled body for the run's duration —
        // a mid-execution stress collection must trace the active Vm
        // precisely (its heap-buffered stacks and the body's literal steps).
        ACTIVE_RUNS.with(|stack| {
            stack.borrow_mut().push(ActiveRun {
                vm: self as *const Vm,
                body: body as *const CompiledBody,
            });
        });
        let result = self.run_inner_impl(agent, body);
        agent.vm_depth.set(agent.vm_depth.get().saturating_sub(1));
        ACTIVE_RUNS.with(|stack| {
            stack.borrow_mut().pop();
        });
        result
    }

    /// Enter the callee of a withdrawn interpreter call as a same-stack frame
    /// (see [`InlineCallFrame`]): resolve the callee's body, bind `this`, carve
    /// its frame on the value stack, install its activation, and return the body
    /// for the driver to run in the same loop. `Ok(None)` means the callee is
    /// not eligible and the caller keeps the nested/pooled path.
    ///
    /// `caller` is the body the driver was running when the call was withdrawn
    /// (`Some` only for a tail-call replacement); the pop restores it.
    #[allow(clippy::too_many_arguments)]
    fn try_push_inline_call(
        &mut self,
        agent: &mut Agent,
        callee: Value,
        this: Value,
        arg_start: usize,
        argc: usize,
        below: usize,
        caller: Option<std::rc::Rc<CompiledBody>>,
    ) -> Result<Option<std::rc::Rc<CompiledBody>>, JsError> {
        let result =
            self.try_push_inline_call_impl(agent, callee, this, arg_start, argc, below, caller);
        match &result {
            Ok(Some(_)) => crate::call_census::count(crate::call_census::INLINE_PUSH_OK),
            Ok(None) | Err(_) => crate::call_census::count(crate::call_census::INLINE_PUSH_FAIL),
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn try_push_inline_call_impl(
        &mut self,
        agent: &mut Agent,
        callee: Value,
        this: Value,
        arg_start: usize,
        argc: usize,
        below: usize,
        caller: Option<std::rc::Rc<CompiledBody>>,
    ) -> Result<Option<std::rc::Rc<CompiledBody>>, JsError> {
        let ValueKind::Function(function) = callee.kind() else {
            return Ok(None);
        };
        if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
            return Ok(None);
        }
        // A hooked agent compiles and runs a callee through
        // `run_compiled_body_on`; entering the body directly in this loop
        // would bypass the JIT, which would then never even be consulted for
        // it. The same-stack path is the interpreter's (`--jitless` and the
        // deopt target), so it stands down whenever a hook is installed.
        if agent.jit_hook.is_some() {
            return Ok(None);
        }
        // A session needs every activation on a `Vm` of its own: this frame
        // runs the callee in the caller's driver, with the caller's `ip`, env
        // and `pause_ok` in this loop's locals, so a point inside the callee
        // could not be parked and resumed. The pooled funnel gives each
        // activation its own `Vm`, which is what `resume_paused` replays
        // (`.notes/chromium-facade.md` section 14.4). The cost is the
        // debugger's, not the engine's.
        if agent.debug_attached.get() {
            return Ok(None);
        }
        // A cross-realm callee runs with its own realm pushed by `call_inner`;
        // a termination request stops before any new activation.
        if agent.realm_count.get() != 1 || agent.is_terminating() {
            return Ok(None);
        }
        // A call to the closure this activation is running reuses everything
        // the cache entry would supply: the caller body IS the callee body,
        // `env_constant` fixes the environment at the activation's base, and
        // the running execution context carries the same realm and source.
        // Skip the same-stack cache probe and its entry clone.
        let (ir, old_env, realm, strict, parse_text) = if let Some(running) = caller.as_ref()
            && self
                .activation
                .current_function
                .is_some_and(|current| current.bits() == callee.bits())
            && running.env_constant
            && running
                .scope
                .as_ref()
                .is_some_and(|scope| scope.context_names.is_empty())
            && running.same_stack_eligible()
            && agent.field_initializer_depth == 0
        {
            let Some(context) = agent.roots.execution_context_stack.last() else {
                return Ok(None);
            };
            (
                running.clone(),
                self.activation.lexical_env,
                context.realm,
                self.activation.strict,
                context.source.clone(),
            )
        } else {
            let Some(entry) = agent.same_stack_lookup(function.id()) else {
                return Ok(None);
            };
            (
                entry.ir,
                entry.environment,
                entry.realm,
                entry.strict,
                entry.parse_text,
            )
        };
        let scope = ir.scope.as_ref().expect("a certified body has a scope");
        // OrdinaryCallBindThis (spec 10.2.1.1), resolved before any mutation so
        // a primitive receiver — which needs boxing, and thus allocation —
        // falls back to the funnel instead of being quietly mis-bound.
        let this_value = if scope.this_slot.is_some() {
            if strict {
                this
            } else {
                match this.kind() {
                    ValueKind::Undefined | ValueKind::Null => Value::Object(realm.global_object),
                    ValueKind::Object(_) | ValueKind::Function(_) => this,
                    _ => return Ok(None),
                }
            }
        } else {
            Value::Undefined
        };
        // The activation's value-stack bound, now also bounding the depth of
        // the same-stack frame chain: the callee's own steps push `max_stack`
        // above its carved frame, and every enclosing frame keeps its segment.
        self.check_value_stack(ir.max_stack.saturating_add(scope.frame_size))?;
        // A SELF-CALL reuses the caller's environment: the callee is the very
        // function this activation runs, its body is capture-free and its
        // environment constant, and its `[[Environment]]` is the caller's
        // current environment. Every environment-derived field the push below
        // would set (`lexical_env`, `body_context`, `current_function`,
        // `strict`, `env_stack`, `globals_unshadowed`) already holds the
        // callee's value, so the recursion re-derives nothing. The
        // `ExecutionContext` is pushed regardless — it is what puts one frame
        // per activation on an error trace (see
        // `a_same_stack_recursion_reports_every_level`).
        let self_call = self
            .activation
            .current_function
            .is_some_and(|current| current.bits() == callee.bits())
            && ir.env_constant
            && scope.context_names.is_empty()
            && Handle::ptr_eq(self.activation.lexical_env, old_env)
            && self.activation.strict == strict
            && agent.field_initializer_depth == 0;
        let body_env = if self_call {
            old_env
        } else {
            match scope.new_body_context(&old_env, &self.stack[arg_start..arg_start + argc])? {
                Some(context) => context,
                None => old_env,
            }
        };
        agent
            .roots
            .execution_context_stack
            .push(crate::context::ExecutionContext {
                function: Some(callee),
                realm,
                script_or_module: None,
                lexical_environment: body_env,
                variable_environment: body_env,
                private_environment: None,
                source: parse_text,
                annex_b_hoistable: Default::default(),
                arguments_object: Default::default(),
                position: None,
            });
        // A control-free caller (the common case) needs only the shallow save
        // plus a clear on exit; the callee is gated to leave nothing on the
        // semantically scanned stacks.
        let control_free = self.is_control_free();
        let mut scratch = self.save_activation(agent, !control_free);
        if control_free {
            scratch.mark_env_swapped();
        }
        // Carve the callee's frame above the call site — the leaf/nested lane's
        // layout, so the callee's frame slots are a flat `vm.stack` segment.
        let frame = self.carve_frame(
            scope,
            FrameArgs::Stack {
                start: arg_start,
                argc,
            },
            Some(this_value),
            false,
        );
        self.inline_calls.push(InlineCallFrame {
            scratch,
            frame,
            arg_start,
            below,
            caller,
            in_loop_self: false,
        });
        if !self_call {
            self.activation.lexical_env = body_env;
            self.env_stack.reset(body_env);
            self.activation.body_context = Some(body_env);
            self.activation.current_function = Some(callee);
            self.activation.strict = strict;
            self.activation.globals_unshadowed =
                Self::global_reads_are_unshadowed(body_env, &ir.ident_names);
        }
        Ok(Some(ir))
    }

    /// Pop the innermost same-stack frame and restore the caller's activation
    /// state. `result` is landed at the call site when the callee completed
    /// normally; on an abrupt exit the call site is left in place for the
    /// caller's error routing. Returns the caller's body when it was a
    /// tail-call replacement (`None` means the activation's original body).
    fn pop_inline_call(
        &mut self,
        agent: &mut Agent,
        result: Option<Value>,
    ) -> Option<std::rc::Rc<CompiledBody>> {
        let InlineCallFrame {
            scratch,
            frame,
            arg_start,
            below,
            caller,
            in_loop_self,
        } = self
            .inline_calls
            .pop()
            .expect("a same-stack frame is pushed before it is popped");
        if in_loop_self {
            // The register executor parked this frame's resume op on the pc
            // stack, not on the driver. Drop it here so every pop path (the
            // loop's own return, the driver's error unwind) keeps the two in
            // step.
            self.reg_self_pcs.pop();
        }
        let control_saved = scratch.control_saved;
        let popped = self.pop_frame();
        debug_assert_eq!(popped, Some(frame));
        if !control_saved {
            // The caller held no control state at entry, so clearing whatever
            // the callee left (a `list_stack` entry from a `return` that
            // skipped its block's `ListEnd`) restores it exactly.
            self.clear_control_state();
        }
        self.restore_activation(agent, scratch);
        agent.roots.execution_context_stack.pop();
        if result.is_none() {
            // An abrupt callee exit abandons the caller's register program:
            // the error routes against a step (a handler target or the
            // caller's own error path), so the restored resume op would only
            // be misread by an unrelated run.
            self.activation.reg_resume = None;
        }
        if let Some(value) = result {
            self.stack.truncate(arg_start - below);
            self.stack.push(value);
        }
        caller
    }

    /// Record the op a fused register program resumes at after a compiled guard
    /// deopted (see `JitCallContext::reg_resume`). The next execution of the
    /// body's `RunRegBody` pops the mirrored accumulator and continues from `op`
    /// instead of starting the program at 0 — the shape a call withdrawal
    /// already leaves behind.
    pub(crate) fn set_reg_resume(&mut self, op: u32) {
        self.activation.reg_resume = Some(op);
    }

    /// Run one segment of the current body and hand its outcome to the driver:
    /// the body's whole-body register program when it has one (`reg_ops`), else
    /// the step dispatcher. Both speak the driver's outcome vocabulary, so the
    /// call/frame/tail-call handling is shared — a register program's call op
    /// withdraws to the same `VmOutcome::Call` a call step does.
    fn run_body_segment(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        caller: Option<&std::rc::Rc<CompiledBody>>,
    ) -> Result<VmOutcome, JsError> {
        // Borrow the lowered core body once per segment: the core-JIT attempt,
        // the register-run work accounting and the core interpreter all share
        // it (a per-path `core_body_for` clone was measurable on call-heavy
        // interpreted bodies).
        let core_body =
            super::core_body::core_selected().then(|| super::core_body::core_body_ref(body));
        // M4-B2: under core mode with the core JIT enabled, attempt the
        // core-JIT entry before the shared whole-body register path, so a body
        // with a register program can still be compiled when its core stream
        // lifts. A refusal (`NoEntry`) falls through to the existing `reg_ops`
        // path unchanged; a deopt resumes in the **core** interpreter at the
        // restored core ip, never in the register or Step lane.
        if super::core_body::core_selected() && self.activation.core_deopt {
            let core = core_body.expect("core selected lowers a body");
            return self.run_core_interp(agent, body, core);
        }
        if super::core_body::core_selected()
            && super::core_body::core_jit_selected()
            && self.activation.ip == 0
            && self.activation.reg_resume.is_none()
        {
            let core = core_body.expect("core selected lowers a body");
            match crate::jit::run_core_jit_body(agent, self, body, core)? {
                crate::jit::CoreJitRun::Value(value) => {
                    return Ok(VmOutcome::Completed(Completion::Return(value)));
                }
                crate::jit::CoreJitRun::TailReplaced => {
                    let next = self.tail_replaced.take().ok_or_else(|| {
                        JsError::new(
                            crux::error::ErrorKind::Error,
                            "core JIT tail call replaced no body".into(),
                        )
                    })?;
                    return Ok(VmOutcome::TailCall(next));
                }
                crate::jit::CoreJitRun::Deopt => {
                    return self.run_core_interp(agent, body, core);
                }
                crate::jit::CoreJitRun::Resume => {
                    return self.run_core_interp(agent, body, core);
                }
                crate::jit::CoreJitRun::Suspended(suspension) => {
                    return Ok(VmOutcome::Suspended(suspension));
                }
                crate::jit::CoreJitRun::NoEntry => {}
            }
        }
        // A whole-body register program runs on the shared register executor
        // in both modes: this transitional shared register engine is not yet
        // lowered into core instructions, and the core seam lowers the `Step`
        // stream, so a body that has a register program keeps using it. Such a
        // program is compiled only when the body has no handlers, so its error
        // and carrier routing match the driver's either way.
        if let Some(ops) = body.reg_ops.as_deref()
            && !(super::core_body::core_selected() && self.activation.ip != 0)
        {
            let start = self.activation.reg_resume.take();
            if start.is_some() {
                // The driver landed the withdrawn call's result on the stack,
                // where the call op leaves it in `acc`. The depth is therefore
                // the program's entry depth (nothing but the call site can be
                // above it: the ops keep live operands in the shadow, not the
                // stack).
                self.activation.acc = self.pop();
            }
            let stack_len = self.stack.len();
            let core_work = core_body
                .map(|core| core.as_ref())
                .filter(|_| super::core_jit_active() && agent.core_jit_hook.is_some())
                .filter(|core| core.jit_info.get() == 0);
            return match self.run_leaf_ops::<true, true>(
                agent,
                ops,
                start.unwrap_or(0) as usize,
                caller,
                core_work,
            ) {
                Ok(_completion) if self.activation.reg_resume.is_some() => Ok(VmOutcome::Call),
                Ok(completion) => {
                    self.stack.truncate(stack_len);
                    Ok(VmOutcome::Completed(completion))
                }
                Err(error) => {
                    self.stack.truncate(stack_len);
                    Err(error)
                }
            };
        }
        if let Some(core) = core_body {
            return self.run_core_interp(agent, body, core);
        }
        self.run_inner_inner(agent, body)
    }

    /// Execute the core interpreter from the activation's current ip, with the
    /// body's certified scope/strictness metadata. Shared by the normal core
    /// lane and by a compiled core body's deopt resume (the compiled guard
    /// restores `activation.ip` and `vm.stack` before returning `Deopt`).
    fn run_core_interp(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        core: &super::core_body::CoreBody,
    ) -> Result<VmOutcome, JsError> {
        let run = super::exec::CoreRun {
            scope: body.scope.as_ref(),
            env_constant: body.env_constant,
            strict: body.strict,
        };
        super::exec::run_core(self, agent, core, &run)
    }

    fn run_inner_impl(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
    ) -> Result<VmOutcome, JsError> {
        // The activation's original body: a same-stack frame whose caller is
        // not a tail-call replacement returns to it.
        let root = body;
        // The frame depth this driver owns: a nested activation on the same
        // `Vm` (the certified-callee lane's `run_certified_call_nested` ->
        // `run_compiled_body_on` -> `run_inner`) shares `inline_calls` with its
        // caller, so it must never pop a frame it did not push.
        let frame_base = self.inline_calls.len();
        // A proper tail call replaces the running body instead of recursing:
        // the handler swaps in the callee's body and the driver loops.
        let mut current = CurrentBody::Borrowed(body);
        // An error raised inside a same-stack callee, after its frame is popped:
        // it routes against the caller at the call step's continuation.
        let mut pending_error: Option<JsError> = None;
        // Record the agent for the duration so crux-side ECMAScript calls
        // (proxy traps reached through property access) can find the runtime.
        crux::function::with_agent(agent as *mut Agent as *mut (), || {
            // A resumed activation lands the outcome of the call it was
            // performing before its next step runs: a value is the call site's
            // result, a throw starts the handler search from that step, exactly
            // as a callee that threw in place would (`.notes/chromium-facade.md`
            // section 14.4).
            let pending_throw = self.cold_mut().and_then(|cold| cold.pending_throw.take());
            if let Some(error) = pending_throw
                && let Some(outcome) = self.route_step_error(agent, current.get(), error)?
            {
                return Ok(outcome);
            }
            loop {
                let body = current.get();
                if let Some(error) = pending_error.take() {
                    // The error unwinds the caller's segment (a handler resumes
                    // at a step, not inside a register program), so a
                    // suspended run's resume point is dead.
                    self.activation.reg_resume = None;
                    match self.route_step_error(agent, body, error) {
                        Ok(Some(outcome)) => return Ok(outcome),
                        Ok(None) => continue,
                        Err(error) => {
                            if self.inline_calls.len() <= frame_base {
                                return Err(error);
                            }
                            // The caller was itself a same-stack callee and did
                            // not cover the error: pop one more level.
                            let caller = self.pop_inline_call(agent, None);
                            current = restore_caller(caller, root);
                            pending_error = Some(error);
                            continue;
                        }
                    }
                }
                // The caller's own body when the driver owns it (a same-stack
                // frame below the root): the register executor's in-loop
                // self-call lane stores it in each frame it pushes so the
                // driver's error unwind can restore `current` exactly.
                let running = match &current {
                    CurrentBody::Owned(rc) => Some(rc),
                    CurrentBody::Borrowed(_) => None,
                };
                let outcome = match self.run_body_segment(agent, body, running) {
                    Ok(VmOutcome::TailCall(next)) => {
                        current = CurrentBody::Owned(next);
                        // The tracked body must follow the tail call (the
                        // owned callee body outlives the borrowed one).
                        ACTIVE_RUNS.with(|stack| {
                            if let Some(last) = stack.borrow_mut().last_mut() {
                                last.body = current.get() as *const CompiledBody;
                            }
                        });
                        continue;
                    }
                    // A call step withdrew the dispatch frame: perform the
                    // recorded activation here, with that frame popped, then
                    // resume the same body. A same-stack frame runs the callee
                    // in this loop (no nested activation); every other callee
                    // keeps the pooled/nested funnel, whose error is the step
                    // error path below.
                    Ok(VmOutcome::Call) => {
                        let pending = self
                            .pending_call
                            .take()
                            .expect("a withdrawn call leaves its record on the Vm");
                        let inline = match &pending {
                            PendingCall::Function {
                                callee,
                                this,
                                arg_start,
                                argc,
                                below,
                            } => Some((*callee, *this, *arg_start, *argc, *below)),
                            _ => None,
                        };
                        if let Some((callee, this, arg_start, argc, below)) = inline {
                            // The lane performs the callee in this loop, so no
                            // native frame grows per level and the native-stack
                            // guard never sees this recursion. A call that
                            // pushes only its arguments (or none) does not grow
                            // the value stack either, so the lane needs its own
                            // bound; it charges the same two slots per level the
                            // canonical call layout used to.
                            if self.inline_calls.len() >= MAX_SAME_STACK_DEPTH {
                                pending_error = Some(JsError::new(
                                    ErrorKind::RangeError,
                                    "Maximum call stack size exceeded".into(),
                                ));
                                continue;
                            }
                            let caller = match &current {
                                CurrentBody::Owned(rc) => Some(rc.clone()),
                                CurrentBody::Borrowed(_) => None,
                            };
                            match self.try_push_inline_call(
                                agent, callee, this, arg_start, argc, below, caller,
                            ) {
                                Ok(Some(next)) => {
                                    // The callee body is owned by its
                                    // `EcmaFunction` record, so the active-run
                                    // tracer keeps seeing the literals.
                                    current = CurrentBody::Owned(next);
                                    continue;
                                }
                                Ok(None) => {}
                                Err(error) => {
                                    pending_error = Some(error);
                                    continue;
                                }
                            }
                        }
                        match self.complete_call(agent, pending) {
                            Ok(()) => continue,
                            Err(error) => Err(error),
                        }
                    }
                    // A same-stack callee completed: restore its caller and
                    // land the result at the call site.
                    Ok(VmOutcome::Completed(completion))
                        if self.inline_calls.len() > frame_base =>
                    {
                        let value = inline_completion_value(completion);
                        let caller = self.pop_inline_call(agent, value.as_ref().ok().copied());
                        if let Err(error) = value {
                            pending_error = Some(error);
                        }
                        current = restore_caller(caller, root);
                        continue;
                    }
                    other => other,
                };
                match outcome {
                    Ok(outcome) => return Ok(outcome),
                    // A stop is not a step error: routing it would run the
                    // enclosing `catch`/`finally`, which is a different
                    // program. Every activation on the way out parks itself
                    // instead.
                    Err(error) if agent.pause_in_flight() => return Err(error),
                    Err(error) => {
                        if self.inline_calls.len() <= frame_base {
                            match self.route_step_error(agent, body, error)? {
                                Some(outcome) => return Ok(outcome),
                                None => continue,
                            }
                        }
                        // A same-stack callee's error: convert a kind-only
                        // engine error while the callee's context is still
                        // current (mirrors `run_certified_call_nested`), pop to
                        // the caller, and route it there.
                        let error = if error.value.is_none() {
                            match crate::builtins::error::to_throwable(agent, &error) {
                                Ok(value) => error.with_value(value),
                                Err(conversion) => conversion,
                            }
                        } else {
                            error
                        };
                        let caller = self.pop_inline_call(agent, None);
                        current = restore_caller(caller, root);
                        pending_error = Some(error);
                        continue;
                    }
                }
            }
        })
    }

    /// Route an error from a step (or from a withdrawn call's callee) through
    /// the abrupt-completion machinery and the `try` handler table, exactly as
    /// the in-place interpreter path does. `Ok(None)` means a handler resumed
    /// inside the body and the driver continues it; `Ok(Some(outcome))` is the
    /// body's outcome; `Err` propagates.
    fn route_step_error(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        error: JsError,
    ) -> Result<Option<VmOutcome>, JsError> {
        // The core lane keeps `Vm::ip` as an instruction index, so route
        // against the instruction-indexed handler table (the carrier) rather
        // than the source body's step-indexed one.
        let carrier;
        let body = if super::core_body::core_selected() {
            carrier = super::exec::carrier_for(body);
            &*carrier
        } else {
            body
        };
        // An error escaping a step while a destructuring pattern is in
        // progress closes the not-done iterators (spec 13.15.5.2 step 5): the
        // first throwing `return` replaces the error (spec 7.4.11). The
        // tree-walker's array_assignment does the same on its error path. The
        // JIT's error path shares the close (Cut 59).
        let mut error = error;
        if !self.destructure_stack.is_empty()
            && !self.destructure_stepping
            && let Err(e) = self.close_destructures_throw(agent)
        {
            error = e;
        }
        // An error escaping a for-of body or head closes the active iterators
        // (spec 14.7.6.2: a head-binding error or abrupt body completion
        // returns IteratorClose). A `next()` error is exempt: it propagates
        // with the iterator open. An error covered by a handler whose catch
        // resumes inside the loop body must leave the iterators intact — the
        // loop continues (mirrors the `throw`-statement path, which only closes
        // when the throw escapes).
        let covered = self.try_stack.iter().any(|frame| {
            body.handlers.get(frame.handler).is_some_and(|handler| {
                self.activation.ip >= handler.start && self.activation.ip < handler.try_end
            })
        });

        if !covered && !self.for_of_stepping {
            self.close_for_of_throw(agent);
        }
        if covered {
            // Route the engine error through the handler table like a thrown
            // value, then CONTINUE the same loop — re-entering run_inner
            // (throw_error) would recurse once per caught error and overflow
            // the stack on a hot catch loop.
            let value = match crate::builtins::error::to_throwable(agent, &error) {
                Ok(value) => value,
                Err(_) => error_message_value(&error),
            };
            match self.throw_machinery(agent, body, value)? {
                CtlResult::Continue => Ok(None),
                CtlResult::Done(outcome) => Ok(Some(outcome)),
            }
        } else {
            // spec 9.4.3: an error escaping the body disposes the active
            // scopes' `using` resources (innermost first), folding a throwing
            // disposal into the error (the tree-walker's statement lists do the
            // same).
            let mut resources = Vec::new();
            self.env_stack.drain_disposables(&mut resources);
            if !resources.is_empty() {
                let thrown = crate::promise::error_value(agent, &error);
                if let Some(outcome) = self.start_scope_disposal(
                    agent,
                    body,
                    resources,
                    Completion::Throw(thrown),
                    DisposalResume::ApplyCompletion,
                )? {
                    return Ok(Some(outcome));
                }
            }
            Err(error)
        }
    }

    /// Take the record a call step just made, as the outcome the driver
    /// performs with the dispatch frame popped.
    /// The outcome a call arm returns when the step withdrew its activation.
    /// The record itself stays on the Vm ([`Self::pending_call`]) and the
    /// driver takes it; nothing is allocated to carry it across.
    pub(crate) fn withdrawn_call_outcome(&self) -> Option<VmOutcome> {
        self.pending_call.is_some().then_some(VmOutcome::Call)
    }

    /// C3: run a certified callee's body as a nested activation on this Vm
    /// (the interpreter driver's own), instead of `call_inner`'s pooled-Vm
    /// take/reset. The callee's frame is carved as a flat `vm.stack` segment
    /// and installed as `leaf_frame_base` (C3.2), so the caller's `vm.frame` is
    /// never touched; the callee's activation is built with `new_body_context`,
    /// the per-activation registers are saved by `save_scratch`, and the
    /// control state is isolated (`save_scratch_full`/`clear_control_state`).
    /// The body runs through the shared `run_compiled_body_on`. Returns
    /// `Ok(None)` when the callee is not an ordinary certified body the nested
    /// run can serve (the caller then takes `call_inner`).
    fn run_certified_call_nested(
        &mut self,
        agent: &mut Agent,
        callee: &Value,
        this: Value,
        arg_start: usize,
        argc: usize,
    ) -> Result<Option<Value>, JsError> {
        let result =
            self.run_certified_call_nested_impl(agent, callee, this, arg_start, argc, false);
        match &result {
            Ok(Some(_)) => crate::call_census::count(crate::call_census::CERT_NESTED_OK),
            Ok(None) | Err(_) => crate::call_census::count(crate::call_census::CERT_NESTED_FAIL),
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn run_certified_call_nested_impl(
        &mut self,
        agent: &mut Agent,
        callee: &Value,
        this: Value,
        arg_start: usize,
        argc: usize,
        box_primitive_this: bool,
    ) -> Result<Option<Value>, JsError> {
        let ValueKind::Function(function) = callee.kind() else {
            return Ok(None);
        };
        // A session gives up this lane: the nested activation shares the
        // caller's `Vm` and keeps the caller's `ip` and env in this function's
        // native locals, so it cannot be parked and resumed. Taking the pooled
        // funnel instead puts every activation on a `Vm` of its own, which is
        // what the continuation stack needs (`.notes/chromium-facade.md`
        // section 14.4). The cost is the debugger's, not the engine's.
        if agent.debug_attached.get() {
            return Ok(None);
        }
        if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
            return Ok(None);
        }
        // A cross-realm callee runs with its own bootstrap realm pushed by
        // `call_inner`, which the nested run does not reproduce; a termination
        // request is observed there too.
        if agent.realm_count.get() != 1 || agent.is_terminating() {
            return Ok(None);
        }
        let (ir, old_env, realm, strict, parse_text, callee_semantic_control, has_tail) = {
            let Some(data) = agent.ecma_function(&function.id()) else {
                return Ok(None);
            };
            // Resumable and class-machinery bodies keep the funnel, which owns
            // the iterator/promise and field-initializer context handling.
            if data.is_generator
                || data.is_async
                || data.is_class_constructor
                || data.class_field_initializer
            {
                return Ok(None);
            }
            let Some(ir) = data.ir.clone() else {
                return Ok(None);
            };
            if ir.scope.is_none() {
                return Ok(None);
            }
            // The gate is a pure function of the step list; compute it once and
            // cache it on the body (the carve runs on every withdrawn call).
            let (nested_ok, semantic, has_tail) = ir.nested_gate.get().unwrap_or_else(|| {
                let gate = (
                    ir.nested_call_eligible(),
                    ir.touches_semantic_control(),
                    ir.has_tail_frame_replacement(),
                );
                ir.nested_gate.set(Some(gate));
                gate
            });
            if !nested_ok {
                return Ok(None);
            }
            (
                ir,
                data.environment,
                data.realm,
                data.strict,
                data.parse_text().cloned(),
                semantic,
                has_tail,
            )
        };
        // The withdrawn call left its arguments at `arg_start` on the value
        // stack, below the `base` the frame carve starts at; they are read by
        // index after the carve so no borrow is held across the `&mut self`
        // run.
        debug_assert!(arg_start + argc <= self.stack.len());
        let scope = ir.scope.as_ref().expect("a certified body has a scope");
        if self
            .stack
            .len()
            .checked_add(scope.frame_size)
            .is_none_or(|end| end > self.stack_cap)
        {
            return Err(JsError::new(
                ErrorKind::RangeError,
                "Maximum call stack size exceeded".into(),
            ));
        }
        // The capture context and execution context `ordinary_call`'s certified
        // branch builds (the body's own `source`, so a closure it creates
        // resolves its span against the right text). The transient arg slice
        // does not touch `self.stack`.
        let body_env =
            match scope.new_body_context(&old_env, &self.stack[arg_start..arg_start + argc])? {
                Some(context) => context,
                None => old_env,
            };
        agent
            .roots
            .execution_context_stack
            .push(crate::context::ExecutionContext {
                function: Some(Value::Function(function)),
                realm,
                script_or_module: None,
                lexical_environment: body_env,
                variable_environment: body_env,
                private_environment: None,
                source: parse_text,
                annex_b_hoistable: Default::default(),
                arguments_object: Default::default(),
                position: None,
            });
        // OrdinaryCallBindThis (spec 10.2.1.1), after the context push so the
        // slow sloppy coercion's global object resolves in the callee's realm
        // exactly as `ordinary_call` does. A primitive receiver needs boxing
        // (`to_object` allocates); the certified lane declines it so the
        // caller takes the funnel, while the general nested lane opts in.
        let this_value = if scope.this_slot.is_some() {
            if strict {
                this
            } else {
                match this.kind() {
                    ValueKind::Undefined | ValueKind::Null => Value::Object(realm.global_object),
                    ValueKind::Object(_) | ValueKind::Function(_) => this,
                    _ if box_primitive_this => match crate::context::to_object(agent, &this) {
                        Ok(value) => value,
                        Err(error) => {
                            agent.roots.execution_context_stack.pop();
                            return Err(error);
                        }
                    },
                    _ => {
                        agent.roots.execution_context_stack.pop();
                        return Ok(None);
                    }
                }
            }
        } else {
            Value::Undefined
        };
        // C3.2: carve the callee's frame as a flat `vm.stack` segment (the leaf
        // lane's layout) and install it as `leaf_frame_base`, so the caller's
        // `vm.frame` is never touched — no frame park. `save_scratch` records
        // the pre-carve top (`base`) so `restore_scratch` unwinds the whole
        // frame segment and any operand residue on the error path too.
        let base = self.stack.len();
        let control_free = self.is_control_free();
        // A callee with no semantic-control step can only leave a LIFO
        // `list_stack` entry (a `return`/`break` skipping a block's
        // `ListEnd`); one with `try`/for-of/destructure can leave the
        // semantically scanned stacks, which the full clear drops. (The verdict
        // is `callee_semantic_control`, cached on the body above.)
        let mut scratch = self.save_activation(agent, !control_free);
        if control_free {
            scratch.mark_env_swapped();
        }
        let saved_floor = if has_tail {
            Some(self.install_nested_floor(base))
        } else {
            None
        };
        // Carve the frame in place above the call site: `this`, params (missing
        // stay `undefined`), `var`s `undefined`, `let`/`const` in the TDZ —
        // `leaf_frame`'s layout. Reading args by index (not a held slice) keeps
        // values valid across the push.
        self.carve_frame(
            scope,
            FrameArgs::Stack {
                start: arg_start,
                argc,
            },
            Some(this_value),
            false,
        );
        // The nested activation shares this Vm, so it cannot park: its caller's
        // `ip` and env live in this function's native locals, and a resume would
        // have nothing to restore them from (`run_inner`'s driver is not
        // re-entered for the caller). Clearing the flag makes every debug point
        // inside the callee defer, which is the honest answer until the nested
        // lane grows a parked level of its own.
        self.activation.pause_ok = false;
        self.activation.lexical_env = body_env;
        self.env_stack.reset(body_env);
        self.activation.body_context = Some(body_env);
        self.activation.current_function = Some(Value::Function(function));
        self.activation.strict = strict;
        // The frame is already carved, so the certified frame setup is skipped
        // (`frame_prepared`); run through the shared core so the JIT/interpreter
        // choice, TCO loop and env disposal match `ordinary_call` exactly.
        let run = crate::function::run_compiled_body_on(
            agent,
            self,
            &ir,
            &[],
            None,
            Value::Function(function),
            body_env,
            true,
        );
        if let Some(previous) = saved_floor {
            self.nested_floor = previous;
        }
        self.pop_frame();
        if control_free {
            if callee_semantic_control {
                self.clear_control_state();
            } else {
                self.list_stack.clear();
            }
        }
        self.restore_activation(agent, scratch);
        // A kind-only engine error escapes with the callee's realm context
        // still current; build it while it is (mirrors `ordinary_call`). A
        // stop's marker is not an engine error and must not be translated.
        let run = match run {
            Err(error) if error.value.is_none() && !agent.pause_in_flight() => {
                match crate::builtins::error::to_throwable(agent, &error) {
                    Ok(value) => Err(error.with_value(value)),
                    Err(conversion) => Err(conversion),
                }
            }
            other => other,
        };
        agent.roots.execution_context_stack.pop();
        run.map(Some)
    }

    /// Try to run a host-originated call on the innermost active Vm through the
    /// nested activation lane. `None` means the lane declined (the caller then
    /// takes the pooled funnel, unchanged); an `Err` is the callee's throw and
    /// must propagate. The arguments are pushed onto the active Vm's stack for
    /// the lane window (rooted by the Vm's trace) and unwound before returning.
    pub(crate) fn try_host_nested_call(
        vm: *mut Vm,
        agent: &mut Agent,
        callee: &Value,
        this: Value,
        args: &[Value],
    ) -> Option<Result<Value, JsError>> {
        if agent.debug_attached.get() || agent.realm_count.get() != 1 || agent.is_terminating() {
            return None;
        }
        let ValueKind::Function(function) = callee.kind() else {
            return None;
        };
        if !matches!(
            function.kind,
            crux::function::FunctionKind::EcmaScript | crux::function::FunctionKind::Bound { .. }
        ) {
            return None;
        }
        // SAFETY: `vm` came from an `ACTIVE_RUNS` entry whose caller activation
        // is suspended in this helper; no Rust frame reads or writes the Vm
        // until this function returns, and the nested lane restores every Vm
        // field it touches (see `current_active_vm`).
        let vm = unsafe { &mut *vm };
        // A pushed slot must not reallocate the buffer: host frames above this
        // re-entry may hold slices into the active stack. The activation entry
        // pins the buffer to `stack_cap`; decline if that invariant does not hold.
        if vm.stack.capacity() < vm.stack_cap
            || vm
                .stack
                .len()
                .checked_add(args.len())
                .is_none_or(|len| len > vm.stack_cap)
        {
            return None;
        }
        let push_at = vm.stack.len();
        vm.stack.extend_from_slice(args);
        let result = vm.run_nested_call(agent, callee, this, push_at, args.len());
        vm.stack.truncate(push_at);
        match result {
            Ok(Some(value)) => {
                crate::call_census::count(crate::call_census::HOST_NESTED_OK);
                Some(Ok(value))
            }
            Ok(None) => {
                crate::call_census::count(crate::call_census::HOST_NESTED_FAIL);
                None
            }
            Err(error) => {
                crate::call_census::count(crate::call_census::HOST_NESTED_FAIL);
                Some(Err(error))
            }
        }
    }

    /// Run a certified leaf entry for a host-originated call on the innermost
    /// active Vm when that Vm is in a state that admits an in-place leaf (all
    /// control stacks clear, a single environment). `None` leaves the caller
    /// on the pooled leaf Vm.
    pub(crate) fn try_host_leaf_entry(
        vm: *mut Vm,
        agent: &mut Agent,
        entry: &LeafEntry,
        func: &Value,
        this_arg: Value,
        arg_list: &[Value],
        interpreted: bool,
    ) -> Option<Result<Value, JsError>> {
        if agent.debug_attached.get() || agent.realm_count.get() != 1 || agent.is_terminating() {
            return None;
        }
        let ValueKind::Function(function) = func.kind() else {
            return None;
        };
        if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
            return None;
        }
        let scope = entry.ir.scope.as_ref()?;
        // SAFETY: as in `try_host_nested_call`; `can_inline_leaf` below is the
        // leaf lane's own precondition (the stacks a leaf's abrupt completions
        // scan are empty and the environment stack has one entry).
        let vm = unsafe { &mut *vm };
        if vm.stack.capacity() < vm.stack_cap || !vm.can_inline_leaf() {
            return None;
        }
        let need = 2usize
            .checked_add(arg_list.len())
            .and_then(|n| n.checked_add(scope.frame_size))
            .and_then(|n| n.checked_add(entry.ir.max_stack))
            .and_then(|n| n.checked_add(1024))?;
        if vm
            .stack
            .len()
            .checked_add(need)
            .is_none_or(|len| len > vm.stack_cap)
        {
            return None;
        }
        let base = vm.stack.len();
        let argc = arg_list.len();
        vm.stack.push(this_arg);
        vm.stack.push(*func);
        vm.stack.extend_from_slice(arg_list);
        let run = if interpreted {
            vm.run_leaf_entry_interpreted(agent, argc, this_arg, entry.clone(), 2)
        } else {
            vm.run_leaf_entry(agent, argc, this_arg, entry.clone(), 2)
        };
        let result = run.and_then(|()| {
            vm.stack.pop().ok_or_else(|| {
                JsError::new(
                    ErrorKind::TypeError,
                    "the leaf call produced no result".into(),
                )
            })
        });
        vm.stack.truncate(base);
        if result.is_ok() {
            crate::call_census::count(crate::call_census::HOST_LEAF_ACTIVE);
        }
        Some(result)
    }

    /// The general shared-Vm nested activation for an ordinary EcmaScript
    /// call: tried after the certified lane declines. A certified callee runs
    /// the carved-frame shape (with sloppy primitive `this` boxing admitted);
    /// a scope-less env-path IR or AST body builds the caller-visible function
    /// environment and runs on this Vm's env machinery. `Ok(None)` leaves the
    /// Vm untouched and hands the call to `call_inner`'s pooled funnel.
    pub(crate) fn run_nested_call(
        &mut self,
        agent: &mut Agent,
        callee: &Value,
        this: Value,
        arg_start: usize,
        argc: usize,
    ) -> Result<Option<Value>, JsError> {
        let result = self.run_nested_call_impl(agent, callee, this, arg_start, argc);
        match &result {
            Ok(Some(_)) => crate::call_census::count(crate::call_census::NESTED_OK),
            Ok(None) => crate::call_census::count(crate::call_census::NESTED_FAIL),
            Err(_) => {
                crate::call_census::count(crate::call_census::NESTED_FAIL);
                crate::call_census::count(crate::call_census::NESTED_ERROR);
            }
        }
        result
    }

    fn run_nested_call_impl(
        &mut self,
        agent: &mut Agent,
        callee: &Value,
        this: Value,
        arg_start: usize,
        argc: usize,
    ) -> Result<Option<Value>, JsError> {
        let ValueKind::Function(function) = callee.kind() else {
            crate::call_census::count(crate::call_census::NESTED_NO_FUNCTION);
            return Ok(None);
        };
        if agent.debug_attached.get() {
            crate::call_census::count(crate::call_census::NESTED_DEBUG);
            return Ok(None);
        }
        if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
            if matches!(function.kind, crux::function::FunctionKind::Bound { .. }) {
                crate::call_census::count(crate::call_census::NESTED_BOUND_UNWRAP);
                let mut target = *callee;
                let mut bound_this = this;
                let mut args: Vec<Value> = self.stack[arg_start..arg_start + argc].to_vec();
                while let ValueKind::Function(next_function) = target.kind() {
                    let crux::function::FunctionKind::Bound {
                        target: next_target,
                        bound_this: next_this,
                        bound_args,
                    } = &next_function.kind
                    else {
                        break;
                    };
                    let next_target = *next_target;
                    let next_this = *next_this;
                    let mut expanded = bound_args.clone();
                    expanded.extend_from_slice(&args);
                    args = expanded;
                    target = next_target;
                    bound_this = next_this;
                }
                let mut bound_roots = crux::heap::RootScope::new();
                bound_roots.root(&target);
                bound_roots.root_value(bound_this);
                bound_roots.root_slice(&args);
                let push_at = self.stack.len();
                let total = args.len();
                self.stack.extend_from_slice(&args);
                let result = self.run_nested_call_impl(agent, &target, bound_this, push_at, total);
                self.stack.truncate(push_at);
                return result;
            }
            crate::call_census::count(crate::call_census::NESTED_NON_ECMA);
            return Ok(None);
        }
        if agent.realm_count.get() != 1 || agent.is_terminating() {
            crate::call_census::count(crate::call_census::NESTED_REALM_TERM);
            return Ok(None);
        }
        let (
            ir,
            old_env,
            this_mode,
            realm,
            private_environment,
            strict,
            params,
            body,
            declaring_script_or_module,
            parse_text,
        ) = {
            let Some(data) = agent.ecma_function(&function.id()) else {
                crate::call_census::count(crate::call_census::NESTED_NO_RECORD);
                return Ok(None);
            };
            if data.is_generator || data.is_async {
                crate::call_census::count(crate::call_census::NESTED_RESUMABLE);
                return Ok(None);
            }
            if data.is_class_constructor || data.class_field_initializer {
                crate::call_census::count(crate::call_census::NESTED_CLASS);
                return Ok(None);
            }
            (
                data.ir.clone(),
                data.environment,
                data.this_mode,
                data.realm,
                data.private_environment,
                data.strict,
                data.params.clone(),
                data.body.clone(),
                data.declaring_script_or_module.clone(),
                data.parse_text().cloned(),
            )
        };
        let mut body_has_tail = false;
        if let Some(ir) = &ir {
            let gate = ir.nested_gate.get().unwrap_or_else(|| {
                let gate = (
                    ir.nested_call_eligible(),
                    ir.touches_semantic_control(),
                    ir.has_tail_frame_replacement(),
                );
                ir.nested_gate.set(Some(gate));
                gate
            });
            if !gate.0 {
                Self::count_nested_gate_decline(ir);
                return Ok(None);
            }
            body_has_tail = gate.2;
        }
        if ir.as_ref().is_some_and(|ir| ir.scope.is_some()) {
            return self.run_certified_call_nested_impl(agent, callee, this, arg_start, argc, true);
        }
        // Env-path body (scope-less IR or AST): mirror ordinary_call's slow
        // path: function environment, context push, this binding, declaration
        // instantiation, then the body on this Vm's env machinery.
        debug_assert!(arg_start + argc <= self.stack.len());
        let function_value = Value::Function(function);
        let function_env = crate::env::new_function_environment(
            Some(old_env),
            function_value,
            Value::Undefined,
            this_mode == crate::function::ThisMode::Lexical,
        );
        let caller_script_or_module = agent
            .running_context()
            .ok()
            .and_then(|context| context.script_or_module.clone());
        let script_or_module = declaring_script_or_module.or(caller_script_or_module);
        let source = parse_text.or_else(|| {
            agent
                .running_context()
                .ok()
                .and_then(|context| context.source.clone())
        });
        agent
            .roots
            .execution_context_stack
            .push(crate::context::ExecutionContext {
                function: Some(function_value),
                realm,
                script_or_module,
                lexical_environment: function_env,
                variable_environment: function_env,
                private_environment,
                source,
                annex_b_hoistable: Default::default(),
                arguments_object: Default::default(),
                position: None,
            });
        let control_free = self.is_control_free();
        let mut scratch = self.save_activation(agent, !control_free);
        let setup = (|| -> Result<(), JsError> {
            if this_mode != crate::function::ThisMode::Lexical {
                let bound_this = if this_mode == crate::function::ThisMode::Sloppy {
                    match this.kind() {
                        ValueKind::Undefined | ValueKind::Null => {
                            let global = agent.running_context()?.realm.global_object;
                            Value::Object(global)
                        }
                        ValueKind::Object(_) | ValueKind::Function(_) => this,
                        _ => crate::context::to_object(agent, &this)?,
                    }
                } else {
                    this
                };
                function_env.bind_this_value(bound_this)?;
            }
            crate::function::function_declaration_instantiation(
                agent,
                &function_value,
                &params,
                &body,
                this_mode,
                strict,
                &self.stack[arg_start..arg_start + argc],
                &function_env,
            )
        })();
        let mut run = match setup {
            Ok(()) => {
                // `function_declaration_instantiation` installs the body's
                // lexical environment on the running context (a separate
                // record for non-simple parameter lists and sloppy functions);
                // `run_compiled_body` reads it from there, not the function
                // environment the context was pushed with.
                let body_env = agent
                    .running_context()
                    .map(|context| context.lexical_environment);
                match body_env {
                    Ok(body_env) => {
                        if control_free {
                            scratch.mark_env_swapped();
                        }
                        let saved_floor = if body_has_tail {
                            Some(self.install_nested_floor(self.stack.len()))
                        } else {
                            None
                        };
                        self.activation.legacy_args = FrameArgsLoc::None;
                        // An env-path body has no stack frame of its own; hide
                        // any outer activation's frame so frame access falls
                        // back to the legacy local-slot buffer for the run.
                        let hidden_frames = std::mem::take(&mut self.frames);
                        let saved_legacy_offset = self.legacy_frame_offset;
                        self.legacy_frame_offset = 0;
                        self.activation.pause_ok = false;
                        self.activation.lexical_env = body_env;
                        self.env_stack.reset(body_env);
                        self.activation.body_context = None;
                        self.activation.current_function = Some(function_value);
                        self.activation.strict = strict;
                        let outcome = match &ir {
                            Some(ir) => crate::function::run_compiled_body_on(
                                agent,
                                self,
                                ir,
                                &[],
                                None,
                                function_value,
                                body_env,
                                false,
                            ),
                            None => crate::function::evaluate_body(agent, &body, strict),
                        };
                        if let Some(previous) = saved_floor {
                            self.nested_floor = previous;
                        }
                        self.frames = hidden_frames;
                        self.legacy_frame_offset = saved_legacy_offset;
                        if control_free {
                            self.clear_control_state();
                        }
                        self.restore_activation(agent, scratch);
                        outcome
                    }
                    Err(error) => {
                        self.restore_activation(agent, scratch);
                        Err(error)
                    }
                }
            }
            Err(error) => {
                self.restore_activation(agent, scratch);
                Err(error)
            }
        };
        // A kind-only engine error escapes with the callee's realm context still
        // current; build it while it is (mirrors `ordinary_call`). A stop's
        // marker is not an engine error and must not be translated.
        run = match run {
            Err(error) if error.value.is_none() && !agent.pause_in_flight() => {
                match crate::builtins::error::to_throwable(agent, &error) {
                    Ok(value) => Err(error.with_value(value)),
                    Err(conversion) => Err(conversion),
                }
            }
            other => other,
        };
        agent.roots.execution_context_stack.pop();
        run.map(Some)
    }

    /// The shared-Vm nested activation for a constructor: the construct rival
    /// of `run_certified_call_nested`, mirroring `ordinary_construct`. Base
    /// constructors create `this` up front; a derived constructor's `this` is
    /// produced by its `Step::SuperCall` from the activation's FunctionEnv (or
    /// by the default-derived branch), so its body runs on this Vm too instead
    /// of taking a pooled one. Non-certified env/AST and derived bodies keep
    /// the same lane; undecodable shapes decline (`Ok(None)`) and keep the
    /// pooled funnel.
    fn run_nested_construct(
        &mut self,
        agent: &mut Agent,
        callee: &Value,
        args: ConstructArgs<'_>,
    ) -> Result<Option<Value>, JsError> {
        let result = self.run_nested_construct_impl(agent, callee, args);
        match &result {
            Ok(Some(_)) => {
                crate::call_census::count(crate::call_census::NESTED_CONSTRUCT_OK);
                #[cfg(test)]
                TEST_NESTED_CONSTRUCTS.with(|cell| cell.set(cell.get() + 1));
            }
            Ok(None) => crate::call_census::count(crate::call_census::NESTED_CONSTRUCT_FAIL),
            Err(_) => {
                crate::call_census::count(crate::call_census::NESTED_CONSTRUCT_FAIL);
                crate::call_census::count(crate::call_census::CTOR_ERROR);
            }
        }
        result
    }

    fn count_nested_gate_decline(ir: &CompiledBody) {
        if !crate::call_census::enabled() {
            return;
        }
        let (mut tail, mut super_call, mut suspend) = (false, false, false);
        for step in &ir.steps {
            match step {
                Step::TailCallFast { .. }
                | Step::TailCall { .. }
                | Step::TailCallFastGlobal { .. }
                | Step::TailCallFastSlot { .. }
                | Step::TailCallSelf { .. }
                | Step::TailCallSelfCheck { .. }
                | Step::TailCallSelfVector
                | Step::TailCallSelfCheckVector
                | Step::TailTaggedTemplate(_) => tail = true,
                Step::SuperCall => super_call = true,
                Step::Yield { .. } | Step::Await { .. } => suspend = true,
                _ => {}
            }
        }
        // Tail-call bodies are admitted to the nested lanes now (the lane
        // records a preserve-floor), so a decline here is a `SuperCall` or a
        // suppressible body; the tail bucket stays for the census schema.
        let slot = if super_call {
            crate::call_census::NESTED_SUPER
        } else if suspend {
            crate::call_census::NESTED_SUSPEND
        } else if tail {
            crate::call_census::NESTED_TAIL
        } else {
            crate::call_census::NESTED_INELIGIBLE
        };
        crate::call_census::count(slot);
    }

    fn run_nested_construct_impl(
        &mut self,
        agent: &mut Agent,
        callee: &Value,
        args: ConstructArgs<'_>,
    ) -> Result<Option<Value>, JsError> {
        fn derived_bad_return() -> JsError {
            JsError::new(
                ErrorKind::TypeError,
                "Derived constructors may only return object or undefined".into(),
            )
        }
        let ValueKind::Function(function) = callee.kind() else {
            crate::call_census::count(crate::call_census::CTOR_NO_FUNCTION);
            return Ok(None);
        };
        if agent.debug_attached.get() {
            crate::call_census::count(crate::call_census::CTOR_DEBUG);
            return Ok(None);
        }
        if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
            if matches!(function.kind, crux::function::FunctionKind::Bound { .. }) {
                crate::call_census::count(crate::call_census::CTOR_BOUND);
            } else {
                crate::call_census::count(crate::call_census::CTOR_NON_ECMA);
            }
            return Ok(None);
        }
        if agent.realm_count.get() != 1 || agent.is_terminating() {
            crate::call_census::count(crate::call_census::CTOR_REALM_TERM);
            return Ok(None);
        }
        let (
            ir,
            environment,
            realm,
            strict,
            parse_text,
            private_environment,
            has_instance_elements,
            derived,
            default_derived,
        ) = {
            let Some(data) = agent.ecma_function(&function.id()) else {
                crate::call_census::count(crate::call_census::CTOR_NO_RECORD);
                return Ok(None);
            };
            if data.is_async || data.is_generator {
                crate::call_census::count(crate::call_census::CTOR_RESUMABLE);
                return Ok(None);
            }
            if data.this_mode == crate::function::ThisMode::Lexical {
                crate::call_census::count(crate::call_census::CTOR_LEXICAL);
                return Ok(None);
            }
            if data.is_method && !data.is_class_constructor {
                crate::call_census::count(crate::call_census::CTOR_METHOD);
                return Ok(None);
            }
            if data.class_field_initializer {
                crate::call_census::count(crate::call_census::CTOR_FIELD_INIT);
                return Ok(None);
            }
            (
                data.ir.clone(),
                data.environment,
                data.realm,
                data.strict,
                data.parse_text().cloned(),
                data.private_environment,
                !data.fields().is_empty()
                    || !data.private_methods().is_empty()
                    || !data.decorator_initializers().is_empty(),
                data.constructor_kind == crate::function::ConstructorKind::Derived,
                data.default_derived,
            )
        };
        if default_derived {
            // The synthesized derived default constructor has an empty body:
            // Construct the superclass with the original arguments and
            // new.target (no iterator protocol), and initialize the instance
            // elements (spec 15.7.14 step 23). GetSuperConstructor reads the
            // constructor record's live [[Prototype]], so no FunctionEnv is
            // built.
            let control_free = self.is_control_free();
            let scratch = self.save_activation(agent, !control_free);
            let function_value = Value::Function(function);
            agent
                .roots
                .execution_context_stack
                .push(crate::context::ExecutionContext {
                    function: Some(function_value),
                    realm,
                    script_or_module: None,
                    lexical_environment: environment,
                    variable_environment: environment,
                    private_environment,
                    source: parse_text,
                    annex_b_hoistable: Default::default(),
                    arguments_object: Default::default(),
                    position: None,
                });
            let result = (|| -> Result<Value, JsError> {
                let super_ctor =
                    crate::context::super_constructor_for_function(agent, &function_value)?;
                let this =
                    crate::function::construct(agent, &super_ctor, args.slice(self), callee)?;
                let mut super_roots = crux::heap::RootScope::new();
                super_roots.root_value(this);
                crate::function::initialize_instance_elements(agent, &this, &function_value)?;
                Ok(this)
            })();
            self.restore_activation(agent, scratch);
            agent.roots.execution_context_stack.pop();
            return result.map(Some);
        }
        let certified = !has_instance_elements && ir.as_ref().is_some_and(|ir| ir.scope.is_some());
        if certified {
            let ir = ir.as_ref().expect("the certified branch has an IR");
            let (nested_ok, semantic, has_tail) = ir.construct_gate.get().unwrap_or_else(|| {
                let gate = (
                    ir.nested_construct_eligible(),
                    ir.touches_semantic_control(),
                    ir.has_tail_frame_replacement(),
                );
                ir.construct_gate.set(Some(gate));
                gate
            });
            if !nested_ok {
                crate::call_census::count(crate::call_census::CTOR_INELIGIBLE);
                return Ok(None);
            }
            // construct_inner resets the class-field-initializer depth for a
            // normal callee before the constructor runs; the prototype read in
            // `construct_this_object` and the body must both see 0.
            let control_free = self.is_control_free();
            let mut scratch = self.save_activation(agent, !control_free);
            let function_value = Value::Function(function);
            let this = if derived {
                Value::Undefined
            } else {
                match crate::function::construct_this_object(agent, callee) {
                    Ok(this) => this,
                    Err(error) => {
                        self.restore_activation(agent, scratch);
                        return Err(error);
                    }
                }
            };
            let mut this_roots = crux::heap::RootScope::new();
            this_roots.root_value(this);
            let scope = ir.scope.as_ref().expect("a certified body has a scope");
            let body_env = match scope.new_body_context(&environment, args.slice(self)) {
                Ok(Some(context)) => context,
                Ok(None) => environment,
                Err(error) => {
                    self.restore_activation(agent, scratch);
                    return Err(error);
                }
            };
            agent
                .roots
                .execution_context_stack
                .push(crate::context::ExecutionContext {
                    function: Some(function_value),
                    realm,
                    script_or_module: None,
                    lexical_environment: body_env,
                    variable_environment: body_env,
                    private_environment: None,
                    source: parse_text,
                    annex_b_hoistable: Default::default(),
                    arguments_object: Default::default(),
                    position: None,
                });
            let base = self.stack.len();
            if control_free {
                scratch.mark_env_swapped();
            }
            let saved_floor = if has_tail {
                Some(self.install_nested_floor(base))
            } else {
                None
            };
            self.carve_frame_activation(
                scope,
                args.frame_args(),
                Some(this),
                derived,
                Some(*callee),
                true,
            );
            self.activation.pause_ok = false;
            self.activation.lexical_env = body_env;
            self.env_stack.reset(body_env);
            self.activation.body_context = Some(body_env);
            self.activation.current_function = Some(function_value);
            self.activation.strict = strict;
            let outcome = match self.start(agent, ir) {
                Ok(VmOutcome::Completed(completion)) => {
                    let result =
                        crate::eval::dispose_env_resources(agent, &body_env, Ok(completion));
                    match result {
                        Ok(completion) => match completion {
                            Completion::Return(value) => match value.kind() {
                                ValueKind::Object(_) | ValueKind::Function(_) => Ok(value),
                                _ if derived => {
                                    if matches!(value.kind(), ValueKind::Undefined) {
                                        self.initialized_derived_this(scope.this_slot)
                                    } else {
                                        Err(derived_bad_return())
                                    }
                                }
                                _ => Ok(this),
                            },
                            Completion::Normal(_) | Completion::Empty => {
                                if derived {
                                    self.initialized_derived_this(scope.this_slot)
                                } else {
                                    Ok(this)
                                }
                            }
                            Completion::Throw(value) => Err(crate::flow::uncaught_error(value)),
                            Completion::Break { .. } | Completion::Continue { .. } => {
                                Err(JsError::new(
                                    ErrorKind::SyntaxError,
                                    "Illegal break/continue statement".into(),
                                ))
                            }
                        },
                        Err(error) => Err(error),
                    }
                }
                Ok(VmOutcome::Suspended(_)) => Err(JsError::new(
                    ErrorKind::TypeError,
                    "constructor body suspended unexpectedly".into(),
                )),
                Ok(VmOutcome::TailCall(_)) => Err(JsError::new(
                    ErrorKind::TypeError,
                    "tail call escaped the driver".into(),
                )),
                Ok(VmOutcome::Call) => Err(JsError::new(
                    ErrorKind::TypeError,
                    "withdrawn call escaped the driver".into(),
                )),
                Ok(VmOutcome::Paused(_)) => Err(JsError::new(
                    ErrorKind::TypeError,
                    "constructor body paused unexpectedly".into(),
                )),
                Err(error) => {
                    if agent.pause_in_flight() {
                        Err(error)
                    } else {
                        Err(crate::function::body_error_after_disposal(
                            agent, &body_env, error,
                        ))
                    }
                }
            };
            if let Some(previous) = saved_floor {
                self.nested_floor = previous;
            }
            self.pop_frame();
            if control_free {
                if semantic {
                    self.clear_control_state();
                } else {
                    self.list_stack.clear();
                }
            }
            self.restore_activation(agent, scratch);
            agent.roots.execution_context_stack.pop();
            return outcome.map(Some);
        }
        let (this_mode, params, body, declaring_script_or_module, private_environment) = {
            let Some(data) = agent.ecma_function(&function.id()) else {
                crate::call_census::count(crate::call_census::CTOR_NO_RECORD);
                return Ok(None);
            };
            (
                data.this_mode,
                data.params.clone(),
                data.body.clone(),
                data.declaring_script_or_module.clone(),
                data.private_environment,
            )
        };
        let ir_for_run = ir.filter(|ir| {
            ir.scope
                .as_ref()
                .is_none_or(|scope| scope.context_names.is_empty())
        });
        if ir_for_run.is_some() {
            crate::call_census::count(crate::call_census::CTOR_ENV_IR);
        } else {
            crate::call_census::count(crate::call_census::CTOR_ENV_AST);
        }
        let (semantic, body_has_tail) = if let Some(ir) = &ir_for_run {
            let (nested_ok, semantic, has_tail) = ir.construct_gate.get().unwrap_or_else(|| {
                let gate = (
                    ir.nested_construct_eligible(),
                    ir.touches_semantic_control(),
                    ir.has_tail_frame_replacement(),
                );
                ir.construct_gate.set(Some(gate));
                gate
            });
            if !nested_ok {
                crate::call_census::count(crate::call_census::CTOR_INELIGIBLE);
                return Ok(None);
            }
            (semantic, has_tail)
        } else {
            (false, false)
        };
        let control_free = self.is_control_free();
        let mut activation = Some(self.save_activation(agent, !control_free));
        let this = if derived {
            Value::Undefined
        } else {
            match crate::function::construct_this_object(agent, callee) {
                Ok(this) => this,
                Err(error) => {
                    if let Some(scratch) = activation.take() {
                        self.restore_activation(agent, scratch);
                    }
                    return Err(error);
                }
            }
        };
        let mut this_roots = crux::heap::RootScope::new();
        this_roots.root_value(this);
        let mut frame_derived_this: Option<Result<Value, JsError>> = None;
        let function_value = Value::Function(function);
        let old_env = environment;
        let function_env = crate::env::new_function_environment(
            Some(old_env),
            function_value,
            *callee,
            this_mode == crate::function::ThisMode::Lexical,
        );
        let caller_script_or_module = agent
            .running_context()
            .ok()
            .and_then(|context| context.script_or_module.clone());
        let script_or_module = declaring_script_or_module.or(caller_script_or_module);
        let source = parse_text.or_else(|| {
            agent
                .running_context()
                .ok()
                .and_then(|context| context.source.clone())
        });
        agent
            .roots
            .execution_context_stack
            .push(crate::context::ExecutionContext {
                function: Some(function_value),
                realm,
                script_or_module,
                lexical_environment: function_env,
                variable_environment: function_env,
                private_environment,
                source,
                annex_b_hoistable: Default::default(),
                arguments_object: Default::default(),
                position: None,
            });
        let result = (|| -> Result<Value, JsError> {
            if derived {
                // `this` stays uninitialized: a read before `super()` is a
                // ReferenceError (the FunctionEnv's uninitialized status).
            } else {
                function_env.bind_this_value(this)?;
                crate::function::initialize_instance_elements(agent, &this, &function_value)?;
            }
            crate::function::function_declaration_instantiation(
                agent,
                &function_value,
                &params,
                &body,
                this_mode,
                strict,
                args.slice(self),
                &function_env,
            )?;
            let completed = match &ir_for_run {
                Some(ir) => {
                    let body_env = agent.running_context()?.lexical_environment;
                    let scope = ir.scope.as_ref();
                    let vm_env = match scope {
                        Some(_) => {
                            agent.running_context_mut()?.lexical_environment = environment;
                            environment
                        }
                        None => body_env,
                    };
                    let base = self.stack.len();
                    if let Some(scope) = scope {
                        base.checked_add(scope.frame_size)
                            .filter(|end| *end <= self.stack_cap)
                            .ok_or_else(|| {
                                JsError::new(
                                    ErrorKind::RangeError,
                                    "Maximum call stack size exceeded".into(),
                                )
                            })?;
                    }
                    if control_free {
                        activation
                            .as_mut()
                            .expect("the activation is saved until the body runs")
                            .mark_env_swapped();
                    }
                    let saved_floor = if body_has_tail {
                        Some(self.install_nested_floor(base))
                    } else {
                        None
                    };
                    let (carved_frame, hidden_frames) = match scope {
                        Some(scope) => (
                            Some(self.carve_frame_activation(
                                scope,
                                args.frame_args(),
                                Some(this),
                                derived,
                                Some(*callee),
                                true,
                            )),
                            None,
                        ),
                        None => {
                            let hidden = std::mem::take(&mut self.frames);
                            let offset = self.legacy_frame_offset;
                            self.legacy_frame_offset = 0;
                            (None, Some((hidden, offset)))
                        }
                    };
                    if scope.is_none() {
                        self.activation.legacy_args = FrameArgsLoc::None;
                    }
                    self.activation.pause_ok = false;
                    self.activation.lexical_env = vm_env;
                    self.env_stack.reset(vm_env);
                    self.activation.body_context = scope.map(|_| environment);
                    self.activation.current_function = Some(function_value);
                    self.activation.strict = strict;
                    let outcome = self.start(agent, ir);
                    if derived && let Some(scope) = scope {
                        let resolved = self.initialized_derived_this(scope.this_slot);
                        if let Ok(value) = &resolved {
                            this_roots.root_value(*value);
                        }
                        frame_derived_this = Some(resolved);
                    }
                    if let Some(previous) = saved_floor {
                        self.nested_floor = previous;
                    }
                    match carved_frame {
                        Some(_) => {
                            let popped = self.pop_frame();
                            // A tail-call replacement inside the body may have
                            // replaced the activation's frame (at the preserve
                            // floor, possibly shifted by copied arguments) with
                            // a different slot count.
                            debug_assert!(
                                popped.is_some(),
                                "the activation frame was not on top at exit"
                            );
                        }
                        None => {
                            let (hidden, offset) = hidden_frames.expect("a hidden frame stack");
                            self.frames = hidden;
                            self.legacy_frame_offset = offset;
                        }
                    }
                    if control_free {
                        if semantic {
                            self.clear_control_state();
                        } else {
                            self.list_stack.clear();
                        }
                    }
                    self.restore_activation(
                        agent,
                        activation
                            .take()
                            .expect("the activation is saved until the body runs"),
                    );
                    match outcome {
                        Ok(VmOutcome::Completed(completion)) => {
                            crate::eval::dispose_env_resources(agent, &body_env, Ok(completion))?
                        }
                        Ok(VmOutcome::Suspended(_)) => {
                            return Err(JsError::new(
                                ErrorKind::TypeError,
                                "constructor body suspended unexpectedly".into(),
                            ));
                        }
                        Ok(VmOutcome::TailCall(_)) => {
                            return Err(JsError::new(
                                ErrorKind::TypeError,
                                "tail call escaped the driver".into(),
                            ));
                        }
                        Ok(VmOutcome::Call) => {
                            return Err(JsError::new(
                                ErrorKind::TypeError,
                                "withdrawn call escaped the driver".into(),
                            ));
                        }
                        Ok(VmOutcome::Paused(_)) => {
                            return Err(JsError::new(
                                ErrorKind::TypeError,
                                "constructor body paused unexpectedly".into(),
                            ));
                        }
                        Err(error) => {
                            if agent.pause_in_flight() {
                                return Err(error);
                            }
                            return Err(crate::function::body_error_after_disposal(
                                agent, &body_env, error,
                            ));
                        }
                    }
                }
                None => crate::eval::eval_statement_list(agent, &body.stmts, strict)?,
            };
            let mut bound_this = || -> Result<Value, JsError> {
                match frame_derived_this.take() {
                    Some(result) => result,
                    None => function_env.get_this_binding(),
                }
            };
            match completed {
                Completion::Return(value) => match value.kind() {
                    ValueKind::Object(_) | ValueKind::Function(_) => Ok(value),
                    _ if derived => {
                        if matches!(value.kind(), ValueKind::Undefined) {
                            bound_this()
                        } else {
                            Err(derived_bad_return())
                        }
                    }
                    _ => Ok(this),
                },
                Completion::Normal(_) | Completion::Empty => {
                    if derived {
                        bound_this()
                    } else {
                        Ok(this)
                    }
                }
                Completion::Throw(value) => Err(crate::flow::uncaught_error(value)),
                Completion::Break { .. } | Completion::Continue { .. } => Err(JsError::new(
                    ErrorKind::SyntaxError,
                    "Illegal break/continue statement".into(),
                )),
            }
        })();
        if let Some(scratch) = activation.take() {
            self.restore_activation(agent, scratch);
        }
        agent.roots.execution_context_stack.pop();
        result.map(Some)
    }

    /// Perform a call recorded by [`Vm::fast_call_core`] and land its result
    /// exactly as the in-place path would: read the arguments off the stack,
    /// run the recorded callable, then replace the call site (`below` values
    /// under the arguments) with the result.
    fn complete_call(&mut self, agent: &mut Agent, pending: PendingCall) -> Result<(), JsError> {
        let (this, arg_start, argc, below) = match &pending {
            PendingCall::Function {
                this,
                arg_start,
                argc,
                below,
                ..
            }
            | PendingCall::Handler {
                this,
                arg_start,
                argc,
                below,
                ..
            }
            | PendingCall::Native {
                this,
                arg_start,
                argc,
                below,
                ..
            } => (*this, *arg_start, *argc, *below),
        };
        let result = match pending {
            // C3a: a certified callee runs as a nested frame on this Vm; every
            // other callable takes the pooled-Vm funnel.
            PendingCall::Function { callee, .. } => {
                // A callee that will run on a `Vm` of its own can be resumed by
                // the host, so this activation declares it parkable: the ticket
                // is the whole of that declaration, and only a session's
                // parkable activation ever sets one (`.pause_ok` is false in
                // every other run, including the nested lane's).
                let resumable = self.activation.pause_ok && agent.pause_resumable_callee(&callee);
                if resumable {
                    agent.set_pause_ticket(true);
                }
                let run = match self
                    .run_certified_call_nested(agent, &callee, this, arg_start, argc)
                {
                    Ok(Some(value)) => Ok(value),
                    Ok(None) => match self.run_nested_call(agent, &callee, this, arg_start, argc) {
                        Ok(Some(value)) => Ok(value),
                        Ok(None) => {
                            let args = &self.stack[arg_start..arg_start + argc];
                            crate::call_census::mark_call_origin(
                                crate::call_census::ORIGIN_VM_FALLBACK,
                            );
                            crate::function::call_inner(agent, &callee, this, args)
                        }
                        Err(error) => Err(error),
                    },
                    Err(error) => Err(error),
                };
                if resumable {
                    agent.clear_pause_ticket();
                }
                run
            }
            PendingCall::Handler { handler, .. } => {
                let args = &self.stack[arg_start..arg_start + argc];
                handler(agent, &this, args)
            }
            PendingCall::Native { callee, .. } => {
                let args = &self.stack[arg_start..arg_start + argc];
                match callee.kind() {
                    ValueKind::Function(function) => match &function.kind {
                        crux::function::FunctionKind::Builtin {
                            call: Some(native), ..
                        } => native(agent as *mut Agent as *mut (), &this, args),
                        _ => {
                            crate::call_census::mark_call_origin(
                                crate::call_census::ORIGIN_VM_FALLBACK,
                            );
                            crate::function::call_inner(agent, &callee, this, args)
                        }
                    },
                    _ => {
                        crate::call_census::mark_call_origin(
                            crate::call_census::ORIGIN_VM_FALLBACK,
                        );
                        crate::function::call_inner(agent, &callee, this, args)
                    }
                }
            }
        };
        // A stop below this call: the activation parks with its call site, and
        // the marker continues outwards. The stack is left as it is, because
        // the callee's result does not exist yet.
        if agent.pause_in_flight() {
            self.set_pause_site(arg_start, below);
            return result.map(|_| ());
        }
        self.stack.truncate(arg_start - below);
        self.stack.push(result?);
        Ok(())
    }

    /// Park-safe view of the call site: the activation's own result lands
    /// where the call's did (`complete_call`'s truncate-and-push).
    pub(crate) fn take_pause_site(&mut self) -> Option<PauseSite> {
        self.cold_mut().and_then(|cold| cold.pause_site.take())
    }

    /// Land a resumed call's result at the call site it was performing.
    pub(crate) fn land_call_result(&mut self, site: PauseSite, value: Value) {
        self.stack.truncate(site.arg_start - site.below);
        self.stack.push(value);
    }

    /// Hand a resumed activation the throw its callee produced, for the driver
    /// to route through the handler table as a throwing call's error is.
    pub(crate) fn set_pending_throw(&mut self, error: JsError) {
        self.ensure_cold().pending_throw = Some(error);
    }

    /// Remember the call site a stop below this activation interrupted, so the
    /// level this activation parks can deliver the callee's result into it.
    pub(crate) fn set_pause_site(&mut self, arg_start: usize, below: usize) {
        self.ensure_cold().pause_site = Some(PauseSite { arg_start, below });
    }

    /// Whether a call record is waiting to be performed — a step withdrew an
    /// activation (`fast_call_core`) and a driver must complete it. The JIT's
    /// synchronous call helpers test this before
    /// [`complete_pending_call`](Self::complete_pending_call), whose `Option`
    /// move they would otherwise pay on every call, including the common one
    /// where an engine builtin ran in place and withdrew nothing.
    #[inline]
    pub(crate) fn has_pending_call(&self) -> bool {
        self.pending_call.is_some()
    }

    /// Complete a record still on the Vm: a caller that performs a call
    /// synchronously in its own (small) frame — the JIT's call helpers and the
    /// builtin leaf fallback. A no-op when no call was withdrawn; callers on a
    /// hot path test [`has_pending_call`](Self::has_pending_call) first.
    pub(crate) fn complete_pending_call(&mut self, agent: &mut Agent) -> Result<(), JsError> {
        match self.pending_call.take() {
            Some(pending) => self.complete_call(agent, pending),
            None => Ok(()),
        }
    }

    /// The `LoadIdent` read (Cut 36 mirror): with a clean chain (the context
    /// env IS the global env, and an env-constant body adds no envs mid-run)
    /// the name resolves at the global env — serve the warmed global-value cell
    /// directly, else fall back to the full resolve. The resolve warms the cell
    /// when it lands on a global-object data property, so a hot loop's second
    /// read hits the native load. Shared with the fused `CallFastIdent` callee
    /// read so the two cannot drift.
    pub(crate) fn load_ident_value(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
        env_constant: bool,
    ) -> Result<Value, JsError> {
        if env_constant
            && self.activation.globals_unshadowed
            && let Some(value) = self.try_global_cell_read(agent, name)
        {
            return Ok(value);
        }
        let reference = crate::context::resolve_binding_atom(agent, name, self.activation.strict)?;
        let value = crate::context::get_value(agent, &reference)?;
        if env_constant
            && self.activation.globals_unshadowed
            && let crate::context::ReferenceBase::Environment(env) = &reference.base
            && let EnvRecord::Global(global_env) = &**env
        {
            // The JIT's `load_ident` warm gate: a global-object binding
            // (var/function/undeclared) records with its property slot; a
            // declarative binding (a top-level `let`/`const`/`class`) records
            // its binding-vector index, and the global env bumps the object's
            // generation on every declarative mutation, which is what
            // invalidates it.
            let name_string = crux::lookup(name);
            if env.has_lexical_declaration(&name_string) {
                if let Some(index) = global_env.declarative.index_of(&name_string) {
                    self.warm_global_cell(agent, name, value, Some(index));
                }
            } else {
                self.warm_global_cell(agent, name, value, None);
            }
        }
        Ok(value)
    }

    fn run_inner_inner(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
    ) -> Result<VmOutcome, JsError> {
        let mut no_work = None;
        self.run_inner_inner_work(agent, body, &mut no_work)
    }

    fn run_inner_inner_work(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        // Core-JIT admission work for a leaf body running through the Step
        // interpreter under `SLAG_IR=core SLAG_CORE_JIT=1`; `None` everywhere
        // else, so the default Step path does no extra work.
        core_work: &mut Option<super::core_body::CoreWorkGuard<'_>>,
    ) -> Result<VmOutcome, JsError> {
        debug_assert!(
            self.pending_call.is_none(),
            "a withdrawn call must be performed before the next body step"
        );
        // Tier-up accounting is a register value, not a `Vm` field: without a
        // JIT cache there is nothing to tier into, and a `--jitless` back edge
        // must not touch memory for it. Read once per activation; the hook
        // cannot change during a run.
        let track_work = agent.jit_hook.is_some();
        let work_step = body.steps.len().clamp(1, u32::MAX as usize) as u32;
        let work_limit = if track_work {
            crate::jit::work_threshold_for(work_step as usize)
        } else {
            0
        };
        loop {
            let steps = &body.steps;
            let step = match steps.get(self.activation.ip) {
                Some(step) => step,
                None => {
                    // Fell off the end: the body completes with the
                    // statement-list completion — empty when the last
                    // statement produced no value.
                    return Ok(VmOutcome::Completed(
                        if self.activation.completion_is_empty {
                            Completion::Empty
                        } else {
                            Completion::Normal(self.activation.completion)
                        },
                    ));
                }
            };
            self.activation.ip += 1;
            crate::step_stats::count_step(step);
            // Steps that read the running context (resolve_binding, member
            // helpers, closure creation) see the VM's lexical environment
            // through the context; the sync is skipped when it has not
            // changed since the last step (an `Rc` pointer comparison). A
            // certified body's env is constant (every binding is a frame
            // slot, no `with`/`try`/`switch`/`for-in`/`for-of`/`using`), so
            // the whole sync is skipped for it.
            if !body.env_constant
                && let Ok(mut context) = agent.running_context_mut()
                && !Handle::ptr_eq(context.lexical_environment, self.activation.lexical_env)
            {
                context.lexical_environment = self.activation.lexical_env
            }
            match step {
                Step::LoadIdent { name } => {
                    let value = self.load_ident_value(agent, *name, body.env_constant)?;
                    self.stack.push(value);
                }
                Step::LoadLocal { slot } => {
                    let value = *self.frame_get(*slot);
                    if value.is_uninitialized() {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        ));
                    }
                    self.stack.push(value);
                }
                Step::FusedStoreLocal { slot } => {
                    let value = self.pop();
                    if self.frame_get(*slot).is_uninitialized() {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        ));
                    }
                    *self.frame_get_mut(*slot) = value;
                    self.activation.completion = value;
                    self.activation.completion_is_empty = false;
                }
                Step::InitLocal { slot } => {
                    let value = self.pop();
                    *self.frame_get_mut(*slot) = value;
                }
                Step::UpdateLocal { slot, op, prefix } => {
                    let old = *self.frame_get(*slot);
                    if old.is_uninitialized() {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        ));
                    }
                    let (old_numeric, new) = update_value(agent, op, &old)?;
                    *self.frame_get_mut(*slot) = new;
                    self.stack.push(if *prefix { new } else { old_numeric });
                }
                Step::Push(value) => self.stack.push(*value),
                Step::PushConst(index) => {
                    // The pooled literal is a `Copy` `Value` boxed once per
                    // body (traced by the body), not a fresh box per
                    // evaluation.
                    let value = body
                        .consts
                        .get(*index as usize)
                        .copied()
                        .unwrap_or(Value::Undefined);
                    self.stack.push(value);
                }
                Step::Pop => {
                    self.pop();
                }
                Step::Dup => {
                    let top = self.pop();
                    self.stack.push(top);
                    self.stack.push(top);
                }
                Step::Unary(op) => {
                    let operand = self.pop();
                    // A Number operand is not a GC edge, and no unary op
                    // allocates it away, so the root scope is skipped on the
                    // numeric path (it is only needed to preserve a heap
                    // operand across a ToPrimitive allocation).
                    let value = if skip_numeric_roots() && operand.as_number().is_some() {
                        crate::expr::eval_unary_value(agent, op, operand)?
                    } else {
                        let mut roots = crux::heap::RootScope::new();
                        roots.root_value(operand);
                        crate::expr::eval_unary_value(agent, op, operand)?
                    };
                    self.stack.push(value);
                }
                Step::Binary(op) => {
                    let right = self.pop();
                    let left = self.pop();
                    let value = if skip_numeric_roots()
                        && left.as_number().is_some()
                        && right.as_number().is_some()
                    {
                        // Two Numbers are not GC edges and the numeric op
                        // allocates nothing; ToPrimitive/ToString (the reason
                        // for the root scope) cannot run.
                        Self::binary_inline(agent, *op, &left, &right)?
                    } else {
                        let mut roots = crux::heap::RootScope::new();
                        roots.root_value(left);
                        roots.root_value(right);
                        Self::binary_inline(agent, *op, &left, &right)?
                    };
                    self.stack.push(value);
                }
                Step::BinaryImm { op, imm } => {
                    let left = self.pop();
                    // A Number left operand is not a GC edge, and the imm op
                    // allocates nothing, so the root scope is skipped on that
                    // path (it only preserves a heap operand across the
                    // ToPrimitive the general evaluator can run). The
                    // number-number arithmetic shape inlines `imm_binary_inline`
                    // — the general evaluator adds a call for no semantic gain.
                    let value = match left.as_number() {
                        Some(num) if skip_numeric_roots() => {
                            match imm_binary_inline(*op, num, *imm) {
                                Some(value) => value,
                                None => crate::expr::apply_binary(
                                    agent,
                                    *op,
                                    &left,
                                    &Value::Number(*imm),
                                )?,
                            }
                        }
                        _ => {
                            let mut roots = crux::heap::RootScope::new();
                            roots.root_value(left);
                            if let Some(num) = left.as_number() {
                                match imm_binary_inline(*op, num, *imm) {
                                    Some(value) => value,
                                    None => crate::expr::apply_binary(
                                        agent,
                                        *op,
                                        &left,
                                        &Value::Number(*imm),
                                    )?,
                                }
                            } else {
                                crate::expr::apply_binary(agent, *op, &left, &Value::Number(*imm))?
                            }
                        }
                    };
                    self.stack.push(value);
                }
                Step::GetMemberName { name } => {
                    let object = self.pop();
                    body.record_member_read(self.activation.ip - 1, Self::member_read_map(&object));
                    let value = self.get_member_name(agent, object, *name)?;
                    body.record_member_read_type(
                        self.activation.ip - 1,
                        value.as_number().is_some(),
                    );
                    self.stack.push(value);
                }
                Step::AssignMemberName { name, op } => {
                    let value = self.pop();
                    let old = if is_compound_assign(op) {
                        Some(self.pop())
                    } else {
                        None
                    };
                    let object = self.pop();
                    if is_nullish(&object) {
                        return Err(nullish_error("Cannot set properties of null"));
                    }
                    self.assign_member(
                        agent,
                        object,
                        PropertyKeyName::Name(*name),
                        old,
                        value,
                        *op,
                    )?;
                }
                Step::CallFast {
                    argc,
                    direct_eval,
                    span,
                } => {
                    self.set_site(agent, *span);
                    let argc = *argc as usize;
                    let n = self.stack.len();
                    if n > argc {
                        let callee = self.stack[n - argc - 1];
                        self.record_call_site(agent, body, &callee);
                    }
                    self.do_call_fast(agent, argc, *direct_eval)?;
                    if let Some(outcome) = self.withdrawn_call_outcome() {
                        return Ok(outcome);
                    }
                }
                Step::CallIntrinsic { kind, argc, span } => {
                    self.set_site(agent, *span);
                    if !self.do_call_intrinsic(agent, *kind, *argc as usize)? {
                        self.do_call_fast(agent, *argc as usize, false)?;
                    }
                    if let Some(outcome) = self.withdrawn_call_outcome() {
                        return Ok(outcome);
                    }
                }
                Step::CallApply { argc, kind, span } => {
                    self.set_site(agent, *span);
                    self.do_call_apply(agent, *argc as usize, *kind)?;
                    if let Some(outcome) = self.withdrawn_call_outcome() {
                        return Ok(outcome);
                    }
                }
                Step::ObjectFast { names } => {
                    // Cut 72: the whole-literal fast create — the N value
                    // expressions already pushed (in source order) and this
                    // step pops them, creates the object on the pre-forked
                    // shape, and adopts the fields (the values are
                    // unobservable until the object escapes). The fused
                    // create is shared with the JIT's `object_fast` helper
                    // (see `object_fast_create`).
                    let n = names.len();
                    let base = self.stack.len() - n;
                    let object = object_fast_create(agent, names, &self.stack[base..base + n])?;
                    self.stack.truncate(base);
                    self.stack.push(object);
                }
                Step::ArgsBase => {
                    self.args_base_stack.push(self.args.len());
                }
                Step::ArgsPush => {
                    let value = self.pop();
                    self.args.push(value);
                }
                Step::EnterTry { handler } => {
                    self.try_stack.push(TryFrame {
                        handler: *handler,
                        saved_env: self.activation.lexical_env,
                        env_depth: self.env_stack.len(),
                        saved_strict: self.activation.strict,
                    });
                }
                Step::Exit { after } => {
                    match self.control_transfer(agent, body, Ctl::Normal { after: *after })? {
                        CtlResult::Continue => continue,
                        CtlResult::Done(outcome) => return Ok(outcome),
                    }
                }
                Step::ForInNext { done, back } => {
                    let Some(state) = self.for_in_stack.last_mut() else {
                        return Err(JsError::new(
                            ErrorKind::SyntaxError,
                            "ForInNext without a for-in".into(),
                        ));
                    };
                    if state.fast && state.base.generation.get() == state.base_generation {
                        // The base is an ordinary/array object and has not
                        // structurally changed since the keys were enumerated
                        // (any delete/define/attr flip bumps the generation), so
                        // every remaining level-0 key is still an own enumerable
                        // property — yield it without the per-key check.
                        if state.index < state.keys.len() {
                            let key = state.keys[state.index].1;
                            state.index += 1;
                            self.stack.push(key);
                            self.activation.ip = *back;
                        } else {
                            self.for_in_stack.pop();
                            self.activation.ip = *done;
                        }
                    } else {
                        let mut pushed = false;
                        while state.index < state.keys.len() {
                            let (_, key) = state.keys[state.index];
                            state.index += 1;
                            // A key deleted during enumeration is skipped (spec
                            // EnumerateObjectProperties step 5.a.v).
                            if crate::eval::for_in_key_still_visited(&state.base, &key)? {
                                self.stack.push(key);
                                pushed = true;
                                break;
                            }
                        }
                        if pushed {
                            // Cut 35 slice 18: continue at the do-while body
                            // start (no back-jump per iteration).
                            self.activation.ip = *back;
                        } else {
                            self.for_in_stack.pop();
                            self.activation.ip = *done;
                        }
                    }
                }
                Step::ForOfNextBindLocal {
                    slot, done, back, ..
                } => {
                    self.for_of_next(agent, *done, *back, ForOfNextTarget::Slot(*slot))?;
                }
                Step::ForOfBindLocal { slot } => {
                    let value = self.pop();
                    *self.frame_get_mut(*slot) = value;
                }
                Step::SwitchDisc => {
                    let disc = self.pop();
                    self.activation.switch_disc = disc;
                    self.activation.switch_disc_set = true;
                }
                Step::SwitchTest { case } => {
                    let test = self.pop();
                    if !self.activation.switch_disc_set {
                        return Err(JsError::new(
                            ErrorKind::SyntaxError,
                            "SwitchTest without a discriminant".into(),
                        ));
                    }
                    if crux::ops::is_strictly_equal(&self.activation.switch_disc, &test) {
                        self.activation.ip = *case;
                    }
                }
                Step::SetCompletion => {
                    let value = self.pop();
                    self.activation.completion = value;
                    self.activation.completion_is_empty = false;
                }
                Step::ResetCompletion => {
                    self.activation.completion = Value::Undefined;
                    self.activation.completion_is_empty = true;
                }
                Step::NormalizeCompletion => {
                    if self.activation.completion_is_empty {
                        self.activation.completion = Value::Undefined;
                        self.activation.completion_is_empty = false;
                    }
                }
                Step::ListBegin => {
                    self.list_stack.push((
                        self.activation.completion,
                        self.activation.completion_is_empty,
                    ));
                    self.activation.completion = Value::Undefined;
                    self.activation.completion_is_empty = true;
                }
                Step::ListEnd => {
                    if let Some((value, empty)) = self.list_stack.pop()
                        && self.activation.completion_is_empty
                    {
                        self.activation.completion = value;
                        self.activation.completion_is_empty = empty;
                    }
                }
                Step::Jump(target) => {
                    // GC-5 safe point: a backward jump is a loop back-edge —
                    // pace the collection trigger on the allocation budget
                    // (a live-count read is too expensive per iteration).
                    if *target < self.activation.ip {
                        if agent.is_terminating() {
                            return Err(crate::agent::termination_error());
                        }
                        if crux::heap::allocation_budget_exceeded() {
                            agent.maybe_collect();
                        }
                        if track_work {
                            self.note_loop_work(body, work_limit, work_step);
                        }
                        if let Some(work) = core_work.as_mut() {
                            work.note_back_edge();
                        }
                    }
                    self.activation.ip = *target
                }
                Step::JumpIfFalse(target) => {
                    let value = self.pop();
                    if !truthy(&value) {
                        if *target < self.activation.ip {
                            if track_work {
                                self.note_loop_work(body, work_limit, work_step);
                            }
                            if let Some(work) = core_work.as_mut() {
                                work.note_back_edge();
                            }
                        }
                        self.activation.ip = *target;
                    }
                }
                Step::FastLoopHead {
                    var,
                    op,
                    limit,
                    inc,
                    body_start,
                    after,
                } => {
                    // GC-5 safe point: the fused canonical loop head is the
                    // loop's back-edge (increment + re-test + jump back) —
                    // pace the collection trigger on the allocation budget.
                    if agent.is_terminating() {
                        return Err(crate::agent::termination_error());
                    }
                    if crux::heap::allocation_budget_exceeded() {
                        agent.maybe_collect();
                    }
                    // The head is the loop's back edge: one executed iteration.
                    if track_work {
                        self.note_loop_work(body, work_limit, work_step);
                    }
                    if let Some(work) = core_work.as_mut() {
                        work.note_back_edge();
                    }
                    // The fused canonical loop head: increment, re-test, and
                    // jump back (or out) in one dispatch — the body dispatches
                    // inline in the main loop.
                    self.fast_loop_inc(agent, *var, *inc)?;
                    if !self.fast_loop_test(agent, *var, *op, *limit)? {
                        self.activation.ip = *after;
                    } else {
                        self.activation.ip = *body_start;
                    }
                }
                Step::RunRegBody { ops } => {
                    // The register body addresses the current frame (the
                    // script's inline frame — `leaf_frame_base` is `None`
                    // here, so `frame_get` uses the `Frame`) and truncates
                    // its transient stack use. Since Cut 35 slice 21 the
                    // loop counter lives in the dedicated `loop_counter`
                    // field (the ops clobber the accumulator freely; a
                    // counter-reading body's `LoadCounter` reads the
                    // field), so no save/restore or entry push is needed.
                    // The body's completion is discarded — the loop
                    // machinery owns the loop's completion — but a throwing
                    // op (TDZ, a setter, a coercion) propagates after the
                    // truncate, like a throwing leaf.
                    //
                    // A call op inside the run withdraws the activation and
                    // hands it to the driver, so the call takes the same
                    // driver lane a call STEP takes (rather than the nested
                    // activation `complete_call` would run); the recorded op
                    // resumes the run when the frame pops.
                    let start = self.activation.reg_resume.take();
                    if start.is_some() {
                        // The driver landed the call's result on the stack,
                        // where the call op would have left it in `acc`.
                        self.activation.acc = self.pop();
                    }
                    let stack_len = self.stack.len();
                    match self.run_leaf_ops::<true, false>(
                        agent,
                        ops,
                        start.unwrap_or(0) as usize,
                        None,
                        None,
                    ) {
                        Ok(_) if self.activation.reg_resume.is_some() => {
                            // Re-enter this step on resume: the same-stack
                            // frame's scratch restores the ip, and the record
                            // resumes the ops at its op.
                            self.activation.ip -= 1;
                            return Ok(VmOutcome::Call);
                        }
                        Ok(_) => self.stack.truncate(stack_len),
                        Err(error) => {
                            self.stack.truncate(stack_len);
                            return Err(error);
                        }
                    }
                }
                Step::PushAcc => {
                    // Cut 35 slice 21: the fused loop counter lives in the
                    // dedicated `loop_counter` field, not the accumulator;
                    // slice 22 made the field an f64, so the stack value is
                    // a Number wrap.
                    self.stack.push(Value::Number(self.activation.loop_counter));
                }
                Step::LoadContextSlot { depth, index } => {
                    // Cut 3 continuation: the certified body's capture
                    // context (its lexical environment outside a
                    // per-iteration loop, where the lexical env holds only
                    // the loop head names); `depth` resolves an enclosing
                    // certified body's context along the chain.
                    let env = self.context_chain_env(*depth)?;
                    let value = context_env(&env).slot_value(*index);
                    match value {
                        Some(value) => self.stack.push(value),
                        None => {
                            return Err(JsError::new(
                                ErrorKind::ReferenceError,
                                "Cannot access a binding before initialization".into(),
                            ));
                        }
                    }
                }
                Step::JumpIfTrueKeep(target) => {
                    let value = self.pop();
                    if truthy(&value) {
                        self.stack.push(value);
                        self.activation.ip = *target;
                    } else {
                        self.stack.push(value);
                    }
                }
                Step::Break { target } => {
                    match self.control_transfer(agent, body, Ctl::Break { target: *target })? {
                        CtlResult::Continue => continue,
                        CtlResult::Done(outcome) => return Ok(outcome),
                    }
                }
                Step::Return => {
                    let value = self.pop();
                    match self.control_transfer(agent, body, Ctl::Return { value })? {
                        CtlResult::Continue => continue,
                        CtlResult::Done(outcome) => return Ok(outcome),
                    }
                }
                step @ (Step::AsyncForOfClose
                | Step::AsyncForOfBegin { .. }
                | Step::AsyncForOfNext
                | Step::AsyncForOfTest { .. }
                | Step::AsyncForOfBind { .. }
                | Step::AsyncForOfRestore) => match self.cold_async_(agent, body, step)? {
                    StepControl::Next => {}
                    StepControl::Outcome(outcome) => return Ok(outcome),
                },
                step @ (Step::Call { .. }
                | Step::TailCallFast { .. }
                | Step::TailCall { .. }
                | Step::TailCallFastGlobal { .. }
                | Step::TailCallFastSlot { .. }
                | Step::TailCallSelf { .. }
                | Step::TailCallSelfCheck { .. }
                | Step::TailCallSelfVector
                | Step::TailCallSelfCheckVector
                | Step::CallFastGlobal { .. }
                | Step::CallFastSlot { .. }
                | Step::CallFastIdent { .. }
                | Step::CallFastSlotStore { .. }
                | Step::CallFastGlobalStore { .. }
                | Step::Construct { .. }
                | Step::ConstructFast { .. }
                | Step::ImportCall { .. }) => match self.cold_call(agent, body, step)? {
                    StepControl::Next => {}
                    StepControl::Outcome(outcome) => return Ok(outcome),
                },
                step @ (Step::GetSuperComputedKeep
                | Step::GetSuperName { .. }
                | Step::GetSuperComputed
                | Step::GetSuperKeyComputed
                | Step::SuperThisCheck
                | Step::GetPrivate { .. }
                | Step::GetSuperBase
                | Step::AssignSuperName { .. }
                | Step::AssignSuperComputed { .. }
                | Step::AssignPrivate { .. }
                | Step::ResolvePrivateRef { .. }
                | Step::ResolveSuperRefName { .. }
                | Step::ResolveSuperRefComputed
                | Step::UpdateSuperName { .. }
                | Step::UpdateSuperComputed { .. }
                | Step::UpdatePrivate { .. }
                | Step::DeleteSuper
                | Step::PrivateIn { .. }
                | Step::PushSuperCtor
                | Step::SuperCall
                | Step::ClassBegin { .. }
                | Step::ClassHeritage
                | Step::ClassKeyToPropertyKey
                | Step::ClassFinish { .. }) => match self.cold_class(agent, body, step)? {
                    StepControl::Next => {}
                    StepControl::Outcome(outcome) => return Ok(outcome),
                },
                step @ (Step::Destructure { .. }
                | Step::DestructureBegin
                | Step::DestructureNext
                | Step::DestructureUndef { .. }
                | Step::DestructureRest
                | Step::DestructureObjCoercible
                | Step::DestructureObjKey { .. }
                | Step::DestructureObjKeyComputed
                | Step::DestructureObjKeyStore
                | Step::DestructureObjKeyGet
                | Step::DestructureObjRest { .. }
                | Step::DestructureClose
                | Step::DestructureObjEnd) => match self.cold_destructure(agent, body, step)? {
                    StepControl::Next => {}
                    StepControl::Outcome(outcome) => return Ok(outcome),
                },
                step @ (Step::Yield { .. }
                | Step::YieldStarBegin
                | Step::YieldStarNext { .. }
                | Step::YieldStarResume { .. }
                | Step::AsyncYieldStarBegin
                | Step::AsyncYieldStarNext { .. }
                | Step::AsyncYieldStarInspect { .. }
                | Step::AsyncYieldStarResume { .. }) => {
                    match self.cold_generator(agent, body, step)? {
                        StepControl::Next => {}
                        StepControl::Outcome(outcome) => return Ok(outcome),
                    }
                }
                step @ (Step::ForInBegin { .. }
                | Step::ForInBind { .. }
                | Step::ForInRestore
                | Step::ForOfBegin { .. }
                | Step::ForOfNext { .. }
                | Step::ForOfBind { .. }
                | Step::ForOfBindGlobal { .. }
                | Step::ForOfRestore
                | Step::ForOfClose) => match self.cold_iteration(agent, body, step)? {
                    StepControl::Next => {}
                    StepControl::Outcome(outcome) => return Ok(outcome),
                },
                step @ (Step::RegExpLiteral { .. }
                | Step::TaggedTemplate(..)
                | Step::TailTaggedTemplate(..)
                | Step::ArrayBegin
                | Step::ArrayElement
                | Step::ArraySpread
                | Step::ArrayHole
                | Step::ArrayEnd
                | Step::ArrayFast { .. }
                | Step::ObjectBegin
                | Step::ObjectInitName { .. }
                | Step::ObjectInitComputed { .. }
                | Step::ObjectKeyToPropertyKey
                | Step::ObjectMethodName { .. }
                | Step::ObjectMethodComputed { .. }
                | Step::ObjectAccessorName { .. }
                | Step::ObjectAccessorComputed { .. }
                | Step::ObjectSpread
                | Step::TypedArrayLengthHoist { .. }) => {
                    match self.cold_literal(agent, body, step)? {
                        StepControl::Next => {}
                        StepControl::Outcome(outcome) => return Ok(outcome),
                    }
                }
                step @ (Step::DebugCheck { .. }
                | Step::StoreLocal { .. }
                | Step::FusedStoreGlobal { .. }
                | Step::LoadGlobal { .. }
                | Step::StoreGlobal { .. }
                | Step::ResolveIdentStore { .. }
                | Step::StoreIdent { .. }
                | Step::Inc { .. }
                | Step::Dec { .. }
                | Step::UpdateGlobal { .. }
                | Step::IncGlobal { .. }
                | Step::DecGlobal { .. }
                | Step::CreateFunction { .. }
                | Step::CreateArrow { .. }
                | Step::NewTarget
                | Step::Dup2
                | Step::GetMemberComputed
                | Step::GetMemberComputedKeep
                | Step::ThisValue
                | Step::AssignIdent { .. }
                | Step::AssignMemberComputed { .. }
                | Step::ResolveVarIdent { .. }
                | Step::ResolveMemberRefComputed
                | Step::PutVarReference
                | Step::PopVarReference
                | Step::GetVarReference
                | Step::GetVarReferenceThis
                | Step::PutVarReferenceOp { .. }
                | Step::UpdateVarReference { .. }
                | Step::UsingInit { .. }
                | Step::SetChainShort
                | Step::ClearChainShort
                | Step::JumpIfChainShort(..)
                | Step::UpdateIdent { .. }
                | Step::UpdateMemberComputed { .. }
                | Step::DeleteIdent { .. }
                | Step::DeleteMemberComputed
                | Step::TypeofTop
                | Step::TypeofIdent { .. }
                | Step::PushStr(..)
                | Step::TemplateSub
                | Step::TemplateJoin { .. }
                | Step::ArgsSpread
                | Step::SaveCompletion { .. }
                | Step::RestoreCompletion { .. }
                | Step::FusedCompoundLocal { .. }
                | Step::JumpIfLtImm { .. }
                | Step::JumpIfEqImm { .. }
                | Step::JumpIfNeqImm { .. }
                | Step::JumpIfLeImm { .. }
                | Step::JumpIfGtImm { .. }
                | Step::JumpIfGeImm { .. }
                | Step::JumpIfLtGlobalImm { .. }
                | Step::JumpIfLeGlobalImm { .. }
                | Step::JumpIfGtGlobalImm { .. }
                | Step::JumpIfGeGlobalImm { .. }
                | Step::JumpIfRelLimit { .. }
                | Step::HoistMemberGuard { .. }
                | Step::HoistGlobalGuard { .. }
                | Step::BuilderBind { .. }
                | Step::BuilderStore { .. }
                | Step::PopAcc
                | Step::IncAcc
                | Step::DecAcc
                | Step::StoreContextSlot { .. }
                | Step::InitContextSlot { .. }
                | Step::UpdateContextSlot { .. }
                | Step::JumpIfTrue(..)
                | Step::JumpIfFalseKeep(..)
                | Step::JumpIfNullishKeep(..)
                | Step::JumpIfNotNullishKeep(..)
                | Step::InvalidAssignmentTarget
                | Step::Await { .. }
                | Step::ImportMeta) => {
                    match self.cold_misc(
                        agent, body, step, track_work, work_limit, work_step, core_work,
                    )? {
                        StepControl::Next => {}
                        StepControl::Outcome(outcome) => return Ok(outcome),
                    }
                }
                step @ (Step::ScriptGlobalFlush { .. }
                | Step::ScriptGlobalReload { .. }
                | Step::FunctionDecl { .. }
                | Step::FunctionDeclInit { .. }
                | Step::DeclInit { .. }
                | Step::ResolveMemberRefName { .. }
                | Step::SetFunctionName { .. }
                | Step::UpdateMemberName { .. }
                | Step::DeleteMemberName { .. }
                | Step::EnterBlock { .. }
                | Step::LeaveBlock
                | Step::EnterIterTdzEnv { .. }
                | Step::LeaveIterTdzEnv
                | Step::EnterWith
                | Step::PerIteration { .. }
                | Step::EnterPerIteration { .. }
                | Step::LoadPerIteration { .. }
                | Step::StorePerIteration { .. }
                | Step::UpdatePerIteration { .. }
                | Step::EnterLoopEnv { .. }
                | Step::FastLoopBind { .. }
                | Step::FastLoopStore { .. }
                | Step::CreateArguments { .. }) => match self.cold_scope(agent, body, step)? {
                    StepControl::Next => {}
                    StepControl::Outcome(outcome) => return Ok(outcome),
                },
                step @ (Step::CatchBind { .. }
                | Step::FinallyEnd
                | Step::Continue { .. }
                | Step::Throw { .. }) => match self.cold_tryctl(agent, body, step)? {
                    StepControl::Next => {}
                    StepControl::Outcome(outcome) => return Ok(outcome),
                },
            }
        }
    }

    /// Convert an internal error into a thrown value routed through the
    /// handler table.
    fn throw_error(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        error: JsError,
    ) -> Result<VmOutcome, JsError> {
        // Engine errors throw as real Error objects (spec ch. 17), matching
        // the interpreter path (`to_throwable`); the message string is the
        // fallback until the built-ins are installed.
        let value = match crate::builtins::error::to_throwable(agent, &error) {
            Ok(value) => value,
            Err(_) => error_message_value(&error),
        };
        // The core lane's ip indexes its instruction stream, so route through
        // the translated handler table while continuing the source body.
        let carrier;
        let route = if super::core_body::core_selected() {
            carrier = super::exec::carrier_for(body);
            &*carrier
        } else {
            body
        };
        match self.throw_machinery(agent, route, value)? {
            CtlResult::Continue => self.run_inner(agent, body),
            CtlResult::Done(outcome) => Ok(outcome),
        }
    }

    /// Begin disposing a scope's `using` resources in reverse order, folding
    /// each result into the completion (spec 9.4.3). When an async-dispose
    /// awaits, the driver suspends with `Suspension::Await`; `run_abrupt`
    /// resumes it with the settled value. Returns `Some(outcome)` when the
    /// VM run finished (the folded completion ended the body), `None` when
    /// the run continues from the current ip.
    pub(crate) fn start_scope_disposal(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        resources: Vec<crate::env::DisposableResource>,
        completion: Completion,
        resume: DisposalResume,
    ) -> Result<Option<VmOutcome>, JsError> {
        self.ensure_cold().pending_disposal = Some(PendingDisposal {
            resources,
            index: 0,
            completion,
            resume,
        });
        self.drive_pending_disposal(agent, body)
    }

    /// Drive the pending scope disposal: dispose the next resource, awaiting
    /// async-dispose results through the suspension machinery.
    fn drive_pending_disposal(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
    ) -> Result<Option<VmOutcome>, JsError> {
        loop {
            let Some(pending) = self.cold().and_then(|cold| cold.pending_disposal.as_ref()) else {
                return Ok(None);
            };
            if pending.index >= pending.resources.len() {
                let pending = self
                    .cold_mut()
                    .and_then(|cold| cold.pending_disposal.take())
                    .unwrap();
                let completion = pending.completion;
                return Ok(match pending.resume {
                    DisposalResume::ApplyCompletion => match completion {
                        Completion::Normal(value) => {
                            self.activation.completion = value;
                            None
                        }
                        Completion::Empty => None,
                        Completion::Throw(value) => {
                            match self.throw_machinery(agent, body, value)? {
                                CtlResult::Continue => None,
                                CtlResult::Done(outcome) => Some(outcome),
                            }
                        }
                        _ => {
                            return Err(JsError::new(
                                ErrorKind::SyntaxError,
                                "Illegal disposal completion".into(),
                            ));
                        }
                    },
                    DisposalResume::DeliverCatch {
                        saved_env,
                        env_depth,
                    } => {
                        // The disposal started from a throw, so the folded
                        // completion stays a throw; deliver it to the catch.
                        let value = match completion {
                            Completion::Throw(value) => value,
                            Completion::Normal(value) => value,
                            Completion::Empty => Value::Undefined,
                            _ => Value::Undefined,
                        };
                        self.thrown = Some(value);
                        self.restore_env(saved_env, env_depth);
                        None
                    }
                });
            }
            let resource = pending.resources[pending.index].clone();
            let method_result = if resource.method.is_undefined() {
                if resource.hint == crate::env::DisposalHint::Sync {
                    // Dispose with an undefined method and sync hint: no call
                    // and no await (spec 9.4.4 steps 1-4).
                    self.cold_mut()
                        .and_then(|cold| cold.pending_disposal.as_mut())
                        .expect("pending disposal")
                        .index += 1;
                    continue;
                }
                // Async hint: Dispose returns undefined but still
                // Await(undefined) — a microtask boundary (spec 9.4.4 step
                // 3.a).
                Ok(Value::Undefined)
            } else {
                crate::function::call(agent, &resource.method, resource.value, &[])
            };
            match method_result {
                Err(error) => {
                    let value = crate::promise::error_value(agent, &error);
                    self.fold_disposal_error(agent, value)?;
                    self.cold_mut()
                        .and_then(|cold| cold.pending_disposal.as_mut())
                        .expect("pending disposal")
                        .index += 1;
                }
                Ok(value) => {
                    if resource.hint == crate::env::DisposalHint::Sync {
                        self.cold_mut()
                            .and_then(|cold| cold.pending_disposal.as_mut())
                            .expect("pending disposal")
                            .index += 1;
                        continue;
                    }
                    let promise_ctor = agent
                        .current_realm()?
                        .intrinsics
                        .get("%Promise%")
                        .unwrap_or(Value::Undefined);
                    let promise = crate::promise::promise_resolve(agent, &promise_ctor, value)?;
                    return Ok(Some(VmOutcome::Suspended(Suspension::Await(promise))));
                }
            }
        }
    }

    /// The await of an async dispose settled: fold the result into the
    /// pending disposal and keep driving. A rejected dispose is a throwing
    /// disposal — it never routes through the body's handler table.
    fn resume_pending_disposal(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        result: Result<Value, Value>,
    ) -> Result<VmOutcome, JsError> {
        if let Err(value) = result {
            self.fold_disposal_error(agent, value)?;
        }
        if self
            .cold()
            .is_none_or(|cold| cold.pending_disposal.is_none())
        {
            return self.run_inner(agent, body);
        }
        self.cold_mut()
            .and_then(|cold| cold.pending_disposal.as_mut())
            .expect("pending disposal")
            .index += 1;
        match self.drive_pending_disposal(agent, body)? {
            Some(outcome) => Ok(outcome),
            None => self.run_inner(agent, body),
        }
    }

    /// Fold a throwing disposal into the pending completion: a normal
    /// completion becomes the throw; a second throw nests a SuppressedError
    /// (spec 9.4.3 step 1.b).
    fn fold_disposal_error(&mut self, agent: &mut Agent, new_error: Value) -> Result<(), JsError> {
        let pending = self
            .cold_mut()
            .and_then(|cold| cold.pending_disposal.as_mut())
            .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no disposal in flight".into()))?;
        pending.completion = match std::mem::replace(&mut pending.completion, Completion::Empty) {
            Completion::Throw(original) => Completion::Throw(
                crate::builtins::disposable::make_suppressed_error(agent, new_error, original)?,
            ),
            _ => Completion::Throw(new_error),
        };
        Ok(())
    }

    /// The Await algorithm (spec 27.6.3.1) is driven by the async-function
    /// machinery: the VM suspends with the operand, and the driver attaches
    /// promise reactions that resume it.
    pub(crate) fn assign_ident(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
        op: AssignOp,
        set_name: bool,
    ) -> Result<(), JsError> {
        let reference = crate::context::resolve_binding_atom(agent, name, self.activation.strict)?;
        match op {
            AssignOp::Assign => {
                let value = self.pop();
                // `atom_string_value`/`put_value` allocate; the popped value is
                // otherwise unrooted until the stack push below.
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(value);
                if set_name {
                    let name_value = agent.atom_string_value(name);
                    let display =
                        crate::function::default_binding_display_name(Some(crux::lookup(name)))
                            .unwrap_or_else(|| crux::lookup(name));
                    if display == crux::lookup(name) {
                        crate::function::set_function_name_value(&value, name_value)?;
                    } else {
                        crate::function::set_function_name(&value, &display, None)?;
                    }
                }
                crate::context::put_value(agent, &reference, value)?;
                self.stack.push(value);
            }
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
                let value = self.pop();
                self.pop(); // old
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(value);
                // NamedEvaluation applies to a short-circuit assignment's
                // executed path (spec 13.15.3 step 5.a) exactly as it does to
                // a plain assignment.
                if set_name {
                    let name_value = agent.atom_string_value(name);
                    let display =
                        crate::function::default_binding_display_name(Some(crux::lookup(name)))
                            .unwrap_or_else(|| crux::lookup(name));
                    if display == crux::lookup(name) {
                        crate::function::set_function_name_value(&value, name_value)?;
                    } else {
                        crate::function::set_function_name(&value, &display, None)?;
                    }
                }
                crate::context::put_value(agent, &reference, value)?;
                self.stack.push(value);
            }
            _ => {
                let value = self.pop();
                let old = self.pop();
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(value);
                roots.root_value(old);
                let new = crate::expr::apply_compound(agent, op, &old, &value)?;
                crate::context::put_value(agent, &reference, new)?;
                self.stack.push(new);
            }
        }
        Ok(())
    }

    /// The plain-assign computed member store (spec 13.15.4): the shared
    /// body of the `AssignMemberComputed` step's plain `=` path and the
    /// register `StoreMemberComputed` op. The nullish check, the fast array
    /// element write (a canonical Number index on a plain Array — the
    /// number→string→intern and [[Set]] chain machinery are skipped;
    /// `array_element_write` falls back on any doubt), then the
    /// property-key conversion and `assign_member`. Pushes the assigned
    /// value (the step path's result; the register frame truncate discards
    /// it).
    pub(crate) fn assign_computed_plain(
        &mut self,
        agent: &mut Agent,
        object: Value,
        key: Value,
        value: Value,
    ) -> Result<(), JsError> {
        // `key` and `value` are Rust locals; the property-define below and the
        // key's to-property-key conversion may allocate, so under precise roots
        // a `--gc-stress` collection would sweep them before they are stored.
        // (The root audit's dangling-store probe.) A Number key and value are
        // not GC edges and the conversion/[[Set]] allocate nothing for them, so
        // that path skips the scope (`SLAG_SKIP_NUMERIC_ROOTS`).
        let _roots =
            if skip_numeric_roots() && key.as_number().is_some() && value.as_number().is_some() {
                None
            } else {
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(key);
                roots.root_value(value);
                Some(roots)
            };
        if is_nullish(&object) {
            return Err(nullish_error("Cannot set properties of null"));
        }
        if let ValueKind::Number(number) = key.kind()
            && number.fract() == 0.0
            && (0.0..4294967295.0).contains(&number)
            && let ValueKind::Object(object_ref) = object.kind()
        {
            let index = number as u64;
            if matches!(object_ref.kind, crux::object::ObjectKind::Array(_))
                && object_ref.array_element_write(index, value)?.is_some()
            {
                self.stack.push(value);
                return Ok(());
            }
            // A typed array writes the element by numeric index directly —
            // no number→string→parse round trip (sequential indices were
            // O(n²) in the interner memos).
            if let crux::object::ObjectKind::IntegerIndexed(slots) = &object_ref.kind
                && object_ref.typed_array_element_set(slots, index, value)?
            {
                self.stack.push(value);
                return Ok(());
            }
        }
        let key = crate::context::to_property_key(agent, &key)?;
        self.assign_member(
            agent,
            object,
            PropertyKeyName::Key(key),
            None,
            value,
            AssignOp::Assign,
        )
    }

    /// The shared named member read (the `GetMemberName` step and the
    /// register `GetMemberName` op): the nullish check, the direct-mapped
    /// member-cell cache, then the property machinery (a getter runs on
    /// this Vm — the leaf callers handle the nested state exactly like the
    /// step path). Returns the value; the step path pushes it, the register
    /// op stores it in the accumulator.
    pub(crate) fn get_member_name(
        &self,
        agent: &mut Agent,
        object: Value,
        name: crux::AtomId,
    ) -> Result<Value, JsError> {
        if is_nullish(&object) {
            return Err(nullish_error("Cannot read properties of null"));
        }
        // A primitive string's `length` is its code-unit count (spec
        // 10.4.3.4 StringGet step 1 — an own virtual property on the boxed
        // receiver, so no prototype consult). The general path would ToObject
        // the primitive into a fresh String-exotic wrapper (a 448B JsObject +
        // a 64B [[StringData]] copy) per read; hot string loops read
        // `.length` every iteration. A boxed String OBJECT is not a primitive
        // (its ordinary machinery applies; the shortcut is only for the raw
        // value).
        if name == Self::length_atom()
            && let ValueKind::String(s) = object.kind()
        {
            return Ok(Value::Number(s.len() as f64));
        }
        // A typed array's `length` is a prototype accessor; serving it from
        // the slots skips the accessor invocation, which the fixture
        // byte-copy loops read every iteration (~6.6µs per accessor call).
        // An own `length` shadows the accessor (spec OrdinaryGet — a
        // define-created own property wins), so the shortcut fires only when
        // none exists: the check is a plain (usually empty) vector scan, no
        // key-string parse.
        if name == Self::length_atom()
            && let ValueKind::Object(object_ref) = object.kind()
            && let crux::object::ObjectKind::IntegerIndexed(slots) = &object_ref.kind
            && !object_ref.has_own_property_atom(name)
        {
            return Ok(Value::Number(
                crux::object::typed_array_effective_length(slots) as f64,
            ));
        }
        // A prototype-chain read (a method like `f.apply`/`arr.push` — the
        // property lives on a prototype, so the own-property cells never serve
        // it): the chain cache re-validates the walked links instead of
        // re-walking them. Tried BEFORE the own-property resolution because
        // that miss path (the proto-keyed cell fallback + a vector probe) is
        // the bulk of a prototype read's helper cost, and a chain hit proves
        // the receiver owns no `name` (the record checks it, and the
        // generation/link validation catches any structural change since).
        //
        // A PRIMITIVE receiver is served first: the chain cache and the
        // own-property cells are keyed by object identity, so every probe
        // below declines a primitive (four `Value::kind` decodes) and the two
        // post-read `resolve_*_cell` stores are no-ops (`chain_object`/
        // `cell_object` return `None`). A hot `(n).valueOf()` loop showed this
        // wasted work at ~27% of the read's samples. `get_primitive_member`
        // reproduces the exact [[Get]] for every primitive kind, so taking it
        // directly is behaviour-identical.
        if !matches!(object.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
            return Self::get_primitive_member(agent, object, &PropertyKey::String(name));
        }
        if let Some(value) = Self::member_chain_get(agent, &object, name) {
            return Ok(value);
        }
        match Self::member_cell_get(agent, &object, name) {
            Some(value) => Ok(value),
            None => {
                let value =
                    if !matches!(object.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
                        Self::get_primitive_member(agent, object, &PropertyKey::String(name))?
                    } else {
                        // A String-exotic receiver (%String.prototype% and
                        // boxed strings) whose own-data read is the same
                        // primitive-prototype own-data cache the primitive
                        // receiver path uses: for a non-virtual atom the
                        // exotic intercepts nothing, so the member-value cell
                        // serves the direct read too (a boxed `length` or a
                        // canonical index stays on the exact exotic path).
                        if let ValueKind::Object(string_object) = object.kind()
                            && matches!(string_object.kind, crux::object::ObjectKind::String(_))
                            && let Some(value) = Self::primitive_proto_data_get(
                                agent,
                                &object,
                                &PropertyKey::String(name),
                            )
                        {
                            value
                        } else {
                            crate::context::get_property_key(
                                agent,
                                &object,
                                &PropertyKey::String(name),
                                object,
                            )?
                        }
                    };
                Self::resolve_member_cell(agent, &object, name);
                Self::resolve_chain_cell(agent, &object, name);
                Ok(value)
            }
        }
    }

    /// The interned "length" atom, cached once (the fixture byte-copy loops
    /// read `view.length` every iteration, so the fast-path probe must not
    /// re-intern per read).
    pub(crate) fn length_atom() -> crux::AtomId {
        use std::sync::OnceLock;
        static LENGTH: OnceLock<crux::AtomId> = OnceLock::new();
        *LENGTH.get_or_init(|| crux::string::intern_utf8("length"))
    }

    /// The primitive-kind prototype own-data read cache: a `s.charAt`-style
    /// read resolves to an own DATA property of the kind's %X.prototype% (a
    /// stable per-realm object), whose value is receiver-independent. Serve
    /// it from the member-value cell keyed by (prototype id, name) and
    /// validated against the prototype's generation, so the primitive read
    /// skips the full [[Get]] per call (the prototype is an exotic
    /// `ObjectKind::String` for strings — `cell_object` declines it, so the
    /// ordinary own-read cells never warmed). Every prototype mutation
    /// invalidates the cell: structural writes bump the generation, and an
    /// in-place value write either takes the warm-store path — which fronts
    /// the same member-value cell — for Ordinary prototypes, or the full
    /// [[Set]] (a generation bump, via `define_property_key`) for the exotic
    /// String prototype. The String prototype's virtual own `length`/index
    /// keys are excluded below (not own vector entries); only atom keys
    /// reach here — a Symbol key or a property owned deeper on the chain
    /// (Object.prototype) falls back to the exact read.
    fn primitive_proto_data_get(
        agent: &mut Agent,
        proto: &Value,
        key: &PropertyKey,
    ) -> Option<Value> {
        let PropertyKey::String(name) = key else {
            return None;
        };
        let name = *name;
        let proto = crate::context::as_object(proto)?;
        if !matches!(
            proto.kind,
            crux::object::ObjectKind::Ordinary
                | crux::object::ObjectKind::Array(_)
                | crux::object::ObjectKind::String(_)
        ) {
            return None;
        }
        if matches!(proto.kind, crux::object::ObjectKind::String(_))
            && (name == Self::length_atom()
                || crux::object::array_index_of(&PropertyKey::String(name)).is_some())
        {
            return None;
        }
        let index = Self::member_cell_index(proto.id(), name);
        let cell = agent.roots.member_value_cells[index].get();
        if cell.id == proto.id() && cell.name == name && cell.generation == proto.generation() {
            return Some(cell.value);
        }
        // Resolve the own data property through the vector (authoritative
        // for the prototype's own non-virtual keys) and record the cell.
        let key = PropertyKey::String(name);
        let slot = proto.property_slot(&key)?;
        let value = proto.data_property_at(slot, &key).map(|(value, _)| value)?;
        agent.roots.member_value_cells[index].set(MemberValueCell {
            id: proto.id(),
            name,
            generation: proto.generation(),
            value,
        });
        Some(value)
    }

    /// Serve a property read on a PRIMITIVE without building the per-read
    /// wrapper the generic [[Get]] pays on primitives (a 448B JsObject —
    /// plus a 64B [[StringData]] copy for strings). Exact for the same
    /// reason in every kind: the engine threads the PRIMITIVE as the [[Get]]
    /// receiver (spec 10.4.3.4: StringExoticObject.[[Get]] passes Receiver
    /// through to OrdinaryGet; the other primitive wrappers are ordinary
    /// objects with no own properties), so a read starting at the kind's
    /// %X.prototype% with the primitive receiver reproduces the boxed read
    /// for every key — chain data properties and accessors (which see `this`
    /// = the primitive, exactly as the boxed path's receiver threading
    /// already does), exotic/proxy links, and missing keys. The one exotic
    /// wrapper — the String box — contributes virtual own `length` and
    /// in-range canonical indices, handled here (spec 10.4.3.5
    /// StringGetOwnProperty). Object/function receivers fall through to the
    /// generic path unchanged.
    fn get_primitive_member(
        agent: &mut Agent,
        receiver: Value,
        key: &PropertyKey,
    ) -> Result<Value, JsError> {
        match receiver.kind() {
            ValueKind::String(s) => {
                if let PropertyKey::String(atom) = key {
                    if *atom == Self::length_atom() {
                        return Ok(Value::Number(s.len() as f64));
                    }
                    if let Some(index) = crux::object::array_index_of(key)
                        && index < s.len() as u64
                    {
                        let unit = s.as_slice()[index as usize];
                        return Ok(Value::String(Handle::new(JsString::from_utf16(&[unit]))));
                    }
                }
                let realm = agent.current_realm()?;
                let Some(proto) = realm.intrinsics.string_prototype() else {
                    return crate::context::get_property_key(agent, &receiver, key, receiver);
                };
                if let Some(value) = Self::primitive_proto_data_get(agent, &proto, key) {
                    return Ok(value);
                }
                crate::context::get_property_key(agent, &proto, key, receiver)
            }
            ValueKind::Number(_)
            | ValueKind::Boolean(_)
            | ValueKind::BigInt(_)
            | ValueKind::Symbol(_) => {
                let name = match receiver.kind() {
                    ValueKind::Number(_) => "%Number.prototype%",
                    ValueKind::Boolean(_) => "%Boolean.prototype%",
                    ValueKind::BigInt(_) => "%BigInt.prototype%",
                    ValueKind::Symbol(_) => "%Symbol.prototype%",
                    _ => unreachable!("matched above"),
                };
                let realm = agent.current_realm()?;
                let Some(proto) = realm.intrinsics.primitive_prototype(name) else {
                    return crate::context::get_property_key(agent, &receiver, key, receiver);
                };
                if let Some(value) = Self::primitive_proto_data_get(agent, &proto, key) {
                    return Ok(value);
                }
                crate::context::get_property_key(agent, &proto, key, receiver)
            }
            _ => crate::context::get_property_key(agent, &receiver, key, receiver),
        }
    }

    /// The shared computed member read (the `GetMemberComputed` step and
    /// the register `GetMemberComputed` op): nullish check, the fast array
    /// element read (a canonical Number index on a plain Array), then the
    /// property-key conversion + member-cell/property machinery.
    pub(crate) fn get_member_computed(
        &self,
        agent: &mut Agent,
        object: Value,
        key: Value,
    ) -> Result<Value, JsError> {
        if is_nullish(&object) {
            return Err(nullish_error("Cannot read properties of null"));
        }
        // A Number key converts purely (ToPropertyKey of a number runs no
        // user code), so a canonical array index reads the element directly.
        let numeric = match key.kind() {
            ValueKind::Number(number)
                if number.fract() == 0.0 && (0.0..4294967295.0).contains(&number) =>
            {
                Some(number as u64)
            }
            _ => None,
        };
        if let Some(index) = numeric
            && let Some(value) = Self::array_element_get(agent, &object, index)
        {
            return Ok(value);
        }
        // A typed array reads the element by numeric index directly — no
        // number→string→parse round trip (sequential indices were O(n²) in
        // the interner memos). An invalid index reads *undefined* (spec
        // 10.4.7.5), so the fast path covers every Number key.
        if let Some(index) = numeric
            && let ValueKind::Object(object_ref) = object.kind()
            && let crux::object::ObjectKind::IntegerIndexed(slots) = &object_ref.kind
        {
            return object_ref.typed_array_element_get(slots, index);
        }
        // A primitive string's in-range canonical index is an OWN data
        // property holding the single code unit (spec 10.4.3.5
        // StringGetOwnProperty) — the boxed wrapper's own descriptor wins
        // over the whole prototype chain, so no wrapper and no chain walk
        // (reading a string's units by index is the exact analog of the
        // array element fast path above). Out-of-range falls through: the
        // chain may hold the key (e.g. a patched `%String.prototype%`).
        if let Some(index) = numeric
            && let ValueKind::String(s) = object.kind()
            && let Some(unit) = s.as_slice().get(index as usize)
        {
            return Ok(Value::String(Handle::new(JsString::from_utf16(&[*unit]))));
        }
        // G8: resolve a String key through the computed-read key cache first —
        // the box → atom mapping is immutable (strings are immutable; the
        // interner is append-only), so a hit skips `to_property_key`'s `intern`
        // with no invalidation concern. A miss interns and records the mapping
        // for the compiled probe (which reads the VALUE from `member_value_cells`
        // — see `ComputedReadCell`).
        let key_value = key;
        let key = if key_value.is_string() {
            match Self::computed_read_atom_get(agent, &key_value) {
                Some(atom) => PropertyKey::String(atom),
                None => {
                    let key = crate::context::to_property_key(agent, &key_value)?;
                    if let PropertyKey::String(atom) = key {
                        Self::computed_read_atom_put(agent, &key_value, atom);
                    }
                    key
                }
            }
        } else {
            crate::context::to_property_key(agent, &key_value)?
        };
        let value = if !matches!(object.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
            Self::get_primitive_member(agent, object, &key)?
        } else {
            match &key {
                PropertyKey::String(atom) => match Self::member_cell_get(agent, &object, *atom) {
                    Some(value) => value,
                    None => {
                        let value = crate::context::get_property_key(agent, &object, &key, object)?;
                        Self::resolve_member_cell(agent, &object, *atom);
                        value
                    }
                },
                _ => crate::context::get_property_key(agent, &object, &key, object)?,
            }
        };
        if let Some(index) = numeric {
            Self::resolve_array_element(agent, &object, index);
        }
        Ok(value)
    }

    /// The computed-read key cache (G8): the interned atom for a String key
    /// Value whose box this table has seen. A hit lets the caller skip
    /// `to_property_key`'s `intern`; the mapping is immutable, so no invalidation
    /// is needed (unlike a value cell).
    fn computed_read_atom_get(agent: &Agent, key: &Value) -> Option<crux::AtomId> {
        let cell = agent
            .roots
            .computed_read_cells
            .get(computed_read_cell_index(key.bits()))?
            .get();
        if cell.key.bits() == key.bits() {
            return Some(cell.atom);
        }
        None
    }

    /// Record the interned atom for a String key Value (a pure cache: the
    /// interner is append-only, so a recorded (box, atom) pair can never go
    /// stale).
    fn computed_read_atom_put(agent: &mut Agent, key: &Value, atom: crux::AtomId) {
        let index = computed_read_cell_index(key.bits());
        if let Some(cell) = agent.roots.computed_read_cells.get(index) {
            cell.set(ComputedReadCell { key: *key, atom });
        }
    }

    /// The register member-write tail for the fused computed RMW ops:
    /// `assign_member` (whose pushed result is the step path's expression
    /// value) followed by popping that push — the register path discards the
    /// result. Push-neutral, so the ops' JIT slow-helper calls need no
    /// balancing pop (the numeric fast paths return without any push).
    fn assign_member_discard(
        &mut self,
        agent: &mut Agent,
        object: Value,
        key: PropertyKeyName,
        value: Value,
    ) -> Result<(), JsError> {
        self.assign_member(agent, object, key, None, value, AssignOp::Assign)?;
        self.stack.pop();
        Ok(())
    }

    /// The register computed-member compound (`o[k] op= v`, the
    /// `CompoundMemberComputedLocal` op): the nullish check, then the key is
    /// converted ONCE and the old value read through the member cell, the
    /// compound applied to the caller-resolved RHS value, and the result
    /// stored through the SAME key. Sound because the step path's
    /// `GetMemberComputedKeep` also converts before the read and hands the
    /// write the converted key (spec 13.15.3) — re-converting an object key
    /// at a separate store op would re-run its ToPropertyKey after the
    /// read's getters. A canonical Number key on a dense Array or typed
    /// array runs no user code (ToPropertyKey of a Number is pure), so the
    /// element paths serve the read AND the write directly with no key
    /// conversion — mirroring `get_member_computed`'s numeric read and
    /// `assign_computed_plain`'s numeric write.
    pub(crate) fn compound_member_computed(
        &mut self,
        agent: &mut Agent,
        object: Value,
        key: Value,
        op: AssignOp,
        value: Value,
    ) -> Result<(), JsError> {
        if is_nullish(&object) {
            return Err(nullish_error("Cannot read properties of null"));
        }
        let numeric = match key.kind() {
            ValueKind::Number(number)
                if number.fract() == 0.0 && (0.0..4294967295.0).contains(&number) =>
            {
                Some(number as u64)
            }
            _ => None,
        };
        if let Some(index) = numeric
            && let ValueKind::Object(object_ref) = object.kind()
        {
            // Dense/spilled arrays: a present element reads fast; a hole
            // reads None and falls to the general path (the array's ordinary
            // [[Get]] sees the chain).
            if let Some(old) = Self::array_element_get(agent, &object, index) {
                let new = crate::expr::apply_compound(agent, op, &old, &value)?;
                if matches!(object_ref.kind, crux::object::ObjectKind::Array(_))
                    && object_ref.array_element_write(index, new)?.is_some()
                {
                    return Ok(());
                }
                // The element write doubted (the compound's coercion can
                // mutate the receiver): write the ALREADY-computed value
                // through the converted key — never re-read/re-apply.
                let key = crate::context::to_property_key(agent, &key)?;
                self.assign_member_discard(agent, object, PropertyKeyName::Key(key), new)?;
                return Ok(());
            }
            // Typed arrays: the element read covers every index (OOB reads
            // undefined, spec 10.4.7.5) and the setter no-ops OOB.
            if let crux::object::ObjectKind::IntegerIndexed(slots) = &object_ref.kind {
                let old = object_ref.typed_array_element_get(slots, index)?;
                let new = crate::expr::apply_compound(agent, op, &old, &value)?;
                if object_ref.typed_array_element_set(slots, index, new)? {
                    return Ok(());
                }
            }
        }
        let key = crate::context::to_property_key(agent, &key)?;
        let old = match &key {
            PropertyKey::String(atom) => match Self::member_cell_get(agent, &object, *atom) {
                Some(old) => old,
                None => {
                    let old = crate::context::get_property_key(agent, &object, &key, object)?;
                    Self::resolve_member_cell(agent, &object, *atom);
                    old
                }
            },
            _ => crate::context::get_property_key(agent, &object, &key, object)?,
        };
        let new = crate::expr::apply_compound(agent, op, &old, &value)?;
        self.assign_member_discard(agent, object, PropertyKeyName::Key(key), new)?;
        Ok(())
    }

    /// The register computed-member update (`o[k]++` / `o[k]--`, the
    /// `UpdateMemberComputedLocal` op): the once-converted-key read then the
    /// ToNumeric update (the number case is the inline f64 ±1, everything
    /// else `update_value`) stored through the same key. The canonical
    /// Number-keyed array/typed-array element paths bypass the conversion
    /// (deterministic, no user code), like `compound_member_computed`.
    pub(crate) fn update_member_computed(
        &mut self,
        agent: &mut Agent,
        object: Value,
        key: Value,
        op: syntax::ast::UpdateOp,
    ) -> Result<(), JsError> {
        if is_nullish(&object) {
            return Err(nullish_error("Cannot read properties of null"));
        }
        let numeric = match key.kind() {
            ValueKind::Number(number)
                if number.fract() == 0.0 && (0.0..4294967295.0).contains(&number) =>
            {
                Some(number as u64)
            }
            _ => None,
        };
        if let Some(index) = numeric
            && let ValueKind::Object(object_ref) = object.kind()
        {
            // The ToNumeric ±1 update (the number case inlines the f64;
            // everything else falls to `update_value`).
            let apply_update = |agent: &mut Agent, old: Value| -> Result<Value, JsError> {
                if let Some(num) = old.as_number() {
                    let delta = if matches!(op, syntax::ast::UpdateOp::Increment) {
                        1.0
                    } else {
                        -1.0
                    };
                    Ok(Value::Number(num + delta))
                } else {
                    let (_, new) = update_value(agent, &op, &old)?;
                    Ok(new)
                }
            };
            if let Some(old) = Self::array_element_get(agent, &object, index) {
                let new = apply_update(agent, old)?;
                if matches!(object_ref.kind, crux::object::ObjectKind::Array(_))
                    && object_ref.array_element_write(index, new)?.is_some()
                {
                    return Ok(());
                }
                let key = crate::context::to_property_key(agent, &key)?;
                self.assign_member_discard(agent, object, PropertyKeyName::Key(key), new)?;
                return Ok(());
            }
            if let crux::object::ObjectKind::IntegerIndexed(slots) = &object_ref.kind {
                let old = object_ref.typed_array_element_get(slots, index)?;
                let new = apply_update(agent, old)?;
                if object_ref.typed_array_element_set(slots, index, new)? {
                    return Ok(());
                }
            }
        }
        let key = crate::context::to_property_key(agent, &key)?;
        let old = match &key {
            PropertyKey::String(atom) => match Self::member_cell_get(agent, &object, *atom) {
                Some(old) => old,
                None => {
                    let old = crate::context::get_property_key(agent, &object, &key, object)?;
                    Self::resolve_member_cell(agent, &object, *atom);
                    old
                }
            },
            _ => crate::context::get_property_key(agent, &object, &key, object)?,
        };
        let new = if let Some(num) = old.as_number() {
            let delta = if matches!(op, syntax::ast::UpdateOp::Increment) {
                1.0
            } else {
                -1.0
            };
            Value::Number(num + delta)
        } else {
            let (_, new) = update_value(agent, &op, &old)?;
            new
        };
        self.assign_member_discard(agent, object, PropertyKeyName::Key(key), new)?;
        Ok(())
    }

    pub(crate) fn assign_member(
        &mut self,
        agent: &mut Agent,
        object: Value,
        key: PropertyKeyName,
        old: Option<Value>,
        value: Value,
        op: AssignOp,
    ) -> Result<(), JsError> {
        // `value` is a Rust local across the fresh-store/[[Set]] paths, which
        // allocate (a property vector, a `member_reference`). Under precise
        // roots a `--gc-stress` collection would sweep it before the store.
        let mut roots = crux::heap::RootScope::new();
        roots.root_value(value);
        match op {
            AssignOp::Assign => {
                // L1a: probe the warm-store cell before the fresh-store and
                // full-[[Set]] paths — a hot write to an existing own
                // writable data property stores directly here, skipping the
                // `fast_fresh_store` existing-check, the `member_reference`
                // build, and the `put_value` layer (which keeps its own probe
                // for its other callers).
                if let Some(atom) = name_atom(&key)
                    && Self::warm_store_put(agent, &object, atom, value)
                {
                    self.stack.push(value);
                    return Ok(());
                }
                // Cut 22: a fresh-property write on a plain object with a
                // cache-verified accessor-free chain defines directly — no
                // [[Set]] chain walk, no descriptor/validate machinery (the
                // per-construct `this.x = x` hot path). Falls back on any
                // doubt (an existing property, an exotic receiver or chain
                // link, an accessor/non-writable in the chain).
                if self.fast_fresh_store(agent, &object, &key, &value)? {
                    self.stack.push(value);
                    return Ok(());
                }
                let reference = member_reference(&object, &key, self.activation.strict);
                crate::context::put_value(agent, &reference, value)?;
                self.stack.push(value);
            }
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
                if let Some(atom) = name_atom(&key)
                    && Self::warm_store_put(agent, &object, atom, value)
                {
                    self.stack.push(value);
                    return Ok(());
                }
                let reference = member_reference(&object, &key, self.activation.strict);
                crate::context::put_value(agent, &reference, value)?;
                self.stack.push(value);
            }
            _ => {
                let Some(old) = old else {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "compound assignment without a cached old value".into(),
                    ));
                };
                // The cached read value and the result are Rust locals across
                // the compound's allocation and the fresh-store/[[Set]] paths.
                roots.root_value(old);
                let new = crate::expr::apply_compound(agent, op, &old, &value)?;
                roots.root_value(new);
                if let Some(atom) = name_atom(&key)
                    && Self::warm_store_put(agent, &object, atom, new)
                {
                    self.stack.push(new);
                    return Ok(());
                }
                let reference = member_reference(&object, &key, self.activation.strict);
                crate::context::put_value(agent, &reference, new)?;
                self.stack.push(new);
            }
        }
        Ok(())
    }

    pub(crate) fn assign_super(
        &mut self,
        agent: &mut Agent,
        base: Value,
        key: PropertyKeyName,
        old: Option<Value>,
        value: Value,
        op: AssignOp,
    ) -> Result<(), JsError> {
        let result = self.assign_super_value(agent, base, key, old, value, op)?;
        self.stack.push(result);
        Ok(())
    }

    /// The shared super-assignment core (Cut 61): `super_reference` put with
    /// the current run's this binding — the certified frame slot for a
    /// certified body, the Function env's binding otherwise. Returns the
    /// assigned value (the interpreter handler pushes it; the JIT helper
    /// returns its bits).
    pub(crate) fn assign_super_value(
        &mut self,
        agent: &mut Agent,
        base: Value,
        key: PropertyKeyName,
        old: Option<Value>,
        value: Value,
        op: AssignOp,
    ) -> Result<Value, JsError> {
        let this = self.vm_this_binding(agent)?;
        match op {
            AssignOp::Assign
            | AssignOp::AndAssign
            | AssignOp::OrAssign
            | AssignOp::NullishAssign => {
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(value);
                roots.root_value(this);
                let reference = super_reference(&base, &key, self.activation.strict, &this);
                crate::context::put_value(agent, &reference, value)?;
                Ok(value)
            }
            _ => {
                let Some(old) = old else {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "compound assignment without a cached old value".into(),
                    ));
                };
                // The cached read value and the result are Rust locals across
                // the compound's allocation and the reference build.
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(value);
                roots.root_value(old);
                roots.root_value(this);
                let new = crate::expr::apply_compound(agent, op, &old, &value)?;
                roots.root_value(new);
                let reference = super_reference(&base, &key, self.activation.strict, &this);
                crate::context::put_value(agent, &reference, new)?;
                Ok(new)
            }
        }
    }

    pub(crate) fn put_super(
        &mut self,
        agent: &mut Agent,
        base: Value,
        key: PropertyKeyName,
        value: Value,
    ) -> Result<(), JsError> {
        self.put_super_value(agent, base, key, value)
    }

    /// The shared super-put core (Cut 61): like `assign_super_value` for a
    /// plain write (no assigned-value return — the `UpdateSuper*` handlers
    /// push the prefix/postfix result themselves).
    pub(crate) fn put_super_value(
        &mut self,
        agent: &mut Agent,
        base: Value,
        key: PropertyKeyName,
        value: Value,
    ) -> Result<(), JsError> {
        let this = self.vm_this_binding(agent)?;
        let reference = super_reference(&base, &key, self.activation.strict, &this);
        crate::context::put_value(agent, &reference, value)
    }

    /// The this binding for the current run (Cut 61): the certified frame
    /// slot for a certified body (`body_context` set — the certified layout
    /// creates no Function env), the Function env's binding otherwise. The
    /// super steps share it.
    pub(crate) fn vm_this_binding(&self, agent: &Agent) -> Result<Value, JsError> {
        if self.activation.body_context.is_some() {
            self.certified_this(agent)
        } else {
            resolve_this_binding(agent)
        }
    }

    /// The super base for the current run (Cut 61): the home object's
    /// prototype for a certified body, the env walk otherwise.
    pub(crate) fn vm_super_base(&self, agent: &Agent) -> Result<Value, JsError> {
        if self.activation.body_context.is_some() {
            self.certified_super_base(agent)
        } else {
            get_super_base(agent)
        }
    }

    /// The super constructor for `super()` (C6): the running constructor's
    /// live [[Prototype]] for a certified body, the FunctionEnv path otherwise.
    pub(crate) fn vm_super_constructor(&self, agent: &Agent) -> Result<Value, JsError> {
        if self.activation.body_context.is_some() {
            self.certified_super_constructor(agent)
        } else {
            get_super_constructor(agent)
        }
    }

    /// The certified super constructor: the running constructor record's
    /// [[Prototype]], read live so a post-definition `Object.setPrototypeOf`
    /// is observed, after checking the record is derived.
    pub(crate) fn certified_super_constructor(&self, agent: &Agent) -> Result<Value, JsError> {
        let Some(function_value) = self.activation.current_function else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "super() is only valid inside a derived constructor".into(),
            ));
        };
        crate::context::super_constructor_for_function(agent, &function_value)
    }

    /// The certified run's this value (Cut 61/C6): the running function's
    /// scope this slot — the certified call or construct filled it with the
    /// OrdinaryCallBindThis result (or super() bound it). A derived
    /// constructor's slot holds the TDZ marker and the frame records the
    /// still-uninitialized state, so reads before super() throw here.
    pub(crate) fn certified_this(&self, agent: &Agent) -> Result<Value, JsError> {
        let Some(function_id) = self
            .activation
            .current_function
            .map(|value| match value.kind() {
                ValueKind::Function(f) => f.id(),
                _ => 0,
            })
        else {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                "No this binding".into(),
            ));
        };
        let Some(slot) = agent.ecma_function(&function_id).and_then(|data| {
            let ir = data.ir.as_ref()?;
            ir.scope.as_ref().and_then(|scope| scope.this_slot)
        }) else {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                "No this binding".into(),
            ));
        };
        self.initialized_derived_this(Some(slot))
    }

    /// The certified super base (Cut 61): the running function's home
    /// object's [[Prototype]] — the frame-slot model's equivalent of
    /// `context::get_super_base` (the certified layout's env chain has no
    /// Function env). The `has_super_binding` check becomes "the function
    /// has a home object".
    pub(crate) fn certified_super_base(&self, agent: &Agent) -> Result<Value, JsError> {
        let Some(function_id) = self
            .activation
            .current_function
            .map(|value| match value.kind() {
                ValueKind::Function(f) => f.id(),
                _ => 0,
            })
        else {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                "super is only valid inside methods".into(),
            ));
        };
        let Some(home) = agent
            .ecma_function(&function_id)
            .and_then(|data| data.home_object)
        else {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                "super is only valid inside methods".into(),
            ));
        };
        let home_object = match home.kind() {
            ValueKind::Object(obj) => obj,
            ValueKind::Function(f) => f.object_handle(),
            _ => return Ok(Value::Undefined),
        };
        Ok(home_object
            .get_prototype_of()?
            .map(|proto| proto.function_value().unwrap_or(Value::Object(proto)))
            .unwrap_or(Value::Undefined))
    }

    /// The `Step::Call` (vector-form) handler: the callee and receiver are on
    /// the stack, the arguments in the Vm's vector (`ArgsBase`/`ArgsPush`/
    /// `ArgsSpread` built them).
    /// Publish the site the running body is at — the call it is about to make —
    /// into the context it runs in, so a frame's stack line carries its
    /// `line:column`. The innermost frame's is the operation running now; an
    /// outer frame's is the call that entered the callee running inside it, so
    /// the write belongs to the *caller* and happens before the call.
    pub(crate) fn set_site(&self, agent: &mut Agent, span: crux::Span) {
        if let Some(mut context) = agent.roots.execution_context_stack.last_mut() {
            context.position = Some(span);
        }
    }

    pub(crate) fn do_call(&mut self, agent: &mut Agent, direct_eval: bool) -> Result<(), JsError> {
        let callee = self.pop();
        let this = self.pop();
        let base = self.args_base_stack.pop().ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                "Call without an argument boundary".into(),
            )
        })?;
        // GC-2: the argument copy below is a local `Vec<Value>` the stack
        // scan cannot see, and the callee setup that follows (declaration
        // instantiation, a rest binding's `array_from_values`) allocates —
        // suppress `--gc-stress` collections for the window so the copy
        // cannot be swept out from under the callee.
        let argc = self.args.len() - base;
        // Rebuild the fast-form layout and route through the shared core
        // (mirroring the JIT's `call_vector` helper): a certified-leaf
        // callee runs inline on this Vm — no execution-context push, no
        // fresh-Vm round trip. `do_call_fast` handles direct eval, the
        // callable check, and the general call, replacing the call site
        // with the result. `self.args` and `self.stack` are both traced by
        // the Vm, and the values are pushed before the vector truncates, so
        // no unrooted window and no per-call `Vec` allocation exist.
        self.stack.push(this);
        self.stack.push(callee);
        for index in base..self.args.len() {
            let value = self.args[index];
            self.stack.push(value);
        }
        self.args.truncate(base);
        self.do_call_fast(agent, argc, direct_eval)?;
        Ok(())
    }

    /// Cut 25: whether the call-site state lets a leaf run in place on this
    /// Vm. The shared stacks the abrupt-completion machinery
    /// (`control_transfer`/`throw_machinery`) walks must be empty, so a
    /// leaf's own `return`/`throw`/`break`/`continue` resolves against
    /// nothing but its own steps — it cannot touch the caller's iterators,
    /// pending finallys, try frames, or env stack. The per-iteration and
    /// destructure flags are false at any call step by construction (they
    /// are only set around the iterator steps that run on nested Vms).
    #[inline]
    pub(crate) fn can_inline_leaf(&self) -> bool {
        self.leaf_stacks_clear() && self.env_stack.len() == 1
    }

    /// [`can_inline_leaf`](Self::can_inline_leaf) without the environment
    /// depth. The env leaf lane swaps `body_context`/`lexical_env` for the
    /// callee's own environment, so a leaf that READS one can be probed and
    /// called while an enclosing loop keeps a per-iteration environment open
    /// (the head-let shape: a closure created and called inside `for (let i
    /// ...)`). A leaf that reads none still needs the body's own environment
    /// only, because the in-frame lane runs its frame in the caller's buffer.
    #[inline]
    pub(crate) fn leaf_stacks_clear(&self) -> bool {
        self.try_stack.is_empty()
            && self.pending.is_empty()
            && self.for_of_stack.is_empty()
            && self.for_of_boundaries.is_empty()
            && self.for_in_stack.is_empty()
            && self.async_for_of_stack.is_empty()
            && self.destructure_stack.is_empty()
    }

    /// The shared leaf-run core (Cut 25): swap the caller's run state for
    /// the leaf's and dispatch its steps on this Vm — no execution-context
    /// push, no pool round-trip, no frame re-alloc. Every field the leaf can
    /// touch is saved and restored on both the normal and the error path, so
    /// a throwing leaf unwinds exactly like a nested call (the caller's
    /// `run_inner` sees the error with the caller's `ip` restored).
    fn run_leaf_body(
        &mut self,
        agent: &mut Agent,
        ir: &std::rc::Rc<CompiledBody>,
        environment: Option<EnvRef>,
        strict: bool,
        this_value: Value,
        args: FrameArgs<'_>,
    ) -> Result<Completion, JsError> {
        let scope = ir.scope.as_ref().expect("a leaf is certified");
        self.pin_value_stack();
        // Cut 35 slice 1: a body lowered to register ops runs on the
        // dedicated executor, which touches far fewer fields (no `ip`, no
        // completion, no `strict`, no `chain_short`/array-index/arguments
        // state — its ops only address the accumulator, the frame segment,
        // and the env fields).
        if let Some(ops) = ir.leaf_ops.as_deref() {
            let frame = match args {
                FrameArgs::Slice(slice) => LeafFrame::Pushed(slice),
                FrameArgs::Stack { start, argc } => LeafFrame::Stack { base: start, argc },
            };
            return self.run_leaf_regs(agent, ops, ir, environment, this_value, frame);
        }
        crate::call_census::count(crate::call_census::STEP_LEAF);
        // Cut 34: the leaf's frame is a flat segment on the value stack, so
        // the caller's `frame` is never swapped — no 256-byte copy per call.
        // Slots `0..frame_size` are pushed in order (this slot, params,
        // `var`s as undefined, `let`/`const` in the TDZ) and addressed via
        // `leaf_frame_base`; the leaf's own stack use grows above them and
        // the post-run truncate unwinds everything.
        let frame_base = self.stack.len();
        let frame = self.carve_frame(scope, args, Some(this_value), false);
        let caller_ip = self.activation.ip;
        let caller_completion =
            std::mem::replace(&mut self.activation.completion, Value::Undefined);
        let caller_completion_is_empty = self.activation.completion_is_empty;
        self.activation.completion_is_empty = true;
        // Cut 35 slice 25: no accumulator save/restore — `acc` is read only
        // by the register executor, and every leaf-inline call site sits in
        // a step-path body where the caller's `acc` is dead (the step path
        // never reads it); a step-path leaf's own loops (`RunRegBody`)
        // clobber it freely.
        // Cut 35 slice 21: a leaf's own fast loop uses the shared
        // `loop_counter` field — save the caller's counter across the run
        // (the leaf's `FastLoopBind` overwrites it, `FastLoopStore` writes
        // it back to the leaf's own binding, and the restore below brings
        // the caller's counter back). Since slice 22 the field is a raw
        // f64, so the save/restore is a plain copy.
        let caller_loop_counter = self.activation.loop_counter;
        self.activation.loop_counter = 0.0;
        let caller_strict = self.activation.strict;
        self.activation.strict = strict;
        // Cut 28/30: a leaf that reads captured per-iteration heads
        // (`LoadPerIteration` etc.) resolves them against its own env; a
        // leaf with context-slot steps resolves them against its own
        // `body_context`. A leaf with neither never touches an env, so the
        // body-context creation and both swaps are skipped. Clone the env
        // only when both `body_context` and `lexical_env` need it — the
        // unconditional clone cost every leaf call two `Rc` atomics (Cut 29).
        let (caller_body_context, caller_lexical_env) = if let Some(environment) = environment {
            let body_env = match args {
                FrameArgs::Slice(slice) => scope.new_body_context(&environment, slice)?,
                FrameArgs::Stack { start, argc } => {
                    let slice = &self.stack[start..start + argc];
                    scope.new_body_context(&environment, slice)?
                }
            };
            let body_env = body_env.unwrap_or(environment);
            if ir.leaf_needs_env {
                (
                    Some(self.activation.body_context.replace(body_env)),
                    Some(std::mem::replace(
                        &mut self.activation.lexical_env,
                        body_env,
                    )),
                )
            } else {
                (Some(self.activation.body_context.replace(body_env)), None)
            }
        } else {
            debug_assert!(!ir.leaf_uses_env);
            (None, None)
        };
        let caller_chain_short = self.activation.chain_short;
        self.activation.chain_short = false;
        // The value stack is unwound to `frame_base` after the run. The
        // list/completion/var-ref stacks need no save/restore: a leaf's
        // steps never touch them (the statement-list, finally, and
        // reference machinery is excluded from leaves). The array-index
        // stack CAN grow (`ArrayBegin` is leaf-eligible — a leaf may build
        // an array literal), so its length is preserved.
        let array_index_stack_len = self.array_index_stack.len();
        self.activation.ip = 0;
        // `run_inner_inner`, not `run_inner`: a leaf error must propagate
        // raw to the caller's `run_inner`, which applies the caller's
        // handler coverage, iterator close, and disposal with the caller's
        // body and the restored `ip`. `run_inner`'s own error machinery
        // would run those against the leaf's empty stacks/tables.
        //
        // A leaf's own loop body can lower to a register run that CALLS OUT
        // (`s += a.m(i)` inside the loop), and a run hands such a call to a
        // driver instead of nesting it. The leaf lane owns no same-stack
        // frame and no driver loop, so it performs the withdrawal here and
        // re-enters the step that owns the run (the run's recorded op
        // resumes it).
        let mut core_work = if crate::ir::core_jit_active() && agent.core_jit_hook.is_some() {
            let core = crate::ir::core_body_ref(ir);
            (core.jit_info.get() == 0)
                .then(|| super::core_body::CoreWorkGuard::new(core, core.code.len()))
        } else {
            None
        };
        let mut outcome = self.run_inner_inner_work(agent, ir, &mut core_work);
        while matches!(outcome, Ok(VmOutcome::Call)) {
            let Some(pending) = self.pending_call.take() else {
                break;
            };
            if let Err(error) = self.complete_call(agent, pending) {
                self.activation.reg_resume = None;
                outcome = Err(error);
                break;
            }
            outcome = self.run_inner_inner_work(agent, ir, &mut core_work);
        }
        self.activation.ip = caller_ip;
        let popped = self.pop_frame();
        debug_assert_eq!(popped, Some(frame));
        self.stack.truncate(frame_base);
        self.activation.completion = caller_completion;
        self.activation.completion_is_empty = caller_completion_is_empty;
        self.activation.loop_counter = caller_loop_counter;
        self.activation.strict = caller_strict;
        if let Some(saved_env) = caller_body_context {
            self.activation.body_context = saved_env;
        }
        if let Some(saved_env) = caller_lexical_env {
            self.activation.lexical_env = saved_env;
        }
        self.activation.chain_short = caller_chain_short;
        self.array_index_stack.truncate(array_index_stack_len);
        match outcome {
            Ok(VmOutcome::Completed(completion)) => Ok(completion),
            Ok(VmOutcome::Suspended(_)) => Err(JsError::new(
                ErrorKind::TypeError,
                "ordinary function suspended unexpectedly".into(),
            )),
            // A leaf body contains no calls, so neither a tail call nor a
            // withdrawn call can escape it.
            Ok(VmOutcome::TailCall(_)) => Err(JsError::new(
                ErrorKind::TypeError,
                "tail call escaped a leaf body".into(),
            )),
            Ok(VmOutcome::Call) => Err(JsError::new(
                ErrorKind::TypeError,
                "withdrawn call escaped a leaf body".into(),
            )),
            // A leaf body carries debug points like any other (the point is
            // transparent to the register lowering), so a pause can reach here.
            Ok(VmOutcome::Paused(_)) => Err(pause_without_run()),
            Err(error) => Err(error),
        }
    }

    /// The register-leaf run core (Cut 35 slice 1): like `run_leaf_body`,
    /// but for a body lowered to [`LeafOp`]s. A register body touches only
    /// the accumulator, its frame segment on the value stack, and (for
    /// captured reads) `body_context`/`lexical_env` — never the `ip`, the
    /// completion, `strict`, `chain_short`, the array-index stack, or the
    /// arguments slice — so the save/restore shrinks to those fields and
    /// the dispatch is the small dedicated `run_leaf_ops` match. The frame
    /// segment layout and the env swap mirror the step path; errors
    /// propagate raw to the caller's `run_inner` exactly like a throwing
    /// step-path leaf.
    #[inline(always)]
    fn run_leaf_regs(
        &mut self,
        agent: &mut Agent,
        ops: &[LeafOp],
        ir: &CompiledBody,
        environment: Option<EnvRef>,
        this_value: Value,
        // The frame source (Cut 35 slice 1): `Alias(base)` overlays the
        // frame on the caller's argument region at `stack[base..]` — every
        // frame slot is a present parameter, so no copy and no push;
        // `Pushed(args)` builds the frame from the copied arguments at the
        // stack top (missing arguments stay `undefined`, spec 10.2.11).
        frame: LeafFrame<'_>,
    ) -> Result<Completion, JsError> {
        let scope = ir.scope.as_ref().expect("a register body is certified");
        crate::call_census::count(crate::call_census::REG_LEAF);
        // Cut 35 slice 23: capture the caller's legacy offset BEFORE the
        // frame match may set it (`CallerSlots` with a legacy caller writes
        // the base into the field).
        let caller_legacy_offset = self.legacy_frame_offset;
        let (frame_base, aliased, pushed_frame) = match frame {
            LeafFrame::Alias { base, argc } => {
                let frame = Frame {
                    base: frame_index(base),
                    len: frame_index(scope.frame_size),
                    offset: 0,
                    args: FrameArgsLoc::Stack {
                        base: frame_index(base),
                        count: frame_index(argc),
                    },
                    new_target: None,
                    derived_this: false,
                    legacy: false,
                };
                self.push_frame(frame);
                (base, true, Some(frame))
            }
            LeafFrame::CallerSlots { base, argc } => {
                // Cut 35 slice 23: the frame IS the caller's frame at
                // `base..` — keep the caller's frame segment active and
                // offset into it; nothing is pushed on the value stack, so
                // nothing is unwound there on exit.
                let frame = if let Some(caller) = self.current_frame() {
                    let caller_base = caller.base;
                    let caller_len = caller.len;
                    let args_base = caller_base as usize + base;
                    let args = if args_base + argc <= self.stack.len() {
                        FrameArgsLoc::Stack {
                            base: frame_index(args_base),
                            count: frame_index(argc),
                        }
                    } else {
                        FrameArgsLoc::None
                    };
                    let frame = Frame {
                        base: caller_base,
                        len: caller_len,
                        offset: frame_index(base),
                        args,
                        new_target: None,
                        derived_this: false,
                        legacy: false,
                    };
                    self.push_frame(frame);
                    Some(frame)
                } else {
                    self.legacy_frame_offset = base;
                    None
                };
                (0, true, frame)
            }
            LeafFrame::Stack { base, argc } => {
                let frame_base = self.stack.len();
                // A construct's arguments may sit inside a compiled caller's
                // working region below the carve base, not at the stack top.
                debug_assert!(base + argc <= frame_base);
                let frame = self.carve_frame(
                    scope,
                    FrameArgs::Stack { start: base, argc },
                    Some(this_value),
                    false,
                );
                (frame_base, false, Some(frame))
            }
            LeafFrame::Pushed(args) => {
                let frame_base = self.stack.len();
                let frame =
                    self.carve_frame(scope, FrameArgs::Slice(args), Some(this_value), false);
                (frame_base, false, Some(frame))
            }
        };
        // Cut 35 slice 25: no accumulator save/restore — `acc` is read only
        // by the register executor, and every leaf-inline call site sits in
        // a step-path body where the caller's `acc` is dead (the step path
        // never reads it); the leaf's first op loads the accumulator from
        // scratch.
        // Cut 28/30 mirror: a per-iteration-reading leaf resolves its
        // `lexical_env` against its own env; a context-reading leaf resolves
        // `body_context`. A register body with neither never touches either
        // field, so both swaps are skipped. (A leaf's own capture context is
        // always empty — leaves create no closures — so `new_body_context`
        // returns `None` and the args are unused for the env setup.)
        let (caller_body_context, caller_lexical_env) = if let Some(environment) = environment {
            let body_env = match frame {
                LeafFrame::Stack { base, argc } => {
                    let slice = &self.stack[base..base + argc];
                    scope.new_body_context(&environment, slice)?
                }
                LeafFrame::Pushed(args) => scope.new_body_context(&environment, args)?,
                LeafFrame::Alias { .. } | LeafFrame::CallerSlots { .. } => {
                    scope.new_body_context(&environment, &[])?
                }
            };
            let body_env = body_env.unwrap_or(environment);
            if ir.leaf_needs_env {
                (
                    Some(self.activation.body_context.replace(body_env)),
                    Some(std::mem::replace(
                        &mut self.activation.lexical_env,
                        body_env,
                    )),
                )
            } else {
                (Some(self.activation.body_context.replace(body_env)), None)
            }
        } else {
            debug_assert!(!ir.leaf_uses_env);
            (None, None)
        };
        let core_work = if crate::ir::core_jit_active() && agent.core_jit_hook.is_some() {
            let core = crate::ir::core_body_ref(ir);
            (core.jit_info.get() == 0).then_some(core.as_ref())
        } else {
            None
        };
        let outcome = self.run_leaf_ops::<false, false>(agent, ops, 0, None, core_work);
        if let Some(frame) = pushed_frame {
            let popped = self.pop_frame();
            debug_assert_eq!(popped, Some(frame));
        }
        self.legacy_frame_offset = caller_legacy_offset;
        // An aliased frame lives in the caller's argument region, which the
        // caller truncates; only a pushed frame is unwound here.
        if !aliased {
            self.stack.truncate(frame_base);
        }
        if let Some(saved_env) = caller_body_context {
            self.activation.body_context = saved_env;
        }
        if let Some(saved_env) = caller_lexical_env {
            self.activation.lexical_env = saved_env;
        }
        outcome
    }

    /// The capture-context env `depth` hops out from the leaf's `body_context`,
    /// skipping the context-transparent envs — the register executor's mirror
    /// of [`Self::context_chain_env`] (which the step path uses). A leaf
    /// creates no closures and cannot change its environment, so the chain
    /// walked here is the same one the step path would see.
    #[inline]
    fn leaf_context_env(&self, depth: usize) -> Result<EnvRef, JsError> {
        let mut env = self.body_context_env();
        let mut hops = depth;
        loop {
            if !is_context_transparent(&env) {
                if hops == 0 {
                    return Ok(env);
                }
                hops -= 1;
            }
            env = env.outer().ok_or_else(|| {
                JsError::new(
                    ErrorKind::ReferenceError,
                    "No outer environment for a capture-context binding".into(),
                )
            })?;
        }
    }

    /// The value of a capture-context slot `depth` hops out from the leaf's
    /// body context — the cold depth>0 arm of `LoadContext`/`BinContext`.
    /// Out of line so the executor's depth-0 path stays small.
    #[cold]
    #[inline(never)]
    fn leaf_outer_slot(&self, depth: usize, index: usize) -> Result<Value, JsError> {
        let env = self.leaf_context_env(depth)?;
        context_env(&env).slot_value(index).ok_or_else(|| {
            JsError::new(
                ErrorKind::ReferenceError,
                "Cannot access a binding before initialization".into(),
            )
        })
    }

    /// Record where a register program must resume: the caller sees the record
    /// and hands the withdrawn call to the driver. The completion
    /// `run_leaf_ops` returns alongside it is meaningless.
    #[inline(always)]
    fn suspend_register_run(&mut self, pc: usize) {
        debug_assert!(u32::try_from(pc).is_ok());
        debug_assert!(self.activation.reg_resume.is_none());
        self.activation.reg_resume = Some(pc as u32);
    }

    /// The register dispatch loop, entered at `start`. The frame segment starts
    /// at `stack[frame_base]` (slot `slot` lives at `frame_base + slot`); `acc`
    /// is the implicit result register, read and written by every op. Every
    /// op mirrors the equivalent step's semantics exactly (including the
    /// `Step::BinaryImm` number-number inline). A lowering always ends in
    /// `ReturnAcc`; the fall-off default completes `Empty` like the step
    /// path's end-of-steps completion.
    ///
    /// A call op does not perform its call: it withdraws the activation onto
    /// the Vm (`pending_call`), records the op to resume at
    /// ([`Self::suspend_register_run`]), and stops the run, so the driver
    /// performs the call with its dispatch frame popped (the same-stack lane)
    /// and re-enters the program afterwards. The resume entry must have already
    /// consumed the call's result — the caller pops it into `acc`, which is
    /// where the call op leaves it.
    #[inline(always)]
    pub(crate) fn run_leaf_ops<const SUSPENDING: bool, const WHOLE_BODY: bool>(
        &mut self,
        agent: &mut Agent,
        ops: &[LeafOp],
        start: usize,
        caller: Option<&std::rc::Rc<CompiledBody>>,
        core_work: Option<&super::core_body::CoreBody>,
    ) -> Result<Completion, JsError> {
        // An exception unwinding out of a planned append loop must not leave the
        // accumulator at its unmaterialized seed: `s` seen by a `catch` has to
        // be the string built so far, not what it was at loop entry. The
        // builder's active slot lives in the current frame (a nested run parks
        // the outer builder), so materialize it here before the error
        // propagates. The pre-generalization plan only admitted non-throwing
        // bodies, so this is a new requirement of a body that also reads
        // `s.length` or does other work.
        match self
            .run_leaf_ops_inner::<SUSPENDING, WHOLE_BODY>(agent, ops, start, caller, core_work)
        {
            Ok(completion) => Ok(completion),
            Err(error) => {
                self.builder_unwind();
                Err(error)
            }
        }
    }

    #[inline(always)]
    fn run_leaf_ops_inner<const SUSPENDING: bool, const WHOLE_BODY: bool>(
        &mut self,
        agent: &mut Agent,
        ops: &[LeafOp],
        start: usize,
        // The caller's own body when the driver owns it (see `run_body_segment`),
        // for the in-loop self-call lane. `None` everywhere else.
        caller: Option<&std::rc::Rc<CompiledBody>>,
        // Present while the core-JIT tier is active and the owning body is still
        // uncompiled: the register runner's work counts toward its admission.
        core_work: Option<&super::core_body::CoreBody>,
    ) -> Result<Completion, JsError> {
        let mut work = core_work.map(|core| super::core_body::CoreWorkGuard::new(core, ops.len()));
        // The number of in-loop self-call frames this program itself pushed:
        // a `ReturnAcc` above this depth returns from a self-call, at it
        // returns from the activation.
        let pc_base = if WHOLE_BODY {
            self.reg_self_pcs.len()
        } else {
            0
        };
        let mut pc = start;
        while let Some(op) = ops.get(pc) {
            pc += 1;
            match op {
                LeafOp::LoadReg { slot, tdz } => {
                    let value = *self.frame_get(*slot);
                    if *tdz && value.is_uninitialized() {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        ));
                    }
                    self.activation.acc = value;
                }
                LeafOp::LoadContext { depth, index } => {
                    // `context_chain_env(0)` mirror: skip the
                    // context-transparent envs (a named function expression's
                    // self-binding scope, a per-iteration copy) that hold
                    // only scaffolding, so the read lands on the capture
                    // context holding the binding. A depth > 0 read walks out
                    // through an enclosing certified body's contexts and is
                    // the cold arm.
                    let index = *index as usize;
                    let value = if *depth == 0 {
                        let mut env = self.body_context_env();
                        while is_context_transparent(&env) {
                            env = env.outer().ok_or_else(|| {
                                JsError::new(
                                    ErrorKind::ReferenceError,
                                    "No outer environment for a capture-context binding".into(),
                                )
                            })?;
                        }
                        context_env(&env).slot_value(index).ok_or_else(|| {
                            JsError::new(
                                ErrorKind::ReferenceError,
                                "Cannot access a binding before initialization".into(),
                            )
                        })?
                    } else {
                        self.leaf_outer_slot(*depth as usize, index)?
                    };
                    self.activation.acc = value;
                }
                LeafOp::LoadPerIter { index } => {
                    // Depth 0: the leaf's own `lexical_env` (the inline run
                    // swapped it to the leaf's per-iteration env).
                    let value = context_env(&self.activation.lexical_env)
                        .slot_value(*index)
                        .ok_or_else(|| {
                            JsError::new(
                                ErrorKind::ReferenceError,
                                "Cannot access a binding before initialization".into(),
                            )
                        })?;
                    self.activation.acc = value;
                }
                LeafOp::LoadCounter => {
                    // Cut 35 slice 16/21: the accumulator-loop counter now
                    // lives in the dedicated `loop_counter` field — read it
                    // directly (no entry push/pop since slice 21); the field
                    // is an f64 since slice 22, so the accumulator takes the
                    // Number wrap.
                    self.activation.acc = Value::Number(self.activation.loop_counter);
                }
                LeafOp::LoadConst(value) => self.activation.acc = *value,
                LeafOp::BinReg { op, slot, tdz } => {
                    if *tdz && self.frame_get(*slot).is_uninitialized() {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        ));
                    }
                    let right = *self.frame_get(*slot);
                    self.activation.acc =
                        Self::binary_inline(agent, *op, &self.activation.acc, &right)?;
                }
                LeafOp::BinContext { op, depth, index } => {
                    // The `context_chain_env(0)` transparent-env walk (see
                    // `LoadContext`); depth > 0 takes the cold outer walk.
                    let index = *index as usize;
                    let right = if *depth == 0 {
                        let mut env = self.body_context_env();
                        while is_context_transparent(&env) {
                            env = env.outer().ok_or_else(|| {
                                JsError::new(
                                    ErrorKind::ReferenceError,
                                    "No outer environment for a capture-context binding".into(),
                                )
                            })?;
                        }
                        context_env(&env).slot_value(index).ok_or_else(|| {
                            JsError::new(
                                ErrorKind::ReferenceError,
                                "Cannot access a binding before initialization".into(),
                            )
                        })?
                    } else {
                        self.leaf_outer_slot(*depth as usize, index)?
                    };
                    self.activation.acc =
                        Self::binary_inline(agent, *op, &self.activation.acc, &right)?;
                }
                LeafOp::BinPerIter { op, index } => {
                    let right = context_env(&self.activation.lexical_env)
                        .slot_value(*index)
                        .ok_or_else(|| {
                            JsError::new(
                                ErrorKind::ReferenceError,
                                "Cannot access a binding before initialization".into(),
                            )
                        })?;
                    self.activation.acc =
                        Self::binary_inline(agent, *op, &self.activation.acc, &right)?;
                }
                LeafOp::BinImm { op, imm } => {
                    // One `as_number` tag check feeds the shared immediate
                    // inline. The per-op smi branch this arm used to try first
                    // was dead — `Value::Number` is always a double and nothing
                    // ever produces an smi (`value.rs`) — so it only added a
                    // tag check and a call before the real path.
                    self.activation.acc = match self
                        .activation
                        .acc
                        .as_number()
                        .and_then(|num| imm_binary_inline(*op, num, *imm))
                    {
                        Some(value) => value,
                        None => crate::expr::apply_binary(
                            agent,
                            *op,
                            &self.activation.acc,
                            &Value::Number(*imm),
                        )?,
                    };
                }
                LeafOp::BinConst { op, value } => {
                    // `x + (1)` compiles to Push(1)/Binary, not BinaryImm;
                    // a const Number right operand inlines the same shape, and
                    // a const String right operand takes the string-string
                    // concat inline (Cut 35 slice 29).
                    self.activation.acc =
                        Self::binary_inline(agent, *op, &self.activation.acc, value)?;
                }
                LeafOp::BinImmLocal { op, slot, tdz, imm } => {
                    // The fused `LoadReg` + `BinImm` (Cut 35 slice 14): the
                    // frame-slot read (with its `tdz` check) then the
                    // number-number inline.
                    if *tdz && self.frame_get(*slot).is_uninitialized() {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        ));
                    }
                    let left = *self.frame_get(*slot);
                    self.activation.acc = reg_bin_imm(agent, *op, &left, *imm)?;
                }
                LeafOp::BinCtxReg {
                    op,
                    depth,
                    index,
                    slot,
                    tdz,
                } => {
                    // The `context_chain_env(0)` transparent-env walk (see
                    // `LoadContext`), then the frame-slot read with its
                    // `tdz` check — the step path's evaluation order
                    // (captured left first, frame right second). Depth > 0
                    // takes the cold outer walk.
                    let index = *index;
                    let left = if *depth == 0 {
                        let mut env = self.body_context_env();
                        while is_context_transparent(&env) {
                            env = env.outer().ok_or_else(|| {
                                JsError::new(
                                    ErrorKind::ReferenceError,
                                    "No outer environment for a capture-context binding".into(),
                                )
                            })?;
                        }
                        context_env(&env).slot_value(index).ok_or_else(|| {
                            JsError::new(
                                ErrorKind::ReferenceError,
                                "Cannot access a binding before initialization".into(),
                            )
                        })?
                    } else {
                        self.leaf_outer_slot(*depth as usize, index)?
                    };
                    if *tdz && self.frame_get(*slot).is_uninitialized() {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        ));
                    }
                    let right = *self.frame_get(*slot);
                    self.activation.acc = Self::binary_inline(agent, *op, &left, &right)?;
                }
                LeafOp::StoreReg { slot, tdz } => {
                    if *tdz && self.frame_get(*slot).is_uninitialized() {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        ));
                    }
                    *self.frame_get_mut(*slot) = self.activation.acc;
                }
                LeafOp::UpdateReg { slot, tdz, op } => {
                    // A statement-position local update (`l++;` as a
                    // statement — the value is discarded): ToNumeric, then
                    // ±1, stored in place (no push). A number in the slot
                    // takes the inline f64 path; anything else (a numeric
                    // string, a BigInt) runs the general updater. The `tdz`
                    // check mirrors `StoreReg`'s.
                    let old = *self.frame_get(*slot);
                    if *tdz && old.is_uninitialized() {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        ));
                    }
                    let new = if let Some(num) = old.as_number() {
                        let delta = if matches!(op, syntax::ast::UpdateOp::Increment) {
                            1.0
                        } else {
                            -1.0
                        };
                        Value::Number(num + delta)
                    } else {
                        let (_, new) = update_value(agent, op, &old)?;
                        new
                    };
                    *self.frame_get_mut(*slot) = new;
                }
                LeafOp::StoreMemberName { name, value } => {
                    // The object is the accumulator; the value comes from the
                    // operand. Mirrors `Step::AssignMemberName` with a plain
                    // `=`: the nullish check, then the L1a warm-store probe
                    // directly (a warm write skips `assign_member`'s call +
                    // op match), then `assign_member` for the fallbacks
                    // (whose pushed result the frame truncate discards).
                    let object = self.activation.acc;
                    if is_nullish(&object) {
                        return Err(nullish_error("Cannot set properties of null"));
                    }
                    let value = self.leaf_operand_value(agent, value)?;
                    if !Self::warm_store_put(agent, &object, *name, value) {
                        self.assign_member(
                            agent,
                            object,
                            PropertyKeyName::Name(*name),
                            None,
                            value,
                            AssignOp::Assign,
                        )?;
                    }
                }
                LeafOp::StoreMemberNameLocal { object_slot, name } => {
                    // The object is the frame slot (read at store time — the
                    // late-read contract, `tdz=false` only), the value is the
                    // accumulator. Mirrors `Step::AssignMemberName` with a
                    // plain `=`: the nullish check, then the L1a warm-store
                    // probe directly, then `assign_member` for the fallbacks.
                    let object = *self.frame_get(*object_slot);
                    if is_nullish(&object) {
                        return Err(nullish_error("Cannot set properties of null"));
                    }
                    let value = self.activation.acc;
                    if !Self::warm_store_put(agent, &object, *name, value) {
                        self.assign_member(
                            agent,
                            object,
                            PropertyKeyName::Name(*name),
                            None,
                            value,
                            AssignOp::Assign,
                        )?;
                    }
                }
                LeafOp::CompoundMemberNameLocal {
                    object_slot,
                    name,
                    op,
                    rhs,
                } => {
                    // The read, the combine, and the store of the three ops
                    // this collapses: the receiver is captured once, before
                    // the read, and the store reuses it.
                    let object = *self.frame_get(*object_slot);
                    let old = match Self::cell_object(&object) {
                        Some(cell) => match Self::member_cell_warm_probe(agent, &cell, *name) {
                            Some(value) => value,
                            None => self.get_member_name(agent, object, *name)?,
                        },
                        None => self.get_member_name(agent, object, *name)?,
                    };
                    let rhs = self.leaf_operand_value(agent, rhs)?;
                    self.activation.acc = Self::binary_inline(agent, *op, &old, &rhs)?;
                    let value = self.activation.acc;
                    if !Self::warm_store_put(agent, &object, *name, value) {
                        self.assign_member(
                            agent,
                            object,
                            PropertyKeyName::Name(*name),
                            None,
                            value,
                            AssignOp::Assign,
                        )?;
                    }
                }
                LeafOp::StoreMemberComputed { key, value } => {
                    // The object is the accumulator; the key and value come
                    // from the operands (neither may be `Acc` — the object
                    // load would have clobbered it). Shares the fast-array
                    // and property-key machinery with the step path.
                    let object = self.activation.acc;
                    let key = self.leaf_operand_value(agent, key)?;
                    let value = self.leaf_operand_value(agent, value)?;
                    self.assign_computed_plain(agent, object, key, value)?;
                }
                LeafOp::StoreMemberComputedSlot {
                    object_slot,
                    key,
                    value,
                } => {
                    // The fused `LoadReg` + `StoreMemberComputed`: the object
                    // is read from its frame slot BEFORE the operands resolve,
                    // exactly as the separate object load captured it.
                    let object = *self.frame_get(*object_slot);
                    let key = self.leaf_operand_value(agent, key)?;
                    let value = self.leaf_operand_value(agent, value)?;
                    self.assign_computed_plain(agent, object, key, value)?;
                }
                LeafOp::StoreMemberComputedLocal { object_slot, key } => {
                    // The object is the frame slot (read at store time — the
                    // late-read contract), the key a `Reg`/`Const` operand,
                    // the value the accumulator. Mirrors `StoreMemberComputed`:
                    // the object load never clobbers the value because it
                    // comes from the slot, so the value can stay in the
                    // accumulator. The pushed result is discarded by the run
                    // truncate.
                    let object = *self.frame_get(*object_slot);
                    let key = self.leaf_operand_value(agent, key)?;
                    self.assign_computed_plain(agent, object, key, self.activation.acc)?;
                }
                LeafOp::CompoundMemberComputedLocal {
                    object_slot,
                    key,
                    op,
                    rhs,
                } => {
                    // The key and the RHS are resolved before the member
                    // read: they are pure operands (a `tdz=false` frame
                    // slot, a constant, or the loop counter for the RHS)
                    // whose loads are stable across the read, so the
                    // engine's evaluation order is preserved.
                    let object = *self.frame_get(*object_slot);
                    let key = self.leaf_operand_value(agent, key)?;
                    let value = self.leaf_operand_value(agent, rhs)?;
                    self.compound_member_computed(agent, object, key, *op, value)?;
                }
                LeafOp::UpdateMemberComputedLocal {
                    object_slot,
                    key,
                    op,
                } => {
                    let object = *self.frame_get(*object_slot);
                    let key = self.leaf_operand_value(agent, key)?;
                    self.update_member_computed(agent, object, key, *op)?;
                }
                LeafOp::GetMemberName { name } => {
                    let object = self.activation.acc;
                    // The same inline warm probe as `GetMemberNameLocal`:
                    // a cell-kind object in the accumulator (a captured or
                    // computed receiver) serves the warm read without the
                    // `get_member_name` out-of-line call; only a miss (or a
                    // non-cell receiver — nullish, a proxy, a typed array)
                    // falls back to it.
                    self.activation.acc = match Self::cell_object(&object) {
                        Some(cell) => match Self::member_cell_warm_probe(agent, &cell, *name) {
                            Some(value) => value,
                            None => self.get_member_name(agent, object, *name)?,
                        },
                        None => self.get_member_name(agent, object, *name)?,
                    };
                }
                LeafOp::GetMemberComputed { key } => {
                    let object = self.activation.acc;
                    let key = self.leaf_operand_value(agent, key)?;
                    self.activation.acc = self.get_member_computed(agent, object, key)?;
                }
                LeafOp::GetMemberNameLocal {
                    object_slot,
                    tdz,
                    name,
                } => {
                    // The hot path reads the frame slot by reference (no
                    // value clone), derives the object part once, and folds
                    // the warm member-cell probe (the value cell, then the
                    // map live-field read) inline — a warm read pays no
                    // out-of-line `member_cell_get` call. Only a miss falls
                    // back to the full `get_member_name`.
                    let object = self.frame_get(*object_slot);
                    if *tdz && object.is_uninitialized() {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        ));
                    }
                    self.activation.acc = match Self::cell_object(object) {
                        Some(cell) => match Self::member_cell_warm_probe(agent, &cell, *name) {
                            Some(value) => value,
                            None => self.get_member_name(agent, *object, *name)?,
                        },
                        None => self.get_member_name(agent, *object, *name)?,
                    };
                }
                LeafOp::GetMemberComputedLocal {
                    object_slot,
                    tdz,
                    key,
                } => {
                    let object = *self.frame_get(*object_slot);
                    if *tdz && object.is_uninitialized() {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        ));
                    }
                    let key = self.leaf_operand_value(agent, key)?;
                    self.activation.acc = self.get_member_computed(agent, object, key)?;
                }
                LeafOp::PushAcc => self.stack.push(self.activation.acc),
                LeafOp::PushReg { slot, tdz } => {
                    let value = *self.frame_get(*slot);
                    if *tdz && value.is_uninitialized() {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        ));
                    }
                    self.stack.push(value);
                }
                LeafOp::CallFastSlot {
                    callee_slot,
                    argc,
                    span,
                } => {
                    self.set_site(agent, *span);
                    self.do_call_fast_slot(agent, *callee_slot, None, *argc as usize)?;
                    if SUSPENDING {
                        if self.pending_call.is_some() {
                            self.suspend_register_run(pc);
                            return Ok(Completion::Empty);
                        }
                    } else if let Some(pending) = self.pending_call.take() {
                        // Unreachable: a leaf body has no call step, so its
                        // ops have no call op.
                        self.complete_call(agent, pending)?;
                    }
                    self.activation.acc = self.pop();
                }
                LeafOp::CallFast {
                    argc,
                    direct_eval,
                    span,
                } => {
                    self.set_site(agent, *span);
                    // The stack-callee form of the in-loop self-call (the
                    // nested recursive function shape): `[this, callee, args..]`
                    // is already on the stack, so the callee needs no name
                    // resolution at all.
                    if SUSPENDING
                        && WHOLE_BODY
                        && !*direct_eval
                        && self.try_inline_self_call_on_stack(agent, *argc as usize, caller)?
                    {
                        debug_assert!(u32::try_from(pc).is_ok());
                        self.reg_self_pcs.push(pc as u32);
                        pc = 0;
                        continue;
                    }
                    self.do_call_fast(agent, *argc as usize, *direct_eval)?;
                    if SUSPENDING {
                        if self.pending_call.is_some() {
                            self.suspend_register_run(pc);
                            return Ok(Completion::Empty);
                        }
                    } else if let Some(pending) = self.pending_call.take() {
                        // Unreachable: a leaf body has no call step, so its
                        // ops have no call op.
                        self.complete_call(agent, pending)?;
                    }
                    self.activation.acc = self.pop();
                }
                LeafOp::CallFastIdent {
                    name,
                    argc,
                    env_constant,
                    span,
                } => {
                    self.set_site(agent, *span);
                    // A call to the closure this activation runs is a frame
                    // push, not a withdrawal: the same op program restarts at
                    // 0 for the callee and resumes at the parked op when it
                    // returns, all without a driver round-trip.
                    if SUSPENDING
                        && WHOLE_BODY
                        && self.try_inline_self_call(
                            agent,
                            *name,
                            *argc as usize,
                            *env_constant,
                            caller,
                        )?
                    {
                        debug_assert!(u32::try_from(pc).is_ok());
                        self.reg_self_pcs.push(pc as u32);
                        pc = 0;
                        continue;
                    }
                    self.do_call_fast_ident(agent, *name, *argc as usize, *env_constant)?;
                    if SUSPENDING {
                        if self.pending_call.is_some() {
                            self.suspend_register_run(pc);
                            return Ok(Completion::Empty);
                        }
                    } else if let Some(pending) = self.pending_call.take() {
                        // Unreachable: a leaf body has no call step, so its
                        // ops have no call op.
                        self.complete_call(agent, pending)?;
                    }
                    self.activation.acc = self.pop();
                }
                LeafOp::BinAccPop { op } => {
                    let left = self.pop();
                    self.activation.acc =
                        Self::binary_inline(agent, *op, &left, &self.activation.acc)?;
                }
                LeafOp::UpdateAcc { op } => {
                    // The statement-position member update: ToNumeric, then
                    // ±1 (update_value). A number in the accumulator takes
                    // the inline f64 path; anything else (a numeric string,
                    // a BigInt) runs the general updater.
                    if let Some(num) = self.activation.acc.as_number() {
                        let delta = if matches!(op, syntax::ast::UpdateOp::Increment) {
                            1.0
                        } else {
                            -1.0
                        };
                        self.activation.acc = Value::Number(num + delta);
                    } else {
                        let (_, new) = update_value(agent, op, &self.activation.acc)?;
                        self.activation.acc = new;
                    }
                }
                LeafOp::BinLeftReg { op, slot } => {
                    let left = *self.frame_get(*slot);
                    self.activation.acc =
                        Self::binary_inline(agent, *op, &left, &self.activation.acc)?;
                }
                LeafOp::BinStoreReg { op, slot } => {
                    // The fused tail of a slot-left binary stored back into
                    // the SAME slot (a statement-position `s op= <rhs>`
                    // whose RHS is in the accumulator): copy the slot,
                    // combine with the accumulator, write the result back —
                    // the `[BinLeftReg, StoreReg]` pair in one dispatch.
                    let left = *self.frame_get(*slot);
                    let result = Self::binary_inline(agent, *op, &left, &self.activation.acc)?;
                    self.activation.acc = result;
                    *self.frame_get_mut(*slot) = result;
                }
                LeafOp::BuilderAppend { slot } => {
                    self.builder_append(agent, *slot)?;
                }
                LeafOp::BuilderLength { slot } => {
                    self.activation.acc = self.builder_length(agent, *slot)?;
                }
                LeafOp::BinStoreNum { op, rhs, .. } => {
                    // Route B: the loop-carried Number slot lives in
                    // `Vm::loop_num` (f64) for the loop's duration; the frame
                    // slot is written back by the loop's `FastLoopStore`. The
                    // compile-time plan proves both operands are Numbers, so
                    // the recipe forms run in raw f64 (no `Value` round-trip);
                    // the general `Acc` form takes the shared `binary_inline`.
                    match rhs {
                        NumRhs::Acc => {
                            let left = Value::Number(self.activation.loop_num);
                            let result =
                                Self::binary_inline(agent, *op, &left, &self.activation.acc)?;
                            self.activation.acc = result;
                            self.activation.loop_num =
                                result.as_number().unwrap_or(self.activation.loop_num);
                        }
                        NumRhs::Imm(imm) => {
                            self.activation.loop_num =
                                num_arith(*op, self.activation.loop_num, *imm);
                            self.activation.acc = Value::Number(self.activation.loop_num);
                        }
                        NumRhs::Counter => {
                            self.activation.loop_num = num_arith(
                                *op,
                                self.activation.loop_num,
                                self.activation.loop_counter,
                            );
                            self.activation.acc = Value::Number(self.activation.loop_num);
                        }
                        NumRhs::CounterImm { op: inner, imm } => {
                            let right = num_arith(*inner, self.activation.loop_counter, *imm);
                            self.activation.loop_num =
                                num_arith(*op, self.activation.loop_num, right);
                            self.activation.acc = Value::Number(self.activation.loop_num);
                        }
                        NumRhs::CounterImm2 {
                            op1,
                            imm1,
                            op2,
                            imm2,
                        } => {
                            let mid = num_arith(*op1, self.activation.loop_counter, *imm1);
                            let right = num_arith(*op2, mid, *imm2);
                            self.activation.loop_num =
                                num_arith(*op, self.activation.loop_num, right);
                            self.activation.acc = Value::Number(self.activation.loop_num);
                        }
                        NumRhs::Slot(slot) => {
                            // The plan proved this loop-invariant slot holds a
                            // Number (the hoist guard); a non-Number here is a
                            // compiler bug, so surface it as NaN, not 0.
                            let value = *self.frame_get(*slot);
                            let right = value.as_number().unwrap_or(f64::NAN);
                            self.activation.loop_num =
                                num_arith(*op, self.activation.loop_num, right);
                            self.activation.acc = Value::Number(self.activation.loop_num);
                        }
                    }
                }
                LeafOp::BinStoreInt { op, rhs, mask, .. } => {
                    // Route B (int32): the accumulator is an int32-valued f64 in
                    // `Vm::loop_num`. A proven rhs runs as a wrapping i32 op (the
                    // spec's `ToInt32`, with the trailing truncation the mask AND);
                    // the unproven `CounterChecked` computes the spec's f64 op then
                    // `ToInt32`, staying exact for a counter outside int32.
                    let left = self.activation.loop_num as i32;
                    let res = match rhs {
                        IntRhs::Imm(i) => wrap_int(*op, left, *i) & *mask,
                        IntRhs::Counter => {
                            wrap_int(*op, left, self.activation.loop_counter as i32) & *mask
                        }
                        IntRhs::CounterBit { op: bit, imm } => {
                            let right = bitwise_i32(
                                *bit,
                                crux::convert::to_int32(self.activation.loop_counter),
                                *imm,
                            );
                            wrap_int(*op, left, right) & *mask
                        }
                        IntRhs::Acc => {
                            wrap_int(
                                *op,
                                left,
                                self.activation.acc.as_number().unwrap_or(0.0) as i32,
                            ) & *mask
                        }
                        IntRhs::CounterChecked => {
                            let combined = match op {
                                BinaryOp::Add => {
                                    self.activation.loop_num + self.activation.loop_counter
                                }
                                BinaryOp::Sub => {
                                    self.activation.loop_num - self.activation.loop_counter
                                }
                                BinaryOp::Mul => {
                                    self.activation.loop_num * self.activation.loop_counter
                                }
                                _ => unreachable!("plan_loop_int admits only is_int_wrap ops"),
                            };
                            crux::convert::to_int32(combined) & *mask
                        }
                    };
                    self.activation.loop_num = res as f64;
                    self.activation.acc = Value::Number(self.activation.loop_num);
                }
                LeafOp::BinRemConst { divisor } => {
                    // The plan proved the accumulator integral and the divisor a
                    // nonzero i32, so the f64 `%` (fmod, the dividend's sign) is
                    // exact — and Rust's `f64 %` is that `fmod`.
                    let lhs = self.activation.acc.as_number().unwrap_or(f64::NAN);
                    self.activation.acc = Value::Number(lhs % f64::from(*divisor));
                }
                LeafOp::ReturnAcc => {
                    if WHOLE_BODY && self.reg_self_pcs.len() > pc_base {
                        // The callee's return: land its value at the call site
                        // and continue the caller's op program where it stopped.
                        let resume =
                            self.reg_self_pcs.last().copied().expect("checked above") as usize;
                        self.pop_inline_call(agent, Some(self.activation.acc));
                        self.activation.acc = self.pop();
                        pc = resume;
                        continue;
                    }
                    return Ok(Completion::Return(self.activation.acc));
                }
                LeafOp::Jump(target) => {
                    if let Some(work) = work.as_mut() {
                        work.note_jump(*target, pc);
                    }
                    pc = *target;
                }
                LeafOp::JumpIfFalsy(target) => {
                    // `truthy`, not `to_boolean`: a comparison's result is a
                    // Boolean, and the cross-crate call for it is the one
                    // outlined call this branch does not need (the step path's
                    // `JumpIfFalse` already uses the same fast path).
                    if !truthy(&self.activation.acc) {
                        if let Some(work) = work.as_mut() {
                            work.note_jump(*target, pc);
                        }
                        pc = *target;
                    }
                }
            }
        }
        debug_assert!(
            !WHOLE_BODY || self.reg_self_pcs.len() == pc_base,
            "a register program ends in ReturnAcc",
        );
        Ok(Completion::Empty)
    }

    /// The number-number arithmetic inline shared by the register binary ops
    /// (Cut 35 slice 10) and `Step::Binary`: two tag checks + a direct op for
    /// the arithmetic shapes, falling back to the general `apply_binary` for
    /// anything else (mirrors `Step::BinaryImm`'s inline). The Add case is
    /// `apply_binary`'s own number-number fast path, inlined to skip the call;
    /// the string-string Add case (Cut 35 slice 29) routes the rope concat
    /// through a cold helper — inlining the concat body at every call site
    /// bloats the number loops' icache (measured ~3-6ns/call on the closure
    /// and call rows, Cut 35 slice 30). Everything past the number checks
    /// lives in `binary_inline_slow`, so the fast path folds into each arm
    /// with `#[inline(always)]` without dragging the general evaluator along.
    #[inline(always)]
    pub(crate) fn binary_inline(
        agent: &mut Agent,
        op: BinaryOp,
        left: &Value,
        right: &Value,
    ) -> Result<Value, JsError> {
        // `as_number` covers both the double and (a future) smi tag, so one
        // check per operand reaches every arithmetic/relational/bitwise shape.
        // No smi is produced today (`Value::Number` is always a double, see
        // `value.rs`), so a dedicated smi fast path here was dead weight.
        if let (Some(left), Some(right)) = (left.as_number(), right.as_number()) {
            let to_int32 = crux::convert::to_int32;
            let to_uint32 = |value: f64| crux::convert::to_int32(value) as u32;
            match op {
                BinaryOp::Add => return Ok(Value::Number(left + right)),
                BinaryOp::Sub => return Ok(Value::Number(left - right)),
                BinaryOp::Mul => return Ok(Value::Number(left * right)),
                BinaryOp::Div => return Ok(Value::Number(left / right)),
                BinaryOp::Rem => return Ok(Value::Number(left % right)),
                // Not `powf`: the spec's `|base| = 1` with an infinite
                // exponent is NaN (and `1 ** NaN` is NaN, `NaN ** 0` is 1).
                BinaryOp::Exp => {
                    return Ok(Value::Number(crate::expr::number_exponentiate(left, right)));
                }
                // Two Numbers: ToInt32/ToUint32 over the raw f64 — the same
                // shape `bitwise_binary` runs, inlined so a masked index or an
                // `| 0` int-coercion in a register body does not pay a call.
                BinaryOp::LeftShift => {
                    return Ok(Value::Number(
                        (to_int32(left) << (to_uint32(right) & 0x1F)) as f64,
                    ));
                }
                BinaryOp::RightShift => {
                    return Ok(Value::Number(
                        (to_int32(left) >> (to_uint32(right) & 0x1F)) as f64,
                    ));
                }
                BinaryOp::UnsignedRightShift => {
                    return Ok(Value::Number(
                        (to_uint32(left) >> (to_uint32(right) & 0x1F)) as f64,
                    ));
                }
                BinaryOp::BitAnd => {
                    return Ok(Value::Number((to_int32(left) & to_int32(right)) as f64));
                }
                BinaryOp::BitXor => {
                    return Ok(Value::Number((to_int32(left) ^ to_int32(right)) as f64));
                }
                BinaryOp::BitOr => {
                    return Ok(Value::Number((to_int32(left) | to_int32(right)) as f64));
                }
                _ => {}
            }
        }
        Self::binary_inline_slow(agent, op, left, right)
    }

    /// The cold half of [`Self::binary_inline`]: string concatenation and the
    /// fully general binary evaluator. Kept out of line so the number fast
    /// path above can inline into every register-executor arm.
    #[inline(never)]
    fn binary_inline_slow(
        agent: &mut Agent,
        op: BinaryOp,
        left: &Value,
        right: &Value,
    ) -> Result<Value, JsError> {
        if op == BinaryOp::Add {
            if let Some(value) = Self::concat_strings(left, right) {
                return Ok(value);
            }
            if let Some(value) = crate::expr::concat_primitive(left, right) {
                return Ok(value);
            }
        }
        crate::expr::apply_binary(agent, op, left, right)
    }

    /// The string-string `Add` fast path: the rope concat, kept out of the
    /// inline (a cold call — strings are not the register ops' hot shape).
    #[inline(never)]
    fn concat_strings(left: &Value, right: &Value) -> Option<Value> {
        if let (Some(left), Some(right)) = (left.as_string(), right.as_string()) {
            Some(Value::String(JsString::concat(&left, &right)))
        } else {
            None
        }
    }

    /// Load a register operand to a value for a store op, mirroring the
    /// `LoadReg`/`LoadContext`/`LoadPerIter`/`LoadConst` ops' semantics
    /// (including the TDZ and context-transparent-env walks). The hot arms
    /// (a frame slot, a constant, the counter, and a Number post-increment)
    /// stay here; the env walks and the non-Number update go out of line so
    /// their coercion and BigInt machinery does not bloat the hot loader.
    #[inline]
    fn leaf_operand_value(
        &mut self,
        agent: &mut Agent,
        operand: &RegOperand,
    ) -> Result<Value, JsError> {
        match operand {
            RegOperand::Acc => Ok(self.activation.acc),
            RegOperand::Reg { slot, tdz } => {
                let value = *self.frame_get(*slot);
                if *tdz && value.is_uninitialized() {
                    return Err(uninitialized_binding_error());
                }
                Ok(value)
            }
            RegOperand::Const(value) => Ok(*value),
            // The loop counter lives in the dedicated `loop_counter` field
            // (Cut 35 slice 21: no entry push — the field IS the storage, so
            // the operand reads it directly, mirroring `LeafOp::LoadCounter`
            // and the JIT's `counter_bits`). The read-count guard keeps the
            // shadow stack at most two `Counter` entries.
            RegOperand::Counter => Ok(Value::Number(self.activation.loop_counter)),
            RegOperand::PostInc { slot, tdz, op } => {
                // A post-increment key: read the slot, write the update back,
                // yield the OLD value — exactly what the `UpdateLocal` step
                // (postfix) computes, with the same TDZ check. The write-back
                // runs before the store machinery's nullish check, matching
                // JS evaluation order (`l++` fully evaluates before the
                // [[Set]] throws on a nullish receiver).
                let old = *self.frame_get(*slot);
                if *tdz && old.is_uninitialized() {
                    return Err(uninitialized_binding_error());
                }
                // A slot that already holds a Number updates on the raw f64:
                // the postfix key (`a[l++] = v` on the buildString rows) skips
                // the ToNumeric/ToPrimitive dispatch in `update_value`, which
                // re-boxes and re-coerces a value that is provably a Number.
                // Number is closed under `++`/`--` (NaN and the infinities
                // included), and the old value is the yielded key unchanged, so
                // the fast path is exactly `update_value`'s Number branch.
                if let ValueKind::Number(number) = old.kind() {
                    let delta = if matches!(op, UpdateOp::Increment) {
                        1.0
                    } else {
                        -1.0
                    };
                    *self.frame_get_mut(*slot) = Value::Number(number + delta);
                    return Ok(old);
                }
                self.post_inc_operand_slow(agent, *slot, *op, old)
            }
            RegOperand::Ctx { .. } | RegOperand::PerIter { .. } | RegOperand::Spilled => {
                self.leaf_operand_env_slow(operand)
            }
        }
    }

    /// The non-Number post-increment operand (`update_value`'s ToNumeric
    /// path — a String, an object with `valueOf`, a BigInt): out of line so
    /// the coercion/BigInt machinery does not bloat `leaf_operand_value`.
    #[inline(never)]
    fn post_inc_operand_slow(
        &mut self,
        agent: &mut Agent,
        slot: usize,
        op: UpdateOp,
        old: Value,
    ) -> Result<Value, JsError> {
        let (old_numeric, new) = update_value(agent, &op, &old)?;
        *self.frame_get_mut(slot) = new;
        Ok(old_numeric)
    }

    /// The env-path operand arms (a capture-context binding, a per-iteration
    /// binding, or the compiler-bug spill): out of line, since the env chain
    /// walks are cold for the register stores that read a plain frame slot.
    #[inline(never)]
    fn leaf_operand_env_slow(&self, operand: &RegOperand) -> Result<Value, JsError> {
        match operand {
            RegOperand::Ctx { depth, index } => {
                let env = self.leaf_context_env(*depth as usize)?;
                context_env(&env)
                    .slot_value(*index as usize)
                    .ok_or_else(|| {
                        JsError::new(
                            ErrorKind::ReferenceError,
                            "Cannot access a binding before initialization".into(),
                        )
                    })
            }
            RegOperand::PerIter { index } => context_env(&self.activation.lexical_env)
                .slot_value(*index)
                .ok_or_else(|| {
                    JsError::new(
                        ErrorKind::ReferenceError,
                        "Cannot access a binding before initialization".into(),
                    )
                }),
            // The lowering rejects spilled keys/values; a reaching spill
            // would be a compiler bug.
            RegOperand::Spilled => Err(JsError::new(
                ErrorKind::SyntaxError,
                "spilled register operand cannot be re-loaded".into(),
            )),
            _ => unreachable!("a hot operand arm reached the env slow path"),
        }
    }

    /// OrdinaryCallBindThis for a certified body (Cut 3 continuation): a
    /// non-arrow body's `this` slot gets the call's `this` — strict keeps it
    /// as-is; sloppy coerces undefined/null to the global object and boxes
    /// primitives. An arrow (lexical `this`) has no slot; the value is
    /// unused.
    fn bind_this_value(
        &mut self,
        agent: &mut Agent,
        scope: &ScopeInfo,
        strict: bool,
        this: Value,
    ) -> Result<Value, JsError> {
        if scope.this_slot.is_none() {
            return Ok(Value::Undefined);
        }
        if strict {
            return Ok(this);
        }
        match this.kind() {
            ValueKind::Undefined | ValueKind::Null => {
                // Same-realm guard: the caller's global is the leaf's.
                let global = self.global_object(agent)?;
                Ok(Value::Object(global))
            }
            ValueKind::Object(_) | ValueKind::Function(_) => Ok(this),
            _ => crate::context::to_object(agent, &this),
        }
    }

    /// The leaf-call completion to a value (the `do_call_fast` inline path):
    /// a `return` wins, a fall-off yields `undefined`, a thrown value
    /// surfaces as the engine error the outer `run_inner` would have
    /// produced, and an escaped break/continue is illegal.
    fn leaf_completion_result(completion: Completion) -> Result<Value, JsError> {
        match completion {
            Completion::Return(value) => Ok(value),
            Completion::Normal(_) | Completion::Empty => Ok(Value::Undefined),
            Completion::Throw(value) => Err(crate::flow::uncaught_error(value)),
            Completion::Break { .. } | Completion::Continue { .. } => Err(JsError::new(
                ErrorKind::SyntaxError,
                "Illegal break/continue statement".into(),
            )),
        }
    }

    /// The leaf-inline construct path (Cut 25): OrdinaryCreateFromConstructor
    /// plus the base-constructor return rule — an object `return` wins,
    /// anything else yields `this` — mirroring `ordinary_construct`'s
    /// certified fast path without the context push.
    #[allow(clippy::too_many_arguments)]
    fn run_leaf_construct(
        &mut self,
        agent: &mut Agent,
        ir: &std::rc::Rc<CompiledBody>,
        environment: Option<EnvRef>,
        strict: bool,
        new_target: &Value,
        args: ConstructArgs<'_>,
        shared: Option<(*mut std::os::raw::c_void, usize)>,
    ) -> Result<Value, JsError> {
        let this = crate::function::construct_this_object(agent, new_target)?;
        // The shared-ctx construct leaf run (the compiled caller's helper):
        // when the caller's machine code provided its ctx + current working
        // sp, an environment-free leaf body runs directly on the CALLER's ctx
        // with its frame carved from the caller's buffer — no per-construct
        // JitCallContext/private-buffer/root rebuild. Any doubt (an env
        // leaf, the body not compiled, no room above `sp`) falls through to
        // the materialize-args + `run_jit_leaf` path below.
        if let Some((ctx_ptr, sp)) = shared
            && environment.is_none()
            && let Some(value) =
                self.try_shared_construct_leaf(agent, strict, this, ir, args, ctx_ptr, sp)?
        {
            // spec 10.2.1 [[Construct]] steps 15-21 (base): an object
            // return wins; anything else falls back to `this`.
            return match value.kind() {
                ValueKind::Object(_) | ValueKind::Function(_) => Ok(value),
                _ => Ok(this),
            };
        }
        // The JIT path: the machine code reads its arguments off the value
        // stack (its frame is a private buffer), so a slice source is
        // materialized first — the same layout the leaf-inline run uses —
        // while a stack source is already in place; the base-constructor
        // result rule applies to the returned value (an object/function
        // return wins, else `this`).
        if agent.jit_hook.is_some() {
            let ran = match args {
                ConstructArgs::Slice(slice) => self.run_jit_leaf_from(
                    agent,
                    this,
                    ir,
                    strict,
                    0,
                    environment,
                    FrameArgs::Slice(slice),
                    self.stack.len(),
                )?,
                ConstructArgs::Stack { start, argc } => {
                    let top = self.stack.len();
                    // A call site's arguments at the stack top are replaced by
                    // the result; arguments inside a compiled caller's working
                    // region (not at the top) stay in place and the result is
                    // pushed above them for `run_leaf_construct` to pop.
                    let pre_call = if start + argc == top { start } else { top };
                    self.run_jit_leaf_from(
                        agent,
                        this,
                        ir,
                        strict,
                        0,
                        environment,
                        FrameArgs::Stack { start, argc },
                        pre_call,
                    )?
                }
            };
            if ran {
                let value = self.pop();
                return match value.kind() {
                    ValueKind::Object(_) | ValueKind::Function(_) => Ok(value),
                    _ => Ok(this),
                };
            }
        }
        let completion =
            self.run_leaf_body(agent, ir, environment, strict, this, args.frame_args())?;
        // spec 10.2.1 [[Construct]] steps 15-21 (base): an object return
        // wins; anything else falls back to `this`.
        match completion {
            Completion::Return(value) => match value.kind() {
                ValueKind::Object(_) | ValueKind::Function(_) => Ok(value),
                _ => Ok(this),
            },
            Completion::Normal(_) | Completion::Empty => Ok(this),
            Completion::Throw(value) => Err(crate::flow::uncaught_error(value)),
            Completion::Break { .. } | Completion::Continue { .. } => Err(JsError::new(
                ErrorKind::SyntaxError,
                "Illegal break/continue statement".into(),
            )),
        }
    }

    /// The shared-ctx construct-leaf run (the compiled caller's helper
    /// path): run the leaf body's compiled entry on the CALLER's live
    /// `JitCallContext` with its frame carved from the caller's working
    /// buffer just above the caller's current `sp` — no per-construct ctx
    /// rebuild, private buffer, or re-rooting (the caller's whole buffer is
    /// rooted for the duration of its run, exactly the region `emit_call`'s
    /// machine leaf-inline carves into). Restricted to environment-free
    /// leaves (an env leaf needs the per-run env swap `run_jit_leaf` does)
    /// and leaves with a `this` slot (a base constructor always has one).
    /// Returns `Ok(None)` when the shared run cannot serve the body (no JIT
    /// hook, the depth cap, the body not compiled, no room above `sp`) — the
    /// caller falls back to `run_jit_leaf`. `Ok(Some(value))` is the leaf's
    /// result (the caller applies the base-constructor return rule).
    #[allow(clippy::too_many_arguments)]
    fn try_shared_construct_leaf(
        &mut self,
        agent: &mut Agent,
        strict: bool,
        this: Value,
        ir: &std::rc::Rc<CompiledBody>,
        args: ConstructArgs<'_>,
        ctx_ptr: *mut std::os::raw::c_void,
        sp: usize,
    ) -> Result<Option<Value>, JsError> {
        let Some(hook) = agent.jit_hook else {
            return Ok(None);
        };
        if agent.jit_depth >= crate::jit::MAX_JIT_DEPTH {
            return Ok(None);
        }
        let scope = ir.scope.as_ref().expect("a leaf is certified");
        // A base-constructor leaf may have no `this` slot (an empty body or
        // one that never references `this`) — the frame then simply carries
        // no `this`, and the receiver is returned by the caller's return
        // rule regardless.
        // The per-body compiled entry (see `run_jit_leaf`): null means not
        // JIT-compilable — fall back.
        let info_ptr = crate::jit::lookup_info_for(agent, hook, ir, agent.jit_depth > 0);
        if info_ptr.is_null() {
            return Ok(None);
        }
        let info = unsafe { &*info_ptr };
        // A deopt-bearing body must not be run through this lane: it treats the
        // return as a value, so a `DISPATCH_DEOPT` would surface as a bogus one.
        // Fall back to the general construct path (the non-leaf lane), which
        // resumes.
        if info.deopts {
            return Ok(None);
        }
        let ctx = unsafe { &mut *(ctx_ptr as *mut crate::jit::JitCallContext) };
        // The frame + working area + helper slack must fit above `sp` in the
        // caller's buffer (the machine code's current working pointer is the
        // carve base; the region above it is transient free space up to
        // `buf_end`, the same check the machine leaf-inline applies).
        let need_slots = scope.frame_size + info.stack_usage + crate::jit::JIT_STACK_SLACK;
        let bytes = need_slots * std::mem::size_of::<Value>();
        let buf_end = ctx.buf_end as usize;
        if sp.checked_add(bytes).is_none_or(|end| end > buf_end) {
            return Ok(None);
        }
        // The frame fill mirrors `run_jit_leaf`: `this` in its slot, the
        // params from the construct args (missing stay undefined), the TDZ
        // slots uninitialized, the vars undefined. The carve is inside the
        // caller's rooted buffer, so the values it holds are rooted.
        let this_value = self.bind_this_value(agent, scope, strict, this)?;
        let stack_len = self.stack.len();
        let frame_ptr = sp as *mut Value;
        // Write each slot once through the raw pointer while reading the
        // stack-backed argument source by index. With the source one slot
        // above a carve base inside the same working region, each write lags
        // the read it follows (the base is below the argument source), so the
        // in-place frame never clobbers an unread argument.
        for slot in 0..scope.frame_size {
            let value = if Some(slot) == scope.this_slot {
                this_value
            } else if slot < scope.arity {
                args.get(self, slot).unwrap_or(Value::Undefined)
            } else if scope.tdz_store.get(slot).copied().unwrap_or(false) {
                Value::uninitialized()
            } else {
                Value::Undefined
            };
            // SAFETY: `frame_ptr` points at the `frame_size + stack_usage +
            // slack` segment checked above in the caller's buffer.
            unsafe { frame_ptr.add(slot).write(value) };
        }
        let entry: crate::jit::JitEntry = unsafe { std::mem::transmute(info.entry) };
        let stack_ptr =
            (sp + scope.frame_size * std::mem::size_of::<Value>()) as *mut std::os::raw::c_void;
        agent.jit_depth += 1;
        let result = unsafe { (entry)(frame_ptr as *mut std::os::raw::c_void, stack_ptr, ctx_ptr) };
        agent.jit_depth -= 1;
        // The leaf's helpers keep the VM value stack balanced; be
        // conservative like `run_jit_leaf` and drop anything transient.
        self.stack.truncate(stack_len);
        if ctx.pending {
            // The leaf's own throwing slow path set the pending byte (and
            // error); surface it — the caller helper re-routes it through
            // the pending ABI.
            return Err(ctx.error.take().expect("a pending JIT error is present"));
        }
        Ok(Some(Value::from_bits(result)))
    }

    /// The shared `Step::Construct` core (the interpreter handler and the
    /// JIT's `construct` helper): pop the argument boundary, then run the
    /// certified base-constructor LEAF inline when the callee qualifies
    /// (mirroring `do_call_fast`'s leaf cache read) or the general
    /// construct machinery otherwise. The callee was popped by the caller;
    /// the args sit in `self.args` above the boundary.
    pub(crate) fn step_construct(
        &mut self,
        agent: &mut Agent,
        callee: Value,
    ) -> Result<Value, JsError> {
        self.step_construct_impl(agent, callee, None)
    }

    /// The JIT helper's construct entry: like [`Self::step_construct`], but
    /// the caller's machine code also passes its live `JitCallContext` and
    /// current working-stack pointer, so an environment-free certified leaf
    /// body can run directly on that ctx with a frame carved from the
    /// caller's buffer (see `run_leaf_construct`).
    pub(crate) fn step_construct_shared(
        &mut self,
        agent: &mut Agent,
        callee: Value,
        ctx: *mut std::os::raw::c_void,
        sp: u64,
    ) -> Result<Value, JsError> {
        self.step_construct_impl(agent, callee, Some((ctx, sp as usize)))
    }

    fn step_construct_impl(
        &mut self,
        agent: &mut Agent,
        callee: Value,
        shared: Option<(*mut std::os::raw::c_void, usize)>,
    ) -> Result<Value, JsError> {
        let base = self.args_base_stack.pop().ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                "Construct without an argument boundary".into(),
            )
        })?;
        let argc = self.args.len() - base;
        if self.stack.len().saturating_add(argc) <= self.stack_cap {
            // Move the argument vector onto the value stack (both are traced;
            // the pushes precede the truncate) so the construct core reads a
            // stack range instead of copying into a buffer.
            let start = self.stack.len();
            for index in base..self.args.len() {
                let value = self.args[index];
                self.stack.push(value);
            }
            self.args.truncate(base);
            let result = self.step_construct_from_source(
                agent,
                callee,
                ConstructArgs::Stack { start, argc },
                shared,
            );
            self.stack.truncate(start);
            return result;
        }
        // A stack that cannot hold the argument region falls back to an
        // owned copy (the arguments are not contiguous in `vm.stack`, and a
        // pinned JIT buffer must not grow the value stack).
        let args = self.args.split_off(base);
        self.step_construct_from_args(agent, callee, &args, shared)
    }

    /// The construct core over an argument slice: the interpreter's
    /// `Step::Construct` fallback and the JIT's fused `construct_args` helper.
    /// Every lane below may allocate before the arguments are stored (the leaf
    /// lane's `this` allocation, the certified lane's frame setup, the general
    /// lane's env records), and a slice `args` is a Rust buffer the collector
    /// cannot see, so root the callee and the arguments for the whole core.
    pub(crate) fn step_construct_from_args(
        &mut self,
        agent: &mut Agent,
        callee: Value,
        args: &[Value],
        shared: Option<(*mut std::os::raw::c_void, usize)>,
    ) -> Result<Value, JsError> {
        self.step_construct_from_raw_args(agent, callee, args.as_ptr(), args.len(), shared)
    }

    /// The construct core from a raw pointer + count (the JIT's
    /// `construct_args` helper). A pointer that addresses a live range of this
    /// Vm's value stack is consumed as a stack range with no slice aliasing the
    /// mutable stack; an external buffer is borrowed as a slice and rooted by
    /// the shared core. Only external slices that are not contiguous in
    /// `vm.stack` take the copy fallbacks.
    pub(crate) fn step_construct_from_raw_args(
        &mut self,
        agent: &mut Agent,
        callee: Value,
        args: *const Value,
        argc: usize,
        shared: Option<(*mut std::os::raw::c_void, usize)>,
    ) -> Result<Value, JsError> {
        if let Some((start, count)) = self.stack_args_range(args, argc) {
            return self.step_construct_from_source(
                agent,
                callee,
                ConstructArgs::Stack { start, argc: count },
                shared,
            );
        }
        // SAFETY: the caller guarantees `args` points at `argc` valid values
        // for the duration of this synchronous call (an external/native
        // buffer, not the Vm's own stack).
        let slice: &[Value] = if argc == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(args, argc) }
        };
        self.step_construct_from_source(agent, callee, ConstructArgs::Slice(slice), shared)
    }

    /// The shared construct core over either an external slice or an existing
    /// `Vm::stack` argument range.
    fn step_construct_from_source(
        &mut self,
        agent: &mut Agent,
        callee: Value,
        args: ConstructArgs<'_>,
        shared: Option<(*mut std::os::raw::c_void, usize)>,
    ) -> Result<Value, JsError> {
        let mut construct_roots = crux::heap::RootScope::new();
        construct_roots.root(&callee);
        if let ConstructArgs::Slice(slice) = args {
            construct_roots.root_slice(slice);
        }
        let args_len = args.len();
        if self.can_inline_leaf()
            && let ValueKind::Function(function) = callee.kind()
            && matches!(function.kind, crux::function::FunctionKind::EcmaScript)
            && agent.realm_count.get() == 1
            && let Some(entry) = agent.leaf_lookup(function.id())
            // Cut 33: the certified base-constructor leaf verdict
            // (leaf body, base kind, no fields/private methods) is
            // cached at ir-compile time.
            && entry.construct_inline
        {
            let ir = entry.ir.clone();
            let strict = entry.strict;
            // Cut 30: clone the callee's env only for a leaf
            // that reads one (see `do_call_fast`).
            let environment = if ir.leaf_uses_env {
                entry.environment
            } else {
                None
            };
            return self.run_leaf_construct(agent, &ir, environment, strict, &callee, args, shared);
        }
        if let Some((ctx_ptr, _sp)) = shared
            && agent.realm_count.get() == 1
            && let ValueKind::Function(function) = callee.kind()
            && matches!(function.kind, crux::function::FunctionKind::EcmaScript)
        {
            // C2a: a certified base constructor runs its compiled body as a
            // nested frame on the CALLER's Vm — no `function::construct`
            // pooled-Vm take/reset, `ExecutionContext` push, or
            // `run_compiled_body` per construct (the construct mirror of the
            // call lane). Stack-resident arguments are already traced/rooted;
            // an external slice is copied onto `vm.stack` for the window and
            // truncated after the lane.
            let mut args_start = 0usize;
            let mut pushed_at = None;
            let mut lane = Ok(None);
            let can_lane = match args {
                ConstructArgs::Stack { start, argc } => {
                    args_start = start;
                    argc == args_len && start.saturating_add(argc) <= self.stack.len()
                }
                ConstructArgs::Slice(slice) => {
                    let push_at = self.stack.len();
                    if push_at.saturating_add(slice.len()) <= self.stack_cap {
                        self.stack.extend_from_slice(slice);
                        args_start = push_at;
                        pushed_at = Some(push_at);
                        true
                    } else {
                        false
                    }
                }
            };
            if can_lane {
                // SAFETY: the argument slots are live on `vm.stack` at
                // `args_start`, and the caller's region reserved the stack to
                // `stack_cap` so the lane's `resize` cannot reallocate under
                // this pointer.
                let args_ptr = unsafe { self.stack.as_ptr().add(args_start) } as *const u64;
                let ctx = unsafe { &mut *(ctx_ptr as *mut crate::jit::JitCallContext) };
                lane = crate::jit::certified_construct_lane(ctx, callee.bits(), args_ptr, args_len);
            }
            return match lane {
                Ok(Some(bits)) => {
                    if let Some(push_at) = pushed_at {
                        self.stack.truncate(push_at);
                    }
                    Ok(Value::from_bits(bits))
                }
                Ok(None) => {
                    if let Some(push_at) = pushed_at {
                        self.stack.truncate(push_at);
                    }
                    match self.run_nested_construct(agent, &callee, args) {
                        Ok(Some(value)) => Ok(value),
                        Ok(None) => {
                            let slice = args.slice(self);
                            crate::function::construct(agent, &callee, slice, &callee)
                        }
                        Err(error) => Err(error),
                    }
                }
                Err(error) => {
                    if let Some(push_at) = pushed_at {
                        self.stack.truncate(push_at);
                    }
                    Err(error)
                }
            };
        }
        if agent.realm_count.get() == 1
            && let ValueKind::Function(function) = callee.kind()
            && let Some(ctor) = agent.builtin_ctor_lookup(function.id())
        {
            // Registered-builtin construct fast path (the construct-side
            // mirror of `fast_call_core`'s Cut-79 arm): a constructible
            // builtin (Object/Array/...) whose construct handler was
            // registered at `Intrinsics::define` runs it directly — no
            // per-construct `split_off` Vec, no `function::construct` crux-
            // hook round trip, no `construct_inner` realm scan +
            // `dispatch_construct` chain walk. The handler may re-enter (a
            // Map/Array/Date construct argument runs user code that pushes
            // onto the Vm's stacks), and gc-stress is suppressed for the
            // unrooted window like the general path. A registered constructor
            // is exactly what the chain arm would have run (registration
            // happens only for the intrinsic the chain matches by identity),
            // and the single-realm guard preserves the cross-realm owning-
            // realm push.
            return match args {
                ConstructArgs::Slice(slice) => ctor(agent, &callee, slice, &callee),
                ConstructArgs::Stack { .. } => ctor(agent, &callee, args.slice(self), &callee),
            };
        }
        match self.run_nested_construct(agent, &callee, args) {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => {}
            Err(error) => return Err(error),
        }
        // A `new` of an ordinary function runs its body on a `Vm` of its own, so
        // the construct can be parked and resumed (see `LevelKind::Construct`).
        let resumable = self.activation.pause_ok && agent.pause_resumable_callee(&callee);
        if resumable {
            agent.set_pause_ticket(true);
        }
        let slice = match args {
            ConstructArgs::Slice(slice) => slice,
            ConstructArgs::Stack { start, argc } => &self.stack[start..start + argc],
        };
        let result = crate::function::construct(agent, &callee, slice, &callee);
        if resumable {
            agent.clear_pause_ticket();
        }
        result
    }

    /// The plain-argument construct path (`ConstructFast`): the callee and
    /// `argc` arguments are on the value stack as `[..., callee, arg1..argN]`.
    /// The stack argument range is passed straight to the shared construct
    /// core (no `[Value; 64]`/Vec copy); the callee/args region is replaced
    /// with the result.
    pub(crate) fn do_construct_fast(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        span: crux::Span,
    ) -> Result<(), JsError> {
        self.do_construct_fast_inner(agent, argc, Some(span))
    }

    /// The core interpreter's `Op::Construct`: same stack-based construct
    /// core as [`Self::do_construct_fast`], without publishing a step site.
    pub(crate) fn do_construct_fast_stack(
        &mut self,
        agent: &mut Agent,
        argc: usize,
    ) -> Result<(), JsError> {
        self.do_construct_fast_inner(agent, argc, None)
    }

    fn do_construct_fast_inner(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        span: Option<crux::Span>,
    ) -> Result<(), JsError> {
        if let Some(span) = span {
            self.set_site(agent, span);
        }
        let n = self.stack.len();
        let callee_index = n - argc - 1;
        let callee = self.stack[callee_index];
        let arg_start = callee_index + 1;
        // A `new` whose body runs on a `Vm` of its own can be parked and
        // resumed, so this step declares it parkable, the same way the vector
        // `Step::Construct` does.
        let resumable = self.activation.pause_ok && agent.pause_resumable_callee(&callee);
        if resumable {
            agent.set_pause_ticket(true);
        }
        let result = self.step_construct_from_source(
            agent,
            callee,
            ConstructArgs::Stack {
                start: arg_start,
                argc,
            },
            None,
        );
        if resumable {
            agent.clear_pause_ticket();
        }
        self.stack.truncate(callee_index);
        match result {
            Ok(result) => {
                self.stack.push(result);
                Ok(())
            }
            Err(error) => {
                // A stop below this step: the constructed object lands where
                // the step's result would, so the resume pushes it here (the
                // callee/args region was truncated above).
                if agent.pause_in_flight() {
                    let site = self.stack.len();
                    self.set_pause_site(site, 0);
                }
                Err(error)
            }
        }
    }

    /// The fast-call path (`CallFast`): the 0-2 arguments are already on the
    /// value stack above `[this, callee]`. The arguments slice is read in
    /// place — no argument-vector build, no per-call `Vec` allocation — and
    /// the result replaces the call site — the frame is popped after the
    /// call. Stack: `[..., this, callee, arg1..argN]`.
    pub(crate) fn do_call_fast(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        direct_eval: bool,
    ) -> Result<(), JsError> {
        let n = self.stack.len();
        let arg_start = n - argc;
        let callee = self.stack[arg_start - 1];
        let this = self.stack[arg_start - 2];
        // The stack-callee leaf cache: the same direct-mapped cell the fused
        // slot form uses, indexed by the callee's heap payload instead of a
        // frame slot. Without it this shape (the plain `f(x)` / `o.m(x)`
        // call, where the callee arrives on the value stack) pays the full
        // `leaf_lookup` on every call while the slot form pays one payload
        // compare. A direct eval keeps the general path: its callee must run
        // with the caller's environment, which the leaf run cannot do.
        if !direct_eval && let Some(payload) = callee.heap_payload() {
            let index = Self::value_leaf_index(payload);
            let cached = {
                let cells = agent.roots.slot_leaf_cells.borrow();
                match cells[index].as_ref() {
                    Some(cell) if cell.payload == payload => Some(cell.entry.clone()),
                    _ => None,
                }
            };
            if let Some(entry) = cached
                && self.can_inline_leaf()
                && agent.realm_count.get() == 1
                && !agent.is_terminating()
            {
                return self.run_leaf_entry(agent, argc, this, entry, 2);
            }
            // A cached negative verdict: skip the probe in the shared core.
            let leaf_known_not = Self::callee_known_not_leaf(agent, index, payload);
            return self.fast_call_core(
                agent,
                argc,
                direct_eval,
                callee,
                this,
                2,
                LeafCacheSite::Slot { index, callee },
                leaf_known_not,
            );
        }
        // The shared core: `below` values under the argument region (2 for
        // `CallFast`'s `[this, callee]`) are removed with the arguments when
        // the result replaces the call site.
        self.fast_call_core(
            agent,
            argc,
            direct_eval,
            callee,
            this,
            2,
            LeafCacheSite::None,
            false,
        )
    }

    /// The `Step::CallIntrinsic` fast path: when the resolved callee is the
    /// realm's `%Math.<name>%` and the first argument is a Number, compute the
    /// operation in place — the identity check is the retirement (a reassigned
    /// `Math.<name>` no longer matches and takes the fallback). Returns `false`
    /// to fall back to `do_call_fast`. Stack: `[..., this, callee, arg1..argN]`.
    pub(crate) fn do_call_intrinsic(
        &mut self,
        agent: &mut Agent,
        kind: Intrinsic,
        argc: usize,
    ) -> Result<bool, JsError> {
        if argc == 0 && !kind.allows_zero_args() {
            return Ok(false);
        }
        let n = self.stack.len();
        let arg_start = n - argc;
        let callee = self.stack[arg_start - 1];
        let this = self.stack[arg_start - 2];
        let realm = agent.current_realm()?;
        let intrinsic = realm.intrinsics.intrinsic(kind);
        // `has` shares its member name between `Set` and `Map`, so the
        // compile-time kind is always `SetHas`; accept `%Map.prototype.has%`
        // as the alternate identity and remember which matched so the arm can
        // route to the right collection (a callee-driven check is required: a
        // `Set.has` callee on a Map receiver must still throw).
        let map_has = (kind == Intrinsic::SetHas)
            .then(|| realm.intrinsics.intrinsic(Intrinsic::MapHas))
            .flatten()
            .is_some_and(|value| value == callee);
        // `indexOf` is shared between Array and String, so the compile-time kind
        // is always `ArrayIndexOf`; accept `%String.prototype.indexOf%` as the
        // alternate identity.
        let string_index_of = (kind == Intrinsic::ArrayIndexOf)
            .then(|| realm.intrinsics.intrinsic(Intrinsic::StringIndexOf))
            .flatten()
            .is_some_and(|value| value == callee);
        if Some(callee) != intrinsic && !map_has && !string_index_of {
            return Ok(false);
        }
        let result: Value = match kind {
            Intrinsic::MathAbs
            | Intrinsic::MathCeil
            | Intrinsic::MathFloor
            | Intrinsic::MathTrunc
            | Intrinsic::MathSqrt => {
                let Some(value) = self.stack[arg_start].as_number() else {
                    // A non-Number argument is `ToNumber`'d by the builtin (with
                    // possible valueOf/toString side effects) — leave it to the
                    // call.
                    return Ok(false);
                };
                let number = match kind {
                    Intrinsic::MathAbs => value.abs(),
                    Intrinsic::MathCeil => value.ceil(),
                    Intrinsic::MathFloor => value.floor(),
                    Intrinsic::MathTrunc => value.trunc(),
                    _ => value.sqrt(),
                };
                Value::Number(number)
            }
            Intrinsic::StringCharCodeAt => {
                // `this` must be a String primitive: a wrapper object or any
                // other receiver needs the builtin's exact `ToString`, which can
                // run user code. The position is already a Number (checked
                // above), so `ToIntegerOrInfinity` is side-effect free.
                let Some(value) = self.stack[arg_start].as_number() else {
                    return Ok(false);
                };
                let Some(string) = this.as_string() else {
                    return Ok(false);
                };
                let position = crux::convert::to_integer_or_infinity(value);
                let size = string.len() as f64;
                let number = if position < 0.0 || position >= size {
                    f64::NAN
                } else {
                    string.code_unit(position as usize).unwrap_or(0) as f64
                };
                Value::Number(number)
            }
            Intrinsic::ArrayIndexOf => {
                // The `fromIndex` must be a Number or absent — anything else is
                // `ToNumber`'d by the builtin, which can run user code.
                let from = self
                    .stack
                    .get(arg_start + 1)
                    .copied()
                    .unwrap_or(Value::Undefined);
                if string_index_of {
                    match crate::builtins::string::index_of_fast(
                        &this,
                        &self.stack[arg_start],
                        &from,
                    ) {
                        Some(index) => Value::Number(index),
                        None => return Ok(false),
                    }
                } else {
                    let n = match from.kind() {
                        ValueKind::Number(x) => crux::convert::to_integer_or_infinity(x),
                        ValueKind::Undefined => 0.0,
                        _ => return Ok(false),
                    };
                    match crate::builtins::array::index_of_dense(&this, &self.stack[arg_start], n) {
                        Some(index) => Value::Number(index),
                        None => return Ok(false),
                    }
                }
            }
            Intrinsic::MapGet => {
                match crate::builtins::keyed::map_get_fast(agent, &this, &self.stack[arg_start]) {
                    Some(value) => value,
                    None => return Ok(false),
                }
            }
            Intrinsic::SetHas => {
                let checked = if map_has {
                    crate::builtins::keyed::map_has_fast(agent, &this, &self.stack[arg_start])
                } else {
                    crate::builtins::keyed::set_has_fast(agent, &this, &self.stack[arg_start])
                };
                match checked {
                    Some(has) => Value::Boolean(has),
                    None => return Ok(false),
                }
            }
            Intrinsic::SetAdd => {
                // `add` returns the Set; a non-Set receiver falls back to the
                // exact builtin, which throws the spec's TypeError.
                match crate::builtins::keyed::set_add_fast(agent, &this, &self.stack[arg_start]) {
                    Some(set) => set,
                    None => return Ok(false),
                }
            }
            Intrinsic::MapHas => {
                // Never emitted as a step kind (`SetHas` shadows the shared
                // `has` name, so `try_compile_intrinsic` always yields `SetHas`).
                // Present only to reserve its `intrinsic_bits` slot.
                return Ok(false);
            }
            Intrinsic::StringIndexOf => {
                // Never emitted (`ArrayIndexOf` shadows the shared `indexOf`
                // name). Present only to reserve its `intrinsic_bits` slot.
                return Ok(false);
            }
            Intrinsic::StringSlice => {
                let start = self.stack[arg_start];
                let end = self
                    .stack
                    .get(arg_start + 1)
                    .copied()
                    .unwrap_or(Value::Undefined);
                match crate::builtins::string::slice_fast(&this, &start, &end) {
                    Some(value) => value,
                    None => return Ok(false),
                }
            }
            Intrinsic::StringSplit => {
                match crate::builtins::string::split_intrinsic(
                    agent,
                    &this,
                    &self.stack[arg_start],
                )? {
                    Some(value) => value,
                    None => return Ok(false),
                }
            }
            Intrinsic::MapSet => {
                let value = self
                    .stack
                    .get(arg_start + 1)
                    .copied()
                    .unwrap_or(Value::Undefined);
                match crate::builtins::keyed::map_set_fast(
                    agent,
                    &this,
                    &self.stack[arg_start],
                    &value,
                ) {
                    Some(map) => map,
                    None => return Ok(false),
                }
            }
            Intrinsic::ArrayAt => {
                let Some(index) = self.stack[arg_start].as_number() else {
                    return Ok(false);
                };
                let index = crux::convert::to_integer_or_infinity(index);
                match crate::builtins::array::at_dense(&this, index) {
                    Some(value) => value,
                    None => return Ok(false),
                }
            }
            Intrinsic::ArrayIncludes => {
                let from = self
                    .stack
                    .get(arg_start + 1)
                    .copied()
                    .unwrap_or(Value::Undefined);
                let n = match from.kind() {
                    ValueKind::Number(x) => crux::convert::to_integer_or_infinity(x),
                    ValueKind::Undefined => 0.0,
                    _ => return Ok(false),
                };
                match crate::builtins::array::includes_dense(&this, &self.stack[arg_start], n) {
                    Some(found) => Value::Boolean(found),
                    None => return Ok(false),
                }
            }
            Intrinsic::ArrayPush => {
                match crate::builtins::array::push_fast(&this, self.stack[arg_start]) {
                    Some(length) => Value::Number(length),
                    None => return Ok(false),
                }
            }
            Intrinsic::ArrayPop => match crate::builtins::array::pop_fast(&this) {
                Some(value) => value,
                None => return Ok(false),
            },
            Intrinsic::ArrayReverse => match crate::builtins::array::reverse_fast(&this) {
                Some(()) => this,
                None => return Ok(false),
            },
            Intrinsic::ArrayForEach => {
                // The callback only (`argc == 1` is the compiler's gate). The
                // element walk is the builtin's own (`dense_own_element`, then
                // the chain for a hole), but the callback runs on *this* Vm
                // instead of a pooled one: the call both discards no result and
                // observes the same environment, so the per-element cost is the
                // leaf run alone.
                let callback = self.stack[arg_start];
                if !is_callable(&callback) {
                    // The builtin throws the spec's TypeError with its own
                    // wording, and the message names the method.
                    return Ok(false);
                }
                let Some(length) = this
                    .as_object()
                    .and_then(|object| object.array_length_dense())
                else {
                    return Ok(false);
                };
                let leaf = match callback.kind() {
                    ValueKind::Function(function)
                        if matches!(function.kind, crux::function::FunctionKind::EcmaScript) =>
                    {
                        agent.leaf_lookup(function.id())
                    }
                    _ => None,
                };
                let Some(entry) = leaf else {
                    return Ok(false);
                };
                let object = this.as_object();
                for index in 0..length {
                    let element = match crate::builtins::array::dense_own_element(&this, index) {
                        Some(value) => value,
                        None => {
                            // A hole: `HasProperty` decides, exactly as the
                            // builtin's own per-element step does (the chain can
                            // shadow a hole).
                            let name = crate::builtins::array::key(index);
                            let present = match &object {
                                Some(object) => object.has_property(&name)?,
                                None => return Ok(false),
                            };
                            if !present {
                                continue;
                            }
                            crate::context::get_property(agent, &this, &name, this)?
                        }
                    };
                    let index_value = Value::Number(index as f64);
                    if self.can_inline_leaf() {
                        self.stack.push(Value::Undefined);
                        self.stack.push(callback);
                        self.stack.push(element);
                        self.stack.push(index_value);
                        self.stack.push(this);
                        if entry.ir.steps.len() <= CALLBACK_INTERPRET_AT_MOST_STEPS {
                            self.run_leaf_entry_interpreted(
                                agent,
                                3,
                                Value::Undefined,
                                entry.clone(),
                                2,
                            )?;
                        } else {
                            self.run_leaf_entry(agent, 3, Value::Undefined, entry.clone(), 2)?;
                        }
                        self.stack.pop();
                    } else {
                        // Inside a try or a for-of head the leaf lane cannot
                        // run; the general call keeps the semantics.
                        crate::function::call(
                            agent,
                            &callback,
                            Value::Undefined,
                            &[element, index_value, this],
                        )?;
                    }
                }
                Value::Undefined
            }
        };
        self.stack.truncate(arg_start - 2);
        self.stack.push(result);
        Ok(true)
    }

    /// The `Step::CallApply` handler: the member read already resolved the
    /// `apply`/`call` function (a shadowed one is called with the original
    /// argument list — the fallback is exactly `CallFast`); when it IS the
    /// realm's intrinsic, the call runs on this Vm: the `this` argument and
    /// the `CreateListFromArrayLike` element reads replace the argument
    /// region, and `do_call_fast` leaf-inlines a certified callee with no
    /// builtin dispatch and no pooled-Vm round trip. Stack:
    /// `[..., f, apply/call, thisArg, arg1..argN]` (the `CallFast` layout,
    /// `argc` = N+1).
    pub(crate) fn do_call_apply(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        kind: ApplyKind,
    ) -> Result<(), JsError> {
        let n = self.stack.len();
        let arg_start = n - argc;
        let resolved = self.stack[arg_start - 1];
        let callee = self.stack[arg_start - 2];
        let realm = agent.current_realm()?;
        let intrinsic = match kind {
            ApplyKind::Apply => realm.intrinsics.apply_builtin(),
            ApplyKind::Call => realm.intrinsics.call_builtin(),
        };
        if Some(resolved) != intrinsic {
            // A shadowed apply/call: run the resolved function with the
            // original argument list, exactly as `CallFast` would.
            return self.do_call_fast(agent, argc, false);
        }
        // The intrinsic's own step-1 IsCallable check runs before any
        // argument-list user code (spec 20.2.3.2 / 20.2.3.4 step 1).
        if !is_callable(&callee) {
            let what = match kind {
                ApplyKind::Apply => "Apply",
                ApplyKind::Call => "Call",
            };
            return Err(JsError::new(
                ErrorKind::TypeError,
                format!("{what} must be called on a function"),
            ));
        }
        let base = arg_start - 2;
        let this_arg = if argc >= 1 {
            self.stack[arg_start]
        } else {
            Value::Undefined
        };
        match kind {
            ApplyKind::Call => {
                // `f.call(thisArg, a, b, ...)`: `this` is thisArg, the
                // direct call's arguments are the rest (spec 20.2.3.4
                // steps 5-6). The region is rewritten in place:
                // `[f, apply, thisArg, a1..]` -> `[thisArg, f, a1..]`.
                if argc == 0 {
                    self.stack[base] = Value::Undefined;
                    self.stack[base + 1] = callee;
                    return self.do_call_fast(agent, 0, false);
                }
                self.stack[base] = this_arg;
                self.stack[base + 1] = callee;
                if argc > 1 {
                    self.stack.copy_within(base + 3..n, base + 2);
                }
                self.stack.truncate(n - 1);
                self.do_call_fast(agent, argc - 1, false)
            }
            ApplyKind::Apply => {
                let arg_array = if argc >= 2 {
                    self.stack[arg_start + 1]
                } else {
                    Value::Undefined
                };
                if matches!(arg_array.kind(), ValueKind::Undefined | ValueKind::Null) {
                    // spec 20.2.3.2 step 2: a nullish argArray calls with
                    // no arguments.
                    self.stack.truncate(base);
                    self.stack.push(this_arg);
                    self.stack.push(callee);
                    return self.do_call_fast(agent, 0, false);
                }
                // The dense-array fast path: a dense Array's elements are
                // own data properties at the buffer positions, so the
                // argument list pushes straight onto the stack — no per-call
                // Vec, no `length`/`[[Get]]` round trip. A hole, a length
                // past the buffer end, or a non-uint32 length falls back to
                // `create_list_from_array_like` (whose own fast paths and
                // the spec [[Get]] loop keep those shapes exact). The borrow
                // never spans the call: the truncate/push/extend run no user
                // code, and the elements are copied out before
                // `do_call_fast` (a re-entrant callee may mutate the array).
                if let ValueKind::Object(obj) = arg_array.kind()
                    && let crux::object::ObjectKind::Array(slots) = &obj.kind
                    && slots.dense.get()
                {
                    let length = slots.length.get() as usize;
                    let fit = {
                        let elements = slots.elements();
                        elements.len() >= length
                            && elements[..length].iter().all(|value| !value.is_hole())
                    };
                    if fit {
                        self.stack.truncate(base);
                        self.stack.push(this_arg);
                        self.stack.push(callee);
                        {
                            let elements = slots.elements();
                            for element in elements[..length].iter() {
                                self.stack.push(*element);
                            }
                        }
                        return self.do_call_fast(agent, length, false);
                    }
                }
                // An arguments object with no mapped parameter bindings has
                // its indices as own data properties, so the list pushes
                // straight onto the stack like the dense-array path above
                // (no index-key boxing, no per-element exotic [[Get]], and no
                // per-call Vec). Validate the layout before touching the stack:
                // a decline falls through to the spec list path with the
                // original argument region intact.
                if let ValueKind::Object(obj) = arg_array.kind()
                    && let crux::object::ObjectKind::Arguments(slots) = &obj.kind
                    && slots.parameter_map.is_none()
                    && let Some(read) = obj.arguments_fast_read()
                {
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(arg_array);
                    self.stack.truncate(base);
                    self.stack.push(this_arg);
                    self.stack.push(callee);
                    if obj.arguments_fast_extend_read(read, &mut self.stack) {
                        drop(roots);
                        return self.do_call_fast(agent, read.len(), false);
                    }
                    // Defensive: no user code runs between validation and
                    // append, so a decline here is unreachable; continue with
                    // the spec list path from the already-rebuilt call site.
                    let arg_list =
                        crate::builtins::function::create_list_from_array_like(agent, &arg_array)?;
                    self.stack.extend_from_slice(&arg_list);
                    drop(roots);
                    return self.do_call_fast(agent, arg_list.len(), false);
                }
                // The list lives in a local the stack scan cannot see only
                // until the extend below roots the values on the scanned
                // stack; `create_list_from_array_like` suppresses stress for
                // the build itself (mirroring the apply builtin). Keep the
                // original call region (which roots `arg_array`) intact until
                // the list is built.
                let arg_list =
                    crate::builtins::function::create_list_from_array_like(agent, &arg_array)?;
                self.stack.truncate(base);
                self.stack.push(this_arg);
                self.stack.push(callee);
                self.stack.extend_from_slice(&arg_list);
                self.do_call_fast(agent, arg_list.len(), false)
            }
        }
    }

    /// The `TailCallFast` handler (proper tail calls): the callee/args are on
    /// the stack as for a normal call, but the current body's return cleanup
    /// runs and the frame is replaced instead of recursing.
    pub(crate) fn tail_call_fast(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        direct_eval: bool,
        body: &CompiledBody,
    ) -> Result<VmOutcome, JsError> {
        let n = self.stack.len();
        let arg_start = n - argc;
        let callee = self.stack[arg_start - 1];
        let this = self.stack[arg_start - 2];
        match self.tail_call_shared(
            agent,
            this,
            callee,
            argc,
            arg_start,
            arg_start - 2,
            direct_eval,
            body,
        )? {
            TailOutcome::Returned(outcome) => Ok(outcome),
            TailOutcome::Replaced(ir) => Ok(VmOutcome::TailCall(ir)),
        }
    }

    /// The `TailCall` (vector-form) handler: the arguments came through the
    /// `ArgsBase`/`ArgsPush` machinery; rebuild the fast-form layout so the
    /// shared dispatcher reads them in place (the vector form is rare — ≥3
    /// args or a spread).
    pub(crate) fn tail_call_vector(
        &mut self,
        agent: &mut Agent,
        direct_eval: bool,
        body: &CompiledBody,
    ) -> Result<VmOutcome, JsError> {
        let callee = self.pop();
        let this = self.pop();
        let base = self.args_base_stack.pop().ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                "TailCall without an argument boundary".into(),
            )
        })?;
        let argc = self.args.len() - base;
        let keep = self.stack.len();
        self.stack.push(this);
        self.stack.push(callee);
        for index in base..self.args.len() {
            let value = self.args[index];
            self.stack.push(value);
        }
        self.args.truncate(base);
        let n = self.stack.len();
        match self.tail_call_shared(agent, this, callee, argc, n - argc, keep, direct_eval, body)? {
            TailOutcome::Returned(outcome) => Ok(outcome),
            TailOutcome::Replaced(ir) => Ok(VmOutcome::TailCall(ir)),
        }
    }

    pub(crate) fn tail_call_vector_stack(
        &mut self,
        agent: &mut Agent,
        direct_eval: bool,
        body: &CompiledBody,
    ) -> Result<VmOutcome, JsError> {
        let base = self.args_base_stack.pop().ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                "TailCall without an argument boundary".into(),
            )
        })?;
        let n = self.stack.len();
        let argc = n.checked_sub(base).ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                "TailCall argument base past the value stack".into(),
            )
        })?;
        if base < 2 {
            return Err(JsError::new(
                ErrorKind::SyntaxError,
                "TailCall without a callee".into(),
            ));
        }
        let callee = self.stack[base - 1];
        let this = self.stack[base - 2];
        let keep = base - 2;
        match self.tail_call_shared(agent, this, callee, argc, base, keep, direct_eval, body)? {
            TailOutcome::Returned(outcome) => Ok(outcome),
            TailOutcome::Replaced(ir) => Ok(VmOutcome::TailCall(ir)),
        }
    }

    /// The `TailCallFastGlobal` handler: the callee comes from the global
    /// cell with an `undefined` receiver (the compiler emitted no receiver
    /// push or callee load).
    pub(crate) fn do_tail_call_global(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
        argc: usize,
        body: &CompiledBody,
    ) -> Result<VmOutcome, JsError> {
        let n = self.stack.len();
        let callee = self.load_global_value(agent, name)?;
        let keep = n - argc;
        match self.tail_call_shared(
            agent,
            Value::Undefined,
            callee,
            argc,
            n - argc,
            keep,
            false,
            body,
        )? {
            TailOutcome::Returned(outcome) => Ok(outcome),
            TailOutcome::Replaced(ir) => Ok(VmOutcome::TailCall(ir)),
        }
    }

    /// The `TailCallFastSlot` handler: the callee comes from a frame slot
    /// with an `undefined` receiver.
    pub(crate) fn do_tail_call_slot(
        &mut self,
        agent: &mut Agent,
        slot: usize,
        argc: usize,
        body: &CompiledBody,
    ) -> Result<VmOutcome, JsError> {
        let n = self.stack.len();
        let callee = *self.frame_get(slot);
        let keep = n - argc;
        match self.tail_call_shared(
            agent,
            Value::Undefined,
            callee,
            argc,
            n - argc,
            keep,
            false,
            body,
        )? {
            TailOutcome::Returned(outcome) => Ok(outcome),
            TailOutcome::Replaced(ir) => Ok(VmOutcome::TailCall(ir)),
        }
    }

    /// The shared tail-call dispatch: `args_base` is the stack index where
    /// the arguments start, `keep` the stack length to restore on the normal
    /// path. The callee/args are on the stack as for a normal call.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn tail_call_shared(
        &mut self,
        agent: &mut Agent,
        this: Value,
        callee: Value,
        argc: usize,
        args_base: usize,
        keep: usize,
        direct_eval: bool,
        body: &CompiledBody,
    ) -> Result<TailOutcome, JsError> {
        // A termination request stops the next call, and a tail call is one:
        // every arm below starts new execution — the direct eval, the leaf
        // inline, and the frame replacement.
        if agent.is_terminating() {
            return Err(crate::agent::termination_error());
        }
        // A direct eval in tail position (`return eval(x)`) is a host
        // operation that must run with the caller's environment intact: the
        // eval'd script inherits the caller's lexical/private environment and
        // function position, so the frame replacement never applies. The
        // `direct_eval` flag is name-based (`eval` as the callee identifier —
        // a shadowed `eval` function is still tail-called), so the resolved
        // callee is checked here before routing.
        if direct_eval && is_eval_function(agent, &callee)? {
            let source = self
                .stack
                .get(args_base)
                .cloned()
                .unwrap_or(Value::Undefined);
            // spec 19.2.1.1 step 2: a non-string argument is returned as-is.
            if !matches!(source.kind(), ValueKind::String(_)) {
                self.stack.truncate(keep);
                return Ok(TailOutcome::Returned(
                    self.return_completion(agent, body, source)?,
                ));
            }
            let source = crux::convert::to_string(&source)?;
            let result = crate::script::perform_eval(agent, &source, self.activation.strict, true)?;
            self.stack.truncate(keep);
            return Ok(TailOutcome::Returned(
                self.return_completion(agent, body, result)?,
            ));
        }
        // A tail call's value is this body's return: close the iterators and
        // unwind the environment exactly as the return completion would (the
        // frame is gone once the callee runs).
        if !self.for_of_stack.is_empty() {
            self.close_for_of_return(agent)?;
        }
        self.env_stack.truncate(1);
        if let Some(base) = self.env_stack.get(0) {
            self.activation.lexical_env = *base
        }
        // A certified leaf runs in place on this Vm (it never grew the
        // stack); its result completes this body's return.
        if self.can_inline_leaf()
            && let ValueKind::Function(function) = callee.kind()
            && matches!(function.kind, crux::function::FunctionKind::EcmaScript)
            && agent.realm_count.get() == 1
            && let Some(entry) = agent.leaf_lookup(function.id())
        {
            let entry = LeafEntry {
                ir: entry.ir.clone(),
                strict: entry.strict,
                environment: entry.environment,
                construct_inline: entry.construct_inline,
            };
            let below = self.stack.len() - argc - keep;
            // The JIT path first: `run_jit_leaf` pushes the result exactly
            // like the interpreter's leaf-inline run (the truncate + push
            // tail), so the same pop-and-complete-return follows.
            if agent.jit_hook.is_some()
                && self.run_jit_leaf(
                    agent,
                    argc,
                    this,
                    &entry.ir,
                    entry.strict,
                    below,
                    entry.environment,
                )?
            {
                let value = self.pop();
                return Ok(TailOutcome::Returned(
                    self.return_completion(agent, body, value)?,
                ));
            }
            self.run_inline_leaf(agent, argc, this, entry, below, None)?;
            let value = self.pop();
            return Ok(TailOutcome::Returned(
                self.return_completion(agent, body, value)?,
            ));
        }
        // Frame replacement applies only to an ordinary-callable ECMAScript
        // function in a single realm; everything else (builtin, bound,
        // async, generator, class constructor, proxy, cross-realm) takes the
        // normal call path — which does not recurse into `run_inner` for the
        // tail call itself — and completes the return.
        // The argument copy is a Rust `Vec` the collector cannot see, and the
        // callee setup that follows (declaration instantiation, a rest
        // binding's `array_from_values`) allocates: root the callee, receiver,
        // and arguments for the window.
        let mut roots = crux::heap::RootScope::new();
        roots.root_value(this);
        roots.root_value(callee);
        let args: Vec<Value> = self.stack[args_base..self.stack.len()].to_vec();
        roots.root_slice(&args);
        if let ValueKind::Function(function) = callee.kind()
            && matches!(function.kind, crux::function::FunctionKind::EcmaScript)
            && agent.realm_count.get() == 1
            && let Some(ir) = self.tail_prepare_ordinary(agent, &function, this, &args)?
        {
            return Ok(TailOutcome::Replaced(ir));
        }
        let result = crate::function::call_inner(agent, &callee, this, &args)?;
        self.stack.truncate(keep);
        Ok(TailOutcome::Returned(
            self.return_completion(agent, body, result)?,
        ))
    }

    /// Complete the current body with a return of `value` — the `Step::Return`
    /// behavior, factored for the tail-call paths (the compiler skipped the
    /// `Return` step).
    fn return_completion(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        value: Value,
    ) -> Result<VmOutcome, JsError> {
        match self.control_transfer(agent, body, Ctl::Return { value })? {
            // A finally can never defer a compiled tail call (the compiler
            // gates on try_depth == 0), so Continue is unreachable; complete
            // the return anyway.
            CtlResult::Continue => Ok(VmOutcome::Completed(Completion::Return(value))),
            CtlResult::Done(outcome) => Ok(outcome),
        }
    }

    /// Set up an ordinary-callable ECMAScript callee's context and frame on
    /// THIS Vm (PrepareForTailCall + PrepareForOrdinaryCall): the current
    /// context is popped, the callee's is pushed, the Vm is reset to the
    /// fresh-call state, and the frame/args/this are bound. `None` when the
    /// callee needs a path the tail dispatch does not handle (class
    /// constructor, async, generator, an AST-only body) — the caller falls
    /// back to the normal call.
    pub(crate) fn tail_prepare_ordinary(
        &mut self,
        agent: &mut Agent,
        function: &Handle<crux::function::Function>,
        this: Value,
        args: &[Value],
    ) -> Result<Option<std::rc::Rc<CompiledBody>>, JsError> {
        let (ir, old_env, realm, strict, is_marked, parse_text) = {
            let record = agent.ecma_function(&function.id()).ok_or_else(|| {
                JsError::new(
                    ErrorKind::TypeError,
                    "Function body is not registered".into(),
                )
            })?;
            if record.is_class_constructor || record.is_async || record.is_generator {
                return Ok(None);
            }
            (
                record.ir.clone(),
                record.environment,
                record.realm,
                record.strict,
                record.class_field_initializer,
                record.parse_text().cloned(),
            )
        };
        let Some(ir) = ir else {
            return Ok(None); // an AST-only body keeps the normal path
        };
        // A derived constructor's bound `this` lives in its frame slot; a
        // tail-call frame replacement would discard that frame before the
        // constructor's completion reads it. Fall back to a normal call.
        if self.activation.current_function.is_some_and(|value| {
            let ValueKind::Function(function) = value.kind() else {
                return false;
            };
            agent.ecma_function(&function.id()).is_some_and(|data| {
                data.constructor_kind == crate::function::ConstructorKind::Derived
            })
        }) {
            return Ok(None);
        }
        let saved_depth = agent.field_initializer_depth;
        agent.field_initializer_depth = if is_marked { saved_depth + 1 } else { 0 };
        if let Some(scope) = &ir.scope {
            // Certified: the frame-slot path — no function environment, no
            // declaration instantiation (the scope analysis certified the
            // body references none of it). Mirrors `ordinary_call`'s fast
            // branch + `run_compiled_body`'s setup.
            let body_env = match scope.new_body_context(&old_env, args)? {
                Some(context) => context,
                None => old_env,
            };
            let context_function = Some(Value::Function(*function));
            agent.roots.execution_context_stack.pop();
            agent
                .roots
                .execution_context_stack
                .push(crate::context::ExecutionContext {
                    function: context_function,
                    realm,
                    script_or_module: None,
                    lexical_environment: body_env,
                    variable_environment: body_env,
                    private_environment: None,
                    source: parse_text,
                    annex_b_hoistable: Default::default(),
                    arguments_object: Default::default(),
                    position: None,
                });
            let this_value = if scope.this_slot.is_some() {
                Some(if strict {
                    this
                } else {
                    match this.kind() {
                        ValueKind::Undefined | ValueKind::Null => {
                            let global = agent.running_context()?.realm.global_object;
                            Value::Object(global)
                        }
                        ValueKind::Object(_) | ValueKind::Function(_) => this,
                        _ => crate::context::to_object(agent, &this)?,
                    }
                })
            } else {
                None
            };
            // Reuse this Vm as the callee's fresh Vm (a normal call would
            // grab a pooled Vm), then bind the frame/args/this exactly like
            // `run_compiled_body`. Inside a nested activation the reset keeps
            // the caller's suspended state and the frame is re-carved on the
            // shared stack at the activation's preserve-floor instead of
            // touching the outer caller's `vm.frame`.
            let nested_floor = self.nested_floor;
            self.reset_for_tail_call(body_env, strict);
            self.activation.body_context = Some(body_env);
            self.activation.current_function = Some(Value::Function(*function));
            if let Some(floor) = nested_floor {
                self.carve_nested_frame(floor, scope, args, this_value)?;
            } else {
                if scope.frame_size > 0 {
                    self.setup_frame(scope, args);
                }
                if scope.arguments_slot.is_some() {
                    self.set_legacy_call_args(args);
                }
            }
            if nested_floor.is_none()
                && let (Some(slot), Some(tv)) = (scope.this_slot, this_value)
            {
                self.frame_set(slot, tv);
            }
            self.activation.ip = 0;
            return Ok(Some(ir));
        }
        // Slow path (uncertified): a function environment + declaration
        // instantiation, mirroring `ordinary_call`'s slow branch.
        let (this_mode, params, body, declaring_script_or_module, private_environment, parse_text) = {
            let record = agent.ecma_function(&function.id()).ok_or_else(|| {
                JsError::new(
                    ErrorKind::TypeError,
                    "Function body is not registered".into(),
                )
            })?;
            (
                record.this_mode,
                record.params.clone(),
                record.body.clone(),
                record.declaring_script_or_module.clone(),
                record.private_environment,
                record.parse_text().cloned(),
            )
        };
        let function_value = function.self_value();
        let function_env = crate::env::new_function_environment(
            Some(old_env),
            function_value,
            Value::Undefined,
            this_mode == crate::function::ThisMode::Lexical,
        );
        let caller_script_or_module = agent
            .running_context()
            .ok()
            .and_then(|context| context.script_or_module.clone());
        let script_or_module = declaring_script_or_module.or(caller_script_or_module);
        agent.roots.execution_context_stack.pop();
        // The callee's own text; the stack is already the grandcaller's here,
        // which is never the text this body's spans belong to. See
        // `ordinary_call`'s slow path.
        let source = parse_text.or_else(|| {
            agent
                .running_context()
                .ok()
                .and_then(|context| context.source.clone())
        });
        agent
            .roots
            .execution_context_stack
            .push(crate::context::ExecutionContext {
                function: Some(function_value),
                realm,
                script_or_module,
                lexical_environment: function_env,
                variable_environment: function_env,
                private_environment,
                source,
                annex_b_hoistable: Default::default(),
                arguments_object: Default::default(),
                position: None,
            });
        if this_mode != crate::function::ThisMode::Lexical {
            let this = if this_mode == crate::function::ThisMode::Sloppy {
                match this.kind() {
                    ValueKind::Undefined | ValueKind::Null => {
                        let global = agent.running_context()?.realm.global_object;
                        Value::Object(global)
                    }
                    ValueKind::Object(_) | ValueKind::Function(_) => this,
                    _ => crate::context::to_object(agent, &this)?,
                }
            } else {
                this
            };
            function_env.bind_this_value(this)?;
        }
        crate::function::function_declaration_instantiation(
            agent,
            &function_value,
            &params,
            &body,
            this_mode,
            strict,
            args,
            &function_env,
        )?;
        // The body runs against the lexical env declaration instantiation
        // installed on the running context (a sloppy body's `let` bindings
        // live in a fresh wrapper over the function env), not the function
        // env itself — mirror `run_compiled_body`, which resets the pooled
        // Vm with the context's lexical env after instantiation.
        let body_env = agent.running_context()?.lexical_environment;
        let nested_floor = self.nested_floor;
        self.reset_for_tail_call(body_env, strict);
        self.activation.current_function = Some(Value::Function(*function));
        // An uncertified activation runs on the legacy `SlotFrame` buffer. In
        // a nested activation the suspended outer frames are still in
        // `frames`; install a marker at the preserve-floor so frame access
        // falls back to the legacy buffer and the lane's exit pop removes the
        // marker instead of the caller's frame.
        if let Some(floor) = nested_floor {
            self.push_legacy_frame(floor.stack_floor as usize);
        }
        self.activation.ip = 0;
        Ok(Some(ir))
    }

    /// Cut 46: the `TailCallSelf` handler — a tail call whose callee is the
    /// named-function-expression self-binding, statically the running body
    /// itself. The new arguments sit on the stack (`[a1..aN]` — the compiler
    /// emitted no receiver/callee pushes); rebind the frame in place and
    /// reset the per-run state exactly like `tail_prepare_ordinary`'s
    /// certified branch, minus the callee lookup and the execution-context
    /// swap (a capture-free self-call's context is identical to the running
    /// one). The caller's dispatch loop re-enters the body's entry with
    /// `ip == 0` — the whole self-recursive chain runs on this Vm with no
    /// runtime round-trip.
    pub(crate) fn tail_call_self(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        body: &CompiledBody,
    ) -> Result<(), JsError> {
        let scope = body
            .scope
            .as_ref()
            .expect("the compiler emits the self-tail-call steps only for certified bodies");
        self.tail_call_self_in_scope(agent, argc, scope, body.strict)
    }

    /// The core interpreter's self-tail-call entry: the scope and strictness
    /// come from the original body, never from the handler-only carrier.
    pub(crate) fn tail_call_self_in_scope(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        scope: &ScopeInfo,
        strict: bool,
    ) -> Result<(), JsError> {
        let n = self.stack.len();
        let args: Vec<Value> = self.stack[n - argc..].to_vec();
        self.tail_call_self_rebind_in_scope(agent, scope, strict, &args)
    }

    /// Cut 51: the `TailCallSelfVector` handler — the same in-place rebind,
    /// with the arguments read from the Vm's argument vector (the
    /// `ArgsBase`/`ArgsPush`/`ArgsSpread` build) instead of the stack.
    pub(crate) fn tail_call_self_vector(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
    ) -> Result<(), JsError> {
        let base = self.args_base_stack.pop().ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                "TailCallSelfVector without an argument boundary".into(),
            )
        })?;
        let args = self.args.split_off(base);
        self.tail_call_self_rebind(agent, body, &args)
    }

    pub(crate) fn tail_call_self_vector_stack_in_scope(
        &mut self,
        agent: &mut Agent,
        scope: &ScopeInfo,
        strict: bool,
    ) -> Result<(), JsError> {
        let base = self.args_base_stack.pop().ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                "TailCallSelfVector without an argument boundary".into(),
            )
        })?;
        if base > self.stack.len() {
            return Err(JsError::new(
                ErrorKind::SyntaxError,
                "TailCallSelfVector argument base past the value stack".into(),
            ));
        }
        let args = self.stack.split_off(base);
        self.tail_call_self_rebind_in_scope(agent, scope, strict, &args)
    }

    /// The shared self-tail-call rebind: reset the per-run state and set up
    /// the body's frame from the new arguments, then re-enter the body's
    /// entry (`ip == 0`) — exactly `tail_prepare_ordinary`'s certified
    /// branch minus the callee lookup and the execution-context swap (a
    /// capture-free self-call's context is identical to the running one).
    fn tail_call_self_rebind(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        args: &[Value],
    ) -> Result<(), JsError> {
        let scope = body
            .scope
            .as_ref()
            .expect("the compiler emits the self-tail-call steps only for certified bodies");
        self.tail_call_self_rebind_in_scope(agent, scope, body.strict, args)
    }

    fn tail_call_self_rebind_in_scope(
        &mut self,
        agent: &mut Agent,
        scope: &ScopeInfo,
        strict: bool,
        args: &[Value],
    ) -> Result<(), JsError> {
        let env = agent.running_context()?.lexical_environment;
        // `setup_frame` may allocate the heap frame while `args` is a Rust
        // buffer: root it (and the env it rebinds to) for the window.
        let mut roots = crux::heap::RootScope::new();
        roots.root(&env);
        roots.root_slice(args);
        let nested_floor = self.nested_floor;
        self.reset_for_tail_call(env, strict);
        self.activation.body_context = Some(env);
        if let Some(floor) = nested_floor {
            self.carve_nested_frame(floor, scope, args, None)?;
        } else {
            if scope.frame_size > 0 {
                self.setup_frame(scope, args);
            }
            if scope.arguments_slot.is_some() {
                self.set_legacy_call_args(args);
            }
        }
        self.activation.ip = 0;
        Ok(())
    }

    /// The `CallFastGlobal` handler (Cut 35 slice 2): the callee comes from
    /// the global cell and `this` is `undefined` — the compiler emitted no
    /// receiver push or callee load, so the argument region is the top
    /// `argc` values with nothing below it. `caller_arg_base` (Cut 35
    /// slice 23): a fused call-store site passes the arguments' base in the
    /// caller's frame instead of on the stack — the callee may read them
    /// straight from the caller's slots; `None` for the stack-argument
    /// steps.
    pub(crate) fn do_call_fast_global(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
        caller_arg_base: Option<usize>,
        argc: usize,
        direct_eval: bool,
    ) -> Result<(), JsError> {
        // Cut 35 slice 12: the call-site leaf cache hit — a stable global
        // callee (the compiler's never-assigned + no-call-like-args guard)
        // keeps its resolved leaf entry across calls while the global
        // object's identity and generation are unchanged, skipping the
        // cell load, kind check, realm check, and leaf lookup every
        // iteration.
        let index = Self::global_cell_index(name);
        // Cut 35 slice 12: the call-site leaf cache hit — a stable global
        // callee (the compiler's never-assigned + no-call-like-args guard)
        // keeps its resolved leaf entry across calls while the global
        // object's identity and generation are unchanged, skipping the
        // cell load, kind check, realm check, and leaf lookup every
        // iteration. Cut 35 slice 25: the cell's fields are checked in
        // place (no tuple) and the entry is cloned only once the global/
        // caller checks pass; the global comparison reads the cached
        // handle without cloning it.
        // Read the cell out of its borrow-scoped table: the entry clone is a
        // single Rc bump for the common no-env leaf, and no guard is held
        // while the checks and the run below allocate.
        let cached = {
            let cells = agent.roots.global_leaf_cells.borrow();
            match cells[index].as_ref() {
                Some(cell) if cell.name == name => {
                    Some((cell.entry.clone(), cell.global_id, cell.global_generation))
                }
                _ => None,
            }
        };
        if let Some((entry, global_id, global_generation)) = cached
            && self.global_matches(agent, global_id, global_generation)?
            && self.can_inline_leaf()
                && agent.realm_count.get() == 1
                // A termination request stops the next call: the cached leaf
                // must not run, and the general core below is the one that
                // refuses it (it checks at its own top).
                && !agent.is_terminating()
        {
            if agent.jit_hook.is_some() {
                if self.try_jit_leaf(
                    agent,
                    argc,
                    Value::Undefined,
                    &entry.ir,
                    entry.strict,
                    0,
                    entry.environment,
                    caller_arg_base,
                )? {
                    return Ok(());
                }
                // The fused args (if any) were materialized by the JIT
                // attempt; the interpreter fallback reads them from the
                // stack (no caller-frame base).
                return self.run_inline_leaf(agent, argc, Value::Undefined, entry, 0, None);
            }
            return self.run_inline_leaf(agent, argc, Value::Undefined, entry, 0, caller_arg_base);
        }
        // The cache missed: materialize the caller-frame arguments (the
        // fused step no longer pushed them), then the general core.
        if let Some(base) = caller_arg_base {
            for i in 0..argc {
                self.stack.push(*self.frame_get(base + i));
            }
        }
        let callee = self.load_global_value(agent, name)?;
        self.fast_call_core(
            agent,
            argc,
            direct_eval,
            callee,
            Value::Undefined,
            0,
            LeafCacheSite::Global { name },
            false,
        )
    }

    /// The `CallFastSlot` handler (Cut 35 slice 4): like
    /// `do_call_fast_global`, but the callee comes from a frame slot — a
    /// certified-value var holding a certified closure. The slot read is a
    /// plain frame access (side-effect-free), and the compiler fused only
    /// when no argument can write the slot, so the callee-after-args order
    /// is unobservable. `caller_arg_base` is the Cut 35 slice 23 caller-
    /// frame argument base (see `do_call_fast_global`).
    pub(crate) fn do_call_fast_slot(
        &mut self,
        agent: &mut Agent,
        slot: usize,
        caller_arg_base: Option<usize>,
        argc: usize,
    ) -> Result<(), JsError> {
        let callee = self.frame_get(slot);
        // Cut 35 slice 12: the slot-callee leaf cache hit — the frame slot
        // holds the same closure (its heap payload matches the cached one,
        // which the held `callee` keeps alive), so the resolved entry is
        // reused without the kind check, realm check, or leaf lookup.
        let cached = match callee.heap_payload() {
            Some(payload) => {
                let cells = agent.roots.slot_leaf_cells.borrow();
                match cells[slot & (SLOT_LEAF_CELLS - 1)].as_ref() {
                    Some(cell) if cell.payload == payload => Some(cell.entry.clone()),
                    _ => None,
                }
            }
            None => None,
        };
        if let Some(entry) = cached
            && self.can_inline_leaf()
            && agent.realm_count.get() == 1
            // A termination request stops the next call: the cached leaf must
            // not run, and the general core below is the one that refuses it.
            && !agent.is_terminating()
        {
            if agent.jit_hook.is_some() {
                if self.try_jit_leaf(
                    agent,
                    argc,
                    Value::Undefined,
                    &entry.ir,
                    entry.strict,
                    0,
                    entry.environment,
                    caller_arg_base,
                )? {
                    return Ok(());
                }
                // The fused args (if any) were materialized by the JIT
                // attempt; the interpreter fallback reads them from the
                // stack.
                return self.run_inline_leaf(agent, argc, Value::Undefined, entry, 0, None);
            }
            return self.run_inline_leaf(agent, argc, Value::Undefined, entry, 0, caller_arg_base);
        }
        let callee = *callee;
        if let Some(base) = caller_arg_base {
            for i in 0..argc {
                self.stack.push(*self.frame_get(base + i));
            }
        }
        self.fast_call_core(
            agent,
            argc,
            false,
            callee,
            Value::Undefined,
            0,
            LeafCacheSite::Slot {
                index: slot & (SLOT_LEAF_CELLS - 1),
                callee,
            },
            false,
        )
    }

    /// The shared tail of the in-loop self-call entry points: `callee` is
    /// already the value the call site would invoke, so this applies the
    /// lane's remaining gates and pushes the callee's frame on this Vm.
    /// `Ok(true)` means a frame was pushed and the caller must park its resume
    /// op on `Vm::reg_self_pcs`; `Ok(false)` means the callee is not the
    /// running function (or a lane gate declined) and the caller must withdraw
    /// as usual.
    fn push_inline_self_frame(
        &mut self,
        agent: &mut Agent,
        callee: Value,
        this: Value,
        argc: usize,
        below: usize,
        caller: Option<&std::rc::Rc<CompiledBody>>,
    ) -> Result<bool, JsError> {
        let Some(caller) = caller else {
            return Ok(false);
        };
        if self
            .activation
            .current_function
            .is_none_or(|running| running.bits() != callee.bits())
        {
            return Ok(false);
        }
        if agent.jit_hook.is_some() || agent.debug_attached.get() || agent.realm_count.get() != 1 {
            return Ok(false);
        }
        if agent.is_terminating() {
            return Err(crate::agent::termination_error());
        }
        // The in-loop lane grows `inline_calls` without passing through the
        // driver's bound, so it charges the same depth budget here: a call
        // that pushes no stack slots (no arguments, no frame) would otherwise
        // recurse until the heap is exhausted.
        if self.inline_calls.len() >= MAX_SAME_STACK_DEPTH {
            return Err(JsError::new(
                ErrorKind::RangeError,
                "Maximum call stack size exceeded".into(),
            ));
        }
        let Some(scope) = caller.scope.as_ref() else {
            return Ok(false);
        };
        // The same gates `try_push_inline_call`'s self fast path requires, so
        // it is guaranteed to take that path (and keep this body).
        if !caller.env_constant
            || !scope.context_names.is_empty()
            || !caller.same_stack_eligible()
            || agent.field_initializer_depth != 0
        {
            return Ok(false);
        }
        let arg_start = self.stack.len() - argc;
        let pushed = self.try_push_inline_call(
            agent,
            callee,
            this,
            arg_start,
            argc,
            below,
            Some(caller.clone()),
        )?;
        match pushed {
            Some(ir) => {
                debug_assert!(
                    std::rc::Rc::ptr_eq(&ir, caller),
                    "the self fast path keeps the running body",
                );
                self.inline_calls
                    .last_mut()
                    .expect("the frame was just pushed")
                    .in_loop_self = true;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// The `CallFastIdent` form: resolve `name` through the warm global cell
    /// and, when it is the running closure, push its frame in-loop. Only the
    /// warm cell read is attempted here: a cold or shadowed name falls through
    /// to `do_call_fast_ident`, which has the full resolution path and the
    /// driver's self-call lane as its backstop.
    fn try_inline_self_call(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
        argc: usize,
        env_constant: bool,
        caller: Option<&std::rc::Rc<CompiledBody>>,
    ) -> Result<bool, JsError> {
        if !env_constant || !self.activation.globals_unshadowed {
            return Ok(false);
        }
        let Some(callee) = self.try_global_cell_read(agent, name) else {
            return Ok(false);
        };
        self.push_inline_self_frame(agent, callee, Value::Undefined, argc, 0, caller)
    }

    /// The `CallFast` form: the callee and `this` are the two values under the
    /// call's arguments on the stack (`[this, callee, args..]`).
    fn try_inline_self_call_on_stack(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        caller: Option<&std::rc::Rc<CompiledBody>>,
    ) -> Result<bool, JsError> {
        let arg_start = self.stack.len() - argc;
        let callee = self.stack[arg_start - 1];
        let this = self.stack[arg_start - 2];
        self.push_inline_self_frame(agent, callee, this, argc, 2, caller)
    }

    /// The `CallFastIdent` handler: the callee resolves through the environment
    /// (landing in the global-value cell when the chain is clean) and the
    /// arguments already sit on the value stack.
    pub(crate) fn do_call_fast_ident(
        &mut self,
        agent: &mut Agent,
        name: crux::AtomId,
        argc: usize,
        env_constant: bool,
    ) -> Result<(), JsError> {
        let callee = if env_constant
            && self.activation.globals_unshadowed
            && let Some(value) = self.try_global_cell_read(agent, name)
        {
            // The warm cell is the whole read; skip the `load_ident_value`
            // wrapper (and its `Result`) on the hot self-call path.
            value
        } else {
            self.load_ident_value(agent, name, env_constant)?
        };
        // A call to the closure this activation is running cannot be a leaf
        // (its body holds this call step), so the leaf probe and the general
        // callee classification are both skippable: withdraw the activation
        // directly. The driver's same-stack lane resolves the frame from the
        // running body, so nothing here needs the record.
        if self
            .activation
            .current_function
            .is_some_and(|running| running.bits() == callee.bits())
        {
            if agent.is_terminating() {
                return Err(crate::agent::termination_error());
            }
            debug_assert!(self.pending_call.is_none());
            self.pending_call = Some(PendingCall::Function {
                callee,
                this: Value::Undefined,
                arg_start: self.stack.len() - argc,
                argc,
                below: 0,
            });
            return Ok(());
        }
        let mut leaf_known_not = false;
        if let Some(payload) = callee.heap_payload() {
            let index = Self::value_leaf_index(payload);
            // A cached negative verdict settles it: a body cannot become
            // leaf-inlineable after its record was compiled, and one callee is
            // never in both cells, so the positive probe (and its `RefCell`
            // borrow) is skipped once the verdict is warm.
            leaf_known_not = Self::callee_known_not_leaf(agent, index, payload);
            if !leaf_known_not {
                let cached = {
                    let cells = agent.roots.slot_leaf_cells.borrow();
                    match cells[index].as_ref() {
                        Some(cell) if cell.payload == payload => Some(cell.entry.clone()),
                        _ => None,
                    }
                };
                if let Some(entry) = cached
                    && self.can_inline_leaf()
                    && agent.realm_count.get() == 1
                    && !agent.is_terminating()
                {
                    return self.run_leaf_entry(agent, argc, Value::Undefined, entry, 0);
                }
            }
        }
        // The general path reads the arguments in place: `this` is
        // `undefined` and only the arguments were pushed, so the canonical
        // `[this, callee, args]` layout is not built (`below` 0 places the
        // result where the arguments are).
        self.fast_call_core(
            agent,
            argc,
            false,
            callee,
            Value::Undefined,
            0,
            match callee.heap_payload() {
                // Keep the call-site leaf cache: the probe above may have
                // missed only because the entry was not cached yet.
                Some(payload) => LeafCacheSite::Slot {
                    index: Self::value_leaf_index(payload),
                    callee,
                },
                None => LeafCacheSite::None,
            },
            leaf_known_not,
        )
    }

    /// The shared leaf-inline run (Cut 25/34/35): bind `this`, run the
    /// leaf's register or step-path body against the argument region on the
    /// stack top, and replace the call site (`below` values under the
    /// arguments are truncated with them) with the result. Shared by
    /// `fast_call_core` and the global call-site leaf cache (Cut 35
    /// slice 12). Takes the entry by value so a cached entry needs no
    /// further clone.
    ///
    /// Cut 35 slice 23: `caller_arg_base` marks a fused call-store site
    /// whose arguments live in the CALLER's frame slots (the fused steps no
    /// longer push them) — a read-only-param register leaf reads them
    /// straight from the caller's frame (`LeafFrame::CallerSlots`, no stack
    /// traffic); anything else materializes them on the stack first and
    /// runs the normal frame path.
    #[inline(always)]
    fn run_inline_leaf(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        this_value: Value,
        entry: LeafEntry,
        below: usize,
        caller_arg_base: Option<usize>,
    ) -> Result<(), JsError> {
        let ir = entry.ir;
        let strict = entry.strict;
        let environment = entry.environment;
        self.pin_value_stack();
        // Cut 35 slice 1: a register leaf runs on the small dedicated
        // executor with no `run_leaf_call`/`run_leaf_body` indirection
        // and no completion round-trip (a register body always completes
        // with `Return`); a step-path leaf runs through `run_leaf_body`
        // as before. Both paths converge on one result-placement tail.
        let scope = ir.scope.as_ref().expect("a leaf is certified");
        // Cut 35 slice 25: the common leaf has no `this` slot — skip the
        // `bind_this_value` call entirely (its first check would return
        // `undefined` anyway).
        let this_value = if scope.this_slot.is_none() {
            Value::Undefined
        } else {
            self.bind_this_value(agent, scope, strict, this_value)?
        };
        // The call site: where the result replaces the call. A fused
        // call-store site (Cut 35 slice 23) passes `caller_arg_base` and
        // pushes nothing (its args live in the caller's frame); the other
        // callers' args are already on the stack.
        let pre_call = if caller_arg_base.is_some() {
            self.stack.len()
        } else {
            self.stack.len() - argc
        };
        let completion = if let Some(ops) = ir.leaf_ops.as_deref() {
            // Cut 35 slice 23: at a fused call-store site, a register leaf
            // whose params are exactly the frame, all present, and never
            // assigned reads them straight from the caller's frame slots
            // (`LeafFrame::CallerSlots` — no push, no aliased stack
            // region; the fused step already TDZ-checked the slots).
            // Everything else runs on the stack-resident argument region
            // (aliased or carved), with no argument-buffer copy.
            let frame = if let Some(base) = caller_arg_base
                && scope.args_alias
                && argc == scope.frame_size
            {
                LeafFrame::CallerSlots { base, argc }
            } else {
                if let Some(base) = caller_arg_base {
                    for i in 0..argc {
                        self.stack.push(*self.frame_get(base + i));
                    }
                }
                let n = self.stack.len();
                let arg_start = n - argc;
                // Alias the frame onto the caller's argument region when
                // every frame slot is a present parameter (no `this` slot,
                // no var/TDZ slots): `f(x)`, `f(x, y)` with all args
                // supplied — no argument copy, no frame push. Otherwise
                // carve the frame from the stack region directly.
                let arg_base = (scope.this_slot.is_none()
                    && scope.frame_size == scope.arity
                    && argc >= scope.frame_size)
                    .then_some(arg_start);
                if let Some(base) = arg_base {
                    LeafFrame::Alias { base, argc }
                } else {
                    LeafFrame::Stack {
                        base: arg_start,
                        argc,
                    }
                }
            };
            self.run_leaf_regs(agent, ops, &ir, environment, this_value, frame)?
        } else {
            // Step-path leaf: materialize the fused site's args (if any),
            // then carve the frame straight from the stack argument region.
            if let Some(base) = caller_arg_base {
                for i in 0..argc {
                    self.stack.push(*self.frame_get(base + i));
                }
            }
            let n = self.stack.len();
            let arg_start = n - argc;
            self.run_leaf_body(
                agent,
                &ir,
                environment,
                strict,
                this_value,
                FrameArgs::Stack {
                    start: arg_start,
                    argc,
                },
            )?
        };
        let result = Self::leaf_completion_result(completion)?;
        self.stack.truncate(pre_call - below);
        self.stack.push(result);
        Ok(())
    }

    /// Run an already-resolved leaf entry at a call site whose `[this, callee,
    /// args..]` sit on the value stack: the result replaces the call site and
    /// `below` values under it are dropped with the arguments. This is
    /// `fast_call_core`'s leaf arm without re-deriving the entry, for a caller
    /// that already holds one (`try_leaf_call`).
    pub(crate) fn run_leaf_entry(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        this: Value,
        entry: LeafEntry,
        below: usize,
    ) -> Result<(), JsError> {
        // A freshly taken or freshly restored Vm has no binding state a leaf
        // could resolve against (see `can_inline_leaf`), so the gate is a
        // debug assertion here rather than a per-call branch.
        debug_assert!(self.can_inline_leaf());
        if agent.is_terminating() {
            return Err(crate::agent::termination_error());
        }
        if self.try_jit_leaf(
            agent,
            argc,
            this,
            &entry.ir,
            entry.strict,
            below,
            entry.environment,
            None,
        )? {
            return Ok(());
        }
        self.run_inline_leaf(agent, argc, this, entry, below, None)
    }

    /// `run_leaf_entry` for a caller that has already decided the compiled lane
    /// does not pay: a builtin's callback loop with a *small* leaf callee. From
    /// a Rust caller the JIT entry point pays `lookup_info`, the `leaf_gen`
    /// bump G15 requires at `jit_depth == 0`, and the whole `run_jit_leaf`
    /// prologue per element, and a three-step body costs less to run than that
    /// prologue: measured on `opcost/array_for_each`'s shape, the row is 21.0 ms
    /// through the compiled lane against 18.1 ms interpreted. The threshold
    /// lives with the caller.
    pub(crate) fn run_leaf_entry_interpreted(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        this: Value,
        entry: LeafEntry,
        below: usize,
    ) -> Result<(), JsError> {
        debug_assert!(self.can_inline_leaf());
        if agent.is_terminating() {
            return Err(crate::agent::termination_error());
        }
        self.run_inline_leaf(agent, argc, this, entry, below, None)
    }

    /// Try the JIT leaf path at this call site, shared by every leaf entry
    /// point. `caller_arg_base` marks a fused call-store site whose
    /// arguments live in the caller's frame slots (Cut 35 slice 23) —
    /// materialize them first so `run_jit_leaf` reads them from the stack; a
    /// `None` base means the arguments are already on the stack (a normal
    /// call site, TCO, or a construct site the caller materialized). Returns
    /// `Ok(true)` when the compiled body ran (its result replaced the call
    /// site), `Ok(false)` when the hook is absent or the body has no
    /// compiled code — the caller falls back to the interpreter, and any
    /// materialized arguments remain on the stack for the stack-argument
    /// fallback.
    #[allow(clippy::too_many_arguments)]
    fn try_jit_leaf(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        this: Value,
        ir: &std::rc::Rc<CompiledBody>,
        strict: bool,
        below: usize,
        environment: Option<EnvRef>,
        caller_arg_base: Option<usize>,
    ) -> Result<bool, JsError> {
        if agent.jit_hook.is_none() {
            return Ok(false);
        }
        if let Some(base) = caller_arg_base {
            for i in 0..argc {
                self.stack.push(*self.frame_get(base + i));
            }
        }
        self.run_jit_leaf(agent, argc, this, ir, strict, below, environment)
    }

    /// The JIT leaf path (see `crate::jit`): run `ir`'s compiled machine
    /// code against a `vm.stack` frame/working region, mirroring
    /// `run_inline_leaf`'s stack discipline — the call site's arguments are
    /// the top `argc` stack values and the result replaces them. Returns
    /// `Ok(true)` when the compiled body ran, `Ok(false)` when the body has
    /// no compiled code (the caller falls back to the interpreter), and
    /// `Err` on a thrown error.
    ///
    /// C0b: the frame and the JIT's working area are a segment of
    /// `self.stack` (mirroring `run_leaf_body`), reserved to `stack_cap` for
    /// the run so a helper's push cannot reallocate the `Vec` under the
    /// machine code's baked pointers. `leaf_frame_base` addresses the frame
    /// half, so a helper's `frame_get` reads the leaf's own frame.
    #[allow(clippy::too_many_arguments)]
    fn run_jit_leaf(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        this_value: Value,
        ir: &std::rc::Rc<CompiledBody>,
        strict: bool,
        below: usize,
        environment: Option<EnvRef>,
    ) -> Result<bool, JsError> {
        let pre_call = self.stack.len() - argc;
        self.run_jit_leaf_from(
            agent,
            this_value,
            ir,
            strict,
            below,
            environment,
            FrameArgs::Stack {
                start: pre_call,
                argc,
            },
            pre_call,
        )
    }

    /// The leaf JIT run over an explicit argument source: the frame is carved
    /// above the stack top from `args` (a stack range or an external slice),
    /// and on completion the region above `pre_call - below` is replaced by
    /// the returned value.
    #[allow(clippy::too_many_arguments)]
    fn run_jit_leaf_from(
        &mut self,
        agent: &mut Agent,
        this_value: Value,
        ir: &std::rc::Rc<CompiledBody>,
        strict: bool,
        below: usize,
        environment: Option<EnvRef>,
        args: FrameArgs<'_>,
        pre_call: usize,
    ) -> Result<bool, JsError> {
        let Some(hook) = agent.jit_hook else {
            return Ok(false);
        };
        // A deferred/refused core leaf returns to the interpreter without the
        // per-call leaf-generation bump and full admission lookup; the work
        // counter (fed by the interpreter leaf runner) re-enables the consult
        // once the body crosses its threshold.
        if crate::ir::core_jit_active()
            && let Some(core) = ir.core_body.get_ref()
            && crate::jit::core_jit_deferred(core)
        {
            return Ok(false);
        }
        // The recursion guard: a nested JIT frame runs with its own private
        // frame/working buffer on the native stack, so unbounded JIT nesting
        // could exhaust it — beyond the cap, fall back to the interpreter
        // (which is what `Ok(false)` routes to).
        if agent.jit_depth >= crate::jit::MAX_JIT_DEPTH {
            return Ok(false);
        }
        // The value-stack side of the guard (see `Vm::check_value_stack`)
        // runs after the lookup so it uses `stack_usage`, which includes the
        // optimizing tier's GC-root spill slots.
        // G15: see `jit::run_jit_body` — this entry point's `lookup_info` can
        // evict compiled code, so a top-level leaf run bumps the code
        // generation to keep the agent's shared leaf-call records from naming
        // a freed entry. (A leaf body has no call steps, so its own run never
        // consults the table.)
        if agent.jit_depth == 0 {
            agent.leaf_gen = agent.leaf_gen.wrapping_add(1);
        }
        let scope = ir.scope.as_ref().expect("a leaf is certified");
        // The per-body fast pointer (set on the first successful lookup —
        // the cache clears it when the entry is evicted, so a set pointer
        // is always valid): a hot call skips the hook entirely. Null = not
        // JIT-compilable, run the interpreter. The in-flight flag is the
        // enclosing JIT depth: a nested lookup (a helper re-entering the
        // interpreter mid-run) must not let the cache evict a running
        // frame's code.
        let info_ptr = crate::jit::lookup_info_for(agent, hook, ir, agent.jit_depth > 0);
        if info_ptr.is_null() {
            return Ok(false);
        }
        // SAFETY: the cache clears the per-body fast pointer on eviction, so
        // a pointer the caller just obtained (with no frame in flight to
        // evict) is into the cache's own live entry.
        let info = unsafe { &*info_ptr };
        self.check_value_stack(info.stack_usage)?;
        // SAFETY: `info.entry` is a code pointer the cache owns; a fn
        // pointer is pointer-sized, so the integer cast is exact.
        let entry: crate::jit::JitEntry = unsafe { std::mem::transmute(info.entry) };
        // The common leaf has no `this` slot — skip `bind_this_value` (its
        // first check would return `undefined` anyway), mirroring
        // `run_inline_leaf`.
        let this_value = if scope.this_slot.is_none() {
            Value::Undefined
        } else {
            self.bind_this_value(agent, scope, strict, this_value)?
        };
        // Saved for a deopt resume: the machine code writes `vm.ip` on a
        // `DISPATCH_DEOPT`, so the caller's position must be restored after.
        let caller_ip = self.activation.ip;
        // Cut 28/30 mirror: a leaf that reads captured bindings resolves
        // them against its own per-call capture context (`body_context`)
        // built from the closure's environment — clone it and swap both
        // env fields like `run_leaf_body`, restoring them after the run. A
        // leaf with neither context nor per-iteration reads never touches an
        // env, so both swaps are skipped.
        let (caller_body_context, caller_lexical_env) = if let Some(environment) = environment {
            let body_env = match scope.new_body_context(
                &environment,
                match args {
                    FrameArgs::Slice(slice) => slice,
                    FrameArgs::Stack { start, argc } => &self.stack[start..start + argc],
                },
            )? {
                Some(context) => context,
                None => environment,
            };
            if ir.leaf_needs_env {
                (
                    Some(self.activation.body_context.replace(body_env)),
                    Some(std::mem::replace(
                        &mut self.activation.lexical_env,
                        body_env,
                    )),
                )
            } else {
                (Some(self.activation.body_context.replace(body_env)), None)
            }
        } else {
            debug_assert!(!ir.leaf_uses_env);
            (None, None)
        };
        // C0b: the frame (this slot, params, `var`s as undefined, `let`/`const`
        // in the TDZ — `run_leaf_body`'s layout) plus the JIT's working area
        // and the helper slack is a segment of `vm.stack`, exactly like the
        // interpreter leaf — not a private buffer. `leaf_frame_base` addresses
        // it, so a helper's `frame_get` reads the leaf's own frame. The
        // `reserve` to `stack_cap` keeps a helper push from reallocating the
        // segment (the baked pointers must stay valid).
        let buf_len = scope.frame_size + info.stack_usage + crate::jit::JIT_STACK_SLACK;
        let frame_base = self.stack.len();
        let frame = self.carve_frame(scope, args, Some(this_value), false);
        self.stack.resize(frame_base + buf_len, Value::Undefined);
        self.stack
            .reserve(self.stack_cap.saturating_sub(self.stack.len()));
        // The region pointer is baked into the machine code and the ctx and
        // must stay valid for the whole run; the `reserve` above pins the
        // backing allocation for pushes up to `stack_cap`.
        let region_ptr = unsafe { self.stack.as_mut_ptr().add(frame_base) };
        // The live global for the compiled `LoadGlobal` fast path: resolved
        // and cached on this Vm (the machine code re-reads its id/generation
        // in place, so a mid-run mutation invalidates the value cells).
        let global = self.global_object(agent)?;
        // The compiled `LoadIdent` probe's env-chain gate (see
        // `crate::jit::run_jit_body`): a hit serves the global-value cell, so
        // the body's reads must be unshadowed. Leaf bodies never contain
        // `LoadIdent` (`steps_are_leaf` excludes the reference machinery), so
        // this is computed for uniformity only.
        let globals_unshadowed = {
            let current = agent.running_context()?.lexical_environment;
            crate::jit::globals_unshadowed_for(ir, current)
        };
        // M10/C4a: snapshot the realm once for the leaf run (same words and
        // fallbacks as `run_jit_body`); a leaf without an apply/intrinsic site
        // keeps the identity-check-disabling values.
        let realm = crate::jit::RealmSnapshot::capture(agent);
        let (apply_builtin_bits, call_builtin_bits) = if ir.has_call_apply {
            (realm.realm_apply_bits, realm.realm_call_bits)
        } else {
            (0, 0)
        };
        let intrinsic_bits = if ir.has_call_intrinsic {
            realm.realm_intrinsic_bits
        } else {
            crate::jit::zero_intrinsic_bits_ptr()
        };
        let lane_stats_on = crate::jit::lane_stats::on();
        let body_stats_on = crate::jit::body_stats::on();
        let activation = self.activation_ptr();
        let mut ctx = crate::jit::JitCallContext {
            pending: false,
            error: crate::jit::none_jit_error(),
            agent: agent as *mut Agent,
            vm: self as *mut Vm,
            activation,
            global_object: global.as_ptr() as *mut std::os::raw::c_void,
            global_bits: Value::Object(global).bits(),
            global_value_cells: agent.roots.global_value_cell_base(),
            member_value_cells: agent.roots.member_value_cell_base(),
            computed_read_cells: agent.roots.computed_read_cell_base(),
            member_map_cells: agent.member_map_cells.as_ptr() as *mut std::os::raw::c_void,
            member_chain_cells: agent.member_chain_cells.as_mut_ptr() as *mut std::os::raw::c_void,
            member_chain_map_cells: agent.member_chain_map_cells.as_mut_ptr()
                as *mut std::os::raw::c_void,
            globals_unshadowed,
            buf_end: (region_ptr as usize + buf_len * std::mem::size_of::<Value>())
                as *mut std::os::raw::c_void,
            leaf_epoch: 0,
            leaf_records: agent.leaf_records.as_mut_ptr(),
            member_read_records: agent.member_read_records.as_mut_ptr(),
            member_store_records: agent.member_store_records.as_mut_ptr(),
            leaf_gen: agent.leaf_gen,
            body: std::rc::Rc::as_ptr(ir),
            carrier: std::ptr::null(),
            tail: false,
            current_function: 0,
            self_entry: 0,
            self_stack_usage: 0,
            self_inline_ok: false,
            apply_builtin_bits,
            call_builtin_bits,
            intrinsic_bits,
            string_prototype_bits: realm.realm_string_bits,
            dispatch_value: 0,
            suspension: None,
            suspend_sp: 0,
            resume_kind: 0,
            resume_ip: 0,
            reg_resume: 0,
            resume_sp: 0,
            resume_value: 0,
            gc_ticks: crate::jit::JIT_GC_PROBE_INTERVAL,
            alloc_count: crux::heap::alloc_counter_ptr(),
            spec_step: u64::MAX,
            realm_intrinsic_bits: realm.realm_intrinsic_bits,
            realm_apply_bits: realm.realm_apply_bits,
            realm_call_bits: realm.realm_call_bits,
            realm_string_bits: realm.realm_string_bits,
            lane_stats_on,
            body_stats_on,
        };
        let frame_ptr = region_ptr as *mut std::os::raw::c_void;
        // SAFETY: the region has `frame_size + stack_usage + slack` slots, so
        // the working base sits `frame_size` values above the frame base.
        let stack_ptr = unsafe { region_ptr.add(scope.frame_size) } as *mut std::os::raw::c_void;
        // Cut 51: an array literal (`ArrayBegin` is leaf-eligible — a leaf
        // may build an array) grows `array_index_stack` on the CALLER's Vm;
        // the leaf's steps keep it balanced on the normal path, but a throw
        // mid-literal must not leak the entry into the caller's next
        // literal — mirror `run_leaf_body`'s length save/truncate.
        let array_index_stack_len = self.array_index_stack.len();
        // The pushed frame addresses the frame half of the region for the run,
        // so a helper's `frame_get`/`frame_get_mut` reads the leaf's own frame.
        agent.jit_depth += 1;
        let result = unsafe {
            (entry)(
                frame_ptr,
                stack_ptr,
                (&mut ctx as *mut crate::jit::JitCallContext) as *mut std::os::raw::c_void,
            )
        };
        agent.jit_depth -= 1;
        // A guard in the leaf body failed. The machine code mirrored the live
        // operand stack at `work` (right above the frame) and set `vm.ip` to the
        // resume step. Run the rest of the leaf body interpreted from there, on
        // this Vm, with the frame still in place — re-running the body from the
        // start would double any read side effect. The frame layout matches the
        // interpreter's leaf layout, so no rebuild is needed: frame at
        // `frame_base`, operands above it.
        if result == crate::jit::DISPATCH_DEOPT {
            crate::jit::JIT_DEOPT_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            agent.note_jit_deopt();
            let resume_ip = self.activation.ip;
            // A leaf deopt is a distinct event from the general path's: it
            // neither clears the body's fast pointer nor bumps
            // `deopt_retries`, so the body keeps deopting on the same code and
            // the cache never rebuilds it. Tagged so a trace separates the two.
            if crate::jit::JIT_DEOPT_TRACE.load(std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "jit-deopt-leaf step={} {}",
                    resume_ip,
                    crate::jit::deopt_body_id(ir)
                );
            }
            let off = (ctx.suspend_sp as usize).saturating_sub(region_ptr as usize)
                / std::mem::size_of::<Value>();
            self.stack.truncate(frame_base + off);
            // The interpreter leaf-run state the compiled path never set (it
            // touches none of these), mirroring `run_leaf_body`.
            let caller_completion =
                std::mem::replace(&mut self.activation.completion, Value::Undefined);
            let caller_completion_is_empty = self.activation.completion_is_empty;
            self.activation.completion_is_empty = true;
            let caller_loop_counter = self.activation.loop_counter;
            self.activation.loop_counter = 0.0;
            let caller_strict = self.activation.strict;
            self.activation.strict = strict;
            let caller_chain_short = self.activation.chain_short;
            self.activation.chain_short = false;
            self.activation.ip = resume_ip;
            let outcome = if crate::ir::core_jit_active() && agent.core_jit_hook.is_some() {
                // A core-JIT leaf guard resumes at a core instruction index in
                // the core interpreter, never the Step interpreter. Retire the
                // speculated core entry so the next call rebuilds guard-free.
                let core = crate::ir::core_body_ref(ir);
                core.note_deopt();
                self.run_core_interp(agent, ir, core)
            } else {
                self.run_inner_inner(agent, ir)
            };
            self.activation.ip = caller_ip;
            self.activation.completion = caller_completion;
            self.activation.completion_is_empty = caller_completion_is_empty;
            self.activation.loop_counter = caller_loop_counter;
            self.activation.strict = caller_strict;
            self.activation.chain_short = caller_chain_short;
            let popped = self.pop_frame();
            debug_assert_eq!(popped, Some(frame));
            self.stack.truncate(pre_call - below);
            self.array_index_stack.truncate(array_index_stack_len);
            if let Some(saved_env) = caller_body_context {
                self.activation.body_context = saved_env;
            }
            if let Some(saved_env) = caller_lexical_env {
                self.activation.lexical_env = saved_env;
            }
            let completion = match outcome {
                Ok(crate::ir::VmOutcome::Completed(completion)) => completion,
                Ok(_) => {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "leaf deopt produced a non-return completion".into(),
                    ));
                }
                Err(error) => return Err(error),
            };
            let value = Self::leaf_completion_result(completion)?;
            self.stack.push(value);
            crate::call_census::count(crate::call_census::JIT_LEAF);
            return Ok(true);
        }
        let popped = self.pop_frame();
        debug_assert_eq!(popped, Some(frame));
        // Unwind the argument region and the frame/working area (the region is
        // a `vm.stack` segment now), then surface a pending error or land the
        // result — `run_inline_leaf`'s tail. The compiled body stops executing
        // after a throwing slow path, so the pending error, when set, is the
        // call's only error.
        self.stack.truncate(pre_call - below);
        self.array_index_stack.truncate(array_index_stack_len);
        if let Some(saved_env) = caller_body_context {
            self.activation.body_context = saved_env;
        }
        if let Some(saved_env) = caller_lexical_env {
            self.activation.lexical_env = saved_env;
        }
        if ctx.pending {
            return Err(ctx.error.take().expect("a pending JIT error is present"));
        }
        self.stack.push(Value::from_bits(result));
        crate::call_census::count(crate::call_census::JIT_LEAF);
        Ok(true)
    }

    /// The shared fast-call core: `callee`/`this` as values, the arguments
    /// as the top `argc` stack values, `below` values under them to truncate
    /// with the arguments on completion. Covers the leaf-inline path (Cut
    /// 25/34/35), direct eval, and the general call.
    #[allow(clippy::too_many_arguments)]
    fn fast_call_core(
        &mut self,
        agent: &mut Agent,
        argc: usize,
        direct_eval: bool,
        callee: Value,
        this: Value,
        below: usize,
        leaf_cache: LeafCacheSite,
        // The call site already holds a negative leaf verdict for this callee:
        // skip the probe below (the caller cached it in the slot-callee cell).
        leaf_known_not: bool,
    ) -> Result<(), JsError> {
        // A termination request stops the next call. Every arm below starts
        // new execution — the leaf inline, a registered builtin's handler —
        // and none of them may start once the request is up; the general
        // path ends at `call_inner`, whose own check point is too late for
        // the arms that return before it.
        if agent.is_terminating() {
            return Err(crate::agent::termination_error());
        }
        let n = self.stack.len();
        let arg_start = n - argc;
        // Cut 25: inline a certified leaf call onto this Vm. The eligibility
        // checks are the cheap ones first; the record lookup is what the
        // general path pays anyway. A leaf is never eval (a builtin) and
        // always callable, so the eval/type checks below are skipped.
        if !leaf_known_not
            && self.can_inline_leaf()
            && let ValueKind::Function(function) = callee.kind()
            && matches!(function.kind, crux::function::FunctionKind::EcmaScript)
            // The leaf runs with the caller's realm current: cross-realm
            // calls dispatch with the callee's realm, which the inline path
            // cannot.
            && agent.realm_count.get() == 1
            // Cut 33/34: the record-derived eligibility and the per-call
            // data (ir, strictness, closure env) come from a direct-mapped
            // cache, skipping the `ecma_functions` table lookup on a hit.
            && let Some(entry) = agent.leaf_lookup(function.id())
        {
            match leaf_cache {
                LeafCacheSite::Global { name } => {
                    // Cache the resolved entry for the next call (the
                    // callee is stable under the compiler's guard; the
                    // generation re-validates any global mutation).
                    let index = Self::global_cell_index(name);
                    let cached = entry.clone();
                    let global = self.global_object(agent)?;
                    agent.roots.global_leaf_cells.borrow_mut()[index] = Some(GlobalLeafCell {
                        name,
                        global_id: global.id(),
                        global_generation: global.generation(),
                        entry: cached,
                    });
                }
                LeafCacheSite::Slot { index, callee } => {
                    // The held `callee` keeps the closure alive, so its
                    // payload can never be reused while the entry exists.
                    let cached = entry.clone();
                    agent.roots.slot_leaf_cells.borrow_mut()[index] = Some(SlotLeafCell {
                        payload: callee
                            .heap_payload()
                            .expect("a leaf callee is a heap function value"),
                        callee,
                        entry: cached,
                    });
                }
                LeafCacheSite::None => {}
            }
            // The JIT path (when installed) runs the certified body's
            // machine code; a body without compiled code falls through to
            // the interpreter's leaf-inline run.
            if self.try_jit_leaf(
                agent,
                argc,
                this,
                &entry.ir,
                entry.strict,
                below,
                entry.environment,
                None,
            )? {
                return Ok(());
            }
            return self.run_inline_leaf(agent, argc, this, entry, below, None);
        }
        // Cache a definitive negative leaf verdict at this call site: an
        // EcmaScript callee whose record is not leaf-inlineable can never
        // become one (the record is immutable once compiled and function ids
        // are never reused), so the next call through this site skips the
        // probe. Kept out of the positive cell so its hot path is untouched.
        if !leaf_known_not
            && let LeafCacheSite::Slot { index, callee } = leaf_cache
            && let Some(payload) = callee.heap_payload()
            && let ValueKind::Function(function) = callee.kind()
            && matches!(function.kind, crux::function::FunctionKind::EcmaScript)
            && agent.leaf_lookup(function.id()).is_none()
        {
            agent.roots.not_leaf_cells[index].set(Some(NotLeafCell { payload, callee }));
        }
        let args = &self.stack[arg_start..n];
        // Registered-builtin fast path: an installed builtin (Map/Set/
        // String/Array/... method registered at `Intrinsics::define` time)
        // is a function object whose native handler runs `(agent, this,
        // args)` directly — skip the per-call %eval% intrinsic lookup (a
        // JsString alloc + HashMap hit every non-EcmaScript call pays), the
        // callable check (a registered builtin is a function), and
        // `call_inner`'s kind redispatch. The eval hosts are never
        // registered (they keep the identity chain), so no eval semantics
        // are bypassed; the single-realm guard mirrors the leaf path — the
        // general path otherwise pushes the callee's owning realm so a
        // cross-realm handler creates its errors in the right realm.
        //
        // One direct-mapped cell now carries the whole verdict (Cut 79's
        // handler / Cut 80's crux-native closure / neither), so a warm
        // builtin call no longer SipHashes the thread-local handler map and
        // the `builtin_dispatch_cache` HashMap on every call.
        //
        // The callee is classified once: a Function value is always callable,
        // and only a `Builtin` can be a registered handler or the `%eval%`
        // intrinsic. An ordinary EcmaScript callee — the user-function call
        // this lane mostly performs — therefore skips the builtin-table probe,
        // the eval identity lookup, and the callable check.
        let mut is_callable_function = false;
        let mut is_builtin = false;
        if let ValueKind::Function(function) = callee.kind() {
            is_callable_function = true;
            is_builtin = matches!(function.kind, crux::function::FunctionKind::Builtin { .. });
            if is_builtin && agent.realm_count.get() == 1 {
                let is_native = matches!(
                    &function.kind,
                    crux::function::FunctionKind::Builtin { call: Some(_), .. }
                );
                match agent.builtin_call_lookup(
                    function.id(),
                    is_native,
                    function.resolver().is_some(),
                ) {
                    // A registered builtin's handler — an agent-dependent engine
                    // method (the Map/Set/String/Array members `Intrinsics::define`
                    // installs). Only a host callback withdraws (see the
                    // crux-native note below); a handler the engine registered runs
                    // in place, its own body being the whole call.
                    crate::function::BuiltinCall::Handler { handler, reentrant } => {
                        if reentrant {
                            debug_assert!(self.pending_call.is_none());
                            self.pending_call = Some(PendingCall::Handler {
                                handler,
                                this,
                                arg_start,
                                argc,
                                below,
                            });
                            return Ok(());
                        }
                        let result = handler(agent, &this, args)?;
                        self.stack.truncate(arg_start - below);
                        self.stack.push(result);
                        return Ok(());
                    }
                    // A promise resolving function (spec 27.2.1.3.1) settles
                    // the promise its record names. It is engine code, like a
                    // registered handler, so it runs in place here rather than
                    // withdrawing to the general path: an object resolution's
                    // `then` getter is a nested call that returns before this
                    // one does.
                    crate::function::BuiltinCall::Resolver => {
                        if let Some((flag, data, is_reject)) = function.resolver() {
                            let result = crate::builtins::promise::dispatch_resolver(
                                agent, flag, data, is_reject, args,
                            )?;
                            self.stack.truncate(arg_start - below);
                            self.stack.push(result);
                            return Ok(());
                        }
                    }
                    // Warm crux-native builtins (Math/JSON/typed-array methods
                    // whose body is a plain `NativeFn`): the function's own
                    // native closure is the whole call. A host callback among
                    // them (`mark_host_reentrant` — a `v8::Function`, an op) may
                    // run JavaScript that nests before it returns, so it
                    // withdraws and runs on its own activation; every
                    // engine-defined built-in runs in place, where a
                    // `valueOf`/callback it triggers returns before it does and
                    // pays no frame per cycle. A `call: None` builtin keeps
                    // falling through.
                    crate::function::BuiltinCall::Native { reentrant } => {
                        if let crux::function::FunctionKind::Builtin {
                            call: Some(native), ..
                        } = &function.kind
                        {
                            if reentrant {
                                debug_assert!(self.pending_call.is_none());
                                self.pending_call = Some(PendingCall::Native {
                                    callee,
                                    this,
                                    arg_start,
                                    argc,
                                    below,
                                });
                                return Ok(());
                            }
                            let result = native(agent as *mut Agent as *mut (), &this, args)?;
                            self.stack.truncate(arg_start - below);
                            self.stack.push(result);
                            return Ok(());
                        }
                    }
                    crate::function::BuiltinCall::Other => {}
                }
            }
        }
        if is_builtin && is_eval_function(agent, &callee)? {
            let source = args.first().cloned().unwrap_or(Value::Undefined);
            // The `eval` builtin (spec 18.2.1 step 1): a non-string argument
            // is returned unchanged — only a primitive string is parsed.
            if !matches!(source.kind(), ValueKind::String(_)) {
                self.stack.truncate(arg_start - below);
                self.stack.push(source);
                return Ok(());
            }
            let source = crux::convert::to_string(&source)?;
            let result =
                crate::script::perform_eval(agent, &source, self.activation.strict, direct_eval)?;
            self.stack.truncate(arg_start - below);
            self.stack.push(result);
            return Ok(());
        }
        if !is_callable_function && !is_callable(&callee) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                format!("{} is not a function", crux::value::type_of(&callee)),
            ));
        }
        // Withdraw the dispatch frame: record the activation for the driver to
        // perform with that frame popped (see [`PendingCall`]), leaving the
        // call site on the stack for the completion — `complete_call` reads
        // the arguments in place and truncates `below` values under them,
        // exactly as performing the call here would.
        debug_assert!(self.pending_call.is_none());
        self.pending_call = Some(PendingCall::Function {
            callee,
            this,
            arg_start,
            argc,
            below,
        });
        Ok(())
    }

    /// Open a `for-in` enumeration (spec 14.7.5): a nullish RHS pushes an empty
    /// state that skips the loop, otherwise the enumerated keys are captured
    /// with the generation/fast verdict. `top`/`end` are the loop's instruction
    /// boundaries in whichever stream is running (step indices for the Step
    /// VM, core instruction indices for the core ISA).
    pub(crate) fn for_in_begin(
        &mut self,
        agent: &mut Agent,
        top: usize,
        end: usize,
        rhs: Value,
    ) -> Result<(), JsError> {
        if is_nullish(&rhs) {
            let dummy = crux::object::JsObject::ordinary_object_create(None);
            self.for_in_stack.push(ForInState {
                base: dummy,
                keys: std::rc::Rc::new(Vec::new()),
                index: 0,
                base_generation: 0,
                fast: false,
                top,
                end,
            });
            return Ok(());
        }
        let obj = crate::context::to_object(agent, &rhs)?;
        let obj = crate::context::as_object(&obj)
            .ok_or_else(|| JsError::new(ErrorKind::TypeError, "for-in over a non-object".into()))?;
        let keys = for_in_keys(agent, &obj, &rhs)?;
        let fast = for_in_generation_tracked(&obj) && keys.iter().all(|(level, _)| *level == 0);
        self.for_in_stack.push(ForInState {
            base: obj,
            keys,
            index: 0,
            base_generation: obj.generation.get(),
            fast,
            top,
            end,
        });
        Ok(())
    }

    /// Open a `for-of` iteration (spec 14.7.6): capture either the dense-array
    /// fast entry or the iterator record, push the `(top, end)` boundary, and
    /// seed the optional compiled fast cursor slots `(array_slot, index_slot)`.
    pub(crate) fn for_of_begin(
        &mut self,
        agent: &mut Agent,
        top: usize,
        end: usize,
        cursor: Option<(usize, usize)>,
        rhs: Value,
    ) -> Result<(), JsError> {
        let entry = match crate::expr::for_of_begin(agent, &rhs)? {
            crate::expr::ForOfState::Generic(record) => ForOfEntry::Generic(record),
            crate::expr::ForOfState::FastArray(array) => ForOfEntry::Fast { array, index: 0 },
        };
        let fast = match &entry {
            ForOfEntry::Fast { array, .. } => *array,
            ForOfEntry::Generic(_) => Value::Undefined,
        };
        self.for_of_stack.push(entry);
        self.for_of_boundaries.push((top, end));
        if let Some((array_slot, index_slot)) = cursor {
            *self.frame_get_mut(array_slot) = fast;
            *self.frame_get_mut(index_slot) = Value::from_bits(0);
        }
        Ok(())
    }

    /// The for-of iteration step (spec 14.7.6.2, `%ArrayIteratorPrototype%.next`
    /// for the fast path): advance the innermost for-of entry and land the
    /// element on the value stack (the general shape) or in a frame slot
    /// directly (the fused bind, Cut 21). On a successful fetch, `back` is
    /// where the loop continues (the do-while body start, Cut 35 slice 18 —
    /// no per-element back-jump); on exhaustion, `done`.
    pub(crate) fn for_of_next(
        &mut self,
        agent: &mut Agent,
        done: usize,
        back: usize,
        target: ForOfNextTarget,
    ) -> Result<(), JsError> {
        match self.for_of_advance(agent)? {
            ForOfAdvance::Element(value) => {
                match target {
                    ForOfNextTarget::Stack => self.stack.push(value),
                    ForOfNextTarget::Slot(slot) => *self.frame_get_mut(slot) = value,
                }
                self.activation.ip = back;
            }
            ForOfAdvance::Done => self.activation.ip = done,
        }
        Ok(())
    }

    /// Advance the innermost for-of entry (spec 14.7.6.2,
    /// `%ArrayIteratorPrototype%.next` for the fast path). The dense fast
    /// path re-reads the length and the element every step so a body that
    /// mutates the array is observed exactly as the stock iterator would. A
    /// generic `next()` error propagates with `for_of_stepping` left set so
    /// the close machinery skips the iterator (spec 14.7.6.2 uses `?` on the
    /// next call — only a normal completion or an abrupt body/head
    /// completion closes).
    pub(crate) fn for_of_advance(&mut self, agent: &mut Agent) -> Result<ForOfAdvance, JsError> {
        // The innermost state is cloned out so the arm can mutate the stacks
        // while agent-side calls run.
        let fast = match self.for_of_stack.last() {
            Some(ForOfEntry::Fast { array, index }) => Some((*array, *index)),
            _ => None,
        };
        if let Some((array, index)) = fast {
            let length = Self::array_length(agent, &array)?;
            if index as u64 >= length {
                self.for_of_stack.pop();
                self.for_of_boundaries.pop();
                return Ok(ForOfAdvance::Done);
            }
            // The element read goes through the numeric direct-mapped cache
            // (no per-element number→string→intern round-trip); a hole or
            // structural change falls back to the full Get.
            let value = match Self::array_element_get(agent, &array, index as u64) {
                Some(value) => value,
                None => {
                    let value = crate::context::get_property_key(
                        agent,
                        &array,
                        &PropertyKey::from_utf8(&index.to_string()),
                        array,
                    )?;
                    Self::resolve_array_element(agent, &array, index as u64);
                    value
                }
            };
            if let Some(ForOfEntry::Fast { index: slot, .. }) = self.for_of_stack.last_mut() {
                *slot = index + 1;
            }
            return Ok(ForOfAdvance::Element(value));
        }
        let Some(iterator) = self.for_of_stack.last() else {
            return Err(JsError::new(
                ErrorKind::SyntaxError,
                "ForOfNext without a for-of".into(),
            ));
        };
        let ForOfEntry::Generic(iterator) = iterator else {
            unreachable!("fast entries are handled above")
        };
        let iterator = iterator.clone();
        // A `next()` error propagates without closing the iterator (spec
        // 14.7.6.2 uses `?`): the flag stays set on the error path so the
        // close machinery skips it.
        self.for_of_stepping = true;
        match iterator_step(agent, &iterator) {
            Ok(Some(value)) => {
                self.for_of_stepping = false;
                Ok(ForOfAdvance::Element(value))
            }
            Ok(None) => {
                self.for_of_stepping = false;
                self.for_of_stack.pop();
                self.for_of_boundaries.pop();
                Ok(ForOfAdvance::Done)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn for_binding_put(
        &mut self,
        agent: &mut Agent,
        left: &ForBinding,
        value: Value,
    ) -> Result<(), JsError> {
        // The loop value (a for-in key string / for-of element) is a Rust
        // local, and the per-iteration environment is not on the env stack yet
        // while its bindings are created — both must be rooted across the
        // allocating binding calls below.
        let mut roots = crux::heap::RootScope::new();
        roots.root_value(value);
        match left {
            ForBinding::Expr(expr) => {
                // A destructuring head (`for ({a, b} of …)`, `for ([a] in …)`)
                // is an assignment pattern, not a reference (spec 14.7.6 step
                // 6.b).
                if matches!(&expr.kind, ExprKind::Array(_) | ExprKind::Object(_)) {
                    crate::binding::destructuring_assignment(
                        agent,
                        expr,
                        value,
                        self.activation.strict,
                    )?;
                } else {
                    let reference =
                        crate::expr::eval_reference(agent, expr, self.activation.strict)?;
                    crate::context::put_value(agent, &reference, value)?;
                }
            }
            ForBinding::VarDecl { kind, pattern, .. } => {
                if *kind == VarDeclKind::Var {
                    crate::binding::binding_initialization(
                        agent,
                        pattern,
                        value,
                        None,
                        self.activation.strict,
                    )?;
                } else {
                    let outer = self.activation.lexical_env;
                    let env = new_declarative_environment(Some(outer));
                    roots.root_box(env);
                    let mut names = Vec::new();
                    crate::script::bound_names(pattern, &mut names);
                    for name in &names {
                        if *kind == VarDeclKind::Const
                            || matches!(*kind, VarDeclKind::Using | VarDeclKind::AwaitUsing)
                        {
                            // `using` bindings are immutable like `const`
                            // (spec 15.14.2).
                            env.create_immutable_binding(name, true)?;
                        } else {
                            env.create_mutable_binding(name, false)?;
                        }
                    }
                    // spec 14.7.5.6 step 5.e: AddDisposableResource runs
                    // before InitializeReferencedBinding.
                    if matches!(*kind, VarDeclKind::Using | VarDeclKind::AwaitUsing) {
                        let kind = if *kind == VarDeclKind::AwaitUsing {
                            crate::eval::DisposalKind::Async
                        } else {
                            crate::eval::DisposalKind::Sync
                        };
                        let resource =
                            crate::eval::create_disposable_resource(agent, &value, kind)?;
                        env.add_disposable_resource(resource);
                    }
                    // The defaults in the pattern resolve against the
                    // per-iteration environment (a default like `b = a` sees
                    // the already-bound sibling `a`). Sync the context now so
                    // the mid-step destructure sees the new environment.
                    self.activation.lexical_env = env;
                    self.env_stack.push(env);
                    if let Ok(mut context) = agent.running_context_mut() {
                        context.lexical_environment = env;
                    }
                    crate::binding::binding_initialization(
                        agent,
                        pattern,
                        value,
                        Some(&env),
                        self.activation.strict,
                    )?;
                    // The per-iteration environment joins the environment
                    // stack (the compiler counts it as one scope), so every
                    // loop exit — fall-through, continue, break, labeled
                    // break — unwinds it with the same machinery.
                    self.activation.lexical_env = env;
                }
            }
        }
        Ok(())
    }

    /// Pop a per-iteration environment created by a for-in/for-of bind,
    /// disposing its `using` resources (spec 14.7.5.6 / 14.7.6.2: the
    /// iteration environment is disposed at iteration end).
    pub(crate) fn restore_per_iteration(&mut self, agent: &mut Agent) -> Result<(), JsError> {
        // The per-iteration environment lives on the environment stack (the
        // compiler counts it as one scope), so the restore pops it and
        // unwinds back to the pre-iteration environment; each iteration's
        // bind step creates a fresh copy whose outer is the loop base, so
        // closures never chain through previous iterations.
        let env = self.env_stack.pop().ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                "Per-iteration restore without an environment".into(),
            )
        })?;
        let resources = env.drain_disposable_resources();
        for resource in resources.iter().rev() {
            if !resource.method.is_undefined() {
                crate::function::call(agent, &resource.method, resource.value, &[])?;
            }
        }
        self.activation.lexical_env = env.outer().unwrap_or(env);
        Ok(())
    }

    /// The declarative per-iteration env `depth` outers from the current
    /// env (0 = the loop's own): the compiler emits `depth` as the number
    /// of enclosing per-iteration envs, so the walk stays inside the env
    /// chain of declarative per-iteration envs (each fresh per iteration).
    pub(crate) fn per_iteration_env(&self, depth: usize) -> Result<EnvRef, JsError> {
        let mut env = self.activation.lexical_env;
        for _ in 0..depth {
            env = env.outer().ok_or_else(|| {
                JsError::new(
                    ErrorKind::ReferenceError,
                    "No outer environment for a per-iteration binding".into(),
                )
            })?;
        }
        Ok(env)
    }

    /// Record the slot run a compiled depth-0 `LoadContextSlot` may read: keyed
    /// by the env the read resolves FROM, pointing at `resolved`'s own run.
    /// A non-fixed-shape (or non-declarative) resolved env records a null run,
    /// so the compiled read keeps taking the helper.
    pub(crate) fn cache_context_run(&mut self, resolved: &EnvRef) {
        let key = self.body_context_env();
        let run = match &**resolved {
            EnvRecord::Declarative(declarative) => declarative.shared_run(),
            _ => None,
        };
        self.ctx_run = match run {
            Some((cursor, len)) => SlotRun {
                key: Some(key),
                cursor,
                len,
            },
            None => SlotRun {
                key: Some(key),
                cursor: std::ptr::null(),
                len: 0,
            },
        };
    }

    /// As [`Vm::cache_context_run`] for a depth-0 `LoadPerIteration`, keyed by
    /// the live `lexical_env` (the per-iteration env itself).
    pub(crate) fn cache_per_iteration_run(&mut self, resolved: &EnvRef) {
        let key = self.activation.lexical_env;
        let run = match &**resolved {
            EnvRecord::Declarative(declarative) => declarative.shared_run(),
            _ => None,
        };
        self.lex_run = match run {
            Some((cursor, len)) => SlotRun {
                key: Some(key),
                cursor,
                len,
            },
            None => SlotRun {
                key: Some(key),
                cursor: std::ptr::null(),
                len: 0,
            },
        };
    }

    /// The certified body's capture context (Cut 3 continuation): the env
    /// holding the captured bindings. The context-slot steps target it
    /// directly — inside a per-iteration loop the lexical env is the loop's
    /// fresh per-iteration env, which holds only the head names.
    fn body_context_env(&self) -> EnvRef {
        self.activation
            .body_context
            .unwrap_or(self.activation.lexical_env)
    }

    /// The capture context at static context-chain `depth` (Cut 3
    /// continuation, nested context chains): depth 0 = the body's own
    /// capture context; depth ≥ 1 walks out through the enclosing certified
    /// bodies' contexts. Per-iteration environments are skipped — they hold
    /// only the loop-head names, so a capture-free closure created inside a
    /// loop still reaches its enclosing body's context.
    pub(crate) fn context_chain_env(&self, depth: usize) -> Result<EnvRef, JsError> {
        let mut env = self.body_context_env();
        loop {
            if !is_context_transparent(&env) {
                break;
            }
            env = env.outer().ok_or_else(|| {
                JsError::new(
                    ErrorKind::ReferenceError,
                    "No outer environment for a capture-context binding".into(),
                )
            })?;
        }
        for _ in 0..depth {
            loop {
                env = env.outer().ok_or_else(|| {
                    JsError::new(
                        ErrorKind::ReferenceError,
                        "No outer environment for a capture-context binding".into(),
                    )
                })?;
                if !is_context_transparent(&env) {
                    break;
                }
            }
        }
        Ok(env)
    }

    /// Enter `frame`'s `finally` for the deferred `ctl`: the frame is already
    /// off the try stack, and the finally starts at `finally`.
    ///
    /// The pending re-applies the deferred control at the depth the transfer
    /// has already unwound to: the compiled `leave_scopes` pops run before the
    /// control-transfer step, so envs below the try (a loop body block the
    /// `continue` exits) are gone. The finally body itself runs at the
    /// try-entry environment (restored below), and a fresh throw (no
    /// leave_scopes) keeps the try-entry depth — `min` picks the right one.
    pub(crate) fn enter_finally(&mut self, frame: TryFrame, finally: usize, ctl: &Ctl) {
        let handler = frame.handler;
        let depth = self.env_stack.len().min(frame.env_depth);
        let env = self
            .env_stack
            .get(depth.saturating_sub(1))
            .cloned()
            .unwrap_or(self.activation.lexical_env);
        self.pending.push(match ctl {
            Ctl::Normal { after } => PendingControl::Normal {
                after: *after,
                env,
                depth,
                handler,
            },
            Ctl::Break { target } => PendingControl::Break {
                target: *target,
                env,
                depth,
                handler,
            },
            Ctl::Continue { target } => PendingControl::Continue {
                target: *target,
                env,
                depth,
                handler,
            },
            Ctl::Return { value } => PendingControl::Return {
                value: *value,
                env,
                depth,
                handler,
            },
            Ctl::Throw { value } => PendingControl::Throw {
                value: *value,
                env,
                depth,
                handler,
            },
        });
        self.restore_env(frame.saved_env, frame.env_depth);
        self.activation.ip = finally;
    }

    /// The control-transfer machinery: route through pending finallys, then
    /// apply the control.
    pub(crate) fn control_transfer(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        ctl: Ctl,
    ) -> Result<CtlResult, JsError> {
        // An abrupt control transfer while a finally is running replaces the
        // pending control the finally was processing (spec 14.15.4 step 8: a
        // `break`/`continue`/`return`/`throw` inside a finally overrides it) —
        // the pending's environment is the restore target (it unwinds the
        // finally's own block envs), and the finally that held it already
        // consumed its frame. That holds only when the transfer LEAVES the
        // finally: a `break`/`continue` of a loop that lives inside the finally
        // lets the finally's own evaluation continue, so the finally still
        // reaches `FinallyEnd` and still applies the pending. A NORMAL
        // completion (an inner try's Exit inside the finally) never leaves it.
        //
        // Replacing the pending then falls through instead of applying the
        // control directly: the transfer may also leave finallys that are still
        // on the stack — inside the aborted finally (an inner try the transfer
        // jumps out of) or outside it (an enclosing try) — and each must run
        // first, which is the loop below.
        let aborts_pending = self.pending.last().is_some_and(|pending| {
            let handler = pending_handler(pending);
            match &ctl {
                Ctl::Normal { .. } => false,
                Ctl::Break { target } | Ctl::Continue { target } => {
                    !step_inside_finally(body, handler, *target)
                }
                Ctl::Return { .. } | Ctl::Throw { .. } => true,
            }
        });
        if aborts_pending {
            let pending = self.pending.pop().expect("checked by `aborts_pending`");
            let (env, depth) = pending_env_depth(&pending);
            self.restore_env(env, depth);
        }
        loop {
            let decision = self.find_finally_frame(body, &ctl);
            match decision {
                Some((index, Some(finally))) => {
                    let frame = self.try_stack.remove(index);
                    self.enter_finally(frame, finally, &ctl);
                    return Ok(CtlResult::Continue);
                }
                Some((index, None)) => {
                    self.try_stack.remove(index);
                }
                None => {
                    // A return (or throw re-applied after a finally) leaving
                    // the body closes the active for-of iterators, inner
                    // first; a throwing `return` replaces the completion
                    // (spec 7.4.6).
                    if let Ctl::Return { .. } = ctl {
                        self.close_for_of_return(agent)?;
                        // The for-in enumerations belong to this activation
                        // too; the caller's saved control state is restored
                        // around the call, so dropping them here is enough.
                        self.for_in_stack.clear();
                    } else if let Ctl::Throw { .. } = ctl {
                        self.close_for_of_throw(agent);
                        self.for_in_stack.clear();
                    } else if let Ctl::Break { target } | Ctl::Continue { target } = ctl {
                        // A break/continue whose target lies before a
                        // for-of loop's end exits it — close the iterator
                        // (the compiled ForOfClose was skipped).
                        self.close_for_of_upto(agent, target)?;
                        self.close_for_in_upto(target);
                    }
                    return Ok(match ctl {
                        Ctl::Normal { after } => {
                            self.activation.ip = after;
                            CtlResult::Continue
                        }
                        Ctl::Break { target } => {
                            self.activation.ip = target;
                            CtlResult::Continue
                        }
                        Ctl::Continue { target } => {
                            self.activation.ip = target;
                            CtlResult::Continue
                        }
                        Ctl::Return { value } => {
                            CtlResult::Done(VmOutcome::Completed(Completion::Return(value)))
                        }
                        Ctl::Throw { value } => {
                            CtlResult::Done(VmOutcome::Completed(Completion::Throw(value)))
                        }
                    });
                }
            }
        }
    }

    /// The innermost try frame the control leaves, with its finally target
    /// (or `None` when the frame has no finally).
    pub(crate) fn find_finally_frame(
        &self,
        body: &CompiledBody,
        ctl: &Ctl,
    ) -> Option<(usize, Option<usize>)> {
        for (i, frame) in self.try_stack.iter().enumerate().rev() {
            let handler = body.handlers.get(frame.handler)?;
            let covered_end = handler.catch.map(|c| c.end).unwrap_or(handler.try_end);
            // The ip is the *next* step to run (advanced at loop top), so a
            // try region's own `Exit` step runs with ip == try_end + 1; that
            // frame must still be found so its finally runs on the normal
            // path (GeneratorPrototype/throw/try-finally*).
            if self.activation.ip < handler.start || self.activation.ip > covered_end + 1 {
                continue;
            }
            let leaves = match ctl {
                Ctl::Normal { after } => !(handler.start <= *after && *after < covered_end),
                Ctl::Break { target } | Ctl::Continue { target } => {
                    !(handler.start <= *target && *target < covered_end)
                }
                Ctl::Return { .. } | Ctl::Throw { .. } => true,
            };
            if !leaves {
                continue;
            }
            return Some((i, handler.finally));
        }
        None
    }

    /// The throw machinery: dispatch to a catch or route through finallys.
    pub(crate) fn throw_machinery(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        value: Value,
    ) -> Result<CtlResult, JsError> {
        // The escaping path below closes an open for-of iterator (user code,
        // which allocates) before returning the thrown value in the completion;
        // root it for the whole machinery so the close cannot sweep it.
        let mut roots = crux::heap::RootScope::new();
        roots.root_value(value);
        loop {
            let decision = {
                let mut found: Option<(usize, ThrowAction)> = None;
                for (i, frame) in self.try_stack.iter().enumerate().rev() {
                    let Some(handler) = body.handlers.get(frame.handler) else {
                        continue;
                    };
                    // The frame covers the try region and its catch body (a
                    // throw from the catch must still run the finally); only a
                    // throw inside the try region itself dispatches to the
                    // catch. The `+1` mirrors find_finally_frame: the Exit
                    // step's ip is covered_end + 1.
                    let covered_end = handler.catch.map(|c| c.end).unwrap_or(handler.try_end);
                    if self.activation.ip < handler.start || self.activation.ip > covered_end + 1 {
                        continue;
                    }
                    let in_try = self.activation.ip < handler.try_end;
                    found = Some((
                        i,
                        if in_try && handler.catch.is_some() {
                            ThrowAction::Catch
                        } else if handler.finally.is_some() {
                            ThrowAction::Finally
                        } else {
                            ThrowAction::Pop
                        },
                    ));
                    break;
                }
                found
            };
            match decision {
                Some((index, ThrowAction::Catch)) => {
                    // A throw whose catch lies outside the finally holding a
                    // pending control escapes that finally: the throw
                    // replaces the pending (spec 14.15.4 step 8), restoring
                    // to the try-entry environment. A catch INSIDE the
                    // finally leaves the pending for FinallyEnd — the
                    // catching frame's own try region starts within the
                    // pending's finally range.
                    if let Some(pending) = self.pending.pop() {
                        let handler = pending_handler(&pending);
                        let inside = body
                            .handlers
                            .get(self.try_stack[index].handler)
                            .is_some_and(|frame| step_inside_finally(body, handler, frame.start));
                        if inside {
                            self.pending.push(pending);
                        } else {
                            let (env, depth) = pending_env_depth(&pending);
                            self.restore_env(env, depth);
                        }
                    }
                    let handler_index = self.try_stack[index].handler;
                    let has_finally = body
                        .handlers
                        .get(handler_index)
                        .is_some_and(|h| h.finally.is_some());
                    let saved_env = self.try_stack[index].saved_env;
                    let env_depth = self.try_stack[index].env_depth;
                    let saved_strict = self.try_stack[index].saved_strict;
                    if !has_finally {
                        // Keep the frame when a finally is pending: the catch's
                        // `Exit` routes through it (spec 14.15.4 step 5: the
                        // finally runs even after a caught error).
                        self.try_stack.remove(index);
                    }
                    // Leave the try block's envs on the stack: `CatchBind`
                    // disposes their `using` resources (folding into the
                    // thrown value) before restoring the saved environment.
                    self.ensure_cold().pending_catch_disposal = Some((saved_env, env_depth));
                    self.thrown = Some(value);
                    self.activation.strict = saved_strict;
                    let catch_start = body
                        .handlers
                        .get(handler_index)
                        .and_then(|h| h.catch)
                        .map(|c| c.start)
                        .unwrap_or(self.activation.ip);
                    // A throw whose catch resumes outside a for-of loop exits
                    // it: close the iterator (spec 14.7.5.6 — the throw
                    // propagates through IteratorClose before the catch runs).
                    self.close_for_of_upto(agent, catch_start)?;
                    self.close_for_in_upto(catch_start);
                    self.activation.ip = catch_start;
                    return Ok(CtlResult::Continue);
                }
                Some((index, ThrowAction::Finally)) => {
                    let handler = self.try_stack[index].handler;
                    let frame = self.try_stack.remove(index);
                    // Restore to the try-entry environment (the state when
                    // the finally started) so the finally's block envs unwind
                    // with the pending throw.
                    let env = frame.saved_env;
                    let depth = frame.env_depth;
                    self.pending.push(PendingControl::Throw {
                        value,
                        env,
                        depth,
                        handler,
                    });
                    self.restore_env(frame.saved_env, frame.env_depth);
                    self.activation.strict = frame.saved_strict;
                    let finally = body
                        .handlers
                        .get(frame.handler)
                        .and_then(|h| h.finally)
                        .unwrap_or(self.activation.ip);
                    self.activation.ip = finally;
                    return Ok(CtlResult::Continue);
                }
                Some((index, ThrowAction::Pop)) => {
                    self.try_stack.remove(index);
                }
                None => {
                    // A throw escaping a finally discards its pending control
                    // (the finally never reaches FinallyEnd).
                    if let Some(pending) = self.pending.pop() {
                        let (env, depth) = pending_env_depth(&pending);
                        self.restore_env(env, depth);
                    }
                    // A generic `next()` error escapes with the iterator open
                    // (spec 14.7.6.2 uses `?` on the next call — the
                    // interpreter's run_inner Err arm skips the close the
                    // same way; the JIT's pending-error dispatch routes such
                    // errors through here).
                    if !self.for_of_stepping {
                        self.close_for_of_throw(agent);
                    }
                    // spec 9.4.3: the throw escapes the body, so dispose the
                    // active scopes' `using` resources (innermost first),
                    // folding a throwing disposal into it (a second throw nests
                    // a SuppressedError). This is the thrown-value twin of
                    // `route_step_error`'s drain for an escaping engine error.
                    let mut resources = Vec::new();
                    self.env_stack.drain_disposables(&mut resources);
                    if !resources.is_empty()
                        && let Some(outcome) = self.start_scope_disposal(
                            agent,
                            body,
                            resources,
                            Completion::Throw(value),
                            DisposalResume::ApplyCompletion,
                        )?
                    {
                        return Ok(CtlResult::Done(outcome));
                    }
                    return Ok(CtlResult::Done(VmOutcome::Completed(Completion::Throw(
                        value,
                    ))));
                }
            }
        }
    }

    /// Convert an engine error into a thrown value and route it through the
    /// body's handler table. `yield*` protocol errors (GetIterator, inner
    /// `next`/`throw`/`return` errors) are catchable by the generator body
    /// (spec 15.5.5 uses `?` on every step).
    pub(crate) fn throw_js_error(
        &mut self,
        agent: &mut Agent,
        body: &CompiledBody,
        error: JsError,
    ) -> Result<CtlResult, JsError> {
        let thrown = crate::promise::error_value(agent, &error);
        self.throw_machinery(agent, body, thrown)
    }
}

#[derive(Debug, Clone, Copy)]
enum ThrowAction {
    Catch,
    Finally,
    Pop,
}

// ---------------------------------------------------------------------------
// Free helpers
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Free helpers
// ---------------------------------------------------------------------------

pub(crate) fn is_nullish(value: &Value) -> bool {
    matches!(value.kind(), ValueKind::Undefined | ValueKind::Null)
}

/// `ToBoolean` with a boolean operand answered inline. A comparison's result is
/// already a Boolean, so the conditional jumps — the common case — skip the
/// out-of-line `crux::convert::to_boolean`.
#[inline]
pub(crate) fn truthy(value: &Value) -> bool {
    match value.kind() {
        ValueKind::Boolean(b) => b,
        _ => crux::convert::to_boolean(value),
    }
}

/// The number-number immediate-RHS inline shared by `Step::BinaryImm` and
/// `LeafOp::BinImm` (which mirrors it): the arithmetic shapes plus the bitwise
/// ones. `apply_binary` has the same number fast path, but reaching it costs a
/// call chain per evaluation — `i & MASK` in an index loop paid ~120 Ir for what
/// is two ToInt32 conversions and an `and`.
///
/// `#[inline(always)]` because the caller's fallback is `apply_binary`'s call
/// chain: an outlined copy would hand every non-inlined op (a relational, a
/// BigInt operand) the `Option` round-trip it exists to avoid. Only two sites
/// inline it, so the code growth is bounded.
#[inline(always)]
pub(crate) fn imm_binary_inline(op: BinaryOp, left: f64, imm: f64) -> Option<Value> {
    let to_int32 = crux::convert::to_int32;
    let to_uint32 = |value: f64| crux::convert::to_int32(value) as u32;
    Some(match op {
        BinaryOp::Add => Value::Number(left + imm),
        BinaryOp::Sub => Value::Number(left - imm),
        BinaryOp::Mul => Value::Number(left * imm),
        BinaryOp::Div => Value::Number(left / imm),
        BinaryOp::Rem => Value::Number(left % imm),
        BinaryOp::Exp => Value::Number(crate::expr::number_exponentiate(left, imm)),
        // Two Numbers: `Abstract Relational Comparison` is the plain f64
        // comparison (NaN included — every relational is false).
        BinaryOp::LessThan => Value::Boolean(left < imm),
        BinaryOp::LessEqual => Value::Boolean(left <= imm),
        BinaryOp::GreaterThan => Value::Boolean(left > imm),
        BinaryOp::GreaterEqual => Value::Boolean(left >= imm),
        BinaryOp::BitAnd => Value::Number((to_int32(left) & to_int32(imm)) as f64),
        BinaryOp::BitOr => Value::Number((to_int32(left) | to_int32(imm)) as f64),
        BinaryOp::BitXor => Value::Number((to_int32(left) ^ to_int32(imm)) as f64),
        BinaryOp::LeftShift => Value::Number((to_int32(left) << (to_uint32(imm) & 0x1F)) as f64),
        BinaryOp::RightShift => Value::Number((to_int32(left) >> (to_uint32(imm) & 0x1F)) as f64),
        BinaryOp::UnsignedRightShift => {
            Value::Number((to_uint32(left) >> (to_uint32(imm) & 0x1F)) as f64)
        }
        _ => return None,
    })
}

/// `left op imm` for the register lane's immediate ops: the number-number
/// inline (the arithmetic, the numeric relationals, and the bitwise forms),
/// falling back to the general evaluator — the `Step::BinaryImm` inline, shared
/// so the two lanes cannot drift (`fib`'s `n < 2` is a register `BinImmLocal`,
/// and a relational the inline does not answer pays an out-of-line call on
/// every evaluation).
#[inline(always)]
fn reg_bin_imm(agent: &mut Agent, op: BinaryOp, left: &Value, imm: f64) -> Result<Value, JsError> {
    if let Some(num) = left.as_number()
        && let Some(value) = imm_binary_inline(op, num, imm)
    {
        return Ok(value);
    }
    crate::expr::apply_binary(agent, op, left, &Value::Number(imm))
}

/// Split an array/object element into its target and optional default
/// initializer (`[x = init]` / `{x = init}` become an `Assign` node).
pub(crate) fn unwrap_default(expr: &Expr) -> (&Expr, Option<&Expr>) {
    match &expr.kind {
        ExprKind::Assign {
            op: AssignOp::Assign,
            target,
            value: initializer,
        } => (target.as_ref(), Some(initializer.as_ref())),
        _ => (expr, None),
    }
}

/// The member target of a destructuring element, looking through parentheses
/// (`(o.x)` and `(o[k])` are the same target). The reference must be
/// pre-evaluated for a member target (spec 13.15.5.5 note), so the parens
/// cannot hide it.
pub(crate) fn destructure_member_target(expr: &Expr) -> Option<&syntax::ast::MemberExpr> {
    match &expr.kind {
        ExprKind::Member(member) => Some(member),
        ExprKind::Paren(inner) => destructure_member_target(inner),
        _ => None,
    }
}

/// Whether a binding pattern or a declaration initializer contains a
/// suspension point: a default initializer, computed key, or nested pattern
/// with `yield`/`await`. Such declarations must be compiled to steps (the
/// runtime `binding_initialization` evaluates defaults through the
/// synchronous tree-walker, which cannot suspend).
fn binding_pattern_contains_suspension_any(pattern: &BindingPattern, init: Option<&Expr>) -> bool {
    init.is_some_and(expr_contains_suspension)
        || match pattern {
            BindingPattern::Ident(_) => false,
            BindingPattern::Object(props) => props.iter().any(|prop| match prop {
                syntax::ast::ObjectBindingProperty::Property { key, element, .. } => {
                    pattern_element_contains_suspension(element)
                        || matches!(key, PropertyName::Computed(e) if expr_contains_suspension(e))
                }
                syntax::ast::ObjectBindingProperty::Rest(element) => {
                    pattern_element_contains_suspension(element)
                }
            }),
            BindingPattern::Array(elements) => elements.iter().any(|element| match element {
                ArrayBindingElement::Hole => false,
                ArrayBindingElement::Element(e) | ArrayBindingElement::Rest(e) => {
                    pattern_element_contains_suspension(e)
                }
            }),
        }
}

/// Whether a binding element (pattern + optional default) contains a
/// suspension point, either in the default initializer or in a nested
/// pattern's defaults/computed keys.
pub(crate) fn pattern_element_contains_suspension(element: &BindingElement) -> bool {
    binding_pattern_contains_suspension_any(&element.pattern, element.init.as_ref())
}

pub(crate) fn nullish_error(what: &str) -> JsError {
    JsError::new(ErrorKind::TypeError, what.into())
}

/// Whether a value is a template piece the join can spell directly — the
/// primitive whose `ToString` runs no user code. A [`Step::TemplateSub`]
/// fence passes exactly these through.
fn template_piece(value: &Value) -> bool {
    matches!(
        value.kind(),
        ValueKind::String(_)
            | ValueKind::Number(_)
            | ValueKind::Boolean(_)
            | ValueKind::Null
            | ValueKind::Undefined
    )
}

/// A template substitution's `ToString`, the fence `Step::TemplateSub` runs
/// (spec 13.2.8.6). It must run here — before the next substitution's
/// expression — so a coercion's side effect (or a Symbol's `TypeError`)
/// cannot be reordered. A primitive whose `ToString` is side-effect free is
/// passed through: [`template_join`] spells it into the result buffer, so
/// `\`abc${i}def\`` needs no intermediate string at all.
pub(crate) fn template_sub(agent: &mut Agent, value: &Value) -> Result<Value, JsError> {
    if template_piece(value) {
        return Ok(*value);
    }
    Ok(Value::String(Handle::new(crate::context::to_string(
        agent, value,
    )?)))
}

/// The fused assembly of a whole template literal (`Step::TemplateJoin`, spec
/// 13.2.8.6): `quasis[0] values[0] quasis[1] ... values[n-1] quasis[n]` into
/// ONE string, sized exactly and allocated once. The per-piece concat chain it
/// replaces boxed one node per quasi and per substitution (a 3-substitution
/// template: ten arena boxes) and re-copied the accumulator.
pub(crate) fn template_join(
    agent: &mut Agent,
    quasis: &[JsString],
    values: &[Value],
) -> Result<Value, JsError> {
    debug_assert_eq!(quasis.len(), values.len() + 1);
    // A substitution the fence left alone (the LAST one needs none: the join
    // follows it immediately) may still be an arbitrary value, and a join
    // measures every piece before it writes them — so convert such a value
    // ONCE here, or its `ToString` would run twice.
    let owned: Vec<Value>;
    let values = if values.iter().all(template_piece) {
        values
    } else {
        let mut coerced = Vec::with_capacity(values.len());
        for value in values {
            coerced.push(template_sub(agent, value)?);
        }
        owned = coerced;
        &owned[..]
    };
    let mut total = 0usize;
    for quasi in quasis {
        total = total.saturating_add(quasi.len());
    }
    for value in values {
        with_piece_units(agent, value, &mut |units| {
            total = total.saturating_add(units.len());
        })?;
    }
    if total > crux::string::MAX_STRING_LENGTH {
        return Err(crux::string::invalid_string_length());
    }
    if total <= crux::string::SMALL_STRING_CAP {
        let mut buf = [0u16; crux::string::SMALL_STRING_CAP];
        let mut at = 0usize;
        for (index, quasi) in quasis.iter().enumerate() {
            let units = quasi.as_slice();
            buf[at..at + units.len()].copy_from_slice(units);
            at += units.len();
            if let Some(value) = values.get(index) {
                with_piece_units(agent, value, &mut |piece| {
                    buf[at..at + piece.len()].copy_from_slice(piece);
                    at += piece.len();
                })?;
            }
        }
        return Ok(Value::String(Handle::new(JsString::from_utf16(
            &buf[..total],
        ))));
    }
    let mut units: Vec<u16> = Vec::new();
    units
        .try_reserve_exact(total)
        .map_err(|_| crux::string::invalid_string_length())?;
    for (index, quasi) in quasis.iter().enumerate() {
        units.extend_from_slice(quasi.as_slice());
        if let Some(value) = values.get(index) {
            with_piece_units(agent, value, &mut |piece| units.extend_from_slice(piece))?;
        }
    }
    Ok(Value::String(Handle::new(JsString::Flat(units.into()))))
}

/// One template piece's code units. The join normalizes its values first
/// (see `template_join`), so every value here is a [`template_piece`]; the
/// general conversion remains as the defensive arm.
fn with_piece_units(
    agent: &mut Agent,
    value: &Value,
    emit: &mut impl FnMut(&[u16]),
) -> Result<(), JsError> {
    let mut buf = [0u16; crux::number::SPELLING_CAP];
    match value.kind() {
        ValueKind::String(text) => emit(text.as_slice()),
        ValueKind::Number(number) => match crux::number::units_into(number, &mut buf) {
            Some(len) => emit(&buf[..len]),
            None => emit(crux::number::to_string(number).as_slice()),
        },
        ValueKind::Boolean(true) => emit(&[b't' as u16, b'r' as u16, b'u' as u16, b'e' as u16]),
        ValueKind::Boolean(false) => emit(&[
            b'f' as u16,
            b'a' as u16,
            b'l' as u16,
            b's' as u16,
            b'e' as u16,
        ]),
        ValueKind::Null => emit(&[b'n' as u16, b'u' as u16, b'l' as u16, b'l' as u16]),
        ValueKind::Undefined => emit(&[
            b'u' as u16,
            b'n' as u16,
            b'd' as u16,
            b'e' as u16,
            b'f' as u16,
            b'i' as u16,
            b'n' as u16,
            b'e' as u16,
            b'd' as u16,
        ]),
        _ => emit(crate::context::to_string(agent, value)?.as_slice()),
    }
    Ok(())
}

pub(crate) fn error_message_value(error: &JsError) -> Value {
    Value::String(Handle::new(JsString::from_utf8(&error.message)))
}

/// The TDZ access error shared by the register operand loads: cold, so its
/// `String` construction stays out of the hot operand paths.
#[cold]
fn uninitialized_binding_error() -> JsError {
    JsError::new(
        ErrorKind::ReferenceError,
        "Cannot access a binding before initialization".into(),
    )
}

/// The `++`/`--` result pair: (numeric old, new) — the postfix update
/// returns the ToNumeric-converted old value (spec 13.4.4 step 5), the
/// prefix the new value.
pub(crate) fn update_value(
    _agent: &mut Agent,
    op: &UpdateOp,
    old: &Value,
) -> Result<(Value, Value), JsError> {
    let old_numeric = crux::convert::to_numeric(old)?;
    let new = match old_numeric.kind() {
        ValueKind::Number(n) => {
            let delta = if matches!(op, UpdateOp::Increment) {
                1.0
            } else {
                -1.0
            };
            Value::Number(n + delta)
        }
        ValueKind::BigInt(b) => {
            let one = crux::BigInt::from(1i64);
            let delta = if matches!(op, UpdateOp::Increment) {
                one
            } else {
                crux::bigint::unary_minus(&one)
            };
            Value::BigInt(Handle::new(crux::bigint::add(&b, &delta)))
        }
        _ => unreachable!(),
    };
    Ok((old_numeric, new))
}

/// The string atom of a member-store key when the L1a store cell can serve
/// it: a named property or a computed key already converted to a string atom
/// (symbol keys have no atom and never take the warm store).
pub(crate) fn name_atom(key: &PropertyKeyName) -> Option<crux::AtomId> {
    match key {
        PropertyKeyName::Name(id) => Some(*id),
        PropertyKeyName::Key(PropertyKey::String(id)) => Some(*id),
        PropertyKeyName::Key(_) => None,
    }
}

pub(crate) fn member_reference(
    object: &Value,
    key: &PropertyKeyName,
    strict: bool,
) -> crate::context::Reference {
    let name = match key {
        // `Name` already holds the interned atom: the canonical
        // `PropertyKey::String(id)` form. Round-tripping through
        // `crux::lookup` + re-intern would clone the string and re-hash it
        // on every member write for no change (interning is injective).
        PropertyKeyName::Name(id) => PropertyKey::String(*id),
        PropertyKeyName::Key(key) => key.clone(),
    };
    crate::context::Reference {
        base: crate::context::ReferenceBase::Value(*object),
        name,
        strict,
        this_value: None,
        private_name: None,
    }
}

fn super_reference(
    base: &Value,
    key: &PropertyKeyName,
    strict: bool,
    this: &Value,
) -> crate::context::Reference {
    let name = match key {
        PropertyKeyName::Name(id) => PropertyKey::String(*id),
        PropertyKeyName::Key(key) => key.clone(),
    };
    crate::context::Reference {
        base: crate::context::ReferenceBase::Value(*base),
        name,
        strict,
        this_value: Some(*this),
        private_name: None,
    }
}

pub(crate) fn is_eval_function(agent: &Agent, value: &Value) -> Result<bool, JsError> {
    // `%eval%` is a builtin function; a non-function value or a compiled
    // EcmaScript callee can never be it, so the intrinsics lookup (a HashMap
    // hit per call) is skipped for the hot path. Only agent-dependent
    // builtins reach the lookup.
    match value.kind() {
        ValueKind::Function(function)
            if matches!(function.kind, crux::function::FunctionKind::EcmaScript) =>
        {
            return Ok(false);
        }
        ValueKind::Function(_) => {}
        _ => return Ok(false),
    }
    let realm = agent.current_realm()?;
    Ok(realm.intrinsics.get("%eval%").as_ref() == Some(value))
}

pub(crate) fn array_set(array: &Value, key: &str, value: Value) -> Result<(), JsError> {
    let ValueKind::Object(obj) = array.kind() else {
        return Err(JsError::new(ErrorKind::TypeError, "not an object".into()));
    };
    obj.create_data_property(&JsString::from_utf8(key), value)?;
    Ok(())
}

/// Object literal `Init` property definition (spec 13.2.5.5 step 4): the
/// `__proto__` prototype-setter special case plus name inference.
///
/// Cut 72: whether a whole literal can take the `ObjectFast` batch path —
/// every property is an `Init` with a static, non-`__proto__`, unique key
/// and a value that needs no SetFunctionName. Returns the keys in source
/// order. The first `INLINE_FIELDS` keys are adopted vector-free; longer
/// literals' remaining keys fall to the per-key define inside the executor
/// (the 5th define materializes the vector — the same end-state as the
/// sequential path).
pub(crate) fn fast_object_names(literal: &ObjectLiteral) -> Option<Box<[crux::AtomId]>> {
    let mut names: Vec<crux::AtomId> = Vec::with_capacity(literal.props.len());
    for property in &literal.props {
        let ObjectProperty::Init { key, value, .. } = property else {
            return None;
        };
        if crate::function::is_anonymous_function_definition(value) {
            return None;
        }
        let id = match key {
            PropertyName::Ident(id) => {
                if *id == crux::proto_atom() {
                    return None;
                }
                *id
            }
            PropertyName::Str(atom) => {
                if *atom == crux::proto_atom() {
                    return None;
                }
                *atom
            }
            PropertyName::Number(n) => {
                // The canonical decimal text (the same text the step path's
                // ObjectInitName interns — `{1: ..}` and `{"1": ..}` collide
                // on one atom, so the duplicate check below sees them).
                let text = crux::convert::to_string(&Value::Number(*n)).ok()?;
                crux::intern(text.as_slice())
            }
            PropertyName::Computed(_) => return None,
        };
        if names.contains(&id) {
            // A duplicate key is an in-place update, not a fresh define.
            return None;
        }
        names.push(id);
    }
    if names.is_empty() {
        return None;
    }
    Some(names.into_boxed_slice())
}

/// Cut 72 (the shared fused create): `Step::ObjectFast`'s whole-literal
/// batch — a fresh ordinary object on the realm's `Object.prototype`, its
/// shape forked through the cached child chain for the first `INLINE_FIELDS`
/// names (all default data attrs), those fields adopted vector-free in one
/// map set, and any longer literal's remaining keys defined per-key (the
/// define materializes the vector and appends — the same end-state the
/// sequential path produces). `values[i]` is the value of `names[i]` in
/// source order. Shared by the interpreter's `Step::ObjectFast` handler and
/// the JIT's `object_fast` helper so the two engines cannot drift.
pub(crate) fn object_fast_create(
    agent: &mut Agent,
    names: &[crux::AtomId],
    values: &[Value],
) -> Result<Value, JsError> {
    debug_assert_eq!(names.len(), values.len());
    let proto = agent
        .current_realm()?
        .intrinsics
        .object_prototype()
        .and_then(|value| crate::context::as_object(&value));
    let object = crux::object::JsObject::ordinary_object_create(proto);
    // `object` is a Rust local across the shape fork and the field adopts
    // below, both of which allocate (`get_or_create_child` even allocates a
    // Map box). Under precise roots a `--gc-stress` collection there sweeps
    // it, and every later store then writes into a recycled slot — the
    // `rows.push({...})` object that surfaced as an `ArraySlots -> JsObject`
    // audit miss. The `values` slice may also be a native buffer the precise
    // roots do not cover.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(object);
    for value in values {
        roots.root_value(*value);
    }
    // Resolve the vector-free head shape from the object's (empty) map —
    // the cached child chain shared by every literal with the same key
    // prefix — then adopt. The base map is the canonical empty map for the
    // prototype, so its whole-literal composite cache (G3) serves every
    // `Step::ObjectFast` with this key list from one lookup instead of one
    // `get_or_create_child` per key.
    let head = names.len().min(crux::object::INLINE_FIELDS);
    let mut base = object
        .map
        .get()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "fresh object without a map".into()))?;
    // The composite cache covers the whole vector-free head only: a literal
    // longer than `INLINE_FIELDS` sends its tail keys through the property
    // vector, which the cached shape does not describe.
    let shape = match base.composite_child(names) {
        Some(shape) if head == names.len() => shape,
        _ => {
            let attrs = crux::MapAttrs::new(true, true, true);
            let mut shape = base;
            for name in names.iter().take(head) {
                shape = shape
                    .get_or_create_child(crux::PropertyKey::String(*name), attrs)
                    .ok_or_else(|| {
                        JsError::new(ErrorKind::TypeError, "cannot fork the literal shape".into())
                    })?;
            }
            if head == names.len() {
                base.set_composite_child(names, shape);
            }
            shape
        }
    };
    if object.adopt_vector_free_fields(shape, &values[..head]) {
        for (name, value) in names[head..].iter().zip(values[head..].iter()) {
            object.create_data_property_key(&crux::PropertyKey::String(*name), *value)?;
        }
    } else {
        // Defensive fallback (the fresh-object guards hold, so this is
        // unreachable): define sequentially — the same result, one key at
        // a time.
        for (name, value) in names.iter().zip(values.iter()) {
            object.create_data_property_key(&crux::PropertyKey::String(*name), *value)?;
        }
    }
    Ok(Value::Object(object))
}

/// The fused whole-literal array create (`Step::ArrayFast`'s shared core): a
/// fresh dense Array on the realm's `Array.prototype`, then `values` appended
/// as its dense elements at indices `0..n` in one bulk extend. The literal
/// carries no holes and no spread, so the final length is exactly
/// `values.len()` and the array is unobservable until it escapes. Shared by
/// the interpreter's `ArrayFast` handler and the JIT's `array_fast` helper so
/// the two engines cannot drift.
pub(crate) fn array_fast_create(agent: &mut Agent, values: &[Value]) -> Result<Value, JsError> {
    let array = crate::builtins::array::array_create(agent, 0.0)?;
    // Same rule as `object_fast_create`: the fresh array must stay rooted
    // across the extend (and any allocation it grows into), or a
    // `--gc-stress` collection recycles it before the literal escapes.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(array);
    for value in values {
        roots.root_value(*value);
    }
    array.array_extend_dense(values)?;
    Ok(Value::Object(array))
}

pub(crate) fn object_init(
    object: &Value,
    key: &PropertyName,
    value: Value,
    set_name: bool,
    shorthand: bool,
) -> Result<(), JsError> {
    let ValueKind::Object(obj) = object.kind() else {
        return Err(JsError::new(ErrorKind::TypeError, "not an object".into()));
    };
    // The object and the property value are Rust locals here; the slow key path
    // and SetFunctionName both allocate before the store.
    let mut roots = crux::heap::RootScope::new();
    roots.root(object);
    roots.root_value(value);
    let name = match key {
        PropertyName::Ident(id) => {
            // Fast path: a plain data property (not the `__proto__`
            // prototype setter, no anonymous-function name) defines directly
            // through the already-interned atom — the slow path materializes
            // a JsString, a Rust String (for the `__proto__` check), and a
            // re-intern of the same text per property.
            if !shorthand && !set_name && *id != crux::proto_atom() {
                return obj
                    .create_data_property_key(&PropertyKey::String(*id), value)
                    .map(|_| ());
            }
            crux::lookup(*id)
        }
        PropertyName::Str(atom) => crux::lookup(*atom),
        PropertyName::Number(n) => crux::convert::to_string(&Value::Number(*n))?,
        PropertyName::Computed(_) => {
            unreachable!("computed keys use the ObjectInitComputed step")
        }
    };
    // B.3.1/13.2.5.5: a non-computed `__proto__` key is the prototype setter,
    // and a prototype setter gets NO NamedEvaluation (step 5), so its value is
    // not renamed after the key.
    let name_text = name.to_string_lossy();
    let is_proto_setter = !shorthand && name_text == "__proto__";
    if set_name && !is_proto_setter {
        crate::function::set_function_name(&value, &name, None)?;
    }
    if is_proto_setter {
        // B.3.1 step 6: an Object or null value becomes [[Prototype]]; any
        // other value sets neither the prototype nor an own property — the
        // definition is a no-op. A FUNCTION is an Object (`as_object`
        // recovers its object part), which matching only `ValueKind::Object`
        // silently dropped.
        if matches!(value.kind(), ValueKind::Null) {
            if !obj.set_prototype_of(None)? {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "Cannot set prototype of non-extensible object".into(),
                ));
            }
        } else if let Some(proto) = crate::context::as_object(&value)
            && !obj.set_prototype_of(Some(proto))?
        {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Cannot set prototype of non-extensible object".into(),
            ));
        }
    } else {
        obj.create_data_property(&name, value)?;
    }
    Ok(())
}

/// A computed-key `Init` property definition (spec 13.2.5.5 step 4): a
/// computed key is never the `__proto__` prototype setter, and SetFunctionName
/// uses the key's display form (a symbol's bracketed description).
pub(crate) fn object_init_key(
    obj: &crux::object::JsObject,
    key: PropertyKey,
    value: Value,
    set_name: bool,
) -> Result<(), JsError> {
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(value);
    if set_name {
        crate::function::set_function_name(&value, &crate::expr::property_key_display(&key), None)?;
    }
    obj.create_data_property_key(&key, value)?;
    Ok(())
}

/// MethodDefinition evaluation (spec 15.4.3) for the IR object literal steps.
///
/// `env` is the authoritative running environment: the interpreter's `Vm`
/// env (synced into the agent context) and a compiled body's `lexical_env`
/// differ after a block/catch pushed one, and the JIT skips the context
/// sync, so the helper must not read the agent context itself.
pub(crate) fn object_method(
    agent: &mut Agent,
    env: EnvRef,
    object: &Value,
    key: PropertyKey,
    function: &Function,
    strict: bool,
) -> Result<(), JsError> {
    let ValueKind::Object(obj) = object.kind() else {
        return Err(JsError::new(ErrorKind::TypeError, "not an object".into()));
    };
    // The object was popped off the VM stack by the caller and
    // `instantiate_method` allocates before the closure exists; the closure is
    // then a bare local across MakeMethod and the property store.
    let mut roots = crux::heap::RootScope::new();
    roots.root(object);
    let closure = crate::function::instantiate_method(agent, function, env, strict)?;
    roots.root_value(closure);
    crate::function::make_method(agent, &closure, Value::Object(obj))?;
    crate::function::set_function_name(&closure, &crate::expr::property_key_display(&key), None)?;
    obj.create_data_property_key(&key, closure)?;
    Ok(())
}

/// Accessor definition (get/set PropertyDefinition) for the IR steps.
///
/// `env` is the authoritative running environment (see [`object_method`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn object_accessor(
    agent: &mut Agent,
    env: EnvRef,
    object: &Value,
    key: PropertyKey,
    get: bool,
    param: Option<&BindingElement>,
    body: &syntax::ast::Block,
    strict: bool,
    span: crux::Span,
) -> Result<(), JsError> {
    let ValueKind::Object(obj) = object.kind() else {
        return Err(JsError::new(ErrorKind::TypeError, "not an object".into()));
    };
    let params = if let Some(param) = param {
        vec![param.clone()]
    } else {
        Vec::new()
    };
    // The object was popped off the VM stack by the caller and
    // `instantiate_accessor` allocates (and its body compile may collect)
    // before the closure exists, so root it first.
    let mut roots = crux::heap::RootScope::new();
    roots.root(object);
    let closure = crate::function::instantiate_accessor(
        agent,
        params,
        body,
        env,
        strict,
        crate::function::capture_source(agent, span),
    )?;
    // The accessor is a bare local across MakeMethod, the name define, and the
    // descriptor define, each of which allocates.
    roots.root_value(closure);
    crate::function::make_method(agent, &closure, Value::Object(obj))?;
    let prefix = if get { Some("get") } else { Some("set") };
    crate::function::set_function_name(&closure, &crate::expr::property_key_display(&key), prefix)?;
    let descriptor = crux::property::PropertyDescriptor {
        value: None,
        writable: None,
        get: if get { Some(closure) } else { None },
        set: if get { None } else { Some(closure) },
        enumerable: Some(true),
        configurable: Some(true),
    };
    obj.define_property_key(&key, &descriptor)?;
    Ok(())
}

/// TaggedTemplate evaluation (spec 13.3.6.2) for the IR step.
///
/// The tag runs on `vm` — the caller's own Vm — so a certified-leaf tag runs
/// through the call-site lane (`do_call_fast` + the leaf inline) instead of
/// paying a pooled Vm through `crate::function::call` for every substitution
/// list. A non-leaf tag withdraws its activation there, which this handler
/// completes because no driver step follows it (the caller is a step handler
/// or a JIT helper).
pub(crate) fn tagged_template(
    agent: &mut Agent,
    vm: &mut Vm,
    this: Value,
    tag: Value,
    template: &syntax::ast::TemplateLiteral,
    substitutions: Vec<Value>,
) -> Result<Value, JsError> {
    if !is_callable(&tag) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            format!("{} is not a function", crux::value::type_of(&tag)),
        ));
    }
    // GetTemplateObject (spec 12.2.9.3): the same parse node yields the same
    // frozen array across calls, via the shared realm/parse-generation cache.
    let template_object = crate::expr::get_template_object(agent, template)?;
    let depth = vm.stack.len();
    vm.stack.push(this);
    vm.stack.push(tag);
    vm.stack.push(template_object);
    vm.stack.extend_from_slice(&substitutions);
    vm.do_call_fast(agent, substitutions.len() + 1, false)?;
    if vm.has_pending_call() {
        vm.complete_pending_call(agent)?;
    }
    let value = vm.stack.pop().ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "the template tag produced no result".into(),
        )
    })?;
    debug_assert_eq!(vm.stack.len(), depth);
    Ok(value)
}

pub(crate) fn iterator_result_done(agent: &mut Agent, result: &Value) -> Result<bool, JsError> {
    let done = crate::context::get_property(agent, result, &JsString::from_utf8("done"), *result)?;
    Ok(crux::convert::to_boolean(&done))
}

pub(crate) fn iterator_result_value(agent: &mut Agent, result: &Value) -> Result<Value, JsError> {
    crate::context::get_property(agent, result, &JsString::from_utf8("value"), *result)
}

/// GetIterator with the ~async~ hint for an async-generator `yield*` (spec
/// 14.5.5 step 1): `@@asyncIterator` when present, else the sync iterator
/// wrapped as an async-from-sync iterator.
pub(crate) fn get_async_iterator_record(
    agent: &mut Agent,
    value: &Value,
) -> Result<crate::expr::IteratorRecord, JsError> {
    let method = crate::expr::get_method(agent, value, "@@asyncIterator")?;
    if let Some(method) = method {
        let iterator = crate::function::call(agent, &method, *value, &[])?;
        if !matches!(iterator.kind(), ValueKind::Object(_)) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "async iterator must be an object".into(),
            ));
        }
        let next =
            crate::context::get_property(agent, &iterator, &JsString::from_utf8("next"), iterator)?;
        if !crux::value::is_callable(&next) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "async iterator has no callable next".into(),
            ));
        }
        return Ok(crate::expr::IteratorRecord { iterator, next });
    }
    let sync = crate::expr::get_iterator(agent, value)?;
    let object = crate::async_await::async_from_sync_iterator(agent, &sync)?;
    // The wrapper is only a Rust local across the `next` property read.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(object);
    let iterator = Value::Object(object);
    let next =
        crate::context::get_property(agent, &iterator, &JsString::from_utf8("next"), iterator)?;
    Ok(crate::expr::IteratorRecord { iterator, next })
}

/// GetAsyncIterator (spec 27.1.1.2): the async iterator, wrapping sync
/// iterators in an AsyncFromSyncIterator.
pub(crate) fn async_from_sync_or_async(
    agent: &mut Agent,
    value: &Value,
) -> Result<crate::expr::IteratorRecord, JsError> {
    let async_method = crate::expr::get_method(agent, value, "@@asyncIterator")?;
    if let Some(method) = async_method {
        let iterator = crate::function::call(agent, &method, *value, &[])?;
        let next =
            crate::context::get_property(agent, &iterator, &JsString::from_utf8("next"), iterator)?;
        if !is_callable(&next) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Async iterator's next method is not callable".into(),
            ));
        }
        return Ok(crate::expr::IteratorRecord { iterator, next });
    }
    // Wrap the sync iterator.
    let sync = get_iterator(agent, value)?;
    let wrapped = crate::async_await::async_from_sync_iterator(agent, &sync)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(wrapped);
    let next = crate::context::get_property(
        agent,
        &Value::Object(wrapped),
        &JsString::from_utf8("next"),
        Value::Object(wrapped),
    )?;
    Ok(crate::expr::IteratorRecord {
        iterator: Value::Object(wrapped),
        next,
    })
}

/// Rebuild a binding pattern from a destructuring assignment target.
pub(crate) fn pattern_of_target(target: &Expr) -> Result<BindingPattern, JsError> {
    match &target.kind {
        ExprKind::Object(literal) => {
            let mut properties = Vec::new();
            for prop in &literal.props {
                match prop {
                    ObjectProperty::Init { key, value, .. } => {
                        let element = binding_element_of_target(value)?;
                        properties.push(syntax::ast::ObjectBindingProperty::Property {
                            key: key.clone(),
                            element,
                            span: target.span,
                        });
                    }
                    ObjectProperty::Spread(expr) => {
                        let element = pattern_of_target(expr)?;
                        properties.push(syntax::ast::ObjectBindingProperty::Rest(BindingElement {
                            pattern: element,
                            init: None,
                            rest: true,
                            span: target.span,
                        }));
                    }
                    _ => {
                        return Err(JsError::new(
                            ErrorKind::SyntaxError,
                            "Invalid destructuring assignment target".into(),
                        ));
                    }
                }
            }
            Ok(BindingPattern::Object(properties))
        }
        ExprKind::Array(literal) => {
            let mut elements = Vec::new();
            for element in &literal.elements {
                match element {
                    ArrayElement::Hole => elements.push(syntax::ast::ArrayBindingElement::Hole),
                    ArrayElement::Expr(expr) => {
                        elements.push(syntax::ast::ArrayBindingElement::Element(
                            binding_element_of_target(expr)?,
                        ));
                    }
                    ArrayElement::Spread(expr) => {
                        let pattern = pattern_of_target(expr)?;
                        elements.push(syntax::ast::ArrayBindingElement::Rest(BindingElement {
                            pattern,
                            init: None,
                            rest: true,
                            span: target.span,
                        }));
                    }
                }
            }
            Ok(BindingPattern::Array(elements))
        }
        ExprKind::Ident(id) => Ok(BindingPattern::Ident(*id)),
        ExprKind::Paren(inner) => pattern_of_target(inner),
        ExprKind::Member(member) => {
            // Member expressions are valid assignment targets too, but
            // destructuring a member target needs the reference machinery;
            // the tree-walker's binding_initialization with `None` handles
            // them via PutValue. Represent as an identifier-less pattern is
            // not possible; fall back to evaluating the pattern directly.
            let _ = member;
            Err(JsError::new(
                ErrorKind::SyntaxError,
                "Member destructuring assignment targets are not supported in resumable bodies"
                    .into(),
            ))
        }
        _ => Err(JsError::new(
            ErrorKind::SyntaxError,
            "Invalid destructuring assignment target".into(),
        )),
    }
}

/// A destructuring assignment element: an assignment expression `x = 1` is a
/// default initializer (spec 13.15.5: BindingInitialization of `x` with
/// default `1`), anything else is the plain target pattern.
fn binding_element_of_target(expr: &Expr) -> Result<BindingElement, JsError> {
    if let ExprKind::Assign {
        target,
        value,
        op: AssignOp::Assign,
    } = &expr.kind
    {
        Ok(BindingElement {
            pattern: pattern_of_target(target)?,
            init: Some((**value).clone()),
            rest: false,
            span: expr.span,
        })
    } else {
        Ok(BindingElement {
            pattern: pattern_of_target(expr)?,
            init: None,
            rest: false,
            span: expr.span,
        })
    }
}

// ---------------------------------------------------------------------------
// Suspension detection
// ---------------------------------------------------------------------------

/// Whether an expression contains a suspension point (`yield`/`await`) or a
/// construct the VM must linearize. Nested function/class bodies are separate
/// resumable units and never count.
pub fn expr_contains_suspension(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Yield { .. } | ExprKind::Await(_) => true,
        ExprKind::Function(_) | ExprKind::Arrow { .. } => false,
        ExprKind::Class(class) => class_contains_suspension(class),
        ExprKind::Unary { operand, .. } => expr_contains_suspension(operand),
        ExprKind::Update { target, .. } => expr_contains_suspension(target),
        ExprKind::Binary { left, right, .. } => {
            expr_contains_suspension(left) || expr_contains_suspension(right)
        }
        ExprKind::Logical { left, right, .. } => {
            expr_contains_suspension(left) || expr_contains_suspension(right)
        }
        ExprKind::Assign { target, value, .. } => {
            expr_contains_suspension(target) || expr_contains_suspension(value)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            expr_contains_suspension(test)
                || expr_contains_suspension(consequent)
                || expr_contains_suspension(alternate)
        }
        ExprKind::PrivateIn { object, .. } => expr_contains_suspension(object),
        ExprKind::Call(call) => {
            expr_contains_suspension(&call.callee)
                || call.args.iter().any(|a| match a {
                    Argument::Expr(e) => expr_contains_suspension(e),
                    Argument::Spread(e) => expr_contains_suspension(e),
                })
        }
        ExprKind::New(new) => {
            expr_contains_suspension(&new.callee)
                || new.args.iter().any(|a| match a {
                    Argument::Expr(e) => expr_contains_suspension(e),
                    Argument::Spread(e) => expr_contains_suspension(e),
                })
        }
        ExprKind::Member(member) => {
            expr_contains_suspension(&member.object)
                || matches!(&member.property, MemberProperty::Computed(e) if expr_contains_suspension(e))
        }
        ExprKind::TaggedTemplate { tag, quasi } => {
            expr_contains_suspension(tag) || quasi.exprs.iter().any(expr_contains_suspension)
        }
        ExprKind::Template(template) => template.exprs.iter().any(expr_contains_suspension),
        ExprKind::Paren(inner) => expr_contains_suspension(inner),
        ExprKind::Sequence(exprs) => exprs.iter().any(expr_contains_suspension),
        ExprKind::Array(literal) => literal.elements.iter().any(|e| match e {
            ArrayElement::Expr(expr) => expr_contains_suspension(expr),
            ArrayElement::Spread(expr) => expr_contains_suspension(expr),
            ArrayElement::Hole => false,
        }),
        ExprKind::Object(literal) => literal.props.iter().any(object_prop_contains_suspension),
        ExprKind::ImportCall { .. } => true,
        ExprKind::MetaProperty { .. } => true,
        _ => false,
    }
}

/// Whether a class definition's heritage or a computed element name contains a
/// suspension point. Field initializer values run at construction (not class
/// definition) and do not count; element bodies are separate resumable units.
fn class_contains_suspension(class: &Class) -> bool {
    class
        .heritage
        .as_ref()
        .is_some_and(expr_contains_suspension)
        || class
            .elements
            .iter()
            .any(class_element_name_contains_suspension)
}

fn class_element_name_contains_suspension(element: &ClassElement) -> bool {
    let name = match element {
        ClassElement::Method { name, .. }
        | ClassElement::Get { name, .. }
        | ClassElement::Set { name, .. }
        | ClassElement::Field { name, .. } => name,
        ClassElement::StaticBlock(_) => return false,
    };
    matches!(
        name,
        ClassElementName::Property(PropertyName::Computed(expr)) if expr_contains_suspension(expr)
    )
}

/// The computed public name expression of a class element, if any.
pub(crate) fn computed_public_name(element: &ClassElement) -> Option<&Expr> {
    let name = match element {
        ClassElement::Method { name, .. }
        | ClassElement::Get { name, .. }
        | ClassElement::Set { name, .. }
        | ClassElement::Field { name, .. } => name,
        ClassElement::StaticBlock(_) => return None,
    };
    match name {
        ClassElementName::Property(PropertyName::Computed(expr)) => Some(expr),
        _ => None,
    }
}

pub(crate) fn has_computed_public_name(element: &ClassElement) -> bool {
    computed_public_name(element).is_some()
}

fn object_prop_contains_suspension(prop: &ObjectProperty) -> bool {
    match prop {
        ObjectProperty::Init { key, value, .. } => {
            property_name_contains_suspension(key) || expr_contains_suspension(value)
        }
        ObjectProperty::Method { key, .. } => property_name_contains_suspension(key),
        ObjectProperty::Get { key, body, .. } | ObjectProperty::Set { key, body, .. } => {
            property_name_contains_suspension(key)
                || body.stmts.iter().any(stmt_contains_suspension)
        }
        ObjectProperty::Spread(expr) => expr_contains_suspension(expr),
    }
}

fn property_name_contains_suspension(key: &PropertyName) -> bool {
    match key {
        PropertyName::Computed(expr) => expr_contains_suspension(expr),
        _ => false,
    }
}

/// Whether a statement contains a suspension point anywhere in its subtree.
pub fn stmt_contains_suspension(stmt: &Stmt) -> bool {
    match &stmt.kind {
        StmtKind::Block(block) => block.stmts.iter().any(stmt_contains_suspension),
        StmtKind::Expr(expr) | StmtKind::Throw(expr) => expr_contains_suspension(expr),
        StmtKind::Return(Some(expr)) => expr_contains_suspension(expr),
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            expr_contains_suspension(test)
                || stmt_contains_suspension(consequent)
                || alternate.as_deref().is_some_and(stmt_contains_suspension)
        }
        StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
            expr_contains_suspension(test) || stmt_contains_suspension(body)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            init.as_ref().is_some_and(for_init_contains_suspension)
                || test.as_ref().is_some_and(expr_contains_suspension)
                || update.as_ref().is_some_and(expr_contains_suspension)
                || stmt_contains_suspension(body)
        }
        StmtKind::ForIn { left, right, body } => {
            for_binding_contains_suspension(left)
                || expr_contains_suspension(right)
                || stmt_contains_suspension(body)
        }
        StmtKind::ForOf {
            left,
            right,
            body,
            is_await,
        } => {
            *is_await
                || for_binding_contains_suspension(left)
                || expr_contains_suspension(right)
                || stmt_contains_suspension(body)
        }
        StmtKind::Labeled { body, .. } => stmt_contains_suspension(body),
        StmtKind::Switch {
            discriminant,
            cases,
        } => {
            expr_contains_suspension(discriminant)
                || cases.iter().any(|c| {
                    c.test.as_ref().is_some_and(expr_contains_suspension)
                        || c.consequent.iter().any(stmt_contains_suspension)
                })
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            block.stmts.iter().any(stmt_contains_suspension)
                || handler
                    .as_ref()
                    .is_some_and(|h| h.body.stmts.iter().any(stmt_contains_suspension))
                || finalizer
                    .as_ref()
                    .is_some_and(|f| f.stmts.iter().any(stmt_contains_suspension))
        }
        StmtKind::ClassDecl(class) => class_contains_suspension(class),
        StmtKind::VarDecl { decls, .. } => decls
            .iter()
            .any(|d| binding_pattern_contains_suspension_any(&d.pattern, d.init.as_ref())),
        // An `await using` statement always implies an await (even with a
        // null initializer, spec 9.4.4), and its scope's async disposal must
        // suspend: compile it (and any enclosing scope) instead of batching
        // it to the tree walker.
        StmtKind::UsingDecl { is_await: true, .. } => true,
        StmtKind::UsingDecl { decls, .. } => decls
            .iter()
            .any(|d| binding_pattern_contains_suspension_any(&d.pattern, d.init.as_ref())),
        StmtKind::With { object, body } => {
            expr_contains_suspension(object) || stmt_contains_suspension(body)
        }
        _ => false,
    }
}

/// A statement whose control flow never leaves its enclosing statement
/// list (no `break`/`continue`/`return`/`throw`; suspension is checked by
/// the caller). Nested loops/labels/switches keep their transfers inside
/// themselves, and nested function/class declarations are separate
/// execution contexts, so only statements whose bodies can exit the list
/// stop the walk.
pub(crate) fn stmt_has_no_outgoing_transfer(stmt: &Stmt) -> bool {
    match &stmt.kind {
        StmtKind::Break(_) | StmtKind::Continue(_) | StmtKind::Return(_) | StmtKind::Throw(_) => {
            false
        }
        StmtKind::Block(block) => block.stmts.iter().all(stmt_has_no_outgoing_transfer),
        StmtKind::If {
            consequent,
            alternate,
            ..
        } => {
            stmt_has_no_outgoing_transfer(consequent)
                && alternate
                    .as_deref()
                    .is_none_or(stmt_has_no_outgoing_transfer)
        }
        StmtKind::Labeled { body, .. } => stmt_has_no_outgoing_transfer(body),
        StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } => {
            stmt_has_no_outgoing_transfer(body)
        }
        StmtKind::For { body, .. }
        | StmtKind::ForIn { body, .. }
        | StmtKind::ForOf { body, .. } => stmt_has_no_outgoing_transfer(body),
        StmtKind::Switch { cases, .. } => cases
            .iter()
            .all(|case| case.consequent.iter().all(stmt_has_no_outgoing_transfer)),
        // A try/catch/finally redirects transfers through its own machinery
        // and `with` hosts arbitrary nested scopes — neither is a hot
        // straight-line loop body, so keep the wrapper.
        StmtKind::Try { .. } | StmtKind::With { .. } => false,
        // Empty/expression/declaration statements and nested function/class
        // declarations cannot transfer out of the list.
        _ => true,
    }
}

fn for_init_contains_suspension(init: &ForInit) -> bool {
    match init {
        ForInit::Expr(expr) => expr_contains_suspension(expr),
        ForInit::VarDecl { decls, .. } => decls
            .iter()
            .any(|d| d.init.as_ref().is_some_and(expr_contains_suspension)),
    }
}

/// Whether an expression contains a `?.` link anywhere: a short-circuit then
/// propagates through the whole chain, so compiled member/call steps after
/// the link must be guarded (spec 13.4.3).
pub(crate) fn expr_may_short_circuit(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Member(member) => member.optional || expr_may_short_circuit(&member.object),
        ExprKind::Call(call) => call.optional || expr_may_short_circuit(&call.callee),
        // Parentheses terminate an optional chain (spec 13.4.3): a member
        // access or call on a parenthesized value always runs, even when the
        // chain inside the parens short-circuited — `(a?.b).c` reads `.c` of
        // the chain result (throwing on nullish), it does not short-circuit.
        ExprKind::Paren(_) => false,
        ExprKind::New(new) => expr_may_short_circuit(&new.callee),
        ExprKind::TaggedTemplate { tag, .. } => expr_may_short_circuit(tag),
        _ => false,
    }
}

fn for_binding_contains_suspension(binding: &ForBinding) -> bool {
    match binding {
        ForBinding::Expr(expr) => expr_contains_suspension(expr),
        ForBinding::VarDecl { init, .. } => init.as_ref().is_some_and(expr_contains_suspension),
    }
}

#[cfg(test)]
mod frame_stack_tests {
    use super::*;

    fn number(value: f64) -> Value {
        Value::Number(value)
    }

    pub(super) fn scope_info(
        frame_size: usize,
        arity: usize,
        this_slot: Option<usize>,
        tdz_store: Vec<bool>,
    ) -> ScopeInfo {
        ScopeInfo {
            frame_size,
            arity,
            slots: Default::default(),
            tdz_store,
            shadow_slots: Default::default(),
            shadowed_catch_params: Default::default(),
            context_names: Vec::new(),
            context_tdz: Vec::new(),
            context_const: Vec::new(),
            context_param: Vec::new(),
            context_slots: Default::default(),
            context_names_shared: std::cell::Cell::new(None),
            arguments_slot: None,
            arguments_formals: None,
            this_slot,
            captured_this: None,
            captured_arguments: None,
            captured_new_target: None,
            args_alias: false,
            captured_catch_params: Default::default(),
            annex_b: Vec::new(),
            statement_fns: Vec::new(),
        }
    }

    #[test]
    fn push_pop_restores_caller_and_applies_caller_slots_offset() {
        let env = new_declarative_environment(None);
        let mut vm = Vm::new(env, false);
        assert_eq!(vm.current_frame(), None);
        vm.stack = vec![number(1.0), number(2.0), number(3.0), number(4.0)];
        let outer = Frame {
            base: 0,
            len: 4,
            offset: 0,
            args: FrameArgsLoc::None,
            new_target: None,
            derived_this: false,
            legacy: false,
        };
        vm.push_frame(outer);
        assert_eq!(vm.current_frame(), Some(&outer));
        assert_eq!(vm.frame_base(), Some(0));
        assert_eq!(vm.frame_len(), 4);
        vm.frame_set(1, number(9.0));
        assert_eq!(vm.frame_get(1).bits(), number(9.0).bits());
        let overlay = Frame {
            base: 0,
            len: 4,
            offset: 2,
            args: FrameArgsLoc::None,
            new_target: None,
            derived_this: false,
            legacy: false,
        };
        vm.push_frame(overlay);
        assert_eq!(vm.current_frame(), Some(&overlay));
        assert_eq!(vm.frame_get(0).bits(), vm.stack[2].bits());
        assert_eq!(vm.frame_get(1).bits(), vm.stack[3].bits());
        assert_eq!(vm.pop_frame(), Some(overlay));
        assert_eq!(vm.current_frame(), Some(&outer));
        assert_eq!(vm.frame_get(0).bits(), number(1.0).bits());
        assert_eq!(vm.pop_frame(), Some(outer));
        assert_eq!(vm.current_frame(), None);
    }

    #[test]
    fn frame_reads_and_writes_cover_stack_and_legacy_frames() {
        let env = new_declarative_environment(None);
        let mut vm = Vm::new(env, false);
        let scope = scope_info(4, 2, Some(3), vec![false, false, true, false]);
        vm.setup_frame(&scope, &[number(5.0), number(6.0)]);
        vm.frame_set(3, number(7.0));
        assert_eq!(vm.frame_get(0).bits(), number(5.0).bits());
        assert!(vm.frame_get(2).is_uninitialized());
        assert_eq!(vm.frame_get(3).bits(), number(7.0).bits());
        let legacy_values = vm.frame_values();
        assert_eq!(legacy_values[0].bits(), number(5.0).bits());
        assert!(legacy_values[2].is_uninitialized());
        assert_eq!(legacy_values[3].bits(), number(7.0).bits());
        vm.set_frame_values(&[number(8.0), number(9.0), number(10.0), number(11.0)]);
        assert_eq!(vm.frame_get(1).bits(), number(9.0).bits());

        vm.stack = vec![number(10.0), number(11.0), number(12.0), number(13.0)];
        vm.push_frame(Frame {
            base: 0,
            len: 4,
            offset: 0,
            args: FrameArgsLoc::None,
            new_target: None,
            derived_this: false,
            legacy: false,
        });
        let stack_values = vm.frame_values();
        assert_eq!(stack_values.len(), 4);
        assert_eq!(stack_values[2].bits(), number(12.0).bits());
        vm.set_frame_values(&[number(20.0), number(21.0), number(22.0), number(23.0)]);
        assert_eq!(vm.stack[1].bits(), number(21.0).bits());
        assert_eq!(vm.stack[3].bits(), number(23.0).bits());
        vm.pop_frame();

        vm.push_frame(Frame {
            base: 0,
            len: 4,
            offset: 1,
            args: FrameArgsLoc::None,
            new_target: None,
            derived_this: false,
            legacy: false,
        });
        assert_eq!(vm.frame_get(0).bits(), vm.stack[1].bits());
        assert_eq!(vm.frame_values().len(), 3);
        vm.set_frame_values(&[number(30.0), number(31.0), number(32.0)]);
        assert_eq!(vm.stack[0].bits(), number(20.0).bits());
        assert_eq!(vm.stack[1].bits(), number(30.0).bits());
        assert_eq!(vm.stack[3].bits(), number(32.0).bits());
    }

    #[test]
    fn single_pass_carve_matches_this_args_tdz_and_undefined_layout() {
        let env = new_declarative_environment(None);
        let mut vm = Vm::new(env, false);
        let scope = scope_info(4, 2, Some(3), vec![false, false, true, false]);
        let frame = vm.carve_frame(
            &scope,
            FrameArgs::Slice(&[number(1.0)]),
            Some(number(9.0)),
            false,
        );
        assert_eq!(
            frame,
            Frame {
                base: 0,
                len: 4,
                offset: 0,
                args: FrameArgsLoc::None,
                new_target: None,
                derived_this: false,
                legacy: false,
            }
        );
        assert_eq!(vm.stack.len(), 4);
        assert_eq!(vm.stack[0].bits(), number(1.0).bits());
        assert_eq!(vm.stack[1].bits(), Value::Undefined.bits());
        assert!(vm.stack[2].is_uninitialized());
        assert_eq!(vm.stack[3].bits(), number(9.0).bits());
        assert_eq!(vm.current_frame(), Some(&frame));

        let derived = vm.carve_frame(
            &scope_info(2, 0, Some(1), vec![false, false]),
            FrameArgs::Slice(&[]),
            Some(number(1.0)),
            true,
        );
        assert_eq!(derived.base, 4);
        assert!(vm.stack[derived.base as usize + 1].is_uninitialized());

        vm.pop_frame();
        vm.stack.truncate(4);
        vm.pop_frame();
        vm.stack.clear();
        let reused = vm.carve_frame(&scope, FrameArgs::Slice(&[]), None, false);
        assert_eq!(reused.base, 0);
        assert_eq!(vm.stack.len(), 4);
        assert_eq!(vm.stack[0].bits(), Value::Undefined.bits());
        assert!(vm.stack[2].is_uninitialized());
    }

    #[test]
    fn reset_and_nested_reset_drop_frames_with_their_stack_regions() {
        let env = new_declarative_environment(None);
        let mut vm = Vm::new(env, false);
        vm.stack = vec![number(1.0), number(2.0), number(3.0), number(4.0)];
        let outer = Frame {
            base: 0,
            len: 2,
            offset: 0,
            args: FrameArgsLoc::None,
            new_target: None,
            derived_this: false,
            legacy: false,
        };
        vm.push_frame(outer);
        vm.install_nested_floor(2);
        let floor = vm
            .nested_floor
            .expect("the nested floor was just installed");
        let inner = Frame {
            base: 2,
            len: 2,
            offset: 0,
            args: FrameArgsLoc::None,
            new_target: None,
            derived_this: false,
            legacy: false,
        };
        vm.push_frame(inner);
        vm.reset_nested(env, false, floor);
        assert_eq!(vm.current_frame(), Some(&outer));
        assert_eq!(vm.stack.len(), 2);
        assert_eq!(vm.frame_get(0).bits(), number(1.0).bits());

        vm.legacy_frame_offset = 1;
        vm.reset(env, false);
        assert_eq!(vm.current_frame(), None);
        assert_eq!(vm.frames.len(), 0);
        assert_eq!(vm.legacy_frame_offset, 0);
        assert!(vm.stack.is_empty());
    }

    #[test]
    fn nested_reset_keeps_zero_width_caller_frames_at_the_floor_base() {
        let env = new_declarative_environment(None);
        let mut vm = Vm::new(env, false);
        vm.stack = vec![number(1.0)];
        let outer = Frame {
            base: 0,
            len: 1,
            offset: 0,
            args: FrameArgsLoc::None,
            new_target: None,
            derived_this: false,
            legacy: false,
        };
        vm.push_frame(outer);
        // A zero-slot caller frame sits at the stack top, the same base the
        // nested floor is captured at. It predates the floor and must survive
        // the tail-replacement reset.
        let zero = Frame {
            base: 1,
            len: 0,
            offset: 0,
            args: FrameArgsLoc::None,
            new_target: None,
            derived_this: false,
            legacy: false,
        };
        vm.push_frame(zero);
        vm.install_nested_floor(1);
        let floor = vm
            .nested_floor
            .expect("the nested floor was just installed");
        let inner = Frame {
            base: 1,
            len: 0,
            offset: 0,
            args: FrameArgsLoc::None,
            new_target: None,
            derived_this: false,
            legacy: false,
        };
        vm.push_frame(inner);
        vm.reset_nested(env, false, floor);
        assert_eq!(vm.frames.len(), 2);
        assert_eq!(vm.current_frame(), Some(&zero));
        assert_eq!(vm.stack.len(), 1);
    }

    #[test]
    fn frame_argument_range_agrees_with_stack_after_arguments_and_nested_calls() {
        let env = new_declarative_environment(None);
        let mut vm = Vm::new(env, false);
        let mut scope = scope_info(2, 2, None, vec![false, false]);
        scope.arguments_slot = Some(0);

        // A stack-backed argument range records (not copies) the caller slots.
        vm.stack.extend_from_slice(&[number(1.0), number(2.0)]);
        let outer = vm.carve_frame(&scope, FrameArgs::Stack { start: 0, argc: 2 }, None, false);
        assert_eq!(outer.base, 2);
        assert_eq!(outer.args, FrameArgsLoc::Stack { base: 0, count: 2 });
        assert_eq!(vm.current_call_args(), &[number(1.0), number(2.0)]);
        assert_eq!(vm.current_args_location().range(), Some((0, 2)));

        // The values used to build an arguments object come from the same
        // range the frame records.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let args_object =
            crate::function::create_unmapped_arguments_object(&mut agent, vm.current_call_args())
                .unwrap();
        let object = crate::context::as_object(&args_object).expect("arguments is an object");
        assert_eq!(
            object.get(&crux::string::JsString::from_utf8("0")).unwrap(),
            number(1.0)
        );
        assert_eq!(
            object.get(&crux::string::JsString::from_utf8("1")).unwrap(),
            number(2.0)
        );

        // A nested slice-argument frame (which copies its original arguments
        // for an arguments-observing body) overlays the outer range; popping
        // it restores the outer range exactly.
        let inner = vm.carve_frame(
            &scope,
            FrameArgs::Slice(&[number(3.0), number(4.0)]),
            None,
            false,
        );
        assert_eq!(inner.args, FrameArgsLoc::Stack { base: 4, count: 2 });
        assert_eq!(vm.current_call_args(), &[number(3.0), number(4.0)]);
        assert_eq!(vm.pop_frame(), Some(inner));
        assert_eq!(vm.current_args_location(), outer.args);
        assert_eq!(vm.current_call_args(), &[number(1.0), number(2.0)]);

        // A tail replacement (nested reset) pops the activation frame and
        // truncates its stack segment; the outer frame's argument range stays
        // inside the truncated stack and still reads its values.
        vm.install_nested_floor(4);
        let floor = vm.nested_floor.expect("nested floor installed");
        let _tail = vm.carve_frame(
            &scope,
            FrameArgs::Slice(&[number(5.0), number(6.0)]),
            None,
            false,
        );
        vm.reset_nested(env, false, floor);
        assert_eq!(vm.current_frame(), Some(&outer));
        assert_eq!(vm.stack.len(), 4);
        assert_eq!(vm.current_args_location(), outer.args);
        assert_eq!(vm.current_call_args(), &[number(1.0), number(2.0)]);

        // `reset` drops the frames, stack and recorded arguments.
        vm.reset(env, false);
        assert_eq!(vm.current_args_location(), FrameArgsLoc::None);
        assert!(vm.current_call_args().is_empty());
    }

    #[test]
    fn legacy_stack_arguments_shadow_under_carved_frames_and_clear_on_reset() {
        let env = new_declarative_environment(None);
        let mut vm = Vm::new(env, false);
        vm.set_legacy_call_args(&[number(7.0), number(8.0)]);
        assert_eq!(
            vm.current_args_location(),
            FrameArgsLoc::Stack { base: 0, count: 2 }
        );
        assert_eq!(vm.current_call_args(), &[number(7.0), number(8.0)]);

        let mut scope = scope_info(1, 1, None, vec![false]);
        scope.arguments_slot = Some(0);
        let mut stack_start = vm.stack.len();
        vm.stack.extend_from_slice(&[number(9.0)]);
        let frame = vm.carve_frame(
            &scope,
            FrameArgs::Stack {
                start: stack_start,
                argc: 1,
            },
            None,
            false,
        );
        assert_eq!(vm.current_call_args(), &[number(9.0)]);
        assert_eq!(vm.pop_frame(), Some(frame));
        // The legacy activation's range is visible again after the frame pop.
        assert_eq!(vm.current_call_args(), &[number(7.0), number(8.0)]);

        stack_start = vm.stack.len();
        let _ = stack_start;
        vm.clear_legacy_call_args();
        assert_eq!(vm.current_args_location(), FrameArgsLoc::None);
        assert!(vm.current_call_args().is_empty());
    }

    #[test]
    fn stack_args_range_validates_live_stack_pointers() {
        let mut vm = Vm::new(new_declarative_environment(None), false);
        vm.stack
            .extend_from_slice(&[number(1.0), number(2.0), number(3.0)]);
        let base = vm.stack.as_ptr();
        assert_eq!(unsafe { vm.stack_args_range(base.add(1), 2) }, Some((1, 2)));
        // A pointer naming a native local is not a stack range.
        let local = [number(4.0), number(5.0)];
        assert_eq!(vm.stack_args_range(local.as_ptr(), 2), None);
        // A range past the live end is refused.
        assert_eq!(unsafe { vm.stack_args_range(base.add(2), 2) }, None);
    }
}

#[cfg(test)]
mod cold_state_tests {
    use super::*;

    /// The Vm is copied/moved through pool boxes and hot call paths, so its
    /// size is a hot-path property. The cold activation fields are all behind
    /// one `Option<Box<VmCold>>` pointer and the reset drops them in one
    /// store instead of clearing a dozen vectors per run.
    #[test]
    fn the_vm_stays_small_and_keeps_cold_state_out_of_line() {
        let size = std::mem::size_of::<Vm>();
        // 1440 bytes before the cold split; 1056 after it; 1088 with the
        // 32-byte `NestedFloor` that tail-call frame replacement inside a
        // nested activation preserves the caller's state by; 1080 after
        // replacing the three frame-addressing fields with the indexed
        // `Frame` stack (`Vec<Frame>`) and a legacy offset. Keeping the
        // activation inline again (interpreter hot-field access) plus the
        // traced `saved_activations` stack puts it at 1088.
        assert!(
            size <= 1088,
            "Vm grew to {size} bytes; cold activation state belongs behind \
             Vm::cold so reset drops it with one store"
        );
        assert_eq!(
            std::mem::size_of::<Option<Box<VmCold>>>(),
            std::mem::size_of::<usize>(),
            "the cold state must be one pointer wide in Vm"
        );
        assert!(
            std::mem::size_of::<VmCold>() >= 9 * std::mem::size_of::<Vec<Value>>(),
            "VmCold must carry the moved vectors out of line"
        );
    }

    #[test]
    fn fresh_and_pooled_vms_have_no_cold_state() {
        let env = new_declarative_environment(None);
        let mut vm = Vm::new(env, false);
        assert!(vm.cold.is_none(), "a fresh Vm starts cold-free");
        let scratch = vm.save_scratch();
        vm.restore_scratch(scratch);
        assert!(
            vm.cold.is_none(),
            "the hot scratch save must not allocate cold state"
        );
        vm.ensure_cold().destructure_done.push(true);
        vm.ensure_cold().pending_disposal = Some(PendingDisposal {
            resources: Vec::new(),
            index: 0,
            completion: Completion::Empty,
            resume: DisposalResume::ApplyCompletion,
        });
        assert!(vm.cold.is_some());
        vm.reset(env, false);
        assert!(vm.cold.is_none(), "reset must drop the cold state");

        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let mut pooled = agent.take_vm(env, false);
        assert!(pooled.cold.is_none(), "a fresh pooled Vm is cold-free");
        pooled.ensure_cold().destructure_done.push(true);
        agent.return_vm(pooled);
        let restored = agent.take_vm(env, false);
        assert!(restored.cold.is_none(), "a returned pooled Vm is cold-free");
    }

    #[test]
    fn cold_values_are_traced_when_present() {
        let mut vm = Vm::new(new_declarative_environment(None), false);
        let value = Value::String(Handle::new(crux::string::JsString::from_utf8("cold")));
        vm.ensure_cold().pending_throw =
            Some(JsError::new(ErrorKind::TypeError, "cold".into()).with_value(value));
        let mut visited = 0usize;
        crux::heap::Trace::trace(&vm, &mut |_| visited += 1);
        assert!(
            visited >= 1,
            "the cold pending_throw value must be traced from Vm::trace"
        );
    }
}

#[cfg(test)]
mod arguments_apply_tests {
    use super::*;

    fn value(source: &str) -> Value {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(source)
            .unwrap_or_else(|e| panic!("{source}: {:?} {e}", e.kind))
    }

    fn string(text: &str) -> Value {
        Value::String(Handle::new(crux::string::JsString::from_utf8(text)))
    }

    #[test]
    fn apply_arguments_fast_path_matches_spec_for_mapped_and_unmapped() {
        assert_eq!(
            value(
                "var target = function (a, b, c) { return [a, b, c, arguments.length].join('|'); }; \
                 function wrap() { return target.apply(null, arguments); } \
                 wrap(1, 2, 3) + ';' + wrap(1, undefined, 3) + ';' + wrap()"
            ),
            string("1|2|3|3;1||3|3;|||0")
        );
        assert_eq!(
            value(
                "'use strict'; var target = function (a, b) { return a + '|' + b; }; \
                 function wrap() { return target.apply(null, arguments); } \
                 wrap(4, 5) + ';' + wrap(4)"
            ),
            string("4|5;4|undefined")
        );
        assert_eq!(
            value(
                "var target = function () { return [].slice.call(arguments).join('|'); }; \
                 function wrap() { delete arguments[1]; return target.apply(null, arguments); } \
                 wrap(1, 2, 3)"
            ),
            string("1||3")
        );
        assert_eq!(
            value(
                "var target = function () { return [].slice.call(arguments).join('|'); }; \
                 function wrap() { arguments.length = 1; return target.apply(null, arguments); } \
                 wrap(1, 2, 3)"
            ),
            string("1")
        );
        assert_eq!(
            value(
                "var target = function (a, b) { return a + '|' + b; }; \
                 function wrap() { arguments[0] = 9; return target.apply(null, arguments); } \
                 wrap(1, 2)"
            ),
            string("9|2")
        );
    }

    #[test]
    fn apply_arguments_fast_path_survives_gc_stress() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.set_gc_stress(true);
        let result = agent
            .run_script(
                "var target = function (a, b, c) { return a + ':' + b + ':' + c; }; \
                 function wrap() { return target.apply(null, arguments); } \
                 function strictWrap() { 'use strict'; return target.apply(null, arguments); } \
                 var out = []; \
                 for (var i = 0; i < 20; i++) { \
                     out.push(wrap(i, undefined, i + 1)); \
                     out.push(strictWrap(i, i + 1, undefined)); \
                 } \
                 out.join(',')",
            )
            .unwrap_or_else(|e| panic!("{:?} {e}", e.kind));
        let text = match result.kind() {
            ValueKind::String(s) => s.to_string_lossy(),
            _ => panic!("expected string"),
        };
        let mut expected = Vec::new();
        for i in 0..20 {
            expected.push(format!("{i}:undefined:{}", i + 1));
            expected.push(format!("{i}:{}:undefined", i + 1));
        }
        assert_eq!(text, expected.join(","));
    }

    #[test]
    fn apply_arguments_fast_path_covers_mapped_zero_formal_counts() {
        assert_eq!(
            value(
                "var target = function () { return [].slice.call(arguments).join('|'); }; \
                 function wrap() { return target.apply(null, arguments); } \
                 wrap(1, 2, 3, 4) + ';' + wrap(1, 2, 3, 4, 5) + ';' + \
                 wrap(1, 2, 3, 4, 5, 6) + ';' + wrap(1, 2, 3, 4, 5, 6, 7)"
            ),
            string("1|2|3|4;1|2|3|4|5;1|2|3|4|5|6;1|2|3|4|5|6|7")
        );
    }

    #[test]
    fn apply_arguments_fast_path_declines_mapped_with_formals() {
        assert_eq!(
            value(
                "var target = function (a, b) { return a + '|' + b; }; \
                 function wrap(a, b) { return target.apply(null, arguments); } \
                 wrap(3, 4) + ';' + wrap(3)"
            ),
            string("3|4;3|undefined")
        );
    }

    #[test]
    fn apply_arguments_fallback_throw_keeps_the_stack_clean() {
        assert_eq!(
            value(
                "var target = function (a, b) { return a + ':' + b; }; \
                 function wrapIndex() { \
                     Object.defineProperty(arguments, '1', { \
                         get: function () { throw 'index'; } \
                     }); \
                     var caught = 'none'; \
                     try { target.apply(null, arguments); } catch (e) { caught = e; } \
                     return caught + ':' + target.apply(null, [4, 5]); \
                 } \
                 function wrapLength() { \
                     Object.defineProperty(arguments, 'length', { \
                         get: function () { throw 'length'; } \
                     }); \
                     var caught = 'none'; \
                     try { target.apply(null, arguments); } catch (e) { caught = e; } \
                     return caught + ':' + target.apply(null, [4, 5]); \
                 } \
                 wrapIndex(1, 2) + '|' + wrapLength(1, 2)"
            ),
            string("index:4:5|length:4:5")
        );
    }

    #[test]
    fn arguments_object_preserves_mapped_unmapped_extra_missing_and_iterator_forms() {
        assert_eq!(
            value(
                "var mapped = function (a, b) { arguments[0] = 9; \
                     return [a, b, arguments.length, arguments[2]].join('|'); }; \
                 var back = function (a) { a = 7; return arguments[0]; }; \
                 var strict = function (a) { 'use strict'; arguments[0] = 9; \
                     return a + ':' + arguments[0]; }; \
                 var defaults = function (a = 1) { arguments[0] = 8; \
                     return a + ':' + arguments[0]; }; \
                 var sparse = function (a, b) { \
                     return [arguments.length, a, b, arguments[0], arguments[1], arguments[2]].join('|'); }; \
                 var iter = function () { var s = 0; for (var v of arguments) s = s * 10 + v; \
                     return s + ':' + arguments.length; }; \
                 var callee = function () { return arguments.callee === callee; }; \
                 var strictCallee = false; \
                 try { (function () { 'use strict'; return arguments.callee; })(); } \
                 catch (e) { strictCallee = e instanceof TypeError; } \
                 [mapped(1, 2, 3), back(1), strict(5), defaults(5), sparse(1), iter(1, 2, 3), \
                  callee(), strictCallee].join(';')"
            ),
            string("9|2|3|3;7;5:9;5:8;1|1||1||;123:3;true;true")
        );
    }

    #[test]
    fn arguments_survive_gc_stress_across_nested_recursive_constructor_and_tail_calls() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.set_gc_stress(true);
        let result = agent
            .run_script(
                "function mk(v) { return { v: v }; } \
                 function mapped(a, b) { \
                     var args = arguments; \
                     var junk = []; \
                     for (var i = 0; i < 12; i++) junk.push(mk('j' + i)); \
                     args[0] = mk(9); \
                     return a.v + ':' + b.v + ':' + args.length + ':' + args[2].v; \
                 } \
                 function strictArgs(a) { \
                     'use strict'; \
                     var args = arguments; \
                     var junk = []; \
                     for (var i = 0; i < 12; i++) junk.push(mk('s' + i)); \
                     args[0] = mk(7); \
                     return a.v + ':' + args[0].v + ':' + args.length; \
                 } \
                 function nested(a) { \
                     function inner(x) { return x.v + ':' + arguments.length; } \
                     return inner(a) + ':' + arguments[0].v; \
                 } \
                 function Ctor(a) { \
                     this.a = a; \
                     this.n = arguments.length; \
                     var junk = []; \
                     for (var i = 0; i < 12; i++) junk.push(mk('c' + i)); \
                     this.snap = function () { return this.a.v + ':' + this.n + ':' + arguments.length; }.bind(this); \
                 } \
                 function tail(n, acc) { \
                     'use strict'; \
                     if (n === 0) return acc + ':' + arguments.length + ':' + arguments[2]; \
                     return tail(n - 1, acc + 1, 't'); \
                 } \
                 function recur(a, n) { \
                     if (n === 0) return a + ':' + arguments.length; \
                     return recur(a, n - 1); \
                 } \
                 [mapped(mk(1), mk(2), mk(3)), strictArgs(mk(4)), nested(mk(5)), \
                  new Ctor(mk(6), mk(7)).snap(1), tail(3, 0), recur('r', 3)].join(';')",
            )
            .unwrap_or_else(|e| panic!("{:?} {e}", e.kind));
        let text = match result.kind() {
            ValueKind::String(s) => s.to_string_lossy(),
            _ => panic!("expected string"),
        };
        assert_eq!(text, "9:2:3:3;4:7:1;5:1:5;6:2:1;3:3:t;r:2");
    }

    #[test]
    fn arguments_forwarding_through_apply_spread_bound_and_proxy() {
        assert_eq!(
            value(
                "var target = function (a, b) { \
                     return [(this && this.v), a, b, arguments.length].join('|'); }; \
                 var proxy = new Proxy(target, { \
                     apply: function (t, th, args) { return Reflect.apply(t, th, args); } \
                 }); \
                 var bound = target.bind({ v: 6 }, 1); \
                 var boundWide = target.bind({ v: 9 }, 1, 2); \
                 [target.apply({ v: 4 }, [1, 2]), \
                  target.call({ v: 5 }, 6, 7), \
                  bound(2), \
                  boundWide(3, 4), \
                  proxy.apply({ v: 7 }, [1, 2]), \
                  target.bind({ v: 8 })(...[3, 4])].join(';')"
            ),
            string("4|1|2|2;5|6|7|2;6|1|2|2;9|1|2|4;7|1|2|2;8|3|4|2")
        );
    }

    #[test]
    fn arguments_stay_correct_across_generator_and_async_suspension() {
        assert_eq!(
            value(
                "function* gen(a) { var b = yield arguments.length; \
                     return a + ':' + b + ':' + arguments[0]; } \
                 var it = gen(1, 2); \
                 it.next().value + ';' + it.next('z').value"
            ),
            string("2;1:z:1")
        );
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.set_gc_stress(true);
        agent
            .run_script(
                "var out = ''; \
                 async function af(a) { \
                     var args = arguments; \
                     var junk = []; \
                     for (var i = 0; i < 8; i++) junk.push({ i: i }); \
                     await 0; \
                     out = a + ':' + args.length + ':' + args[0] + ':' + arguments[1]; \
                 } \
                 af('x', 2)",
            )
            .unwrap();
        agent.run_jobs().unwrap();
        let out = agent.run_script("out").unwrap();
        assert_eq!(out, string("x:2:x:2"));
    }

    #[test]
    fn construct_base_derived_new_target_private_fields_and_return_rules() {
        assert_eq!(
            value(
                "function Base(a, b) { \
                     this.a = a; this.b = b; \
                     this.ntName = new.target.name; \
                     this.ntOk = new.target === Base || new.target === Derived || new.target === Sub; \
                 } \
                 class Derived extends Base { \
                     #secret = 7; \
                     field = this.#secret + 1; \
                     constructor(x, y) { \
                         super(x, y); \
                         this.sum = this.a + this.b; \
                         this.fromSuper = this.a; \
                     } \
                     secret() { return this.#secret + ':' + this.field; } \
                 } \
                 class Sub extends Derived { \
                     constructor(x, y) { super(x, y); this.sub = true; } \
                 } \
                 function RetObj() { this.x = 1; return { y: 2 }; } \
                 function RetPrim() { this.x = 3; return 42; } \
                 function RetUndef() { this.x = 4; return undefined; } \
                 var d = new Derived(2, 5); \
                 var s = new Sub(3, 4); \
                 var o = new RetObj(); \
                 var p = new RetPrim(); \
                 var u = new RetUndef(); \
                 [d.a, d.sum, d.fromSuper, d.ntName, d.secret(), \
                  s.sum, s.sub, s.ntName, o.y, p.x, u.x].join('|')"
            ),
            string("2|7|2|Derived|7:8|7|true|Sub|2|3|4")
        );
    }

    #[test]
    fn construct_large_arity_and_spill_in_a_loop() {
        let n = 80usize;
        let args = (1..=n).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        let sum = n * (n + 1) / 2;
        let params = (0..20)
            .map(|i| format!("p{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let param_sum = (0..20)
            .map(|i| format!("p{i}"))
            .collect::<Vec<_>>()
            .join("+");
        let many_args = (1..=20)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let source = format!(
            "function Big() {{ \
                 this.count = arguments.length; var s = 0; \
                 for (var i = 0; i < arguments.length; i++) s += arguments[i]; \
                 this.sum = s; \
             }} \
             function Many({params}) {{ this.sum = {param_sum}; }} \
             var spread = new Big(...[{args}]); \
             var plain = new Big({args}); \
             var m = new Many({many_args}); \
             var last = 0; \
             for (var k = 0; k < 6; k++) {{ \
                 var c = new Big({args}); \
                 var sm = new Many({many_args}); \
                 last = c.sum + c.count + sm.sum; \
             }} \
             [spread.sum, spread.count, plain.sum, plain.count, m.sum, last].join('|')"
        );
        assert_eq!(
            value(&source),
            string(&format!("{sum}|{n}|{sum}|{n}|210|{}", sum + n + 210))
        );
    }

    #[test]
    fn apply_call_dense_arguments_mapped_holes_getters_proxies_bound_and_spread() {
        assert_eq!(
            value(
                "var t = function(a, b) { \
                     'use strict'; \
                     return [this === null ? 'n' : this.v, a, b, arguments.length].join('|'); \
                 }; \
                 var applyFn = Function.prototype.apply; \
                 var callFn = Function.prototype.call; \
                 var mapped = function(a, b) { \
                     arguments[0] = 20; \
                     return t.apply({ v: 6 }, arguments); \
                 }; \
                 var unmapped = function() { \
                     'use strict'; \
                     arguments[1] = 30; \
                     return t.apply({ v: 5 }, arguments); \
                 }; \
                 var getterArr = [1]; \
                 Object.defineProperty(getterArr, '1', { \
                     get: function() { return 8; }, enumerable: true \
                 }); \
                 getterArr.length = 2; \
                 var proxArr = new Proxy([1, 2], { \
                     get: function(target, p) { \
                         if (p === '1') return 9; \
                         return target[p]; \
                     } \
                 }); \
                 var bound = t.bind({ v: 10 }, 1); \
                 [t.apply({ v: 1 }, [2, 3]), \
                  t.call({ v: 2 }, 4, 5), \
                  applyFn.call(t, { v: 3 }, [6, 7]), \
                  callFn.call(t, { v: 4 }, 8, 9), \
                  unmapped(10, 11), \
                  mapped(12, 13), \
                  t.apply({ v: 7 }, [, 2]), \
                  t.apply({ v: 8 }, getterArr), \
                  t.apply({ v: 9 }, proxArr), \
                  bound.apply({ v: 99 }, [2]), \
                  bound.call({ v: 99 }, 3), \
                  t.apply({ v: 11 }, [1, ...[2, 3]]), \
                  t.apply({ v: 12 }, { 0: 1, 1: 2, length: 2 })].join(';')"
            ),
            string(
                "1|2|3|2;2|4|5|2;3|6|7|2;4|8|9|2;5|10|30|2;6|20|13|2;\
                 7||2|2;8|1|8|2;9|1|9|2;10|1|2|2;10|1|3|2;11|1|2|3;12|1|2|2"
            )
        );
    }

    #[test]
    fn construct_and_apply_frame_carving_survive_gc_stress() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.set_gc_stress(true);
        let result = agent
            .run_script(
                "function make(v) { return { v: v }; } \
                 function Ctor(a, flag) { \
                     this.a = make(a); this.flag = flag; \
                     this.nt = new.target === Ctor; \
                     this.snap = function(x) { return this.a.v + ':' + x; }; \
                     var junk = []; \
                     for (var i = 0; i < 12; i++) junk.push(make(i)); \
                     this.j = junk.length; this.args = arguments.length; \
                 } \
                 class Base { \
                     constructor(x, y) { \
                         this.x = make(x); this.y = y; \
                         this.n = arguments.length; \
                     } \
                 } \
                 class Derived extends Base { \
                     #p = 3; \
                     field = this.#p + 4; \
                     constructor(x) { \
                         super(x, make(x + 1)); \
                         this.d = make(this.#p + this.field); \
                     } \
                 } \
                 function t(a, b) { \
                     return this.n + ':' + a.v + ':' + b.v + ':' + arguments.length; \
                 } \
                 var applyFn = Function.prototype.apply; \
                 var out = []; \
                 for (var i = 0; i < 8; i++) { \
                     var c = new Ctor(i + 1, true); \
                     var b = new Derived(i + 2); \
                     var arr = [make(i + 3), make(i + 4)]; \
                     var r1 = t.apply({ n: i }, arr); \
                     var via = applyFn.call(t, { n: i + 1 }, arr); \
                     var wrap = function() { return t.apply({ n: i + 2 }, arguments); }; \
                     var r2 = wrap(make(i + 5), make(i + 6)); \
                     var fresh = new (function() { \
                         return function Fresh(a) { \
                             this.a = make(a); \
                             var junk = []; \
                             for (var k = 0; k < 12; k++) junk.push(make(k)); \
                             this.nt = new.target.name; \
                             this.tag = i; \
                         }; \
                     }())(i + 7); \
                     out.push([c.a.v, c.flag, c.nt, c.j, c.args, \
                               b.x.v, b.y.v, b.n, b.d.v, r1, via, r2, \
                               fresh.a.v, fresh.nt === 'Fresh', fresh.tag].join(',')); \
                 } \
                 out.join(';')",
            )
            .unwrap_or_else(|e| panic!("{:?} {e}", e.kind));
        let text = match result.kind() {
            ValueKind::String(s) => s.to_string_lossy(),
            _ => panic!("expected string"),
        };
        let mut expected = Vec::new();
        for i in 0..8 {
            expected.push(format!(
                "{},{},true,12,2,{},{},2,10,{}:{}:{}:2,{}:{}:{}:2,{}:{}:{}:2,{},true,{}",
                i + 1,
                true,
                i + 2,
                i + 3,
                i,
                i + 3,
                i + 4,
                i + 1,
                i + 3,
                i + 4,
                i + 2,
                i + 5,
                i + 6,
                i + 7,
                i
            ));
        }
        assert_eq!(text, expected.join(";"));
    }

    #[test]
    fn frame_records_and_traces_new_target_and_derived_this_state() {
        let env = new_declarative_environment(None);
        let mut vm = Vm::new(env, false);
        let scope = super::frame_stack_tests::scope_info(2, 0, Some(1), vec![false, false]);
        let target = Value::String(Handle::new(crux::string::JsString::from_utf8("ctor")));
        let frame = vm.carve_frame_activation(
            &scope,
            FrameArgs::Slice(&[]),
            None,
            true,
            Some(target),
            true,
        );
        assert_eq!(frame.new_target, Some(target));
        assert!(frame.derived_this);
        assert_eq!(frame.arg_count(), 0);
        assert!(vm.stack[1].is_uninitialized());
        let mut visited = 0usize;
        crux::heap::Trace::trace(&frame, &mut |_| visited += 1);
        assert!(visited >= 1, "the frame's new_target must be traced");
        let mut vm_visited = 0usize;
        crux::heap::Trace::trace(&vm, &mut |_| vm_visited += 1);
        assert!(
            vm_visited >= 1,
            "Vm::trace must walk the frame stack's new_target"
        );
        vm.mark_derived_this_bound();
        assert!(!vm.current_frame().expect("frame active").derived_this);
    }
}
