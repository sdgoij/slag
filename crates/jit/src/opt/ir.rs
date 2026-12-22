//! The SSA control-flow IR of the optimizing front end.
//!
//! The IR is deliberately Cranelift-free: the lowering lives in
//! `crate::opt_lower`, and the lift out of the interpreter's `Step` stream
//! builds on top of this. See `.notes/archive/perf/optimizing-tier-impl.md` §2–§4.

/// A value: a block parameter or an instruction result.
pub type ValueId = u32;

/// A basic block.
pub type BlockId = u32;

/// The coarse type lattice.
///
/// A handful of cases captures most of what the passes need; every engine that
/// tried engine-global type inference deleted it, so this stays small.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Type {
    /// No value (an effect-only instruction) or an unreachable point.
    Never,
    Undefined,
    Null,
    Bool,
    /// A known int32 (the result of `| 0`, a bit op, or `>>> 0`).
    Int,
    /// A JS number that may be a heap number.
    Number,
    /// The f64 bits of a proven Number, held in an `I64` register without the
    /// NaN-box canonicalization every arithmetic result normally pays. Only
    /// an arithmetic or ordering operand may consume it; anything that
    /// observes the value word needs an [`Op::Canon`] first.
    Float,
    String,
    Object,
    /// The dense-array hole sentinel.
    Hole,
    Unknown,
}

impl Type {
    /// The least upper bound of two types, used to type a block parameter
    /// whose incoming values disagree.
    #[must_use]
    pub fn join(self, other: Type) -> Type {
        if self == other {
            return self;
        }
        match (self, other) {
            (Type::Never, t) | (t, Type::Never) => t,
            (Type::Int, Type::Number) | (Type::Number, Type::Int) => Type::Number,
            // A canonical Number word is a valid raw f64, so any mixture of
            // the three numeric representations can meet in one register.
            (Type::Float, Type::Number | Type::Int)
            | (Type::Number | Type::Int, Type::Float)
            | (Type::Float, Type::Float) => Type::Float,
            _ => Type::Unknown,
        }
    }

    /// Whether the type is a number (either the int or the heap-number case).
    #[must_use]
    pub fn is_numeric(self) -> bool {
        matches!(self, Type::Int | Type::Number)
    }
}

/// A coarse heap region. The passes only need to know whether an instruction
/// observes a region and whether a later instruction may have changed it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Heap {
    /// Frame slots and the inline frame.
    Slots,
    /// Array and typed-array elements.
    Elements,
    /// Global bindings.
    Globals,
    /// The member-value cell cache (a property read's value cache).
    Members,
    /// Everything else, and the whole world for a call.
    World,
}

impl Heap {
    const fn bit(self) -> u8 {
        match self {
            Heap::Slots => 1,
            Heap::Elements => 2,
            Heap::Globals => 4,
            Heap::Members => 16,
            Heap::World => 8,
        }
    }
}

/// What an instruction reads and writes, as a bit set over [`Heap`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Effects {
    reads: u8,
    writes: u8,
}

impl Effects {
    /// No reads, no writes.
    #[must_use]
    pub const fn pure() -> Self {
        Effects {
            reads: 0,
            writes: 0,
        }
    }

    /// Reads `heap`, writes nothing.
    #[must_use]
    pub const fn read(heap: Heap) -> Self {
        Effects {
            reads: heap.bit(),
            writes: 0,
        }
    }

    /// Writes `heap`, reads nothing.
    #[must_use]
    pub const fn write(heap: Heap) -> Self {
        Effects {
            reads: 0,
            writes: heap.bit(),
        }
    }

    /// The effects of anything that may run arbitrary code: reads and writes
    /// the whole world.
    #[must_use]
    pub const fn call() -> Self {
        Effects {
            reads: 0b1_1111,
            writes: 0b1_1111,
        }
    }

    /// The union of two effect sets.
    #[must_use]
    pub const fn union(self, other: Effects) -> Effects {
        Effects {
            reads: self.reads | other.reads,
            writes: self.writes | other.writes,
        }
    }

    /// Whether the instruction reads anything.
    #[must_use]
    pub const fn reads_any(self) -> bool {
        self.reads != 0
    }

    /// Whether the instruction writes anything.
    #[must_use]
    pub const fn writes_any(self) -> bool {
        self.writes != 0
    }

    /// Whether the instruction reads or writes anything.
    #[must_use]
    pub const fn is_pure(self) -> bool {
        self.reads == 0 && self.writes == 0
    }

    /// Whether the instruction may observe `heap`.
    #[must_use]
    pub const fn may_read(self, heap: Heap) -> bool {
        self.reads & heap.bit() != 0
    }

    /// Whether the instruction may modify `heap`.
    #[must_use]
    pub const fn may_write(self, heap: Heap) -> bool {
        self.writes & heap.bit() != 0
    }

    /// Whether a write in `self` could change anything `earlier` reads.
    ///
    /// A world write clobbers every read; otherwise the write and the read
    /// must share a region. This is the query a load-elimination or LICM pass
    /// asks before moving or folding a load.
    #[must_use]
    pub const fn may_clobber_reads_of(self, earlier: Effects) -> bool {
        self.writes & (earlier.reads | Heap::World.bit()) != 0
    }
}

/// A constant or slot payload carried by an instruction.
#[derive(Clone, Debug, Default)]
pub enum Imm {
    #[default]
    None,
    Int(i32),
    Float(f64),
    Bool(bool),
    Str(Box<str>),
    /// A frame slot index.
    Slot(u32),
    /// An argument index.
    Arg(u32),
    /// An interned property/binding name atom.
    Atom(u32),
    /// A context (environment) slot: `depth` chain links out, slot `index`.
    Context {
        depth: u32,
        index: u32,
    },
    /// A `for-of`/`for-in` bind: the frame `slot` to write and, for the fused
    /// `for-of` fetch, the fast-array cursor slots `(array, index)`
    /// (`u32::MAX` in both when the head has no fused bind cursor).
    ForOfBind {
        slot: u32,
        cursor: (u32, u32),
    },
    /// Raw 64 bits (a NaN-boxed `Value` or an identity).
    U64(u64),
    /// A named member update ([`Op::MemberUpdate`]): the property `name`, the
    /// `op` (`UpdateOp` discriminant) and whether this is the `prefix` form.
    MemberUpdate {
        name: u32,
        op: i32,
        prefix: bool,
    },
    /// A fused captured-slot update ([`Op::ContextUpdate`]/[`Op::PerIterUpdate`]):
    /// the context chain `depth`, slot `index`, the `op` (`UpdateOp`
    /// discriminant) and whether this is the `prefix` form.
    ContextUpdate {
        depth: u32,
        index: u32,
        op: i32,
        prefix: bool,
    },
    /// A speculation guard *inside* a fused register body (`Step::RunRegBody`
    /// or a body's `reg_ops`): the interpreter resumes at the `RunRegBody` step
    /// `step`, and its register interpreter continues from `op` — the op after
    /// the one the guard follows (`Vm::reg_resume`, with the accumulator
    /// popped off the mirrored operand stack). A fused program has no step
    /// boundary mid-run, so `Imm::Int` cannot express its resume point; this
    /// carries both halves.
    ///
    /// `counter` is the frame slot holding the enclosing fused loop's counter
    /// (`u32::MAX` = no counter loop), whose value the deopt path copies into
    /// `Vm::loop_counter`: a compiled counter loop keeps it in a register, and
    /// the interpreter's back-edge tests that field.
    RegResume {
        step: u32,
        op: u32,
        counter: u32,
    },
    /// A speculation guard in a body lifted from the fixed-width core stream:
    /// the interpreter resumes at core instruction `ip` (unlike `Imm::Int`,
    /// which is a `Step` index). The live operand stack at that instruction
    /// boundary is the guard's `args[1..]` (bottom to top), mirrored into the
    /// working region by the deopt block; promoted frame slots are flushed by
    /// the preceding `DeoptStore` instructions. `depth` is that live operand
    /// stack's height, recorded at lift time and checked by the lowerer against
    /// `args[1..]` (a guard emitted after a read resumes at the *next*
    /// instruction with the post-read stack, so the read is not re-run; a guard
    /// emitted before an instruction resumes at that instruction with the
    /// pre-instruction stack).
    CoreResume {
        ip: u32,
        depth: u32,
    },
    /// A side-table index on a core body (closure site, declaration site,
    /// name list, name slice, for-binding, …). The op identifies the table;
    /// `mode` carries a small variant/flags field (e.g. the `PerIteration`
    /// sub-case). Distinct from [`Imm::Int`], which is a `Step` index.
    CoreSite {
        site: u32,
        mode: u32,
    },
    /// Two absolute core instruction indices (the `for-in`/`for-of` head's
    /// loop boundaries after lowering has patched them), plus the optional
    /// fast-array cursor frame slots of a `for-of` head (`u32::MAX` in both
    /// when the head has no fused slot-bind cursor).
    CoreIndices {
        first: u32,
        second: u32,
        cursor: (u32, u32),
    },
    /// A forced core-interpreter resume point (`Op::Check`): unlike
    /// [`Imm::CoreResume`], the machine code always resumes the core interpreter
    /// at `ip` with the live stack mirrored (no speculation failed, so no deopt
    /// is counted and no guard-free rebuild is requested). Used for core
    /// control transfers (throw/return/break/continue inside a handler region)
    /// and rare ops whose exact semantics the core interpreter owns.
    CoreInterp {
        ip: u32,
        depth: u32,
    },
    /// A core `Op::ExitTry`: `ip` is the core continuation for error
    /// attribution, `after` the normal target, `handler` the owning handler
    /// index (the helper's fast path), and `target` the statically expected
    /// dispatch target (the handler's finally or `after`).
    CoreTry {
        ip: u32,
        after: u32,
        handler: u32,
        target: u32,
        /// The exit leaves a no-finally handler whose only frame is the top of
        /// the try stack, so the lowering may pop it inline.
        fast_exit: bool,
    },
    /// A core `Op::FinallyEnd`: `ip` the core continuation and `target` the
    /// statically expected resume target (the handler's `finally_end`).
    CoreTryEnd {
        ip: u32,
        target: u32,
    },
    /// A core `Op::Yield`/`Op::Await` suspension: `ip` is the continuation core
    /// instruction, `mode` bit 0 is the yield delegate flag and bit 1 marks an
    /// await.
    CoreSuspend {
        ip: u32,
        mode: u32,
    },
}

impl PartialEq for Imm {
    /// Equality is the *constant's* identity, not IEEE equality: `-0.0` and
    /// `+0.0` are different constants (CSE must not merge `Const(-0.0)` into
    /// `Const(+0.0)`, which would silently drop the sign), while two NaNs are
    /// the same constant bit for bit.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Imm::None, Imm::None) => true,
            (Imm::Int(a), Imm::Int(b)) => a == b,
            (Imm::Float(a), Imm::Float(b)) => a.to_bits() == b.to_bits(),
            (Imm::Bool(a), Imm::Bool(b)) => a == b,
            (Imm::Str(a), Imm::Str(b)) => a == b,
            (Imm::Slot(a), Imm::Slot(b)) => a == b,
            (Imm::Arg(a), Imm::Arg(b)) => a == b,
            (Imm::Atom(a), Imm::Atom(b)) => a == b,
            (Imm::U64(a), Imm::U64(b)) => a == b,
            (
                Imm::Context {
                    depth: d1,
                    index: i1,
                },
                Imm::Context {
                    depth: d2,
                    index: i2,
                },
            ) => d1 == d2 && i1 == i2,
            (
                Imm::ForOfBind {
                    slot: s1,
                    cursor: c1,
                },
                Imm::ForOfBind {
                    slot: s2,
                    cursor: c2,
                },
            ) => s1 == s2 && c1 == c2,
            (
                Imm::RegResume {
                    step: s1,
                    op: o1,
                    counter: c1,
                },
                Imm::RegResume {
                    step: s2,
                    op: o2,
                    counter: c2,
                },
            ) => s1 == s2 && o1 == o2 && c1 == c2,
            (Imm::CoreResume { ip: i1, depth: d1 }, Imm::CoreResume { ip: i2, depth: d2 }) => {
                i1 == i2 && d1 == d2
            }
            (Imm::CoreSite { site: s1, mode: m1 }, Imm::CoreSite { site: s2, mode: m2 }) => {
                s1 == s2 && m1 == m2
            }
            (
                Imm::CoreIndices {
                    first: f1,
                    second: s1,
                    cursor: c1,
                },
                Imm::CoreIndices {
                    first: f2,
                    second: s2,
                    cursor: c2,
                },
            ) => f1 == f2 && s1 == s2 && c1 == c2,
            (Imm::CoreInterp { ip: i1, depth: d1 }, Imm::CoreInterp { ip: i2, depth: d2 }) => {
                i1 == i2 && d1 == d2
            }
            (
                Imm::CoreTry {
                    ip: i1,
                    after: a1,
                    handler: h1,
                    target: t1,
                    fast_exit: f1,
                },
                Imm::CoreTry {
                    ip: i2,
                    after: a2,
                    handler: h2,
                    target: t2,
                    fast_exit: f2,
                },
            ) => i1 == i2 && a1 == a2 && h1 == h2 && t1 == t2 && f1 == f2,
            (Imm::CoreTryEnd { ip: i1, target: t1 }, Imm::CoreTryEnd { ip: i2, target: t2 }) => {
                i1 == i2 && t1 == t2
            }
            (Imm::CoreSuspend { ip: i1, mode: m1 }, Imm::CoreSuspend { ip: i2, mode: m2 }) => {
                i1 == i2 && m1 == m2
            }
            (
                Imm::ContextUpdate {
                    depth: d1,
                    index: i1,
                    op: o1,
                    prefix: p1,
                },
                Imm::ContextUpdate {
                    depth: d2,
                    index: i2,
                    op: o2,
                    prefix: p2,
                },
            ) => d1 == d2 && i1 == i2 && o1 == o2 && p1 == p2,
            _ => false,
        }
    }
}

/// An instruction opcode.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    /// A constant; the payload is the [`Imm`].
    Const,
    /// Turn a [`Type::Float`] value's raw f64 bits back into a canonical
    /// Number word: `args = [value]`. Only a NaN whose bits collide with the
    /// tag region changes, but every boundary into a `Value` word needs it.
    Canon,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    /// Wrapping 32-bit integer arithmetic (`IntAdd`/`IntSub`/`IntMul`). The
    /// operands are proven int32 and the result is `Int`; the op is exactly the
    /// spec's `ToInt32(f64 add)`, so it stays in an i32 register with no f64
    /// round trip. Emitted only by the register-body lift, where the plan already
    /// proved both operands int32.
    IntAdd,
    IntSub,
    IntMul,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
    Neg,
    BitNot,
    Not,
    Eq,
    StrictEq,
    /// The `in` operator: `args = [key, object]`, the result a `Bool`. Lowered
    /// through `binary_slow` (the property-key conversion and the non-object
    /// TypeError are the interpreter's).
    In,
    /// The `instanceof` operator: `args = [value, constructor]`, the result a
    /// `Bool`. Lowered through `binary_slow` (`@@hasInstance` may run user
    /// code).
    Instanceof,
    Lt,
    Le,
    Gt,
    Ge,
    ToNumber,
    ToString,
    ToBoolean,
    ToObject,
    FrameLoad,
    FrameStore,
    GlobalLoad,
    GlobalStore,
    /// A global/outer identifier read through the environment chain
    /// (`Step::LoadIdent`), lowered through the same `load_ident` helper the
    /// per-step path uses on its slow path.
    IdentLoad,
    /// A context (environment) slot read (`Step::LoadContextSlot`), lowered
    /// through the `load_context` helper (the env walk the interpreter shares).
    ContextLoad,
    /// A context slot store (`Step::StoreContextSlot`), lowered through
    /// `store_context`; `args = [value]`.
    ContextStore,
    /// A context slot init (`Step::InitContextSlot`), lowered through
    /// `init_context`; `args = [value]`.
    ContextInit,
    /// A fused context-slot `++`/`--` (the core `LoadContext` + `UpdateValue` +
    /// `StoreContext` lowered from `Step::UpdateContextSlot`), lowered through
    /// the shared `update_context` helper. `imm` is `Imm::ContextUpdate`;
    /// yields the prefix's new value or the postfix's old numeric value.
    ContextUpdate,
    /// The per-iteration-slot counterpart of [`Op::ContextUpdate`]
    /// (`LoadPerIteration` + `UpdateValue` + `StorePerIteration`), lowered
    /// through `update_per_iter`.
    PerIterUpdate,
    /// Push the core `try` handler frame (`Op::EnterTry`): `imm` is
    /// `Imm::Int(handler)`; the helper pushes `Vm::try_stack`.
    CoreEnterTry,
    /// Exit a core `try` region and route the normal completion
    /// (`Op::ExitTry`): `imm` is `Imm::CoreTry`; the helper runs the shared
    /// control transfer and the lowered code branches on its dispatch result.
    CoreExitTry,
    /// Finish a core `finally` (`Op::FinallyEnd`): `imm` is `Imm::CoreTryEnd`;
    /// the helper reapplies the pending control and the code dispatches on its
    /// result.
    CoreFinallyEnd,
    /// Suspend at a core `yield`/`await`: `args = [value, live..]`, `imm` is
    /// `Imm::CoreSuspend`; lowers to the shared `yield_suspend`/`await_suspend`
    /// helper and returns `DISPATCH_SUSPEND`.
    CoreSuspend,
    /// Assemble a core template literal (`Op::TemplateJoin`): `args` are the
    /// substitution values in source order, `imm` is `Imm::CoreSite` addressing
    /// `SideTables::templates`.
    CoreTemplateJoin,
    /// A core tagged-template call (`Op::TaggedTemplate`): `args = [this, tag]`,
    /// substitutions live in `Vm::args`, `imm` is `Imm::CoreSite` addressing
    /// `SideTables::template_literals`.
    CoreTaggedTemplate,
    /// The core vector `Op::Call` (`a = NONE_A`): `args = [this, callee]`,
    /// arguments live in `Vm::args`, `imm` is `Imm::Int(direct_eval)`.
    CoreCallVector,
    /// The core vector `Op::TailCall` (`a = NONE_A`).
    CoreTailCallVector,
    /// The core vector `Op::Construct` (`a = NONE_A`): `args = [callee]`,
    /// arguments live in `Vm::args`.
    CoreConstructVector,
    /// Save the core completion/pending-control snapshot (`Op::Completion`
    /// a = 3): `imm` is `Imm::Int(handler)`.
    CompletionSave,
    /// Restore the core completion/pending-control snapshot (`Op::Completion`
    /// a = 4): `imm` is `Imm::Int(handler)`.
    CompletionRestore,
    /// Begin a statement-list completion scope (`Op::Completion` a = 5).
    CompletionListBegin,
    /// End a statement-list completion scope (`Op::Completion` a = 6).
    CompletionListEnd,
    /// The `for (let ... in/of ...)` per-iteration environment: the first
    /// iteration's fresh bindings (`Step::EnterPerIteration`), the later
    /// iterations' copies (`Step::PerIteration`), and their reads and writes
    /// (`Step::LoadPerIteration`/`StorePerIteration`). Lowered through the same
    /// helpers the per-step path calls; `imm` is the step index for the two
    /// enter forms and the `Imm::Context` depth/index for the slot ops.
    PerIterEnter,
    PerIterNext,
    PerIterLoad,
    PerIterStore,
    /// A block-scope exit (`Step::LeaveBlock`): pops the environment stack
    /// through `leave_block`; no value, no args.
    LeaveBlock,
    /// `typeof` of the operand (`Step::TypeofTop`), through `typeof_top`.
    /// Pure — the operator never runs user code (it does not consult
    /// `Symbol.toStringTag`).
    TypeofTop,
    MemberLoad,
    MemberStore,
    /// A named member update (`o.x++` / `o.x--`): `args = [object, old]`,
    /// `imm` is [`Imm::MemberUpdate`]. Emitted by the lift for
    /// `Step::UpdateMemberName`; the lowering computes `ToNumeric(old) ± 1`
    /// inline for a Number, stores it through the validated named store, and
    /// takes the runtime helper for every other old value. Yields the prefix's
    /// new value or the postfix's old numeric value.
    MemberUpdate,
    /// A speculative member-value cell load: `object`'s `atom` data-property
    /// value read straight from the `member_value_cells` cache, safe for any
    /// receiver (a non-Object yields a dummy) and validated by the covering
    /// [`Op::MemberGuard`].
    MemberCellLoad,
    /// The validity guard for an [`Op::MemberCellLoad`] (args: the object, then
    /// the speculative value): when the cell still matches `object`'s live id,
    /// name and generation AND holds the speculative value, that value is the
    /// read; otherwise the full `get_member_name` helper serves it. Never traps.
    MemberGuard,
    /// The fused named read (`emit_named_read`'s `MemberCellLoad` + `MemberGuard`
    /// after `pass/fuse_member_read`): `args = [object]`, `imm` the atom. Validates
    /// the value cell for `(object, atom)` against the live id/name/generation and
    /// serves the cell's live value; a miss takes the same map/chain/field/helper
    /// chain the guard's slow path does. One probe instead of the pair's two, and
    /// no speculative-versus-live value re-check (the value is loaded after the
    /// validation, so it cannot be stale).
    MemberRead,
    ElementLoad,
    /// Prepare the write-side key for a computed compound read/write
    /// (`a[k] += v`, `a[k]++`): args `[object, key]`, result the key to use for
    /// both the read and the write. A nullish receiver throws before any
    /// conversion (spec 13.3.3 step 3 precedes step 6); an Object/Function key
    /// is converted by `ToPropertyKey` exactly once (it may run user code); a
    /// primitive key passes through raw so the element read keeps its inline
    /// numeric-index path. The covering [`Op::ElementLoad`]/[`Op::ElementStore`]
    /// consume the result, so the key's `ToPropertyKey` runs once.
    ElementKey,
    ElementStore,
    NewObject,
    NewArray,
    /// The non-fused array literal steps (I6-0b). The container rides as the
    /// op's argument/result (the per-step path keeps it on the work stack, and
    /// the VM's `array_index_stack` tracks the element index between steps);
    /// the lowering calls the same `array_begin`/`array_element`/`array_end`
    /// helpers. `ArrayElement` is `args = [array, value]`; `ArrayEnd` is
    /// `args = [array]`; both yield the array.
    ArrayBegin,
    ArrayElement,
    ArrayEnd,
    /// The non-fused object literal steps (I6-0b), the same container-threading
    /// shape. `ObjectInitName` is
    /// `args = [object, value, name, set_name, shorthand]` — the last three are
    /// the compile-time payload the helper reads; it yields the object.
    ObjectBegin,
    ObjectInitName,
    /// The vector-call argument steps. The argument vector lives in the VM
    /// (`Vm::args` + `args_base_stack`), built and consumed by helpers, so these
    /// carry no result and the lowering calls the same `args_base`/
    /// `args_push`/`args_spread` helpers the per-step path uses. `ArgsPush` is
    /// `args = [value]`; `ArgsSpread` is `args = [iterable]`.
    ArgsBase,
    ArgsPush,
    ArgsSpread,
    NewClosure,
    /// A hoisted function declaration's store (`Step::FunctionDeclInit`): the
    /// helper reads the step payload by index and stores the closure into its
    /// frame or context slot; no value.
    FunctionDecl,
    Call,
    /// A `Function.prototype.apply`/`call` call site: `args = [callee, resolved,
    /// thisArg, a1..aN]`, `imm` is `Int(0)` for `apply` and `Int(1)` for `call`.
    /// Lowered through the shared `call_apply` helper, which handles the
    /// intrinsic fast path and the shadowed fallback exactly like the
    /// interpreter.
    CallApply,
    /// A direct-eval call: `args = [this, callee, a1..aN]`. Lowered through
    /// `call_slow` with `direct_eval = 1`, so it skips the inline lanes the way
    /// the interpreter's direct-eval path does.
    CallEval,
    /// A proper tail call: `args = [this, callee, a1..aN]`, `imm` is
    /// `Int(direct_eval)`. Lowered through the shared `tail_call` helper; when
    /// the helper replaces the frame the compiled entry returns immediately and
    /// the runtime loops on the replacement body.
    TailCall,
    /// A Stage-B builtin intrinsic call (`Step::CallIntrinsic`): `args = [this,
    /// callee, a1..aN]`, `imm` is the `runtime::ir::Intrinsic` discriminant. The
    /// lowering reproduces the per-step fast path — a `%`-identity gate on the
    /// callee, an inline `Math` op or a narrow helper, with the general call as
    /// the fallback — so a lifted body keeps the per-step inlining. Modelled as
    /// an opaque call for now: the op carries no speculative premise until I4b.
    Intrinsic,
    /// A template-literal quasi (`Step::PushStr`): the helper reads the
    /// `JsString` payload back from the running body via `imm`'s step index
    /// and yields the value. Net stack +1.
    StringPush,
    /// A template substitution's `ToString` fence (`Step::TemplateSub`):
    /// `args = [value]`. A primitive with a side-effect-free `ToString`
    /// passes through, and the join spells it; Net stack 0.
    StringSub,
    /// The fused assembly of a whole template literal (`Step::TemplateJoin`):
    /// `args` are the substitution values in source order, with the `quasis`
    /// payload read back from the running body via `imm`'s step index. Net
    /// stack `-(args.len()) + 1`.
    StringTemplate,
    /// A tagged-template call (`Step::TaggedTemplate`): `args = [this, tag]`,
    /// with the (substitution-consuming) payload read back via `imm`'s step
    /// index. Net stack −1.
    TaggedTemplate,
    Construct,
    /// The fused plain-argument construct: `args = [callee, a1..aN]` in the
    /// working region, with no `ArgsBase`/`ArgsPush` argument vector.
    ConstructArgs,
    /// A speculation guard. When it fails the body retires and the
    /// interpreter resumes at the current step.
    Check,
    /// A type guard: `args[0]`'s runtime value is asserted to have the result
    /// type, so ops it dominates may lower tag-free. `args[1..]` is the live
    /// operand stack (bottom to top), mirroring [`Op::Check`]. On success the
    /// result is `args[0]` re-typed; on failure the body retires and the
    /// interpreter resumes at `imm`'s step.
    GuardType,
    /// A callee guard (I5c-2b): `args[0]` (a call site's callee `Value`) is
    /// asserted to equal `args[1]` (the expected callee, a constant `Value` —
    /// the box identity), so a splice the caller compiled for that callee is
    /// valid. `args[2..]` is the live operand stack (bottom to top), like
    /// [`Op::GuardType`], and `imm` is the step to resume at. On success the
    /// result is `args[0]`; on failure the body retires and the interpreter
    /// resumes at `imm`'s step.
    GuardCallee,
    /// A deopt-only frame-slot materialization: `args = [value]` and `imm` is
    /// the slot. Emitted by `mem2reg` immediately before the guard it belongs
    /// to; the guard's cold deopt branch writes the slot (canonicalizing a raw
    /// `Float` to a `Value` word) before returning `DISPATCH_DEOPT`, so a
    /// normal successful execution never pays the store or its
    /// canonicalization.
    DeoptStore,
    /// A callee identity comparison for a spliced call site: `args = [callee,
    /// expected]`, the result a `Bool`. The splice branches on it instead of
    /// deopting, because a deopt at a mid-expression call would resume the
    /// interpreter at that call step, whose operand stack also holds every
    /// value the enclosing expression evaluated before it — state the splice
    /// cannot mirror. A mismatch therefore falls through to the ordinary call.
    CalleeEq,
    /// Throw a TDZ `ReferenceError` (spec 6.2.1.6.6) when the frame slot holds
    /// the uninitialized marker. Reads the slot; has no result.
    TdzCheck,
    /// Write the statement-completion register to `undefined` and mark it
    /// empty (spec 6.2.2.3).
    CompletionReset,
    /// Write the statement-completion register to the operand, marked
    /// non-empty (spec 6.2.2.4). The register lives on the `Vm`, not in a
    /// [`Heap`] region, so both ops are modelled as `World` writes.
    CompletionStore,
    /// Normalize the statement-completion register (spec 6.2.2.3): if it is
    /// empty, set it to `undefined` and mark it non-empty. Like the set/reset
    /// ops this writes the activation directly.
    CompletionNormalize,
    /// Store a `switch` discriminant into the activation (`Op::Switch` a=0);
    /// `args = [discriminant]`. Modelled as a `World` write because the value
    /// lives on the activation, not in a [`Heap`] region.
    SwitchDisc,
    /// Strict-equality test against the stored `switch` discriminant
    /// (`Op::Switch` a=1); `args = [test]`, the result a `Bool`. `imm` is the
    /// absolute target the interpreter's helper records (unused by the branch).
    SwitchTest,
    /// A `for-of` head (`Step::ForOfBegin`): opens the iteration, seeding the
    /// fast-array cursor; `imm` is the step index (the helper reads the head
    /// payload), `args = [rhs]`. Net stack −1 (pops the receiver).
    ForOfBegin,
    /// A fused `for-of` fetch-and-bind (`Step::ForOfNextBindLocal`): the
    /// result is the code (1 = element bound to `imm`'s slot, 0 = done), which
    /// the branch terminator tests. `args` empty; `imm` carries the bind slot
    /// and the fast-array cursor slots.
    ForOfNextBindLocal,
    /// A `for-of` close (`Step::ForOfClose`): `for_of_close()`.
    ForOfClose,
    /// A `for-in` head (`Step::ForInBegin`): opens the enumeration; `args =
    /// [rhs]`. Net stack −1 (pops the receiver).
    ForInBegin,
    /// A `for-in` fetch (`Step::ForInNext`): the result is the key, or
    /// `undefined` when the enumeration is done (a for-in key is always a
    /// string, so the sentinel is exact); the branch terminator tests it and
    /// passes it to the bind block.
    ForInNext,
    /// A `for-of`/`for-in` local bind (`Step::ForOfBindLocal`): pops the value
    /// into `imm`'s frame slot. Net stack −1.
    ForOfBindLocal,
    /// A generic `++`/`--` on `args[0]` (`ToNumeric(x) ± 1`, BigInt-aware),
    /// lowered through the `update_value_slow` helper; `imm` is the `UpdateOp`
    /// discriminant. Used by the non-`Counter` fused-loop head, whose counter
    /// is not Number-proven.
    UpdateValue,
    /// The postfix `++`/`--` form of [`Op::UpdateValue`]: same `args = [old]`
    /// and `imm` (the `UpdateOp` discriminant), returning the new value, and
    /// writing the old `ToNumeric` value (`old_numeric`) into the working
    /// region's reserved scratch slot for a following [`Op::WorkLoad`]. Used by
    /// the core-ISA `IncDec`/`UpdateValue` postfix forms, which push the old
    /// numeric value as the expression result.
    UpdateValueWithOld,
    /// Load the working-region scratch slot written by
    /// [`Op::UpdateValueWithOld`]. Modelled as an opaque effect so no pass can
    /// reorder or eliminate it across a later update.
    WorkLoad,
    /// The core body's whole-literal object create (`Op::NewObject` a=1):
    /// `args` are the property values in source order and `imm` is
    /// [`Imm::CoreSite`] addressing `SideTables::name_slices`.
    CoreObjectFast,
    /// A computed-key object literal element (`Op::ObjectKey` bit 0):
    /// `args = [object, key, value]`, `imm` is `Imm::Bool` for `set_name`.
    ObjectInitComputed,
    /// An object spread element (`Op::ObjectSpread`): `args = [object, from]`.
    ObjectSpread,
    /// `Op::ObjectKeyToPropertyKey`: `args = [key]`, result the property-key
    /// value (String or Symbol).
    ObjectKeyToPropertyKey,
    /// An array spread element (`Op::ArraySpread`): `args = [array, iterable]`.
    ArraySpread,
    /// An elision in a hole-bearing array literal (`Op::ArrayHole`).
    ArrayHole,
    /// A core closure/object-literal method/accessor site (`Op::CreateClosure`
    /// / `Op::CreateArrow`): `imm` is [`Imm::CoreSite`] addressing
    /// `SideTables::closures`, and `args` carries the receiver (and key for a
    /// computed method) the site consumes; the result is the closure or the
    /// receiver object.
    CoreClosure,
    /// A core block/function/loop declaration site (`Op::EnterBlock`): `imm`
    /// is [`Imm::CoreSite`] addressing `SideTables::declarations`.
    CoreEnterBlock,
    /// A core per-iteration environment op (`Op::PerIteration`): `imm` is
    /// [`Imm::CoreSite`] whose `site` addresses `SideTables::name_lists` and
    /// whose `mode` is the interpreter sub-case (0 each, 1 enter, 2 TDZ).
    CorePerIteration,
    /// A core `for-in` head (`Op::ForInBegin`): `args = [rhs]`, `imm` is
    /// [`Imm::CoreIndices`] carrying the absolute `(top, end)` instruction
    /// boundaries.
    CoreForInBegin,
    /// A core `for-of` head (`Op::ForOfBegin`): `args = [rhs]`, `imm` is
    /// [`Imm::CoreIndices`] carrying the absolute `(top, end)` instruction
    /// boundaries.
    CoreForOfBegin,
    /// The stack-binding form of a core `for-of` fetch (`Op::ForOfNext` with
    /// `a = NO_FOR_OF_BIND`): returns a canonical `Bool` code and writes the
    /// element into the working-region scratch slot (`WorkLoad` reads it on
    /// the back edge).
    CoreForOfNextStack,
    /// A pattern `for-in`/`for-of` binding (`ForInBind`/`ForOfBind` a=2):
    /// `args = [value]`, `imm` is [`Imm::CoreSite`] addressing
    /// `SideTables::for_bindings`.
    CoreForBinding,
    /// `ForInRestore`/`ForOfRestore`: pop the per-iteration environment.
    CoreRestorePerIteration,
    /// The core reference-machinery ops, lowered through the same helpers the
    /// `Step` interpreter uses.
    ResolveVarIdent,
    ResolveIdentStore,
    StoreIdent,
    PutVarReference,
    PutVarReferenceOp,
    UpdateVarReference,
    PopVarReference,
    GetVarReference,
    TypeofIdent,
    ThisValue,
    NewTarget,
    SetFunctionName,
    /// The computed form of a core member update (`Op::UpdateMember` bit 2):
    /// `args = [object, key, old]`, `imm` is `Imm::Int(update_a)`.
    UpdateMemberComputed,
    /// A core string-builder bind/store placeholder (`Op::BuilderBind` /
    /// `Op::BuilderStore`): `imm` is `Imm::Slot(slot)`.
    BuilderBind,
    BuilderStore,
    /// The core string-builder append/length leaf ops (`LeafOp::BuilderAppend`
    /// / `LeafOp::BuilderLength`): `imm` is `Imm::Slot(slot)`; the append takes
    /// `args = [right]` and yields no value, the length takes no args and
    /// yields the counted length.
    BuilderAppend,
    BuilderLength,
    /// A whole-pattern binding initialization (`Op::Destructure` a=14/15):
    /// `args = [value]`, `imm` is `Imm::CoreSite { site, mode }` where `site`
    /// addresses `SideTables::patterns` and `mode` is 1 for `DeclInit` (bind in
    /// the lexical environment) and 0 for assignment (resolve and store).
    /// Yields the initialized value.
    CoreBindPattern,
    /// A core RegExp literal (`Op::NewRegExp`): `imm` is
    /// `Imm::CoreSite { site, mode: 0 }` addressing `SideTables::regexps`.
    CoreRegExpLiteral,
    /// `Op::SuperBase`: `GetThisBinding` then `GetSuperBase`; yields the base.
    GetSuperBase,
    /// Boolean conjunction of canonical `Value` booleans: `args = [b1, b2, ..]`,
    /// result a canonical Boolean true when every operand is truthy. Pure.
    And,
    /// A speculative, non-deopting member-cell probe for the core lift's
    /// loop-invariant-read guard: `args = [object]`, `imm` the atom. Yields the
    /// speculative value from `member_value_cells` when the cell matches the
    /// live object id/name/generation, else `UNINITIALIZED_BITS` (a sentinel no
    /// JS value can carry). Never traps and never calls a helper.
    MemberCellProbe,
    /// The global-cell counterpart of [`Op::MemberCellProbe`]: `args = []`,
    /// `imm` the atom; yields the cached global value when the cell matches the
    /// live global object id/generation and name, else `UNINITIALIZED_BITS`.
    GlobalCellProbe,
    /// The core hoist guard's value classification: `args = [value]`, `imm` is
    /// the mode (low two bits: 0 = not an object/function, 1 = Number, 2 = exact
    /// int32, 3 = not an object/function and not a BigInt/Symbol; bit 2 also
    /// rejects the `UNINITIALIZED_BITS` probe sentinel); yields a canonical
    /// Boolean. Pure.
    HoistValueCheck,
    /// The `JitCallContext::globals_unshadowed` flag as a canonical Boolean
    /// (the `Step` global guard's env gate). Pure.
    GlobalsUnshadowed,
}

impl Op {
    /// The default effect set for the op.
    ///
    /// This is the *sound* default: an arithmetic or comparison op may invoke
    /// `valueOf`/`toString`, so it reads and writes the world until the typer
    /// or the lift proves its operands are primitive. A pass must narrow this
    /// with what it knows, never assume it away.
    #[must_use]
    pub fn default_effects(self) -> Effects {
        use Effects as E;
        match self {
            Op::Const
            | Op::Canon
            | Op::IntAdd
            | Op::IntSub
            | Op::IntMul
            | Op::StrictEq
            | Op::ToBoolean
            | Op::Not
            | Op::Check
            | Op::GuardType
            | Op::GuardCallee
            | Op::CalleeEq => E::pure(),
            Op::TdzCheck => E::read(Heap::Slots),
            Op::FrameLoad => E::read(Heap::Slots),
            Op::FrameStore | Op::DeoptStore => E::write(Heap::Slots),
            Op::GlobalLoad => E::read(Heap::Globals),
            Op::GlobalStore => E::write(Heap::Globals),
            Op::IdentLoad => E::read(Heap::Globals),
            Op::MemberLoad => E::read(Heap::Slots).union(E::read(Heap::Elements)),
            Op::MemberStore => E::write(Heap::Slots)
                .union(E::write(Heap::Elements))
                .union(E::write(Heap::Members)),
            Op::MemberCellLoad | Op::MemberCellProbe => {
                E::read(Heap::Slots).union(E::read(Heap::Members))
            }
            Op::GlobalCellProbe => E::read(Heap::Globals),
            Op::MemberGuard | Op::MemberRead => E::call(),
            Op::And | Op::HoistValueCheck | Op::GlobalsUnshadowed => E::pure(),
            Op::ElementLoad => E::read(Heap::Elements),
            // `ToPropertyKey` on an object key may run user code (toString).
            Op::ElementKey => E::call(),
            Op::ElementStore => E::write(Heap::Elements).union(E::write(Heap::Members)),
            Op::CompletionReset | Op::CompletionStore | Op::CompletionNormalize => {
                E::write(Heap::World)
            }
            Op::SwitchDisc => E::write(Heap::World),
            Op::SwitchTest => E::call(),
            Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Div
            | Op::Mod
            | Op::Pow
            | Op::BitAnd
            | Op::BitOr
            | Op::BitXor
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::Neg
            | Op::BitNot
            | Op::Eq
            | Op::In
            | Op::Instanceof
            | Op::Lt
            | Op::Le
            | Op::Gt
            | Op::Ge
            | Op::ToNumber
            | Op::ToString
            | Op::ToObject
            | Op::NewObject
            | Op::NewArray
            | Op::NewClosure
            | Op::FunctionDecl
            | Op::Call
            | Op::CallApply
            | Op::CallEval
            | Op::TailCall
            | Op::Intrinsic
            | Op::Construct
            | Op::ConstructArgs
            | Op::ArrayBegin
            | Op::ArrayElement
            | Op::ArrayEnd
            | Op::ObjectBegin
            | Op::ObjectInitName
            | Op::ArgsBase
            | Op::ArgsPush
            | Op::ArgsSpread
            | Op::ContextLoad
            | Op::ContextStore
            | Op::ContextInit
            | Op::ContextUpdate
            | Op::PerIterUpdate
            | Op::StringPush
            | Op::StringSub
            | Op::StringTemplate
            | Op::TaggedTemplate
            | Op::ForOfBegin
            | Op::ForOfNextBindLocal
            | Op::ForOfClose
            | Op::ForInBegin
            | Op::ForInNext
            | Op::ForOfBindLocal
            | Op::UpdateValue
            | Op::UpdateValueWithOld
            | Op::WorkLoad
            | Op::MemberUpdate
            | Op::PerIterEnter
            | Op::PerIterNext
            | Op::PerIterLoad
            | Op::PerIterStore
            | Op::LeaveBlock
            | Op::CoreObjectFast
            | Op::ObjectInitComputed
            | Op::ObjectSpread
            | Op::ObjectKeyToPropertyKey
            | Op::ArraySpread
            | Op::ArrayHole
            | Op::CoreClosure
            | Op::CoreEnterBlock
            | Op::CorePerIteration
            | Op::CoreForInBegin
            | Op::CoreForOfBegin
            | Op::CoreForOfNextStack
            | Op::CoreForBinding
            | Op::CoreRestorePerIteration
            | Op::ResolveVarIdent
            | Op::ResolveIdentStore
            | Op::StoreIdent
            | Op::PutVarReference
            | Op::PutVarReferenceOp
            | Op::UpdateVarReference
            | Op::PopVarReference
            | Op::GetVarReference
            | Op::TypeofIdent
            | Op::ThisValue
            | Op::NewTarget
            | Op::SetFunctionName
            | Op::UpdateMemberComputed
            | Op::BuilderBind
            | Op::BuilderStore
            | Op::BuilderAppend
            | Op::BuilderLength
            | Op::CoreBindPattern
            | Op::CoreRegExpLiteral
            | Op::CoreEnterTry
            | Op::CoreExitTry
            | Op::CoreFinallyEnd
            | Op::CoreSuspend
            | Op::CoreTemplateJoin
            | Op::CoreTaggedTemplate
            | Op::CoreCallVector
            | Op::CoreTailCallVector
            | Op::CoreConstructVector
            | Op::CompletionSave
            | Op::CompletionRestore
            | Op::CompletionListBegin
            | Op::CompletionListEnd
            | Op::GetSuperBase => E::call(),
            Op::TypeofTop => E::pure(),
        }
    }
}

/// A single SSA instruction.
#[derive(Clone, Debug)]
pub struct Inst {
    pub op: Op,
    pub args: Vec<ValueId>,
    /// The produced value, or `None` for an effect-only instruction.
    pub result: Option<ValueId>,
    /// The result type (`Type::Never` when there is no result).
    pub ty: Type,
    pub effects: Effects,
    pub imm: Imm,
    /// The core instruction index to resume at if this instruction's helper
    /// raises a pending error (the core interpreter's post-instruction `ip`),
    /// or `u32::MAX` for a `Step`-lifted instruction / synthesized op. The
    /// core lift stamps every instruction it emits, so a helper-thrown error
    /// inside compiled code routes through the core body's instruction-indexed
    /// handler table.
    pub core_ip: u32,
}

/// A block terminator.
#[derive(Clone, Debug)]
pub enum Term {
    Jump {
        target: BlockId,
        args: Vec<ValueId>,
    },
    Branch {
        cond: ValueId,
        then_block: BlockId,
        then_args: Vec<ValueId>,
        else_block: BlockId,
        else_args: Vec<ValueId>,
    },
    Return(Option<ValueId>),
    /// An uncaught `throw`: the value plus the interpreter ip the throw site
    /// reports (the escaping machinery closes open for-of iterators up to it).
    /// A body with a try/finally never lifts, so no in-body handler exists.
    Throw {
        value: ValueId,
        ip: u64,
    },
    Unreachable,
}

/// A basic block: parameters, instructions, and a terminator.
#[derive(Clone, Debug, Default)]
pub struct Block {
    /// The block parameters, which are the SSA phis: their values are defined
    /// by the incoming edge arguments.
    pub params: Vec<ValueId>,
    pub insts: Vec<Inst>,
    /// `None` only while a block is under construction; `verify` rejects a
    /// block with no terminator.
    pub term: Option<Term>,
}

/// A control-flow graph. Blocks are addressed by index; the entry is block 0.
#[derive(Clone, Debug)]
pub struct Function {
    blocks: Vec<Block>,
    value_types: Vec<Type>,
    entry: BlockId,
    /// Frame slots whose entry value the body does not write: the parameters
    /// (`0..arity`), plus the `this` and `arguments` slots when the body uses
    /// them. The caller fills them, so a type inferred from the body's own
    /// stores does not describe their value on entry — a slot stored only
    /// inside a loop is still whatever the caller passed on the first
    /// iteration.
    extern_slots: Vec<u32>,
}

impl Function {
    /// A new function with a single empty entry block.
    #[must_use]
    pub fn new() -> Self {
        Function {
            blocks: vec![Block::default()],
            value_types: Vec::new(),
            entry: 0,
            extern_slots: Vec::new(),
        }
    }

    /// Record a slot whose entry value comes from the caller (`0..arity` and
    /// the `this`/`arguments` slots).
    pub fn push_extern_slot(&mut self, slot: u32) {
        if !self.extern_slots.contains(&slot) {
            self.extern_slots.push(slot);
        }
    }

    /// Whether the body's own stores fully define `slot`'s value.
    #[must_use]
    pub fn is_extern_slot(&self, slot: u32) -> bool {
        self.extern_slots.contains(&slot)
    }

    /// The entry block.
    #[must_use]
    pub fn entry(&self) -> BlockId {
        self.entry
    }

    /// The number of blocks.
    #[must_use]
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// The number of values allocated.
    #[must_use]
    pub fn value_count(&self) -> u32 {
        self.value_types.len() as u32
    }

    /// The block with id `id`.
    ///
    /// # Panics
    /// Panics if `id` is not a valid block.
    #[must_use]
    pub fn block(&self, id: BlockId) -> &Block {
        &self.blocks[id as usize]
    }

    /// The block with id `id`, mutably.
    ///
    /// # Panics
    /// Panics if `id` is not a valid block.
    pub fn block_mut(&mut self, id: BlockId) -> &mut Block {
        &mut self.blocks[id as usize]
    }

    /// The type of a value.
    ///
    /// # Panics
    /// Panics if `v` is not a valid value.
    #[must_use]
    pub fn value_type(&self, v: ValueId) -> Type {
        self.value_types[v as usize]
    }

    /// Every value's type, indexed by [`ValueId`].
    #[must_use]
    pub fn value_types(&self) -> &[Type] {
        &self.value_types
    }

    pub(crate) fn push_value(&mut self, ty: Type) -> ValueId {
        let id = self.value_types.len() as ValueId;
        self.value_types.push(ty);
        id
    }

    /// Overwrite a value's type. The narrowing pass uses this to tighten a
    /// load's or an arithmetic result's type once it has proven the value
    /// numeric — the lowering reads [`value_type`](Self::value_type), not
    /// [`Inst::ty`], so a mutation of the instruction alone is not enough.
    ///
    /// # Panics
    /// Panics if `v` is not a valid value.
    pub(crate) fn set_value_type(&mut self, v: ValueId, ty: Type) {
        self.value_types[v as usize] = ty;
    }

    pub(crate) fn push_block(&mut self) -> BlockId {
        let id = self.blocks.len() as BlockId;
        self.blocks.push(Block::default());
        id
    }
}

impl Default for Function {
    fn default() -> Self {
        Function::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lattice_joins_by_case() {
        assert_eq!(Type::Never.join(Type::Int), Type::Int);
        assert_eq!(Type::Int.join(Type::Number), Type::Number);
        assert_eq!(Type::Number.join(Type::Int), Type::Number);
        assert_eq!(Type::Int.join(Type::Int), Type::Int);
        assert_eq!(Type::String.join(Type::Object), Type::Unknown);
        assert_eq!(Type::Unknown.join(Type::Int), Type::Unknown);
    }

    #[test]
    fn effects_classify_and_clobber() {
        let load = Effects::read(Heap::Elements);
        let store = Effects::write(Heap::Elements);
        let call = Effects::call();
        assert!(!load.is_pure());
        assert!(Effects::pure().is_pure());
        assert!(call.may_read(Heap::Globals) && call.may_write(Heap::Globals));
        // A world write clobbers an element read even though the buckets differ.
        assert!(call.may_clobber_reads_of(load));
        // A slots write does not clobber an element read.
        assert!(!Effects::write(Heap::Slots).may_clobber_reads_of(load));
        assert!(store.may_clobber_reads_of(load));
        // A read never clobbers.
        assert!(!load.may_clobber_reads_of(load));
    }

    #[test]
    fn default_effects_are_sound() {
        assert!(Op::StrictEq.default_effects().is_pure());
        // A guard neither reads nor writes; dropping it would drop the
        // speculation, so `dce` keeps it explicitly.
        assert!(Op::GuardType.default_effects().is_pure());
        // Loose equality can coerce, so it is a world effect.
        assert!(Op::Eq.default_effects().may_read(Heap::World));
        assert!(Op::Add.default_effects().may_read(Heap::World));
        assert!(Op::FrameLoad.default_effects().may_read(Heap::Slots));
        assert!(Op::FrameStore.default_effects().may_write(Heap::Slots));
    }

    #[test]
    fn a_member_write_clobbers_a_members_read() {
        // `Heap::Members` is the member-value cell cache: any member/element
        // store or any call must invalidate a cell read, or LICM would hoist a
        // read across the store that changed its value.
        let read = Effects::read(Heap::Members);
        assert!(Op::MemberStore.default_effects().may_clobber_reads_of(read));
        assert!(
            Op::ElementStore
                .default_effects()
                .may_clobber_reads_of(read)
        );
        assert!(Op::Call.default_effects().may_clobber_reads_of(read));
        assert!(Effects::call().may_write(Heap::Members));
        // A frame-slot write does not.
        assert!(!Op::FrameStore.default_effects().may_clobber_reads_of(read));
    }
}
