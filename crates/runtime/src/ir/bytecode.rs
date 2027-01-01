use super::*;

/// Which `Function.prototype` method a `Step::CallApply` site recognized: the
/// compiler matches the member-call's property name; the handler compares the
/// resolved function against the realm's intrinsic and calls the receiver
/// directly on a match (see the step).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyKind {
    Apply,
    Call,
    /// `X.apply(thisArg, arguments)` in a body whose only `arguments` uses are
    /// such forwarding sites: the step carries only `thisArg` on the stack and
    /// the handler forwards the activation's own argument slice (or, for a
    /// shadowed `apply`, materializes the arguments object on demand).
    OwnArguments,
}

/// A Stage-B builtin intrinsic the compiler recognizes by member-call name and
/// splices in place of the call: the handler compares the resolved callee
/// against the realm's `%`-named intrinsic and, when the receiver and argument
/// shapes allow, computes the operation directly. The identity check is the
/// retirement — a reassigned method, a patched accessor, or a receiver/argument
/// that would need a user-visible conversion all take the general call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intrinsic {
    MathAbs,
    MathCeil,
    MathFloor,
    MathTrunc,
    MathSqrt,
    StringCharCodeAt,
    ArrayIndexOf,
    MapGet,
    SetHas,
    MapSet,
    ArrayAt,
    ArrayIncludes,
    ArrayPush,
    ArrayPop,
    ArrayReverse,
    /// `%String.prototype.split%`: the separator-only form on a String
    /// primitive, where the builtin runs no user code.
    StringSplit,
    /// `%Array.prototype.forEach%` with a single callback argument: the loop
    /// runs on this Vm, so a certified leaf callback is called without the
    /// builtin dispatch, `to_object`, `length_of_array_like` and the pooled-Vm
    /// round trip the callback lane pays per call.
    ArrayForEach,
    /// `%Set.prototype.add%`: append the element when absent and return the
    /// Set. A unique member name (`add`), so the identity gate
    /// (`callee == %Set.prototype.add%`) plus the receiver brand check fully
    /// disambiguate it from any user `add`.
    SetAdd,
    /// `%Map.prototype.has%`. It shares the member name `has` with `SetHas`, so
    /// the compile-time name selection always yields `SetHas`; this variant
    /// exists only to reserve an `intrinsic_bits` slot for the Map identity, so
    /// the `SetHas` lane can accept either callee and route on which matched.
    MapHas,
    /// `%String.prototype.indexOf%`. Shares the member name `indexOf` with
    /// `ArrayIndexOf`, so the compile-time kind is always `ArrayIndexOf`; this
    /// variant only reserves an `intrinsic_bits` slot for the String identity.
    StringIndexOf,
    /// `%String.prototype.slice%`: a String primitive receiver with Number/absent
    /// bounds takes a `slice_view` helper. `slice` is a unique member name here
    /// (Array.slice is not intrinsically handled), so an Array `.slice(...)`
    /// compiles to this kind and simply declines to the general call.
    StringSlice,
}

/// The number of recognized intrinsics (a `Intrinsic` discriminant is an index
/// into the per-run intrinsic-bit snapshot).
pub const INTRINSIC_COUNT: usize = 21;

/// A callback the fused array loop runs through the interpreter rather than the
/// compiled lane: from a Rust caller the JIT entry point costs a code-cache
/// lookup, a generation bump and the whole leaf prologue per element, which a
/// three-step body does not repay (`opcost/array_for_each` measured 21.0 ms
/// against 18.1 ms). Both callback paths share this threshold.
pub(crate) const CALLBACK_INTERPRET_AT_MOST_STEPS: usize = 8;

/// Every recognized intrinsic, in discriminant order: the order that pairs an
/// `intrinsic_bits` slot with its `Intrinsic`.
pub const INTRINSICS: [Intrinsic; INTRINSIC_COUNT] = [
    Intrinsic::MathAbs,
    Intrinsic::MathCeil,
    Intrinsic::MathFloor,
    Intrinsic::MathTrunc,
    Intrinsic::MathSqrt,
    Intrinsic::StringCharCodeAt,
    Intrinsic::ArrayIndexOf,
    Intrinsic::MapGet,
    Intrinsic::SetHas,
    Intrinsic::MapSet,
    Intrinsic::ArrayAt,
    Intrinsic::ArrayIncludes,
    Intrinsic::ArrayPush,
    Intrinsic::ArrayPop,
    Intrinsic::ArrayReverse,
    Intrinsic::StringSplit,
    Intrinsic::ArrayForEach,
    Intrinsic::SetAdd,
    Intrinsic::MapHas,
    Intrinsic::StringIndexOf,
    Intrinsic::StringSlice,
];

impl Intrinsic {
    /// The member-call property name that recognizes this intrinsic.
    pub fn member_name(self) -> &'static str {
        match self {
            Intrinsic::MathAbs => "abs",
            Intrinsic::MathCeil => "ceil",
            Intrinsic::MathFloor => "floor",
            Intrinsic::MathTrunc => "trunc",
            Intrinsic::MathSqrt => "sqrt",
            Intrinsic::StringCharCodeAt => "charCodeAt",
            Intrinsic::ArrayIndexOf => "indexOf",
            Intrinsic::MapGet => "get",
            Intrinsic::SetHas => "has",
            Intrinsic::MapSet => "set",
            Intrinsic::ArrayAt => "at",
            Intrinsic::ArrayIncludes => "includes",
            Intrinsic::ArrayPush => "push",
            Intrinsic::ArrayPop => "pop",
            Intrinsic::ArrayReverse => "reverse",
            Intrinsic::StringSplit => "split",
            Intrinsic::ArrayForEach => "forEach",
            Intrinsic::SetAdd => "add",
            // Never selected (SetHas precedes it and shares the name); present
            // only so `intrinsic_name` can fill its `intrinsic_bits` slot.
            Intrinsic::MapHas => "has",
            // Never selected (ArrayIndexOf precedes it and shares the name).
            Intrinsic::StringIndexOf => "indexOf",
            Intrinsic::StringSlice => "slice",
        }
    }

    /// Whether the intrinsic may be recognized on a zero-argument call. Most
    /// fast paths need their first argument; `pop`/`reverse` take none.
    pub fn allows_zero_args(self) -> bool {
        matches!(self, Intrinsic::ArrayPop | Intrinsic::ArrayReverse)
    }

    /// The `%`-name the realm's intrinsic table holds for this one.
    pub fn intrinsic_name(self) -> &'static str {
        match self {
            Intrinsic::MathAbs => "%Math.abs%",
            Intrinsic::MathCeil => "%Math.ceil%",
            Intrinsic::MathFloor => "%Math.floor%",
            Intrinsic::MathTrunc => "%Math.trunc%",
            Intrinsic::MathSqrt => "%Math.sqrt%",
            Intrinsic::StringCharCodeAt => "%String.prototype.charCodeAt%",
            Intrinsic::ArrayIndexOf => "%Array.prototype.indexOf%",
            Intrinsic::MapGet => "%Map.prototype.get%",
            Intrinsic::SetHas => "%Set.prototype.has%",
            Intrinsic::MapSet => "%Map.prototype.set%",
            Intrinsic::ArrayAt => "%Array.prototype.at%",
            Intrinsic::ArrayIncludes => "%Array.prototype.includes%",
            Intrinsic::ArrayPush => "%Array.prototype.push%",
            Intrinsic::ArrayPop => "%Array.prototype.pop%",
            Intrinsic::ArrayReverse => "%Array.prototype.reverse%",
            Intrinsic::StringSplit => "%String.prototype.split%",
            Intrinsic::ArrayForEach => "%Array.prototype.forEach%",
            Intrinsic::SetAdd => "%Set.prototype.add%",
            Intrinsic::MapHas => "%Map.prototype.has%",
            Intrinsic::StringIndexOf => "%String.prototype.indexOf%",
            Intrinsic::StringSlice => "%String.prototype.slice%",
        }
    }
}

/// The "no inline cursor" marker for `Step::ForOfBegin`/
/// `Step::ForOfNextBindLocal`'s `cursor` pair: a for-of head without the fused
/// slot bind (the element rides the working stack), or a body the interpreter
/// runs (the slots are never touched).
pub const NO_FOR_OF_CURSOR: (usize, usize) = (usize::MAX, usize::MAX);

/// One resumable-function instruction.
#[derive(Debug, Clone)]
pub enum Step {
    /// A debug point: one per statement and one per loop back edge, carrying
    /// the statement's source span.
    ///
    /// It does nothing unless a session is attached: the driver reads one flag
    /// and falls through, which is what a debug-break slot costs in V8. The
    /// compiled tiers treat it as a no-op because a session refuses to compile
    /// at all (`lookup_info_for`), so no compiled body can be running past one.
    /// See `.notes/chromium-facade.md` §14.4.
    DebugCheck {
        span: crux::span::Span,
    },
    // ----- stack -----
    Push(Value),
    Pop,
    Dup,
    /// Duplicate the top two values in order: `[a, b] -> [a, b, a, b]` — a
    /// computed member/super compound assignment needs the (base, key) pair
    /// twice: once for the read, once for the write.
    Dup2,
    // ----- expression continuation steps -----
    Unary(UnaryOp),
    Binary(BinaryOp),
    /// A binary op whose right operand is a compile-time `Number` literal:
    /// the constant stays in the step, skipping the `Push`/`Pop` round-trip
    /// (Ignition's `LdaSmi`-style small-int immediates).
    BinaryImm {
        op: BinaryOp,
        imm: f64,
    },
    GetMemberName {
        name: crux::AtomId,
    },
    GetMemberComputed,
    /// The compound/update variant of GetMemberComputed: an Object/Function
    /// key converts once (after the nullish check) and the converted key is
    /// left for the write; a primitive key stays raw and the write reconverts
    /// it.
    GetMemberComputedKeep,
    /// The compound/update variant of GetSuperComputed.
    GetSuperComputedKeep,
    GetSuperName {
        name: crux::AtomId,
    },
    GetSuperComputed,
    GetPrivate {
        atom: crux::AtomId,
    },
    ThisValue,
    /// Resolve a bare identifier reference (TDZ check included) and push its
    /// current value (spec 13.1.2).
    LoadIdent {
        name: crux::AtomId,
    },
    /// Push a frame-slot binding's value (Cut 3 fast path); a TDZ marker
    /// throws the ReferenceError.
    LoadLocal {
        slot: usize,
    },
    /// Pop into a frame slot (assignment to a binding; a TDZ-marker current
    /// value throws for `let`/`const`-like bindings).
    StoreLocal {
        slot: usize,
    },
    /// Cut 34: store to a frame slot AND set the statement completion to the
    /// stored value in one step — a statement-position assignment's result
    /// is otherwise dup'd purely so `SetCompletion` can pop it. Same TDZ
    /// check as `StoreLocal`.
    FusedStoreLocal {
        slot: usize,
    },
    /// Cut 34: the `FusedStoreLocal` analogue for a declared top-level var.
    FusedStoreGlobal {
        name: crux::AtomId,
    },
    /// Pop into a frame slot, no TDZ check (the declaration's first write).
    InitLocal {
        slot: usize,
    },
    /// Re-arm the TDZ marker on every listed frame slot: the compiled entry
    /// of a block whose own binding is read before its declaration (the
    /// scope's TDZ read), so a re-entered block throws on the read again
    /// instead of reading the value the previous execution left behind. The
    /// frame is armed at entry only (`fill_tdz_and_args`), which is enough
    /// for the body's own top-level bindings but not for a block a loop,
    /// `switch` or `catch` re-enters.
    ResetTdz {
        slots: Vec<usize>,
    },
    /// The statement-position compound update of a frame slot — `for
    /// (...; ...; j += i)`, the general loop path's counterpart of
    /// `FastLoopHead`'s `inc` for a counter the fast-loop gate rejects:
    /// `frame[slot] = frame[slot] <op> rhs` in one dispatch instead of the
    /// `LoadLocal`/`LoadLocal`/`Binary`/`Dup`/`StoreLocal`/`Pop` sequence,
    /// which is over half of that loop's dispatches.
    ///
    /// The update's value is discarded by the loop protocol (the general path
    /// pushed it for the following `Pop`), so nothing is pushed. Emitted only
    /// for a non-TDZ slot, so neither the read nor the write needs the
    /// uninitialized-binding check (`Lowering` fuses the same shape into
    /// `LeafOp::BinStoreReg` under the same rule).
    FusedCompoundLocal {
        slot: usize,
        op: BinaryOp,
        /// The RHS: the shapes a certified loop's compound source takes.
        rhs: CompoundRhs,
    },
    /// Apply a `++`/`--` to a frame-slot binding: read the slot, compute the
    /// new value, store it, and push the result (old for postfix, new for
    /// prefix).
    UpdateLocal {
        slot: usize,
        op: UpdateOp,
        prefix: bool,
    },
    /// Fused `i++` in a value-discarding position (the `for` update): read
    /// the slot, add 1, store, push nothing (Cut 4).
    Inc {
        slot: usize,
    },
    /// Fused `i--` in a value-discarding position: read the slot, subtract 1,
    /// store, push nothing (Cut 4).
    Dec {
        slot: usize,
    },
    GetSuperBase,
    /// The this-binding check of a SuperProperty (spec 13.3.7.1 step 2): an
    /// uninitialized `this` in a derived constructor throws BEFORE the key
    /// expression evaluates. Pushes nothing.
    SuperThisCheck,
    /// `super[key]` where the key is already on the stack: the key's
    /// ToPropertyKey runs only after GetSuperBase (spec 13.3.7.1 step 7 →
    /// 13.3.7.3 step 3 → 6.2.5.5 step 3.c), so a key whose conversion mutates
    /// the home object's prototype still reads through the ORIGINAL base.
    GetSuperKeyComputed,
    AssignIdent {
        name: crux::AtomId,
        op: AssignOp,
        set_name: bool,
    },
    AssignMemberName {
        name: crux::AtomId,
        op: AssignOp,
    },
    AssignMemberComputed {
        op: AssignOp,
    },
    AssignSuperName {
        name: crux::AtomId,
        op: AssignOp,
    },
    AssignSuperComputed {
        op: AssignOp,
    },
    AssignPrivate {
        atom: crux::AtomId,
        op: AssignOp,
    },
    Destructure {
        pattern: BindingPattern,
    },
    // ----- step-based destructuring (suspension-capable) -----
    /// Pop the value and GetIterator, pushing the record on the destructure
    /// stack.
    DestructureBegin,
    /// Step the innermost destructure iterator, pushing the value; when
    /// exhausted the element still receives *undefined* (a default
    /// initializer must run and may suspend) and the iterator is marked done
    /// so the trailing close is skipped.
    DestructureNext,
    /// Pop the value; if undefined, jump to `use_default` (the value is
    /// consumed); otherwise push it back for the assignment.
    DestructureUndef {
        use_default: usize,
    },
    /// Collect the remaining values of the innermost destructure iterator
    /// into a fresh array, push it, and pop the iterator (no close).
    DestructureRest,
    /// Pop the value; if it is null or undefined throw a TypeError, else
    /// push it back (RequireObjectCoercible of an object pattern).
    DestructureObjCoercible,
    /// Pop the object (a dup) and push the value of the constant property
    /// key.
    DestructureObjKey {
        key: crux::property::PropertyKey,
    },
    /// Pop the key then the object (a dup) and push the property value.
    DestructureObjKeyComputed,
    /// Store the converted computed key (an `ObjectKeyToPropertyKey` result)
    /// for the later `DestructureObjKeyGet`: the pattern's PropertyName is
    /// evaluated before the assignment target's reference, while the property
    /// read runs after it (spec 13.15.5.6).
    DestructureObjKeyStore,
    /// Pop the stored computed key and push the object's property value.
    DestructureObjKeyGet,
    /// Pop the object (a dup), CopyDataProperties into a fresh rest object,
    /// and push it.
    DestructureObjRest {
        excluded: Vec<crux::property::PropertyKey>,
    },
    /// Pop the innermost destructure iterator and close it (a normal
    /// completion: the pattern consumed fewer values than the iterator
    /// held).
    DestructureClose,
    /// Pop the object pattern's base object off the object stack.
    DestructureObjEnd,
    /// Initialize a let/const/using declaration's binding in the current
    /// lexical environment; the binding was created uninitialized by
    /// declaration instantiation (unlike `Destructure`, which puts a value
    /// into an already-initialized binding).
    DeclInit {
        pattern: BindingPattern,
    },
    /// Resolve a `var` declaration's binding before its initializer runs
    /// (spec 14.3.2 step 2): a `with` object's property is the assignment
    /// target even when the initializer mutates the object.
    ResolveVarIdent {
        name: crux::AtomId,
    },
    /// Resolve a private member reference: pop the receiver, resolve the
    /// private name, and push the reference — the base stays off the value
    /// stack, so a short-circuited `&&=`/`||=`/`??=` leaves only the old
    /// value as the result.
    ResolvePrivateRef {
        atom: crux::AtomId,
    },
    /// Resolve a named member reference the same way: pop the receiver and
    /// push the reference.
    ResolveMemberRefName {
        name: crux::AtomId,
    },
    /// Resolve a computed member reference: pop the key (converting it to a
    /// property key once, spec 13.15.4: ToPropertyKey runs before the read)
    /// and the receiver, then push the reference.
    ResolveMemberRefComputed,
    /// Push the value of the reference on top of the var-reference stack —
    /// the assignment target resolved before its RHS evaluated (spec
    /// 13.15.3 steps 1-5: PutValue uses the initially created reference even
    /// if the binding is gone by then).
    GetVarReference,
    /// Push the call `this` of the reference on top of the var-reference
    /// stack — the base object for a property reference, the with base
    /// object for an environment reference, `undefined` otherwise (spec
    /// 13.4.3 step 4). Used for plain-identifier callees inside a `with`.
    GetVarReferenceThis,
    /// Assign a `var` declaration's value to the pre-resolved reference.
    PutVarReference,
    /// Discard the pre-resolved reference without assigning (a
    /// short-circuited `&&=`/`||=`/`??=` never reaches PutVarReference).
    PopVarReference,
    /// Resolve a super property reference: GetThisBinding then GetSuperBase
    /// (spec 13.3.7.1), the receiver recorded in [[ThisValue]].
    ResolveSuperRefName {
        name: crux::AtomId,
    },
    /// Resolve a computed super property reference: the base copy is already
    /// on the stack (GetSuperBase ran the this-check first), the converted
    /// key on top; both are consumed and the reference recorded.
    ResolveSuperRefComputed,
    /// Apply a compound assignment (`+=`, ...) to the pre-resolved
    /// reference: pop the new value and the old value, compute the result,
    /// and put it.
    PutVarReferenceOp {
        op: AssignOp,
    },
    /// Apply a `++`/`--` to the pre-resolved reference.
    UpdateVarReference {
        op: UpdateOp,
        prefix: bool,
    },
    /// Evaluate a `using`/`await using` initializer: register the value as a
    /// disposable resource on the current lexical environment, then bind it
    /// (spec 9.3.1 / 14.2.2).
    UsingInit {
        pattern: BindingPattern,
        is_await: bool,
    },
    /// Set the `name` property of the value on top of the stack (NamedEvaluation,
    /// spec 14.2.2 step 2.d): pop, set, push.
    SetFunctionName {
        name: crux::AtomId,
    },
    /// An upstream `?.` short-circuited: the rest of the chain is skipped
    /// (spec 13.4.3 optional chains propagate undefined without evaluating
    /// the remaining links).
    SetChainShort,
    ClearChainShort,
    JumpIfChainShort(usize),
    UpdateIdent {
        name: crux::AtomId,
        op: UpdateOp,
        prefix: bool,
    },
    UpdateMemberName {
        name: crux::AtomId,
        op: UpdateOp,
        prefix: bool,
    },
    UpdateMemberComputed {
        op: UpdateOp,
        prefix: bool,
    },
    UpdateSuperName {
        name: crux::AtomId,
        op: UpdateOp,
        prefix: bool,
    },
    UpdateSuperComputed {
        op: UpdateOp,
        prefix: bool,
    },
    UpdatePrivate {
        atom: crux::AtomId,
        op: UpdateOp,
        prefix: bool,
    },
    DeleteIdent {
        name: crux::AtomId,
    },
    DeleteMemberName {
        name: crux::AtomId,
    },
    DeleteMemberComputed,
    /// `delete super.x` / `delete super[x]`: a ReferenceError before the key
    /// is evaluated (spec 13.5.1.2 step 4.b).
    DeleteSuper,
    TypeofTop,
    /// `typeof <identifier>`: an unresolvable reference yields "undefined"
    /// instead of throwing (spec 13.5.3.2 step 1).
    TypeofIdent {
        name: crux::AtomId,
    },
    PrivateIn {
        atom: crux::AtomId,
    },
    /// Call with `[this, callee]` on the stack and the arguments in the
    /// VM's argument slot.
    Call {
        direct_eval: bool,
        /// The call's own source span: published into the running context so a
        /// frame's stack line carries the site the caller is at.
        span: crux::Span,
    },
    /// Call with `[this, callee, arg1..argN]` on the stack (0-2 plain
    /// arguments, no spreads): the VM reads the arguments in place and skips
    /// the argument-vector build (V8 `CallProperty0/1/2` +
    /// `CallUndefinedReceiver0/1/2`).
    CallFast {
        argc: u8,
        direct_eval: bool,
        span: crux::Span,
    },
    /// A member call whose property name is a recognized Stage-B intrinsic
    /// (`x.abs(...)`, `x.floor(...)`, …) — the shape a `Math.<name>(x)` call
    /// takes. The handler checks the resolved callee against the realm's
    /// `%Math.<name>%` intrinsic; on a match with a Number first argument it
    /// computes the operation in place (skipping the builtin dispatch and the
    /// per-call machinery) and otherwise falls back to the general call. The
    /// identity check is the retirement: a reassigned `Math.<name>` no longer
    /// matches and takes the fallback. Stack: the same
    /// `[..., this, callee, arg1..argN]` as `CallFast`, and `this` is ignored
    /// (the `Math` intrinsics do not read it).
    CallIntrinsic {
        kind: Intrinsic,
        argc: u8,
        span: crux::Span,
    },
    /// Call-site recognition of `Function.prototype.apply`/`call` (perf.md
    /// "remaining apply floor"): a member call `f.apply(x, arr)` /
    /// `f.call(x, ...)` compiles to the normal member read — a shadowed
    /// `apply`/`call` resolves onto the stack and is called normally — plus
    /// this step. The handler checks the resolved function against the realm's
    /// intrinsic; on a match it calls `f` directly with the `this` argument
    /// and the `CreateListFromArrayLike` element reads, all on this Vm
    /// (skipping the builtin dispatch, the per-call argument-list `Vec`, and
    /// the pooled-Vm take/return), and falls back to the general call of the
    /// resolved function otherwise. Stack: `[..., f, apply/call, thisArg,
    /// arg1..argN]` — the `CallFast` layout, `argc` = N+1.
    CallApply {
        argc: u8,
        kind: ApplyKind,
        span: crux::Span,
    },
    /// Cut 35 slice 2: a plain global-named callee called with an undefined
    /// receiver (`f(x)` with `f` a declared script global, no `with`): the
    /// receiver push and the callee load fuse into the call step — the
    /// arguments are the top `argc` stack values, the callee is loaded from
    /// the global cell inside the handler, and `this` is `undefined` (spec
    /// 13.4.3). Two fewer dispatches per call in a hot loop.
    CallFastGlobal {
        name: crux::AtomId,
        argc: u8,
        direct_eval: bool,
        span: crux::Span,
    },
    /// Cut 35 slice 4: like `CallFastGlobal` but the callee comes from a
    /// frame slot (a certified-value var holding a certified closure): the
    /// receiver push and the slot load fuse into the call step. A slot read
    /// is side-effect-free, so the only ordering hazard vs spec 13.4.3 is an
    /// argument that WRITES the callee's slot — the compiler fuses only when
    /// no argument expression assigns the name (a certified script's args
    /// can write a declared var only directly).
    CallFastSlot {
        slot: usize,
        argc: u8,
        span: crux::Span,
    },
    /// A plain call whose callee resolves through the environment
    /// (`LoadIdent`'s read) — where a script global read from inside a function
    /// body lands. The callee read and the argument loads fuse into one step;
    /// the receiver is `undefined` (spec 13.4.3). Emission requires that no
    /// argument can reassign the name or run code that could, so resolving the
    /// callee after the arguments is unobservable, and a tail position keeps
    /// the existing tail-call path. Stack: `[..., arg1..argN]`.
    CallFastIdent {
        name: crux::AtomId,
        argc: u8,
        span: crux::Span,
    },
    /// Cut 35 slice 17: the fused `x = f(args)` for a slot callee with
    /// plain slot args — the arg loads, the slot-callee call, and the
    /// store in one step (the `n = f(n)` bench body drops from three
    /// dispatches to one). The arg slots are read in order with their
    /// `LoadLocal` TDZ checks, the callee comes from its slot, and the
    /// result stores to the target with the `FusedStoreLocal` TDZ check.
    CallFastSlotStore {
        callee_slot: usize,
        arg_slots: Vec<usize>,
        store_slot: usize,
        span: crux::Span,
    },
    /// Cut 35 slice 20: the fused `x = f(args)` for a global callee with
    /// plain slot args — the arg loads, the global-callee call (the
    /// slice-2 fused call + the slice-12 global leaf cache), and the store
    /// in one step, mirroring `CallFastSlotStore`. The direct-eval flag is
    /// always false (the global-call fuse excludes the `eval` identifier).
    CallFastGlobalStore {
        name: crux::AtomId,
        arg_slots: Vec<usize>,
        store_slot: usize,
        span: crux::Span,
    },
    /// Proper tail call (spec 14.2.2): a strict-mode `return f(x)` outside
    /// any try/with. The callee/args are on the stack exactly as for
    /// `CallFast`, but the handler runs the return's cleanup (iterator
    /// close, env unwind) and replaces the current frame with the callee's
    /// instead of recursing — `run_inner`'s driver loops on the new body.
    TailCallFast {
        argc: u8,
        direct_eval: bool,
    },
    /// The vector-argument form of `TailCallFast` (≥3 args or a spread).
    TailCall {
        direct_eval: bool,
    },
    /// Tail form of `CallFastGlobal` (a plain declared-global callee).
    TailCallFastGlobal {
        name: crux::AtomId,
        argc: u8,
    },
    /// Tail form of `CallFastSlot` (a frame-slot callee).
    TailCallFastSlot {
        slot: usize,
        argc: u8,
    },
    /// Cut 46: a proper tail call whose callee is the enclosing named
    /// function expression's own self-binding — statically the running body
    /// itself (the self-binding is immutable, and the compiler emits this
    /// only for a certified capture-free, arguments-free body whose own
    /// name resolves to the `Env` walk). The arguments sit alone on the
    /// stack (`[a1..aN]` — no `this`/callee pushes); the handler rebinds the
    /// frame in place and re-enters the body's entry instead of looking up
    /// the callee, swapping contexts, and re-running the call machinery —
    /// the whole self-recursive tail chain runs with no runtime round-trip.
    TailCallSelf {
        argc: u8,
    },
    /// Cut 47: a tail call to the enclosing function's own NAME in a body
    /// that is NOT a named expression — a top-level or enclosing function
    /// declaration (`function f(n) { return f(n - 1); }`), where the name
    /// resolves through the global/outer env and could have been reassigned.
    /// The callee/args sit on the stack exactly as for `TailCallFast`
    /// (`[this, callee, a1..aN]`); the JIT compares the resolved callee
    /// against the running closure (`JitCallContext::current_function`)
    /// and jumps to the body's re-entry on a match (the self-recursive
    /// chain runs in one machine-code invocation), else runs the general
    /// `tail_call` helper. The interpreter routes it through the shared
    /// `tail_call_shared` machinery, which handles both cases.
    TailCallSelfCheck {
        argc: u8,
    },
    /// Cut 51: the vector-argument form of `TailCallSelf` (a spread, or
    /// more plain arguments than `FAST_CALL_MAX_ARGS`): the named-expression
    /// self-binding is statically the running body — the arguments sit in the
    /// Vm's vector (`ArgsBase`/`ArgsPush`/`ArgsSpread`), no receiver/callee
    /// pushes; the handler rebinds the frame and re-enters the body's entry
    /// with no runtime round-trip.
    TailCallSelfVector,
    /// Cut 51: the vector-argument form of `TailCallSelfCheck`: the
    /// receiver/callee sit on the stack as for the vector `TailCall`
    /// (`[this, callee]`), the arguments in the Vm's vector; the JIT compares
    /// the resolved callee against the running closure and jumps on a match,
    /// else runs the general vector tail-call helper.
    TailCallSelfCheckVector,
    /// Tail form of `TaggedTemplate` (`return tag\`...\``).
    TailTaggedTemplate(syntax::ast::TemplateLiteral),
    /// Fetch GetSuperConstructor and push it (spec 13.3.5.1 step 3): the
    /// superclass is read BEFORE the arguments evaluate, so an argument that
    /// changes the running constructor's [[Prototype]] does not change the
    /// constructor `super()` calls (SuperCall then only re-checks
    /// IsConstructor).
    PushSuperCtor,
    SuperCall,
    Construct {
        span: crux::Span,
    },
    /// The plain-argument construct: `[..., callee, arg1..argN]` on the
    /// value stack (the `CallFast` layout without the receiver), 0..=
    /// `FAST_CALL_MAX_ARGS` plain arguments and no spreads. The handler pops
    /// the callee and args into a small stack buffer and runs the shared
    /// construct core, skipping the `ArgsBase`/`ArgsPush` vector protocol
    /// and its `split_off` allocation.
    ConstructFast {
        argc: u8,
        span: crux::Span,
    },
    TaggedTemplate(syntax::ast::TemplateLiteral),
    /// Create a function expression's closure against the current lexical
    /// environment (spec 15.2.5). `strict` is the enclosing code's
    /// strictness, inherited when the body has no directive of its own.
    /// `outer_chain` (Cut 3 continuation, nested context chains) is the
    /// capture-context layout of each enclosing certified body, innermost
    /// first (each entry = the body's captured names; per-iteration head
    /// names open at this creation site are excluded): the closure's
    /// references to those bindings compile to static context-chain reads.
    CreateFunction {
        function: Box<syntax::ast::Function>,
        strict: bool,
        /// NamedEvaluation (spec 13.15.2): the binding an anonymous function
        /// expression is named after. Folded into creation so the name is
        /// defined once, by the batched property adoption, instead of a
        /// trailing `SetFunctionName` redefining `name` on every closure. The
        /// text is resolved once per site (`AtomId` -> `JsString` is a memoised
        /// lookup), not per closure.
        named: Option<JsString>,
        outer_chain: crate::function::OuterChain,
        /// Cut 28: the per-iteration head layouts of the certified loops
        /// open at this creation site (see
        /// [`crate::function::EcmaFunction::per_iteration_chain`]).
        per_iteration_chain: crate::function::PerIterationChain,
        /// The site's lazily filled creation template (see
        /// [`crate::function::SiteCell`]): the shared body/params/source, the
        /// body's directive strictness and the compiled body, resolved by the
        /// site's first closure instead of per closure.
        site: crate::function::SiteCell,
    },
    /// Create an arrow function's closure: `[[ThisMode]]` is lexical and
    /// there is no `prototype` (spec 15.3.2). `outer_chain` is as in
    /// `CreateFunction`.
    CreateArrow {
        is_async: bool,
        params: Vec<syntax::ast::BindingElement>,
        body: syntax::ast::ArrowBody,
        strict: bool,
        /// NamedEvaluation; see [`Step::CreateFunction`].
        named: Option<JsString>,
        outer_chain: crate::function::OuterChain,
        /// Cut 28: see [`Step::CreateFunction`].
        per_iteration_chain: crate::function::PerIterationChain,
        /// The text the arrow was parsed from, which is its `[[SourceText]]` —
        /// what `Function.prototype.toString` answers and what a snapshot
        /// rebuilds the closure from. The AST node is decomposed into the fields
        /// above, so the span that names it is carried here (`CreateFunction`
        /// keeps its whole node and reads the span off that instead).
        span: crux::Span,
        /// The site's lazily filled creation template; see
        /// [`Step::CreateFunction`].
        site: crate::function::SiteCell,
    },
    /// `new.target` (spec 13.3.5.3): the active constructor, or *undefined*
    /// at the script level.
    NewTarget,
    /// A `RegExp` literal: construct a fresh RegExp object at runtime — a
    /// literal creates a new object per evaluation (spec 13.2.4.4).
    RegExpLiteral {
        pattern: JsString,
        flags: JsString,
    },
    // ----- literals -----
    ArrayBegin,
    ArrayElement,
    ArraySpread,
    ArrayHole,
    /// Finish the array literal: set its length to the element count (spec
    /// 13.2.4.1 step 6).
    ArrayEnd,
    /// A whole-literal fast create — the array analogue of `ObjectFast`.
    /// Every element is a plain expression (no holes, no spread), so the
    /// array is unobservable while its values evaluate (spec 13.2.4.1 element
    /// evaluation order is preserved, but the half-built literal never
    /// escapes). The compiler emits the N value expressions first, then this
    /// step pops them, creates a fresh dense Array, and appends the values at
    /// indices `0..count` in one fused call (no `ArrayBegin`/`ArrayEnd`
    /// index-stack push/pop and no per-element helper call).
    ArrayFast {
        count: u32,
    },
    // ----- class definitions with suspending heritage/computed names -----
    ClassBegin {
        class: Box<Class>,
        key_count: usize,
    },
    ClassHeritage,
    ClassKeyToPropertyKey,
    ClassFinish {
        class: Box<Class>,
        binding: Option<crux::string::AtomId>,
        key_count: usize,
    },
    ObjectBegin,
    /// Cut 72: a whole-literal fast create — every property is a static-key
    /// data init (no methods/accessors/spread/computed/`__proto__`/
    /// duplicate keys / anonymous-function set_name), so the object is
    /// unobservable while its values evaluate (spec defines each property
    /// as its value completes, but the half-built object never escapes). The
    /// compiler emits the N value expressions first, then this step pops
    /// them, creates the object on the pre-forked N-key shape, and adopts
    /// the fields in ONE map set (no per-key transition walk — the
    /// vector-free `adopt_vector_free_fields`). At most `INLINE_FIELDS`
    /// keys.
    ObjectFast {
        names: Box<[crux::AtomId]>,
    },
    ObjectInitName {
        name: crux::AtomId,
        set_name: bool,
        /// A shorthand property (`{ x }`): never the `__proto__` setter
        /// (Annex B.3.1).
        shorthand: bool,
    },
    ObjectInitComputed {
        set_name: bool,
    },
    /// Convert the computed key on top of the stack to a property key
    /// immediately after it evaluates — before the property's value evaluates
    /// (spec 13.2.5.5 step 1 vs 6.a: the key's coercion runs first, so a
    /// key whose `toString` mutates the value expression's inputs is
    /// observed).
    ObjectKeyToPropertyKey,
    ObjectMethodName {
        name: crux::AtomId,
        function: Function,
    },
    ObjectMethodComputed {
        function: Function,
    },
    ObjectAccessorName {
        name: crux::AtomId,
        get: bool,
        param: Option<BindingElement>,
        body: syntax::ast::Block,
        /// The whole `get name() { body }`, which is the accessor's
        /// `[[SourceText]]`; the AST node carries no span of its own.
        span: crux::Span,
    },
    ObjectAccessorComputed {
        get: bool,
        param: Option<BindingElement>,
        body: syntax::ast::Block,
        /// See `ObjectAccessorName`.
        span: crux::Span,
    },
    ObjectSpread,
    /// A string literal on the operand stack (a template literal's text when it
    /// has no substitutions).
    PushStr(JsString),
    /// Push the pooled literal at `CompiledBody::consts[index]` (a `Copy`
    /// `Value`). The pool is traced by the body, so a literal is boxed once per
    /// body (at compile time) instead of once per evaluation. Emitted for
    /// string literals behind the `SLAG_CONST_POOL` seam; [`Step::PushStr`]
    /// stays the fallback when the seam is off.
    PushConst(u32),
    /// A template substitution's `ToString` fence (spec 13.2.8.6), which runs
    /// in evaluation order so a coercion's side effect cannot be deferred past
    /// the next substitution's expression. A primitive whose `ToString` is
    /// side-effect free passes through unchanged — [`template_join`] spells it
    /// into the result buffer, so a `\`...${i}...\`` pays no intermediate box.
    TemplateSub,
    /// The fused assembly of a whole template literal (spec 13.2.8.6): the
    /// `quasis.len() - 1` substitution values below the top of the stack, in
    /// source order, are interleaved with `quasis` into ONE string allocated
    /// at its exact size. Replaces the per-substitution concat chain, which
    /// boxed an intermediate node per quasi and per substitution.
    TemplateJoin {
        quasis: Box<[JsString]>,
    },
    // ----- arguments -----
    /// Record the current argument-vector length: a call's arguments are
    /// appended after it and the call takes exactly the appended slice, so
    /// nested calls (an argument that is itself a call) keep their vectors
    /// separate.
    ArgsBase,
    ArgsPush,
    ArgsSpread,
    // ----- statements -----
    /// Create the block environment and instantiate its declarations.
    EnterBlock {
        decls: Vec<Stmt>,
    },
    /// Evaluate a function declaration: instantiate the closure and bind the
    /// hoisted name (spec 15.2.6, incl. the Annex B statement-position form).
    FunctionDecl {
        stmt: Box<Stmt>,
    },
    /// Initialize a top-level function declaration's certified binding at
    /// body entry (the declaration is hoisted — spec 10.2.11): instantiate
    /// the closure against the capture context and store it into the frame
    /// slot or capture-context slot the binding was allocated to. The
    /// declaration statement itself is then empty (15.2.6). `outer_chain` is
    /// the closure's enclosing certified context chain (see
    /// `CreateFunction`).
    FunctionDeclInit {
        name: crux::AtomId,
        function: Box<syntax::ast::Function>,
        frame_slot: Option<usize>,
        context_slot: Option<usize>,
        outer_chain: crate::function::OuterChain,
        /// Cut 28: the inherited per-iteration chain (see
        /// [`Step::CreateFunction`]); the declaration instantiates at body
        /// entry, before this body's own loops start.
        per_iteration_chain: crate::function::PerIterationChain,
    },
    /// Reset the statement-completion register to an empty completion (spec
    /// 6.2.2.3): the current statement's completion starts empty.
    ResetCompletion,
    /// UpdateEmpty with *undefined* (spec 6.2.2.4): the statement always
    /// completes normally, so an empty register becomes *undefined*.
    NormalizeCompletion,
    /// Enter a statement list (spec 14.2.1): save the enclosing list's
    /// completion state and start the new list empty.
    ListBegin,
    /// Leave a statement list: an empty list restores the enclosing list's
    /// state (UpdateEmpty of the statement list), a valued list keeps its
    /// value as the new accumulation.
    ListEnd,
    /// Save the statement-completion register before a `finally` block runs:
    /// the finally's statements must not clobber the completion of the
    /// statement whose control passes through it (spec 14.15.5). `handler`
    /// keys the pending-control snapshot taken at the same point, so the
    /// snapshot of an enclosing finally survives a nested finally whose own
    /// restore was skipped by an abrupt exit.
    SaveCompletion {
        handler: usize,
    },
    /// Restore the statement-completion register after a `finally` block
    /// completed normally (an abrupt finally replaces the completion anyway),
    /// along with the pending control saved for `handler`. A transfer inside
    /// the finally may override the pending it is draining (a `return`/`throw`)
    /// and then be contained again by a loop that lives inside the finally; the
    /// finally then still completes normally and must apply its saved B
    /// completion (spec 14.15.4 step 4).
    RestoreCompletion {
        handler: usize,
    },
    LeaveBlock,
    EnterTry {
        handler: usize,
    },
    Exit {
        after: usize,
    },
    CatchBind {
        param: Option<BindingPattern>,
        decls: Vec<Stmt>,
    },
    FinallyEnd,
    EnterWith,
    PerIteration {
        names: Vec<JsString>,
    },
    EnterLoopEnv {
        kind: VarDeclKind,
        decls: Vec<VarDeclarator>,
    },
    /// A for-in/for-of lexical head's temporary environment: the head names
    /// are uninitialized (in TDZ) while the RHS evaluates (spec 14.7.5.4 /
    /// 14.7.6.1).
    EnterIterTdzEnv {
        names: Vec<JsString>,
    },
    LeaveIterTdzEnv,
    /// Opens a for-in enumeration. `top`/`end` are the loop's step span, used
    /// to pop the state when a `break`/`continue` leaves the loop without
    /// exhausting it (`end` is the loop's break target, exclusive).
    ForInBegin {
        top: usize,
        end: usize,
    },
    /// Cut 35 slice 18: `back` is where a successful fetch continues — the
    /// do-while loop shape's body start (the certified paths) or the next
    /// step (the generic paths, matching the old fall-through).
    ForInNext {
        done: usize,
        back: usize,
    },
    ForInBind {
        left: ForBinding,
    },
    ForInRestore,
    ForOfBegin {
        top: usize,
        end: usize,
        /// The compiled fast-array cursor: `(array_slot, index_slot)`, two
        /// hidden frame slots the JIT's `for_of_begin` helper seeds with the
        /// dense-Array fast verdict and `ForOfNextBindLocal` advances inline
        /// (no per-element helper). `NO_FOR_OF_CURSOR` when the head has no
        /// fused bind, or the body is interpreted (it ignores the slots).
        cursor: (usize, usize),
    },
    ForOfNext {
        done: usize,
        back: usize,
    },
    /// The fused for-of protocol step + slot head bind (Cut 21): the
    /// element writes the frame slot directly — one less dispatch and no
    /// value-stack round-trip per element. The generic iterator path
    /// writes the slot the same way. `back` is the do-while body start
    /// (Cut 35 slice 18). `cursor` is the `ForOfBegin` fast cursor (see
    /// there); the compiled step advances it inline and only syncs the Vm
    /// entry (via a helper) on a decline.
    ForOfNextBindLocal {
        slot: usize,
        done: usize,
        back: usize,
        cursor: (usize, usize),
    },
    ForOfBind {
        left: ForBinding,
    },
    /// The fast `for-of` head bind for a simple `var` ident whose binding
    /// resolved to a frame slot (Cut 3) — the element is stored directly.
    ForOfBindLocal {
        slot: usize,
    },
    /// The fast `for-of` head bind for a simple `var` ident whose binding
    /// resolved to the global object — the element is stored via the global
    /// cell (mirroring `StoreGlobal`).
    ForOfBindGlobal {
        name: crux::AtomId,
    },
    ForOfRestore,
    ForOfClose,
    AsyncForOfBegin {
        top: usize,
        end: usize,
    },
    AsyncForOfNext,
    AsyncForOfTest {
        done: usize,
    },
    AsyncForOfBind {
        left: ForBinding,
    },
    AsyncForOfRestore,
    AsyncForOfClose,
    SwitchDisc,
    SwitchTest {
        case: usize,
    },
    SetCompletion,
    // ----- control flow -----
    Jump(usize),
    JumpIfFalse(usize),
    JumpIfTrue(usize),
    JumpIfFalseKeep(usize),
    JumpIfTrueKeep(usize),
    JumpIfNullishKeep(usize),
    JumpIfNotNullishKeep(usize),
    /// Fused loop test `slot <op> imm` (Cut 4): read the slot, abstract-compare
    /// against the constant, jump to `target` when the test is false — the
    /// arithmetic loop's `i < 1_000_000` (LoadLocal + BinaryImm + JumpIfFalse)
    /// becomes one step. The relational semantics are `apply_binary`'s, so the
    /// comparison is exactly what the general path computes.
    JumpIfLtImm {
        slot: usize,
        imm: f64,
        target: usize,
    },
    JumpIfLeImm {
        slot: usize,
        imm: f64,
        target: usize,
    },
    JumpIfGtImm {
        slot: usize,
        imm: f64,
        target: usize,
    },
    JumpIfGeImm {
        slot: usize,
        imm: f64,
        target: usize,
    },
    /// Fused strict-equality branch `slot === imm` (an `if (x === N)` /
    /// `while (x === N)` condition as ONE step instead of LoadLocal +
    /// BinaryImm + JumpIfFalse): read the slot, test it against the numeric
    /// literal with STRICT equality — a non-Number value is never strictly
    /// equal to a Number, so the test needs no coercion and no general
    /// evaluator — and jump to `target` when the test is FALSE (the family
    /// convention: `JumpIfLtImm` likewise jumps when `slot < imm` is
    /// false). Emitted only for a tdz-free frame-slot `var`.
    JumpIfEqImm {
        slot: usize,
        imm: f64,
        target: usize,
    },
    /// The `slot !== imm` sibling of [`Step::JumpIfEqImm`]: jump to
    /// `target` when `slot !== imm` is false (i.e. when the slot holds the
    /// Number `imm`).
    JumpIfNeqImm {
        slot: usize,
        imm: f64,
        target: usize,
    },
    /// The fused relational loop test with a fast-binding limit (`i < n`
    /// where `n` is a frame slot or declared global — the general path
    /// evaluates the limit every iteration, so the fused head re-reads it):
    /// read the counter slot and the limit binding, apply the abstract
    /// comparison, and jump to `target` when the test is false — exactly
    /// what `LoadLocal; LoadLocal/LoadGlobal; Binary; JumpIfFalse`
    /// computes. The literal-limit shapes use the `JumpIf*Imm` steps above;
    /// this step covers the non-literal limit (emitted only for a
    /// frame-slot counter, so the loop can never bail a new shape out of
    /// the JIT).
    JumpIfRelLimit {
        op: BinaryOp,
        slot: usize,
        limit: RelLimit,
        target: usize,
    },
    /// Gap-close M6 slice 2: the hoisted-loop guard. Pops the receiver (a
    /// TypedArray-length candidate the compiler pushed); when it is an
    /// IntegerIndexed object with no own `length` — the exact typed-array
    /// probe — pushes `Number(effective_length)` and falls through (the
    /// compiler stores it in a hidden frame slot and runs the loop against
    /// that hoisted limit: a call-free body cannot detach/resize/redefine
    /// the view, so the length is loop-invariant); otherwise jumps to
    /// `target`, the compiler's general per-iteration loop (unchanged
    /// semantics). Mirror of the runtime `typed_array_length` FFI probe.
    TypedArrayLengthHoist {
        target: usize,
    },
    /// LICM: the general loop-invariant member-read guard. Verifies every
    /// VALUE-operand slot holds a non-object primitive (objects/functions are
    /// the only operands whose coercion can re-enter user code, which could
    /// mutate a hoisted receiver) and probes each `reads` entry's
    /// `frame[recv_slot].name` through the data-only member-cell probe; on a
    /// full hit it stores the values in the hidden `hoist_slot`s and falls
    /// through, otherwise jumps to `target` (the compiler's general
    /// per-iteration loop, unchanged semantics). Every receiver is a frame
    /// slot the loop never writes and the body has no calls/member stores, so
    /// a data hit is loop-invariant; an accessor, a cold shape, or an object
    /// value misses. A read whose value feeds a hoisted invariant RHS carries
    /// the `strict` flag: its value must also not be a BigInt/Symbol, the two
    /// primitives whose coercion can throw, since that RHS is computed once in
    /// the preheader.
    HoistMemberGuard {
        reads: Vec<(usize, crux::AtomId, usize, bool)>,
        prim_slots: Vec<usize>,
        /// When true, `prim_slots` (and no reads) are checked to hold Numbers
        /// rather than merely non-object primitives — the RHS-hoist result
        /// guard that gates the raw-f64 num-slot reduction.
        numbers: bool,
        /// Slots that must hold an exact int32 Number — the guard that gates
        /// the int32 loop-accumulator plan for a hoisted read (the plan can
        /// only prove the hoisted slot `Int` if its value is in range, and a
        /// non-int value takes the read-hoisted copy instead). A NaN, a
        /// fractional value, or one outside `i32` fails the check, which is
        /// exactly what `ToInt32` cannot represent exactly.
        int_slots: Vec<usize>,
        target: usize,
    },
    /// LICM: the invariant-global read guard. Probes each global's data cell;
    /// on a hit with a non-object value stores it in the hidden slot and falls
    /// through, else jumps to `target` (the general loop). A loop with no
    /// calls and no writes to the global cannot change it, so a data hit is
    /// loop-invariant; the non-object check keeps any later per-iteration
    /// coercion from re-entering user code. `env` reads are `BindingLoc::Env`
    /// names (resolved through the env chain) and additionally require the
    /// body's globals to be unshadowed (the ctx's `globals_unshadowed`),
    /// mirroring the `LoadIdent` fast path.
    HoistGlobalGuard {
        reads: Vec<(crux::AtomId, usize)>,
        env: bool,
        target: usize,
    },
    // ----- top-level fast path (script-level bindings) -----
    /// Read a declared top-level `var`/function directly off the global
    /// object — the binding is guaranteed to exist (script instantiation
    /// created the property), so the env-chain resolve walk disappears.
    LoadGlobal {
        name: crux::AtomId,
    },
    /// Pop into a declared top-level `var` (a `var x = v` initializer or an
    /// assignment to `x`).
    StoreGlobal {
        name: crux::AtomId,
    },
    /// A certified script's sync-point flush (see
    /// [`Compiler::script_sync_point`]): write each assigned slot back to its
    /// global.
    ///
    /// This fuses the `LoadLocal` + `StoreGlobal` pair per name into one
    /// dispatch. A sync point sits inside the hot loop of any top-level script
    /// that calls something, so the pairs cost several dispatches per
    /// iteration; the fused step preserves the pair order (slot order) so an
    /// accessor on a global runs in the same sequence.
    ScriptGlobalFlush {
        pairs: Box<[(usize, crux::AtomId)]>,
    },
    /// The reload half of a sync point: read each declared name back into its
    /// frame slot (the callee may have assigned any of them through the global
    /// object), the `LoadGlobal` + `InitLocal` pair per name in one dispatch.
    ScriptGlobalReload {
        pairs: Box<[(usize, crux::AtomId)]>,
    },
    /// Resolve the target of a following `StoreIdent` before the RHS
    /// evaluates (spec 13.15.3 steps 1, 5): a `with` binding the RHS deletes
    /// must still be the PutValue target. The certified-body fast path skips
    /// the resolve when the runtime chain is unshadowed; a shadowed body keeps
    /// the pre-resolved reference for `StoreIdent` to pop and put.
    ResolveIdentStore {
        name: crux::AtomId,
    },
    /// Store the value on top into an environment-resolved binding, leaving
    /// the value as the expression result. Emitted only for a certified body
    /// (`Compiler::scope` is `Some`), where the scope analysis has excluded
    /// `with`/eval and the pre-resolved-reference rule cannot be observed. At
    /// run time the body's `globals_unshadowed` gate decides between the
    /// global store cell (the fast path) and the dynamic environment resolve.
    StoreIdent {
        name: crux::AtomId,
    },
    /// Apply `++`/`--` to a top-level `var`, pushing the result (old for
    /// postfix, new for prefix).
    UpdateGlobal {
        name: crux::AtomId,
        op: UpdateOp,
        prefix: bool,
    },
    /// Fused top-level `i++` in a value-discarding position (the `for`
    /// update): read, add 1, store, push nothing.
    IncGlobal {
        name: crux::AtomId,
    },
    /// Fused top-level `i--` in a value-discarding position.
    DecGlobal {
        name: crux::AtomId,
    },
    /// Fused top-level loop test `x <op> imm` (see `JumpIfLtImm`): the
    /// slot is a declared global var.
    JumpIfLtGlobalImm {
        name: crux::AtomId,
        imm: f64,
        target: usize,
    },
    JumpIfLeGlobalImm {
        name: crux::AtomId,
        imm: f64,
        target: usize,
    },
    JumpIfGtGlobalImm {
        name: crux::AtomId,
        imm: f64,
        target: usize,
    },
    JumpIfGeGlobalImm {
        name: crux::AtomId,
        imm: f64,
        target: usize,
    },
    /// The fused canonical loop's per-iteration head (Cut 15): `for (var i
    /// = INIT; i <op> LIMIT; i++/i--)` on a fast binding — the increment,
    /// the next test, and the back-jump run in one step (the body dispatches
    /// inline), replacing the `IncGlobal`+`JumpIfLtGlobalImm`+`Jump`
    /// sequence with a single dispatch. The loop's first test is the
    /// existing `JumpIfLtGlobalImm` before the body.
    FastLoopHead {
        var: FastLoopVar,
        op: BinaryOp,
        limit: RelLimit,
        inc: UpdateOp,
        /// Back to the body start when the test passes.
        body_start: usize,
        /// Continue at when the test fails.
        after: usize,
    },
    /// The fused canonical loop's counter prologue (Cut 17): load the
    /// binding's current value into the `Vm::loop_counter` field
    /// (`FastLoopVar::Counter` heads then work on it). Emitted once, after
    /// the loop init.
    FastLoopBind {
        var: FastLoopVar,
        /// Route B: the frame slot this loop keeps in `Vm::loop_num` (its f64
        /// form) for the loop's duration — `Some` only when the compile-time
        /// plan proved the slot Number at loop entry and its only in-loop
        /// reference is one arithmetic RMW ([`LeafOp::BinStoreNum`]).
        num: Option<usize>,
    },
    /// The fused canonical loop's counter epilogue (Cut 17): write the
    /// accumulator back to the binding. Emitted once at the loop exit — on
    /// the `end_label` path, so a `break` lands on it too (a mid-loop
    /// `continue` skips it; a `return`/uncaught throw leaves the frame
    /// dead, so the stale binding is unobservable).
    FastLoopStore {
        var: FastLoopVar,
        /// Route B: write the loop-carried `Vm::loop_num` back to this frame
        /// slot (the counterpart of `FastLoopBind`'s `num`).
        num: Option<usize>,
    },
    /// Seed the per-Vm string builder from `slot` (`Some`) before the loop;
    /// `None` is an inert placeholder for a loop the planner declined.
    /// Emitted immediately before
    /// `FastLoopBind`.
    BuilderBind {
        slot: Option<usize>,
    },
    /// Flush (materialize) the string builder back into `slot` after the
    /// loop. Emitted after `NormalizeCompletion`.
    BuilderStore {
        slot: Option<usize>,
    },
    /// Run a register-lowered loop body (Cut 35 slice 9): the ops address
    /// the current frame — the script's inline frame here (the leaf path
    /// uses the stack segment via `leaf_frame_base`) — with the
    /// accumulator as scratch. Since Cut 35 slice 21 the loop counter
    /// lives in the dedicated `Vm::loop_counter` field, so the body needs
    /// no save/restore or entry push. The body's transient stack use (a
    /// member store's pushed result) is truncated to the entry length; the
    /// completion is left untouched (the loop machinery owns the loop's
    /// completion).
    RunRegBody {
        ops: Box<[LeafOp]>,
    },
    /// Push the fused loop counter (the dedicated `Vm::loop_counter` field)
    /// onto the value stack: the body's redirected reads of the counter.
    PushAcc,
    /// Pop the value stack into the fused loop counter: the body's
    /// redirected `counter = expr` assignments.
    PopAcc,
    /// Increment the fused loop counter in place (no stack effect): the
    /// body's redirected statement-position `counter++` (the statement's
    /// `SetCompletion` discards the pushed old value, so `Update`
    /// compiles to `PushAcc; IncAcc`).
    IncAcc,
    /// Decrement the fused loop counter in place (see `IncAcc`).
    DecAcc,
    /// The certified body's capture context (Cut 3 continuation): push the
    /// value of the captured binding at `index` (the per-call declarative
    /// environment holds the bindings; a `None` value is the TDZ marker).
    /// `depth` is the static context-chain depth (0 = the body's own
    /// capture context; nested closure bodies resolve enclosing bodies'
    /// contexts through it), skipping per-iteration envs.
    LoadContextSlot {
        depth: usize,
        index: usize,
    },
    /// Pop into the captured binding at `depth`/`index` (an assignment: the
    /// current value must not be the TDZ marker, and an outer immutable
    /// binding throws).
    StoreContextSlot {
        depth: usize,
        index: usize,
    },
    /// Pop into the captured binding at `index` (the first write: no
    /// check).
    InitContextSlot {
        index: usize,
    },
    /// Read the captured binding at `depth`/`index`, apply `++`/`--`, store,
    /// and push the old (postfix) or new (prefix) value.
    UpdateContextSlot {
        depth: usize,
        index: usize,
        op: UpdateOp,
        prefix: bool,
    },
    /// Create the first per-iteration environment of a certified lexical
    /// for-head whose bindings a body closure captures (Cut 3
    /// continuation): fresh bindings initialized from the capture context's
    /// head slots, pushed on the env stack so the loop's exit/break
    /// `LeaveBlock` pops it. Later iterations re-use the env-path
    /// `PerIteration` step (floating envs; the stack top stays the first
    /// one).
    EnterPerIteration {
        names: Vec<JsString>,
    },
    /// Push the per-iteration binding at `depth` outers from the current
    /// per-iteration env (0 = this loop's env), slot `index` in that env's
    /// head-name layout.
    LoadPerIteration {
        depth: usize,
        index: usize,
    },
    /// Pop into the per-iteration binding at `depth`/`index` (see
    /// `LoadPerIteration`; the per-iteration bindings are always
    /// initialized by the fresh-copy machinery, so no TDZ check).
    StorePerIteration {
        depth: usize,
        index: usize,
    },
    /// Read the per-iteration binding at `depth`/`index`, apply `++`/`--`,
    /// store, and push the old (postfix) or new (prefix) value.
    UpdatePerIteration {
        depth: usize,
        index: usize,
        op: UpdateOp,
        prefix: bool,
    },
    /// Fill the body's `arguments` slot (Cut 3 continuation): build the
    /// arguments object from the call's arguments and store it into the
    /// frame slot. Emitted once at body entry. `mapped` is `Some(formals)`
    /// for a sloppy simple-param body — the mapped object aliases the
    /// formal parameters through the capture context — and `None` for the
    /// strict unmapped object.
    CreateArguments {
        slot: usize,
        mapped: Option<Vec<crux::AtomId>>,
    },
    /// A `break` statement: route through any pending finallys, then jump to
    /// `target` (spec 14.14.4).
    Break {
        target: usize,
    },
    /// A `continue` statement, routed through pending finallys.
    Continue {
        target: usize,
    },
    /// A function-call assignment target in sloppy code: the operands are
    /// evaluated, then PutValue on the call's value reference throws a
    /// ReferenceError (Annex B web-compat, spec 13.15.3 / 6.2.5.6).
    InvalidAssignmentTarget,
    Return,
    Throw {
        span: crux::Span,
    },
    // ----- suspension -----
    Yield {
        delegate: bool,
    },
    Await {
        span: crux::Span,
    },
    YieldStarBegin,
    YieldStarNext {
        done: usize,
    },
    YieldStarResume {
        loop_top: usize,
        done: usize,
        yield_at: usize,
    },
    // ----- async-generator `yield*` (the inner iterator's results are
    // promises; each step awaits them through the driver) -----
    AsyncYieldStarBegin,
    AsyncYieldStarNext {
        done: usize,
    },
    AsyncYieldStarInspect {
        done: usize,
    },
    AsyncYieldStarResume {
        loop_top: usize,
        done: usize,
        inspect: usize,
    },
    // ----- modules -----
    ImportCall {
        has_options: bool,
        phase: syntax::ast::ImportPhase,
    },
    ImportMeta,
    /// Defer building the body's `arguments` object (arguments/apply Phase 2):
    /// record the activation's argument values on the running execution
    /// context instead of materializing the object at entry. The legacy
    /// `Function.prototype.arguments` accessor materializes the exact object
    /// on demand. Emitted at body entry where `CreateArguments` would be; the
    /// qualified body never reads `arguments` as a value, so no frame slot is
    /// written.
    DeferArguments,
    /// A left-associative string/numeric `+` chain (`a + b + c` or longer):
    /// the `count` operands have already been evaluated left-to-right and sit
    /// on the stack (first operand deepest). The runtime applies the exact
    /// left-associative `+` semantics (ToPrimitive and ToString in order, the
    /// same numeric/BigInt rules) but builds the string result in ONE
    /// accumulation buffer instead of allocating an intermediate string per
    /// addition. A two-operand add stays `Step::Binary(Add)`.
    AddChain {
        count: u8,
    },
}

#[cfg(test)]
thread_local! {
    /// Number of `Step::trace` calls on this thread (regression counter for the
    /// per-body immutable edge cache).
    static STEP_TRACE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Trace for Step {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        #[cfg(test)]
        STEP_TRACE_COUNT.with(|count| count.set(count.get() + 1));
        match self {
            Step::Push(value) => value.trace(visit),
            Step::RegExpLiteral { pattern, flags } => {
                pattern.trace(visit);
                flags.trace(visit);
            }
            Step::PushStr(text) => text.trace(visit),
            Step::TemplateJoin { quasis } => {
                for quasi in quasis.iter() {
                    quasi.trace(visit);
                }
            }
            Step::CreateFunction {
                named: Some(name), ..
            }
            | Step::CreateArrow {
                named: Some(name), ..
            } => name.trace(visit),
            Step::PerIteration { names }
            | Step::EnterIterTdzEnv { names }
            | Step::EnterPerIteration { names } => names.trace(visit),
            Step::DestructureObjKey {
                key: crux::property::PropertyKey::Symbol(symbol),
            } => symbol.trace(visit),
            Step::DestructureObjRest { excluded } => {
                for key in excluded {
                    if let crux::property::PropertyKey::Symbol(symbol) = key {
                        symbol.trace(visit);
                    }
                }
            }
            // The register ops carry literal values (a `LoadConst`/`BinConst`
            // constant, a member store/read's `Const` key or value) that the
            // body must root — an unrooted box is collected under --gc-stress
            // mid-run (the `b['x'] = i` shape's key string read back as
            // garbage).
            Step::RunRegBody { ops } => {
                for op in ops.iter() {
                    trace_leaf_op_heaps(op, visit);
                }
            }
            _ => {}
        }
    }
}

/// Trace a register op's literal heap values (the bodies' `RegOperand::Const`
/// and `LoadConst`/`BinConst` constants — see [`Step::trace`]'s `RunRegBody`
/// arm).
fn trace_leaf_op_heaps(op: &LeafOp, visit: &mut dyn FnMut(GcAny)) {
    let operand = |operand: &RegOperand, visit: &mut dyn FnMut(GcAny)| {
        if let RegOperand::Const(value) = operand {
            value.trace(visit);
        }
    };
    match op {
        LeafOp::LoadConst(value) | LeafOp::BinConst { value, .. } => value.trace(visit),
        LeafOp::StoreMemberName { value, .. } => operand(value, visit),
        LeafOp::StoreMemberComputed { key, value } => {
            operand(key, visit);
            operand(value, visit);
        }
        LeafOp::StoreMemberComputedSlot { key, value, .. } => {
            operand(key, visit);
            operand(value, visit);
        }
        LeafOp::StoreMemberComputedLocal { key, .. } => operand(key, visit),
        LeafOp::CompoundMemberComputedLocal { key, rhs, .. } => {
            operand(key, visit);
            operand(rhs, visit);
        }
        LeafOp::CompoundMemberNameLocal { rhs, .. } => operand(rhs, visit),
        LeafOp::UpdateMemberComputedLocal { key, .. } => operand(key, visit),
        LeafOp::GetMemberComputed { key, .. } | LeafOp::GetMemberComputedLocal { key, .. } => {
            operand(key, visit);
        }
        _ => {}
    }
}

/// The right operand of a loop-carried Number slot's RMW
/// ([`LeafOp::BinStoreNum`]): the compiler collapses a recognized RHS chain
/// into the store op so the common reduction is ONE register op — the
/// interpreter's per-op dispatch is its dominant per-iteration cost.
#[derive(Debug, Clone, Copy)]
pub enum NumRhs {
    /// The accumulator — the general form, when the RHS was computed by the
    /// run's preceding ops.
    Acc,
    /// A Number literal (`s += 1`).
    Imm(f64),
    /// The fused loop counter, `Vm::loop_counter` (`s += i`).
    Counter,
    /// `counter op imm` (`s += i * 2`).
    CounterImm { op: BinaryOp, imm: f64 },
    /// `(counter op1 imm1) op2 imm2` (`s += i * 2 + 3`).
    CounterImm2 {
        op1: BinaryOp,
        imm1: f64,
        op2: BinaryOp,
        imm2: f64,
    },
    /// A guard-verified loop-invariant Number frame slot (the LICM RHS hoist,
    /// `s += HOISTED`): read as raw f64.
    Slot(usize),
}

/// The right operand of an int32 loop-carried slot's RMW
/// ([`LeafOp::BinStoreInt`]). A1 admits only a form the plan can prove holds an
/// int32 throughout the loop, so the wrapping i32 op needs no per-iteration
/// guard; A2 adds the proven-`Int` prefix form and the guarded counter.
#[derive(Debug, Clone, Copy)]
pub enum IntRhs {
    /// An int32 literal.
    Imm(i32),
    /// The fused loop counter, proven to stay in int32 range (an ascending
    /// loop to an int32-immediate limit from an int32 seed).
    Counter,
    /// The fused loop counter with a per-iteration exactness guard (A2): the
    /// plan could not prove it int32, so the engines convert it behind a range
    /// check and compute exactly outside it (the JIT falls to a slow block,
    /// the interpreter to `ToInt32` in f64).
    CounterChecked,
    /// `i32(counter) <bitwise> imm` for a proven-in-i32 counter — the
    /// `[LoadCounter, BinImm { bitwise, imm }]` prefix folded into the store.
    CounterBit { op: BinaryOp, imm: i32 },
    /// The right operand the body's leading ops already computed into the
    /// accumulator, proven `Int` by the register provenance pass (A2). The
    /// leading ops are kept in the register body and run before the RMW.
    Acc,
}

/// A register instruction for a *leaf* body (Cut 35 slice 1). The step path
/// round-trips the value stack for every expression; these ops target a
/// single accumulator (`Vm.acc`) plus the leaf's frame segment, capture
/// context, and (for per-iteration reads) lexical env directly, with no
/// stack traffic. A register body touches only those four state pieces, so
/// its inline run (`run_leaf_regs`) saves and restores a fraction of the
/// step path's fields. `lower_leaf_ops` emits these only for the
/// left-leaning straight-line shapes the hot leaf bodies produce — anything
/// else stays on the step path.
#[derive(Debug, Clone)]
pub enum LeafOp {
    /// acc = frame[slot]; the `tdz` bit mirrors `Step::LoadLocal`'s
    /// uninitialized-binding check (a `let`/`const` slot before its
    /// initializer).
    LoadReg { slot: usize, tdz: bool },
    /// acc = the leaf's capture-context slot, `depth` hops out from the
    /// leaf's `body_context` (0 = its own context; the whole-body lowering
    /// also admits an enclosing certified body's, which a `RunRegBody` loop
    /// body never carries).
    LoadContext { depth: u32, index: u32 },
    /// acc = the leaf's per-iteration slot (depth-0 `LoadPerIteration`).
    LoadPerIter { index: usize },
    /// acc = the accumulator-loop counter (Cut 35 slice 16/21: a body's
    /// `Step::PushAcc` read lowers to a direct read of the dedicated
    /// `Vm::loop_counter` field — no entry push since slice 21).
    LoadCounter,
    /// acc = value.
    LoadConst(Value),
    /// acc = acc op frame[slot], with the number-number inline
    /// `Step::BinaryImm` mirrors.
    BinReg {
        op: BinaryOp,
        slot: usize,
        tdz: bool,
    },
    /// Append the accumulator's string value to the per-Vm builder owning
    /// `slot` (the planner rewrites the loop body's sole
    /// `BinStoreReg { op: Add, slot }` into this). When the
    /// operands are not both strings, falls back to the exact generic
    /// `slot = slot + acc` (materializing the builder first).
    BuilderAppend { slot: usize },
    /// acc = the code-unit length of the string the builder owning `slot` is
    /// accumulating (the planner rewrites an in-loop `slot.length` read into
    /// this). While the builder is enabled the frame slot still holds the seed
    /// (unmaterialized), so a real `.length` read would see the seed's length;
    /// this serves the live cursor length instead. When the builder is not
    /// owning the slot (disabled / a nested loop), it falls back to the exact
    /// `get_member_name(slot_value, length)`.
    BuilderLength { slot: usize },
    /// acc = acc op context[depth][slot].
    BinContext {
        op: BinaryOp,
        depth: u32,
        index: u32,
    },
    /// acc = acc op per-iteration[slot].
    BinPerIter { op: BinaryOp, index: usize },
    /// acc = acc op imm (the `Step::BinaryImm` number-number inline).
    BinImm { op: BinaryOp, imm: f64 },
    /// acc = acc op value.
    BinConst { op: BinaryOp, value: Value },
    /// acc = frame[slot] op imm (Cut 35 slice 14: the fused `LoadReg` +
    /// `BinImm` for a frame-slot left operand — one dispatch, skipping the
    /// intermediate accumulator write). The `tdz` bit mirrors `LoadReg`'s
    /// uninitialized-binding check before the read.
    BinImmLocal {
        op: BinaryOp,
        slot: usize,
        tdz: bool,
        imm: f64,
    },
    /// acc = context[index] op frame[slot] (Cut 35 slice 14: the fused
    /// `LoadContext` + `BinReg` for a captured left and a frame-slot right
    /// — one dispatch). Runs the context-transparent env walk like
    /// `LoadContext` and the `tdz` check like `BinReg`.
    BinCtxReg {
        op: BinaryOp,
        depth: u32,
        index: usize,
        slot: usize,
        tdz: bool,
    },
    /// frame[slot] = acc; the `tdz` bit mirrors `Step::StoreLocal`'s
    /// assignment-to-uninitialized check.
    StoreReg { slot: usize, tdz: bool },
    /// Write `value` onto the object in the accumulator under `name` (the
    /// plain-assign member store, `Step::AssignMemberName` with a plain
    /// `=`): runs `assign_member`, which can trigger a setter — the same
    /// agent-side machinery the step path invokes (the pushed result is
    /// discarded by the frame truncate).
    StoreMemberName {
        name: crux::AtomId,
        value: RegOperand,
    },
    /// Write the accumulator onto the `name` property of the object in
    /// frame `object_slot` (the plain member store of a computed value to
    /// a frame-slot object, and the store half of the register-lowered
    /// binary compound member assign): runs `assign_member` like
    /// `StoreMemberName`, but the object is read from the slot at store
    /// time so the value can stay in the accumulator — the object load
    /// never clobbers it. The lowering emits it only for `tdz=false`
    /// slots, the late-read contract (`BinLeftReg`): nothing in the
    /// straight-line run writes the slot between its original evaluation
    /// and the store.
    StoreMemberNameLocal {
        object_slot: usize,
        name: crux::AtomId,
    },
    /// One member read-modify-write on a frame-slot object: `o.x op= v` and
    /// the explicit `o.x = o.x <bop> v` both lower to `[GetMemberNameLocal,
    /// Bin*, StoreMemberNameLocal]`, which this op collapses into one
    /// dispatch. The receiver is captured before the read (the step path
    /// captures the reference before the RHS evaluates) and reused for the
    /// store, which is sound because a `tdz=false` frame slot cannot be
    /// written by user code — a getter cannot reach the body's own frame —
    /// so the read and the write observe the same object. `op` is the
    /// already-resolved binary combine (so `o.x = o.x < 5` fuses too) and
    /// `rhs` a stable operand (`Reg`/`Const`, never a second computed value).
    CompoundMemberNameLocal {
        object_slot: usize,
        name: crux::AtomId,
        op: BinaryOp,
        rhs: RegOperand,
    },
    /// Write `value` onto the object in the accumulator under the computed
    /// `key` (the plain-assign computed member store, `Step::AssignMemberComputed`
    /// with a plain `=`): the shared `assign_computed_plain` fast-array and
    /// property-key machinery. Neither operand may be `Acc` — the object
    /// load would clobber it.
    StoreMemberComputed { key: RegOperand, value: RegOperand },
    /// Write `value` onto the computed `key` property of the object in frame
    /// `object_slot` — the plain computed member store whose receiver is a
    /// frame slot and whose key and value are both direct operands. Fuses the
    /// `LoadReg` + `StoreMemberComputed` pair the `a[l++] = v` / `a[i] = v`
    /// shapes otherwise lower to: the object is captured before the key/value
    /// operands resolve, exactly as the separate object load did, so the one
    /// op is observably identical (a key/value operand that writes the object
    /// slot cannot change what was already captured). The lowering emits it
    /// only for a `tdz=false` frame-slot object.
    StoreMemberComputedSlot {
        object_slot: usize,
        key: RegOperand,
        value: RegOperand,
    },
    /// Write the accumulator onto the computed `key` property of the object
    /// in frame `object_slot`, resolving the key operand at store time (the
    /// computed counterpart of `StoreMemberNameLocal`: the store of a
    /// computed value with the object in a frame slot — e.g.
    /// `o[k] = o[k] + 1`, where the value was computed after the
    /// reference). The engine's plain computed store defers the target
    /// key's ToPropertyKey to the store, so this re-derivation matches the
    /// step path exactly. The lowering emits it only for a `tdz=false`
    /// frame-slot object and a `Reg`/`Const` key (the late-read contract).
    StoreMemberComputedLocal { object_slot: usize, key: RegOperand },
    /// The register form of a statement-position computed member compound
    /// (`o[k] op= v`): the object is a frame slot and the key a
    /// `Reg`/`Const` operand. Converts the key ONCE inside the op and
    /// shares it between the read and the write (spec 13.15.3 — the step
    /// path's `GetMemberComputedKeep` converts an object key before the
    /// read and hands the write the converted key; a separate store op
    /// re-deriving an object key would re-run its ToPropertyKey). Reads
    /// the old value
    /// (member-cell probed), applies the compound to the RHS value (a
    /// caller-resolved pure operand, stable across the read), and stores
    /// through the same key.
    CompoundMemberComputedLocal {
        object_slot: usize,
        key: RegOperand,
        op: AssignOp,
        rhs: RegOperand,
    },
    /// The register form of a statement-position computed member update
    /// (`o[k]++` / `o[k]--`): the same once-converted-key contract;
    /// applies the ToNumeric update to the read value and stores.
    UpdateMemberComputedLocal {
        object_slot: usize,
        key: RegOperand,
        op: syntax::ast::UpdateOp,
    },
    /// The register form of a statement-position LOCAL update (`l++` /
    /// `++l` / `l--` as a statement — the result is discarded by the
    /// trailing `SetCompletion`): reads the frame slot, applies the
    /// ToNumeric update (`update_value` — number case inline f64 ±1), and
    /// stores the new value, pushing nothing. The `tdz` bit mirrors
    /// `StoreReg`'s assignment-time uninitialized check.
    UpdateReg {
        slot: usize,
        tdz: bool,
        op: syntax::ast::UpdateOp,
    },
    /// acc = the accumulator object's `name` property (the named member
    /// read, `Step::GetMemberName`): the shared `get_member_name` nullish
    /// check + member-cell cache machinery.
    GetMemberName { name: crux::AtomId },
    /// acc = the accumulator object's `key` property (the computed member
    /// read, `Step::GetMemberComputed`): the shared `get_member_computed`
    /// fast-array and property-key machinery. The key may not be `Acc` —
    /// the object load would clobber it.
    GetMemberComputed { key: RegOperand },
    /// acc = the frame slot's `name` property (Cut 35 slice 10: the fused
    /// `LoadLocal` + `GetMemberName` for a frame-slot object — one dispatch
    /// against the slot, skipping the separate load). The `tdz` bit mirrors
    /// `LoadReg`'s uninitialized-binding check before the read.
    GetMemberNameLocal {
        object_slot: usize,
        tdz: bool,
        name: crux::AtomId,
    },
    /// acc = the frame slot's `key` property (the fused `LoadLocal` +
    /// `GetMemberComputed` for a frame-slot object). The key is a direct
    /// operand (`Reg`/`Ctx`/`PerIter`/`Const`) — a computed or spilled key
    /// is rejected by the lowering.
    GetMemberComputedLocal {
        object_slot: usize,
        tdz: bool,
        key: RegOperand,
    },
    /// Push the accumulator onto the value stack (Cut 35 slice 10): a body
    /// with more live values than the single accumulator can hold spills the
    /// accumulator's value, reuses the accumulator, and pops the spilled
    /// value back via `BinAccPop`. The push/pop pairs balance inside the
    /// body; every caller truncates the stack on completion or error.
    PushAcc,
    /// Push the frame slot's value onto the value stack — the argument
    /// materialization in front of a register-lane call. Unlike a
    /// `LoadReg` + `PushAcc` pair it leaves the accumulator alone, so a live
    /// accumulator value under the argument list survives; `tdz` mirrors
    /// `LoadLocal`'s uninitialized-binding check.
    PushReg { slot: usize, tdz: bool },
    /// acc = `frame[callee_slot](argc stack values)` — the register form of
    /// `Step::CallFastSlot`. The step form leaves its result on the value
    /// stack for the next step to consume; the register form lands it in the
    /// accumulator, so the rest of the run continues without a dispatch.
    ///
    /// The call runs to completion inside the op. A run has no resume point,
    /// so a withdrawn activation (`PendingCall`) cannot be handed to the
    /// driver the way a call step's is — the driver would resume at the next
    /// step and drop the rest of the run — and is performed in place instead.
    CallFastSlot {
        callee_slot: usize,
        argc: u8,
        span: crux::Span,
    },
    /// acc = `(this, callee)(argc stack values)` — the register form of
    /// `Step::CallFast`: the receiver and callee are the two stack values
    /// under the arguments (a method call's `this`/`o.m` pair, or
    /// `undefined`/callee for a plain call whose callee is not a frame slot
    /// or global). Same result contract and completion discipline as
    /// [`LeafOp::CallFastSlot`].
    CallFast {
        argc: u8,
        direct_eval: bool,
        span: crux::Span,
    },
    /// acc = `name(argc stack values)` — the register form of
    /// `Step::CallFastIdent`: the callee resolves through the environment
    /// (a script global's callee from inside a function body takes this
    /// shape), the receiver is `undefined`. `env_constant` mirrors the
    /// body's own flag for the warmed global-value-cell read; a segmented
    /// loop-body run does not know it yet and passes `false` (the full
    /// resolve, never a wrong binding). Same completion discipline as
    /// [`LeafOp::CallFastSlot`].
    CallFastIdent {
        name: crux::AtomId,
        argc: u8,
        env_constant: bool,
        span: crux::Span,
    },
    /// acc = pop() op acc — the spilled left operand combined with the
    /// accumulator right operand (a body that spilled the first operand of
    /// a binary while computing the second).
    BinAccPop { op: BinaryOp },
    /// acc = the accumulator's `++`/`--` update value (the statement-position
    /// member update, `o.x++`): applies `update_value` semantics —
    /// ToNumeric, then ±1 — NOT the binary `+`/`-` (a non-numeric string
    /// would concatenate, not increment). The number case is the inline
    /// f64 ±1; anything else falls to the general `update_value`.
    UpdateAcc { op: syntax::ast::UpdateOp },
    /// acc = frame[slot] op acc — a frame-slot left operand combined with
    /// the accumulator right operand. The slot is read at the combine,
    /// after the accumulator value was computed; that is safe only for
    /// `tdz=false` slots, because a member read's getters cannot reach the
    /// body's own frame slots and the accepted shapes write no slot between
    /// the load and the combine (the lowering rejects `tdz=true` slots).
    BinLeftReg { op: BinaryOp, slot: usize },
    /// acc = frame[slot] op acc; frame[slot] = acc — the fused tail of a
    /// statement-position local compound (`s op= <rhs>` / `s = s op <rhs>`
    /// whose RHS resolved into the accumulator): the `[BinLeftReg,
    /// StoreReg]` pair in one dispatch. The slot value is copied before the
    /// combine (the same late-read discipline as `BinLeftReg` — a coercion
    /// side effect that writes the slot cannot change the left operand),
    /// and the write-back skips the `tdz` check (the lowering only fuses
    /// the `tdz=false` slot shape, where the pair's `StoreReg` had none).
    BinStoreReg { op: BinaryOp, slot: usize },
    /// Route B: `loop_num = loop_num op <rhs>; acc = Number(loop_num)` — the
    /// loop-carried Number slot's RMW, kept in `Vm::loop_num` (f64) for the
    /// loop's duration instead of the frame. The compile-time plan proved both
    /// operands are Numbers, so no coercion or tag check is needed; the frame
    /// slot is written back by the loop's `Step::FastLoopStore`. `slot` names
    /// the binding (the JIT maps it to its register; the interpreter uses the
    /// single `Vm::loop_num`).
    BinStoreNum {
        op: BinaryOp,
        slot: usize,
        rhs: NumRhs,
    },
    /// `loop_num = (i32(loop_num) op rhs) & mask`; the int32 counterpart of
    /// [`LeafOp::BinStoreNum`]. The plan proved the rhs and the seed are int32,
    /// so the wrapping op is exactly the spec's `ToInt32(slot op rhs)`; `mask`
    /// is the source's trailing truncation (`| 0` is `-1`, `& m` is `m`). The
    /// accumulator stays an int32-valued f64 in `Vm::loop_num` (the same
    /// register), so the bind and store paths are shared with the Number lane.
    BinStoreInt {
        op: BinaryOp,
        slot: usize,
        rhs: IntRhs,
        mask: i32,
    },
    /// `acc = i64(acc) % divisor` for a nonzero constant divisor and an
    /// accumulator the register provenance pass proved integral. The spec's
    /// `fmod` equals the truncated integer remainder for integral operands
    /// (taking the dividend's sign), so the JIT can use an `srem` behind a lone
    /// `|acc| < 2^63` range guard, dropping the `%` lowering's per-operand
    /// integrality checks; the interpreter stays exact.
    BinRemConst { divisor: i32 },
    /// Complete with `Completion::Return(acc)`.
    ReturnAcc,
    /// Jump to `target` (an index into the op array). Control flow inside a
    /// register program, so a whole certified body can be one `RunRegBody`
    /// instead of straight-line fragments around dispatched `Step`s.
    Jump(usize),
    /// Branch to `target` when the accumulator is falsy (`ToBoolean` false).
    JumpIfFalsy(usize),
}

/// A `try` region's handler: the covered ranges and the catch/finally
/// targets (step indices).
#[derive(Debug, Clone, Copy)]
pub struct Handler {
    pub start: usize,
    pub try_end: usize,
    pub catch: Option<CatchHandler>,
    pub finally: Option<usize>,
    /// The step after the finally's `FinallyEnd`, so the finally's own range is
    /// `[finally, finally_end)`. A control transfer (or a catch) inside that
    /// range is still inside the finally: it leaves the finally's evaluation
    /// running, which then completes normally and still applies whatever
    /// completion the finally was entered for.
    pub finally_end: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct CatchHandler {
    pub start: usize,
    pub end: usize,
}

/// The compile-time binding layout of a fast-path function body (Cut 3):
/// params and `var` bindings get fixed frame slots, so identifier ops emit
/// `LoadLocal`/`StoreLocal` instead of a runtime environment-chain walk. The
/// body compiles with `scope = Some` only when the scope analysis certified
/// it (simple params, no closures/eval/with/`this`/`arguments`/`new.target`/
/// `super`, no lexical block declarations) — otherwise `CompiledBody.scope`
/// is `None` and the body uses the environment machinery unchanged.
#[derive(Debug, Clone)]
pub struct ScopeInfo {
    /// Total frame slots for named bindings. Params occupy slots `0..arity`
    /// (in source order), `var` bindings follow in first-declaration order.
    pub frame_size: usize,
    /// The parameter count: `setup_frame` copies only this many arguments
    /// (extra call arguments are ignored per spec 10.2.11 — copying by
    /// `frame_size` would let them land in `var` slots).
    pub arity: usize,
    /// Binding name → frame slot.
    pub slots: HashMap<crux::AtomId, usize>,
    /// Per-slot: `StoreLocal` must TDZ-check the current value (a `let`/
    /// `const` binding — the slice's params/`var`s are all false).
    pub tdz_store: Vec<bool>,
    /// Keyed by a declarator's span: the scratch frame slot a SHADOWING
    /// declaration's value goes to instead of the flat map's slot for its name.
    /// The shadowing binding is left unbound (the scan drops it when nothing
    /// resolves to it), so its initializer must not overwrite the live binding
    /// the flat map still points at.
    pub shadow_slots: HashMap<(u32, u32), usize>,
    /// The spans of the scopes (a `Block`'s, a `switch` statement's, a catch
    /// body's) that reference one of their own bindings before its
    /// declaration. The frame arms those slots once at entry, so the compiled
    /// block emits `ResetTdz` at its entry: a re-entered block (a loop body,
    /// a `switch` case, a catch) throws on the TDZ read again instead of
    /// reading the value the previous execution left behind.
    pub tdz_reset_scopes: HashSet<(u32, u32)>,
    /// The catch parameters left unbound for the same reason: binding one would
    /// clobber the shadowed binding's slot, so `CatchBind` — the interpreter's
    /// arm and the JIT's `catch_bind` helper — skips the write.
    pub shadowed_catch_params: HashSet<crux::AtomId>,
    /// Cut 3 continuation (closure capture): the body's captured bindings
    /// — read/written by closures the body creates — live in a per-call
    /// declarative environment (the capture context) instead of the frame,
    /// so the closures can reach them after the call returns. The
    /// following four are in lockstep, in context-slot order:
    pub context_names: Vec<crux::AtomId>,
    /// `true` when the context binding starts in the TDZ (a captured
    /// `let`/`const`; a captured `var` starts `undefined`).
    pub context_tdz: Vec<bool>,
    /// `true` for a captured `const` (the context binding is immutable).
    pub context_const: Vec<bool>,
    /// The parameter position a captured param's value comes from (the
    /// context binding is initialized with the call argument), or `None`
    /// for a declared binding.
    pub context_param: Vec<Option<usize>>,
    /// Binding name → context slot (mirrors `context_names`).
    pub context_slots: HashMap<crux::AtomId, usize>,
    /// The capture context's shared names table, built on the body's first call.
    /// The names and their flags are fixed for the body, so every activation's
    /// record points at this one table; rebuilding it per call cost an arena
    /// box, a `Vec` allocation and a name lookup per captured binding, on every
    /// call of every body that captures anything (~2/3 of the capture
    /// context's cost, measured on a one-capture body).
    pub context_names_shared: std::cell::Cell<Option<Handle<EnvNames>>>,
    /// The frame slot holding the body's `arguments` object (Cut 3
    /// continuation): `Some` when the body references `arguments` — the
    /// certified call fills it at entry. Arrow bodies (lexical `arguments`)
    /// stay on the env path.
    pub arguments_slot: Option<usize>,
    /// Cut 3 continuation (mapped arguments slice): the formal parameter
    /// names of a sloppy simple-param body observing `arguments` — `Some`
    /// when the body gets the mapped arguments object (every param is
    /// captured, so the object's accessors and the body's
    /// `LoadContextSlot`s share the capture-context bindings). `None` for
    /// strict unmapped and non-arguments bodies.
    pub arguments_formals: Option<Vec<crux::AtomId>>,
    /// Whether the body's `arguments` object can be deferred: every reference
    /// to it is the argArray operand of a qualified `X.apply(thisArg,
    /// arguments)` site, so the body emits `Step::DeferArguments` instead of
    /// `Step::CreateArguments` and each site emits `ApplyKind::OwnArguments`.
    pub deferred_arguments: bool,
    /// The frame slot holding the body's `this` value (Cut 3 continuation):
    /// `Some` when a non-arrow body references `this` — the certified call
    /// fills it with the OrdinaryCallBindThis result. Arrow bodies (lexical
    /// `this`) stay on the env path.
    pub this_slot: Option<usize>,
    /// Tasklist 2.3: the capture-context slot holding this body's `this`
    /// value when an arrow created here references `this` — `Some` for a
    /// non-arrow body whose arrows capture its lexical `this` (the certified
    /// entry stores the this slot into the context; the arrows read it
    /// through the context chain). The slot carries the reserved
    /// [`captured_this_atom`] binding.
    pub captured_this: Option<usize>,
    /// Cut 35 slice 23: whether the frame is exactly the parameters, all
    /// present and never assigned — the frame holds only simple params
    /// (`frame_size == arity`, no `this`/`arguments`/`var` slots) and no
    /// statement assigns a param. A register leaf with this flag can read
    /// its args straight from the caller's frame slots at a fused call
    /// site (no argument push, no aliased stack region); `StoreReg` to a
    /// param is impossible, so the aliased region is read-only.
    pub args_alias: bool,
    /// Cut 6 first slice (Annex B): the body's block-level function
    /// declarations, in declaration order. Each binds a block-scoped
    /// binding in `block_slot` (initialized with the instantiated closure
    /// at block entry — 14.2.3, no TDZ) and, when the hoist applies, the
    /// function-scoped var binding in `var_slot` (created initialized to
    /// `undefined` if absent at block entry; the declaration statement
    /// copies the block binding's current value into it — B.3.3.3).
    /// `var_slot` is `None` for a declaration with no hoist (a strict body,
    /// an async/generator declaration, or a
    /// top-level-lexical/parameter/enclosing-lexical conflict — B.3.3.4):
    /// it is block-scoped only. `span` pairs each entry with its
    /// `FunctionDecl` statement during compilation.
    pub annex_b: Vec<AnnexBFunction>,
    /// Cut 6 continuation (Annex B): the body's statement-position function
    /// declarations (`if (x) function f() {}`), which the hoist applies to.
    /// The statement instantiates the closure into the hoisted var
    /// binding's slot — the env path's transient block environment is
    /// unobservable, so no block binding exists. A dead declaration (a
    /// parameter or lexical conflict, or an async/generator form) is not
    /// listed: it compiles to nothing. `span` pairs each entry with its
    /// `FunctionDecl` statement.
    pub statement_fns: Vec<AnnexBStatementFn>,
}

/// An Annex B block-level function declaration in a certified body (Cut 6
/// first slice): see [`ScopeInfo::annex_b`].
#[derive(Debug, Clone)]
pub struct AnnexBFunction {
    pub name: crux::AtomId,
    pub span: crux::Span,
    pub function: Box<syntax::ast::Function>,
    pub block_slot: usize,
    pub var_slot: Option<usize>,
}

/// An Annex B statement-position function declaration in a certified body
/// (Cut 6 continuation): see [`ScopeInfo::statement_fns`].
#[derive(Debug, Clone)]
pub struct AnnexBStatementFn {
    pub name: crux::AtomId,
    pub span: crux::Span,
    pub frame_slot: Option<usize>,
    pub context_slot: Option<usize>,
}

impl ScopeInfo {
    /// The frame slot of a binding, when this body's analysis covers it.
    pub(crate) fn slot_of(&self, name: crux::AtomId) -> Option<usize> {
        self.slots.get(&name).copied()
    }

    /// The capture-context slot of a binding (Cut 3 continuation): the
    /// per-call declarative environment's index, when a closure in the body
    /// captures it.
    pub(crate) fn context_of(&self, name: crux::AtomId) -> Option<usize> {
        self.context_slots.get(&name).copied()
    }

    /// The body's capture context (Cut 3 continuation): a declarative
    /// environment holding the captured bindings (order = `context_names`),
    /// outer = the function's [[Environment]]. Captured params initialize
    /// with the call arguments; captured `var`s start `undefined`; captured
    /// `let`/`const` start in the TDZ. `None` when the body captures
    /// nothing (the certified call keeps the plain closure env).
    ///
    /// The record is fixed-shape: the values are a run inside its own arena
    /// slot and the names/flags are one table, so every context-slot step is
    /// an indexed load.
    pub fn new_body_context(
        &self,
        outer: &EnvRef,
        args: &[Value],
    ) -> Result<Option<EnvRef>, JsError> {
        if self.context_names.is_empty() {
            return Ok(None);
        }
        let shared = match self.context_names_shared.get() {
            Some(shared) => shared,
            None => {
                let entries: Vec<SlotName> = (0..self.context_names.len())
                    .map(|index| SlotName {
                        name: crux::lookup(self.context_names[index]),
                        mutable: !self.context_const[index],
                        strict: self.context_const[index],
                    })
                    .collect();
                let shared = Handle::new(EnvNames::fixed(entries));
                self.context_names_shared.set(Some(shared));
                shared
            }
        };
        let value_at = |index: usize| match self.context_param[index] {
            Some(position) => args.get(position).copied().unwrap_or(Value::Undefined),
            None if !self.context_tdz[index] => Value::Undefined,
            None => Value::uninitialized(),
        };
        Ok(Some(crate::env::new_fixed_environment(
            Some(*outer),
            shared,
            value_at,
        )))
    }
}

/// A compiled resumable function body.
#[derive(Debug, Clone)]
pub struct CompiledBody {
    pub steps: Vec<Step>,
    /// The per-body constant pool: literals referenced by [`Step::PushConst`].
    /// Traced by [`Trace for CompiledBody`], so each box lives as long as the
    /// body does (the interpreter pushes the pooled `Value`; the JIT embeds its
    /// bits). Empty unless the body contains pooled literals.
    pub consts: Vec<Value>,
    /// The registration site id (`Function::body_site`): the shared body's
    /// identity. Cached here so the compile path can label and filter the CLIF
    /// dump (`JIT_DUMP_SITE`); `0` for a script/eval body, which is never a
    /// callee and has no site.
    pub body_site: u64,
    /// The source text this body was compiled from, as the engine's own
    /// identity for it (`.notes/chromium-facade.md` section 14.4): a
    /// breakpoint names one of these, so two scripts whose offsets happen to
    /// coincide cannot cross-trigger. `None` for a body whose text the host
    /// never identified (a direct eval's, a synthesized one).
    pub script: std::cell::Cell<Option<u64>>,
    pub handlers: Vec<Handler>,
    pub strict: bool,
    /// The fast-path frame layout, when the scope analysis certified the
    /// body (see [`ScopeInfo`]). `None` = the environment-machinery path.
    pub scope: Option<ScopeInfo>,
    /// Whether the body's `lexical_env` never changes during its run: a
    /// certified body's blocks contribute no env (every lexical declaration
    /// is a frame slot), its for-of/for-in heads bind direct slots/contexts
    /// (a captured lexical head opens the per-iteration env machinery, so
    /// those bodies are not env-constant), and it has no
    /// `with`/`try`/`switch`/`using`, so the dispatch loop's per-step
    /// context-env sync is a no-op and can be skipped.
    pub env_constant: bool,
    /// Cut 25: whether the certified body is a *leaf* — no calls, no
    /// closure creation, no reference/environment/iterator machinery, no
    /// sloppy mapped `arguments` — so a call to it can run in place on the
    /// CALLER's Vm (no execution-context push, no pool round-trip, no frame
    /// re-alloc): `do_call_fast` inlines it when the caller's shared stacks
    /// are empty. A leaf cannot recurse (it contains no calls), so the
    /// flat save/restore of the few fields it touches is safe. See
    /// `.notes/archive/perf/perf.md` Cut 25.
    pub leaf: bool,
    /// Cut 28: whether the leaf reads captured per-iteration heads — its
    /// steps contain `LoadPerIteration`/`StorePerIteration`/
    /// `UpdatePerIteration`, which resolve against the leaf's own
    /// `lexical_env`. The inline run sets `lexical_env` to the leaf's env
    /// for the duration only when this is true (the common leaf never
    /// touches the caller's env).
    pub leaf_needs_env: bool,
    /// Cut 30: whether the leaf reads an environment at all — any
    /// context-slot step (`LoadContextSlot` etc. resolve `body_context`)
    /// or per-iteration step (`leaf_needs_env`). A leaf with neither never
    /// touches `body_context`/`lexical_env`, so the inline run skips the
    /// body-context creation and the save/restore of both fields.
    pub leaf_uses_env: bool,
    /// Cut 35 slice 1: the register form of this leaf body, when every step
    /// lowered to a [`LeafOp`] (`None` = run the step path). A register body
    /// touches only `acc`, the frame segment, and the env fields, so its
    /// inline run is both faster to dispatch and cheaper to save/restore.
    pub leaf_ops: Option<Box<[LeafOp]>>,
    /// The register form of a NON-leaf certified body, when every step lowered
    /// (`None` = run the step path). The interpreter runs it as one program
    /// (`run_body_segment`) instead of dispatching every step, and a call op
    /// suspends to the driver instead of nesting. The body's `steps` stay
    /// intact: the JIT, `--print-bytecode`, and the handler table are built on
    /// them, and a body with handlers is never lowered here.
    pub reg_ops: Option<Box<[LeafOp]>>,
    /// The certified top-level fast path (script-level bindings): the
    /// declared `var`/function names a script reads and writes directly on
    /// the global object, skipping the env-chain walk. `None` = the
    /// environment-machinery path (modules, eval bodies, uncertified
    /// scripts). Keyed by `AtomId` like `script_assigned`: the names are
    /// already interned atoms, so a `String` key would make every identifier
    /// resolution allocate a `String` just to probe the set.
    pub script_globals: Option<HashSet<crux::AtomId>>,
    /// The JIT's compiled-info pointer for this body: `0` = not yet looked
    /// up, `1` = known non-compilable, otherwise a `*const
    /// crate::jit::JitCompiledInfo` owned by the installed jit cache. The
    /// cache clears it when the entry is evicted (before the compiled code
    /// is freed), so a set pointer is always valid; the JIT's call paths
    /// set it on the first lookup so a hot call skips the cache
    /// consultation entirely.
    pub jit_info: std::cell::Cell<usize>,
    /// How many times this body's compiled code has deopted. A deopt means a
    /// speculation in the compiled code was wrong, so the cache rebuilds the
    /// body with the typer's read guards off on the next consult: the same
    /// guard cannot strand the run twice (`scratch/row/h7`).
    pub deopt_retries: std::cell::Cell<u32>,
    /// The number of JIT consultations this body received while below the
    /// promotion thresholds (saturating). Shared across every `Rc` clone of
    /// the body (the per-site closures of one body), so the consult counts
    /// aggregate.
    pub jit_calls: std::cell::Cell<u32>,
    /// Executed-work estimate used to earn a compile (saturating). Each
    /// consult contributes the body's straight-line step count and every
    /// interpreted loop back-edge contributes one more, so a body that runs a
    /// long loop inside a single call accumulates work even though its
    /// consult count stays at one. A body compiles once this reaches the
    /// work threshold (or the consult count reaches its floor); a body that
    /// runs briefly stays interpreted, which is what keeps a program made of
    /// thousands of one-shot bodies from paying a Cranelift compile each.
    pub jit_work: std::cell::Cell<u32>,
    /// Whether a background compile for this body is in flight
    /// (`SLAG_JIT_ASYNC`): `lookup_info` sets it when the cache returns the
    /// deferred sentinel and clears it once the body is installed or refused,
    /// so the per-compile diagnostics log the launch once and not every poll.
    pub jit_deferred: std::cell::Cell<bool>,
    /// How many times this body has been evicted from the JIT cache. A body
    /// that lost its slot has to earn a recompilation the way a straight-line
    /// body earns its first one — otherwise a body used once per frame is
    /// recompiled on every frame once a program's working set exceeds the
    /// cache, and a small body compiles in ~0.4ms, which is a frame's budget.
    pub jit_evictions: std::cell::Cell<u32>,
    /// How many times this body's compiled code has been entered since the
    /// eviction policy last decayed the counters (saturating). The cache
    /// cannot observe a warm call on its own — once `jit_info` holds a
    /// pointer the call path never consults the cache again — so a policy
    /// keyed on the cache's own last-touch clock would order entries by
    /// *last compiled* and evict exactly the bodies that have been running
    /// longest. The compiled path bumps this counter instead, and the cache
    /// halves every live entry's counter once per full turnover, so the
    /// victim is the entry nothing has entered since the previous decay (see
    /// `JitCache::evict_if_needed`).
    pub jit_used: std::cell::Cell<u32>,
    /// The distinct names this body reads through the env chain
    /// (`Step::LoadIdent`), in first-use order. [`Vm::global_reads_are_
    /// unshadowed`] walks the body's chain once per run to check that none of
    /// them is bound by an intervening record: a `LoadIdent` may be served
    /// from the global-value cell, and that cell is shared BY NAME across
    /// bodies, so the check has to be per name. Empty when the body reads no
    /// global through the chain.
    pub ident_names: Vec<crux::AtomId>,
    /// Whether the body contains a loop (see [`body_has_loop`]). Retained for
    /// introspection and tests; tier-up no longer keys on it for functions —
    /// executed work ([`CompiledBody::jit_work`]) decides, so a body with a
    /// short loop can stay interpreted while a loop-less body that runs long
    /// enough promotes.
    pub has_loop: bool,
    /// Whether this is a script/module top-level body. Such a body is entered
    /// once and runs the program's top-level loops, so it has no second call
    /// in which to earn a compile from executed work: it keeps the
    /// compile-on-first-consult rule (bounded to one compile per script).
    pub is_script: bool,
    /// M10: whether the body contains a `Step::CallApply` site. The JIT's
    /// per-run context snapshots the realm's `apply`/`call` intrinsic bits
    /// only for such bodies (the snapshot costs a realm + intrinsics read
    /// per run, which every other compiled run would otherwise pay).
    pub has_call_apply: bool,
    /// Whether the body contains a `Step::CallIntrinsic` site. The JIT's
    /// per-run context snapshots the realm's intrinsic identity bits only for
    /// such bodies.
    pub has_call_intrinsic: bool,
    /// The body's maximum value-stack depth above its entry stack pointer, in
    /// slots (see [`max_stack_usage`]). Computed once at compile time so the
    /// JIT can size its working area and the interpreter can bound an
    /// activation's stack growth without recomputing it per call.
    pub max_stack: usize,
    /// C3: the cached `(nested_call_eligible, touches_semantic_control,
    /// has_tail_frame_replacement)` verdict the interpreter's nested-call carve
    /// consults (all are pure functions of the step list, so they are computed
    /// once instead of scanned per call).
    pub nested_gate: std::cell::Cell<Option<(bool, bool, bool)>>,
    /// The construct mirror of [`nested_gate`](Self::nested_gate): the same
    /// tuple computed with [`nested_construct_eligible`](Self::nested_construct_eligible)
    /// (which admits `Step::SuperCall`, a derived constructor's `super()`).
    /// Class constructors never reach the plain-call lanes, so the two verdicts
    /// stay separate caches instead of sharing one.
    pub construct_gate: std::cell::Cell<Option<(bool, bool, bool)>>,
    /// Cached `same_stack_eligible` verdict: the gate is a pure function of the
    /// step list (`env_constant` and `scope` are fixed at compile time), and it
    /// is consulted on every withdrawn call to this body. Recomputing it means
    /// three full step scans per call — hundreds of nanoseconds per recursive
    /// call on a hot body.
    pub same_stack_gate: std::cell::Cell<Option<bool>>,
    /// Cached `certified_callee_eligible` verdict. The certified lane asks on
    /// every call it dispatches, and the gate is four step scans over a pure
    /// function of the step list — 20% of a non-leaf call's cost measured
    /// (`scratch/iso/c4`, 2026-11-13).
    pub certified_gate: std::cell::Cell<Option<bool>>,
    /// Cached `self_call_eligible` verdict. Like `certified_gate`, the gate is a
    /// step scan over the immutable body; the self-call lane asked it on every
    /// call.
    pub self_gate: std::cell::Cell<Option<bool>>,
    /// Stage O: the per-site feedback store (`.notes/archive/perf/optimizing-tier-plan.md`),
    /// keyed by step index. Allocated lazily and only when the probe
    /// The per-body feedback store (`SLAG_FEEDBACK`). Allocated on the first
    /// write, so a default build allocates nothing.
    pub feedback: std::cell::RefCell<Option<crate::feedback::Feedback>>,
    /// S7: the per-step monomorphic-callee record the **compiled** certified lane
    /// fills (`crate::jit::certified_call`). The interpreter's [`feedback`] store
    /// cannot serve an eagerly compiled body — it never runs interpreted — so the
    /// lane records its own monomorphism here, and the body is recompiled once a
    /// site is warm. Allocated on the first offer, and only while the trial
    /// inliner is armed (`SLAG_INLINE`).
    pub spec: std::cell::RefCell<Option<Box<[crate::feedback::SpecCell]>>>,
    /// The re-specialization generation: `JitCache` treats an entry built from a
    /// different value as stale and rebuilds it (with the now-warm site map).
    /// Nonzero also means "already re-specialized", which bounds a body to one
    /// extra compile.
    pub respec: std::cell::Cell<u32>,
    /// The call step whose warmth armed the rebuild (`u32::MAX` = none). The
    /// rebuild is only worth its compile when that site is one the splice can
    /// actually take — a body whose warm site is refused would pay a whole
    /// second compile for a cold splice (`richards` measured -3.8% that way).
    pub respec_step: std::cell::Cell<u32>,
    /// Observations left before this body stops recording call sites. A body
    /// with no monomorphic site would otherwise pay the `offer_spec_call` check
    /// on every certified-lane call forever. 512 per step leaves a hot site
    /// ample room to reach `SPEC_REBUILD_HITS` across a multi-step body; a
    /// one-step body is bounded below that threshold by this budget, which is
    /// the conservative direction (the extra compile stays off the smallest
    /// callers).
    pub spec_budget: std::cell::Cell<u32>,
    /// Set when a warm site this body's register-tier code served is one the
    /// splice can take: the rebuild must then compile in the optimizing tier
    /// (only it can splice), so [`prefer_register_tier`](crate::jit) stops
    /// routing this body there. Sticky — the body stays optimizing-tier for
    /// the rest of its life, including a later deopt rebuild.
    pub force_opt: std::cell::Cell<bool>,
}

impl CompiledBody {
    /// The per-call observation budget for [`CompiledBody::offer_spec_call`]:
    /// 512 per step, so a hot site still reaches `SPEC_REBUILD_HITS` across a
    /// multi-step body while a body with none stops paying the check early.
    /// The budget is a second, conservative bound on re-specialization: a
    /// one-step body never reaches a threshold above 512.
    fn spec_budget_for(steps: usize) -> u32 {
        (steps.max(1) as u32).saturating_mul(512)
    }

    /// G21: whether a call to this body may take the runtime's compiled
    /// self-call fast path (`crate::jit::call_slow`). When the callee IS the
    /// running closure, the call runs this body's machine code directly with
    /// a nested frame carved from `vm.stack`, instead of re-entering the
    /// interpreter's call machinery (`ordinary_call` -> `run_compiled_body`)
    /// for every recursion level.
    ///
    /// The gate is deliberately conservative: the nested activation must be
    /// self-contained, sharing the caller's environment and control state.
    /// - No `this` slot, `arguments` slot, or per-call capture context: the
    ///   nested run reuses the caller's environment, so a body that reads
    ///   `this`/`arguments` or builds a fresh capture context would be wrong.
    /// - No for-in/for-of, destructuring, or suspension: their unwind / close /
    ///   resume machinery spans one activation, and only the top frame is saved
    ///   on suspension. A `try` stays excluded too: the self lane does not
    ///   isolate the caller's control state (the certified lane does).
    /// - No `CallApply` (a direct-eval callee must run in the caller's env).
    /// - No step that replaces the activation's frame: a tail call
    ///   (`tail_prepare_ordinary` swaps `Vm`'s frame/context and sets
    ///   `ctx.tail`, which the self path does not resume).
    ///
    /// Everything else falls back to `call_slow`'s interpreter path.
    pub(crate) fn self_call_eligible(&self) -> bool {
        if let Some(verdict) = self.self_gate.get() {
            return verdict;
        }
        let verdict = self.compute_self_call_eligible();
        self.self_gate.set(Some(verdict));
        verdict
    }

    fn compute_self_call_eligible(&self) -> bool {
        let Some(scope) = self.scope.as_ref() else {
            return false;
        };
        if self.has_call_apply
            || !scope.context_names.is_empty()
            || scope.arguments_slot.is_some()
            || scope.this_slot.is_some()
        {
            return false;
        }
        !self.has_shared_vm_step_hazard()
    }

    /// The certified-callee lane's gate. It is the self gate **minus** the
    /// `this` and `arguments` requirements — the lane binds
    /// `OrdinaryCallBindThis` into the frame's `this` slot (a method, or a plain
    /// function that reads `this`, is runnable) and sets `Vm::call_args` for an
    /// unmapped-`arguments` body — and **plus** the steps that read the
    /// *running context's* `this` binding or home object, which a lane run does
    /// not install: every `super` step and `ThisValue` (whose reader,
    /// `Vm::vm_this_binding`, walks the current `ExecutionContext`; a plain
    /// `this` read in a certified body is a frame-slot load, not `ThisValue`,
    /// so it stays eligible).
    pub(crate) fn certified_callee_eligible(&self) -> bool {
        if let Some(verdict) = self.certified_gate.get() {
            return verdict;
        }
        let verdict = self.compute_certified_callee_eligible();
        self.certified_gate.set(Some(verdict));
        verdict
    }

    fn compute_certified_callee_eligible(&self) -> bool {
        let Some(scope) = self.scope.as_ref() else {
            return false;
        };
        if self.has_call_apply || !scope.context_names.is_empty() {
            return false;
        }
        if self.has_certified_lane_step_hazard() {
            return false;
        }
        // `arguments`: only the unmapped (strict) object, which reads just
        // `Vm::call_args` — the lane sets that for the run (see
        // `certified_call_inline`). The mapped (sloppy) form aliases the
        // parameter bindings through per-name accessors over the callee's
        // *capture context*, which the lane does not build (and whose names
        // would make `context_names` non-empty anyway).
        if self.steps.iter().any(|step| {
            matches!(
                step,
                Step::CreateArguments {
                    mapped: Some(_),
                    ..
                }
            )
        }) {
            return false;
        }
        !self.steps.iter().any(|step| {
            matches!(
                step,
                Step::ThisValue
                    | Step::GetSuperName { .. }
                    | Step::GetSuperComputed
                    | Step::GetSuperKeyComputed
                    | Step::GetSuperComputedKeep
                    | Step::GetSuperBase
                    | Step::SuperThisCheck
                    | Step::AssignSuperName { .. }
                    | Step::AssignSuperComputed { .. }
                    | Step::ResolveSuperRefName { .. }
                    | Step::ResolveSuperRefComputed
                    | Step::UpdateSuperName { .. }
                    | Step::UpdateSuperComputed { .. }
                    | Step::DeleteSuper
            )
        })
    }

    /// The steps the self-call lane may not run: they drive machinery whose
    /// state spans one activation, or they replace the activation's frame. A
    /// `TailCall*` calls `tail_prepare_ordinary` (swapping `vm`'s frame/context
    /// and setting `ctx.tail`), a `try` body's frames live on the shared
    /// `Vm::try_stack`, the argument-vector steps build or consume `Vm::args`
    /// (an `ArgsSpread` over a user iterator can leave it half-built across a
    /// re-entry), and `TailTaggedTemplate`/`SuperCall` are tail/constructor
    /// forms the lane cannot install. `CreateArguments` is deliberately
    /// absent: the self gate refuses it via `arguments_slot`, and the
    /// certified-callee gate admits only the unmapped (strict) form, whose
    /// object reads `Vm::call_args`, which the lane sets. `DeferArguments` is a
    /// deliberate hazard: it records the deferred state on the *running
    /// context*, which a leaf/inline lane run does not own.
    ///
    /// The certified-callee lane isolates the caller's control state and its
    /// argument vector, so it uses the narrower
    /// [`has_certified_lane_step_hazard`](Self::has_certified_lane_step_hazard).
    fn has_shared_vm_step_hazard(&self) -> bool {
        self.has_lane_step_hazard(false)
    }

    /// [`has_shared_vm_step_hazard`](Self::has_shared_vm_step_hazard) minus the
    /// classes the certified lane isolates: a `try` body (its frames are
    /// parked with the caller's control state and the leftovers cleared) and
    /// the `Vm::args` builders/consumers (`save_scratch_init`'s watermark
    /// unwinds them). Refusing these cost every function with a `try` or a cold
    /// `throw new Error(...)` its call lane entirely — one never-taken step,
    /// ~12x the call (`.notes/archive/perf/perf.md`, 2026-10-20).
    fn has_certified_lane_step_hazard(&self) -> bool {
        self.has_lane_step_hazard(true)
    }

    fn has_lane_step_hazard(&self, isolated: bool) -> bool {
        self.steps.iter().any(|step| {
            if isolated
                && matches!(
                    step,
                    Step::EnterTry { .. }
                        | Step::ArgsBase
                        | Step::ArgsPush
                        | Step::ArgsSpread
                        | Step::Call { .. }
                        | Step::Construct { .. }
                        | Step::TaggedTemplate(_)
                )
            {
                return false;
            }
            // `ConstructFast` carries its arguments on the value stack, not in
            // `Vm::args`, so it adds no shared-Vm argument hazard (the same
            // admission `CallFast` gets).
            matches!(
                step,
                Step::DeferArguments
                    | Step::EnterTry { .. }
                    | Step::ForInBegin { .. }
                    | Step::ForInNext { .. }
                    | Step::ForOfBegin { .. }
                    | Step::ForOfNext { .. }
                    | Step::ForOfNextBindLocal { .. }
                    | Step::AsyncForOfBegin { .. }
                    | Step::AsyncForOfNext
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
                    | Step::DestructureObjEnd
                    | Step::Yield { .. }
                    | Step::Await { .. }
                    | Step::NewTarget
                    | Step::TailCallFast { .. }
                    | Step::TailCall { .. }
                    | Step::TailCallFastGlobal { .. }
                    | Step::TailCallFastSlot { .. }
                    | Step::TailCallSelf { .. }
                    | Step::TailCallSelfCheck { .. }
                    | Step::TailCallSelfVector
                    | Step::TailCallSelfCheckVector
                    | Step::ArgsBase
                    | Step::ArgsPush
                    | Step::ArgsSpread
                    | Step::Call { .. }
                    | Step::Construct { .. }
                    | Step::TaggedTemplate(_)
                    | Step::TailTaggedTemplate(_)
                    | Step::SuperCall
            )
        })
    }

    /// C3a: whether the body can leave a *semantically scanned* control stack
    /// (`try_stack`/for-in/for-of/destructure/yield-star/disposal) populated —
    /// the stacks a nested run must start empty and can leave dangling on an
    /// abrupt exit. The `*Next`/`*Close` steps only run after their
    /// `*Begin`/`EnterTry`, so those cover every producer. A body with none of
    /// them only pushes the LIFO `list_stack` (any block), which the
    /// control-free fast path of `Vm::run_certified_call_nested` clears in one
    /// step instead of parking ~twenty stacks.
    pub(crate) fn touches_semantic_control(&self) -> bool {
        self.steps.iter().any(|step| {
            matches!(
                step,
                Step::EnterTry { .. }
                    | Step::ForInBegin { .. }
                    | Step::ForOfBegin { .. }
                    | Step::AsyncForOfBegin { .. }
                    | Step::DestructureBegin
                    | Step::Yield { .. }
                    | Step::Await { .. }
            )
        })
    }

    /// Whether the body contains a tail-call step that replaces the running
    /// frame (`TailCall*`, `TailTaggedTemplate`). A nested activation running
    /// such a body records a preserve-floor so its tail frame replacement
    /// keeps the caller's suspended state; the same-stack lane keeps excluding
    /// these bodies because its parked caller frames live on the shared stacks
    /// the replacement resets.
    pub(crate) fn has_tail_frame_replacement(&self) -> bool {
        self.steps.iter().any(|step| {
            matches!(
                step,
                Step::TailCallFast { .. }
                    | Step::TailCall { .. }
                    | Step::TailCallFastGlobal { .. }
                    | Step::TailCallFastSlot { .. }
                    | Step::TailCallSelf { .. }
                    | Step::TailCallSelfCheck { .. }
                    | Step::TailCallSelfVector
                    | Step::TailCallSelfCheckVector
                    | Step::TailTaggedTemplate(_)
            )
        })
    }

    /// C3a: whether the body may run as a nested interpreter activation on the
    /// caller's own `Vm` (the withdrawn interpreter call, `complete_call`, and
    /// the JIT's general nested lane). Unlike the compiled lanes'
    /// `has_shared_vm_step_hazard`, the nested run isolates the caller's full
    /// control state (a watermark/clear, not the lane's narrowed env-only
    /// save), so the control-flow steps (`try`/for-in/for-of/destructure) and
    /// the `Vm::args` vector call builders (`save_scratch_init`'s watermark
    /// unwinds them) are admissible. Tail-call bodies are admitted too: the lane
    /// records a preserve-floor so `tail_prepare_ordinary`/self-rebind reset
    /// only this activation and keep the caller's suspended state. Excluded
    /// are only the steps that build a constructor frame (`SuperCall`) or
    /// suspend (a resumable body is refused by the caller's record gate as
    /// well).
    pub(crate) fn nested_call_eligible(&self) -> bool {
        !self.steps.iter().any(|step| {
            matches!(
                step,
                Step::SuperCall | Step::Yield { .. } | Step::Await { .. }
            )
        })
    }

    /// The construct counterpart of [`nested_call_eligible`](Self::nested_call_eligible):
    /// a derived constructor's body runs on the caller's `Vm` too, and its
    /// `Step::SuperCall` builds `this` through the activation's FunctionEnv on
    /// that shared Vm. Only the suspend steps stay excluded (a resumable body
    /// cannot run on the caller's Vm).
    pub(crate) fn nested_construct_eligible(&self) -> bool {
        !self
            .steps
            .iter()
            .any(|step| matches!(step, Step::Yield { .. } | Step::Await { .. }))
    }

    /// Whether a call to this body can run as a same-stack interpreter frame:
    /// the driver enters it in the same `run_inner_impl` loop, with the
    /// caller's activation state parked on [`Vm::inline_calls`], instead of a
    /// nested `run_inner` activation (which is a Rust recursion).
    ///
    /// The requirements are what make the frame pop exact:
    /// - `env_constant` — `lexical_env` is fixed for the run (the per-step
    ///   context sync is skipped and no per-iteration env can replace the one
    ///   installed at entry);
    /// - `nested_call_eligible` and no tail-call frame replacement — a nested
    ///   activation admits tail bodies by keeping the caller's state below a
    ///   preserve-floor, but a same-stack frame parks the caller on the shared
    ///   stacks the replacement resets, and `SuperCall`/suspend stay excluded;
    /// - no semantic control — `try`/for-in/for-of/destructure/yield/await
    ///   leave the shared control stacks populated, which the pop would have to
    ///   park and swap instead of clearing;
    /// - no `using` binding — the pop skips `dispose_env_resources`, which is
    ///   exact only when the body binds no disposable.
    pub(crate) fn same_stack_eligible(&self) -> bool {
        if let Some(verdict) = self.same_stack_gate.get() {
            return verdict;
        }
        let verdict = self.env_constant
            && self.nested_call_eligible()
            && !self.has_tail_frame_replacement()
            && !self.touches_semantic_control()
            && !self
                .steps
                .iter()
                .any(|step| matches!(step, Step::UsingInit { .. }));
        self.same_stack_gate.set(Some(verdict));
        verdict
    }

    /// Offer the certified lane's observation that call step `step` invoked
    /// `callee`. Returns whether this observation crossed
    /// [`crate::feedback::SPEC_REBUILD_HITS`], in which case the caller must
    /// invalidate this body's compiled entry so it is rebuilt with the now-warm
    /// site map. A body re-specializes at most once (nonzero `respec`), and a
    /// run with the trial inliner off records nothing.
    pub(crate) fn offer_spec_call(&self, step: usize, callee: Value) -> bool {
        // The steady state of a body that will never arm is one load and a
        // branch: its budget is spent, so check that before anything else.
        let budget = self.spec_budget.get();
        if budget == 0 || self.respec.get() != 0 {
            return false;
        }
        if !crate::feedback::inliner_wanted() {
            self.spec_budget.set(0);
            return false;
        }
        self.spec_budget.set(if budget == u32::MAX {
            Self::spec_budget_for(self.steps.len())
        } else {
            budget - 1
        });
        let mut slot = self.spec.borrow_mut();
        let cells = slot.get_or_insert_with(|| {
            vec![crate::feedback::SpecCell::default(); self.steps.len()].into_boxed_slice()
        });
        let Some(cell) = cells.get_mut(step) else {
            return false;
        };
        let threshold = crate::feedback::spec_rebuild_hits_for(self.steps.len());
        if cell.observe(callee, threshold) {
            self.respec.set(1);
            self.respec_step.set(step as u32);
            return true;
        }
        false
    }

    /// Stage O count probe: record the member read at step `ip` whose receiver
    /// had object map id `map` (`0` = a receiver with no speculatable shape).
    /// A no-op unless the probe is enabled; the store is allocated on the first
    /// write, and a site that has turned generic is frozen (no further writes).
    pub(crate) fn record_member_read(&self, ip: usize, map: u64) {
        use crate::feedback::Observed;
        if !crate::feedback::enabled() {
            return;
        }
        let mut slot = self.feedback.borrow_mut();
        let store = slot.get_or_insert_with(|| crate::feedback::Feedback::new(self.steps.len()));
        let Some(site) = store.member_read(ip) else {
            return;
        };
        let observed = site.observe(map);
        match observed {
            Observed::Repeat | Observed::NewMap | Observed::Overflow => {
                crate::feedback::record_write();
            }
            // A frozen or shapeless read writes nothing.
            Observed::Shapeless | Observed::Frozen => return,
        }
        match observed {
            // A second distinct shape means a monomorphic guard built from the
            // first would have to retire.
            Observed::NewMap if site.distinct_maps() == 2 => crate::feedback::record_polymorphic(),
            Observed::Overflow => crate::feedback::record_generic(),
            _ => {}
        }
    }

    /// C0 value-type probe: record that the member read at step `ip` produced a
    /// value of type `is_number` (a `Double` vs anything else). This is a
    /// separate seam (`SLAG_MEMBER_TYPE_FEEDBACK`) with its own lazily allocated
    /// store: a run that records no map shapes still records value types, and
    /// vice versa. It answers "would a typed read pay?" before any lowering
    /// consumes the note.
    pub(crate) fn record_member_read_type(&self, ip: usize, is_number: bool) {
        if !crate::feedback::type_feedback_enabled() {
            return;
        }
        let mut slot = self.feedback.borrow_mut();
        let store = slot.get_or_insert_with(|| crate::feedback::Feedback::new(self.steps.len()));
        if let Some(site) = store.member_read(ip) {
            site.observe_value(is_number);
        }
    }

    /// I5a count probe: record the call at step `ip` whose callee's encoded
    /// `Value` bits are `callee`. A no-op unless the probe is enabled; the store
    /// is allocated on the first write, and a site that has turned generic is
    /// frozen (no further writes). `certified`/`steps` describe the callee's
    /// compiled body when it has one (`steps` is `0` otherwise).
    pub(crate) fn record_call(
        &self,
        ip: usize,
        identity: u64,
        function_id: u64,
        callee: Value,
        certified: bool,
        steps: u32,
    ) {
        let mut slot = self.feedback.borrow_mut();
        let store = slot.get_or_insert_with(|| crate::feedback::Feedback::new(self.steps.len()));
        let Some(site) = store.call_site(ip) else {
            return;
        };
        let observed = site.observe(identity, function_id, callee);
        crate::feedback::record_call(observed, site.distinct_callees(), certified, steps);
    }

    /// Fast path for a call site already monomorphically specialized on this
    /// exact function: the observation can only be a repeat, which bumps the
    /// site's hit count and leaves every other field (the recorded body
    /// identity, distinct-callee count, `first_callee` root) unchanged; the
    /// per-call statistics atomics are diagnostic-only, so they are skipped
    /// unless `SLAG_FEEDBACK` is on. Returns false when the full observation
    /// (with its callee-body lookup) is needed.
    pub(crate) fn record_repeat_call(&self, ip: usize, callee: &Value) -> bool {
        if crate::feedback::enabled() {
            return false;
        }
        let Some(function) = callee.as_function() else {
            return false;
        };
        let Ok(mut slot) = self.feedback.try_borrow_mut() else {
            return false;
        };
        let Some(store) = slot.as_mut() else {
            return false;
        };
        store.repeat_call(ip, function.id(), *callee)
    }
}

/// The identity of a `CompiledBody`'s immutable heap-edge set: the allocation
/// address of its first non-empty immutable vector (`steps`, then `consts`,
/// then `reg_ops`). A live body's `Vec`/`Box` allocation address is unique
/// while it lives, survives moving the body value, and is released only after
/// [`Drop for CompiledBody`] removes the cache entry; an all-empty body has no
/// edges and shares key `0` harmlessly.
fn compiled_body_edge_key(body: &CompiledBody) -> usize {
    if !body.steps.is_empty() {
        body.steps.as_ptr() as usize
    } else if !body.consts.is_empty() {
        body.consts.as_ptr() as usize
    } else if let Some(ops) = body.reg_ops.as_deref()
        && !ops.is_empty()
    {
        ops.as_ptr() as usize
    } else {
        0
    }
}

/// Shared per-root-walk set of `CompiledBody` `Rc` identities already
/// traced. Every closure record from one declaration site and the per-site
/// body cache name the same `Rc<CompiledBody>`, so tracing the same body's
/// immutable edge set once per root walk is equivalent (root multiplicity is
/// not meaningful to marking).
pub(crate) type TracedBodies =
    std::collections::HashSet<usize, std::hash::BuildHasherDefault<crux::heap::FxHasher>>;

/// Trace `body` once per `seen` set; a repeated `Rc` is skipped.
#[inline]
pub(crate) fn trace_body_once(
    body: &std::rc::Rc<CompiledBody>,
    seen: &mut TracedBodies,
    visit: &mut dyn FnMut(GcAny),
) {
    if seen.insert(std::rc::Rc::as_ptr(body) as usize) {
        body.trace(visit);
    }
}

type BodyEdgeMap = std::collections::HashMap<
    usize,
    std::rc::Rc<[usize]>,
    std::hash::BuildHasherDefault<crux::heap::FxHasher>,
>;

thread_local! {
    /// Lazily collected heap-edge addresses per immutable compiled body (see
    /// [`compiled_body_edge_key`]). Thread-local because the GC heap and every
    /// `CompiledBody` are single-threaded (`Rc`), and the entry is removed on
    /// the body's drop so a later body reusing the allocation address starts
    /// fresh.
    static BODY_EDGE_CACHE: std::cell::RefCell<BodyEdgeMap> =
        std::cell::RefCell::new(std::collections::HashMap::default());
}

impl Drop for CompiledBody {
    fn drop(&mut self) {
        let key = compiled_body_edge_key(self);
        let _ = BODY_EDGE_CACHE.try_with(|cache| {
            if let Ok(mut map) = cache.try_borrow_mut() {
                map.remove(&key);
            } else {
                // The trace path only borrows this cell for a lookup/clone and
                // drops the guard before emitting edges, so dropping a body
                // while it is borrowed is impossible; fail loudly in debug
                // builds if a future path breaks that invariant (the stale
                // key would otherwise survive).
                debug_assert!(
                    false,
                    "CompiledBody dropped while BODY_EDGE_CACHE is borrowed"
                );
            }
        });
    }
}

/// Trace a body's immutable vectors directly (uncached), the exact edge set
/// [`CompiledBody::trace`]'s cache stores.
fn trace_compiled_body_immutable(body: &CompiledBody, visit: &mut dyn FnMut(GcAny)) {
    body.steps.trace(visit);
    // The per-body constant pool is the only edge that keeps a pooled
    // literal's box alive: a `Step::PushConst` holds an index, not the value.
    body.consts.trace(visit);
    // The whole-body program's constants are the same `Value`s its steps
    // carry, but trace them where the program actually lives: a run holds no
    // other edge to the op array.
    if let Some(ops) = body.reg_ops.as_deref() {
        for op in ops {
            trace_leaf_op_heaps(op, visit);
        }
    }
}

impl Trace for CompiledBody {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        // `steps`, `consts`, and `reg_ops` are immutable after compilation, so
        // their heap edges are collected once and then only revisited by
        // address. This is exactly the set `Step`/`Value`/`LeafOp` tracing
        // would emit (deduplicated: marking is set semantics).
        let key = compiled_body_edge_key(self);
        // `try_with`/`try_borrow`: during TLS teardown the cache is gone, and
        // a re-entrant borrow must never panic a trace; both fall back to the
        // direct (uncached) walk.
        let cached = BODY_EDGE_CACHE.try_with(|cache| {
            cache
                .try_borrow()
                .ok()
                .and_then(|map| map.get(&key).cloned())
        });
        match cached {
            Ok(Some(edges)) => {
                for &addr in edges.iter() {
                    visit(GcAny::from_addr(addr));
                }
            }
            Ok(None) => {
                let mut collected: Vec<usize> = Vec::new();
                {
                    let mut collect = |any: GcAny| collected.push(any.addr());
                    trace_compiled_body_immutable(self, &mut collect);
                }
                collected.sort_unstable();
                collected.dedup();
                let edges: std::rc::Rc<[usize]> = collected.into();
                let _ = BODY_EDGE_CACHE.try_with(|cache| {
                    if let Ok(mut map) = cache.try_borrow_mut() {
                        map.insert(key, std::rc::Rc::clone(&edges));
                    }
                });
                for &addr in edges.iter() {
                    visit(GcAny::from_addr(addr));
                }
            }
            Err(_) => trace_compiled_body_immutable(self, visit),
        }
        // The capture context's shared names table is allocated on the body's
        // first call and reused by every activation, so the body's cache is the
        // only edge that keeps it alive.
        if let Some(scope) = self.scope.as_ref()
            && let Some(shared) = scope.context_names_shared.get()
        {
            shared.trace(visit);
        }
        // A call site retains its first callee as a `Value` so the callee
        // function (and thus its box) stays alive: compiled `Op::GuardCallee`
        // code cannot be cleared the way the leaf caches are, so the retained
        // value is what keeps the guard exact against box recycling
        // (`.notes/archive/perf/optimizing-tier-impl.md` I5c-2c-ii). A `RefCell` borrowed
        // mid-collection aborts the trace (safe).
        if let Ok(feedback) = self.feedback.try_borrow()
            && let Some(store) = feedback.as_ref()
        {
            store.trace(visit);
        }
        // The re-specialization record holds each warm site's callee for the
        // same reason: the splice's `Op::CalleeEq` compares that box, and the
        // cell must keep it alive until the code carrying the constant retires.
        if let Ok(spec) = self.spec.try_borrow()
            && let Some(cells) = spec.as_ref()
        {
            for cell in cells.iter() {
                cell.callee.trace(visit);
            }
        }
    }
}

/// A runtime `try` frame.
#[derive(Debug)]
pub struct TryFrame {
    pub handler: usize,
    pub saved_env: EnvRef,
    pub env_depth: usize,
    /// The strictness in effect when the try began. A class definition's
    /// heritage/computed-name expression runs with `strict` forced on (spec
    /// 15.2.1), so a throw that unwinds to this handler must put it back.
    pub saved_strict: bool,
}

impl Trace for TryFrame {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.saved_env.trace(visit);
    }
}

/// A pending control transfer a `finally` finishes after it runs.
///
/// `handler` is the handler whose finally owns the pending: a transfer (or a
/// catch) whose target lies outside that finally leaves it and replaces the
/// pending (spec 14.15.4 step 8), while one that stays inside lets the finally
/// run on to its own normal completion, which still applies the pending. The
/// question is a step range ([`Handler::finally_end`]), not an environment
/// depth — an env-free finally leaves those equal.
#[derive(Debug, Clone)]
pub enum PendingControl {
    Normal {
        after: usize,
        env: EnvRef,
        depth: usize,
        handler: usize,
    },
    Break {
        target: usize,
        env: EnvRef,
        depth: usize,
        handler: usize,
    },
    Continue {
        target: usize,
        env: EnvRef,
        depth: usize,
        handler: usize,
    },
    Return {
        value: Value,
        env: EnvRef,
        depth: usize,
        handler: usize,
    },
    Throw {
        value: Value,
        env: EnvRef,
        depth: usize,
        handler: usize,
    },
}

impl Trace for PendingControl {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            PendingControl::Return { value, env, .. }
            | PendingControl::Throw { value, env, .. } => {
                value.trace(visit);
                env.trace(visit);
            }
            PendingControl::Normal { env, .. }
            | PendingControl::Break { env, .. }
            | PendingControl::Continue { env, .. } => env.trace(visit),
        }
    }
}

/// The `(env, depth)` a pending control restores to when its finally
/// completes (all variants carry the same pair).
pub fn pending_env_depth(pending: &PendingControl) -> (EnvRef, usize) {
    match pending {
        PendingControl::Normal { env, depth, .. }
        | PendingControl::Break { env, depth, .. }
        | PendingControl::Continue { env, depth, .. }
        | PendingControl::Return { env, depth, .. }
        | PendingControl::Throw { env, depth, .. } => (*env, *depth),
    }
}

/// The handler whose finally owns the pending control — the finally whose
/// step range decides whether a transfer stays inside it.
pub fn pending_handler(pending: &PendingControl) -> usize {
    match pending {
        PendingControl::Normal { handler, .. }
        | PendingControl::Break { handler, .. }
        | PendingControl::Continue { handler, .. }
        | PendingControl::Return { handler, .. }
        | PendingControl::Throw { handler, .. } => *handler,
    }
}

/// Whether step `at` lies inside handler `outer`'s finally range, i.e. whether
/// a transfer to `at` (or a frame starting there) stays within that finally's
/// evaluation.
pub fn step_inside_finally(body: &CompiledBody, outer: usize, at: usize) -> bool {
    body.handlers
        .get(outer)
        .and_then(|handler| {
            handler
                .finally
                .map(|finally| (finally, handler.finally_end))
        })
        .is_some_and(|(finally, end)| finally <= at && at < end)
}

/// How the VM suspended, for the driver (generator/async machinery).
#[derive(Debug, Clone)]
pub enum Suspension {
    Yield {
        value: Value,
        delegate: bool,
    },
    Await(Value),
    /// The `yield*` delegation has no `return` method: the received value is
    /// awaited and the body is resumed with a return completion of it (spec
    /// 15.5.5 return case step b.ii). The driver resumes with
    /// `Resume::Return` instead of `Resume::Normal`.
    AwaitReturn(Value),
}

/// What a resume hands to the VM.
#[derive(Debug, Clone)]
pub enum Resume {
    Normal(Value),
    Throw(Value),
    Return(Value),
}

/// An abrupt resume delivered to a `yield*` delegation.
#[derive(Debug, Clone)]
pub enum ResumeAbrupt {
    Throw(Value),
    Return(Value),
}

impl Trace for ResumeAbrupt {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            ResumeAbrupt::Throw(value) | ResumeAbrupt::Return(value) => value.trace(visit),
        }
    }
}

/// A call step whose callee runs on its own activation rather than under the
/// dispatch frame. `Vm::fast_call_core` records one instead of performing the
/// call in place; `run_inner_impl` performs it with the dispatch frame (the
/// interpreter's multi-thousand-line step loop) already popped. That is what
/// keeps a deep JS call chain — or a host callback that re-enters JS, which is
/// deno's op shape — off the native stack in an unoptimized build, where the
/// step loop's own frame is the whole cost (`.notes/embedding.md` §9).
///
/// The call site is left intact on the value stack (`arg_start` locates the
/// top-`argc` arguments, `below` the values under them that the completion
/// truncates with them), so the recorded `Value`s are stack-resident and need
/// no rooting of their own. Each variant carries the callable its arm had, so
/// the driver runs the same operation without a second dispatch.
#[derive(Debug)]
pub enum PendingCall {
    /// An ordinary or ECMAScript call: `call_inner` resolves the callee.
    Function {
        callee: Value,
        this: Value,
        arg_start: usize,
        argc: usize,
        below: usize,
    },
    /// A registered agent-dependent builtin's handler (the arm's own dispatch).
    Handler {
        handler: crate::function::BuiltinHandler,
        this: Value,
        arg_start: usize,
        argc: usize,
        below: usize,
    },
    /// A crux-native builtin's own closure.
    Native {
        callee: Value,
        this: Value,
        arg_start: usize,
        argc: usize,
        below: usize,
    },
}

impl Trace for PendingCall {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            PendingCall::Function { callee, this, .. }
            | PendingCall::Native { callee, this, .. } => {
                callee.trace(visit);
                this.trace(visit);
            }
            // The handler is a plain function pointer, which holds no edge.
            PendingCall::Handler { this, .. } => this.trace(visit),
        }
    }
}

/// The result of a VM run.
#[derive(Debug)]
pub enum VmOutcome {
    Completed(Completion),
    Suspended(Suspension),
    /// A proper tail call replaced the running body: the handler already set
    /// up the callee's context and frame on this Vm, and `run_inner`'s
    /// driver continues with the carried body.
    TailCall(std::rc::Rc<CompiledBody>),
    /// A call step withdrew its activation: the driver performs the record the
    /// step left on the Vm ([`Vm::pending_call`]) and resumes the same body
    /// (see [`PendingCall`]). The record stays on the Vm rather than riding
    /// the outcome so this variant stays payload-free: the outcome is produced
    /// and consumed once per non-leaf call, on the interpreter's hottest path,
    /// and growing it (or boxing it) costs more than the record's own move.
    Call,
    /// A debug session stopped the run at a debug point. It is an outcome and
    /// deliberately not an error: routing it through the step error path would
    /// run the enclosing `catch` and `finally`, which is a different program.
    /// The `Vm`'s state is intact, which is what makes a resume possible.
    Paused(PauseInfo),
}

/// Where a stopped call left its result: the call site on the caller's value
/// stack, restored by the same truncate-and-push `complete_call` does
/// (`.notes/chromium-facade.md` section 14.4).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PauseSite {
    /// The first argument's index in `Vm::stack`.
    pub(crate) arg_start: usize,
    /// How many values below the call site the call site replaces.
    pub(crate) below: usize,
}

/// What stopped a run: the reason and the position the session is looking at.
#[derive(Debug, Clone, Copy)]
pub struct PauseInfo {
    pub reason: PauseReason,
    /// The debug point's span. `None` for a stop that is not at a point.
    pub position: Option<crux::span::Span>,
}

/// Why a run paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    /// The host asked to stop at the next point (`Agent::request_pause`).
    Requested,
    /// A point whose source offset is one of the session's breakpoints
    /// (`Agent::set_breakpoints`).
    Breakpoint,
    /// The host asked the previous resume to stop after one step
    /// (`Agent::request_step`).
    Step,
}

/// What a resume should stop at (`Debugger.stepOver`/`stepInto`/`stepOut`).
///
/// The modes are written relative to the activation that was halted: a step
/// stops in the same activation, a deeper one, or an outer one
/// (`.notes/chromium-facade.md` section 14.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepMode {
    /// Stop at the next point anywhere, including inside a callee.
    Into,
    /// Stop at the next point in the halted activation or an outer one, never
    /// inside a callee it calls.
    Over,
    /// Stop when the halted activation has returned, in one of its callers.
    Out,
}

/// The error a run reports when a pause reaches an entry point that cannot park
/// it yet.
///
/// A pause is an outcome rather than an error (see [`VmOutcome::Paused`]), so
/// this is not how a session is meant to end: it exists because the parking
/// slice is not in yet, and a run that cannot park must fail loudly rather than
/// continue past a stop the host asked for. `Agent::request_pause` is
/// crate-visible for the same reason.
pub(crate) fn pause_without_run() -> JsError {
    JsError::new(
        ErrorKind::Error,
        "execution paused, but this run has nowhere to park it yet".into(),
    )
}

/// The error a stopped activation reports to the call step that was performing
/// it, on its way out to the owner of the outermost `Vm`.
///
/// It is not a thrown value and must never be routed through a handler: every
/// layer between the stop and the park point checks
/// [`Agent::pause_in_flight`](crate::agent::Agent) and parks its own activation
/// instead of translating the error. The message is therefore never a script's
/// to see, and `Err` is only how the layers between compose.
pub(crate) fn pause_unwinds() -> JsError {
    JsError::new(
        ErrorKind::Error,
        "a debug session stopped an activation below this one".into(),
    )
}

/// The error a script or eval reports when a session stopped it and the run is
/// parked at [`crate::agent::Agent::take_paused_run`].
///
/// It is an error only because the entry points return `Result<Value, JsError>`;
/// the state itself is the parked run, and a host that saw this asks the agent
/// for it rather than treating the message as a script error.
pub(crate) fn paused_run_error(info: PauseInfo) -> JsError {
    JsError::new(
        ErrorKind::Error,
        match info.reason {
            PauseReason::Requested => "execution paused at the host's request".into(),
            PauseReason::Breakpoint => "execution paused at a breakpoint".into(),
            PauseReason::Step => "execution paused after a step".into(),
        },
    )
}

/// The body a [`Vm::run_inner`] driver is currently executing: a proper tail
/// call replaces it, and the enum owns each replacement's `Rc` so the
/// per-iteration reborrow stays valid.
pub(crate) enum CurrentBody<'a> {
    Borrowed(&'a CompiledBody),
    Owned(std::rc::Rc<CompiledBody>),
}

impl<'a> CurrentBody<'a> {
    pub(crate) fn get(&self) -> &CompiledBody {
        match self {
            CurrentBody::Borrowed(body) => body,
            CurrentBody::Owned(rc) => rc,
        }
    }
}

/// The driver's body after a same-stack frame pops: the caller's tail-call
/// replacement when it had one, else the activation's original body.
pub(crate) fn restore_caller<'a>(
    caller: Option<std::rc::Rc<CompiledBody>>,
    root: &'a CompiledBody,
) -> CurrentBody<'a> {
    match caller {
        Some(rc) => CurrentBody::Owned(rc),
        None => CurrentBody::Borrowed(root),
    }
}

/// A completed same-stack callee body's value: the function-body mapping (a
/// `return` value, else `undefined`). A `Throw` completion is an error, and a
/// `Break`/`Continue` escaping the body is a compiler invariant violation.
pub(crate) fn inline_completion_value(completion: Completion) -> Result<Value, JsError> {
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

/// A tail call's outcome: the current body completed (a leaf/native callee)
/// or the frame was replaced and the driver must continue with the new body.
pub(crate) enum TailOutcome {
    Returned(VmOutcome),
    Replaced(std::rc::Rc<CompiledBody>),
}

/// A property key for member steps.
#[derive(Debug, Clone)]
pub enum PropertyKeyName {
    Name(crux::AtomId),
    Key(PropertyKey),
}

/// The control-transfer payload for the try/finally machinery.
#[derive(Debug, Clone)]
pub enum Ctl {
    Normal { after: usize },
    Break { target: usize },
    Continue { target: usize },
    Return { value: Value },
    Throw { value: Value },
}

/// The control-transfer result for the try/finally machinery.
///
/// The completing run outcome is parked on the `Vm` (`Vm::cold_outcome`) at the
/// moment `Done` is produced and taken immediately by the caller, so the
/// heritage `Result<CtlResult, JsError>` stays register-sized instead of
/// passing a 32-byte outcome through an sret buffer.
#[derive(Debug)]
pub enum CtlResult {
    Continue,
    Done,
}

/// A for-in key list: (prototype level, key) pairs. `Rc`-shared between the
/// enumeration cache and every loop state that reuses it, so neither a cache
/// probe nor a re-entry has to copy the list.
pub(crate) type ForInKeys = std::rc::Rc<Vec<(usize, Value)>>;

/// A for-in enumeration in progress: the base object, the
/// (prototype-level, key) pairs, and the next index. When the base is an
/// ordinary/array object and every collected key is an own (level-0) key,
/// `fast` is set and `base_generation` snapshots the base's generation at
/// the enumeration start: an unchanged generation (the Cut-22 contract bumps
/// on every own-property or prototype change) means every level-0 key is
/// still an own enumerable property, so the per-key deleted-during-
/// enumeration check can be skipped. Any mutation drops back to the exact
/// per-key check.
#[derive(Debug)]
pub struct ForInState {
    pub(crate) base: Handle<crux::object::JsObject>,
    /// Shared with the enumeration cache when the chain was reused, so
    /// re-entering a for-in over an unchanged chain allocates nothing.
    pub(crate) keys: ForInKeys,
    pub(crate) index: usize,
    pub(crate) base_generation: u32,
    pub(crate) fast: bool,
    /// The loop's step span (see [`Step::ForInBegin`]). A transfer whose target
    /// falls outside it left the loop, so the enumeration must be dropped: it
    /// is otherwise popped only on exhaustion, and a "break" would leave it on
    /// top for the enclosing loop's `ForInNext` to consume as its own.
    pub(crate) top: usize,
    pub(crate) end: usize,
}

/// Whether a for-in base's own-property structure is tracked exactly by the
/// generation counter (the Cut-22 bump-on-any-own-property-or-prototype-
/// change contract): ordinary objects/arrays and the ordinary host variants.
/// Exotic kinds whose [[GetOwnProperty]] is computed (proxies, typed arrays,
/// arguments' parameter map, module namespaces) are excluded — their own-key
/// state can change without a generation bump, so they keep the exact
/// per-key deleted-during-enumeration check.
pub(crate) fn for_in_generation_tracked(obj: &Handle<crux::object::JsObject>) -> bool {
    matches!(
        obj.kind,
        crux::object::ObjectKind::Ordinary
            | crux::object::ObjectKind::Array(_)
            | crux::object::ObjectKind::External(_)
            | crux::object::ObjectKind::IsHTMLDDA
    )
}

/// The direct-mapped size of the Agent's for-in enumeration cache.
pub(crate) const FOR_IN_CELLS: usize = 64;

/// A cached for-in enumeration (the ForInBegin cache): the (level, key)
/// list of a base whose WHOLE prototype chain was generation-tracked
/// (ordinary/array/External/IsHTMLDDA) when the cache was built — an exotic
/// link's own-key state can change without a generation bump, so its
/// enumeration is never cached. The entry retains the base (traced), which
/// also keeps the chain reachable, so no chain object's arena id can be
/// recycled while the entry lives; a probe re-walks the LIVE chain
/// comparing every (id, generation), and an exact match means the cached
/// list is still the chain's enumeration (the Cut-22 generation bumps on
/// any own-property or prototype change). Direct-mapped on the base id and
/// boxed so the Agent's hot-field footprint stays small (the Cut 27
/// lesson).
pub struct ForInEnumCache {
    pub(crate) base: Handle<crux::object::JsObject>,
    // `Rc`s so a probe copies the lists out of the table's borrow without
    // allocating: a `RefCell` guard must never span an allocation.
    chain: std::rc::Rc<Vec<(u64, u32)>>,
    keys: ForInKeys,
}

impl Trace for ForInEnumCache {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.base.trace(visit);
        for (_, key) in self.keys.iter() {
            key.trace(visit);
        }
    }
}

/// The for-in enumeration of a SHAPE rather than an object: the (level, key)
/// list of any ordinary object whose live map is `map_id` and whose prototype
/// chain still matches `chain`.
///
/// A live map's descriptors are exactly the object's own string data
/// properties — same keys, same order, same attributes (`sync_map_after_define`
/// drops the map on any drift) — and a map id is never reused, so two objects
/// on one map enumerate identically. Without this table a freshly created
/// object (the common case inside a loop) had no cache entry at all: the
/// identity-keyed table could never hit, and every enumeration re-walked the
/// chain and re-boxed every key.
///
/// `chain` is the base's PROTOTYPE chain, not the base: that is what makes a
/// different object on the same map a hit. It holds (id, generation) per link
/// and is verified against the live chain on every probe, so a prototype or
/// own-property change anywhere above the base still misses.
pub struct ForInShapeCache {
    map_id: u64,
    chain: std::rc::Rc<Vec<(u64, u32)>>,
    keys: ForInKeys,
}

impl Trace for ForInShapeCache {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for (_, key) in self.keys.iter() {
            key.trace(visit);
        }
    }
}

/// The map id under which `obj`'s own string keys are fully described by its
/// live map, so an enumeration can be cached per shape.
///
/// `properties.len() == descriptor_count()` is the "no vector-only extras"
/// gate: a property the map does not describe (past `INLINE_FIELDS`, or a
/// define whose attributes could not transition) leaves the vector longer
/// than the map, and such an object must take the exact path.
pub(crate) fn described_shape_map(obj: &Handle<crux::object::JsObject>) -> Option<u64> {
    if !matches!(obj.kind, crux::object::ObjectKind::Ordinary) {
        return None;
    }
    let map = obj.map.get()?;
    if !obj.props_deferred.get() && obj.properties.borrow().len() != map.descriptor_count() {
        return None;
    }
    Some(map.id())
}

/// `obj`'s enumeration when the shape cache holds one for its map and the live
/// prototype chain still matches the snapshot.
pub(crate) fn for_in_shape_keys(
    agent: &Agent,
    obj: &Handle<crux::object::JsObject>,
    map_id: u64,
) -> Result<Option<ForInKeys>, JsError> {
    let slot = map_id as usize & (FOR_IN_CELLS - 1);
    let (entry_map, chain, keys) = {
        let cells = agent.roots.for_in_shape_cells.borrow();
        match cells[slot].as_ref() {
            Some(entry) => (entry.map_id, entry.chain.clone(), entry.keys.clone()),
            None => return Ok(None),
        }
    };
    if entry_map != map_id {
        return Ok(None);
    }
    let mut current = obj.get_prototype_of()?;
    for &(id, generation) in chain.iter() {
        let Some(link) = current else {
            return Ok(None); // the chain shortened
        };
        if link.id() != id || link.generation.get() != generation {
            return Ok(None); // a link changed
        }
        current = link.get_prototype_of()?;
    }
    if current.is_some() {
        return Ok(None); // the chain grew past the snapshot
    }
    Ok(Some(keys))
}

/// The enumeration `ForInBegin` installs, shared by the interpreter step and
/// the JIT's helper: the shape cache first (a fresh object on a known shape),
/// then the identity cache, else a fresh walk.
pub(crate) fn for_in_keys(
    agent: &mut Agent,
    obj: &Handle<crux::object::JsObject>,
    rhs: &Value,
) -> Result<ForInKeys, JsError> {
    if let Some(map_id) = described_shape_map(obj) {
        if let Some(keys) = for_in_shape_keys(agent, obj, map_id)? {
            return Ok(keys);
        }
        let keys = crate::eval::for_in_key_levels(agent, rhs)?;
        for_in_shape_cache_put(agent, obj, map_id, &keys)?;
        return Ok(std::rc::Rc::new(keys));
    }
    if for_in_generation_tracked(obj) {
        if let Some(keys) = for_in_cache_keys(agent, obj)? {
            return Ok(keys);
        }
        let keys = crate::eval::for_in_key_levels(agent, rhs)?;
        for_in_cache_put(agent, obj, &keys)?;
        return Ok(std::rc::Rc::new(keys));
    }
    Ok(std::rc::Rc::new(crate::eval::for_in_key_levels(
        agent, rhs,
    )?))
}

/// Cache `keys` as the enumeration of every object on `map_id`'s shape.
pub(crate) fn for_in_shape_cache_put(
    agent: &mut Agent,
    obj: &Handle<crux::object::JsObject>,
    map_id: u64,
    keys: &[(usize, Value)],
) -> Result<(), JsError> {
    let mut chain = Vec::new();
    let mut current = obj.get_prototype_of()?;
    while let Some(link) = current {
        if !for_in_generation_tracked(&link) {
            return Ok(());
        }
        chain.push((link.id(), link.generation.get()));
        current = link.get_prototype_of()?;
    }
    let slot = map_id as usize & (FOR_IN_CELLS - 1);
    let chain = std::rc::Rc::new(chain);
    let keys = std::rc::Rc::new(keys.to_vec());
    agent.roots.for_in_shape_cells.borrow_mut()[slot] = Some(ForInShapeCache {
        map_id,
        chain,
        keys,
    });
    Ok(())
}

/// A cached `OrdinaryOwnPropertyKeys` list keyed by the base's SHAPE.
///
/// The identity-keyed `enum_key_cells` can never hit for a fresh object, and
/// the consumers that matter (`CopyDataProperties` for a spread or
/// `Object.assign`, object rest) call `own_property_keys` on a *fresh* source
/// every iteration. That call is a structural consumer: it materializes a
/// vector-free object's property vector, then rebuilds an ordered list from
/// it. A live map already describes exactly those keys, so a same-shape object
/// reuses the list and the source stays vector-free (its later reads keep
/// serving from the map + fields).
pub struct OwnKeysShapeCache {
    map_id: u64,
    keys: std::rc::Rc<Vec<crux::property::PropertyKey>>,
}

impl Trace for OwnKeysShapeCache {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for key in self.keys.iter() {
            key.trace(visit);
        }
    }
}

/// The direct-mapped size of the Agent's shape-keyed own-key cache.
pub(crate) const OWN_KEYS_SHAPE_CELLS: usize = 64;

fn own_keys_shape_slot(map_id: u64) -> usize {
    map_id as usize & (OWN_KEYS_SHAPE_CELLS - 1)
}

/// `obj`'s own key list, through the shape cache when the object's live map
/// describes its own keys exactly (see [`described_shape_map`]).
pub(crate) fn own_keys_cached(
    agent: &Agent,
    obj: &Handle<crux::object::JsObject>,
) -> Result<std::rc::Rc<Vec<crux::property::PropertyKey>>, JsError> {
    let Some(map_id) = described_shape_map(obj) else {
        return Ok(std::rc::Rc::new(obj.own_property_keys()?));
    };
    let slot = own_keys_shape_slot(map_id);
    let cached = {
        let cells = agent.roots.own_keys_shape_cells.borrow();
        match cells[slot].as_ref() {
            Some(entry) if entry.map_id == map_id => Some(entry.keys.clone()),
            _ => None,
        }
    };
    if let Some(keys) = cached {
        return Ok(keys);
    }
    let keys = std::rc::Rc::new(obj.own_property_keys()?);
    agent.roots.own_keys_shape_cells.borrow_mut()[slot] = Some(OwnKeysShapeCache {
        map_id,
        keys: keys.clone(),
    });
    Ok(keys)
}

/// The (id, generation) of every object in `obj`'s prototype chain, when
/// every link is generation-tracked (`None` otherwise — such a chain must
/// not be cached).
fn for_in_chain_snapshot(
    obj: &Handle<crux::object::JsObject>,
) -> Result<Option<Vec<(u64, u32)>>, JsError> {
    let mut chain = Vec::new();
    let mut current = Some(*obj);
    while let Some(link) = current {
        if !for_in_generation_tracked(&link) {
            return Ok(None);
        }
        chain.push((link.id(), link.generation.get()));
        current = link.get_prototype_of()?;
    }
    Ok(Some(chain))
}

/// The cached enumeration of `obj`'s chain, when the live chain still
/// matches the snapshot exactly (identity and generation of every link).
pub(crate) fn for_in_cache_keys(
    agent: &Agent,
    obj: &Handle<crux::object::JsObject>,
) -> Result<Option<ForInKeys>, JsError> {
    let slot = obj.id() as usize & (FOR_IN_CELLS - 1);
    // Clone the two shared lists out of the borrow: both clones are refcount
    // bumps, so the guard closes before the probe's live-chain walk (which
    // may allocate) and before the caller uses the keys.
    let (base_id, chain, keys) = {
        let cells = agent.roots.for_in_cells.borrow();
        match cells[slot].as_ref() {
            Some(entry) => (entry.base.id(), entry.chain.clone(), entry.keys.clone()),
            None => return Ok(None),
        }
    };
    if base_id != obj.id() {
        return Ok(None);
    }
    let mut current = Some(*obj);
    for &(id, generation) in chain.iter() {
        let Some(link) = current else {
            return Ok(None); // the chain shortened
        };
        if link.id() != id || link.generation.get() != generation {
            return Ok(None); // a link changed
        }
        current = link.get_prototype_of()?;
    }
    if current.is_some() {
        return Ok(None); // the chain grew past the snapshot
    }
    Ok(Some(keys))
}

/// Cache `keys` as the enumeration of `obj`'s chain (only when the whole
/// chain is generation-tracked).
pub(crate) fn for_in_cache_put(
    agent: &mut Agent,
    obj: &Handle<crux::object::JsObject>,
    keys: &[(usize, Value)],
) -> Result<(), JsError> {
    let Some(chain) = for_in_chain_snapshot(obj)? else {
        return Ok(());
    };
    let slot = obj.id() as usize & (FOR_IN_CELLS - 1);
    // Build both lists before taking the table's borrow.
    let chain = std::rc::Rc::new(chain);
    let keys = std::rc::Rc::new(keys.to_vec());
    agent.roots.for_in_cells.borrow_mut()[slot] = Some(ForInEnumCache {
        base: *obj,
        chain,
        keys,
    });
    Ok(())
}

#[cfg(test)]
mod trace_tests {
    use super::*;
    use crux::heap::{GcAny, RootSource, Trace, register_root_source, with_heap_mut};

    thread_local! {
        static ROOTED_TEST_BODY: std::cell::RefCell<Option<*const CompiledBody>> =
            const { std::cell::RefCell::new(None) };
    }

    struct BodyRootSource;

    impl RootSource for BodyRootSource {
        fn roots(&self, visit: &mut dyn FnMut(GcAny)) {
            let _ = ROOTED_TEST_BODY.try_with(|slot| {
                if let Ok(slot) = slot.try_borrow() {
                    if let Some(body) = *slot {
                        // SAFETY: the test keeps the `CompiledBody` alive on
                        // its stack until `BodyRootGuard` clears the slot.
                        unsafe { (&*body).trace(visit) };
                    }
                } else {
                    crux::heap::note_aborted_trace();
                }
            });
        }
    }

    static BODY_ROOT_SOURCE: BodyRootSource = BodyRootSource;

    struct BodyRootGuard;

    impl BodyRootGuard {
        fn install(body: &CompiledBody) -> Self {
            register_root_source(&BODY_ROOT_SOURCE);
            ROOTED_TEST_BODY.with(|slot| {
                *slot.borrow_mut() = Some(body as *const CompiledBody);
            });
            Self
        }
    }

    impl Drop for BodyRootGuard {
        fn drop(&mut self) {
            let _ = ROOTED_TEST_BODY.try_with(|slot| {
                if let Ok(mut slot) = slot.try_borrow_mut() {
                    *slot = None;
                }
            });
        }
    }

    fn direct_immutable_edges(body: &CompiledBody) -> Vec<usize> {
        let mut edges = Vec::new();
        let mut collect = |any: GcAny| edges.push(any.addr());
        body.steps.trace(&mut collect);
        body.consts.trace(&mut collect);
        if let Some(ops) = body.reg_ops.as_deref() {
            for op in ops {
                trace_leaf_op_heaps(op, &mut collect);
            }
        }
        edges.sort_unstable();
        edges.dedup();
        edges
    }

    fn trace_body(body: &CompiledBody) -> Vec<usize> {
        let mut visited = Vec::new();
        Trace::trace(body, &mut |any: GcAny| visited.push(any.addr()));
        visited.sort_unstable();
        visited
    }

    fn fresh_body() -> CompiledBody {
        let program = parser::parse_script(
            "var s = 'alpha'; var t = 'beta';\n\
             function f(x) { var r = s; for (var i = 0; i < x; i++) { r = r + t; } return r; }\n\
             f(2);",
        )
        .expect("parse");
        compile_statements(&program.body, false, false, false).expect("compile")
    }

    /// The immutable edge cache is built by scanning steps once, then reused
    /// without touching `Step::trace`, and emits exactly the edges direct
    /// tracing does.
    #[test]
    fn compiled_body_trace_cache_skips_step_rescans_and_matches_edges() {
        let body = fresh_body();
        let expected = direct_immutable_edges(&body);
        assert!(!expected.is_empty(), "the script has literal heap edges");

        STEP_TRACE_COUNT.with(|count| count.set(0));
        let first = trace_body(&body);
        assert_eq!(
            STEP_TRACE_COUNT.with(|count| count.get()),
            body.steps.len(),
            "the first trace builds the cache by scanning every step once"
        );
        assert_eq!(first, expected);

        STEP_TRACE_COUNT.with(|count| count.set(0));
        let second = trace_body(&body);
        assert_eq!(
            STEP_TRACE_COUNT.with(|count| count.get()),
            0,
            "a cached trace must not rescan the step list"
        );
        assert_eq!(second, expected);
    }

    /// The boxes referenced only from the body's immutable steps/consts stay
    /// live across minor, incremental major, and full major collections when
    /// the collector traces the body through the registered root source (the
    /// cached `CompiledBody::trace` path).
    #[test]
    fn compiled_body_edges_survive_minor_incremental_and_major_gc() {
        let body = fresh_body();
        let expected = trace_body(&body);
        assert!(!expected.is_empty());
        let _rooted = BodyRootGuard::install(&body);
        // The cache is warm from `trace_body`; every collection below re-traces
        // the body via the root source and must use the cached edge list.
        STEP_TRACE_COUNT.with(|count| count.set(0));

        let swept = with_heap_mut(|heap| heap.collect_minor(&[]));
        for addr in &expected {
            assert!(!swept.contains(addr), "minor swept body edge {addr:#x}");
        }

        let mut no_hook = |_dead: &[usize], _retain: &mut dyn FnMut(GcAny)| {};
        let mut slices = 0;
        let swept = loop {
            if let Some(swept) =
                with_heap_mut(|heap| heap.collect_incremental(&[], usize::MAX, false, &mut no_hook))
            {
                break swept;
            }
            slices += 1;
            assert!(slices < 64, "the incremental sweep loop must make progress");
        };
        for addr in &expected {
            assert!(
                !swept.contains(addr),
                "incremental major swept body edge {addr:#x}"
            );
        }

        let swept = with_heap_mut(|heap| heap.collect(&[]));
        for addr in &expected {
            assert!(!swept.contains(addr), "major swept body edge {addr:#x}");
        }
        assert_eq!(
            STEP_TRACE_COUNT.with(|count| count.get()),
            0,
            "the collection root walks must use the cached edge list"
        );
    }
}
