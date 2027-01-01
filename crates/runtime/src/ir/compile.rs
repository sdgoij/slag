use super::*;

// ---------------------------------------------------------------------------
// Compiler
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Fixup {
    Jump(usize, usize),
    JumpIfFalse(usize, usize),
    JumpIfTrue(usize, usize),
    JumpIfFalseKeep(usize, usize),
    JumpIfTrueKeep(usize, usize),
    JumpIfNullishKeep(usize, usize),
    JumpIfNotNullishKeep(usize, usize),
    /// The for-of loop's `(top, end)` step span, carried on `ForOfBegin` so a
    /// `break`/`continue` whose target lies outside the loop (the transfer
    /// leaves it, skipping the compiled `ForOfClose`) closes its iterator.
    ForOfBoundary(usize, usize, usize),
    /// The for-in loop's `(top, end)` step span, carried on `ForInBegin` so a
    /// `break`/`continue` that leaves the loop drops its enumeration state
    /// (`end` is the loop's break target, exclusive).
    ForInBoundary(usize, usize, usize),
    AsyncForOfBoundary(usize, usize, usize),
    /// The fused relational-imm loop test (Cut 4): the step's `target` is
    /// resolved at compile end; op/slot/imm were fixed at emission.
    JumpIfRelImm {
        index: usize,
        label: usize,
        op: BinaryOp,
        slot: usize,
        imm: f64,
    },
    /// The fused strict-equality-imm branch: the step's `target` resolves
    /// at compile end; `neq` (the source `!==` form) picks the variant.
    JumpIfStrictEqImm {
        index: usize,
        label: usize,
        neq: bool,
        slot: usize,
        imm: f64,
    },
    /// The fused relational-imm loop test on a declared top-level var (the
    /// fast-script variant of `JumpIfRelImm`).
    JumpIfRelGlobalImm {
        index: usize,
        label: usize,
        op: BinaryOp,
        name: crux::AtomId,
        imm: f64,
    },
    /// The fused relational loop test with a fast-binding limit
    /// (`Step::JumpIfRelLimit`): the step's `target` resolves at compile end;
    /// op/slot/limit were fixed at emission.
    JumpIfRelLimit {
        index: usize,
        label: usize,
    },
    /// The fused canonical loop head's jump targets (Cut 15): both labels
    /// resolve at compile end like the jump fixups.
    FastLoopHead(usize, usize, usize),
    /// The hoisted-loop guard (`Step::TypedArrayLengthHoist`): the step's
    /// `target` resolves at compile end (the general per-iteration loop's
    /// entry).
    TypedArrayLengthHoist {
        index: usize,
        label: usize,
    },
    /// The member-read hoist guard (`Step::HoistMemberGuard`): the step's
    /// `target` resolves at compile end (the general per-iteration loop).
    HoistMemberGuard {
        index: usize,
        label: usize,
    },
    /// The global-read hoist guard (`Step::HoistGlobalGuard`): `target`
    /// resolves at compile end.
    HoistGlobalGuard {
        index: usize,
        label: usize,
    },
    Break(usize, usize),
    Continue(usize, usize),
    JumpIfChainShort(usize, usize),
    Exit(usize, usize),
    ForInNext(usize, usize),
    ForOfNext(usize, usize),
    ForOfNextBindLocal(usize, usize),
    DestructureUndef(usize, usize),
    AsyncForOfNext(usize, usize),
    SwitchTest(usize, usize),
    YieldStarNext(usize, usize),
    YieldStarResume(usize, usize, usize, usize),
    AsyncYieldStarNext(usize, usize),
    AsyncYieldStarInspect(usize, usize),
    AsyncYieldStarResume(usize, usize, usize, usize),
}

/// Cut 50/M2: the largest plain-argument count compiled as the fast
/// `CallFast`/`TailCallFast` form (`[this, callee, a1..aN]` on the stack,
/// no argument-vector machinery). More arguments — or any spread — take the
/// vector form (`ArgsBase`/`ArgsPush`/`ArgsSpread` + the vector
/// `Call`/`TailCall`). The `argc` field is `u8`, and the JIT's in-frame leaf
/// probe handles any count that fits the working buffer; the two `[Value;
/// FAST_CALL_MAX_ARGS]` stack buffers (`do_call_apply`, `run_inline_leaf`)
/// grow with it, so the cap is a stack-size tradeoff. 64 was measured
/// (gap-close M2, 2026-09-02): the 33-arg wide call at the fast form runs
/// ~29x faster in the JIT and ~1.9x faster interpreted than the vector form
/// (jit 1ms vs 29ms, interp 22ms vs 42ms per 200K — the vector form's
/// `ArgsBase`/`ArgsPush` per-arg protocol and the `split_off` rebuild were
/// the cost). 65+ plain args still take the vector form.
pub(crate) const FAST_CALL_MAX_ARGS: usize = 64;

#[derive(Debug)]
enum Scope {
    Loop {
        break_target: usize,
        break_count: usize,
        continue_target: usize,
        continue_count: usize,
    },
    Switch {
        break_target: usize,
        break_count: usize,
    },
    Label {
        name: crux::AtomId,
        break_target: usize,
        break_count: usize,
        continue_target: Option<(usize, usize)>,
    },
    Iteration {
        open: usize,
        closed: usize,
        continue_target: usize,
        break_target: usize,
    },
}

/// Whether string literals compile into the per-body constant pool
/// ([`Step::PushConst`]) instead of the per-evaluation [`Step::PushStr`].
/// Default on; `SLAG_CONST_POOL=0` restores the old emission, so the fallback
/// stays in the binary for A/B measurement. Resolved once per process.
fn const_pool_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SLAG_CONST_POOL").map_or(true, |value| value != "0"))
}

#[derive(Default)]
struct Compiler {
    steps: Vec<Step>,
    /// The body's constant pool ([`Step::PushConst`]). A literal is boxed once
    /// here at compile time instead of once per evaluation.
    consts: Vec<Value>,
    handlers: Vec<Handler>,
    labels: HashMap<usize, usize>,
    fixups: Vec<Fixup>,
    scope_stack: Vec<Scope>,
    scope_count: usize,
    next_label: usize,
    /// Whether the enclosing function is an async generator: `yield*` then
    /// delegates through the async-iterator protocol with awaited results.
    is_async_generator: bool,
    /// Whether the enclosing function is resumable (a generator or async). Its
    /// per-iteration environments are created and restored by the resumable
    /// driver around each suspension, so a closure created inside one is not
    /// statically addressable through `per_iteration_chain` — it resolves its
    /// captured head through the env walk (see
    /// `closure_per_iteration_chain`).
    resumable: bool,
    /// The nesting depth of optional chains being compiled: the outermost
    /// chain node clears the runtime short-circuit flag when it finishes.
    chain_depth: usize,
    /// The nesting depth of `with` statements being compiled: a plain
    /// identifier callee inside one must derive its call `this` from the
    /// resolved reference (the with base object), not `undefined` (spec
    /// 13.4.3 step 4.b).
    with_depth: usize,
    /// The body's strictness: function expressions/arrows created by the
    /// body inherit it as their enclosing strictness (and a class subtree
    /// forces strict — `class_depth`).
    strict: bool,
    /// The nesting depth of class definitions being compiled: every part of
    /// a class is strict mode code (spec 15.2.1), so function expressions in
    /// a heritage or computed-key expression are strict even in a sloppy
    /// script.
    class_depth: usize,
    /// The inferred name of an anonymous class expression being compiled as
    /// an assignment/declaration initializer: threaded into the class
    /// definition so static field initializers see the final name (spec
    /// 15.7.14 step 8 with NamedEvaluation). Consumed by `compile_class`.
    pending_class_name: Option<crux::AtomId>,
    /// The inferred name of an anonymous function expression or arrow being
    /// compiled as a declaration/assignment initializer: NamedEvaluation
    /// (spec 13.15.2) is folded into the creation step so the function is born
    /// with its name, instead of paying a `SetFunctionName` define on a fresh
    /// object. Consumed by the function/arrow arms of `compile_expr`.
    pending_function_name: Option<crux::AtomId>,
    /// Whether the expression just compiled consumed `pending_function_name`;
    /// the caller then skips its trailing `SetFunctionName`.
    named_folded: bool,
    /// The fast-path frame layout (Cut 3): when `Some`, the body's binding
    /// names resolve to frame slots (`LoadLocal`/`StoreLocal`) and blocks
    /// with no lexical declarations skip their environment. `None` compiles
    /// through the environment machinery.
    scope: Option<ScopeInfo>,
    /// The shadow bindings of the lexical scopes the compiler is inside
    /// (innermost last): each entry names a binding whose declaration shadows
    /// a live frame binding of the same name, and gives the scratch slot the
    /// scope's own binding lives in (`ScopeInfo::shadow_slots`). References to
    /// those names inside the scope resolve to that slot rather than the flat
    /// map's (the shadowed binding's). Pushed and popped in lockstep with the
    /// scan's shadow scope frames.
    shadow_scopes: Vec<Vec<(crux::AtomId, usize)>>,
    /// The certified top-level fast path (script-level bindings): the
    /// declared `var`/function names read and written directly on the
    /// global object (`LoadGlobal`/`StoreGlobal`), skipping the env-chain
    /// walk. `None` (and `ScopeInfo` above) means the environment path.
    script_globals: Option<HashSet<crux::AtomId>>,
    /// The certified script's assigned names (Cut 35 slice 4): the
    /// `CallFastGlobal` fuse requires the callee to be never-assigned (its
    /// global binding is then stable for the whole script — reading it
    /// after the args matches reading it before). Collected with function
    /// bodies, so an uncertified function's write to a declared name counts.
    /// `None` outside the certified-script path (the fuse never fires).
    script_assigned: Option<HashSet<crux::AtomId>>,
    /// The certified script's global-blind top-level functions and the vars
    /// holding a certified value: a call through one of these cannot observe
    /// the slotified globals, so it is not a sync point. `None` outside the
    /// certified-script path (no sync is emitted).
    script_certified: Option<HashSet<crux::AtomId>>,
    script_var_certs: Option<HashMap<crux::AtomId, bool>>,
    /// The names the in-loop flush owes: after a pre-header flush every slot
    /// agrees with its global, and each sync's reload restores that for every
    /// declared name — so inside a loop only the names the loop itself assigns
    /// can go stale. `None` = flush the whole assigned set.
    script_flush_only: Option<HashSet<crux::AtomId>>,
    /// Whether the call being compiled (or the `new` being compiled) is a
    /// certified script's sync point: `compile_call_args` emits the global flush
    /// right before the call step, and the caller emits the reload after it.
    /// Saved and restored around a nested call, whose own sync is independent.
    script_sync_pending: bool,
    /// The fused canonical loop's counter name (Cut 17): while compiling the
    /// body of an accumulator loop, the name resolves to `BindingLoc::Acc`,
    /// so its reads/assignments/updates touch `Vm::acc` instead of the
    /// slot/global (the body scan guarantees only those shapes occur).
    /// `None` when no accumulator loop is open; nested canonical loops skip
    /// the accumulator (one shared `Vm::acc`).
    acc_binding: Option<crux::AtomId>,
    /// The captured for-head names of the per-iteration loops currently
    /// being compiled (Cut 3 continuation), innermost last: while a loop
    /// body compiles, its captured head bindings resolve to per-iteration
    /// env steps (`LoadPerIteration` etc.) instead of the capture-context
    /// steps — the head inits compile before the entry step, so they keep
    /// the context-slot path.
    per_iteration_heads: Vec<Vec<crux::AtomId>>,
    /// The `ScopeInfo::annex_b` indices of the Annex B block functions whose
    /// blocks are currently being compiled (Cut 6 first slice), innermost
    /// last: while compiling inside a declaring block, a reference to the
    /// name resolves to the block binding's slot instead of the var slot.
    annex_b_stack: Vec<Vec<usize>>,
    /// The enclosing certified bodies' capture-context layouts (Cut 3
    /// continuation, nested context chains), innermost first: a reference to
    /// one of their captured names resolves to a static context-chain read
    /// (`LoadContextSlot { depth ≥ 1 }`) instead of the env walk. Empty when
    /// the enclosing chain is uncertified.
    outer_chain: crate::function::OuterChain,
    /// Cut 28: the inherited per-iteration head layouts — `(head names, env
    /// hop offset)` — of the certified loops open when THIS body was created
    /// (see
    /// [`crate::function::EcmaFunction::per_iteration_chain`]). A reference
    /// to one of those heads compiles to a static `LoadPerIteration` read
    /// against the body's own `lexical_env` instead of an env walk.
    per_iteration_chain: crate::function::PerIterationChain,
    /// Whether any emitted step switches the lexical environment (block/
    /// loop/catch/with envs): when false the body's env is constant for its
    /// whole run, so the dispatch loop skips the per-step context sync.
    env_changing: bool,
    /// Cut 34: whether the expression being compiled is a statement-position
    /// expression (its value is the statement completion). A fast-binding
    /// assignment at the top expression depth (`expr_depth == 1`) then
    /// stores AND sets the completion in one step (`FusedStore*`), skipping
    /// the result `Dup` + `SetCompletion`; `fused_completion` records that
    /// the statement's completion was already set.
    statement_expr: bool,
    fused_completion: bool,
    /// Cut 34: the `compile_expr` nesting depth, so `statement_expr` reaches
    /// only the statement's own assignment, not a nested one in an operand.
    expr_depth: usize,
    /// The nesting depth of try/catch/finally bodies being compiled: a return
    /// inside one cannot be a proper tail call (the finally must still run
    /// after the call returns).
    try_depth: usize,
    /// The `try_depth` at which the currently-compiled clause is tail-safe:
    /// the innermost try's catch (when it has no finally) or its finally.
    /// `0` outside such a clause. A return is tail-eligible only when
    /// `tail_safe_depth == try_depth <= 1` (the innermost try's own clause,
    /// with no enclosing trys — an outer catch could catch a throw from the
    /// callee, and an outer finally must run after the call).
    tail_safe_depth: usize,
    /// Whether the expression currently being compiled is in tail position —
    /// its value is directly the return statement's argument: a call compiled
    /// in tail position emits a frame-replacing tail call.
    tail: bool,
    /// Whether the body contains a `using` declaration: a tail call would
    /// skip the body env's disposal on the way out, so such bodies never
    /// compile tail calls (conservative — the corpus has no `using` + tail
    /// shape, and correctness wins).
    has_using: bool,
    /// Cut 46: the enclosing function's own name, when it has one. A tail
    /// call whose callee identifier matches it — in a NAMED FUNCTION
    /// EXPRESSION body — is the immutable self-binding (the running body
    /// itself), compiled as an in-place frame rebind + jump.
    function_name: Option<crux::AtomId>,
    /// Cut 46: whether the body belongs to a named function EXPRESSION (its
    /// name is bound by the immutable self-binding scope) rather than a
    /// function declaration or anonymous expression. See
    /// [`crate::function::EcmaFunction::named_expression`].
    named_expression: bool,
    /// Cut 35 slice 30: property names written to `this` in a certified
    /// constructor body (only tracked when the body uses lexical `this` /
    /// is a constructor — detected by `this_slot.is_some()` in scope).
    /// Populated during compilation and returned alongside the compiled
    /// body for store-cache pre-warming in `construct_this_object`.
    this_writes: (usize, [crux::AtomId; 4]),
    /// Gap-close M6 slice 2: while the fallback copy of a hoisted
    /// `for (…; K <op> RECV.length; …)` loop is being compiled, its own test
    /// (the original eligible member shape) must not re-hoist. Nested loops
    /// inside that copy are also suppressed, which is merely conservative.
    hoist_suppressed: bool,
    /// Gap-close M6 slice 3: while the FAST copy of a hoisted
    /// `for (…; K <op> RECV.length; …)` loop is being compiled — `(recv_slot,
    /// hoist_slot)` — the receiver slot the guard probed and the hidden slot
    /// holding the hoisted length. Body reads of `RECV.length` then lower to
    /// a plain `LoadLocal` of the hidden slot (the probe hit + the body
    /// purity make the length loop-invariant). `None` on the guard-miss
    /// fallback copy, whose hidden slot was never initialized.
    hoisted_length: Option<(usize, usize)>,
    /// LICM slice: while the FAST copy of a hoisted member-read loop is being
    /// compiled — `(recv_slot, name, hoist_slot)` for every guard-verified
    /// read — a matching `RECV.name` read lowers to `LoadLocal(hoist_slot)`.
    /// Save/restored around nested hoists; the guard-miss fallback copy
    /// compiles with the outer value, so its reads re-resolve exactly.
    hoisted_members: Option<Vec<(usize, crux::AtomId, usize, bool)>>,
    /// LICM slice: while the FAST copy of a loop with hoisted invariant RHS
    /// expressions is being compiled — the RHS source span → its hidden slot —
    /// a matching expression loads the hidden slot (it was computed once in
    /// the preheader). `None` elsewhere, so the preheader's own computation and
    /// the general copy compile the expression normally.
    hoisted_exprs: Option<std::collections::HashMap<(u32, u32), usize>>,
    /// LICM: while the FAST (or read-hoisted) copy of a loop with hoisted
    /// invariant globals is being compiled — `(name, hoist_slot)` — an
    /// identifier read resolving to that global lowers to
    /// `LoadLocal(hoist_slot)`.
    hoisted_globals: Option<Vec<(crux::AtomId, usize)>>,
    /// LICM: frame slots the compiler has proven hold a Number throughout the
    /// fast copy being compiled (the guard-verified hoisted RHS slots). The
    /// num-slot plan accepts them as a raw-f64 RHS ([`NumRhs::Slot`]). Scoped
    /// like `hoisted_members`; empty elsewhere.
    proven_num_slots: std::collections::HashSet<usize>,
    /// LICM: frame slots the compiler has proven hold an exact int32 throughout
    /// the fast copy being compiled — the hoisted reads whose guard passed the
    /// int32 check. The int32 loop-accumulator plan seeds its provenance pass
    /// with them, so a read in the loop's arithmetic fuses into the wrapping
    /// RMW instead of staying an unfused `BinLeftReg`/`BinImm`/`StoreReg`.
    /// Scoped like `proven_num_slots`.
    proven_int_slots: std::collections::HashSet<usize>,
    /// Whether to emit a debug point before each statement (§14.4). A compile
    /// input from `Agent::set_debug_attached`, not a run-time test: the dispatch
    /// it costs in the interpreter is only avoidable by not emitting the step.
    debug_points: bool,
}

/// Where a binding lives for emission purposes: a frame slot (fast body),
/// the capture context (a binding a closure in the body captures, Cut 3
/// continuation), a declared top-level var (fast script), the fused loop
/// counter in the VM accumulator (Cut 17), or the environment machinery.
/// A `Context` carries the static context-chain depth (0 = the body's own
/// capture context; a nested closure body resolving an enclosing body's
/// captured binding has depth ≥ 1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum BindingLoc {
    Slot(usize),
    Context(usize, usize),
    /// Cut 28: a captured per-iteration head of an enclosing certified
    /// loop — `(depth, index)` into the closure's own captured per-iteration
    /// env chain (see `Compiler::captured_per_iteration`). Emits the
    /// per-iteration steps against the closure's `lexical_env`.
    CapturedIteration(usize, usize),
    Global,
    Acc,
    Env,
}

/// The fused call-store steps hand `arg_slots[0]` to the call core as a
/// caller-frame base (the callee may read the arguments straight from the
/// caller's frame), so their slots must be a contiguous run. A non-contiguous
/// set — `f(a, c)` where `b` sits between the two — has no single base and
/// must keep the individual `LoadLocal`s on the value stack.
fn arg_slots_are_contiguous(arg_slots: &[usize]) -> bool {
    arg_slots.windows(2).all(|pair| pair[1] == pair[0] + 1)
}

impl Compiler {
    /// The frame slot of a binding under this body's fast-path analysis.
    fn slot_of(&self, name: crux::AtomId) -> Option<usize> {
        if let Some(slot) = self.shadow_slot_of(name) {
            return Some(slot);
        }
        self.scope.as_ref().and_then(|scope| scope.slot_of(name))
    }

    /// The scratch slot of a shadow binding in scope here (innermost scope
    /// wins), if the name is one.
    fn shadow_slot_of(&self, name: crux::AtomId) -> Option<usize> {
        self.shadow_scopes.iter().rev().find_map(|scope| {
            scope
                .iter()
                .find(|(shadowing, _)| *shadowing == name)
                .map(|(_, slot)| *slot)
        })
    }

    /// The shadowing declarations a statement list's own lexical declarations
    /// make (`ScopeInfo::shadow_slots` keyed by the declarator span), as the
    /// scope's `(name, slot)` overrides.
    fn shadow_overrides(&self, stmts: &[Stmt]) -> Vec<(crux::AtomId, usize)> {
        let Some(scope) = self.scope.as_ref() else {
            return Vec::new();
        };
        if scope.shadow_slots.is_empty() {
            return Vec::new();
        }
        let mut overrides = Vec::new();
        for stmt in stmts {
            if let StmtKind::VarDecl { kind, decls, .. } = &stmt.kind
                && *kind != VarDeclKind::Var
            {
                Self::shadow_overrides_of(scope, decls, &mut overrides);
            }
        }
        overrides
    }

    /// The shadowing declarations a declarator list makes (a `for` head's,
    /// or the declarations `shadow_overrides` walks).
    fn shadow_overrides_of(
        scope: &ScopeInfo,
        decls: &[VarDeclarator],
        out: &mut Vec<(crux::AtomId, usize)>,
    ) {
        for decl in decls {
            if let BindingPattern::Ident(name) = &decl.pattern
                && let Some(&slot) = scope.shadow_slots.get(&(decl.span.start, decl.span.end))
            {
                out.push((*name, slot));
            }
        }
    }

    /// Emit the block-entry TDZ re-arm for `stmts` when the scan saw a
    /// pre-declaration read of one of the block's own bindings (`scope_span` is
    /// the block's span): every `let`/`const` the block declares that is a
    /// TDZ-marked slot is set back to the uninitialized marker, so a
    /// re-entered block throws on the read again. A certified body only (the
    /// environment path re-creates its block bindings per entry).
    fn emit_tdz_reset(&mut self, scope_span: (u32, u32), stmts: &[Stmt]) {
        let Some(scope) = self.scope.as_ref() else {
            return;
        };
        if !scope.tdz_reset_scopes.contains(&scope_span) {
            return;
        }
        let mut slots: Vec<usize> = Vec::new();
        for stmt in stmts {
            if let StmtKind::VarDecl { kind, decls, .. } = &stmt.kind
                && *kind != VarDeclKind::Var
            {
                for decl in decls {
                    let mut names = Vec::new();
                    crate::script::bound_names(&decl.pattern, &mut names);
                    for name in names {
                        let atom = crux::intern_utf8(&name.to_string_lossy());
                        let slot = self
                            .shadow_slot_of(atom)
                            .or_else(|| self.scope.as_ref().and_then(|scope| scope.slot_of(atom)));
                        if let Some(slot) = slot
                            && self
                                .scope
                                .as_ref()
                                .is_some_and(|scope| scope.tdz_store.get(slot) == Some(&true))
                            && !slots.contains(&slot)
                        {
                            slots.push(slot);
                        }
                    }
                }
            }
        }
        if !slots.is_empty() {
            self.emit(Step::ResetTdz { slots });
        }
    }

    /// Run `body` inside a shadow scope: its `overrides` resolve their names
    /// to the shadow slots for the duration of the scope.
    fn in_shadow_scope<R>(
        &mut self,
        overrides: Vec<(crux::AtomId, usize)>,
        body: impl FnOnce(&mut Self) -> R,
    ) -> R {
        if overrides.is_empty() {
            return body(self);
        }
        self.shadow_scopes.push(overrides);
        let result = body(self);
        self.shadow_scopes.pop();
        result
    }

    /// Where a binding resolves: the frame (fast body), the capture context
    /// (Cut 3 continuation — own context at depth 0, an enclosing certified
    /// body's context at depth ≥ 1), a captured per-iteration head of an
    /// enclosing certified loop (Cut 28), the global object (certified fast
    /// script), the fused loop counter in the accumulator (Cut 17), or the
    /// environment machinery.
    fn binding(&self, name: crux::AtomId) -> BindingLoc {
        if let Some(slot) = self.shadow_slot_of(name) {
            // A shadowing binding in an open scope: its own scratch slot
            // wins over the flat map's (the shadowed binding's) entry.
            BindingLoc::Slot(slot)
        } else if self.acc_binding == Some(name) {
            BindingLoc::Acc
        } else if let Some(block_slot) = self.annex_b_block_slot(name) {
            // Cut 6 first slice: inside a declaring block, an Annex B
            // block function's name resolves to the block binding — the
            // var binding is the function-scoped fallback outside.
            BindingLoc::Slot(block_slot)
        } else if let Some(index) = self.scope.as_ref().and_then(|scope| scope.context_of(name)) {
            BindingLoc::Context(0, index)
        } else if let Some(slot) = self.slot_of(name) {
            BindingLoc::Slot(slot)
        } else if self
            .script_globals
            .as_ref()
            .is_some_and(|globals| globals.contains(&name))
        {
            BindingLoc::Global
        } else if let Some((depth, index)) = self.captured_per_iteration(name) {
            // Cut 28: a captured per-iteration head — checked before the
            // context chain (the head names are stripped from the enclosing
            // entries).
            BindingLoc::CapturedIteration(depth, index)
        } else if let Some((depth, index)) = self.outer_context(name) {
            BindingLoc::Context(depth, index)
        } else {
            BindingLoc::Env
        }
    }

    /// Whether `expr` is a plain literal (possibly parenthesized, regexp
    /// excluded): evaluating it has no observable side effect, cannot throw,
    /// and cannot be changed by mutating a variable. Its value is therefore
    /// independent of when it is evaluated relative to an earlier `+` coercion.
    fn chain_literal_operand(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Literal(literal) => !matches!(literal, syntax::ast::Literal::RegExp { .. }),
            ExprKind::Paren(inner) => Self::chain_literal_operand(inner),
            _ => false,
        }
    }

    /// Whether `expr` is a bare identifier read that cannot throw: a non-TDZ
    /// frame slot, a non-TDZ own capture-context slot (not a per-iteration
    /// binding, whose read goes through the cold env path), or the fused loop
    /// counter. Global/env/captured-outer/TDZ reads can throw and are rejected.
    /// Even a non-throwing read is only hoist-safe when every earlier operand
    /// is a plain literal (`chain_literal_operand`), because an earlier
    /// operand's coercion can run user `valueOf`/`toString` and mutate the
    /// binding between the hoist point and its nested evaluation point.
    fn chain_ident_read(&self, expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Ident(name) => match self.binding(*name) {
                BindingLoc::Slot(slot) => self
                    .scope
                    .as_ref()
                    .is_some_and(|scope| scope.tdz_store.get(slot) == Some(&false)),
                BindingLoc::Context(0, index) => self.scope.as_ref().is_some_and(|scope| {
                    scope.context_tdz.get(index) == Some(&false)
                        && self.per_iteration(*name).is_none()
                }),
                BindingLoc::Acc => true,
                _ => false,
            },
            ExprKind::Paren(inner) => self.chain_ident_read(inner),
            _ => false,
        }
    }

    /// Cut 28: the static read/write location of a captured per-iteration
    /// head (a binding of a certified `for (let i...)` loop that was open
    /// when this body was created): `(depth, index)` — `depth` = the
    /// closure's own capture-context hop (its `body_context` wraps its
    /// [[Environment]] when it has captures) plus the chain entry's recorded
    /// env hop offset; `index` = the head's position in that loop's
    /// per-iteration env layout. `None` falls back to the env walk.
    fn captured_per_iteration(&self, name: crux::AtomId) -> Option<(usize, usize)> {
        let base = usize::from(
            self.scope
                .as_ref()
                .is_some_and(|scope| !scope.context_names.is_empty()),
        );
        for (heads, depth) in self.per_iteration_chain.iter() {
            if let Some(index) = heads.iter().position(|head| *head == name) {
                return Some((base + depth, index));
            }
        }
        None
    }

    /// Cut 28: the per-iteration chain to record on a closure created here —
    /// this body's open per-iteration loops (innermost first, each one env
    /// hop past the closure's [[Environment]]), then the inherited chain
    /// shifted by this body's own capture-context hop (a closure created in
    /// this body captures its running env — the capture context when it has
    /// one).
    fn closure_per_iteration_chain(&self) -> crate::function::PerIterationChain {
        // A resumable body's per-iteration envs only exist while the body is
        // suspended mid-loop: the driver creates and restores them around each
        // `yield`/`await`, so the env a closure captures there is not at the
        // static hop `per_iteration_chain` would record. Keep those closures on
        // the dynamic env walk (the pre-Cut-28 behavior) rather than reading a
        // wrong slot at call time.
        if self.resumable {
            return Vec::new().into();
        }
        // Depth 0 is the INNERMOST open loop (its per-iteration env is the
        // closure's own [[Environment]]), matching `per_iteration`'s
        // `total - 1 - position` for references inside this body.
        let total = self.per_iteration_heads.len();
        let mut chain = Vec::with_capacity(total + self.per_iteration_chain.len());
        for (position, heads) in self.per_iteration_heads.iter().enumerate() {
            chain.push((heads.clone(), total - 1 - position));
        }
        let hop = usize::from(
            self.scope
                .as_ref()
                .is_some_and(|scope| !scope.context_names.is_empty()),
        );
        for (heads, depth) in self.per_iteration_chain.iter() {
            chain.push((heads.clone(), depth + hop));
        }
        chain.into()
    }

    /// The block binding of an Annex B block function whose declaring block
    /// is open (Cut 6 first slice): the innermost enclosing block that
    /// declares the name wins.
    fn annex_b_block_slot(&self, name: crux::AtomId) -> Option<usize> {
        let scope = self.scope.as_ref()?;
        self.annex_b_stack
            .iter()
            .rev()
            .flat_map(|indices| indices.iter().rev().copied())
            .map(|index| &scope.annex_b[index])
            .find(|entry| entry.name == name)
            .map(|entry| entry.block_slot)
    }

    /// The `ScopeInfo::annex_b` indices of the Annex B block functions
    /// declared directly in `stmts` (Cut 6 first slice): the block-entry
    /// init steps and the compile-time reference stack use them.
    fn annex_b_block_entries(&self, stmts: &[Stmt]) -> Vec<usize> {
        let Some(scope) = self.scope.as_ref() else {
            return Vec::new();
        };
        scope
            .annex_b
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                stmts
                    .iter()
                    .any(|stmt| {
                        matches!(&stmt.kind, StmtKind::FunctionDecl(f) if f.span == entry.span)
                    })
                    .then_some(index)
            })
            .collect()
    }

    /// The Annex B hoist copy of the given declaration statement (Cut 6
    /// first slice): `(block_slot, var_slot)` when the statement is a live
    /// hoisted block function of the innermost open block — the statement
    /// copies the block binding into the var binding (B.3.3.3). `None` for
    /// a top-level declaration, a dead block duplicate, or a non-hoisted
    /// block declaration (all empty statements).
    fn annex_b_copy_target(&self, function: &syntax::ast::Function) -> Option<(usize, usize)> {
        let scope = self.scope.as_ref()?;
        let index = self.annex_b_stack.last()?.iter().copied().find(|&index| {
            let entry = &scope.annex_b[index];
            entry.span == function.span && entry.var_slot.is_some()
        })?;
        let entry = &scope.annex_b[index];
        Some((entry.block_slot, entry.var_slot?))
    }

    /// The hoisted Annex B statement-position declaration matching the
    /// given statement (Cut 6 continuation), when the body certified one
    /// for it.
    fn statement_fn(&self, function: &syntax::ast::Function) -> Option<&AnnexBStatementFn> {
        let scope = self.scope.as_ref()?;
        scope
            .statement_fns
            .iter()
            .find(|entry| entry.span == function.span)
    }

    /// The enclosing certified bodies' capture-context layouts (Cut 3
    /// continuation, nested context chains): entry `k` holds the captured
    /// names of the certified body `k` scopes out (0 = the immediately
    /// enclosing one), with the per-iteration head names that were open at
    /// each body's own creation site excluded. Threaded through the closure
    /// creation steps from the enclosing compilers; empty when the enclosing
    /// chain is not certified.
    fn outer_context(&self, name: crux::AtomId) -> Option<(usize, usize)> {
        let scope = self.scope.as_ref()?;
        // The walk base is the closure's own capture context (1 hop) when
        // the body has one; the per-iteration envs on the chain are skipped
        // at runtime, so each enclosing body contributes exactly one hop.
        let base = usize::from(!scope.context_names.is_empty());
        for (depth, names) in self.outer_chain.iter().enumerate() {
            if let Some(index) = names.iter().position(|n| *n == name) {
                return Some((base + depth, index));
            }
        }
        None
    }

    /// The entry this certified body contributes to a closure created here:
    /// its captured names minus the per-iteration head names whose loops are
    /// open at the creation site (those resolve through the per-iteration
    /// env, not the capture context's stale slot).
    fn own_context_entry(&self) -> Vec<crux::AtomId> {
        let Some(scope) = self.scope.as_ref() else {
            return Vec::new();
        };
        let mut names = scope.context_names.clone();
        for heads in &self.per_iteration_heads {
            for head in heads {
                names.retain(|name| *name != *head);
            }
        }
        names
    }

    /// The context chain to record on a closure created here: this body's
    /// own entry first (the innermost enclosing context), then the inherited
    /// enclosing certified bodies' entries. A body with an empty capture
    /// context contributes no runtime hop, so its entry is omitted — or
    /// empty entirely when this body is uncertified (the chain is broken,
    /// references resolve through the env walk).
    fn closure_outer_chain(&self) -> crate::function::OuterChain {
        let Some(scope) = self.scope.as_ref() else {
            return Vec::new().into();
        };
        let mut chain = Vec::with_capacity(self.outer_chain.len() + 1);
        if !scope.context_names.is_empty() {
            chain.push(self.own_context_entry());
        }
        chain.extend(self.outer_chain.iter().cloned());
        chain.into()
    }

    /// The per-iteration env slot of a captured for-head binding (Cut 3
    /// continuation): `(depth, index)` — walk `depth` outers from the
    /// current per-iteration env (0 = this loop's env), then read slot
    /// `index` in that env's head-name layout. `None` outside a per-iteration
    /// loop body (the head inits compile before the first env exists and
    /// keep the capture-context path).
    fn per_iteration(&self, name: crux::AtomId) -> Option<(usize, usize)> {
        let total = self.per_iteration_heads.len();
        for (position, heads) in self.per_iteration_heads.iter().enumerate().rev() {
            if let Some(index) = heads.iter().position(|head| *head == name) {
                return Some((total - 1 - position, index));
            }
        }
        None
    }

    /// Prepare to evaluate an initializer that may be an anonymous class
    /// expression: record the inferred binding name so the class definition
    /// names itself before its static field initializers run (spec 15.7.14
    /// step 8 with NamedEvaluation).
    fn begin_named_initializer(&mut self, name: crux::AtomId, init: &Expr) {
        let mut init = init;
        while let ExprKind::Paren(inner) = &init.kind {
            init = inner;
        }
        match &init.kind {
            ExprKind::Class(class) if class.name.is_none() => {
                self.pending_class_name = Some(name);
            }
            ExprKind::Function(function) if function.name.is_none() => {
                self.pending_function_name = Some(name);
            }
            ExprKind::Arrow { .. } => self.pending_function_name = Some(name),
            _ => {}
        }
    }

    /// Emit the load for a fast binding: a frame slot read, a capture-
    /// context read, a direct global-object read, or the fused loop counter
    /// (all are guaranteed to resolve).
    fn emit_load(&mut self, loc: BindingLoc, name: crux::AtomId) {
        match loc {
            BindingLoc::Slot(slot) => self.emit(Step::LoadLocal { slot }),
            // Cut 3 continuation: a captured for-head binding reads the
            // current per-iteration env (a fresh copy per iteration) — a
            // closure in the body observes the per-iteration value, not the
            // capture context's. Other captured bindings (own or an
            // enclosing body's) read the static context chain.
            BindingLoc::Context(depth, index) => {
                if depth == 0
                    && let Some((depth, index)) = self.per_iteration(name)
                {
                    self.emit(Step::LoadPerIteration { depth, index });
                } else {
                    self.emit(Step::LoadContextSlot { depth, index });
                }
            }
            BindingLoc::Global => self.emit(Step::LoadGlobal { name }),
            BindingLoc::Acc => self.emit(Step::PushAcc),
            // Cut 28: a captured per-iteration head reads the closure's own
            // captured per-iteration env (its `lexical_env` at run time).
            BindingLoc::CapturedIteration(depth, index) => {
                self.emit(Step::LoadPerIteration { depth, index })
            }
            BindingLoc::Env => unreachable!("emit_load on the environment path"),
        }
    }

    /// Cut 34: the store for a statement-position assignment — a fast
    /// frame-slot/global target at the top expression depth fuses the store
    /// and the statement-completion write (`FusedStore*`), skipping the
    /// result `Dup` that `SetCompletion` would otherwise pop. Context/acc
    /// targets and nested assignments fall back to the dup-store.
    fn emit_statement_store(&mut self, loc: BindingLoc, name: crux::AtomId) {
        if self.statement_expr && self.expr_depth == 1 {
            match loc {
                BindingLoc::Slot(store_slot) => {
                    // Cut 35 slice 17: `x = f(args)` where the tail is the
                    // args' `LoadLocal`s + a `CallFastSlot` fuses the arg
                    // loads, the call, and the store into one step. The
                    // pattern only matches an actual `CallFastSlot`
                    // emission (its guards already passed) with plain slot
                    // args, so the semantics are unchanged.
                    let fused = if let Some(Step::CallFastGlobal {
                        name,
                        argc,
                        direct_eval: false,
                        span,
                    }) = self.steps.last()
                        && let argc = *argc as usize
                        && self.steps.len() > argc
                        && (0..argc).all(|i| {
                            matches!(self.steps[self.steps.len() - 2 - i], Step::LoadLocal { .. })
                        }) {
                        // Cut 35 slice 20: the global-callee variant of the
                        // slot-callee fusion above (a global function
                        // declaration's call site, the calls bench shape).
                        let arg_slots = (0..argc)
                            .rev()
                            .map(|i| {
                                let Step::LoadLocal { slot } = self.steps[self.steps.len() - 2 - i]
                                else {
                                    unreachable!("checked above")
                                };
                                slot
                            })
                            .collect::<Vec<_>>();
                        let name = *name;
                        let span = *span;
                        // The runtime passes `arg_slots[0]` to the call core
                        // as a caller-frame base, so the args must occupy a
                        // contiguous run. `g(a, c)` does not — keep the
                        // individual loads on the stack (the slow path).
                        if !arg_slots_are_contiguous(&arg_slots) {
                            false
                        } else {
                            self.steps.truncate(self.steps.len() - argc - 1);
                            self.emit(Step::CallFastGlobalStore {
                                name,
                                arg_slots,
                                store_slot,
                                span,
                            });
                            self.fused_completion = true;
                            true
                        }
                    } else if let Some(Step::CallFastSlot { slot, argc, span }) = self.steps.last()
                        && let argc = *argc as usize
                        && self.steps.len() > argc
                        && (0..argc).all(|i| {
                            matches!(self.steps[self.steps.len() - 2 - i], Step::LoadLocal { .. })
                        })
                    {
                        let callee_slot = *slot;
                        let span = *span;
                        // The arg slots in compile order (the last-pushed
                        // arg sits directly before the call).
                        let arg_slots = (0..argc)
                            .rev()
                            .map(|i| {
                                let Step::LoadLocal { slot } = self.steps[self.steps.len() - 2 - i]
                                else {
                                    unreachable!("checked above")
                                };
                                slot
                            })
                            .collect::<Vec<_>>();
                        if !arg_slots_are_contiguous(&arg_slots) {
                            // See the global variant above: a non-contiguous
                            // set has no single caller-frame base.
                            false
                        } else {
                            self.steps.truncate(self.steps.len() - argc - 1);
                            self.emit(Step::CallFastSlotStore {
                                callee_slot,
                                arg_slots,
                                store_slot,
                                span,
                            });
                            self.fused_completion = true;
                            true
                        }
                    } else {
                        false
                    };
                    if !fused {
                        self.emit(Step::FusedStoreLocal { slot: store_slot });
                        self.fused_completion = true;
                    }
                }
                BindingLoc::Global => {
                    self.emit(Step::FusedStoreGlobal { name });
                    self.fused_completion = true;
                }
                _ => self.emit_dup_store(loc, name),
            }
        } else {
            self.emit_dup_store(loc, name);
        }
    }

    /// Emit `Dup; Store` for a fast binding, leaving the assigned value as
    /// the expression result (the store itself pops the duplicate).
    fn emit_dup_store(&mut self, loc: BindingLoc, name: crux::AtomId) {
        self.emit(Step::Dup);
        match loc {
            BindingLoc::Slot(slot) => self.emit(Step::StoreLocal { slot }),
            BindingLoc::Context(depth, index) => {
                if depth == 0
                    && let Some((depth, index)) = self.per_iteration(name)
                {
                    self.emit(Step::StorePerIteration { depth, index });
                } else {
                    self.emit(Step::StoreContextSlot { depth, index });
                }
            }
            BindingLoc::Global => self.emit(Step::StoreGlobal { name }),
            BindingLoc::Acc => self.emit(Step::PopAcc),
            BindingLoc::CapturedIteration(depth, index) => {
                self.emit(Step::StorePerIteration { depth, index })
            }
            BindingLoc::Env => unreachable!("emit_dup_store on the environment path"),
        }
    }

    /// The flat slot write for a certified destructuring element (Cut 59):
    /// the value on top of the stack initializes the declaration's binding
    /// (a frame slot or capture-context slot — the certified scan allocated
    /// every pattern name). The env fallback keeps the wholesale
    /// `DeclInit`/`Destructure` (correct, but it bails the body at JIT time).
    fn emit_certified_bind(&mut self, pattern: &BindingPattern, lexical: bool) {
        let BindingPattern::Ident(name) = pattern else {
            unreachable!("emit_certified_bind binds an identifier element")
        };
        match self.binding(*name) {
            BindingLoc::Slot(slot) => self.emit(Step::InitLocal { slot }),
            BindingLoc::Context(0, index) => self.emit(Step::InitContextSlot { index }),
            BindingLoc::Global => self.emit(Step::StoreGlobal { name: *name }),
            _ => {
                self.emit(if lexical {
                    Step::DeclInit {
                        pattern: pattern.clone(),
                    }
                } else {
                    Step::Destructure {
                        pattern: pattern.clone(),
                    }
                });
                self.emit(Step::Pop);
            }
        }
    }

    /// The flat store for a certified destructuring ASSIGNMENT element (Cut
    /// 59): the value on top of the stack assigns the target binding — a
    /// frame slot (`StoreLocal`), a captured binding (`StoreContextSlot`, the
    /// const/TDZ checks), or a declared global. An undeclared name resolves
    /// through the environment machinery (`AssignIdent` — it bails the body
    /// at JIT time, correct but slower).
    fn emit_certified_assign_store(&mut self, name: crux::AtomId) {
        match self.binding(name) {
            BindingLoc::Slot(slot) => self.emit(Step::StoreLocal { slot }),
            BindingLoc::Context(depth, index) => {
                if depth == 0
                    && let Some((per_depth, per_index)) = self.per_iteration(name)
                {
                    self.emit(Step::StorePerIteration {
                        depth: per_depth,
                        index: per_index,
                    });
                } else {
                    self.emit(Step::StoreContextSlot { depth, index });
                }
            }
            BindingLoc::Global => self.emit(Step::StoreGlobal { name }),
            BindingLoc::Acc => self.emit(Step::PopAcc),
            BindingLoc::CapturedIteration(depth, index) => {
                self.emit(Step::StorePerIteration { depth, index })
            }
            BindingLoc::Env => {
                self.emit(Step::AssignIdent {
                    name,
                    op: AssignOp::Assign,
                    set_name: false,
                });
                self.emit(Step::Pop);
            }
        }
    }

    /// Whether a block contributes no environment — true when the block has
    /// no lexical declarations, or (certified bodies only) when every lexical
    /// declaration binds to a frame slot or the capture context: the scope
    /// analysis guarantees the bindings are never consulted through an env
    /// (no closures/eval/with), so the per-iteration/per-block env
    /// allocation in hot loops disappears and `lexical_env` stays constant
    /// for the body.
    fn fast_block(&self, stmts: &[Stmt]) -> bool {
        if self.scope.is_some() {
            return Self::block_decls(stmts).iter().all(|decl| {
                if let StmtKind::VarDecl { decls, .. } = &decl.kind {
                    decls.iter().all(|decl| match &decl.pattern {
                        // A captured binding also contributes no env: a
                        // block env would shadow the capture context and
                        // break `LoadContextSlot` (the flat slot/context
                        // layout is what the certified model consults).
                        BindingPattern::Ident(name) => {
                            self.slot_of(*name).is_some()
                                || self
                                    .scope
                                    .as_ref()
                                    .is_some_and(|scope| scope.context_of(*name).is_some())
                        }
                        _ => false,
                    })
                } else {
                    // A block function declaration in a certified body is an
                    // Annex B declaration the scope analysis allocated (Cut 6
                    // first slice): a block slot + optional var slot, no env.
                    // Class and `using` declarations never certify (the scan
                    // bails the body).
                    matches!(decl.kind, StmtKind::FunctionDecl(_))
                }
            });
        }
        self.script_globals.is_some() && Self::block_decls(stmts).is_empty()
    }

    /// A loop test of the shape `binding <op> NumberLiteral` on the fast
    /// path (Cut 4): the fused `JumpIf*Imm` step replaces `LoadLocal;
    /// BinaryImm; JumpIfFalse` (and the `LoadGlobal` equivalent on the fast
    /// script). The comparison stays the general `apply_binary` semantics,
    /// so a non-number value coerces exactly as before. The limit may be a
    /// literal (the original `JumpIf*Imm` shape) or a fast binding (`i < n`
    /// with `n` a frame slot / declared global — the fused test re-reads it
    /// every iteration, matching the general path's per-iteration
    /// evaluation); a non-fast limit (an env/context binding) keeps the
    /// general test.
    fn fused_rel_test(
        &self,
        test: &Expr,
    ) -> Option<(BinaryOp, BindingLoc, crux::AtomId, RelLimit)> {
        if let ExprKind::Binary { op, left, right } = &test.kind
            && matches!(
                op,
                BinaryOp::LessThan
                    | BinaryOp::LessEqual
                    | BinaryOp::GreaterThan
                    | BinaryOp::GreaterEqual
            )
            && let ExprKind::Ident(name) = &left.kind
        {
            let limit = match &right.kind {
                ExprKind::Literal(syntax::ast::Literal::Number(n)) => RelLimit::Imm(*n),
                ExprKind::Ident(limit_name) => match self.binding(*limit_name) {
                    BindingLoc::Slot(limit_slot) => RelLimit::Slot(limit_slot),
                    BindingLoc::Global => RelLimit::Global(*limit_name),
                    _ => return None,
                },
                _ => return None,
            };
            match self.binding(*name) {
                // A nested loop's test over an active accumulator counter or
                // a captured binding must not fuse (there is no
                // `JumpIf*AccImm`/`JumpIf*ContextImm` step); the general
                // test reads them instead. A non-literal limit also requires
                // a frame-slot counter (the fused test reads the counter
                // slot, and a global counter + binding limit would bail a
                // new shape out of the JIT).
                BindingLoc::Env
                | BindingLoc::Acc
                | BindingLoc::Context(_, _)
                | BindingLoc::CapturedIteration(_, _) => None,
                BindingLoc::Global if !matches!(limit, RelLimit::Imm(_)) => None,
                loc => Some((*op, loc, *name, limit)),
            }
        } else {
            None
        }
    }

    /// An `if`/`while` condition that is `ident === <number>` or
    /// `ident !== <number>` over a frame-slot binding — the strict-equality
    /// sibling of [`Compiler::fused_rel_test`]. Strict equality against a
    /// numeric literal is coercion-free (only the Number `imm` itself
    /// matches), so the fused `JumpIfEqImm`/`JumpIfNeqImm` test needs no
    /// general evaluator; the slot read TDZ-checks like `LoadLocal`.
    fn fused_strict_eq_test(&self, test: &Expr) -> Option<(usize, f64, bool)> {
        if let ExprKind::Binary { op, left, right } = &test.kind {
            let neq = match op {
                BinaryOp::StrictEqual => false,
                BinaryOp::StrictNotEqual => true,
                _ => return None,
            };
            if let (ExprKind::Ident(name), ExprKind::Literal(syntax::ast::Literal::Number(n))) =
                (&left.kind, &right.kind)
                && let BindingLoc::Slot(slot) = self.binding(*name)
            {
                return Some((slot, *n, neq));
            }
        }
        None
    }

    /// Emit the fused strict-equality branch (slice B): the
    /// `JumpIfEqImm`/`JumpIfNeqImm` step with `target: 0`, patched to
    /// `target_label` at compile end.
    fn emit_fused_strict_eq_test(&mut self, neq: bool, slot: usize, imm: f64, target_label: usize) {
        let index = self.steps.len();
        self.emit(if neq {
            Step::JumpIfNeqImm {
                slot,
                imm,
                target: 0,
            }
        } else {
            Step::JumpIfEqImm {
                slot,
                imm,
                target: 0,
            }
        });
        self.fixups.push(Fixup::JumpIfStrictEqImm {
            index,
            label: target_label,
            neq,
            slot,
            imm,
        });
    }

    /// A `for` update that is a statement-position compound on a frame slot
    /// (`j += i`, `j -= step`, ...): the shift/arithmetic assigns whose value
    /// the loop protocol discards. Only a non-TDZ slot qualifies (the fused
    /// step does no uninitialized-binding check, which is exactly the pair the
    /// general path's `LoadLocal`/`StoreLocal` would have done for it), and the
    /// RHS must be a pure re-readable source so the read order cannot matter.
    /// The logical assigns stay on the general path: they short-circuit and can
    /// skip the write.
    fn fused_compound_update(&self, update: &Expr) -> Option<(usize, BinaryOp, CompoundRhs)> {
        let ExprKind::Assign { op, target, value } = &update.kind else {
            return None;
        };
        let binary = match op {
            AssignOp::AddAssign
            | AssignOp::SubAssign
            | AssignOp::MulAssign
            | AssignOp::DivAssign
            | AssignOp::RemAssign
            | AssignOp::ExpAssign
            | AssignOp::LeftShiftAssign
            | AssignOp::RightShiftAssign
            | AssignOp::UnsignedRightShiftAssign
            | AssignOp::BitAndAssign
            | AssignOp::BitXorAssign
            | AssignOp::BitOrAssign => crate::expr::compound_binary(*op),
            AssignOp::Assign
            | AssignOp::AndAssign
            | AssignOp::OrAssign
            | AssignOp::NullishAssign => {
                return None;
            }
        };
        let ExprKind::Ident(name) = &target.kind else {
            return None;
        };
        let BindingLoc::Slot(slot) = self.binding(*name) else {
            return None;
        };
        if self
            .scope
            .as_ref()
            .is_none_or(|scope| scope.tdz_store.get(slot).copied().unwrap_or(false))
        {
            return None;
        }
        let rhs = match &value.kind {
            ExprKind::Ident(rhs_name) => match self.binding(*rhs_name) {
                BindingLoc::Slot(rhs_slot) => CompoundRhs::Slot(rhs_slot),
                BindingLoc::Global => CompoundRhs::Global(*rhs_name),
                // The enclosing accumulator-path loop's counter: exactly what
                // `PushAcc` reads, so the fused step takes it from
                // `Vm::loop_counter`.
                BindingLoc::Acc => CompoundRhs::Counter,
                _ => return None,
            },
            ExprKind::Literal(syntax::ast::Literal::Number(imm)) => CompoundRhs::Imm(*imm),
            _ => return None,
        };
        Some((slot, binary, rhs))
    }

    /// A `for` update that is a bare `i++`/`i--` on a fast binding (Cut 4):
    /// the loop protocol discards the update's value, so the fused `Inc`/
    /// `Dec` (store, no push) is exactly the update step + `Pop`. Only the
    /// `UpdateOp` shapes qualify — `i += 1` is not equivalent (string
    /// operands concatenate under `+=` but coerce numerically under `++`).
    fn fused_update(&self, update: &Expr) -> Option<(BindingLoc, crux::AtomId, UpdateOp)> {
        if let ExprKind::Update { op, target, .. } = &update.kind
            && let ExprKind::Ident(name) = &target.kind
        {
            match self.binding(*name) {
                // A nested loop's update over an active accumulator counter
                // or a captured binding must not fuse (the general `Update`
                // path reads/writes them).
                BindingLoc::Env
                | BindingLoc::Acc
                | BindingLoc::Context(_, _)
                | BindingLoc::CapturedIteration(_, _) => None,
                loc => Some((loc, *name, *op)),
            }
        } else {
            None
        }
    }

    /// Emit a fused relational loop test (Cut 4): the `JumpIf*Imm` step for a
    /// literal limit, the `JumpIfRelLimit` step for a fast-binding limit —
    /// both with `target: 0`, patched to `target_label` at compile end.
    fn emit_fused_rel_test(
        &mut self,
        op: BinaryOp,
        loc: BindingLoc,
        name: crux::AtomId,
        limit: RelLimit,
        target_label: usize,
    ) {
        let index = self.steps.len();
        match (loc, limit) {
            (BindingLoc::Slot(slot), RelLimit::Imm(imm)) => {
                self.emit(Step::JumpIfLtImm {
                    slot,
                    imm,
                    target: 0,
                });
                self.fixups.push(Fixup::JumpIfRelImm {
                    index,
                    label: target_label,
                    op,
                    slot,
                    imm,
                });
            }
            (BindingLoc::Global, RelLimit::Imm(imm)) => {
                self.emit(Step::JumpIfLtGlobalImm {
                    name,
                    imm,
                    target: 0,
                });
                self.fixups.push(Fixup::JumpIfRelGlobalImm {
                    index,
                    label: target_label,
                    op,
                    name,
                    imm,
                });
            }
            (BindingLoc::Slot(slot), limit) => {
                // A frame-slot counter against a fast-binding limit (the
                // `fused_rel_test` gate admits only this combo for a
                // non-literal limit).
                self.emit(Step::JumpIfRelLimit {
                    op,
                    slot,
                    limit,
                    target: 0,
                });
                self.fixups.push(Fixup::JumpIfRelLimit {
                    index,
                    label: target_label,
                });
            }
            (BindingLoc::Acc, _) => unreachable!("emit_fused_rel_test on the accumulator"),
            (BindingLoc::Context(_, _) | BindingLoc::CapturedIteration(_, _), _) => {
                unreachable!("emit_fused_rel_test on a captured binding")
            }
            (BindingLoc::Env, _) => unreachable!("emit_fused_rel_test on the environment path"),
            (BindingLoc::Global, _) => {
                unreachable!("a global counter fuses only a literal limit")
            }
        }
    }

    /// The fused canonical loop (Cut 15): `for (var i = INIT; i <op>
    /// LIMIT; i++/i--)` on a fast binding (the test and update name the
    /// same frame slot or declared top-level var) — the loop's per-iteration
    /// head (increment + re-test + back-jump) becomes one `Step::FastLoopHead`
    /// instead of `IncGlobal` + `JumpIfLtGlobalImm` + `Jump`, while the body
    /// dispatches inline. `None` when the shape doesn't qualify and the
    /// regular loop must be emitted.
    fn compile_fast_loop(
        &mut self,
        test: &Expr,
        update: Option<&Expr>,
    ) -> Result<Option<FastLoopShape>, JsError> {
        let Some(update) = update else {
            return Ok(None);
        };
        let Some((op, loc, name, limit)) = self.fused_rel_test(test) else {
            return Ok(None);
        };
        let Some((inc_loc, inc_name, inc_op)) = self.fused_update(update) else {
            return Ok(None);
        };
        let var = match (loc, inc_loc) {
            (BindingLoc::Slot(slot), BindingLoc::Slot(inc_slot)) if slot == inc_slot => {
                FastLoopVar::Slot(slot)
            }
            (BindingLoc::Global, BindingLoc::Global) if name == inc_name => {
                FastLoopVar::Global(name)
            }
            _ => return Ok(None),
        };
        Ok(Some(FastLoopShape {
            var,
            loc,
            name,
            op,
            limit,
            inc: inc_op,
        }))
    }

    /// Whether the loop body can run with its counter in the VM accumulator
    /// (Cut 17): the counter appears only as (a) a plain read, (b) a simple
    /// `counter = expr` assignment whose expression is a statement, or (c) a
    /// `counter++`/`counter--` whose expression is a statement. Anything
    /// else — value-position assignments/updates, compound assigns, var-decl
    /// or for-head rebinds — would read/write through the binding, which is
    /// stale mid-loop.
    fn acc_body_safe(&self, body: &Stmt, name: crux::AtomId) -> bool {
        acc_stmt_safe(body, name)
    }

    fn new_label(&mut self) -> usize {
        let label = self.next_label;
        self.next_label += 1;
        label
    }

    fn place(&mut self, label: usize) {
        self.labels.insert(label, self.steps.len());
    }

    /// Intern a literal into the body's constant pool and return its index.
    /// The pooled `Value` is traced by the finished [`CompiledBody`], so the
    /// box survives for the body's lifetime.
    fn intern_const(&mut self, value: Value) -> u32 {
        let index = self.consts.len() as u32;
        self.consts.push(value);
        index
    }

    fn emit(&mut self, step: Step) {
        // A step that switches the lexical environment (block/loop/catch/
        // with envs) makes the body's env non-constant: the dispatch loop
        // must keep syncing the running context for it.
        if matches!(
            &step,
            Step::EnterBlock { .. }
                | Step::EnterLoopEnv { .. }
                | Step::EnterIterTdzEnv { .. }
                | Step::PerIteration { .. }
                | Step::EnterPerIteration { .. }
                | Step::EnterWith
                | Step::CatchBind { .. }
        ) {
            self.env_changing = true;
        }
        self.steps.push(step);
    }

    /// Emit a debug point if a session is attached (§14.4). One place for the
    /// gate, so the statement and back-edge sites cannot drift apart.
    fn emit_debug_point(&mut self, span: crux::span::Span) {
        if self.debug_points {
            self.emit(Step::DebugCheck { span });
        }
    }

    fn jump(&mut self, target: usize) {
        let index = self.steps.len();
        self.steps.push(Step::Jump(0));
        self.fixups.push(Fixup::Jump(index, target));
    }

    fn jump_if_false(&mut self, target: usize) {
        let index = self.steps.len();
        self.steps.push(Step::JumpIfFalse(0));
        self.fixups.push(Fixup::JumpIfFalse(index, target));
    }

    fn jump_if_true(&mut self, target: usize) {
        let index = self.steps.len();
        self.steps.push(Step::JumpIfTrue(0));
        self.fixups.push(Fixup::JumpIfTrue(index, target));
    }

    fn jump_if_false_keep(&mut self, target: usize) {
        let index = self.steps.len();
        self.steps.push(Step::JumpIfFalseKeep(0));
        self.fixups.push(Fixup::JumpIfFalseKeep(index, target));
    }

    fn jump_if_true_keep(&mut self, target: usize) {
        let index = self.steps.len();
        self.steps.push(Step::JumpIfTrueKeep(0));
        self.fixups.push(Fixup::JumpIfTrueKeep(index, target));
    }

    fn jump_if_nullish_keep(&mut self, target: usize) {
        let index = self.steps.len();
        self.steps.push(Step::JumpIfNullishKeep(0));
        self.fixups.push(Fixup::JumpIfNullishKeep(index, target));
    }

    fn jump_if_chain_short(&mut self, target: usize) {
        let index = self.steps.len();
        self.steps.push(Step::JumpIfChainShort(0));
        self.fixups.push(Fixup::JumpIfChainShort(index, target));
    }

    /// Enter an optional-chain node: the outermost node of a chain that may
    /// short-circuit emits the runtime clear when it finishes. Returns
    /// whether the node contributes a chain depth — the paired
    /// [`Compiler::leave_chain`] needs it, because a nested non-optional
    /// member between chain links (`a.b?.c`'s `a.b`) must not consume the
    /// enclosing chain's depth (that premature clear was the `a?.b.m` bug:
    /// the flag was cleared before the `.m` guard).
    fn enter_chain(&mut self, expr: &Expr) -> bool {
        if expr_may_short_circuit(expr) {
            self.chain_depth += 1;
            true
        } else {
            false
        }
    }

    fn leave_chain(&mut self, entered: bool) {
        if entered {
            self.chain_depth -= 1;
            if self.chain_depth == 0 {
                self.emit(Step::ClearChainShort);
            }
        }
    }

    /// Compile a member property access, skipping it when an upstream `?.`
    /// short-circuited (the chain value is already `undefined` on the stack,
    /// spec 13.4.3).
    fn compile_member_property_guarded(
        &mut self,
        member: &syntax::ast::MemberExpr,
    ) -> Result<(), JsError> {
        if expr_may_short_circuit(&member.object) {
            let end = self.new_label();
            self.jump_if_chain_short(end);
            self.compile_member_property(member)?;
            self.place(end);
        } else {
            self.compile_member_property(member)?;
        }
        Ok(())
    }

    /// Compile a call's arguments and the call step, skipping both when an
    /// upstream `?.` short-circuited: the whole chain is `undefined` (spec
    /// 13.4.3). When no optional chain is open the guard is provably dead
    /// (`chain_short` is set only inside a chain and cleared on leaving it,
    /// and a parenthesized callee's own `?.` is cleared before the call) — a
    /// plain `f(n)` in a hot loop would otherwise dispatch the guard's
    /// `JumpIfChainShort`/`Jump` pair every iteration.
    fn compile_call_args_guarded(
        &mut self,
        args: &[Argument],
        direct_eval: bool,
        span: crux::Span,
    ) -> Result<(), JsError> {
        if self.chain_depth == 0 {
            return self.compile_call_args(args, direct_eval, span);
        }
        let short = self.new_label();
        let end = self.new_label();
        self.jump_if_chain_short(short);
        self.compile_call_args(args, direct_eval, span)?;
        self.jump(end);
        self.place(short);
        self.emit(Step::Pop);
        self.emit(Step::Pop);
        self.emit(Step::Push(Value::Undefined));
        self.place(end);
        Ok(())
    }

    /// The argument compilation + call step (fast plain args or the vector
    /// form), shared by the guarded and unguarded call paths.
    fn compile_call_args(
        &mut self,
        args: &[Argument],
        direct_eval: bool,
        span: crux::Span,
    ) -> Result<(), JsError> {
        let tail = self.tail;
        self.tail = false; // arguments are never in tail position
        // A direct eval ALWAYS takes the vector form (Cut 50): the fast
        // form's JIT path does not handle eval, and the vector handlers do —
        // so its arguments must be built in the VM's vector, not on the
        // stack.
        let argc = self.compile_arguments(args, !direct_eval)?;
        // A certified script's sync point (see `Compiler::script_sync_point`):
        // the flush goes AFTER the arguments are evaluated, so a slot the
        // argument expressions just wrote is what the callee sees — and the
        // reload after the call then reads it back unchanged.
        if self.script_sync_pending {
            self.emit_script_global_flush();
        }
        self.tail = tail;
        // A direct eval stays a tail call when in tail position: the flag is
        // name-based (`eval` as the callee identifier — a shadowed `eval`
        // function is still tail-called), and the vector-form handlers route
        // a callee that really is %eval% through `perform_eval` with the
        // caller's environment intact instead of frame-replacing. A direct
        // eval ALWAYS takes the vector form (Cut 50): the fast form's JIT
        // path does not handle eval, and the vector handlers do.
        let fast = !direct_eval && argc.is_some();
        match (fast, tail) {
            (true, true) => self.emit(Step::TailCallFast {
                argc: argc.unwrap() as u8,
                direct_eval: false,
            }),
            (false, true) => self.emit(Step::TailCall { direct_eval }),
            (true, false) => self.emit(Step::CallFast {
                argc: argc.unwrap() as u8,
                direct_eval: false,
                span,
            }),
            (false, false) => self.emit(Step::Call { direct_eval, span }),
        }
        Ok(())
    }

    fn jump_if_not_nullish_keep(&mut self, target: usize) {
        let index = self.steps.len();
        self.steps.push(Step::JumpIfNotNullishKeep(0));
        self.fixups.push(Fixup::JumpIfNotNullishKeep(index, target));
    }

    fn emit_destructure_next(&mut self) {
        self.steps.push(Step::DestructureNext);
    }

    fn emit_destructure_undef(&mut self, use_default: usize) {
        let index = self.steps.len();
        self.steps.push(Step::DestructureUndef { use_default: 0 });
        self.fixups
            .push(Fixup::DestructureUndef(index, use_default));
    }

    fn leave_scopes(&mut self, count: usize) {
        for _ in 0..count {
            self.emit(Step::LeaveBlock);
        }
    }

    /// A label scoping a loop defers its continue target to the loop with a
    /// sentinel (see `labeled_continue_target`): when the loop's scope is
    /// pushed, resolve any sentinel targets in the label scopes directly
    /// beneath it (an intermediate non-loop label or other scope stops the
    /// walk).
    fn resolve_labeled_continue(&mut self, continue_target: usize, continue_count: usize) {
        // The loop's own scope is on top; the labels it resolves are beneath.
        for scope in self.scope_stack.iter_mut().rev().skip(1) {
            match scope {
                Scope::Label {
                    continue_target: target,
                    ..
                } => {
                    if let Some((usize::MAX, _)) = target {
                        *target = Some((continue_target, continue_count));
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
    }

    /// Whether a for-in/for-of head needs its lexical names in TDZ while the
    /// RHS evaluates, and if so emit the TDZ environment (spec 14.7.5.4 /
    /// 14.7.6.1).
    fn enter_iter_tdz_env(&mut self, left: &ForBinding) -> bool {
        if let ForBinding::VarDecl { kind, pattern, .. } = left
            && *kind != VarDeclKind::Var
        {
            let mut names = Vec::new();
            crate::script::bound_names(pattern, &mut names);
            if !names.is_empty() {
                self.emit(Step::EnterIterTdzEnv { names });
                return true;
            }
        }
        false
    }

    fn leave_iter_tdz_env(&mut self, entered: bool) {
        if entered {
            self.emit(Step::LeaveIterTdzEnv);
        }
    }

    fn resolve(&mut self) {
        for fixup in std::mem::take(&mut self.fixups) {
            match fixup {
                Fixup::Jump(index, label) => {
                    self.steps[index] = Step::Jump(self.labels[&label]);
                }
                Fixup::JumpIfFalse(index, label) => {
                    self.steps[index] = Step::JumpIfFalse(self.labels[&label]);
                }
                Fixup::JumpIfTrue(index, label) => {
                    self.steps[index] = Step::JumpIfTrue(self.labels[&label]);
                }
                Fixup::JumpIfFalseKeep(index, label) => {
                    self.steps[index] = Step::JumpIfFalseKeep(self.labels[&label]);
                }
                Fixup::JumpIfTrueKeep(index, label) => {
                    self.steps[index] = Step::JumpIfTrueKeep(self.labels[&label]);
                }
                Fixup::JumpIfNullishKeep(index, label) => {
                    self.steps[index] = Step::JumpIfNullishKeep(self.labels[&label]);
                }
                Fixup::JumpIfNotNullishKeep(index, label) => {
                    self.steps[index] = Step::JumpIfNotNullishKeep(self.labels[&label]);
                }
                Fixup::JumpIfRelImm {
                    index,
                    label,
                    op,
                    slot,
                    imm,
                } => {
                    let target = self.labels[&label];
                    self.steps[index] = match op {
                        BinaryOp::LessThan => Step::JumpIfLtImm { slot, imm, target },
                        BinaryOp::LessEqual => Step::JumpIfLeImm { slot, imm, target },
                        BinaryOp::GreaterThan => Step::JumpIfGtImm { slot, imm, target },
                        BinaryOp::GreaterEqual => Step::JumpIfGeImm { slot, imm, target },
                        _ => unreachable!("JumpIfRelImm fixup with a non-relational op"),
                    };
                }
                Fixup::JumpIfRelGlobalImm {
                    index,
                    label,
                    op,
                    name,
                    imm,
                } => {
                    let target = self.labels[&label];
                    self.steps[index] = match op {
                        BinaryOp::LessThan => Step::JumpIfLtGlobalImm { name, imm, target },
                        BinaryOp::LessEqual => Step::JumpIfLeGlobalImm { name, imm, target },
                        BinaryOp::GreaterThan => Step::JumpIfGtGlobalImm { name, imm, target },
                        BinaryOp::GreaterEqual => Step::JumpIfGeGlobalImm { name, imm, target },
                        _ => unreachable!("JumpIfRelGlobalImm fixup with a non-relational op"),
                    };
                }
                Fixup::JumpIfRelLimit { index, label } => {
                    if let Step::JumpIfRelLimit { target, .. } = &mut self.steps[index] {
                        *target = self.labels[&label];
                    }
                }
                Fixup::JumpIfStrictEqImm {
                    index,
                    label,
                    neq,
                    slot,
                    imm,
                } => {
                    let target = self.labels[&label];
                    self.steps[index] = if neq {
                        Step::JumpIfNeqImm { slot, imm, target }
                    } else {
                        Step::JumpIfEqImm { slot, imm, target }
                    };
                }
                Fixup::TypedArrayLengthHoist { index, label } => {
                    if let Step::TypedArrayLengthHoist { target } = &mut self.steps[index] {
                        *target = self.labels[&label];
                    }
                }
                Fixup::HoistMemberGuard { index, label } => {
                    if let Step::HoistMemberGuard { target, .. } = &mut self.steps[index] {
                        *target = self.labels[&label];
                    }
                }
                Fixup::HoistGlobalGuard { index, label } => {
                    if let Step::HoistGlobalGuard { target, .. } = &mut self.steps[index] {
                        *target = self.labels[&label];
                    }
                }
                Fixup::FastLoopHead(index, body_label, after_label) => {
                    if let Step::FastLoopHead {
                        body_start, after, ..
                    } = &mut self.steps[index]
                    {
                        *body_start = self.labels[&body_label];
                        *after = self.labels[&after_label];
                    }
                }
                Fixup::Break(index, label) => {
                    self.steps[index] = Step::Break {
                        target: self.labels[&label],
                    };
                }
                Fixup::Continue(index, label) => {
                    self.steps[index] = Step::Continue {
                        target: self.labels[&label],
                    };
                }
                Fixup::JumpIfChainShort(index, label) => {
                    self.steps[index] = Step::JumpIfChainShort(self.labels[&label]);
                }
                Fixup::Exit(index, label) => {
                    self.steps[index] = Step::Exit {
                        after: self.labels[&label],
                    };
                }
                Fixup::ForInNext(index, label) => {
                    if let Step::ForInNext { done, .. } = &mut self.steps[index] {
                        *done = self.labels[&label];
                    }
                }
                Fixup::ForInBoundary(index, top, end) => {
                    if let Step::ForInBegin { top: t, end: e } = &mut self.steps[index] {
                        *t = self.labels[&top];
                        *e = self.labels[&end];
                    }
                }
                Fixup::ForOfBoundary(index, top, end) => {
                    // Preserve the compiler-assigned `cursor` (a wholesale
                    // reconstruction would reset it to `(0, 0)`).
                    if let Step::ForOfBegin { cursor, .. } = self.steps[index] {
                        self.steps[index] = Step::ForOfBegin {
                            top: self.labels[&top],
                            end: self.labels[&end],
                            cursor,
                        };
                    }
                }
                Fixup::AsyncForOfBoundary(index, top, end) => {
                    self.steps[index] = Step::AsyncForOfBegin {
                        top: self.labels[&top],
                        end: self.labels[&end],
                    };
                }
                Fixup::ForOfNext(index, label) => {
                    if let Step::ForOfNext { done, .. } = &mut self.steps[index] {
                        *done = self.labels[&label];
                    }
                }
                Fixup::ForOfNextBindLocal(index, label) => {
                    if let Step::ForOfNextBindLocal { done, .. } = &mut self.steps[index] {
                        *done = self.labels[&label];
                    }
                }
                Fixup::DestructureUndef(index, label) => {
                    self.steps[index] = Step::DestructureUndef {
                        use_default: self.labels[&label],
                    };
                }
                Fixup::AsyncForOfNext(index, label) => {
                    self.steps[index] = Step::AsyncForOfTest {
                        done: self.labels[&label],
                    };
                }
                Fixup::SwitchTest(index, label) => {
                    self.steps[index] = Step::SwitchTest {
                        case: self.labels[&label],
                    };
                }
                Fixup::YieldStarNext(index, label) => {
                    self.steps[index] = Step::YieldStarNext {
                        done: self.labels[&label],
                    };
                }
                Fixup::YieldStarResume(index, loop_label, done_label, yield_label) => {
                    self.steps[index] = Step::YieldStarResume {
                        loop_top: self.labels[&loop_label],
                        done: self.labels[&done_label],
                        yield_at: self.labels[&yield_label],
                    };
                }
                Fixup::AsyncYieldStarNext(index, label) => {
                    self.steps[index] = Step::AsyncYieldStarNext {
                        done: self.labels[&label],
                    };
                }
                Fixup::AsyncYieldStarInspect(index, label) => {
                    self.steps[index] = Step::AsyncYieldStarInspect {
                        done: self.labels[&label],
                    };
                }
                Fixup::AsyncYieldStarResume(index, loop_label, done_label, inspect_index) => {
                    self.steps[index] = Step::AsyncYieldStarResume {
                        loop_top: self.labels[&loop_label],
                        done: self.labels[&done_label],
                        inspect: inspect_index,
                    };
                }
            }
        }
    }

    fn break_target(&self, label: Option<&crux::AtomId>) -> Result<(usize, usize), JsError> {
        match label {
            None => {
                for scope in self.scope_stack.iter().rev() {
                    match scope {
                        Scope::Loop {
                            break_target,
                            break_count,
                            ..
                        } => return Ok((*break_target, *break_count)),
                        Scope::Switch {
                            break_target,
                            break_count,
                        } => return Ok((*break_target, *break_count)),
                        Scope::Iteration {
                            break_target,
                            closed,
                            ..
                        } => return Ok((*break_target, *closed)),
                        _ => {}
                    }
                }
                Err(JsError::new(
                    ErrorKind::SyntaxError,
                    "Illegal break statement".into(),
                ))
            }
            Some(label) => {
                for scope in self.scope_stack.iter().rev() {
                    if let Scope::Label {
                        name,
                        break_target,
                        break_count,
                        ..
                    } = scope
                        && name == label
                    {
                        return Ok((*break_target, *break_count));
                    }
                }
                Err(JsError::new(
                    ErrorKind::SyntaxError,
                    "Undefined label in break statement".into(),
                ))
            }
        }
    }

    fn continue_target(&self, label: Option<&crux::AtomId>) -> Result<(usize, usize), JsError> {
        match label {
            None => {
                for scope in self.scope_stack.iter().rev() {
                    match scope {
                        Scope::Loop {
                            continue_target,
                            continue_count,
                            ..
                        } => return Ok((*continue_target, *continue_count)),
                        Scope::Iteration {
                            continue_target,
                            open,
                            ..
                        } => return Ok((*continue_target, *open)),
                        _ => {}
                    }
                }
                Err(JsError::new(
                    ErrorKind::SyntaxError,
                    "Illegal continue statement".into(),
                ))
            }
            Some(label) => {
                // A labelled loop's continue target is the innermost loop
                // scope beneath the label.
                let mut found_label = false;
                for scope in self.scope_stack.iter().rev() {
                    match scope {
                        Scope::Label {
                            name,
                            continue_target,
                            ..
                        } => {
                            if name == label
                                && let Some((target, count)) = continue_target
                                && *target != usize::MAX
                            {
                                return Ok((*target, *count));
                            }
                            if name == label {
                                found_label = true;
                            }
                        }
                        Scope::Loop {
                            continue_target,
                            continue_count,
                            ..
                        } if found_label => {
                            return Ok((*continue_target, *continue_count));
                        }
                        Scope::Iteration {
                            continue_target,
                            open,
                            ..
                        } if found_label => {
                            return Ok((*continue_target, *open));
                        }
                        _ => {}
                    }
                }
                Err(JsError::new(
                    ErrorKind::SyntaxError,
                    "Undefined label in continue statement".into(),
                ))
            }
        }
    }
}

impl Compiler {
    fn compile_statements(&mut self, stmts: &[Stmt]) -> Result<(), JsError> {
        for stmt in stmts {
            self.compile_statement(stmt)?;
        }
        Ok(())
    }

    /// The declarations a block environment instantiates at entry:
    /// `block_declaration_instantiation` ignores every other statement kind.
    fn block_decls(stmts: &[Stmt]) -> Vec<Stmt> {
        stmts
            .iter()
            .filter(|stmt| match &stmt.kind {
                StmtKind::VarDecl { kind, .. } => *kind != VarDeclKind::Var,
                StmtKind::UsingDecl { .. } | StmtKind::ClassDecl(_) | StmtKind::FunctionDecl(_) => {
                    true
                }
                _ => false,
            })
            .cloned()
            .collect()
    }

    /// A block's interior: the Annex B entries / block environment and its
    /// statement list. `compile_statement` wraps it in `ListBegin`/
    /// `ListEnd`; a `for` body whose completion the loop discards compiles
    /// the interior alone (see `compile_for_body`).
    fn compile_block_contents(&mut self, block: &Block) -> Result<(), JsError> {
        let overrides = self.shadow_overrides(&block.stmts);
        let span = (block.span.start, block.span.end);
        self.in_shadow_scope(overrides, |this| {
            this.emit_tdz_reset(span, &block.stmts);
            this.compile_block_body(block)
        })
    }

    fn compile_block_body(&mut self, block: &Block) -> Result<(), JsError> {
        if self.fast_block(&block.stmts) {
            // Cut 3: a fast body's block has no lexical declarations
            // that need an environment, so it contributes no
            // environment (the per-iteration env allocation in hot
            // loops disappears). The scope count is untouched, so
            // control-transfer unwinds stay balanced.
            //
            // Cut 6 first slice: an Annex B block function
            // declaration keeps the block env-free — the block
            // binding is a frame slot initialized at block entry
            // (14.2.3), and the declaration statement copies it into
            // the hoisted var binding (B.3.3.3).
            let indices = self.annex_b_block_entries(&block.stmts);
            self.annex_b_stack.push(indices.clone());
            for &index in &indices {
                let (name, function, block_slot) = {
                    let scope = self
                        .scope
                        .as_ref()
                        .expect("Annex B entries imply a certified body");
                    let entry = &scope.annex_b[index];
                    (entry.name, entry.function.clone(), entry.block_slot)
                };
                let outer_chain = self.closure_outer_chain();
                let per_iteration_chain = self.closure_per_iteration_chain();
                self.emit(Step::FunctionDeclInit {
                    name,
                    function,
                    frame_slot: Some(block_slot),
                    context_slot: None,
                    outer_chain,
                    per_iteration_chain,
                });
            }
            self.compile_statements(&block.stmts)?;
            self.annex_b_stack.pop();
        } else {
            self.emit(Step::EnterBlock {
                decls: Self::block_decls(&block.stmts),
            });
            self.scope_count += 1;
            self.compile_statements(&block.stmts)?;
            self.scope_count -= 1;
            self.emit(Step::LeaveBlock);
        }
        Ok(())
    }

    fn compile_statement(&mut self, stmt: &Stmt) -> Result<(), JsError> {
        // The debug point (§14.4): one per statement, at its source span, so a
        // debugger has a place to stop that is not also a place the compiler
        // may fold away. A compile input (the session flag, recompiled on the
        // attach transition), because the dispatch it costs in the interpreter
        // cannot be removed once the step is in the body.
        self.emit_debug_point(stmt.span);
        match &stmt.kind {
            StmtKind::Block(block) => {
                // An empty block is unobservable, certified or not: it declares
                // nothing, so its environment holds no binding and nothing
                // inside it can read the scope or `return`/`break` past the
                // `ListEnd`. Entering the environment, and the
                // `ListBegin`/`ListEnd` pair (which would only save and restore
                // the same completion), are therefore dead steps — which is what
                // a program made of empty blocks pays per brace pair.
                if block.stmts.is_empty() {
                    return Ok(());
                }
                self.emit(Step::ListBegin);
                self.compile_block_contents(block)?;
                self.emit(Step::ListEnd);
            }
            StmtKind::Expr(expr) => {
                // Cut 34: a statement-position assignment to a fast binding
                // stores AND sets the statement completion in one step
                // (`FusedStore*`), so no result `Dup` for `SetCompletion` to
                // pop. Any other expression still leaves its value for
                // `SetCompletion`.
                let prev = self.statement_expr;
                self.statement_expr = true;
                self.fused_completion = false;
                self.compile_expr(expr)?;
                self.statement_expr = prev;
                if self.fused_completion {
                    self.fused_completion = false;
                } else {
                    self.emit(Step::SetCompletion);
                }
            }
            StmtKind::VarDecl { kind, decls, .. } => {
                let declaration = *kind != VarDeclKind::Var;
                for decl in decls {
                    if let Some(init) = &decl.init {
                        // Cut 3/5 fast path: `var x = init` with a fast
                        // binding — the slot exists (hoisted, undefined) or
                        // the global property exists (instantiation created
                        // it), so the initializer writes it directly. The
                        // resolve-before-init rule is only observable via a
                        // `with` scope (excluded from the fast path).
                        if let BindingPattern::Ident(name) = &decl.pattern {
                            match self.binding(*name) {
                                BindingLoc::Slot(slot) => {
                                    // A shadowing declaration whose value is
                                    // discarded into a scratch slot: its name is
                                    // still the shadowed binding's in the flat
                                    // map, so the store must not use that slot.
                                    let slot = self
                                        .scope
                                        .as_ref()
                                        .and_then(|scope| {
                                            scope
                                                .shadow_slots
                                                .get(&(decl.span.start, decl.span.end))
                                        })
                                        .copied()
                                        .unwrap_or(slot);
                                    self.begin_named_initializer(*name, init);
                                    self.compile_expr(init)?;
                                    self.emit(Step::InitLocal { slot });
                                    continue;
                                }
                                BindingLoc::Context(0, index) => {
                                    self.begin_named_initializer(*name, init);
                                    self.compile_expr(init)?;
                                    self.emit(Step::InitContextSlot { index });
                                    continue;
                                }
                                BindingLoc::Global => {
                                    self.begin_named_initializer(*name, init);
                                    self.compile_expr(init)?;
                                    if crate::function::is_anonymous_function_definition(init)
                                        && !self.named_folded
                                    {
                                        self.emit(Step::SetFunctionName { name: *name });
                                    }
                                    self.emit(Step::StoreGlobal { name: *name });
                                    continue;
                                }
                                // A declaration's name is bound in this body,
                                // never an enclosing body's capture.
                                BindingLoc::Context(_, _) | BindingLoc::CapturedIteration(_, _) => {
                                    unreachable!("a declaration cannot bind an outer context")
                                }
                                // A declaration of an active accumulator
                                // counter is rejected by the loop-body scan.
                                BindingLoc::Acc => {
                                    unreachable!("a loop body cannot redeclare its counter")
                                }
                                BindingLoc::Env => {}
                            }
                        }
                        // spec 14.3.2 step 2: a `var` identifier's binding is
                        // resolved before its initializer runs — a `with`
                        // object's property is the assignment target even
                        // when the initializer mutates the object.
                        if !declaration && let BindingPattern::Ident(name) = &decl.pattern {
                            self.emit(Step::ResolveVarIdent { name: *name });
                        }
                        if let BindingPattern::Ident(name) = &decl.pattern {
                            self.begin_named_initializer(*name, init);
                        }
                        self.compile_expr(init)?;
                        if let BindingPattern::Ident(name) = &decl.pattern
                            && crate::function::is_anonymous_function_definition(init)
                            && !self.named_folded
                        {
                            // NamedEvaluation (spec 14.2.2 step 2.d): an
                            // anonymous function/class initializer is named
                            // after its binding.
                            self.emit(Step::SetFunctionName { name: *name });
                        }
                        if self.binding_pattern_contains_suspension(&decl.pattern)
                            || self.scope.is_some()
                        {
                            // Defaults/computed keys with `yield`/`await`
                            // compile inline so they can suspend; a certified
                            // body (Cut 59) compiles EVERY pattern to the
                            // primitive `Destructure*` steps with flat
                            // slot/context binds (the wholesale
                            // `DeclInit`/`Destructure` steps bind through the
                            // environment machinery, which a certified body
                            // never consults).
                            self.compile_destructure_binding(&decl.pattern, declaration)?;
                        } else if !declaration && matches!(decl.pattern, BindingPattern::Ident(_)) {
                            self.emit(Step::PutVarReference);
                            // The binding step re-pushed the initialized
                            // value (its assignment-expression semantics); a
                            // declaration statement completes empty, so the
                            // value is discarded. Without this, an
                            // env-path declaration inside a loop body
                            // leaves one handle per iteration on the
                            // precisely-traced value stack, retaining every
                            // initialized object for the loop's duration.
                            self.emit(Step::Pop);
                        } else {
                            let step = if declaration {
                                Step::DeclInit {
                                    pattern: decl.pattern.clone(),
                                }
                            } else {
                                Step::Destructure {
                                    pattern: decl.pattern.clone(),
                                }
                            };
                            self.emit(step);
                            // See the `PutVarReference` branch above: a
                            // statement-position declaration's bound value
                            // is not the statement's result.
                            self.emit(Step::Pop);
                        }
                    } else if declaration {
                        // `let x;` initializes the binding to *undefined*
                        // (spec 14.2.1 step 4); the binding was created
                        // uninitialized by declaration instantiation. A
                        // slot-bound identifier writes the frame slot
                        // directly (the frame started it in the TDZ); a
                        // certified destructuring pattern (Cut 59) compiles
                        // the primitive steps over the pushed `undefined`
                        // (a no-init array/object pattern destructures it
                        // and throws).
                        if let BindingPattern::Ident(name) = &decl.pattern
                            && let BindingLoc::Slot(slot) = self.binding(*name)
                        {
                            // A shadowing declaration (its name is still the
                            // shadowed binding's in the flat map) writes the
                            // scratch slot, not the live binding's.
                            let slot = self
                                .scope
                                .as_ref()
                                .and_then(|scope| {
                                    scope.shadow_slots.get(&(decl.span.start, decl.span.end))
                                })
                                .copied()
                                .unwrap_or(slot);
                            self.emit(Step::Push(Value::Undefined));
                            self.emit(Step::InitLocal { slot });
                        } else if self.scope.is_some() {
                            self.emit(Step::Push(Value::Undefined));
                            self.compile_destructure_binding(&decl.pattern, declaration)?;
                        } else {
                            self.emit(Step::Push(Value::Undefined));
                            self.emit(Step::DeclInit {
                                pattern: decl.pattern.clone(),
                            });
                            self.emit(Step::Pop);
                        }
                    }
                }
            }
            StmtKind::UsingDecl { is_await, decls } => {
                for decl in decls {
                    if let Some(init) = &decl.init {
                        if let BindingPattern::Ident(name) = &decl.pattern {
                            self.begin_named_initializer(*name, init);
                        }
                        self.compile_expr(init)?;
                        if let BindingPattern::Ident(name) = &decl.pattern
                            && crate::function::is_anonymous_function_definition(init)
                            && !self.named_folded
                        {
                            // NamedEvaluation (spec 14.2.2 step 2.d): an
                            // anonymous function/class initializer is named
                            // after its binding.
                            self.emit(Step::SetFunctionName { name: *name });
                        }
                        self.has_using = true;
                        self.emit(Step::UsingInit {
                            pattern: decl.pattern.clone(),
                            is_await: *is_await,
                        });
                        // `UsingInit` re-pushes the registered value like
                        // `DeclInit`; the declaration statement's value is
                        // empty, so it is discarded.
                        self.emit(Step::Pop);
                    }
                }
            }
            StmtKind::Return(expr) => {
                let has_value = expr.is_some();
                if let Some(expr) = expr {
                    // A proper tail call (spec 14.2.2): strict mode, outside
                    // any try, no `with` in scope (the callee could resolve
                    // through it), in an ordinary body, with no `using`
                    // declarations (their disposal would be skipped by the
                    // frame replacement) — the argument's final call compiles
                    // to a frame-replacing tail call. A return in the
                    // innermost try's own catch-without-finally or finally
                    // clause is also tail-eligible (`tail_safe_depth ==
                    // try_depth`): the try's frame is already consumed when
                    // the clause runs, and with `try_depth <= 1` no outer
                    // catch could observe a throw from the callee and no
                    // outer finally must run after it. The env unwind and
                    // `Return` below still emit: they are dead after a
                    // replaced frame but required by the non-tail branches of
                    // a forwarded shape (`return a ? 0 : f(b)`).
                    let eligible = self.strict
                        && self.try_depth == self.tail_safe_depth
                        && self.try_depth <= 1
                        && self.with_depth == 0
                        && !self.is_async_generator
                        && !self.has_using;
                    let saved = self.tail;
                    self.tail = eligible;
                    self.compile_expr(expr)?;
                    self.tail = saved;
                } else {
                    self.emit(Step::Push(Value::Undefined));
                }
                self.leave_scopes(self.scope_count);
                if self.is_async_generator && has_value {
                    // spec ReturnStatement evaluation step 3: only
                    // `return Expression` in an async generator awaits
                    // the value before completing
                    // (AsyncGeneratorCompleteStep does not unwrap);
                    // `return;` completes with `undefined` without
                    // awaiting.
                    //
                    // There is no `await` token to site the suspension at, so
                    // the statement is the site: the returned expression's own
                    // start, which is where the code is.
                    let span = expr.as_ref().map_or(stmt.span, |expr| expr.span);
                    self.emit(Step::Await { span });
                }
                self.emit(Step::Return);
            }
            StmtKind::Throw(expr) => {
                self.compile_expr(expr)?;
                self.emit(Step::Throw { span: expr.span });
            }
            StmtKind::If {
                test,
                consequent,
                alternate,
            } => {
                // A certified loop body's statements lower to register runs
                // (or step-path statements whose own SetCompletion writes the
                // register), and the loop's own trailing NormalizeCompletion
                // defines its completion — the per-if reset exists only so the
                // if's own NormalizeCompletion can turn an empty register into
                // Normal(undefined), which the loop boundary already does. It
                // is a redundant per-iteration dispatch on the branchy hot
                // path, so emit it only outside certified loop bodies (the
                // register runs never touch the completion register, so
                // skipping it there is unobservable).
                let in_certified_loop = self.scope.is_some()
                    && self
                        .scope_stack
                        .iter()
                        .any(|s| matches!(s, Scope::Loop { .. }));
                if !in_certified_loop {
                    self.emit(Step::ResetCompletion);
                }
                let else_label = self.new_label();
                let end_label = self.new_label();
                if let Some((slot, imm, neq)) = self.fused_strict_eq_test(test) {
                    // The `x === N` / `x !== N` condition fuses with the
                    // false-jump (LoadLocal + BinaryImm + JumpIfFalse).
                    self.emit_fused_strict_eq_test(neq, slot, imm, else_label);
                } else {
                    self.compile_expr(test)?;
                    self.jump_if_false(else_label);
                }
                self.compile_statement(consequent)?;
                self.jump(end_label);
                self.place(else_label);
                if let Some(alternate) = alternate {
                    self.compile_statement(alternate)?;
                }
                self.place(end_label);
                self.emit(Step::NormalizeCompletion);
            }
            StmtKind::While { test, body } => {
                let guard = self.begin_loop_sync(stmt);
                self.emit(Step::ResetCompletion);
                let test_label = self.new_label();
                let end_label = self.new_label();
                let break_count = self.scope_count;
                let continue_count = self.scope_count;
                self.scope_stack.push(Scope::Loop {
                    break_target: end_label,
                    break_count,
                    continue_target: test_label,
                    continue_count,
                });
                self.resolve_labeled_continue(test_label, continue_count);
                self.place(test_label);
                if let Some((slot, imm, neq)) = self.fused_strict_eq_test(test) {
                    // The `x === N` / `x !== N` condition fuses with the
                    // false-jump (LoadLocal + BinaryImm + JumpIfFalse).
                    self.emit_fused_strict_eq_test(neq, slot, imm, end_label);
                } else if let Some((op, loc, name, imm)) = self.fused_rel_test(test) {
                    // Cut 4/5: the loop test `binding <op> imm` fuses with
                    // the false-jump (LoadLocal/LoadGlobal + BinaryImm +
                    // JumpIfFalse).
                    self.emit_fused_rel_test(op, loc, name, imm, end_label);
                } else {
                    self.compile_expr(test)?;
                    self.jump_if_false(end_label);
                }
                self.compile_statement(body)?;
                // The back edge (§14.4): a `continue` skips the body's last
                // statement point, and a body with no statements has none at
                // all, so the iteration boundary needs its own.
                self.emit_debug_point(stmt.span);
                self.jump(test_label);
                self.place(end_label);
                self.emit(Step::NormalizeCompletion);
                self.scope_stack.pop();
                self.end_loop_sync(guard);
            }
            StmtKind::DoWhile { body, test } => {
                let guard = self.begin_loop_sync(stmt);
                self.emit(Step::ResetCompletion);
                let body_label = self.new_label();
                let test_label = self.new_label();
                let end_label = self.new_label();
                let break_count = self.scope_count;
                let continue_count = self.scope_count;
                self.scope_stack.push(Scope::Loop {
                    break_target: end_label,
                    break_count,
                    continue_target: test_label,
                    continue_count,
                });
                self.resolve_labeled_continue(test_label, continue_count);
                self.place(body_label);
                self.compile_statement(body)?;
                self.place(test_label);
                self.compile_expr(test)?;
                self.emit_debug_point(stmt.span);
                self.jump_if_true(body_label);
                self.place(end_label);
                self.emit(Step::NormalizeCompletion);
                self.scope_stack.pop();
                self.end_loop_sync(guard);
            }
            StmtKind::For {
                init,
                test,
                update,
                body,
            } => {
                let guard = self.begin_loop_sync(stmt);
                self.compile_for(
                    init.as_ref(),
                    test.as_ref(),
                    update.as_ref(),
                    body,
                    stmt.span,
                )?;
                self.end_loop_sync(guard);
            }
            StmtKind::ForIn { left, right, body } => {
                let guard = self.begin_loop_sync(stmt);
                self.compile_for_in(left, right, body, stmt.span)?;
                self.end_loop_sync(guard);
            }
            StmtKind::ForOf {
                left,
                right,
                body,
                is_await,
            } => {
                let guard = self.begin_loop_sync(stmt);
                if *is_await {
                    self.compile_async_for_of(left, right, body, stmt.span)?;
                } else {
                    self.compile_for_of(left, right, body, stmt.span)?;
                }
                self.end_loop_sync(guard);
            }
            StmtKind::Labeled { label, body } => {
                self.emit(Step::ResetCompletion);
                let break_target = self.new_label();
                let break_count = self.scope_count;
                let continue_target = labeled_continue_target(body);
                self.scope_stack.push(Scope::Label {
                    name: *label,
                    break_target,
                    break_count,
                    continue_target,
                });
                self.compile_statement(body)?;
                self.place(break_target);
                self.emit(Step::NormalizeCompletion);
                self.scope_stack.pop();
            }
            StmtKind::Break(label) => {
                let (target, count) = self.break_target(label.as_ref())?;
                self.leave_scopes(self.scope_count.saturating_sub(count));
                let index = self.steps.len();
                self.emit(Step::Break { target: 0 });
                self.fixups.push(Fixup::Break(index, target));
            }
            StmtKind::Continue(label) => {
                let (target, count) = self.continue_target(label.as_ref())?;
                self.leave_scopes(self.scope_count.saturating_sub(count));
                let index = self.steps.len();
                self.emit(Step::Continue { target: 0 });
                self.fixups.push(Fixup::Continue(index, target));
            }
            StmtKind::Switch {
                discriminant,
                cases,
            } => self.compile_switch(discriminant, cases, stmt.span)?,
            StmtKind::Try {
                block,
                handler,
                finalizer,
            } => self.compile_try(block, handler.as_ref(), finalizer.as_ref())?,
            StmtKind::With { object, body } => {
                self.emit(Step::ResetCompletion);
                self.compile_expr(object)?;
                self.emit(Step::EnterWith);
                self.scope_count += 1;
                self.with_depth += 1;
                self.compile_statement(body)?;
                self.with_depth -= 1;
                self.scope_count -= 1;
                self.emit(Step::LeaveBlock);
                self.emit(Step::NormalizeCompletion);
            }
            StmtKind::ClassDecl(class) => {
                // A class declaration whose heritage or computed names
                // suspend: evaluate the definition through the VM, then
                // initialize the declaration's binding (created uninitialized
                // by declaration instantiation).
                self.compile_class(class)?;
                if let Some(name) = class.name {
                    self.emit(Step::DeclInit {
                        pattern: BindingPattern::Ident(name),
                    });
                    // `DeclInit` re-pushed the class value; a class
                    // declaration completes empty.
                    self.emit(Step::Pop);
                }
            }
            StmtKind::Empty | StmtKind::Debugger => {}
            StmtKind::FunctionDecl(function) => {
                if self.scope.is_none() {
                    // A certified body's top-level declarations were
                    // initialized at entry (`FunctionDeclInit`); the
                    // declaration statement itself is empty (15.2.6). The
                    // env path evaluates it in place (incl. the Annex B
                    // forms).
                    self.emit(Step::FunctionDecl {
                        stmt: Box::new(stmt.clone()),
                    });
                } else if function.statement_position {
                    // Cut 6 continuation (Annex B): a statement-position
                    // declaration instantiates the closure into the hoisted
                    // var binding's slot — the transient block env of the
                    // env path is unobservable. A dead declaration (no
                    // entry) is empty.
                    if let Some(entry) = self.statement_fn(function) {
                        let outer_chain = self.closure_outer_chain();
                        let per_iteration_chain = self.closure_per_iteration_chain();
                        self.emit(Step::FunctionDeclInit {
                            name: entry.name,
                            function: Box::new(function.clone()),
                            frame_slot: entry.frame_slot,
                            context_slot: entry.context_slot,
                            outer_chain,
                            per_iteration_chain,
                        });
                    }
                } else if let Some((block_slot, var_slot)) = self.annex_b_copy_target(function) {
                    // Cut 6 first slice: an Annex B block function — the
                    // declaration statement copies the block binding (its
                    // current value) into the hoisted var binding; the
                    // block binding itself was initialized at block entry.
                    self.emit(Step::LoadLocal { slot: block_slot });
                    self.emit(Step::InitLocal { slot: var_slot });
                }
            }
        }
        Ok(())
    }

    /// The step index a `Fixup` patches (the first field of every variant).
    fn fixup_index(fixup: &mut Fixup) -> &mut usize {
        match fixup {
            Fixup::Jump(index, _)
            | Fixup::JumpIfFalse(index, _)
            | Fixup::JumpIfTrue(index, _)
            | Fixup::JumpIfFalseKeep(index, _)
            | Fixup::JumpIfTrueKeep(index, _)
            | Fixup::JumpIfNullishKeep(index, _)
            | Fixup::JumpIfNotNullishKeep(index, _) => index,
            Fixup::ForOfBoundary(index, _, _) => index,
            Fixup::ForInBoundary(index, _, _) => index,
            Fixup::AsyncForOfBoundary(index, _, _) => index,
            Fixup::JumpIfRelImm { index, .. } => index,
            Fixup::JumpIfRelGlobalImm { index, .. } => index,
            Fixup::JumpIfRelLimit { index, .. } => index,
            Fixup::JumpIfStrictEqImm { index, .. } => index,
            Fixup::FastLoopHead(index, _, _) => index,
            Fixup::TypedArrayLengthHoist { index, .. } => index,
            Fixup::HoistMemberGuard { index, .. } => index,
            Fixup::HoistGlobalGuard { index, .. } => index,
            Fixup::Break(index, _) => index,
            Fixup::Continue(index, _) => index,
            Fixup::JumpIfChainShort(index, _) => index,
            Fixup::Exit(index, _) => index,
            Fixup::ForInNext(index, _) => index,
            Fixup::ForOfNext(index, _) => index,
            Fixup::ForOfNextBindLocal(index, _) => index,
            Fixup::DestructureUndef(index, _) => index,
            Fixup::AsyncForOfNext(index, _) => index,
            Fixup::SwitchTest(index, _) => index,
            Fixup::YieldStarNext(index, _) => index,
            Fixup::YieldStarResume(index, _, _, _) => index,
            Fixup::AsyncYieldStarNext(index, _) => index,
            Fixup::AsyncYieldStarInspect(index, _) => index,
            Fixup::AsyncYieldStarResume(index, _, _, _) => index,
        }
    }

    /// Replace the segmented straight-line runs of a compiled body (offsets
    /// into `steps[base..]`) with `RunRegBody` steps and re-base the labels
    /// and the fixups recorded from `base` onward (the collapse shifts the
    /// remaining steps). A label placed strictly inside a run would lose its
    /// target to the collapse, so the body stays unsegmented then.
    fn apply_register_runs(
        &mut self,
        base: usize,
        body_fixups: usize,
        runs: Vec<(usize, usize, Box<[LeafOp]>)>,
    ) {
        if runs.is_empty() {
            return;
        }
        let runs: Vec<(usize, usize, Box<[LeafOp]>)> = runs
            .into_iter()
            .map(|(start, end, ops)| (start + base, end + base, ops))
            .collect();
        // A jump target (a label) strictly inside a run cannot be patched to
        // the middle of a register body — keep the whole body on the step
        // path.
        if self.labels.values().any(|&label| {
            runs.iter()
                .any(|(start, end, _)| *start < label && label < *end)
        }) {
            return;
        }
        // The number of steps each run absorbs, and the cumulative absorbed
        // count before a position (runs are disjoint, in order).
        let absorbed_at = |pos: usize| {
            runs.iter()
                .filter(|(_, end, _)| *end <= pos)
                .map(|(start, end, _)| end - start - 1)
                .sum::<usize>()
        };
        // A run that covers a try region's boundary step would absorb the
        // step a handler index names, so the handler table could not be
        // re-based soundly — keep the body on the step path (the boundary
        // steps are not register-lowerable today, so this is a guard).
        if self.handlers.iter().any(|handler| {
            [
                Some(handler.start),
                Some(handler.try_end),
                handler.catch.map(|catch| catch.start),
                handler.catch.map(|catch| catch.end),
                handler.finally,
            ]
            .into_iter()
            .flatten()
            .any(|pos| {
                runs.iter()
                    .any(|(start, end, _)| *start <= pos && pos < *end)
            })
        }) {
            return;
        }
        // Collapse each run from the end backwards (the earlier offsets stay
        // valid during the splices).
        for (start, end, ops) in runs.iter().rev() {
            let step = Step::RunRegBody { ops: ops.clone() };
            self.steps.splice(*start..*end, std::iter::once(step));
        }
        // Re-base the labels (step indices) and the body's fixup step
        // indices by the absorbed count before each.
        for label in self.labels.values_mut() {
            *label -= absorbed_at(*label);
        }
        for fixup in &mut self.fixups[body_fixups..] {
            let index = Self::fixup_index(fixup);
            *index -= absorbed_at(*index);
        }
        // A certified loop's protocol step carries its "continue at the head
        // bind" target inline (`back`), not through a fixup or label. A nested
        // loop whose body absorbed steps before its head bind would otherwise
        // jump past the bind to a later step, leaving the loop-head binding
        // uninitialized (a ReferenceError on the first read).
        for step in &mut self.steps {
            match step {
                Step::ForInNext { back, .. }
                | Step::ForOfNext { back, .. }
                | Step::ForOfNextBindLocal { back, .. } => *back -= absorbed_at(*back),
                _ => {}
            }
        }
        // The try-handler table records absolute step indices too: a handler
        // registered inside the collapsed loop body (a `try` in the body) or
        // covering the loop (an enclosing `try`) must follow the shift, or a
        // throw dispatches to the step after its `CatchBind` and a catch runs
        // without binding its parameter.
        for handler in &mut self.handlers {
            handler.start -= absorbed_at(handler.start);
            handler.try_end -= absorbed_at(handler.try_end);
            if let Some(catch) = &mut handler.catch {
                catch.start -= absorbed_at(catch.start);
                catch.end -= absorbed_at(catch.end);
            }
            if let Some(finally) = &mut handler.finally {
                *finally -= absorbed_at(*finally);
            }
            handler.finally_end -= absorbed_at(handler.finally_end);
        }
    }

    /// The interned "length" atom, cached once (the hoist eligibility check
    /// runs per `for` compile).
    fn length_atom() -> crux::AtomId {
        use std::sync::OnceLock;
        static LENGTH: OnceLock<crux::AtomId> = OnceLock::new();
        *LENGTH.get_or_init(|| crux::string::intern_utf8("length"))
    }

    /// Reserve a fresh hidden frame slot beyond the named bindings (gap-close
    /// M6 slice 2): `Compiler.scope` is owned, and the frame is sized from
    /// `ScopeInfo::frame_size` only when a compiled body runs, so growing it
    /// mid-compile is sound (the slot initializes `undefined`; hidden slots
    /// never carry the TDZ marker and never appear in leaf bodies).
    fn alloc_hoist_slot(&mut self) -> usize {
        let scope = self
            .scope
            .as_mut()
            .expect("a hoist requires a certified body");
        let slot = scope.frame_size;
        scope.frame_size += 1;
        scope.tdz_store.push(false);
        slot
    }

    /// Whether the loop qualifies for the typed-array `length`-limit hoist
    /// (gap-close M6 slice 2): a certified `for (var …; K <op> RECV.length;
    /// K++)` where RECV is a frame slot that the loop never assigns and the
    /// body + update are "length-pure" (no calls — nothing can detach/
    /// resize/define-`length` the view — and member access only as
    /// `RECV.length` reads or `RECV[expr] = v` stores, which cannot change
    /// the accessor-served length). Returns the receiver's frame slot.
    fn hoistable_length_loop(
        &self,
        init: Option<&ForInit>,
        test: Option<&Expr>,
        update: Option<&Expr>,
        body: &Stmt,
    ) -> Option<usize> {
        let length_atom = Self::length_atom();
        // A `var` head (a lexical head's per-iteration env machinery would
        // need duplicating across the two loop copies; keep to the common
        // shape).
        let head_names: Vec<crux::AtomId> = match init {
            Some(ForInit::VarDecl {
                kind: VarDeclKind::Var,
                decls,
            }) => decls
                .iter()
                .filter_map(|decl| match &decl.pattern {
                    BindingPattern::Ident(name) => Some(*name),
                    _ => None,
                })
                .collect(),
            _ => return None,
        };
        if head_names.is_empty() {
            return None;
        }
        // The test: `K <op> RECV.length` (a name-keyed, non-optional member
        // read of the `length` atom — the only property whose read the guard
        // probes).
        let (_, left, right) = match test {
            Some(Expr {
                kind: ExprKind::Binary { op, left, right },
                ..
            }) if matches!(
                op,
                BinaryOp::LessThan
                    | BinaryOp::LessEqual
                    | BinaryOp::GreaterThan
                    | BinaryOp::GreaterEqual
            ) =>
            {
                (op, left, right)
            }
            _ => return None,
        };
        let ExprKind::Ident(counter) = &left.kind else {
            return None;
        };
        let ExprKind::Member(MemberExpr {
            object,
            property: MemberProperty::Name(prop),
            optional: false,
            ..
        }) = &right.kind
        else {
            return None;
        };
        if *prop != length_atom {
            return None;
        }
        let ExprKind::Ident(recv_name) = &object.kind else {
            return None;
        };
        if *recv_name == *counter || head_names.contains(recv_name) {
            return None;
        }
        // The head init runs AFTER the guard in the fast copy, so a call
        // there could mutate RECV — its initializer expressions must be pure
        // too.
        let head_pure = match init {
            Some(ForInit::VarDecl { decls, .. }) => decls.iter().all(|decl| {
                matches!(&decl.pattern, BindingPattern::Ident(_))
                    && decl
                        .init
                        .as_ref()
                        .is_none_or(|init| expr_is_hoist_pure(init, *recv_name, length_atom))
            }),
            _ => false,
        };
        if !head_pure {
            return None;
        }
        // RECV must be a frame slot; the counter must not be the accumulator
        // of an enclosing loop (the recursion below compiles the head twice,
        // and an acc-path counter is a per-body singleton).
        let BindingLoc::Slot(recv_slot) = self.binding(*recv_name) else {
            return None;
        };
        if self.acc_binding.is_some() {
            return None;
        }
        // RECV is never assigned in the body, update, or head initializers
        // (a head re-declaration of RECV was excluded above; a head init
        // that writes RECV would leave the guard's hoisted length stale —
        // the fast copy probes RECV BEFORE the head init runs, so the scan
        // must cover those initializers too).
        let mut assigned = HashSet::new();
        collect_assigned_stmt(body, &mut assigned);
        if let Some(update) = update {
            collect_assigned_expr(update, &mut assigned);
        }
        if let Some(ForInit::VarDecl { decls, .. }) = init {
            for decl in decls {
                if let Some(init) = &decl.init {
                    collect_assigned_expr(init, &mut assigned);
                }
            }
        }
        if assigned.contains(recv_name) {
            return None;
        }
        // Body + update are length-pure.
        if !stmt_is_hoist_pure(body, *recv_name, length_atom)
            || update.is_some_and(|update| !expr_is_hoist_pure(update, *recv_name, length_atom))
        {
            return None;
        }
        Some(recv_slot)
    }

    /// Emit the hoisted loop (gap-close M6 slice 2): a once-per-loop guard
    /// probes `RECV.length` (the exact typed-array probe — an IntegerIndexed
    /// object with no own `length`); on a hit the length lands in a fresh
    /// hidden frame slot and the SAME for-loop re-compiles with its test
    /// limit read from that slot (the existing fused canonical loop —
    /// `RelLimit::Slot`), on a miss it re-compiles unchanged as the general
    /// per-iteration loop (only one of the two copies ever runs). Both copies
    /// re-emit the head init, so each starts its counter fresh; the body
    /// compiles identically in both (its `RECV.length` reads re-resolve
    /// exactly each iteration).
    fn compile_hoisted_length_for(
        &mut self,
        init: Option<&ForInit>,
        test: Option<&Expr>,
        update: Option<&Expr>,
        body: &Stmt,
        recv_slot: usize,
        loop_span: crux::span::Span,
    ) -> Result<(), JsError> {
        self.emit(Step::ResetCompletion);
        // The guard: pop RECV, push its effective length on a probe hit.
        self.emit(Step::LoadLocal { slot: recv_slot });
        let miss_label = self.new_label();
        let guard_index = self.steps.len();
        self.emit(Step::TypedArrayLengthHoist { target: 0 });
        self.fixups.push(Fixup::TypedArrayLengthHoist {
            index: guard_index,
            label: miss_label,
        });
        // Stash the hoisted length in a fresh hidden slot.
        let hoist_slot = self.alloc_hoist_slot();
        self.emit(Step::InitLocal { slot: hoist_slot });
        // Bind a synthetic (NUL-prefixed — impossible in source) name to the
        // hidden slot so the fast copy's test `K <op> HIDDEN` resolves
        // `RelLimit::Slot` and takes the fused canonical loop.
        let hoist_name = crux::intern_utf8(&format!("\u{0}hoist{hoist_slot}"));
        self.scope
            .as_mut()
            .expect("a hoist requires a certified body")
            .slots
            .insert(hoist_name, hoist_slot);
        let Some(Expr {
            span,
            kind: ExprKind::Binary { op, left, .. },
        }) = test
        else {
            unreachable!("hoistable_length_loop requires a test")
        };
        let fake_test = Expr {
            span: *span,
            kind: ExprKind::Binary {
                op: *op,
                left: left.clone(),
                right: Box::new(Expr {
                    span: *span,
                    kind: ExprKind::Ident(hoist_name),
                }),
            },
        };
        let done_label = self.new_label();
        // Fast copy: the fused canonical loop against the hoisted limit, with
        // the body's `RECV.length` reads lowered to the hidden slot (gap-close
        // M6 slice 3 — the probe hit + body purity make the length
        // loop-invariant). Save/restore so a nested hoisted loop inside this
        // copy re-establishes its own redirect and the outer one resumes.
        let saved = self.hoisted_length;
        self.hoisted_length = Some((recv_slot, hoist_slot));
        self.compile_for(init, Some(&fake_test), update, body, loop_span)?;
        self.hoisted_length = saved;
        self.jump(done_label);
        // Fallback copy: the original per-iteration member test. Suppress the
        // re-hoist (the test is the same eligible shape) — the suppression
        // also covers any nested loops in this copy, which is merely
        // conservative.
        self.place(miss_label);
        let saved = self.hoist_suppressed;
        self.hoist_suppressed = true;
        self.compile_for(init, test, update, body, loop_span)?;
        self.hoist_suppressed = saved;
        self.place(done_label);
        Ok(())
    }

    /// LICM slice: whether the loop qualifies for the general invariant
    /// member-read hoist. Returns the reads to hoist (with whether each value
    /// must also exclude BigInt/Symbol), the VALUE-operand slots the guard
    /// checks, and the invariant RHS expressions to precompute — or `None`.
    fn hoistable_member_loop<'a>(
        &self,
        init: Option<&'a ForInit>,
        test: Option<&'a Expr>,
        update: Option<&'a Expr>,
        body: &'a Stmt,
    ) -> Option<MemberHoistPlan<'a>> {
        if self.scope.is_none() || self.acc_binding.is_some() {
            return None;
        }
        let length_atom = Self::length_atom();
        // A `var` head of identifiers (a lexical head's per-iteration env
        // machinery would need duplicating across the two loop copies).
        let head_names: Vec<crux::AtomId> = match init {
            Some(ForInit::VarDecl {
                kind: VarDeclKind::Var,
                decls,
            }) if decls
                .iter()
                .all(|decl| matches!(&decl.pattern, BindingPattern::Ident(_))) =>
            {
                decls
                    .iter()
                    .filter_map(|decl| match &decl.pattern {
                        BindingPattern::Ident(name) => Some(*name),
                        _ => None,
                    })
                    .collect()
            }
            _ => return None,
        };
        if head_names.is_empty() {
            return None;
        }
        // Every value-producing construct must be user-code-free once the
        // guard has verified the primitive slots and data reads: no calls,
        // object/array/function/regexp literals, computed/optional member
        // access, `in`/`instanceof`/`delete`, or suspension, and every named
        // member READ on a plain-identifier receiver (nothing else can run an
        // accessor).
        let mut scan = MemberHoistScan::default();
        if !stmt_member_hoist_scan(body, &mut scan) {
            return None;
        }
        if let Some(update) = update
            && !expr_member_hoist_scan(update, &mut scan)
        {
            return None;
        }
        if let Some(test) = test
            && !expr_member_hoist_scan(test, &mut scan)
        {
            return None;
        }
        if let Some(ForInit::VarDecl { decls, .. }) = init {
            for decl in decls {
                if let Some(init) = &decl.init
                    && !expr_member_hoist_scan(init, &mut scan)
                {
                    return None;
                }
            }
        }
        // The receivers must be loop-invariant frame slots.
        let mut assigned = HashSet::new();
        collect_assigned_stmt(body, &mut assigned);
        if let Some(update) = update {
            collect_assigned_expr(update, &mut assigned);
        }
        if let Some(ForInit::VarDecl { decls, .. }) = init {
            for decl in decls {
                if let Some(init) = &decl.init {
                    collect_assigned_expr(init, &mut assigned);
                }
            }
        }
        let mut reads: Vec<(usize, crux::AtomId)> = Vec::new();
        for (recv_name, prop) in &scan.reads {
            // `length` stays on the typed-array length hoist (its JIT probe is
            // a different receiver class); a loop reading it is not hoisted
            // here.
            if *prop == length_atom {
                return None;
            }
            if head_names.contains(recv_name) || assigned.contains(recv_name) {
                return None;
            }
            let BindingLoc::Slot(slot) = self.binding(*recv_name) else {
                return None;
            };
            let entry = (slot, *prop);
            if !reads.contains(&entry) {
                reads.push(entry);
            }
        }
        if reads.len() > 8 {
            return None;
        }
        // A lexical declaration in the body could shadow a scanned name (two
        // slots under one name); the guard resolves names at the enclosing
        // scope, so reject rather than risk probing a different binding than
        // the body reads. (`var` is function-scoped — same slot — and nested
        // function/class/catch declarations are already rejected above.)
        if stmt_contains_lexical_decl(body) {
            return None;
        }
        // Every value read resolves either to a frame slot the guard checks or
        // to an invariant global the global guard hoists (a top-level `var` the
        // loop never writes; a call could write it, but the purity scan forbids
        // calls). A `BindingLoc::Env` name is a dynamic resolve — hoistable only
        // when no env-changing step precedes the loop (`!env_changing`, checked
        // as of this point in the body), so the entry-time `globals_unshadowed`
        // is still accurate when the guard runs.
        let mut prim_slots: Vec<usize> = Vec::new();
        let mut globals: Vec<(crux::AtomId, bool)> = Vec::new();
        for name in &scan.value_names {
            let mut hoist = |name: crux::AtomId, env: bool| {
                if !globals.contains(&(name, env)) {
                    globals.push((name, env));
                }
            };
            match self.binding(*name) {
                BindingLoc::Slot(slot) => {
                    if !prim_slots.contains(&slot) {
                        prim_slots.push(slot);
                    }
                }
                BindingLoc::Global if !assigned.contains(name) => hoist(*name, false),
                BindingLoc::Env if !self.env_changing && !assigned.contains(name) => {
                    hoist(*name, true)
                }
                _ => return None,
            }
        }
        if prim_slots.len() > 16 || globals.len() > 8 {
            return None;
        }
        if reads.is_empty() && globals.is_empty() {
            return None;
        }
        // The invariant-RHS hoist: an assignment RHS built only from the
        // hoisted reads and non-BigInt literals, with at least one operator,
        // is computed once in the preheader. The reads that feed it must
        // additionally exclude BigInt/Symbol — the coercions that can throw —
        // because the preheader runs before the loop's test, so a throw must
        // not move across a zero-trip loop.
        let receivers: HashSet<crux::AtomId> = scan.reads.iter().map(|(recv, _)| *recv).collect();
        let hoisted: HashSet<(crux::AtomId, crux::AtomId)> = scan.reads.iter().copied().collect();
        let mut exprs: Vec<&'a Expr> = Vec::new();
        let mut strict_names: Vec<(crux::AtomId, crux::AtomId)> = Vec::new();
        for &value in &scan.assign_values {
            let mut used = Vec::new();
            let mut has_op = false;
            if expr_invariant_rhs(value, &receivers, &hoisted, &mut used, &mut has_op)
                && has_op
                && !used.is_empty()
            {
                exprs.push(value);
                strict_names.extend(used);
            }
        }
        if exprs.len() > 4 {
            return None;
        }
        let reads = reads
            .into_iter()
            .map(|(slot, prop)| {
                let strict = strict_names.iter().any(|(recv, name)| {
                    *name == prop && matches!(self.binding(*recv), BindingLoc::Slot(s) if s == slot)
                });
                (slot, prop, strict)
            })
            .collect();
        Some(MemberHoistPlan {
            reads,
            prim_slots,
            exprs,
            globals,
        })
    }

    /// Emit the hoisted member-read loop: a once-per-loop guard verifies the
    /// primitive operand slots and probes every invariant read; on a hit the
    /// values land in hidden frame slots and the SAME loop re-compiles with
    /// its reads (and any invariant RHS) lowered to those slots, on a miss it
    /// re-compiles unchanged as the general per-iteration loop. When an
    /// invariant RHS was hoisted, a second guard requires its result to be a
    /// Number; a miss there keeps the reads hoisted but drops the RHS (the
    /// read-hoisted copy). Only one copy runs.
    fn compile_hoisted_member_for<'a>(
        &mut self,
        init: Option<&'a ForInit>,
        test: Option<&'a Expr>,
        update: Option<&'a Expr>,
        body: &'a Stmt,
        plan: MemberHoistPlan<'a>,
        span: crux::span::Span,
    ) -> Result<(), JsError> {
        self.emit(Step::ResetCompletion);
        let mut guards: Vec<(usize, crux::AtomId, usize, bool)> = Vec::new();
        for (recv_slot, name, strict) in &plan.reads {
            let hoist_slot = self.alloc_hoist_slot();
            guards.push((*recv_slot, *name, hoist_slot, *strict));
        }
        let mut globals: Vec<(crux::AtomId, usize)> = Vec::new();
        let mut globals_env = false;
        for (name, env) in &plan.globals {
            let hoist_slot = self.alloc_hoist_slot();
            globals.push((*name, hoist_slot));
            globals_env |= *env;
        }
        let general_label = self.new_label();
        if !guards.is_empty() {
            let guard_index = self.steps.len();
            self.emit(Step::HoistMemberGuard {
                reads: guards.clone(),
                prim_slots: plan.prim_slots,
                numbers: false,
                int_slots: Vec::new(),
                target: 0,
            });
            self.fixups.push(Fixup::HoistMemberGuard {
                index: guard_index,
                label: general_label,
            });
        }
        if !globals.is_empty() {
            let guard_index = self.steps.len();
            self.emit(Step::HoistGlobalGuard {
                reads: globals.clone(),
                env: globals_env,
                target: 0,
            });
            self.fixups.push(Fixup::HoistGlobalGuard {
                index: guard_index,
                label: general_label,
            });
        }
        let done_label = self.new_label();
        let readonly_label = self.new_label();
        let saved_suppressed = self.hoist_suppressed;
        let saved_members = self.hoisted_members.take();
        let saved_exprs = self.hoisted_exprs.take();
        let saved_globals = self.hoisted_globals.take();
        let saved_proven = std::mem::take(&mut self.proven_num_slots);
        let saved_proven_int = std::mem::take(&mut self.proven_int_slots);
        // Precompute the invariant RHS expressions into fresh hidden slots. The
        // member and global read redirects are active (their reads load the
        // guard's slots); the expression redirect is not, so they compile
        // normally.
        let mut expr_slots: Vec<usize> = Vec::new();
        let mut expr_map = std::collections::HashMap::new();
        if !plan.exprs.is_empty() {
            self.hoisted_members = Some(guards.clone());
            self.hoisted_globals = Some(globals.clone());
            for expr in &plan.exprs {
                let slot = self.alloc_hoist_slot();
                self.compile_expr(expr)?;
                self.emit(Step::InitLocal { slot });
                expr_map.insert((expr.span.start, expr.span.end), slot);
                expr_slots.push(slot);
            }
        }
        // A second guard requires the raw-f64 reduction's operands (the hoisted
        // RHS results and the hoisted globals) to be Numbers; a miss keeps the
        // reads hoisted but drops the reduction.
        let mut number_slots = expr_slots.clone();
        number_slots.extend(globals.iter().map(|(_, slot)| *slot));
        if !number_slots.is_empty() {
            let number_index = self.steps.len();
            self.emit(Step::HoistMemberGuard {
                reads: Vec::new(),
                prim_slots: number_slots.clone(),
                numbers: true,
                int_slots: Vec::new(),
                target: 0,
            });
            self.fixups.push(Fixup::HoistMemberGuard {
                index: number_index,
                label: readonly_label,
            });
        }
        // A third guard bounds the hoisted READ values to exact int32, which is
        // what the int32 loop-accumulator plan needs to prove the read slot
        // `Int` (a read in ordinary arithmetic, `s = (s + o.step) | 0`). A
        // non-int read (a fractional step, a string) takes the read-hoisted
        // copy: the reads stay hoisted, only the fused RMW is given up.
        let read_slots: Vec<usize> = guards.iter().map(|(_, _, slot, _)| *slot).collect();
        if !read_slots.is_empty() {
            let int_index = self.steps.len();
            self.emit(Step::HoistMemberGuard {
                reads: Vec::new(),
                prim_slots: Vec::new(),
                numbers: false,
                int_slots: read_slots.clone(),
                target: 0,
            });
            self.fixups.push(Fixup::HoistMemberGuard {
                index: int_index,
                label: readonly_label,
            });
        }
        // Fast copy: the reads (and the invariant RHS) lower to the hidden
        // slots, and the Number-proven slots are the num-slot reduction's
        // raw-f64 RHS. `hoist_suppressed` stops this same loop re-hoisting
        // itself (and any nested loop in the copy — merely conservative).
        self.hoist_suppressed = true;
        self.hoisted_members = Some(guards.clone());
        self.hoisted_globals = Some(globals.clone());
        self.hoisted_exprs = if expr_map.is_empty() {
            None
        } else {
            Some(expr_map)
        };
        self.proven_num_slots = number_slots.iter().copied().collect();
        self.proven_int_slots = read_slots.iter().copied().collect();
        self.compile_for(init, test, update, body, span)?;
        self.hoisted_exprs = saved_exprs;
        self.hoisted_members = saved_members.clone();
        self.hoisted_globals = saved_globals.clone();
        self.proven_num_slots = saved_proven;
        self.proven_int_slots = saved_proven_int;
        self.hoist_suppressed = saved_suppressed;
        self.jump(done_label);
        if !expr_slots.is_empty() || !globals.is_empty() || !read_slots.is_empty() {
            // Read-hoisted copy: the RHS was computed but was not a Number, or
            // the hoisted reads were not exact int32, so the reduction / the
            // fused int RMW is dropped (the reads themselves stay hoisted).
            self.place(readonly_label);
            self.hoist_suppressed = true;
            self.hoisted_members = Some(guards.clone());
            self.hoisted_globals = Some(globals);
            self.compile_for(init, test, update, body, span)?;
            self.hoisted_members = saved_members.clone();
            self.hoisted_globals = saved_globals;
            self.hoist_suppressed = saved_suppressed;
            self.jump(done_label);
        }
        // General copy: the original per-iteration reads.
        self.place(general_label);
        self.hoist_suppressed = true;
        self.compile_for(init, test, update, body, span)?;
        self.hoist_suppressed = saved_suppressed;
        self.place(done_label);
        Ok(())
    }

    /// Compile a `for` body. A braced block whose statements never transfer
    /// control out of it compiles without the statement-list wrapper: its
    /// per-iteration `ListBegin`/`ListEnd` would only save/restore the
    /// running completion when a statement list ends empty, and an iteration
    /// body that can end empty (only empty/declaration statements — control
    /// statements normalize their own completion) ends empty from the loop's
    /// empty register on every iteration, so the restore never changes the
    /// result. A body with a `break`/`continue`/`return`/`throw` — or a
    /// `yield`/`await` that can resume with one — skips the `ListEnd` on
    /// that transfer, so its push must stay.
    fn compile_for_body(&mut self, body: &Stmt) -> Result<(), JsError> {
        if let StmtKind::Block(block) = &body.kind
            && !stmt_contains_suspension(body)
            && block.stmts.iter().all(stmt_has_no_outgoing_transfer)
        {
            self.compile_block_contents(block)
        } else {
            self.compile_statement(body)
        }
    }

    /// Emit a `FastLoopHead` loop body, guaranteeing at least one step. An
    /// EMPTY body would otherwise collapse the `body_start` label onto the
    /// head's own step: the head branches to `body_start`, so the backward
    /// edge would target the head's own block and the compiled self-loop
    /// never carries the induction variable's increment back — it spins
    /// forever (the empty-body JIT hang). A forward `Jump` to the continue
    /// label keeps the body a distinct block; it costs the interpreter one
    /// dispatch on a body that does nothing anyway.
    fn compile_fast_loop_body(
        &mut self,
        body: &Stmt,
        continue_label: usize,
    ) -> Result<(), JsError> {
        let before = self.steps.len();
        self.compile_for_body(body)?;
        if self.steps.len() == before {
            self.jump(continue_label);
        }
        Ok(())
    }

    /// Route B: after an acc-path loop is fully emitted, prove that one frame
    /// slot can live in `Vm::loop_num` (f64) for the loop's duration and mark
    /// the loop with it — the RMW op becomes `LeafOp::BinStoreNum`, and both
    /// engines read/write `Vm::loop_num` instead of the frame. The proof is a
    /// step-stream scan (the same conditions the JIT's slice-B planner used,
    /// now done once at compile time so `--jitless` benefits too). A slot is
    /// specialized only when the loop body is exactly one register run with a
    /// single arithmetic `BinStoreReg` RMW and no other reference to the slot,
    /// the RMW's accumulator is a proven Number, and the slot is a proven
    /// Number at loop entry from the straight-line prefix (`Push(Number)` +
    /// store, no backward/escaping jump).
    /// Whether `[body_start, head)` is one `RunRegBody` followed only by steps
    /// that emit nothing (a `DebugCheck`). That is the shape the loop planners
    /// below specialize on, and a debug point must not change the verdict: it
    /// marks the iteration boundary, and letting it drop the int32/number/builder
    /// lane would make attaching a session silently change the bytecode's shape
    /// as well as its points.
    fn body_is_sole_run(&self, body_start: usize, head: usize) -> bool {
        head > body_start
            && matches!(self.steps.get(body_start), Some(Step::RunRegBody { .. }))
            && self.steps[body_start + 1..head]
                .iter()
                .all(|step| matches!(step, Step::DebugCheck { .. }))
    }

    fn plan_loop_num(&mut self, bind: usize, body_start: usize, head: usize, store: usize) {
        if !self.body_is_sole_run(body_start, head) {
            return;
        }
        let (rmw_index, slot) = {
            let Step::RunRegBody { ops } = &self.steps[body_start] else {
                return;
            };
            // Exactly one arithmetic slot RMW, and no other op touching that
            // slot (the frame slot is stale while the loop runs).
            let mut candidate: Option<(usize, usize)> = None;
            for (op_index, op) in ops.iter().enumerate() {
                if let LeafOp::BinStoreReg { op, slot } = op
                    && is_inline_arith(*op)
                {
                    if candidate.is_some() {
                        return;
                    }
                    candidate = Some((op_index, *slot));
                }
            }
            let Some((rmw_index, slot)) = candidate else {
                return;
            };
            if ops
                .iter()
                .enumerate()
                .any(|(op_index, op)| op_index != rmw_index && leaf_op_touches_slot(op, slot))
            {
                return;
            }
            if !run_acc_is_number(ops, rmw_index, &self.proven_num_slots) {
                return;
            }
            (rmw_index, slot)
        };
        // Entry proof: the slot's last write before the loop is a straight-line
        // `Push(Number(_))` + store, and the prefix cannot skip or re-enter it.
        // A guard-proven Number slot (a hoisted invariant RHS) needs no proof —
        // the guard verified it at the loop's entry.
        if !self.proven_num_slots.contains(&slot) {
            let Some(write) = (0..bind)
                .rev()
                .find(|&i| step_writes_slot(&self.steps[i], slot))
            else {
                return;
            };
            if write == 0
                || !matches!(&self.steps[write - 1], Step::Push(value) if value.is_number())
                || !matches!(
                    &self.steps[write],
                    Step::InitLocal { slot: s }
                        | Step::StoreLocal { slot: s }
                        | Step::FusedStoreLocal { slot: s } if *s == slot
                )
            {
                return;
            }
        }
        if !prefix_is_straight_line(&self.steps[..bind]) {
            return;
        }
        // Commit: mark the loop and rewrite the RMW op. When the run is exactly
        // a recognized RHS chain followed by the RMW, collapse the chain into
        // the one op (the interpreter's per-op dispatch dominates its
        // per-iteration cost); otherwise the RHS stays in the accumulator.
        if let Step::FastLoopBind { num, .. } = &mut self.steps[bind] {
            *num = Some(slot);
        } else {
            return;
        }
        if let Step::FastLoopStore { num, .. } = &mut self.steps[store] {
            *num = Some(slot);
        } else {
            return;
        }
        let Step::RunRegBody { ops } = &mut self.steps[body_start] else {
            return;
        };
        let LeafOp::BinStoreReg { op, .. } = ops[rmw_index] else {
            return;
        };
        let rhs = if rmw_index + 1 == ops.len() {
            rhs_recipe(&ops[..rmw_index], &self.proven_num_slots).unwrap_or(NumRhs::Acc)
        } else {
            NumRhs::Acc
        };
        if matches!(rhs, NumRhs::Acc) {
            ops[rmw_index] = LeafOp::BinStoreNum { op, slot, rhs };
        } else {
            *ops = vec![LeafOp::BinStoreNum { op, slot, rhs }].into_boxed_slice();
        }
    }

    /// Route B (int32): recognize `slot = (slot <arith> rhs) | 0` (or
    /// `& mask`) and run it as wrapping i32 in the shared `Vm::loop_num`
    /// register. The plan proves the rhs and the seed are int32, so the
    /// wrapping op is exactly `ToInt32(slot <arith> rhs)` and the trailing
    /// truncation is a no-op — no per-iteration guard. A1 covers an int32
    /// immediate and a bounded counter; A2 covers any leading straight-line
    /// prefix whose accumulator the provenance pass proves `Int` (e.g.
    /// `(i & 255)`), keeping that prefix and folding only the RMW tail. A rhs
    /// the pass cannot prove stays on the step path.
    fn plan_loop_int(&mut self, bind: usize, body_start: usize, head: usize, store: usize) {
        if !self.body_is_sole_run(body_start, head) {
            return;
        }
        let counter = if self.counter_is_int32(head, bind) {
            RegInt::Int
        } else {
            RegInt::Unknown
        };
        let Some((prefix_len, slot, op, rhs, mask)) = (match &self.steps[body_start] {
            Step::RunRegBody { ops } => int_rmw_shape(ops, counter)
                .or_else(|| int_rmw_prefix_shape(ops, counter, &self.proven_int_slots)),
            _ => None,
        }) else {
            return;
        };
        if !self.slot_seed_is_int32(slot, bind) {
            return;
        }
        if let Step::FastLoopBind { num, .. } = &mut self.steps[bind] {
            *num = Some(slot);
        } else {
            return;
        }
        if let Step::FastLoopStore { num, .. } = &mut self.steps[store] {
            *num = Some(slot);
        } else {
            return;
        }
        let Step::RunRegBody { ops } = &mut self.steps[body_start] else {
            return;
        };
        // `prefix_len == 0` for A1 (the RMW collapses to one op); A2 keeps the
        // prefix that computed the right operand.
        let mut rebuilt: Vec<LeafOp> = ops[..prefix_len].to_vec();
        rebuilt.push(LeafOp::BinStoreInt {
            op,
            slot,
            rhs,
            mask,
        });
        *ops = rebuilt.into_boxed_slice();
    }

    /// Fold a proven-integral `% <const>` in the loop's register body into
    /// [`LeafOp::BinRemConst`], so the JIT can drop the `%` lowering's
    /// per-operand integrality guards. The right operand must be a nonzero i32
    /// constant and the accumulator must be `Integer` at that point (the
    /// register provenance pass, with the loop's counter proof); anything else
    /// stays a plain `BinImm`/`BinConst` and pays the guards.
    fn plan_loop_rem(&mut self, body_start: usize, head: usize, bind: usize) {
        let counter = if self.counter_is_int32(head, bind) {
            RegInt::Int
        } else {
            RegInt::Unknown
        };
        let Step::RunRegBody { ops } = &mut self.steps[body_start] else {
            return;
        };
        let mut pass = IntProvenance::new(counter).seeded(&self.proven_int_slots);
        for op in ops.iter_mut() {
            let divisor = match op {
                LeafOp::BinImm {
                    op: BinaryOp::Rem,
                    imm,
                } => int32_of(*imm),
                LeafOp::BinConst {
                    op: BinaryOp::Rem,
                    value,
                } => value.as_number().and_then(int32_of),
                _ => None,
            };
            if let Some(divisor) = divisor
                && divisor != 0
                && pass.acc >= RegInt::Integer
            {
                *op = LeafOp::BinRemConst { divisor };
            }
            pass.step(op);
        }
    }

    /// Whether the loop's counter provably stays in int32: an ascending loop to
    /// an int32-immediate limit from an int32-word seed.
    fn counter_is_int32(&self, head: usize, bind: usize) -> bool {
        let Step::FastLoopHead { op, limit, inc, .. } = &self.steps[head] else {
            return false;
        };
        if !matches!(inc, syntax::ast::UpdateOp::Increment) {
            return false;
        }
        if !matches!(op, BinaryOp::LessThan | BinaryOp::LessEqual) {
            return false;
        }
        let RelLimit::Imm(n) = limit else {
            return false;
        };
        if int32_of(*n).is_none() || *n < 0.0 {
            return false;
        }
        match &self.steps[bind] {
            Step::FastLoopBind {
                var: FastLoopVar::Slot(slot),
                ..
            } => self.slot_seed_is_int32(*slot, bind),
            _ => false,
        }
    }

    /// Prove that an acc-path loop's body is a plain string append
    /// (`s += <pure operand>`) and mark the loop with a `Vm` string builder: the
    /// `BuilderBind`/`BuilderStore` placeholders gain the accumulator slot, and
    /// the body's sole `BinStoreReg { Add, slot }` becomes
    /// `LeafOp::BuilderAppend`. Runs AFTER `plan_loop_num`, so a loop already
    /// specialized to a Number slot (whose op is now `BinStoreNum`) is skipped.
    ///
    /// Safety: the body must be exactly `[<pure load>, BinStoreReg]` — no
    /// getters/calls/coercions can run, so generic code inside the loop can
    /// never observe `s` mid-build. The runtime handles non-string seeds and
    /// non-string operands by falling back to the exact generic `+`.
    fn plan_builder(&mut self, bb: usize, body_start: usize, head: usize, fbind: usize, bs: usize) {
        if !self.body_is_sole_run(body_start, head) {
            return;
        }
        let counter = match &self.steps[fbind] {
            Step::FastLoopBind {
                var: FastLoopVar::Slot(slot),
                ..
            } => *slot,
            _ => return,
        };
        // Find the single append (`[<pure load>, BinStoreReg { Add, slot }]`)
        // and every read of the accumulator slot. The builder is safe only when
        // the append is the sole WRITE to the slot and the only other reads are
        // `slot.length` (which becomes `BuilderLength`): then nothing in the
        // loop observes `s` as a full string mid-build, so the frame slot can
        // stay at its seed until `BuilderStore` materializes it on exit.
        let (slot, append_idx, length_idxs) = {
            let Step::RunRegBody { ops } = &self.steps[body_start] else {
                return;
            };
            let mut found = None;
            for i in 1..ops.len() {
                if let LeafOp::BinStoreReg {
                    op: BinaryOp::Add,
                    slot,
                } = ops[i]
                    && is_pure_load(&ops[i - 1])
                    && !leaf_op_touches_slot(&ops[i - 1], slot)
                {
                    if found.is_some() {
                        return;
                    }
                    found = Some((i, slot));
                }
            }
            let Some((append_idx, slot)) = found else {
                return;
            };
            let mut length_idxs = Vec::new();
            for (j, op) in ops.iter().enumerate() {
                if j == append_idx || !leaf_op_touches_slot(op, slot) {
                    continue;
                }
                if let LeafOp::GetMemberNameLocal {
                    object_slot, name, ..
                } = op
                    && *object_slot == slot
                    && *name == crux::string::length_atom()
                {
                    length_idxs.push(j);
                    continue;
                }
                // Any other read or write of `s` observes it as a value, which
                // the unmaterialized builder cannot serve — decline.
                return;
            }
            // The pre-generalization plan admitted exactly `<load>, BinStoreReg`.
            // The seam keeps that shape as the control for A/B.
            if !builder_length_enabled() && (ops.len() != 2 || !length_idxs.is_empty()) {
                return;
            }
            (slot, append_idx, length_idxs)
        };
        // The counter's own slot is written back by `FastLoopStore` at the
        // exit, so a builder on it would be clobbered — never plan `s == i`.
        if slot == counter {
            return;
        }
        // Skip a loop whose accumulator is provably a Number at entry: a
        // numeric RMW keeps the fused `BinStoreReg`/`BinStoreNum` path, and
        // the builder would only deactivate at runtime anyway.
        if self.proven_num_slots.contains(&slot) || self.slot_seed_is_number(slot, fbind) {
            return;
        }
        if let Step::BuilderBind { slot: s } = &mut self.steps[bb] {
            *s = Some(slot);
        } else {
            return;
        }
        if let Step::BuilderStore { slot: s } = &mut self.steps[bs] {
            *s = Some(slot);
        } else {
            return;
        }
        let Step::RunRegBody { ops } = &mut self.steps[body_start] else {
            return;
        };
        ops[append_idx] = LeafOp::BuilderAppend { slot };
        for j in length_idxs {
            ops[j] = LeafOp::BuilderLength { slot };
        }
    }

    /// Whether `slot`'s last write before `before` is a straight-line store
    /// of an int32-valued Number literal.
    fn slot_seed_is_int32(&self, slot: usize, before: usize) -> bool {
        let Some(write) = (0..before)
            .rev()
            .find(|&i| step_writes_slot(&self.steps[i], slot))
        else {
            return false;
        };
        write > 0
            && matches!(&self.steps[write - 1], Step::Push(value) if int32_of_value(*value).is_some())
            && matches!(
                &self.steps[write],
                Step::InitLocal { slot: s }
                    | Step::StoreLocal { slot: s }
                    | Step::FusedStoreLocal { slot: s } if *s == slot
            )
    }

    /// Whether `slot`'s last write before `before` is a straight-line store
    /// of a Number literal (the entry proof `plan_loop_num` uses).
    fn slot_seed_is_number(&self, slot: usize, before: usize) -> bool {
        let Some(write) = (0..before)
            .rev()
            .find(|&i| step_writes_slot(&self.steps[i], slot))
        else {
            return false;
        };
        write > 0
            && matches!(&self.steps[write - 1], Step::Push(value) if value.is_number())
            && matches!(
                &self.steps[write],
                Step::InitLocal { slot: s }
                    | Step::StoreLocal { slot: s }
                    | Step::FusedStoreLocal { slot: s } if *s == slot
            )
    }

    fn compile_for(
        &mut self,
        init: Option<&ForInit>,
        test: Option<&Expr>,
        update: Option<&Expr>,
        body: &Stmt,
        span: crux::span::Span,
    ) -> Result<(), JsError> {
        // A `for` head declaration that shadows a live binding lives in its
        // own scratch slot for the whole statement — head exprs and body
        // included (the scan's shadow frame for the loop).
        let head_overrides = match init {
            Some(ForInit::VarDecl { kind, decls }) if *kind != VarDeclKind::Var => {
                let mut overrides = Vec::new();
                if let Some(scope) = self.scope.as_ref() {
                    Self::shadow_overrides_of(scope, decls, &mut overrides);
                }
                overrides
            }
            _ => Vec::new(),
        };
        self.in_shadow_scope(head_overrides, |this| {
            this.compile_for_head(init, test, update, body, span)
        })
    }

    fn compile_for_head(
        &mut self,
        init: Option<&ForInit>,
        test: Option<&Expr>,
        update: Option<&Expr>,
        body: &Stmt,
        span: crux::span::Span,
    ) -> Result<(), JsError> {
        // Gap-close M6 slice 2: hoist a certified loop's typed-array
        // `length` test limit. The hoist needs its own emission (a guard +
        // two loop copies), so the eligible shape returns before the normal
        // path. `hoist_suppressed` stops the fallback loop's own re-hoist
        // (its test is the original member shape).
        if !self.hoist_suppressed {
            if let Some(recv_slot) = self.hoistable_length_loop(init, test, update, body) {
                return self.compile_hoisted_length_for(init, test, update, body, recv_slot, span);
            }
            if let Some(plan) = self.hoistable_member_loop(init, test, update, body) {
                return self.compile_hoisted_member_for(init, test, update, body, plan, span);
            }
        }
        self.emit(Step::ResetCompletion);
        let mut has_loop_env = false;
        let mut per_iteration: Vec<JsString> = Vec::new();
        // The certified per-iteration path emits `EnterPerIteration` for the
        // first env (the env path emits `PerIteration` after `EnterLoopEnv`).
        let mut per_iteration_entered = false;
        match init {
            None => {}
            Some(ForInit::Expr(expr)) => {
                self.compile_expr(expr)?;
                self.emit(Step::Pop);
            }
            Some(ForInit::VarDecl { kind, decls }) => {
                if *kind == VarDeclKind::Var {
                    for decl in decls {
                        if let Some(init) = &decl.init {
                            // Cut 3/5 fast path: a `var` head binding is a
                            // fast binding (hoisted, undefined — or a global
                            // property instantiation created), so the
                            // initializer writes it directly — `Destructure`
                            // would walk the env for a binding the fast path
                            // never created. The resolve-before-init rule is
                            // only observable via a `with` scope (excluded
                            // from the fast path).
                            if let BindingPattern::Ident(name) = &decl.pattern {
                                match self.binding(*name) {
                                    BindingLoc::Slot(slot) => {
                                        self.compile_expr(init)?;
                                        self.emit(Step::InitLocal { slot });
                                        continue;
                                    }
                                    BindingLoc::Context(0, index) => {
                                        self.compile_expr(init)?;
                                        self.emit(Step::InitContextSlot { index });
                                        continue;
                                    }
                                    BindingLoc::Global => {
                                        self.compile_expr(init)?;
                                        self.emit(Step::StoreGlobal { name: *name });
                                        continue;
                                    }
                                    // A for-head over an active accumulator
                                    // counter is rejected by the loop-body
                                    // scan.
                                    BindingLoc::Acc => {
                                        unreachable!("a nested for-head cannot rebind its counter")
                                    }
                                    // A `var` head's name is bound in this
                                    // body, never an enclosing body's capture.
                                    BindingLoc::Context(_, _)
                                    | BindingLoc::CapturedIteration(_, _) => {
                                        unreachable!("a for-head cannot bind an outer context")
                                    }
                                    BindingLoc::Env => {}
                                }
                            }
                            self.compile_expr(init)?;
                            if self.scope.is_some() {
                                // Cut 59: a certified body's var-pattern head
                                // compiles the primitive steps with flat
                                // slot/context binds (the wholesale
                                // `Destructure` binds through the env).
                                self.compile_destructure_binding(&decl.pattern, false)?;
                            } else {
                                self.emit(Step::Destructure {
                                    pattern: decl.pattern.clone(),
                                });
                                // The head initializer's value is discarded
                                // (`Destructure` re-pushed it) — without the
                                // pop an env-path `for` head leaves a handle
                                // on the stack for the loop's duration.
                                self.emit(Step::Pop);
                            }
                        }
                    }
                } else if *kind == VarDeclKind::Using || *kind == VarDeclKind::AwaitUsing {
                    // A `using` head needs the loop environment for the
                    // disposal machinery (the certification rejects
                    // `using`, so its bindings are never slots).
                    self.emit(Step::EnterLoopEnv {
                        kind: *kind,
                        decls: decls.clone(),
                    });
                    self.scope_count += 1;
                    has_loop_env = true;
                } else {
                    // A lexical head whose bindings are certified frame
                    // slots (no closures — the per-iteration freshness is
                    // unobservable) initializes the slots directly, skipping
                    // the per-iteration environment machinery. A head
                    // binding a body closure captures runs through
                    // per-iteration envs (fresh copies the closures
                    // observe); anything else keeps the env path below.
                    let all_slots = decls.iter().all(|decl| {
                        matches!(
                            &decl.pattern,
                            BindingPattern::Ident(name)
                                if matches!(self.binding(*name), BindingLoc::Slot(_))
                        )
                    });
                    let has_context = decls.iter().any(|decl| {
                        matches!(
                            &decl.pattern,
                            BindingPattern::Ident(name)
                                if matches!(self.binding(*name), BindingLoc::Context(0, _))
                        )
                    });
                    if all_slots {
                        for decl in decls {
                            if let Some(init) = &decl.init {
                                self.compile_expr(init)?;
                            } else {
                                // `for (let i; ...)`: the binding initializes
                                // to *undefined* (spec 14.2.1 step 4).
                                self.emit(Step::Push(Value::Undefined));
                            }
                            let BindingPattern::Ident(name) = decl.pattern else {
                                unreachable!("all_slots checked the pattern")
                            };
                            let BindingLoc::Slot(slot) = self.binding(name) else {
                                unreachable!("all_slots checked the binding")
                            };
                            self.emit(Step::InitLocal { slot });
                        }
                    } else if has_context {
                        // Cut 3 continuation (per-iteration loop heads): a
                        // closure in the body captures the head binding, so
                        // each iteration needs a fresh env holding it. The
                        // head inits write the capture-context slots the
                        // first per-iteration env copies from; the body's
                        // own reads/writes of the captured head go through
                        // the per-iteration env (the non-captured heads in
                        // the same head list stay frame slots — their
                        // freshness is unobservable).
                        let mut heads: Vec<crux::AtomId> = Vec::new();
                        for decl in decls {
                            if let Some(init) = &decl.init {
                                self.compile_expr(init)?;
                            } else {
                                self.emit(Step::Push(Value::Undefined));
                            }
                            let BindingPattern::Ident(name) = decl.pattern else {
                                unreachable!("the certified scan only allows ident heads")
                            };
                            match self.binding(name) {
                                BindingLoc::Slot(slot) => {
                                    self.emit(Step::InitLocal { slot });
                                }
                                BindingLoc::Context(0, index) => {
                                    self.emit(Step::InitContextSlot { index });
                                    heads.push(name);
                                }
                                _ => unreachable!(
                                    "a certified lexical head binds a slot or the capture context"
                                ),
                            }
                        }
                        per_iteration_entered = true;
                        let names: Vec<JsString> =
                            heads.iter().map(|id| crux::lookup(*id)).collect();
                        self.scope_count += 1;
                        has_loop_env = true;
                        self.per_iteration_heads.push(heads);
                        per_iteration.extend(names);
                    } else if self.scope.is_some() {
                        // Cut 59: a certified LEXICAL pattern head (the scan
                        // rejects one whose names a body closure captures —
                        // per-iteration freshness covers only ident heads)
                        // compiles the primitive steps with flat binds; the
                        // per-iteration envs are unobservable without
                        // closures.
                        for decl in decls {
                            if let Some(init) = &decl.init {
                                self.compile_expr(init)?;
                            } else {
                                self.emit(Step::Push(Value::Undefined));
                            }
                            self.compile_destructure_binding(&decl.pattern, true)?;
                        }
                    } else {
                        self.emit(Step::EnterLoopEnv {
                            kind: *kind,
                            decls: decls.clone(),
                        });
                        self.scope_count += 1;
                        has_loop_env = true;
                        for decl in decls {
                            // `const` heads share one binding — the update
                            // would otherwise mutate a per-iteration copy
                            // instead of throwing on the immutable binding
                            // (spec 14.7.4.2, mirroring the tree-walker).
                            if *kind == VarDeclKind::Const {
                                continue;
                            }
                            let mut names = Vec::new();
                            crate::script::bound_names(&decl.pattern, &mut names);
                            per_iteration.extend(names);
                        }
                    }
                }
            }
        }
        if per_iteration_entered {
            self.emit(Step::EnterPerIteration {
                names: per_iteration.clone(),
            });
        } else if !per_iteration.is_empty() {
            self.emit(Step::PerIteration {
                names: per_iteration.clone(),
            });
        }
        let test_label = self.new_label();
        let continue_label = self.new_label();
        let end_label = self.new_label();
        let break_count = self.scope_count;
        let continue_count = self.scope_count;
        self.scope_stack.push(Scope::Loop {
            break_target: end_label,
            break_count,
            continue_target: continue_label,
            continue_count,
        });
        self.resolve_labeled_continue(continue_label, continue_count);
        self.place(test_label);
        match test {
            Some(test) => {
                // The fused canonical loop: `for (var i = INIT; i <op>
                // LIMIT; i++)` with a simple body — one dispatch per
                // iteration (test + nested body + increment). Lexical heads
                // stay on the regular path (per-iteration freshness).
                let fast_head = match init {
                    None => true,
                    Some(ForInit::Expr(_)) => true,
                    Some(ForInit::VarDecl { kind, .. }) => *kind == VarDeclKind::Var,
                };
                if fast_head
                    && let Some(FastLoopShape {
                        var,
                        loc,
                        name,
                        op,
                        limit,
                        inc,
                    }) = self.compile_fast_loop(test, update)?
                {
                    // Cut 17: when the counter is a frame slot (never a
                    // global — the stale-global window would be observable
                    // through calls/`globalThis` in non-slotified scripts)
                    // and can live in the VM accumulator for the loop's
                    // duration (no enclosing accumulator loop, and the body
                    // only reads it or assigns/updates it in statement
                    // position), the head works on the accumulator — no
                    // frame round-trip per iteration.
                    if matches!(var, FastLoopVar::Slot(_))
                        && self.acc_binding.is_none()
                        // Cut 35 slice 22: the acc-path counter lives in an
                        // f64 field, so the init must be a Number (the slot
                        // path handles non-Number counters).
                        && for_init_counter_number(init, name)
                        && self.acc_body_safe(body, name)
                        // The acc path syncs the counter to the binding only
                        // at the loop's end step, so a body that can
                        // transfer to a label outside the loop (a labeled
                        // break/continue to an enclosing label — past that
                        // step) must stay on the slot path, whose head
                        // writes the binding every iteration.
                        && acc_body_label_transfers_inside(body)
                    {
                        // The counter prologue loads the binding (just
                        // written by the loop init) into the accumulator
                        // before the initial test, so a zero-iteration loop
                        // still stores the init value back.
                        let builder_bind_index = self.steps.len();
                        self.emit(Step::BuilderBind { slot: None });
                        let bind_index = self.steps.len();
                        self.emit(Step::FastLoopBind { var, num: None });
                        self.emit_fused_rel_test(op, loc, name, limit, end_label);
                        let body_start = self.new_label();
                        self.place(body_start);
                        let body_start_index = self.steps.len();
                        let saved = self.acc_binding.replace(name);
                        let body_steps = self.steps.len();
                        let body_fixups = self.fixups.len();
                        self.compile_fast_loop_body(body, continue_label)?;
                        // Cut 35 slice 9: a body that lowers to register ops
                        // runs on the register executor in one dispatch
                        // (`RunRegBody` saves/restores the accumulator
                        // counter). `lower_leaf_ops_segmented` splits the
                        // body into maximal straight-line runs, so a
                        // control-flow statement (an `if`, a break) keeps
                        // the surrounding statements on the register path.
                        if self.scope.is_some() {
                            let runs = {
                                let (steps, scope) = (&self.steps, &mut self.scope);
                                lower_leaf_ops_segmented(
                                    &steps[body_steps..],
                                    scope.as_mut().expect("checked above"),
                                )
                            };
                            self.apply_register_runs(body_steps, body_fixups, runs);
                        }
                        self.acc_binding = saved;
                        self.place(continue_label);
                        self.emit_debug_point(span);
                        let index = self.steps.len();
                        self.emit(Step::FastLoopHead {
                            var: FastLoopVar::Counter,
                            op,
                            limit,
                            inc,
                            body_start,
                            after: end_label,
                        });
                        self.fixups
                            .push(Fixup::FastLoopHead(index, body_start, end_label));
                        // The store sits on the `end_label` path, so a
                        // `break` writes the counter back too (a `continue`
                        // skips it via the head's back-jump).
                        self.place(end_label);
                        let store_index = self.steps.len();
                        self.emit(Step::FastLoopStore { var, num: None });
                        self.emit(Step::NormalizeCompletion);
                        let builder_store_index = self.steps.len();
                        self.emit(Step::BuilderStore { slot: None });
                        self.plan_loop_num(bind_index, body_start_index, index, store_index);
                        self.plan_loop_int(bind_index, body_start_index, index, store_index);
                        self.plan_loop_rem(body_start_index, index, bind_index);
                        self.plan_builder(
                            builder_bind_index,
                            body_start_index,
                            index,
                            bind_index,
                            builder_store_index,
                        );
                        self.scope_stack.pop();
                        return Ok(());
                    }
                    // The fused canonical loop: the initial test (the
                    // existing fused step), the inline body, then the
                    // per-iteration head — increment, re-test, and the
                    // back-jump in one dispatch. The continue target is the
                    // head (a `continue` skips to the increment).
                    self.emit_fused_rel_test(op, loc, name, limit, end_label);
                    let body_start = self.new_label();
                    self.place(body_start);
                    self.compile_fast_loop_body(body, continue_label)?;
                    self.place(continue_label);
                    self.emit_debug_point(span);
                    let index = self.steps.len();
                    self.emit(Step::FastLoopHead {
                        var,
                        op,
                        limit,
                        inc,
                        body_start,
                        after: end_label,
                    });
                    self.fixups
                        .push(Fixup::FastLoopHead(index, body_start, end_label));
                    self.place(end_label);
                    self.emit(Step::NormalizeCompletion);
                    self.scope_stack.pop();
                    return Ok(());
                }
                if let Some((op, loc, name, imm)) = self.fused_rel_test(test) {
                    // Cut 4/5: the loop test `binding <op> imm` fuses with
                    // the false-jump (LoadLocal/LoadGlobal + BinaryImm +
                    // JumpIfFalse).
                    self.emit_fused_rel_test(op, loc, name, imm, end_label);
                } else {
                    self.compile_expr(test)?;
                    self.jump_if_false(end_label);
                }
            }
            None => {
                // A test-less head (`for (;;)` / `for (init;; update)`) is an
                // unconditional loop: emit no test. A dummy `Push(true)` here
                // is never consumed (the back-jump re-enters it, and no
                // `jump_if_false` pops it), so it leaked one stack slot PER
                // ITERATION — the interpreter merely grew its heap stack,
                // but the JIT writes into a fixed working buffer sized from
                // the static step depth, so a long loop ran past `buf_end`
                // and segfaulted (~64 iterations).
            }
        }
        self.compile_for_body(body)?;
        self.place(continue_label);
        if !per_iteration.is_empty() {
            self.emit(Step::PerIteration {
                names: per_iteration.clone(),
            });
        }
        if let Some(update) = update {
            if let Some((loc, name, op)) = self.fused_update(update) {
                // Cut 4/5: the update's value is discarded by the loop
                // protocol, so a bare `i++`/`i--` on a fast binding fuses to
                // one step (no result push to pop). `i += 1` stays on the
                // general path (`+=` concatenates strings, `++` does not).
                let step = match (loc, op) {
                    (BindingLoc::Slot(slot), UpdateOp::Increment) => Step::Inc { slot },
                    (BindingLoc::Slot(slot), UpdateOp::Decrement) => Step::Dec { slot },
                    (BindingLoc::Global, UpdateOp::Increment) => Step::IncGlobal { name },
                    (BindingLoc::Global, UpdateOp::Decrement) => Step::DecGlobal { name },
                    (BindingLoc::Acc, _) => {
                        unreachable!("fused_update on the accumulator (the scan rejects it)")
                    }
                    (BindingLoc::Context(_, _) | BindingLoc::CapturedIteration(_, _), _) => {
                        unreachable!("fused_update on a captured binding (the scan rejects it)")
                    }
                    (BindingLoc::Env, _) => unreachable!("fused_update on the environment path"),
                };
                self.emit(step);
            } else if let Some((slot, op, rhs)) = self.fused_compound_update(update) {
                self.emit(Step::FusedCompoundLocal { slot, op, rhs });
            } else {
                self.compile_expr(update)?;
                self.emit(Step::Pop);
            }
        }
        self.emit_debug_point(span);
        self.jump(test_label);
        if per_iteration_entered {
            // The loop body compiled with the captured-head names resolving
            // to per-iteration env steps; the machinery is closed now.
            self.per_iteration_heads.pop();
        }
        self.place(end_label);
        self.emit(Step::NormalizeCompletion);
        self.scope_stack.pop();
        if has_loop_env {
            self.scope_count -= 1;
            self.emit(Step::LeaveBlock);
        }
        Ok(())
    }

    /// The certified for-of/for-in head bind: the element/key (already on
    /// the stack) writes its binding directly. A `var` head writes the
    /// slot/global/context binding; an uncaptured lexical head re-inits its
    /// flat slot each iteration (the write is the initialization, so no TDZ
    /// check); a captured lexical head writes the current per-iteration env
    /// (a fresh copy the body's closures observe).
    fn emit_certified_for_bind(&mut self, name: crux::AtomId, kind: VarDeclKind) {
        let lexical = kind != VarDeclKind::Var;
        match self.binding(name) {
            BindingLoc::Slot(slot) => self.emit(Step::ForOfBindLocal { slot }),
            BindingLoc::Global => self.emit(Step::ForOfBindGlobal { name }),
            BindingLoc::Context(0, _) if lexical => {
                let (depth, index) = match self.per_iteration(name) {
                    Some(loc) => loc,
                    None => unreachable!("a captured lexical for-of/in head is registered"),
                };
                self.emit(Step::StorePerIteration { depth, index });
            }
            BindingLoc::Context(0, index) => self.emit(Step::InitContextSlot { index }),
            _ => unreachable!(
                "a certified for-of/in head binds a slot, global, or the capture context"
            ),
        }
    }

    /// The shared certified for-of/for-in loop shape (the scan guarantees
    /// an Ident VarDecl head): the element/key binds directly to the head's
    /// slot/context/global — no TDZ environment (the head's slot/context
    /// marker reproduces the RHS TDZ), and no per-iteration environments
    /// unless a body closure captures the head (then each iteration's
    /// binding is a fresh copy the closures observe, mirroring the
    /// certified `For`).
    ///
    /// `per_iteration` names are the captured lexical head names (empty for
    /// var/uncaptured heads); the caller emits the iteration-protocol step
    /// that pushes each element/key.
    fn compile_certified_for_loop(
        &mut self,
        left: &ForBinding,
        body: &Stmt,
        emit_next: Step,
        protocol_entered: bool,
        cursor: (usize, usize),
        span: crux::span::Span,
    ) -> Result<(usize, usize), JsError> {
        let ForBinding::VarDecl { kind, pattern, .. } = left else {
            unreachable!("the certified scan only allows Ident VarDecl for-of/in heads")
        };
        let BindingPattern::Ident(name) = pattern else {
            unreachable!("the certified scan only allows Ident for-of/in heads")
        };
        let lexical = *kind != VarDeclKind::Var;
        let captured = matches!(self.binding(*name), BindingLoc::Context(0, _));
        let mut per_iteration: Vec<JsString> = Vec::new();
        if lexical && captured {
            // The capture-context slot is TDZ'd at entry and EnterPerIteration
            // copies it, so pre-init it with undefined — the only TDZ window
            // (the RHS) already ran, and the first bind overwrites it.
            let BindingLoc::Context(0, index) = self.binding(*name) else {
                unreachable!("a captured lexical head is in the capture context")
            };
            self.emit(Step::Push(Value::Undefined));
            self.emit(Step::InitContextSlot { index });
            self.scope_count += 1;
            self.per_iteration_heads.push(vec![*name]);
            per_iteration.push(crux::lookup(*name));
            self.emit(Step::EnterPerIteration {
                names: per_iteration.clone(),
            });
        }
        let top_label = self.new_label();
        let end_label = self.new_label();
        let continue_label = self.new_label();
        let done_label = self.new_label();
        let scope = self.scope_count;
        self.scope_stack.push(Scope::Iteration {
            open: scope,
            closed: scope,
            continue_target: continue_label,
            break_target: end_label,
        });
        self.resolve_labeled_continue(continue_label, scope);
        self.place(top_label);
        let step_index = self.steps.len();
        // Cut 21: a for-of head bound to a frame slot fuses the protocol
        // step and the bind — the element writes the slot directly, one less
        // dispatch and no value-stack round-trip per element (the dense-array
        // bench inner-loop hot path).
        let fused_slot = match &emit_next {
            Step::ForOfNext { .. } => match self.binding(*name) {
                BindingLoc::Slot(slot) => Some(slot),
                _ => None,
            },
            _ => None,
        };
        if let Some(slot) = fused_slot {
            self.emit(Step::ForOfNextBindLocal {
                slot,
                done: 0,
                back: 0,
                cursor,
            });
            self.fixups
                .push(Fixup::ForOfNextBindLocal(step_index, done_label));
        } else {
            self.emit(emit_next.clone());
            match &emit_next {
                Step::ForInNext { .. } => {
                    self.fixups.push(Fixup::ForInNext(step_index, done_label))
                }
                Step::ForOfNext { .. } => {
                    self.fixups.push(Fixup::ForOfNext(step_index, done_label))
                }
                _ => unreachable!("the certified loop protocol step is ForInNext or ForOfNext"),
            }
            self.emit_certified_for_bind(*name, *kind);
        }
        // Cut 35 slice 18: the do-while back target — the step right after
        // the fetch (the head bind, or the body start when fused). Both the
        // prologue fetch and the per-iteration fetch at the loop bottom
        // share it, so a successful fetch continues straight at the bind /
        // body start with no per-element back-jump.
        let back = step_index + 1;
        match &mut self.steps[step_index] {
            Step::ForInNext { back: target, .. }
            | Step::ForOfNext { back: target, .. }
            | Step::ForOfNextBindLocal { back: target, .. } => *target = back,
            _ => unreachable!("the certified loop protocol step is ForInNext or ForOfNext"),
        }
        let body_steps = self.steps.len();
        let body_fixups = self.fixups.len();
        self.compile_statement(body)?;
        // Cut 35 slice 9: a body that lowers to register ops runs on the
        // register executor in one dispatch (`RunRegBody` saves/restores
        // the enclosing accumulator-loop counter). `lower_leaf_ops_segmented`
        // splits the body into maximal straight-line runs, so a
        // control-flow statement (an `if`, a break/continue) keeps the
        // surrounding statements on the register path.
        if self.scope.is_some() {
            let runs = {
                let (steps, scope) = (&self.steps, &mut self.scope);
                lower_leaf_ops_segmented(
                    &steps[body_steps..],
                    scope.as_mut().expect("checked above"),
                )
            };
            self.apply_register_runs(body_steps, body_fixups, runs);
        }
        self.place(continue_label);
        if lexical && captured {
            self.emit(Step::PerIteration {
                names: per_iteration.clone(),
            });
        }
        // The back edge (§14.4): the certified loop re-runs the protocol step at
        // the bottom instead of jumping, so the iteration boundary is the step
        // right before that fetch. Placed after the per-iteration env update so
        // the point is the fetch's immediate predecessor on every path.
        self.emit_debug_point(span);
        // Cut 35 slice 18: the do-while back edge — the per-iteration fetch
        // at the loop bottom re-runs the protocol step in place of the old
        // `Jump(top_label)`, so a straight-line body has no per-element jump
        // dispatch. Its `back` targets the head bind / body start above; a
        // `continue` falls into the copy (captured heads) and the fetch.
        let loop_fetch = self.steps.len();
        if let Some(slot) = fused_slot {
            self.emit(Step::ForOfNextBindLocal {
                slot,
                done: 0,
                back,
                cursor,
            });
            self.fixups
                .push(Fixup::ForOfNextBindLocal(loop_fetch, done_label));
        } else {
            match &emit_next {
                Step::ForInNext { .. } => {
                    self.emit(Step::ForInNext { done: 0, back });
                    self.fixups.push(Fixup::ForInNext(loop_fetch, done_label));
                }
                Step::ForOfNext { .. } => {
                    self.emit(Step::ForOfNext { done: 0, back });
                    self.fixups.push(Fixup::ForOfNext(loop_fetch, done_label));
                }
                _ => unreachable!("the certified loop protocol step is ForInNext or ForOfNext"),
            }
        }
        self.place(end_label);
        if lexical && captured {
            self.emit(Step::LeaveBlock);
        }
        if protocol_entered {
            self.emit(Step::ForOfClose);
        }
        self.emit(Step::NormalizeCompletion);
        self.place(done_label);
        if lexical && captured {
            self.emit(Step::LeaveBlock);
        }
        self.emit(Step::NormalizeCompletion);
        self.scope_stack.pop();
        if lexical && captured {
            self.scope_count -= 1;
            self.per_iteration_heads.pop();
        }
        Ok((top_label, end_label))
    }

    fn compile_certified_for_in(
        &mut self,
        left: &ForBinding,
        right: &Expr,
        body: &Stmt,
        span: crux::span::Span,
    ) -> Result<(), JsError> {
        // Annex B.2.6: `for (var a = init in expr)` — the initializer runs
        // once and binds `a` before the RHS is evaluated (sloppy mode only).
        if let ForBinding::VarDecl {
            init: Some(init_expr),
            ..
        } = left
        {
            let ForBinding::VarDecl { kind, pattern, .. } = left else {
                unreachable!("Annex B for-in heads are VarDecl")
            };
            let BindingPattern::Ident(name) = pattern else {
                unreachable!("the certified scan only allows Ident for-in heads")
            };
            self.compile_expr(init_expr)?;
            self.emit_certified_for_bind(*name, *kind);
        }
        self.compile_expr(right)?;
        self.emit(Step::ForInBegin { top: 0, end: 0 });
        let begin_index = self.steps.len() - 1;
        let (top, end) = self.compile_certified_for_loop(
            left,
            body,
            Step::ForInNext { done: 0, back: 0 },
            false,
            NO_FOR_OF_CURSOR,
            span,
        )?;
        self.fixups
            .push(Fixup::ForInBoundary(begin_index, top, end));
        Ok(())
    }

    fn compile_certified_for_of(
        &mut self,
        left: &ForBinding,
        right: &Expr,
        body: &Stmt,
        span: crux::span::Span,
    ) -> Result<(), JsError> {
        self.compile_expr(right)?;
        // The inline fast-array cursor: two hidden frame slots the begin helper
        // seeds and the fused bind advances without a per-element helper call.
        // Allocated for every certified for-of (the fast verdict is dynamic —
        // the slots stay `undefined` when the receiver is not a dense Array).
        let cursor = (self.alloc_hoist_slot(), self.alloc_hoist_slot());
        self.emit(Step::ForOfBegin {
            top: 0,
            end: 0,
            cursor,
        });
        let begin_index = self.steps.len() - 1;
        let (top, end) = self.compile_certified_for_loop(
            left,
            body,
            Step::ForOfNext { done: 0, back: 0 },
            true,
            cursor,
            span,
        )?;
        self.fixups
            .push(Fixup::ForOfBoundary(begin_index, top, end));
        Ok(())
    }

    fn compile_for_in(
        &mut self,
        left: &ForBinding,
        right: &Expr,
        body: &Stmt,
        span: crux::span::Span,
    ) -> Result<(), JsError> {
        self.emit(Step::ResetCompletion);
        // Certified body: the scan accepted an Ident VarDecl head (any other
        // head shape would have bailed it) — bind directly, skipping the TDZ
        // environment (the head's slot/context marker reproduces the RHS
        // TDZ) and the per-iteration environments unless a body closure
        // captures the head.
        if self.scope.is_some() {
            return self.compile_certified_for_in(left, right, body, span);
        }
        // Annex B.2.6: `for (var a = init in expr)` — the initializer runs
        // once and binds `a` before the RHS is evaluated (sloppy mode only).
        // An anonymous function/class initializer takes `a` as its name
        // (NamedEvaluation, B.3.5).
        if let ForBinding::VarDecl {
            kind: VarDeclKind::Var,
            pattern,
            init: Some(init_expr),
            ..
        } = left
        {
            if let BindingPattern::Ident(name) = pattern {
                let set_name = crate::function::is_anonymous_function_definition(init_expr);
                self.begin_named_initializer(*name, init_expr);
                self.compile_expr(init_expr)?;
                if set_name && !self.named_folded {
                    self.emit(Step::SetFunctionName { name: *name });
                }
            } else {
                self.compile_expr(init_expr)?;
            }
            self.emit(Step::ForInBind {
                left: ForBinding::VarDecl {
                    kind: VarDeclKind::Var,
                    pattern: pattern.clone(),
                    init: None,
                },
            });
        }
        let tdz = self.enter_iter_tdz_env(left);
        self.compile_expr(right)?;
        self.leave_iter_tdz_env(tdz);
        self.emit(Step::ForInBegin { top: 0, end: 0 });
        let begin_index = self.steps.len() - 1;
        let top_label = self.new_label();
        let end_label = self.new_label();
        let continue_label = self.new_label();
        let done_label = self.new_label();
        // A lexical head pushes a per-iteration environment on the stack that
        // counts as one scope for the body, so every exit — fall-through,
        // continue, break, labeled break — unwinds it with the same
        // LeaveBlock/restore machinery (spec 14.7.5.5 step 6). The exhausted
        // path (done_label) needs no restore: the last iteration's
        // fall-through or continue already ran it.
        let lexical_head = matches!(
            left,
            ForBinding::VarDecl { kind, .. } if *kind != VarDeclKind::Var
        );
        let scope = self.scope_count + usize::from(lexical_head);
        self.scope_stack.push(Scope::Iteration {
            open: scope,
            closed: scope,
            continue_target: continue_label,
            break_target: end_label,
        });
        self.resolve_labeled_continue(continue_label, scope);
        self.place(top_label);
        let step_index = self.steps.len();
        self.emit(Step::ForInNext {
            done: 0,
            back: step_index + 1,
        });
        self.fixups.push(Fixup::ForInNext(step_index, done_label));
        self.emit(Step::ForInBind { left: left.clone() });
        if lexical_head {
            self.scope_count += 1;
        }
        self.compile_statement(body)?;
        self.place(continue_label);
        if lexical_head {
            self.emit(Step::ForInRestore);
            self.scope_count -= 1;
        }
        self.emit_debug_point(span);
        self.jump(top_label);
        self.place(end_label);
        if lexical_head {
            self.emit(Step::ForInRestore);
        }
        self.emit(Step::NormalizeCompletion);
        self.place(done_label);
        self.emit(Step::NormalizeCompletion);
        self.scope_stack.pop();
        self.fixups
            .push(Fixup::ForInBoundary(begin_index, top_label, end_label));
        Ok(())
    }

    fn compile_for_of(
        &mut self,
        left: &ForBinding,
        right: &Expr,
        body: &Stmt,
        span: crux::span::Span,
    ) -> Result<(), JsError> {
        self.emit(Step::ResetCompletion);
        // Certified body: the scan accepted an Ident VarDecl head (see
        // `compile_for_in`).
        if self.scope.is_some() {
            return self.compile_certified_for_of(left, right, body, span);
        }
        let tdz = self.enter_iter_tdz_env(left);
        self.compile_expr(right)?;
        self.leave_iter_tdz_env(tdz);
        self.emit(Step::ForOfBegin {
            top: 0,
            end: 0,
            cursor: NO_FOR_OF_CURSOR,
        });
        let top_label = self.new_label();
        let end_label = self.new_label();
        let done_label = self.new_label();
        let continue_label = self.new_label();
        let begin_index = self.steps.len() - 1;
        self.fixups
            .push(Fixup::ForOfBoundary(begin_index, top_label, end_label));
        // A lexical head pushes a per-iteration environment on the stack that
        // counts as one scope for the body, so every exit — fall-through,
        // continue, break, labeled break — unwinds it with the same
        // LeaveBlock/restore machinery (spec 14.7.5.6 step 6). The exhausted
        // path (done_label) needs no restore: the last iteration's
        // fall-through or continue already ran it.
        let lexical_head = matches!(
            left,
            ForBinding::VarDecl { kind, .. } if *kind != VarDeclKind::Var
        );
        let scope = self.scope_count + usize::from(lexical_head);
        self.scope_stack.push(Scope::Iteration {
            open: scope,
            closed: scope,
            continue_target: continue_label,
            break_target: end_label,
        });
        self.resolve_labeled_continue(continue_label, scope);
        self.place(top_label);
        let step_index = self.steps.len();
        self.emit(Step::ForOfNext {
            done: 0,
            back: step_index + 1,
        });
        self.fixups.push(Fixup::ForOfNext(step_index, done_label));
        // A destructuring head is compiled as steps (member targets and
        // defaults with `yield`/`await` need the resumable machinery).
        match left {
            ForBinding::Expr(expr)
                if matches!(expr.kind, ExprKind::Array(_) | ExprKind::Object(_)) =>
            {
                self.compile_destructure_assign(expr)?;
            }
            // A simple `var` ident head binds directly at its compile-time
            // location (frame slot / global cell), skipping the per-element
            // binding-initialization machinery.
            ForBinding::VarDecl {
                kind: VarDeclKind::Var,
                pattern: BindingPattern::Ident(name),
                ..
            } => match self.binding(*name) {
                BindingLoc::Global => self.emit(Step::ForOfBindGlobal { name: *name }),
                BindingLoc::Slot(slot) => self.emit(Step::ForOfBindLocal { slot }),
                // A for-of head over a captured binding resolves through the
                // environment like the env path (the binding is in the
                // capture context).
                BindingLoc::Context(_, _) => self.emit(Step::ForOfBind { left: left.clone() }),
                // A for-of head over an active accumulator counter is
                // rejected by the loop-body scan.
                BindingLoc::Acc => unreachable!("a for-of head cannot bind its counter"),
                BindingLoc::CapturedIteration(_, _) => {
                    self.emit(Step::ForOfBind { left: left.clone() })
                }
                BindingLoc::Env => self.emit(Step::ForOfBind { left: left.clone() }),
            },
            _ => self.emit(Step::ForOfBind { left: left.clone() }),
        }
        if lexical_head {
            self.scope_count += 1;
        }
        self.compile_statement(body)?;
        self.place(continue_label);
        if lexical_head {
            self.emit(Step::ForOfRestore);
            self.scope_count -= 1;
        }
        self.emit_debug_point(span);
        self.jump(top_label);
        self.place(end_label);
        if lexical_head {
            self.emit(Step::ForOfRestore);
        }
        self.emit(Step::ForOfClose);
        // The exhausted path jumped past the close (the iterator was already
        // popped by ForOfNext), so a `break` is the only way to reach it.
        self.place(done_label);
        self.emit(Step::NormalizeCompletion);
        self.scope_stack.pop();
        Ok(())
    }

    fn compile_async_for_of(
        &mut self,
        left: &ForBinding,
        right: &Expr,
        body: &Stmt,
        span: crux::span::Span,
    ) -> Result<(), JsError> {
        self.emit(Step::ResetCompletion);
        let tdz = self.enter_iter_tdz_env(left);
        self.compile_expr(right)?;
        self.leave_iter_tdz_env(tdz);
        self.emit(Step::AsyncForOfBegin { top: 0, end: 0 });
        let top_label = self.new_label();
        let end_label = self.new_label();
        let done_label = self.new_label();
        let continue_label = self.new_label();
        let begin_index = self.steps.len() - 1;
        self.fixups
            .push(Fixup::AsyncForOfBoundary(begin_index, top_label, end_label));
        // A lexical head pushes a per-iteration environment on the stack that
        // counts as one scope for the body, so every exit — fall-through,
        // continue, break, labeled break — unwinds it with the same
        // LeaveBlock/restore machinery. The exhausted path (done_label)
        // needs no restore: the last iteration's fall-through or continue
        // already ran it.
        let lexical_head = matches!(
            left,
            ForBinding::VarDecl { kind, .. } if *kind != VarDeclKind::Var
        );
        let scope = self.scope_count + usize::from(lexical_head);
        self.scope_stack.push(Scope::Iteration {
            open: scope,
            closed: scope,
            continue_target: continue_label,
            break_target: end_label,
        });
        self.resolve_labeled_continue(continue_label, scope);
        self.place(top_label);
        self.emit(Step::AsyncForOfNext);
        let step_index = self.steps.len();
        self.emit(Step::AsyncForOfTest { done: 0 });
        self.fixups
            .push(Fixup::AsyncForOfNext(step_index, done_label));
        // A destructuring head is compiled as steps (member targets and
        // defaults with `await` need the resumable machinery), mirroring the
        // sync for-of compiler.
        match left {
            ForBinding::Expr(expr)
                if matches!(expr.kind, ExprKind::Array(_) | ExprKind::Object(_)) =>
            {
                self.compile_destructure_assign(expr)?;
            }
            _ => self.emit(Step::AsyncForOfBind { left: left.clone() }),
        }
        if lexical_head {
            self.scope_count += 1;
        }
        self.compile_statement(body)?;
        self.place(continue_label);
        if lexical_head {
            self.emit(Step::AsyncForOfRestore);
            self.scope_count -= 1;
        }
        self.emit_debug_point(span);
        self.jump(top_label);
        self.place(end_label);
        if lexical_head {
            self.emit(Step::AsyncForOfRestore);
        }
        self.emit(Step::AsyncForOfClose);
        // The exhausted path jumped past the close (the iterator was already
        // popped by AsyncForOfTest), so a `break` is the only way to reach it.
        self.place(done_label);
        self.emit(Step::NormalizeCompletion);
        self.scope_stack.pop();
        Ok(())
    }

    fn compile_switch(
        &mut self,
        discriminant: &Expr,
        cases: &[SwitchCase],
        span: crux::span::Span,
    ) -> Result<(), JsError> {
        self.emit(Step::ResetCompletion);
        self.compile_expr(discriminant)?;
        self.emit(Step::SwitchDisc);
        let all_stmts: Vec<Stmt> = cases.iter().flat_map(|c| c.consequent.clone()).collect();
        let switch_decls = Self::block_decls(&all_stmts);
        // A switch with no lexical declarations (no let/const/function/class/
        // using in any consequent) needs no runtime block environment — the
        // cases' closures resolve captures through the static context chain,
        // and the env is pure scaffolding otherwise. Skipping the
        // EnterBlock/LeaveBlock pair keeps a hot `switch` in a loop from
        // allocating a declarative environment on every execution (the
        // interpreter path, where the register executor does not fuse
        // switch steps). The scope_count/break_count bookkeeping must match
        // (no env -> no pop on break/return), as in the fast-block path.
        let needs_scope = !switch_decls.is_empty();
        let break_count = self.scope_count;
        if needs_scope {
            self.emit(Step::EnterBlock {
                decls: switch_decls,
            });
            self.scope_count += 1;
        }
        self.emit(Step::ListBegin);
        // The switch block's bindings exist (in TDZ) from here on: re-arm the
        // marker before the case dispatch, which jumps straight to a case
        // label and so would skip anything emitted after the tests. Resolved
        // under the case scope's shadow overrides, which the tests themselves
        // must not see (the scan rejects a test that reaches a case binding).
        {
            let switch_span = (span.start, span.end);
            let overrides = self.shadow_overrides(&all_stmts);
            self.in_shadow_scope(overrides, |this| {
                this.emit_tdz_reset(switch_span, &all_stmts)
            });
        }
        let end_label = self.new_label();
        let default_label = self.new_label();
        self.scope_stack.push(Scope::Switch {
            break_target: end_label,
            break_count,
        });
        let mut case_labels = Vec::new();
        for _case in cases {
            case_labels.push(self.new_label());
        }
        for (index, case) in cases.iter().enumerate() {
            if let Some(test) = &case.test {
                self.compile_expr(test)?;
                let step_index = self.steps.len();
                self.emit(Step::SwitchTest { case: 0 });
                self.fixups
                    .push(Fixup::SwitchTest(step_index, case_labels[index]));
            }
        }
        self.jump(default_label);
        let mut has_default = false;
        // The case consequents share one block scope (the scan's shadow frame
        // for the switch): their shadowing declarations resolve to their
        // scratch slots inside the consequents only — the discriminant and the
        // case tests evaluate before the block's bindings (the scan rejects a
        // test that reaches one).
        let switch_overrides = self.shadow_overrides(&all_stmts);
        self.in_shadow_scope(switch_overrides, |this| -> Result<(), JsError> {
            for (index, case) in cases.iter().enumerate() {
                this.place(case_labels[index]);
                if case.test.is_none() {
                    // The no-match path lands on the default case's statements.
                    this.place(default_label);
                    has_default = true;
                }
                this.compile_statements(&case.consequent)?;
            }
            Ok(())
        })?;
        if !has_default {
            self.place(default_label);
        }
        self.scope_stack.pop();
        if needs_scope {
            self.scope_count -= 1;
            self.emit(Step::LeaveBlock);
        }
        self.emit(Step::ListEnd);
        self.place(end_label);
        self.emit(Step::NormalizeCompletion);
        Ok(())
    }

    fn compile_try(
        &mut self,
        block: &syntax::ast::Block,
        handler: Option<&syntax::ast::CatchClause>,
        finalizer: Option<&syntax::ast::Block>,
    ) -> Result<(), JsError> {
        let handler_index = self.handlers.len();
        self.handlers.push(Handler {
            start: 0,
            try_end: 0,
            catch: None,
            finally: None,
            finally_end: 0,
        });
        let start = self.steps.len();
        self.handlers[handler_index].start = start;
        self.emit(Step::EnterTry {
            handler: handler_index,
        });
        self.emit(Step::ResetCompletion);
        self.emit(Step::ListBegin);
        self.try_depth += 1;
        // A return in the try Block is never tail-safe: the enclosing
        // catch/finally must run after the call (and its handler coverage
        // would be lost by the frame replacement).
        let saved_safe = self.tail_safe_depth;
        self.tail_safe_depth = 0;
        self.compile_block_contents(block)?;
        self.tail_safe_depth = saved_safe;
        self.try_depth -= 1;
        self.emit(Step::ListEnd);
        let exit_index = self.steps.len();
        self.emit(Step::Exit { after: 0 });
        let after_label = self.new_label();
        self.fixups.push(Fixup::Exit(exit_index, after_label));
        self.handlers[handler_index].try_end = exit_index;

        if let Some(handler) = handler {
            let catch_start = self.steps.len();
            self.emit(Step::CatchBind {
                param: handler.param.clone(),
                decls: Self::block_decls(&handler.body.stmts),
            });
            self.emit(Step::ResetCompletion);
            self.emit(Step::ListBegin);
            // `CatchBind` pushes the block env, the parameter env and the
            // body env (3 for a binding catch, 1 for a bare catch) at
            // runtime — count them as one scope per env so an abrupt
            // control transfer's `leave_scopes` pops the whole chain (the
            // normal path pops them with the explicit `LeaveBlock`s below).
            self.scope_count += if handler.param.is_some() { 3 } else { 1 };
            self.try_depth += 1;
            // A catch is tail-safe only when its try has no finally (the
            // finally would run after the catch's return).
            let saved_safe = self.tail_safe_depth;
            self.tail_safe_depth = if finalizer.is_none() {
                self.try_depth
            } else {
                0
            };
            let catch_overrides = self.shadow_overrides(&handler.body.stmts);
            let catch_span = (handler.body.span.start, handler.body.span.end);
            self.in_shadow_scope(catch_overrides, |this| {
                this.emit_tdz_reset(catch_span, &handler.body.stmts);
                this.compile_statements(&handler.body.stmts)
            })?;
            self.tail_safe_depth = saved_safe;
            self.try_depth -= 1;
            self.scope_count -= if handler.param.is_some() { 3 } else { 1 };
            if handler.param.is_some() {
                // CatchBind pushed the block env and the parameter env in
                // addition to the body env: unwind the parameter chain before
                // the body's own LeaveBlock restores the pre-catch
                // environment.
                self.emit(Step::LeaveBlock);
                self.emit(Step::LeaveBlock);
            }
            self.emit(Step::LeaveBlock);
            self.emit(Step::ListEnd);
            let exit_index = self.steps.len();
            self.emit(Step::Exit { after: 0 });
            self.fixups.push(Fixup::Exit(exit_index, after_label));
            self.handlers[handler_index].catch = Some(CatchHandler {
                start: catch_start,
                end: exit_index,
            });
        }

        if let Some(finalizer) = finalizer {
            let finally_start = self.steps.len();
            self.handlers[handler_index].finally = Some(finally_start);
            self.emit(Step::SaveCompletion {
                handler: handler_index,
            });
            self.emit(Step::ListBegin);
            self.try_depth += 1;
            // A return in the finally is tail-safe (it overrides the pending
            // control; the finally is already running) — provided no OUTER
            // try encloses it (checked by the `try_depth <= 1` gate).
            let saved_safe = self.tail_safe_depth;
            self.tail_safe_depth = self.try_depth;
            self.compile_block_contents(finalizer)?;
            self.tail_safe_depth = saved_safe;
            self.try_depth -= 1;
            self.emit(Step::ListEnd);
            self.emit(Step::RestoreCompletion {
                handler: handler_index,
            });
            self.emit(Step::FinallyEnd);
            // The step after `FinallyEnd` closes the finally's own range: a
            // transfer targeting a step in `[finally_start, here)` stays inside
            // this finally (see `step_inside_finally`).
            self.handlers[handler_index].finally_end = self.steps.len();
        }
        self.place(after_label);
        self.emit(Step::NormalizeCompletion);
        Ok(())
    }

    /// Compile an expression, tracking the nesting depth (Cut 34): the
    /// statement-position `statement_expr` fusion applies only to the
    /// statement's own assignment (`expr_depth == 1`), never a nested
    /// assignment in an operand.
    fn compile_expr(&mut self, expr: &Expr) -> Result<(), JsError> {
        self.named_folded = false;
        // Tail position (spec 14.2.2): only a call whose value is directly
        // the return value may replace the frame. The compound shapes below
        // forward the flag to their tail subexpression; every other shape's
        // subexpressions are consumed by operations, so none is in tail
        // position. Parens are transparent. The flag is restored on the way
        // out so a sibling subexpression (e.g. a conditional's other branch)
        // keeps the caller's tail position.
        let saved = self.tail;
        match &expr.kind {
            ExprKind::Call(_)
            | ExprKind::TaggedTemplate { .. }
            | ExprKind::Conditional { .. }
            | ExprKind::Logical { .. }
            | ExprKind::Sequence(_)
            | ExprKind::Paren(_) => {}
            _ => self.tail = false,
        }
        self.expr_depth += 1;
        let result = self.compile_expr_inner(expr);
        self.expr_depth -= 1;
        self.tail = saved;
        result
    }

    fn compile_expr_inner(&mut self, expr: &Expr) -> Result<(), JsError> {
        // LICM: an invariant RHS already computed once in the fast copy's
        // preheader loads its hidden slot.
        if let Some(slots) = &self.hoisted_exprs
            && let Some(slot) = slots.get(&(expr.span.start, expr.span.end))
        {
            self.emit(Step::LoadLocal { slot: *slot });
            return Ok(());
        }
        // LICM: a hoisted invariant global read loads its hidden slot (matched
        // by name AND a Global resolution, so a shadowing local keeps its own
        // binding).
        if let ExprKind::Ident(name) = &expr.kind {
            let slot = self.hoisted_globals.as_ref().and_then(|globals| {
                globals
                    .iter()
                    .find(|(read, _)| read == name)
                    .map(|(_, slot)| *slot)
            });
            if let Some(slot) = slot
                && matches!(self.binding(*name), BindingLoc::Global | BindingLoc::Env)
            {
                self.emit(Step::LoadLocal { slot });
                return Ok(());
            }
        }
        match &expr.kind {
            ExprKind::Paren(inner) => self.compile_expr(inner),
            ExprKind::Sequence(exprs) => {
                for (index, expr) in exprs.iter().enumerate() {
                    let is_last = index + 1 == exprs.len();
                    if !is_last {
                        let saved = self.tail;
                        self.tail = false;
                        self.compile_expr(expr)?;
                        self.tail = saved;
                    } else {
                        self.compile_expr(expr)?;
                    }
                    if !is_last {
                        self.emit(Step::Pop);
                    }
                }
                Ok(())
            }
            ExprKind::Literal(literal) => self.compile_literal(literal),
            ExprKind::Ident(name) => {
                match self.binding(*name) {
                    // Cut 3 fast path: the binding is a frame slot.
                    BindingLoc::Slot(slot) => self.emit(Step::LoadLocal { slot }),
                    // Cut 3 continuation: the binding is captured — read
                    // the capture context (or the current per-iteration env
                    // for a captured for-head inside its loop; an enclosing
                    // body's captured binding reads the static context
                    // chain).
                    BindingLoc::Context(depth, index) => {
                        if depth == 0
                            && let Some((depth, index)) = self.per_iteration(*name)
                        {
                            self.emit(Step::LoadPerIteration { depth, index });
                        } else {
                            self.emit(Step::LoadContextSlot { depth, index });
                        }
                    }
                    // Cut 5 fast script: a declared top-level var, read
                    // directly off the global object.
                    BindingLoc::Global => self.emit(Step::LoadGlobal { name: *name }),
                    // Cut 17: the fused loop counter lives in the accumulator.
                    BindingLoc::Acc => self.emit(Step::PushAcc),
                    // Cut 28: a captured per-iteration head reads the
                    // closure's own captured per-iteration env.
                    BindingLoc::CapturedIteration(depth, index) => {
                        self.emit(Step::LoadPerIteration { depth, index })
                    }
                    BindingLoc::Env => self.emit(Step::LoadIdent { name: *name }),
                }
                Ok(())
            }
            ExprKind::This => {
                // Cut 3 continuation (this slots): a certified non-arrow
                // body reads `this` from its dedicated frame slot (the call
                // filled it with the OrdinaryCallBindThis result); the env
                // path reads the running context's this binding. Tasklist
                // 2.3: a certified ARROW body's `this` is lexical — the
                // enclosing certified body captured it into its context (the
                // reserved marker is in the outer chain), so the read is a
                // context-chain load.
                if let Some(slot) = self.scope.as_ref().and_then(|scope| scope.this_slot) {
                    self.emit(Step::LoadLocal { slot });
                } else if let Some((depth, index)) = self.outer_context(captured_this_atom()) {
                    self.emit(Step::LoadContextSlot { depth, index });
                } else {
                    self.emit(Step::ThisValue);
                }
                Ok(())
            }
            ExprKind::Super => Err(JsError::new(
                ErrorKind::SyntaxError,
                "super is not valid here".into(),
            )),
            ExprKind::Function(function) => {
                let outer_chain = self.closure_outer_chain();
                let per_iteration_chain = self.closure_per_iteration_chain();
                let named = self.pending_function_name.take().map(crux::lookup);
                self.named_folded = named.is_some();
                self.emit(Step::CreateFunction {
                    function: Box::new(function.clone()),
                    strict: self.strict || self.class_depth > 0,
                    named,
                    outer_chain,
                    per_iteration_chain,
                    site: Default::default(),
                });
                Ok(())
            }
            ExprKind::Arrow {
                is_async,
                params,
                body,
            } => {
                let outer_chain = self.closure_outer_chain();
                let per_iteration_chain = self.closure_per_iteration_chain();
                let named = self.pending_function_name.take().map(crux::lookup);
                self.named_folded = named.is_some();
                self.emit(Step::CreateArrow {
                    is_async: *is_async,
                    params: params.clone(),
                    body: body.clone(),
                    strict: self.strict || self.class_depth > 0,
                    named,
                    outer_chain,
                    per_iteration_chain,
                    span: expr.span,
                    site: Default::default(),
                });
                Ok(())
            }
            ExprKind::Unary { op, operand } => match op {
                UnaryOp::Delete => self.compile_delete(operand),
                UnaryOp::Void => {
                    self.compile_expr(operand)?;
                    self.emit(Step::Pop);
                    self.emit(Step::Push(Value::Undefined));
                    Ok(())
                }
                UnaryOp::Typeof => {
                    // spec 13.5.3.2 step 1: `typeof` of an unresolvable
                    // identifier reference is "undefined", not an error
                    // (parentheses are transparent).
                    let mut operand = operand;
                    while let ExprKind::Paren(inner) = &operand.kind {
                        operand = inner;
                    }
                    if let ExprKind::Ident(name) = &operand.kind {
                        match self.binding(*name) {
                            // Cut 3/5 fast path: a fast binding always exists
                            // (never an unresolvable reference), so load it
                            // and compute the type — `TypeofIdent` would walk
                            // the environment for a binding the fast path
                            // never created. `LoadLocal`'s TDZ check
                            // preserves `typeof` of a `let`/`const` slot
                            // throwing (spec 13.5.3.2 step 1).
                            BindingLoc::Slot(slot) => {
                                self.emit(Step::LoadLocal { slot });
                                self.emit(Step::TypeofTop);
                            }
                            BindingLoc::Global => {
                                self.emit(Step::LoadGlobal { name: *name });
                                self.emit(Step::TypeofTop);
                            }
                            // Cut 3 continuation: `typeof` of a captured
                            // binding reads the capture context (or the
                            // current per-iteration env inside its loop, or
                            // an enclosing body's context on the chain).
                            BindingLoc::Context(depth, index) => {
                                if depth == 0
                                    && let Some((depth, index)) = self.per_iteration(*name)
                                {
                                    self.emit(Step::LoadPerIteration { depth, index });
                                } else {
                                    self.emit(Step::LoadContextSlot { depth, index });
                                }
                                self.emit(Step::TypeofTop);
                            }
                            // Cut 17: `typeof` of the fused loop counter is
                            // a read of the accumulator.
                            BindingLoc::Acc => {
                                self.emit(Step::PushAcc);
                                self.emit(Step::TypeofTop);
                            }
                            // Cut 28: a captured per-iteration head reads
                            // the closure's own captured per-iteration env.
                            BindingLoc::CapturedIteration(depth, index) => {
                                self.emit(Step::LoadPerIteration { depth, index });
                                self.emit(Step::TypeofTop);
                            }
                            BindingLoc::Env => {
                                self.emit(Step::TypeofIdent { name: *name });
                            }
                        }
                    } else {
                        self.compile_expr(operand)?;
                        self.emit(Step::TypeofTop);
                    }
                    Ok(())
                }
                _ => {
                    self.compile_expr(operand)?;
                    self.emit(Step::Unary(*op));
                    Ok(())
                }
            },
            ExprKind::Update { op, prefix, target } => self.compile_update(op, *prefix, target),
            ExprKind::Binary { op, left, right } => {
                // A left-associative `+` chain (`a + b + c`): evaluate the
                // flattened operands left-to-right and build the string result
                // in one buffer. A two-operand add stays the ordinary binary
                // path below. Flattening evaluates every operand before any
                // coercion, so operand i>=2 must be hoistable past the earlier
                // coercions: a literal always is, and a non-throwing identifier
                // read only when every earlier operand is a literal (so no
                // earlier coercion can run user code and mutate the binding).
                if *op == BinaryOp::Add
                    && matches!(
                        &left.kind,
                        ExprKind::Binary {
                            op: BinaryOp::Add,
                            ..
                        }
                    )
                {
                    let mut operands = Vec::new();
                    collect_add_operand_spine(left, &mut operands);
                    operands.push(right.as_ref());
                    let mut hoist_safe = true;
                    for (index, operand) in operands.iter().enumerate().skip(2) {
                        if Self::chain_literal_operand(operand) {
                            continue;
                        }
                        let earlier_literals = operands[..index]
                            .iter()
                            .all(|earlier| Self::chain_literal_operand(earlier));
                        if !(earlier_literals && self.chain_ident_read(operand)) {
                            hoist_safe = false;
                            break;
                        }
                    }
                    if hoist_safe && operands.len() <= u8::MAX as usize {
                        for operand in operands.iter() {
                            self.compile_expr(operand)?;
                        }
                        self.emit(Step::AddChain {
                            count: operands.len() as u8,
                        });
                        return Ok(());
                    }
                }
                self.compile_expr(left)?;
                // A `Number` literal right operand has no evaluation: fold it
                // into the step (a `Push`/`Pop` round-trip saved per fused
                // op; `i * 2`, `i < 1_000_000`, `x + 1` in the hot loops).
                match &right.kind {
                    ExprKind::Literal(syntax::ast::Literal::Number(n)) => {
                        self.emit(Step::BinaryImm { op: *op, imm: *n });
                    }
                    _ => {
                        self.compile_expr(right)?;
                        self.emit(Step::Binary(*op));
                    }
                }
                Ok(())
            }
            ExprKind::Logical { op, left, right } => {
                let saved = self.tail;
                self.tail = false;
                self.compile_expr(left)?;
                self.tail = saved;
                let end_label = self.new_label();
                match op {
                    LogicalOp::And => self.jump_if_false_keep(end_label),
                    LogicalOp::Or => self.jump_if_true_keep(end_label),
                    LogicalOp::Nullish => self.jump_if_not_nullish_keep(end_label),
                }
                self.emit(Step::Pop);
                self.compile_expr(right)?;
                self.place(end_label);
                Ok(())
            }
            ExprKind::Conditional {
                test,
                consequent,
                alternate,
            } => {
                let saved = self.tail;
                self.tail = false;
                self.compile_expr(test)?;
                self.tail = saved;
                let else_label = self.new_label();
                let end_label = self.new_label();
                self.jump_if_false(else_label);
                self.compile_expr(consequent)?;
                self.jump(end_label);
                self.place(else_label);
                self.compile_expr(alternate)?;
                self.place(end_label);
                Ok(())
            }
            ExprKind::Assign { op, target, value } => self.compile_assign(op, target, value),
            ExprKind::PrivateIn { name, object } => {
                self.compile_expr(object)?;
                self.emit(Step::PrivateIn { atom: *name });
                Ok(())
            }
            ExprKind::Call(call) => {
                // A call the certification cannot prove global-blind is a sync
                // point: the compiler flushes the assigned slots to the global
                // object just before the call (see `compile_call_args`) and
                // reloads every declared one after it. Without the sync the whole
                // script would stay off the certified path — and off the JIT.
                let sync = self.script_sync_point(&call.callee);
                let saved_sync = self.script_sync_pending;
                self.script_sync_pending = sync;
                let entered = self.enter_chain(expr);
                let result = self.compile_call(call);
                self.leave_chain(entered);
                self.script_sync_pending = saved_sync;
                result?;
                if sync {
                    self.emit_script_global_reload();
                }
                Ok(())
            }
            ExprKind::New(new) => {
                if matches!(new.callee.kind, ExprKind::Super) {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "new super is a syntax error".into(),
                    ));
                }
                // A constructor is an escape point like a call (see the `Call`
                // arm): its body can read or write a declared name through the
                // global object, so the flush goes between the arguments and the
                // construct step.
                let sync = self.script_sync_point(&new.callee);
                self.compile_expr(&new.callee)?;
                let argc = self.compile_arguments(&new.args, true)?;
                if sync {
                    self.emit_script_global_flush();
                }
                match argc {
                    Some(argc) => self.emit(Step::ConstructFast {
                        argc: argc as u8,
                        span: new.span,
                    }),
                    None => self.emit(Step::Construct { span: new.span }),
                }
                if sync {
                    self.emit_script_global_reload();
                }
                Ok(())
            }
            ExprKind::Member(member) => {
                let entered = self.enter_chain(expr);
                self.compile_member(member)?;
                self.leave_chain(entered);
                Ok(())
            }
            ExprKind::TaggedTemplate { tag, quasi } => {
                let tail = self.tail;
                self.tail = false;
                // A member tag keeps its base object as the call's this (spec
                // 13.3.6.2: EvaluateCall with the tag reference); a plain tag
                // is an undefined-receiver call.
                let mut tag = tag;
                while let ExprKind::Paren(inner) = &tag.kind {
                    tag = inner;
                }
                if let ExprKind::Member(member) = &tag.kind
                    && !matches!(member.object.kind, ExprKind::Super)
                {
                    self.compile_expr(&member.object)?;
                    self.emit(Step::Dup);
                    self.compile_member_property_guarded(member)?;
                } else {
                    self.emit(Step::Push(Value::Undefined));
                    self.compile_expr(tag)?;
                }
                self.emit(Step::ArgsBase);
                for expr in &quasi.exprs {
                    self.compile_expr(expr)?;
                    self.emit(Step::ArgsPush);
                }
                self.tail = tail;
                if tail {
                    self.emit(Step::TailTaggedTemplate(quasi.clone()));
                } else {
                    self.emit(Step::TaggedTemplate(quasi.clone()));
                }
                Ok(())
            }
            ExprKind::Template(template) => self.compile_template(template),
            ExprKind::Array(literal) => {
                // A whole-literal fast create (the array analogue of
                // `ObjectFast`): with no holes and no spread the array is
                // unobservable while its values evaluate, so the values are
                // computed first and ONE `ArrayFast` step creates the array
                // and appends them (no index-stack push/pop and no
                // per-element helper). Anything else — including the empty
                // literal, where the fused create measures no faster — keeps
                // the per-element steps below.
                if !literal.elements.is_empty()
                    && literal.elements.len() <= ARRAY_FAST_MAX_ELEMENTS
                    && literal
                        .elements
                        .iter()
                        .all(|element| matches!(element, ArrayElement::Expr(_)))
                    && let Ok(count) = u32::try_from(literal.elements.len())
                {
                    for element in &literal.elements {
                        let ArrayElement::Expr(expr) = element else {
                            unreachable!("the Expr-only check above holds")
                        };
                        self.compile_expr(expr)?;
                    }
                    self.emit(Step::ArrayFast { count });
                    return Ok(());
                }
                self.emit(Step::ArrayBegin);
                for element in &literal.elements {
                    match element {
                        ArrayElement::Hole => self.emit(Step::ArrayHole),
                        ArrayElement::Expr(expr) => {
                            self.compile_expr(expr)?;
                            self.emit(Step::ArrayElement);
                        }
                        ArrayElement::Spread(expr) => {
                            self.compile_expr(expr)?;
                            self.emit(Step::ArraySpread);
                        }
                    }
                }
                self.emit(Step::ArrayEnd);
                Ok(())
            }
            ExprKind::Class(class) => self.compile_class(class),
            ExprKind::Object(literal) => self.compile_object(literal),
            ExprKind::Yield { delegate, argument } => {
                match argument {
                    Some(argument) => self.compile_expr(argument)?,
                    None => self.emit(Step::Push(Value::Undefined)),
                }
                if *delegate {
                    // yield* (spec 14.5.5): the delegation loop. Async
                    // generators await each inner result through the driver.
                    if self.is_async_generator {
                        self.emit(Step::AsyncYieldStarBegin);
                        let loop_label = self.new_label();
                        let done_label = self.new_label();
                        self.place(loop_label);
                        let step_index = self.steps.len();
                        self.emit(Step::AsyncYieldStarNext { done: 0 });
                        self.fixups
                            .push(Fixup::AsyncYieldStarNext(step_index, done_label));
                        let inspect_index = self.steps.len();
                        self.emit(Step::AsyncYieldStarInspect { done: 0 });
                        self.fixups
                            .push(Fixup::AsyncYieldStarInspect(inspect_index, done_label));
                        self.emit(Step::Yield { delegate: true });
                        let resume_index = self.steps.len();
                        self.emit(Step::AsyncYieldStarResume {
                            loop_top: 0,
                            done: 0,
                            inspect: 0,
                        });
                        self.fixups.push(Fixup::AsyncYieldStarResume(
                            resume_index,
                            loop_label,
                            done_label,
                            inspect_index,
                        ));
                        self.place(done_label);
                    } else {
                        self.emit(Step::YieldStarBegin);
                        let loop_label = self.new_label();
                        let done_label = self.new_label();
                        let yield_label = self.new_label();
                        self.place(loop_label);
                        let step_index = self.steps.len();
                        self.emit(Step::YieldStarNext { done: 0 });
                        self.fixups
                            .push(Fixup::YieldStarNext(step_index, done_label));
                        self.place(yield_label);
                        self.emit(Step::Yield { delegate: true });
                        let resume_index = self.steps.len();
                        self.emit(Step::YieldStarResume {
                            loop_top: 0,
                            done: 0,
                            yield_at: 0,
                        });
                        self.fixups.push(Fixup::YieldStarResume(
                            resume_index,
                            loop_label,
                            done_label,
                            yield_label,
                        ));
                        self.place(done_label);
                    }
                } else {
                    self.emit(Step::Yield { delegate: false });
                }
                Ok(())
            }
            ExprKind::Await(argument) => {
                self.compile_expr(argument)?;
                // The `await` keyword's own start: it is where the suspension
                // is, which is the position a stalled module reports.
                self.emit(Step::Await { span: expr.span });
                Ok(())
            }
            ExprKind::ImportCall {
                specifier,
                options,
                phase,
            } => {
                self.compile_expr(specifier)?;
                let has_options = options.is_some();
                if let Some(options) = options {
                    self.compile_expr(options)?;
                }
                self.emit(Step::ImportCall {
                    has_options,
                    phase: *phase,
                });
                Ok(())
            }
            ExprKind::MetaProperty { meta, property } => {
                let meta_name = crux::lookup(*meta).to_string_lossy();
                let property_name = crux::lookup(*property).to_string_lossy();
                if meta_name == "import" && property_name == "meta" {
                    self.emit(Step::ImportMeta);
                } else {
                    // new.target (spec 13.3.5.3).
                    self.emit(Step::NewTarget);
                }
                Ok(())
            }
        }
    }

    /// A literal's value is known at compile time; a `RegExp` literal
    /// constructs its object at runtime (spec 13.2.4.4).
    fn compile_literal(&mut self, literal: &syntax::ast::Literal) -> Result<(), JsError> {
        match literal {
            syntax::ast::Literal::Null => self.emit(Step::Push(Value::Null)),
            syntax::ast::Literal::Boolean(value) => {
                self.emit(Step::Push(Value::Boolean(*value)));
            }
            syntax::ast::Literal::Number(value) => self.emit(Step::Push(Value::Number(*value))),
            syntax::ast::Literal::BigInt(value) => {
                self.emit(Step::Push(Value::BigInt(Handle::new(value.clone()))));
            }
            syntax::ast::Literal::Str(units) => {
                self.emit(Step::Push(Value::String(Handle::new(
                    JsString::from_utf16(units),
                ))));
            }
            syntax::ast::Literal::RegExp { pattern, flags } => {
                self.emit(Step::RegExpLiteral {
                    pattern: JsString::from_utf16(pattern),
                    flags: JsString::from_utf16(flags),
                });
            }
        }
        Ok(())
    }

    fn compile_delete(&mut self, operand: &Expr) -> Result<(), JsError> {
        // A parenthesized operand is transparent: `delete (x)` deletes the
        // covered reference (the grouping fixtures), and `delete (o.x)` the
        // member.
        let mut operand = operand;
        while let ExprKind::Paren(inner) = &operand.kind {
            operand = inner;
        }
        match &operand.kind {
            ExprKind::Ident(name) => {
                if !matches!(self.binding(*name), BindingLoc::Env) {
                    // Cut 3/5 fast path: a fast binding is never
                    // unresolvable, and strict-mode `delete x` is a parse
                    // error, so the result is always false (spec 13.5.1.2
                    // step 3) — `DeleteIdent` would walk the environment for
                    // a binding the fast path never created.
                    self.emit(Step::Push(Value::Boolean(false)));
                } else {
                    self.emit(Step::DeleteIdent { name: *name });
                }
                Ok(())
            }
            ExprKind::Member(member) => {
                if matches!(member.object.kind, ExprKind::Super) {
                    // The this-binding check runs first (an uninitialized
                    // `this` throws without evaluating the key), then the key
                    // expression, then the SuperReference throws (spec
                    // 13.3.7.1 step 2, 13.5.1.2 step 2.b.i).
                    self.emit(Step::SuperThisCheck);
                    if let MemberProperty::Computed(key) = &member.property {
                        self.compile_expr(key)?;
                        self.emit(Step::Pop);
                    }
                    self.emit(Step::DeleteSuper);
                    return Ok(());
                }
                // A `delete` operand bypasses `compile_expr_inner`'s chain
                // wrapper, so this node owns the runtime chain-flag clear when
                // it is the outermost link (`delete a?.b`).
                let entered = self.enter_chain(operand);
                let result = self.compile_delete_member(member);
                self.leave_chain(entered);
                result
            }
            _ => {
                self.compile_expr(operand)?;
                self.emit(Step::Pop);
                self.emit(Step::Push(Value::Boolean(true)));
                Ok(())
            }
        }
    }

    /// `delete <member>`: an optional link whose base is nullish — or an
    /// upstream `?.` that already short-circuited — makes the operand a
    /// value rather than a reference, so the delete yields `true` without
    /// touching any property (spec 13.5.1.2, 13.4.3).
    fn compile_delete_member(&mut self, member: &syntax::ast::MemberExpr) -> Result<(), JsError> {
        let short = self.new_label();
        let done = self.new_label();
        if member.optional {
            self.compile_expr(&member.object)?;
            self.emit(Step::Dup);
            self.jump_if_nullish_keep(short);
            self.compile_delete_member_operation(member)?;
            self.jump(done);
            self.place(short);
            self.emit(Step::Pop);
            self.emit(Step::Pop);
            self.emit(Step::Push(Value::Boolean(true)));
            // The rest of the chain (keys, links) is skipped.
            self.emit(Step::SetChainShort);
        } else {
            self.compile_expr(&member.object)?;
            let guarded = expr_may_short_circuit(&member.object);
            if guarded {
                self.jump_if_chain_short(short);
            }
            self.compile_delete_member_operation(member)?;
            if guarded {
                self.jump(done);
                self.place(short);
                self.emit(Step::Pop);
                self.emit(Step::Push(Value::Boolean(true)));
            }
        }
        self.place(done);
        Ok(())
    }

    fn compile_delete_member_operation(
        &mut self,
        member: &syntax::ast::MemberExpr,
    ) -> Result<(), JsError> {
        match &member.property {
            MemberProperty::Name(name) => {
                self.emit(Step::DeleteMemberName { name: *name });
            }
            MemberProperty::Computed(key) => {
                self.compile_expr(key)?;
                self.emit(Step::DeleteMemberComputed);
            }
            MemberProperty::Private(_) => {
                return Err(JsError::new(
                    ErrorKind::SyntaxError,
                    "delete of a private name is a syntax error".into(),
                ));
            }
        }
        Ok(())
    }

    fn compile_update(
        &mut self,
        op: &UpdateOp,
        prefix: bool,
        target: &Expr,
    ) -> Result<(), JsError> {
        // A parenthesized target is transparent: `(x)++` and `(o.x)++` are
        // valid updates of the covered reference (the IsValidSimpleAssignment
        // Target fixtures). The destructuring targets stay unparenthesized
        // (a parenthesized object/array literal is not a valid target).
        let mut target = target;
        while let ExprKind::Paren(inner) = &target.kind {
            target = inner;
        }
        match &target.kind {
            ExprKind::Ident(name) => {
                match self.binding(*name) {
                    BindingLoc::Slot(slot) => {
                        // Cut 3 fast path: the update reads and writes the
                        // frame slot directly.
                        self.emit(Step::UpdateLocal {
                            slot,
                            op: *op,
                            prefix,
                        });
                        return Ok(());
                    }
                    BindingLoc::Global => {
                        // Cut 5 fast script: the update reads and writes the
                        // global binding directly.
                        self.emit(Step::UpdateGlobal {
                            name: *name,
                            op: *op,
                            prefix,
                        });
                        return Ok(());
                    }
                    BindingLoc::Acc => {
                        // Cut 17: the fused loop counter lives in the
                        // accumulator — push the old value (the statement's
                        // `SetCompletion` discards it) and update the
                        // accumulator in place.
                        self.emit(Step::PushAcc);
                        self.emit(if matches!(op, UpdateOp::Increment) {
                            Step::IncAcc
                        } else {
                            Step::DecAcc
                        });
                        return Ok(());
                    }
                    BindingLoc::Context(depth, index) => {
                        // Cut 3 continuation: the update reads and writes
                        // the capture context (or the current per-iteration
                        // env for a captured for-head inside its loop, or an
                        // enclosing body's context on the chain).
                        if depth == 0
                            && let Some((depth, index)) = self.per_iteration(*name)
                        {
                            self.emit(Step::UpdatePerIteration {
                                depth,
                                index,
                                op: *op,
                                prefix,
                            });
                        } else {
                            self.emit(Step::UpdateContextSlot {
                                depth,
                                index,
                                op: *op,
                                prefix,
                            });
                        }
                        return Ok(());
                    }
                    BindingLoc::CapturedIteration(depth, index) => {
                        // Cut 28: the update reads and writes the closure's
                        // own captured per-iteration env.
                        self.emit(Step::UpdatePerIteration {
                            depth,
                            index,
                            op: *op,
                            prefix,
                        });
                        return Ok(());
                    }
                    BindingLoc::Env => {}
                }
                // The assignment target's reference resolves before the RHS:
                // PutValue uses the initially created reference even when the
                // binding disappears while the RHS evaluates (spec 13.15.3
                // steps 1, 5 — a `with` scope whose binding the RHS deletes).
                self.emit(Step::ResolveVarIdent { name: *name });
                self.emit(Step::GetVarReference);
                self.emit(Step::UpdateVarReference { op: *op, prefix });
            }
            ExprKind::Member(member) => {
                if matches!(member.object.kind, ExprKind::Super) {
                    // super.x++ / super[x]++ (spec 13.3.7.1): GetValue
                    // through the super reference, then PutValue the
                    // incremented value.
                    match &member.property {
                        MemberProperty::Name(name) => {
                            self.emit(Step::ResolveSuperRefName { name: *name });
                        }
                        MemberProperty::Computed(key) => {
                            // GetSuperBase runs the this-binding check before
                            // the key evaluates.
                            self.emit(Step::GetSuperBase);
                            self.compile_expr(key)?;
                            self.emit(Step::ResolveSuperRefComputed);
                        }
                        MemberProperty::Private(_) => {
                            return Err(JsError::new(
                                ErrorKind::SyntaxError,
                                "update of super.#x is a syntax error".into(),
                            ));
                        }
                    }
                    self.emit(Step::GetVarReference);
                    self.emit(Step::UpdateVarReference { op: *op, prefix });
                    return Ok(());
                }
                self.compile_expr(&member.object)?;
                match &member.property {
                    MemberProperty::Name(name) => {
                        self.emit(Step::Dup);
                        self.emit(Step::GetMemberName { name: *name });
                        self.emit(Step::UpdateMemberName {
                            name: *name,
                            op: *op,
                            prefix,
                        });
                    }
                    MemberProperty::Computed(key) => {
                        self.compile_expr(key)?;
                        self.emit(Step::Dup2);
                        self.emit(Step::GetMemberComputedKeep);
                        self.emit(Step::UpdateMemberComputed { op: *op, prefix });
                    }
                    MemberProperty::Private(atom) => {
                        self.emit(Step::Dup);
                        self.emit(Step::GetPrivate { atom: *atom });
                        self.emit(Step::UpdatePrivate {
                            atom: *atom,
                            op: *op,
                            prefix,
                        });
                    }
                }
            }
            ExprKind::Super => {
                return Err(JsError::new(
                    ErrorKind::SyntaxError,
                    "update of super is a syntax error".into(),
                ));
            }
            ExprKind::Call(_) => {
                // Annex B web-compat: a sloppy-mode call target evaluates its
                // operand, then the update's PutValue throws a ReferenceError.
                self.compile_expr(target)?;
                self.emit(Step::Pop);
                self.emit(Step::InvalidAssignmentTarget);
            }
            _ => {
                return Err(JsError::new(
                    ErrorKind::SyntaxError,
                    "Invalid left-hand side in update expression".into(),
                ));
            }
        }
        Ok(())
    }

    fn compile_assign(
        &mut self,
        op: &AssignOp,
        target: &Expr,
        value: &Expr,
    ) -> Result<(), JsError> {
        if matches!(target.kind, ExprKind::Object(_) | ExprKind::Array(_)) {
            self.compile_expr(value)?;
            if Self::destructure_needs_steps(target) || self.scope.is_some() {
                // Keep a copy: the assignment expression's value is the RHS.
                // A certified body (Cut 59) compiles EVERY pattern to the
                // primitive `Destructure*` steps with flat slot/context
                // stores (the wholesale `Destructure { pattern }` step binds
                // through the environment machinery, which a certified body
                // never consults).
                self.emit(Step::Dup);
                self.compile_destructure_assign(target)?;
            } else {
                let pattern = pattern_of_target(target)?;
                self.emit(Step::Destructure { pattern });
            }
            return Ok(());
        }
        // A parenthesized target is transparent for the simple targets
        // (`(x) = v` assigns the covered reference); the destructuring
        // targets above stay unparenthesized. NamedEvaluation requires an
        // actual IdentifierReference, though: `(fn) = function(){}` leaves the
        // function unnamed (parens break IsIdentifierRef, spec 13.15.3 step
        // 2.c), so `set_name` is computed on the unparenthesized target.
        let set_name = matches!(target.kind, ExprKind::Ident(_))
            && crate::function::is_anonymous_function_definition(value);
        let mut target = target;
        while let ExprKind::Paren(inner) = &target.kind {
            target = inner;
        }
        match &target.kind {
            ExprKind::Ident(name) => {
                match self.binding(*name) {
                    loc @ (BindingLoc::Slot(_)
                    | BindingLoc::Context(_, _)
                    | BindingLoc::CapturedIteration(_, _)
                    | BindingLoc::Global
                    | BindingLoc::Acc) => {
                        // Cut 3/17 fast paths: the target is a frame slot,
                        // a captured binding, a declared top-level var, or
                        // the fused loop counter; no reference machinery
                        // (there is no `with` to observe the
                        // resolve-before-RHS rule, and function-literal
                        // initializers bail the fast path so `set_name`
                        // cannot trigger). The `Dup` before the store leaves
                        // the assigned value as the expression's result.
                        match op {
                            AssignOp::Assign => {
                                if set_name {
                                    self.begin_named_initializer(*name, value);
                                }
                                self.compile_expr(value)?;
                                if set_name && !self.named_folded {
                                    // NamedEvaluation (spec 13.15.3 step
                                    // 2.d): a plain assignment of an
                                    // anonymous function names it after the
                                    // binding — the env path does this too.
                                    self.emit(Step::SetFunctionName { name: *name });
                                }
                                self.emit_statement_store(loc, *name);
                            }
                            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
                                self.emit_load(loc, *name);
                                let end_label = self.new_label();
                                match op {
                                    AssignOp::AndAssign => self.jump_if_false_keep(end_label),
                                    AssignOp::OrAssign => self.jump_if_true_keep(end_label),
                                    _ => self.jump_if_not_nullish_keep(end_label),
                                }
                                self.emit(Step::Pop);
                                self.compile_expr(value)?;
                                if set_name && !self.named_folded {
                                    // NamedEvaluation (spec 13.15.3 step 5.a)
                                    // applies on the executed path only.
                                    self.emit(Step::SetFunctionName { name: *name });
                                }
                                // Both paths leave a value (the old binding
                                // on the short circuit), so the result `Dup`
                                // is always needed.
                                self.emit_dup_store(loc, *name);
                                self.place(end_label);
                            }
                            _ => {
                                self.emit_load(loc, *name);
                                self.compile_expr(value)?;
                                self.emit(Step::Binary(crate::expr::compound_binary(*op)));
                                self.emit_statement_store(loc, *name);
                            }
                        }
                        Ok(())
                    }
                    BindingLoc::Env => {
                        match op {
                            AssignOp::Assign => {
                                if self.scope.is_some() {
                                    // A certified body resolves the target up
                                    // front only when the runtime chain turns
                                    // out to be shadowed; the clean path skips
                                    // the resolve entirely.
                                    self.emit(Step::ResolveIdentStore { name: *name });
                                    if set_name {
                                        self.begin_named_initializer(*name, value);
                                    }
                                    self.compile_expr(value)?;
                                    if set_name && !self.named_folded {
                                        self.emit(Step::SetFunctionName { name: *name });
                                    }
                                    self.emit(Step::StoreIdent { name: *name });
                                } else {
                                    // Resolve the reference before the RHS: PutValue
                                    // uses the initially created reference even if
                                    // the binding disappears while the RHS evaluates
                                    // (spec 13.15.3 steps 1, 5 — e.g. a `with`
                                    // scope whose binding the RHS deletes).
                                    self.emit(Step::ResolveVarIdent { name: *name });
                                    if set_name {
                                        self.begin_named_initializer(*name, value);
                                    }
                                    self.compile_expr(value)?;
                                    if set_name && !self.named_folded {
                                        self.emit(Step::SetFunctionName { name: *name });
                                    }
                                    self.emit(Step::PutVarReference);
                                }
                            }
                            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
                                self.emit(Step::LoadIdent { name: *name });
                                let end_label = self.new_label();
                                match op {
                                    AssignOp::AndAssign => self.jump_if_false_keep(end_label),
                                    AssignOp::OrAssign => self.jump_if_true_keep(end_label),
                                    _ => self.jump_if_not_nullish_keep(end_label),
                                }
                                // The keep re-pushed the old value: AssignIdent
                                // pops it alongside the RHS result (no separate
                                // Pop — the slot arm's emit_dup_store consumes
                                // it instead).
                                self.compile_expr(value)?;
                                self.emit(Step::AssignIdent {
                                    name: *name,
                                    op: *op,
                                    set_name,
                                });
                                self.place(end_label);
                            }
                            _ => {
                                if self.scope.is_some() {
                                    // The certified body's read is the
                                    // `LoadIdent` cell fast path; the store is
                                    // the matching `StoreIdent`. The target's
                                    // reference resolves first (for a shadowed
                                    // chain) as spec 13.15.3 requires.
                                    self.emit(Step::ResolveIdentStore { name: *name });
                                    self.emit(Step::LoadIdent { name: *name });
                                    self.compile_expr(value)?;
                                    self.emit(Step::Binary(crate::expr::compound_binary(*op)));
                                    self.emit(Step::StoreIdent { name: *name });
                                } else {
                                    self.emit(Step::ResolveVarIdent { name: *name });
                                    self.emit(Step::GetVarReference);
                                    self.compile_expr(value)?;
                                    self.emit(Step::PutVarReferenceOp { op: *op });
                                }
                            }
                        }
                        Ok(())
                    }
                }
            }
            ExprKind::Member(member) => self.compile_member_assign(member, op, value),
            ExprKind::Call(_) => {
                // Annex B web-compat: a sloppy-mode function-call assignment
                // target evaluates the call, then throws a ReferenceError
                // before the RHS evaluates (spec 13.15.3). Strict mode
                // rejects the syntax at parse time.
                self.compile_expr(target)?;
                self.emit(Step::Pop);
                self.emit(Step::InvalidAssignmentTarget);
                Ok(())
            }
            ExprKind::Super => Err(JsError::new(
                ErrorKind::SyntaxError,
                "Invalid left-hand side in assignment".into(),
            )),
            _ => Err(JsError::new(
                ErrorKind::SyntaxError,
                "Invalid left-hand side in assignment".into(),
            )),
        }
    }

    /// Whether a destructuring assignment target needs step-based compilation:
    /// a member target (the tree-walker has no reference machinery for it) or
    /// a suspension point in a default or computed key.
    fn destructure_needs_steps(target: &Expr) -> bool {
        fn member_in(expr: &Expr) -> bool {
            match &expr.kind {
                ExprKind::Member(_) => true,
                ExprKind::Assign { target, value, .. } => member_in(target) || member_in(value),
                ExprKind::Array(lit) => lit.elements.iter().any(|el| match el {
                    ArrayElement::Expr(e) | ArrayElement::Spread(e) => member_in(e),
                    ArrayElement::Hole => false,
                }),
                ExprKind::Object(lit) => lit.props.iter().any(|prop| match prop {
                    ObjectProperty::Init { value, .. } | ObjectProperty::Spread(value) => {
                        member_in(value)
                    }
                    _ => false,
                }),
                ExprKind::Paren(inner) => member_in(inner),
                _ => false,
            }
        }
        member_in(target) || expr_contains_suspension(target)
    }

    /// Whether a binding pattern contains a suspension point in any default
    /// initializer or computed key. Such patterns must be compiled to steps
    /// (the runtime `binding_initialization` evaluates defaults through the
    /// synchronous tree-walker, which cannot suspend).
    fn binding_pattern_contains_suspension(&self, pattern: &BindingPattern) -> bool {
        match pattern {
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

    /// Compile a destructuring binding pattern into steps (spec 13.13.11):
    /// the value is on top of the stack; defaults and computed keys compile
    /// inline so `yield`/`await` in them suspends the resumable body, and
    /// each element binds into the lexical (`DeclInit`) or var (`Destructure`)
    /// environment. Only used when `binding_pattern_contains_suspension` is
    /// true — otherwise the single-step wholesale binding is faster.
    fn compile_destructure_binding(
        &mut self,
        pattern: &BindingPattern,
        lexical: bool,
    ) -> Result<(), JsError> {
        let bind = |compiler: &mut Self, element: &BindingElement| -> Result<(), JsError> {
            // A default initializer compiles inline so it can suspend; a
            // nested pattern with suspension recurses step-wise; otherwise
            // the whole element binds in one step. The value is on top of
            // the stack either way (spec 13.13.11 step 5.d). A certified
            // body (Cut 59) always compiles the primitive steps — the
            // wholesale `DeclInit`/`Destructure` binds through the
            // environment machinery, which a certified body never consults.
            let bind_element = |compiler: &mut Self| -> Result<(), JsError> {
                if compiler.scope.is_some()
                    || compiler.binding_pattern_contains_suspension(&element.pattern)
                {
                    compiler.compile_destructure_binding(&element.pattern, lexical)
                } else {
                    compiler.emit(if lexical {
                        Step::DeclInit {
                            pattern: element.pattern.clone(),
                        }
                    } else {
                        Step::Destructure {
                            pattern: element.pattern.clone(),
                        }
                    });
                    compiler.emit(Step::Pop);
                    Ok(())
                }
            };
            if let Some(init) = &element.init {
                let use_default = compiler.new_label();
                let after = compiler.new_label();
                compiler.emit_destructure_undef(use_default);
                bind_element(compiler)?;
                compiler.jump(after);
                compiler.place(use_default);
                compiler.compile_expr(init)?;
                bind_element(compiler)?;
                compiler.place(after);
            } else {
                bind_element(compiler)?;
            }
            Ok(())
        };
        match pattern {
            BindingPattern::Ident(_) => {
                // A plain identifier with a suspension default cannot occur
                // (the default belongs to the declaration's init, not the
                // pattern); treat as a plain binding. A certified body's
                // identifier element writes the flat slot directly (Cut 59).
                if self.scope.is_some() {
                    self.emit_certified_bind(pattern, lexical);
                } else {
                    self.emit(if lexical {
                        Step::DeclInit {
                            pattern: pattern.clone(),
                        }
                    } else {
                        Step::Destructure {
                            pattern: pattern.clone(),
                        }
                    });
                    self.emit(Step::Pop);
                }
            }
            BindingPattern::Array(elements) => {
                self.emit(Step::DestructureBegin);
                let end_label = self.new_label();
                for element in elements {
                    match element {
                        ArrayBindingElement::Hole => {
                            self.emit_destructure_next();
                            self.emit(Step::Pop);
                        }
                        ArrayBindingElement::Element(element) => {
                            self.emit_destructure_next();
                            bind(self, element)?;
                        }
                        ArrayBindingElement::Rest(element) => {
                            self.emit(Step::DestructureRest);
                            bind(self, element)?;
                            self.place(end_label);
                            return Ok(());
                        }
                    }
                }
                self.emit(Step::DestructureClose);
                self.place(end_label);
            }
            BindingPattern::Object(props) => {
                let mut excluded: Vec<crux::property::PropertyKey> = Vec::new();
                self.emit(Step::DestructureObjCoercible);
                for prop in props {
                    match prop {
                        syntax::ast::ObjectBindingProperty::Property { key, element, .. } => {
                            match key {
                                PropertyName::Ident(id) => {
                                    let key = crux::property::PropertyKey::String(*id);
                                    self.emit(Step::DestructureObjKey { key: key.clone() });
                                    excluded.push(key);
                                }
                                PropertyName::Str(atom) => {
                                    let key = crux::property::PropertyKey::String(*atom);
                                    self.emit(Step::DestructureObjKey { key: key.clone() });
                                    excluded.push(key);
                                }
                                PropertyName::Number(n) => {
                                    let key = crux::property::PropertyKey::from_js_string(
                                        &crux::convert::to_string(&Value::Number(*n))?,
                                    );
                                    self.emit(Step::DestructureObjKey { key: key.clone() });
                                    excluded.push(key);
                                }
                                PropertyName::Computed(expr) => {
                                    self.compile_expr(expr)?;
                                    self.emit(Step::DestructureObjKeyComputed);
                                }
                            }
                            bind(self, element)?;
                        }
                        syntax::ast::ObjectBindingProperty::Rest(element) => {
                            self.emit(Step::DestructureObjRest {
                                excluded: excluded.clone(),
                            });
                            bind(self, element)?;
                        }
                    }
                }
                self.emit(Step::DestructureObjEnd);
            }
        }
        Ok(())
    }

    /// Compile a destructuring assignment pattern into steps (spec 13.15.5):
    /// the value is on top of the stack. Defaults and computed keys are
    /// compiled inline, so `yield`/`await` in them suspends the resumable
    /// body; member targets assign through references.
    fn compile_destructure_assign(&mut self, target: &Expr) -> Result<(), JsError> {
        match &target.kind {
            ExprKind::Array(lit) => {
                self.emit(Step::DestructureBegin);
                let end_label = self.new_label();
                for element in &lit.elements {
                    match element {
                        ArrayElement::Hole => {
                            self.emit_destructure_next();
                            self.emit(Step::Pop);
                        }
                        ArrayElement::Expr(expr) => {
                            let (inner, init) = unwrap_default(expr);
                            // A member target evaluates its reference before
                            // the iterator steps (spec 13.15.5.5 note).
                            if let Some(member) = destructure_member_target(inner) {
                                self.compile_member_reference(member)?;
                            }
                            self.emit_destructure_next();
                            self.compile_assign_value(inner, init)?;
                        }
                        ArrayElement::Spread(expr) => {
                            // The rest target's reference is evaluated before
                            // the remaining values are collected (spec
                            // 13.15.5.5); a `yield`/`await` in a computed key
                            // suspends here.
                            if let Some(member) = destructure_member_target(expr) {
                                self.compile_member_reference(member)?;
                            }
                            self.emit(Step::DestructureRest);
                            self.compile_assign_value(expr, None)?;
                            self.place(end_label);
                            return Ok(());
                        }
                    }
                }
                self.emit(Step::DestructureClose);
                self.place(end_label);
                Ok(())
            }
            ExprKind::Object(lit) => {
                let mut excluded: Vec<crux::property::PropertyKey> = Vec::new();
                self.emit(Step::DestructureObjCoercible);
                for prop in &lit.props {
                    match prop {
                        ObjectProperty::Init { key, value, .. } => {
                            let (inner, init) = unwrap_default(value);
                            // KeyedDestructuringAssignmentEvaluation (spec
                            // 13.15.5.6): the pattern's computed PropertyName
                            // evaluates (and is converted) before the target
                            // reference, whose own computed key conversion is
                            // deferred to the write — but the property READ
                            // runs after the target reference.
                            if let PropertyName::Computed(expr) = key {
                                self.compile_expr(expr)?;
                                self.emit(Step::ObjectKeyToPropertyKey);
                                self.emit(Step::DestructureObjKeyStore);
                            }
                            if let Some(member) = destructure_member_target(inner) {
                                self.compile_member_reference(member)?;
                            }
                            match key {
                                PropertyName::Ident(id) => {
                                    let key = crux::property::PropertyKey::String(*id);
                                    self.emit(Step::DestructureObjKey { key: key.clone() });
                                    excluded.push(key);
                                }
                                PropertyName::Str(atom) => {
                                    let key = crux::property::PropertyKey::String(*atom);
                                    self.emit(Step::DestructureObjKey { key: key.clone() });
                                    excluded.push(key);
                                }
                                PropertyName::Number(n) => {
                                    let key = crux::property::PropertyKey::from_js_string(
                                        &crux::convert::to_string(&Value::Number(*n))?,
                                    );
                                    self.emit(Step::DestructureObjKey { key: key.clone() });
                                    excluded.push(key);
                                }
                                PropertyName::Computed(_) => {
                                    self.emit(Step::DestructureObjKeyGet);
                                }
                            }
                            self.compile_assign_value(inner, init)?;
                        }
                        ObjectProperty::Spread(expr) => {
                            // The rest target's reference is evaluated before
                            // the rest object is collected (mirroring the
                            // array-pattern case above; the tree-walker
                            // evaluates it after CopyDataProperties, but the
                            // stack protocol needs the base below the value).
                            if let Some(member) = destructure_member_target(expr) {
                                self.compile_member_reference(member)?;
                            }
                            self.emit(Step::DestructureObjRest {
                                excluded: excluded.clone(),
                            });
                            self.compile_assign_value(expr, None)?;
                        }
                        _ => {
                            return Err(JsError::new(
                                ErrorKind::SyntaxError,
                                "Invalid destructuring assignment target".into(),
                            ));
                        }
                    }
                }
                self.emit(Step::DestructureObjEnd);
                Ok(())
            }
            ExprKind::Paren(inner) => self.compile_destructure_assign(inner),
            _ => Err(JsError::new(
                ErrorKind::SyntaxError,
                "Invalid destructuring assignment target".into(),
            )),
        }
    }

    /// Assign the value on top of the stack to an element target, applying
    /// the default when it is undefined (spec 13.15.5.5). Nested patterns
    /// recurse; member targets consume the pre-compiled reference below the
    /// value.
    fn compile_assign_value(&mut self, inner: &Expr, init: Option<&Expr>) -> Result<(), JsError> {
        match &inner.kind {
            ExprKind::Array(_) | ExprKind::Object(_) => {
                if let Some(init) = init {
                    let use_default = self.new_label();
                    let after = self.new_label();
                    self.emit_destructure_undef(use_default);
                    self.compile_destructure_assign(inner)?;
                    self.jump(after);
                    self.place(use_default);
                    self.compile_expr(init)?;
                    self.compile_destructure_assign(inner)?;
                    self.place(after);
                } else {
                    self.compile_destructure_assign(inner)?;
                }
                Ok(())
            }
            ExprKind::Ident(id) => {
                if let Some(init) = init {
                    let use_default = self.new_label();
                    let after = self.new_label();
                    let set_name = crate::function::is_anonymous_function_definition(init);
                    self.emit_destructure_undef(use_default);
                    if set_name {
                        // NamedEvaluation (spec 13.15.5.5): a default that
                        // is an anonymous function definition names it after
                        // the binding.
                        self.emit(Step::SetFunctionName { name: *id });
                    }
                    self.emit_certified_assign_store(*id);
                    self.jump(after);
                    self.place(use_default);
                    self.compile_expr(init)?;
                    if set_name {
                        self.emit(Step::SetFunctionName { name: *id });
                    }
                    self.emit_certified_assign_store(*id);
                    self.place(after);
                } else {
                    self.emit_certified_assign_store(*id);
                }
                Ok(())
            }
            ExprKind::Member(member) => {
                if let Some(init) = init {
                    let use_default = self.new_label();
                    let after = self.new_label();
                    self.emit_destructure_undef(use_default);
                    self.emit_member_assign(member)?;
                    self.emit(Step::Pop);
                    self.jump(after);
                    self.place(use_default);
                    self.compile_expr(init)?;
                    self.emit_member_assign(member)?;
                    self.emit(Step::Pop);
                    self.place(after);
                } else {
                    self.emit_member_assign(member)?;
                    self.emit(Step::Pop);
                }
                Ok(())
            }
            ExprKind::Paren(inner) => self.compile_assign_value(inner, init),
            _ => Err(JsError::new(
                ErrorKind::SyntaxError,
                "Invalid destructuring assignment target".into(),
            )),
        }
    }

    /// The reference parts of a member target: the base (and computed key)
    /// are pushed for the later `AssignMember*` step (spec 13.15.5.5: the
    /// reference is evaluated before the iterator steps).
    fn compile_member_reference(
        &mut self,
        member: &syntax::ast::MemberExpr,
    ) -> Result<(), JsError> {
        if matches!(member.object.kind, ExprKind::Super) {
            self.emit(Step::GetSuperBase);
            if let MemberProperty::Computed(key) = &member.property {
                self.compile_expr(key)?;
            }
            return Ok(());
        }
        self.compile_expr(&member.object)?;
        if let MemberProperty::Computed(key) = &member.property {
            self.compile_expr(key)?;
        }
        Ok(())
    }

    /// The `AssignMember*`/`AssignSuper*`/`AssignPrivate` step consuming the
    /// pre-compiled reference and the value on top of the stack. A `super.x`
    /// base from `compile_member_reference` is the prototype, not the receiver:
    /// the write must run `Set(base, key, value, this)` so an accessor's
    /// `this` is the instance (spec 13.15.5.5 sends the value through the
    /// reference's PutValue, which for super carries the this-binding).
    fn emit_member_assign(&mut self, member: &syntax::ast::MemberExpr) -> Result<(), JsError> {
        let is_super = matches!(member.object.kind, ExprKind::Super);
        match &member.property {
            MemberProperty::Name(name) => {
                if is_super {
                    self.emit(Step::AssignSuperName {
                        name: *name,
                        op: AssignOp::Assign,
                    });
                } else {
                    self.emit(Step::AssignMemberName {
                        name: *name,
                        op: AssignOp::Assign,
                    });
                }
            }
            MemberProperty::Computed(_) => {
                if is_super {
                    self.emit(Step::AssignSuperComputed {
                        op: AssignOp::Assign,
                    });
                } else {
                    self.emit(Step::AssignMemberComputed {
                        op: AssignOp::Assign,
                    });
                }
            }
            MemberProperty::Private(atom) => {
                self.emit(Step::AssignPrivate {
                    atom: *atom,
                    op: AssignOp::Assign,
                });
            }
        }
        Ok(())
    }

    /// `&&=`, `||=`, `??=` on a member/super/private target (spec 13.15.4-6):
    /// resolve the reference (base consumed), read the old value, test it,
    /// short-circuit with the old value as the expression result, or evaluate
    /// the RHS and assign. The reference lives on the var-reference stack, so
    /// both paths leave exactly one value.
    fn compile_logical_assign(
        &mut self,
        member: &syntax::ast::MemberExpr,
        op: &AssignOp,
        value: &Expr,
    ) -> Result<(), JsError> {
        let end_label = self.new_label();
        let short_label = self.new_label();
        if matches!(member.object.kind, ExprKind::Super) {
            match &member.property {
                MemberProperty::Name(name) => {
                    self.emit(Step::ResolveSuperRefName { name: *name });
                }
                MemberProperty::Computed(key) => {
                    // GetSuperBase runs the this-binding check before the key
                    // evaluates (spec 13.3.7.1); the base copy it leaves is
                    // consumed by ResolveSuperRefComputed.
                    self.emit(Step::GetSuperBase);
                    self.compile_expr(key)?;
                    self.emit(Step::ResolveSuperRefComputed);
                }
                MemberProperty::Private(_) => {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "super.#x is a syntax error".into(),
                    ));
                }
            }
        } else {
            self.compile_expr(&member.object)?;
            match &member.property {
                MemberProperty::Name(name) => {
                    self.emit(Step::ResolveMemberRefName { name: *name });
                }
                MemberProperty::Computed(key) => {
                    self.compile_expr(key)?;
                    self.emit(Step::ResolveMemberRefComputed);
                }
                MemberProperty::Private(atom) => {
                    self.emit(Step::ResolvePrivateRef { atom: *atom });
                }
            }
        }
        self.emit(Step::GetVarReference);
        match op {
            AssignOp::AndAssign => self.jump_if_false_keep(short_label),
            AssignOp::OrAssign => self.jump_if_true_keep(short_label),
            _ => self.jump_if_not_nullish_keep(short_label),
        }
        // The write path: the Keep re-pushed the old value — discard it,
        // evaluate the RHS, assign through the pre-resolved reference.
        self.emit(Step::Pop);
        self.compile_expr(value)?;
        self.emit(Step::PutVarReference);
        self.jump(end_label);
        // The short-circuit path: the Keep re-pushed the old value as the
        // expression result; drop the reference.
        self.place(short_label);
        self.emit(Step::PopVarReference);
        self.place(end_label);
        Ok(())
    }

    fn compile_member_assign(
        &mut self,
        member: &syntax::ast::MemberExpr,
        op: &AssignOp,
        value: &Expr,
    ) -> Result<(), JsError> {
        if matches!(
            op,
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign
        ) {
            return self.compile_logical_assign(member, op, value);
        }
        if matches!(member.object.kind, ExprKind::Super) {
            // super.x = v / super[x] = v
            self.emit(Step::GetSuperBase);
            match &member.property {
                MemberProperty::Name(name) => {
                    let needs_old = matches!(
                        op,
                        AssignOp::AddAssign
                            | AssignOp::SubAssign
                            | AssignOp::MulAssign
                            | AssignOp::DivAssign
                            | AssignOp::RemAssign
                            | AssignOp::ExpAssign
                            | AssignOp::LeftShiftAssign
                            | AssignOp::RightShiftAssign
                            | AssignOp::UnsignedRightShiftAssign
                            | AssignOp::BitAndAssign
                            | AssignOp::BitXorAssign
                            | AssignOp::BitOrAssign
                    );
                    if needs_old {
                        self.emit(Step::Dup);
                        self.emit(Step::GetSuperName { name: *name });
                    }
                    self.compile_expr(value)?;
                    self.emit(Step::AssignSuperName {
                        name: *name,
                        op: *op,
                    });
                }
                MemberProperty::Computed(key) => {
                    self.compile_expr(key)?;
                    let needs_old = matches!(
                        op,
                        AssignOp::AddAssign
                            | AssignOp::SubAssign
                            | AssignOp::MulAssign
                            | AssignOp::DivAssign
                            | AssignOp::RemAssign
                            | AssignOp::ExpAssign
                            | AssignOp::LeftShiftAssign
                            | AssignOp::RightShiftAssign
                            | AssignOp::UnsignedRightShiftAssign
                            | AssignOp::BitAndAssign
                            | AssignOp::BitXorAssign
                            | AssignOp::BitOrAssign
                    );
                    if needs_old {
                        self.emit(Step::Dup2);
                        self.emit(Step::GetSuperComputedKeep);
                    }
                    self.compile_expr(value)?;
                    self.emit(Step::AssignSuperComputed { op: *op });
                }
                MemberProperty::Private(_) => {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "super.#x is a syntax error".into(),
                    ));
                }
            }
            return Ok(());
        }
        match &member.property {
            MemberProperty::Name(name) => {
                // Cut 35 slice 30: detect `this.name = value` in constructor
                // bodies to collect property patterns for store-cache pre-warm.
                // (`this` parses to `ExprKind::This`, a distinct variant — the
                // pattern cache silently never fired until the This match; the
                // B5.4 presize and the store-cache pre-warm it feeds were
                // dead.)
                if matches!(op, AssignOp::Assign)
                    && matches!(member.object.kind, ExprKind::This)
                    && self.scope.as_ref().is_some_and(|s| s.this_slot.is_some())
                {
                    let (count, arr) = &mut self.this_writes;
                    if *count < 4 {
                        arr[*count] = *name;
                        *count += 1;
                    }
                }
                self.compile_expr(&member.object)?;
                let needs_old = is_compound_assign(op);
                if needs_old {
                    self.emit(Step::Dup);
                    self.emit(Step::GetMemberName { name: *name });
                }
                self.compile_expr(value)?;
                self.emit(Step::AssignMemberName {
                    name: *name,
                    op: *op,
                });
            }
            MemberProperty::Computed(key) => {
                self.compile_expr(&member.object)?;
                self.compile_expr(key)?;
                if is_compound_assign(op) {
                    // An Object/Function key's ToPropertyKey runs once, after
                    // the nullish check, with the converted key shared by the
                    // read and the write (spec 13.15.4 step 2.c); a primitive
                    // key's conversion is pure and repeatable, so it stays
                    // raw for the write.
                    self.emit(Step::Dup2);
                    self.emit(Step::GetMemberComputedKeep);
                }
                self.compile_expr(value)?;
                self.emit(Step::AssignMemberComputed { op: *op });
            }
            MemberProperty::Private(atom) => {
                self.compile_expr(&member.object)?;
                self.compile_expr(value)?;
                self.emit(Step::AssignPrivate {
                    atom: *atom,
                    op: *op,
                });
            }
        }
        Ok(())
    }

    /// Gap-close M6 slice 3: whether a member read compiles to the hoisted
    /// length. Inside the fast copy of a hoisted `for (…; K <op> RECV.length;
    /// …)` loop, a `RECV.length` read whose receiver resolves to the exact
    /// slot the guard probed lowers to a plain `LoadLocal` of the hidden
    /// slot — the probe verified the IntegerIndexed/no-own-`length` receiver
    /// and the loop's body purity (no calls, no RECV writes) makes the length
    /// loop-invariant, so the per-iteration member read and the slot agree.
    /// Emits the load and returns true; false leaves the member path to run
    /// (a shadowing declaration of the name resolves to a different slot and
    /// must keep the member read).
    fn try_hoisted_length_read(&mut self, member: &syntax::ast::MemberExpr) -> bool {
        let Some((recv_slot, hoist_slot)) = self.hoisted_length else {
            return false;
        };
        if member.optional || matches!(member.object.kind, ExprKind::Super) {
            return false;
        }
        let syntax::ast::MemberProperty::Name(prop) = &member.property else {
            return false;
        };
        if *prop != Self::length_atom() {
            return false;
        }
        let mut object = &member.object;
        while let ExprKind::Paren(inner) = &object.kind {
            object = inner;
        }
        let ExprKind::Ident(name) = &object.kind else {
            return false;
        };
        if !matches!(self.binding(*name), BindingLoc::Slot(slot) if slot == recv_slot) {
            return false;
        }
        self.emit(Step::LoadLocal { slot: hoist_slot });
        true
    }

    /// LICM slice: whether a member read compiles to a hoisted hidden slot.
    /// Inside the fast copy of a hoisted member-read loop, a `RECV.name` read
    /// whose receiver resolves to the exact slot the guard probed, for the
    /// exact name, lowers to a plain `LoadLocal` of the hidden slot — the
    /// guard verified the receiver's own data property and the loop's operand
    /// purity, so the value is loop-invariant. Matching by RESOLVED slot (not
    /// name) keeps a shadowing declaration on the member path.
    fn try_hoisted_member_read(&mut self, member: &syntax::ast::MemberExpr) -> bool {
        if member.optional || matches!(member.object.kind, ExprKind::Super) {
            return false;
        }
        let syntax::ast::MemberProperty::Name(prop) = &member.property else {
            return false;
        };
        let mut object = &member.object;
        while let ExprKind::Paren(inner) = &object.kind {
            object = inner;
        }
        let ExprKind::Ident(name) = &object.kind else {
            return false;
        };
        let BindingLoc::Slot(slot) = self.binding(*name) else {
            return false;
        };
        let Some(hoist_slot) = self.hoisted_members.as_ref().and_then(|guards| {
            guards
                .iter()
                .find(|(recv_slot, read_name, _, _)| *recv_slot == slot && read_name == prop)
                .map(|(_, _, hoist_slot, _)| *hoist_slot)
        }) else {
            return false;
        };
        self.emit(Step::LoadLocal { slot: hoist_slot });
        true
    }

    /// Whether a member read compiles to a constant because its receiver is a
    /// literal whose shape is statically known: `[k].length` and
    /// `({ a: expr }).a` never build the literal, they push the folded value.
    /// The literal is this read's receiver and nothing else observes it, so
    /// the own data property (or element count) is exact; every element and
    /// property value expression is still compiled, in order, so its side
    /// effects and abrupt completions are preserved. Spreads, computed keys,
    /// accessors/methods, `__proto__`, and a missing key all leave the
    /// receiver on the ordinary member path.
    fn try_literal_member_fold(
        &mut self,
        member: &syntax::ast::MemberExpr,
    ) -> Result<bool, JsError> {
        if member.optional || matches!(member.object.kind, ExprKind::Super) {
            return Ok(false);
        }
        let syntax::ast::MemberProperty::Name(prop) = &member.property else {
            return Ok(false);
        };
        let mut object = &member.object;
        while let ExprKind::Paren(inner) = &object.kind {
            object = inner;
        }
        match &object.kind {
            ExprKind::Array(literal) => self.fold_array_length(literal, *prop),
            ExprKind::Object(literal) => self.fold_object_property(literal, *prop),
            _ => Ok(false),
        }
    }

    /// `[el, …].length` lowers to the static element count (holes count, a
    /// trailing comma does not — `elements` already encodes both). A spread
    /// makes the length dynamic, so the whole literal stays on the member
    /// path; an element expression is still compiled and popped for its side
    /// effects.
    fn fold_array_length(
        &mut self,
        literal: &syntax::ast::ArrayLiteral,
        prop: crux::AtomId,
    ) -> Result<bool, JsError> {
        if prop != Self::length_atom() {
            return Ok(false);
        }
        if literal
            .elements
            .iter()
            .any(|element| matches!(element, ArrayElement::Spread(_)))
        {
            return Ok(false);
        }
        for element in &literal.elements {
            if let ArrayElement::Expr(expr) = element {
                self.compile_expr(expr)?;
                self.emit(Step::Pop);
            }
        }
        self.emit(Step::Push(Value::Number(literal.elements.len() as f64)));
        Ok(true)
    }

    /// `({ a: expr, … }).a` lowers to the value of `a`'s LAST data init
    /// (duplicate keys: the later define wins). Every property value is still
    /// compiled in source order, so getters in the values, calls, and throws
    /// all still run; only the non-selected results are popped. An anonymous
    /// function definition as the selected value would lose its inferred
    /// `.name`, so it keeps the literal.
    fn fold_object_property(
        &mut self,
        literal: &ObjectLiteral,
        prop: crux::AtomId,
    ) -> Result<bool, JsError> {
        let mut kept: Option<usize> = None;
        for (index, property) in literal.props.iter().enumerate() {
            let ObjectProperty::Init { key, .. } = property else {
                return Ok(false);
            };
            let Some(id) = Self::static_property_atom(key)? else {
                return Ok(false);
            };
            // `__proto__: v` sets the prototype (spec 13.2.5.5) rather than a
            // data property, so the literal's shape is not what it looks like.
            if id == crux::proto_atom() {
                return Ok(false);
            }
            if id == prop {
                kept = Some(index);
            }
        }
        let Some(kept) = kept else {
            return Ok(false);
        };
        let ObjectProperty::Init { value, .. } = &literal.props[kept] else {
            unreachable!("the scan above rejected non-Init props")
        };
        if crate::function::is_anonymous_function_definition(value) {
            return Ok(false);
        }
        for (index, property) in literal.props.iter().enumerate() {
            let ObjectProperty::Init { value, .. } = property else {
                unreachable!("the scan above rejected non-Init props")
            };
            self.compile_expr(value)?;
            if index != kept {
                self.emit(Step::Pop);
            }
        }
        Ok(true)
    }

    /// The interned atom for a static object-literal key (`None` for a
    /// computed key, which the fold cannot resolve). Mirrors the interning
    /// `compile_object` does per key so `{1: x}` and `{"1": x}` collide.
    fn static_property_atom(key: &PropertyName) -> Result<Option<crux::AtomId>, JsError> {
        match key {
            PropertyName::Ident(id) => Ok(Some(*id)),
            PropertyName::Str(atom) => Ok(Some(*atom)),
            PropertyName::Number(n) => Ok(Some(crux::intern(
                crux::convert::to_string(&Value::Number(*n))?.as_slice(),
            ))),
            PropertyName::Computed(_) => Ok(None),
        }
    }

    fn compile_member(&mut self, member: &syntax::ast::MemberExpr) -> Result<(), JsError> {
        if self.try_hoisted_length_read(member) {
            return Ok(());
        }
        if self.try_hoisted_member_read(member) {
            return Ok(());
        }
        if self.try_literal_member_fold(member)? {
            return Ok(());
        }
        if matches!(member.object.kind, ExprKind::Super) {
            match &member.property {
                MemberProperty::Name(name) => {
                    self.emit(Step::GetSuperBase);
                    self.emit(Step::GetSuperName { name: *name });
                }
                MemberProperty::Computed(key) => {
                    // this-binding check, key expression, then
                    // GetSuperKeyComputed fetches the base and only then
                    // converts the key (spec 13.3.7.1 step 2 / 13.3.7.3).
                    self.emit(Step::SuperThisCheck);
                    self.compile_expr(key)?;
                    self.emit(Step::GetSuperKeyComputed);
                }
                MemberProperty::Private(_) => {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "super.#x is a syntax error".into(),
                    ));
                }
            }
            return Ok(());
        }
        if member.optional {
            let short = self.new_label();
            let end = self.new_label();
            self.compile_expr(&member.object)?;
            self.emit(Step::Dup);
            self.jump_if_nullish_keep(short);
            self.compile_member_property_guarded(member)?;
            self.jump(end);
            self.place(short);
            self.emit(Step::Pop);
            self.emit(Step::Pop);
            self.emit(Step::Push(Value::Undefined));
            // The rest of the chain (keys, args, links) is skipped.
            self.emit(Step::SetChainShort);
            self.place(end);
        } else {
            self.compile_expr(&member.object)?;
            self.compile_member_property_guarded(member)?;
        }
        Ok(())
    }

    fn compile_member_property(&mut self, member: &syntax::ast::MemberExpr) -> Result<(), JsError> {
        match &member.property {
            MemberProperty::Name(name) => {
                self.emit(Step::GetMemberName { name: *name });
            }
            MemberProperty::Computed(key) => {
                self.compile_expr(key)?;
                self.emit(Step::GetMemberComputed);
            }
            MemberProperty::Private(atom) => {
                self.emit(Step::GetPrivate { atom: *atom });
            }
        }
        Ok(())
    }

    /// Compile call arguments. Returns the argument layout: `Some(argc)` when
    /// the plain (non-spread) arguments were pushed onto the value stack
    /// (the `CallFast`/`ConstructFast` form), `None` when they went into the
    /// VM's argument vector (`ArgsBase` + `ArgsPush`/`ArgsSpread`, the
    /// `Call`/`Construct`/`SuperCall` form). `allow_fast` is false when the
    /// consumer needs the vector form regardless (super calls).
    fn compile_arguments(
        &mut self,
        args: &[Argument],
        allow_fast: bool,
    ) -> Result<Option<usize>, JsError> {
        if allow_fast
            && args.len() <= FAST_CALL_MAX_ARGS
            && args.iter().all(|a| matches!(a, Argument::Expr(_)))
        {
            for argument in args {
                if let Argument::Expr(expr) = argument {
                    self.compile_expr(expr)?;
                }
            }
            return Ok(Some(args.len()));
        }
        self.emit(Step::ArgsBase);
        for argument in args {
            match argument {
                Argument::Expr(expr) => {
                    self.compile_expr(expr)?;
                    self.emit(Step::ArgsPush);
                }
                Argument::Spread(expr) => {
                    self.compile_expr(expr)?;
                    self.emit(Step::ArgsSpread);
                }
            }
        }
        Ok(None)
    }

    /// Whether evaluating `callee` (then calling or constructing it) is a sync
    /// point for a certified script — see [`script_slots_expr_allows`].
    fn script_sync_point(&self, callee: &Expr) -> bool {
        let (Some(certified), Some(var_certs), Some(scope)) = (
            self.script_certified.as_ref(),
            self.script_var_certs.as_ref(),
            self.scope.as_ref(),
        ) else {
            return false;
        };
        // A callee the analysis proved global-blind cannot see the slots.
        if script_call_is_certified(callee, certified, var_certs) {
            return false;
        }
        // Nothing to sync when the script declares no slot vars.
        !scope.slots.is_empty()
    }

    /// Flush every slot the script assigns back to the global object: the
    /// compiler's side of a sync point (a call that may read or write a declared
    /// name through the global). An unassigned name is left alone — its slot only
    /// mirrors what the prologue loaded, and writing a read-only global (e.g.
    /// `Infinity`) would throw. Inside a loop that contains a sync point the
    /// flush is narrowed to the names the loop assigns (`begin_loop_sync`).
    fn emit_script_global_flush(&mut self) {
        let pairs: Vec<(usize, crux::AtomId)> = {
            let (Some(assigned), Some(scope)) =
                (self.script_assigned.as_ref(), self.scope.as_ref())
            else {
                return;
            };
            let only = self.script_flush_only.as_ref();
            let mut pairs: Vec<(usize, crux::AtomId)> = scope
                .slots
                .iter()
                .filter(|(name, _)| {
                    assigned.contains(name) && only.is_none_or(|o| o.contains(name))
                })
                .map(|(name, slot)| (*slot, *name))
                .collect();
            pairs.sort_unstable();
            pairs
        };
        if !pairs.is_empty() {
            self.emit(Step::ScriptGlobalFlush {
                pairs: pairs.into_boxed_slice(),
            });
        }
    }

    /// Reload every declared slot from the global object: the callee may have
    /// assigned any declared name (an unassigned one included), so the slots are
    /// potentially stale after a sync point.
    fn emit_script_global_reload(&mut self) {
        let pairs = self.script_slot_pairs();
        if !pairs.is_empty() {
            self.emit(Step::ScriptGlobalReload {
                pairs: pairs.into_boxed_slice(),
            });
        }
    }

    /// The certified script's declared names and their frame slots, in slot
    /// order (a deterministic step order across runs).
    fn script_slot_pairs(&self) -> Vec<(usize, crux::AtomId)> {
        let Some(scope) = self.scope.as_ref() else {
            return Vec::new();
        };
        let mut pairs: Vec<(usize, crux::AtomId)> = scope
            .slots
            .iter()
            .map(|(name, slot)| (*slot, *name))
            .collect();
        pairs.sort_unstable();
        pairs
    }

    /// Narrow the loop's in-loop flush: a loop that can reach a sync point
    /// flushes the whole assigned set once before it, after which every slot
    /// agrees with its global, and only the names the loop itself assigns can
    /// go stale (each sync's reload restores the agreement for all of them).
    /// Returns the enclosing narrow set to hand back to `end_loop_sync`; `None`
    /// when the loop owes nothing (no frame, no call, or not a certified
    /// script).
    fn begin_loop_sync(&mut self, stmt: &Stmt) -> Option<Option<HashSet<crux::AtomId>>> {
        if self
            .scope
            .as_ref()
            .is_none_or(|scope| scope.slots.is_empty())
            || self.script_assigned.is_none()
            || !stmt_may_call(stmt)
        {
            return None;
        }
        let mut narrowed = HashSet::new();
        collect_assigned_stmt(stmt, &mut narrowed);
        let saved = self.script_flush_only.clone();
        // Flush what the enclosing region still owes, at the width it has
        // there, then suppose only this loop's own assignments from here on.
        self.emit_script_global_flush();
        self.script_flush_only = Some(match &saved {
            // An inner loop can still dirty a name its enclosing loop tracks.
            Some(outer) => outer.union(&narrowed).cloned().collect(),
            None => narrowed,
        });
        Some(saved)
    }

    fn end_loop_sync(&mut self, saved: Option<Option<HashSet<crux::AtomId>>>) {
        if let Some(saved) = saved {
            self.script_flush_only = saved;
        }
    }

    fn compile_call(&mut self, call: &syntax::ast::CallExpr) -> Result<(), JsError> {
        // A tail-position call: every load below (callee, keys, args) is NOT
        // the tail call itself; the final call step re-checks the flag.
        let tail = self.tail;
        self.tail = false;
        // The site this call publishes for the frame it runs in: for a plain
        // call whose callee is a *named* member access it is the property token
        // (`o.m()` is at the column of `m`), and for every other shape the call
        // expression's own start.
        let site = call_site(call);
        if matches!(call.callee.kind, ExprKind::Super) {
            self.emit(Step::PushSuperCtor);
            self.compile_arguments(&call.args, false)?;
            self.emit(Step::SuperCall);
            return Ok(());
        }
        if let ExprKind::Member(member) = &call.callee.kind {
            if matches!(member.object.kind, ExprKind::Super) {
                // super.m(args): this value first, then the method. A
                // computed key evaluates before the base is read (spec
                // 13.3.7.1).
                self.emit(Step::ThisValue);
                match &member.property {
                    MemberProperty::Name(name) => {
                        self.emit(Step::GetSuperBase);
                        self.emit(Step::GetSuperName { name: *name });
                    }
                    MemberProperty::Computed(key) => {
                        self.compile_expr(key)?;
                        self.emit(Step::GetSuperKeyComputed);
                    }
                    MemberProperty::Private(_) => {
                        return Err(JsError::new(
                            ErrorKind::SyntaxError,
                            "super.#m() is a syntax error".into(),
                        ));
                    }
                }
                if call.optional {
                    self.compile_optional_call_tail(&call.args, site)?;
                } else {
                    match self.compile_arguments(&call.args, true)? {
                        Some(argc) => self.emit(Step::CallFast {
                            argc: argc as u8,
                            direct_eval: false,
                            span: site,
                        }),
                        None => self.emit(Step::Call {
                            direct_eval: false,
                            span: site,
                        }),
                    }
                }
                return Ok(());
            }
            // obj.m(args)
            if self.try_compile_apply_call(member, call, tail)? {
                return Ok(());
            }
            if self.try_compile_intrinsic(member, call, tail)? {
                return Ok(());
            }
            self.compile_expr(&member.object)?;
            self.emit(Step::Dup);
            if member.optional {
                // `?.` on the member: a nullish object short-circuits the
                // whole chain — the property access and the call are skipped.
                let short = self.new_label();
                let end = self.new_label();
                self.jump_if_nullish_keep(short);
                // The keep consumed the dup'd object on the fall-through;
                // re-dup so the property read leaves the base for `this`.
                self.emit(Step::Dup);
                self.compile_member_property_guarded(member)?;
                if call.optional {
                    self.compile_optional_call_tail(&call.args, site)?;
                } else {
                    self.compile_call_args_guarded(&call.args, false, site)?;
                }
                self.jump(end);
                self.place(short);
                self.emit(Step::Pop);
                self.emit(Step::Pop);
                self.emit(Step::Push(Value::Undefined));
                self.emit(Step::SetChainShort);
                self.place(end);
            } else {
                self.compile_member_property_guarded(member)?;
                if call.optional {
                    // The callee is on top: nullish → undefined.
                    self.compile_optional_call_tail(&call.args, site)?;
                } else {
                    // The member chain may still have short-circuited
                    // upstream (`a?.b.m(args)`): skip the argument
                    // evaluation and call.
                    self.tail = tail;
                    self.compile_call_args_guarded(&call.args, false, site)?;
                }
            }
            return Ok(());
        }
        // A plain callee. Parentheses are transparent to references (spec
        // 13.4.3: `(a.b)()` calls with the base object as `this`), but an
        // optional chain inside the parens terminates there — the nullish
        // result is a value, so the call still runs (and throws a TypeError
        // on `undefined`).
        let mut callee = &call.callee;
        while let ExprKind::Paren(inner) = &callee.kind {
            callee = inner;
        }
        if let ExprKind::Member(member) = &callee.kind
            && !matches!(member.object.kind, ExprKind::Super)
        {
            self.compile_expr(&member.object)?;
            self.emit(Step::Dup);
            if member.optional {
                let short = self.new_label();
                let end = self.new_label();
                self.jump_if_nullish_keep(short);
                self.emit(Step::Dup);
                self.compile_member_property_guarded(member)?;
                self.jump(end);
                self.place(short);
                self.emit(Step::Pop);
                self.emit(Step::Pop);
                // this + callee both `undefined`: the call runs on the value
                // the chain produced (spec — the chain ended at the paren).
                self.emit(Step::Push(Value::Undefined));
                self.emit(Step::Push(Value::Undefined));
                self.place(end);
            } else {
                self.compile_member_property_guarded(member)?;
            }
            self.emit(Step::ClearChainShort);
            if call.optional {
                self.compile_optional_call_tail(&call.args, site)?;
            } else {
                self.tail = tail;
                self.compile_call_args_guarded(&call.args, false, site)?;
            }
            return Ok(());
        }
        // Parentheses are transparent to a reference: `(eval)(...)` is still a
        // direct eval (spec 13.4.3), so this looks through the paren-unwrapped
        // `callee`, not the raw `call.callee`.
        let direct_eval = matches!(
            callee.kind,
            ExprKind::Ident(id) if crux::lookup(id) == JsString::from_utf8("eval")
        );
        if self.with_depth > 0
            && let ExprKind::Ident(name) = &callee.kind
        {
            // A plain identifier callee under a `with`: the call's `this`
            // is the WithBaseObject of the environment that resolved it,
            // not `undefined` (spec 13.4.3 step 4.b).
            self.emit(Step::ResolveVarIdent { name: *name });
            self.emit(Step::GetVarReferenceThis);
            self.emit(Step::GetVarReference);
            if call.optional {
                self.compile_optional_call_tail(&call.args, site)?;
            } else {
                self.tail = tail;
                self.compile_call_args_guarded(&call.args, direct_eval, site)?;
            }
            self.emit(Step::PopVarReference);
            return Ok(());
        }
        // Cut 46: a tail call whose callee is the enclosing named function
        // expression's own name, resolving only through the (immutable)
        // self-binding scope — statically the running body itself. The call
        // compiles to `TailCallSelf`: the arguments only, no receiver/callee
        // push, and the handler rebinds the frame in place and re-enters the
        // body (no callee lookup, no context swap, no runtime round-trip).
        // Gated on the certified capture-free, arguments-free frame path —
        // those shapes re-create no per-call env, so the in-place rebind is
        // exactly what the frame replacement would do. The `Env` binding
        // check excludes any shadowing param/local/captured/global binding;
        // `binding` returns `Env` for the self-binding because the scan
        // never sees the named expression's own scope.
        if tail
            && let ExprKind::Ident(name) = &callee.kind
            && self.named_expression
            && self.function_name == Some(*name)
            && self
                .scope
                .as_ref()
                .is_some_and(|s| s.context_names.is_empty())
            && self
                .scope
                .as_ref()
                .is_some_and(|s| s.arguments_slot.is_none())
            && matches!(self.binding(*name), BindingLoc::Env)
            && !call.optional
            && self.chain_depth == 0
        {
            let saved = self.tail;
            self.tail = false; // the arguments are never in tail position
            match self.compile_arguments(&call.args, true)? {
                Some(argc) => {
                    self.tail = saved;
                    self.emit(Step::TailCallSelf { argc: argc as u8 });
                }
                None => {
                    // Cut 51: the vector form (a spread or more than
                    // `FAST_CALL_MAX_ARGS` plain arguments) —
                    // `compile_arguments` already built the argument vector;
                    // the jump rebinds the frame from it.
                    self.tail = saved;
                    self.emit(Step::TailCallSelfVector);
                }
            }
            return Ok(());
        }
        // Cut 47: the same shape in a body that is NOT a named expression —
        // a top-level or enclosing function declaration whose own name
        // resolves through the global/outer env, where it COULD have been
        // reassigned. The receiver and callee are pushed and loaded normally
        // (the machine code must see the resolved callee); the compiled step
        // compares it against the running closure and jumps to the body's
        // re-entry on a match, else runs the general `tail_call` helper.
        if tail
            && let ExprKind::Ident(name) = &callee.kind
            && !self.named_expression
            && self.function_name == Some(*name)
            && self
                .scope
                .as_ref()
                .is_some_and(|s| s.context_names.is_empty())
            && self
                .scope
                .as_ref()
                .is_some_and(|s| s.arguments_slot.is_none())
            && matches!(self.binding(*name), BindingLoc::Env)
            && !call.optional
            && self.chain_depth == 0
        {
            self.emit(Step::Push(Value::Undefined));
            self.compile_expr(&call.callee)?;
            let saved = self.tail;
            self.tail = false; // the arguments are never in tail position
            match self.compile_arguments(&call.args, true)? {
                Some(argc) => {
                    self.tail = saved;
                    self.emit(Step::TailCallSelfCheck { argc: argc as u8 });
                }
                None => {
                    // Cut 51: the vector form — `compile_arguments` already
                    // built the argument vector; the jump rebinds the frame
                    // from it after the identity check.
                    self.tail = saved;
                    self.emit(Step::TailCallSelfCheckVector);
                }
            }
            return Ok(());
        }
        // Cut 35 slice 2/4: a plain named callee with an undefined receiver
        // fuses the receiver push and the callee load into the call step (2
        // fewer dispatches per call in a hot loop). Requires no `?.` on the
        // call, no `with`, no `eval`, and no enclosing optional chain
        // (`chain_depth == 0` — the guard would be dead anyway, so there is
        // no short-circuit path to skip the call).
        //
        // The callee's GetValue (spec 13.4.3 step 2) moves after the
        // arguments (step 4): the handler reads the global cell / frame slot
        // once the args are on the stack. Unobservable for a declared var's
        // data property or a frame slot — except when an argument WRITES the
        // callee: a certified script's args can write a declared var only
        // directly, so a global callee (a certified function, never
        // assigned) is always safe, and a slot callee fuses only when no
        // argument expression assigns its name.
        if !call.optional
            && !direct_eval
            && !self.script_sync_pending
            && self.chain_depth == 0
            && let ExprKind::Ident(name) = &callee.kind
            && call.args.len() <= 2
            && call.args.iter().all(|a| matches!(a, Argument::Expr(_)))
        {
            let step =
                match self.binding(*name) {
                    // A global callee fuses only when its binding is never
                    // assigned anywhere in the script (its global value is then
                    // stable — the certified gate guarantees this on the frame
                    // path, and the assigned set covers the global-only path,
                    // including writes inside function bodies) and no argument
                    // can run arbitrary code (a builtin like
                    // `Object.defineProperty(globalThis, ...)` could rewrite the
                    // global callee).
                    BindingLoc::Global
                        if !self
                            .script_assigned
                            .as_ref()
                            .is_some_and(|assigned| assigned.contains(name))
                            && !call.args.iter().any(
                                |a| matches!(a, Argument::Expr(e) if expr_contains_call(e)),
                            ) =>
                    {
                        Some(Step::CallFastGlobal {
                            name: *name,
                            argc: call.args.len() as u8,
                            direct_eval: false,
                            span: call.span,
                        })
                    }
                    // A slot callee (certified-value var — frame path only): the
                    // slot read is side-effect-free, so the only ordering hazard
                    // is an argument that WRITES the slot, which a certified
                    // script's args can do only directly.
                    BindingLoc::Slot(slot)
                        if !call.args.iter().any(
                            |a| matches!(a, Argument::Expr(e) if expr_assigns_name(e, *name)),
                        ) =>
                    {
                        Some(Step::CallFastSlot {
                            slot,
                            argc: call.args.len() as u8,
                            span: call.span,
                        })
                    }
                    // A name the scope analysis left on the environment path —
                    // where a script global read from inside a function body
                    // lands. The callee read moves after the arguments, which
                    // is unobservable only when no argument can reassign the
                    // name or run code that could; a tail position keeps the
                    // existing tail-call path.
                    BindingLoc::Env
                        if !tail
                            && !call.args.iter().any(|a| {
                                matches!(a, Argument::Expr(e)
                                    if expr_assigns_name(e, *name) || expr_contains_call(e))
                            }) =>
                    {
                        Some(Step::CallFastIdent {
                            name: *name,
                            argc: call.args.len() as u8,
                            span: call.span,
                        })
                    }
                    _ => None,
                };
            if let Some(step) = step {
                for argument in &call.args {
                    if let Argument::Expr(expr) = argument {
                        self.compile_expr(expr)?;
                    }
                }
                self.tail = tail;
                if tail {
                    match step {
                        Step::CallFastGlobal { name, argc, .. } => {
                            self.emit(Step::TailCallFastGlobal { name, argc });
                        }
                        Step::CallFastSlot { slot, argc, .. } => {
                            self.emit(Step::TailCallFastSlot { slot, argc });
                        }
                        other => self.emit(other),
                    }
                } else {
                    self.emit(step);
                }
                return Ok(());
            }
        }
        self.emit(Step::Push(Value::Undefined));
        self.compile_expr(&call.callee)?;
        if call.optional {
            self.compile_optional_call_tail(&call.args, site)?;
        } else {
            // An upstream `?.` in the callee (`(a?.b)()`) skips the arguments.
            self.tail = tail;
            self.compile_call_args_guarded(&call.args, direct_eval, site)?;
        }
        Ok(())
    }

    /// Call-site recognition of `Function.prototype.apply`/`call` (perf.md
    /// "remaining apply floor"): `f.apply(x, arr)` / `f.call(x, ...)`
    /// compiles to the normal member read — a shadowed `apply`/`call`
    /// resolves onto the stack and is called normally — plus `Step::CallApply`,
    /// whose handler calls `f` directly when the resolved function is the
    /// realm's intrinsic (skipping the builtin dispatch, the per-call
    /// argument-list build, and the pooled-Vm round trip) and falls back to
    /// the general call otherwise. Only the fast form takes the step: all
    /// plain expressions, at most `FAST_CALL_MAX_ARGS` total arguments, no
    /// optional chain anywhere (an upstream `?.` guard would need the
    /// short-circuited argument skip), no tail position (a proper tail call
    /// of the resolved function would need a tail step), and an object
    /// without an internal optional chain.
    fn try_compile_apply_call(
        &mut self,
        member: &syntax::ast::MemberExpr,
        call: &syntax::ast::CallExpr,
        tail: bool,
    ) -> Result<bool, JsError> {
        // The rewritten call is still a call at `apply`/`call`, so it publishes
        // the same site a call with a named member callee does.
        // A certified script's sync point needs the flush between the arguments
        // and the call, which these fused shapes bypass — take the generic path.
        if self.script_sync_pending {
            return Ok(false);
        }
        let site = call_site(call);
        let mut kind = match &member.property {
            MemberProperty::Name(name) if crux::lookup(*name) == JsString::from_utf8("apply") => {
                ApplyKind::Apply
            }
            MemberProperty::Name(name) if crux::lookup(*name) == JsString::from_utf8("call") => {
                ApplyKind::Call
            }
            _ => return Ok(false),
        };
        if tail
            || member.optional
            || call.optional
            || self.chain_depth != 0
            || call.args.len() > FAST_CALL_MAX_ARGS
            || !call.args.iter().all(|a| matches!(a, Argument::Expr(_)))
            || expr_may_short_circuit(&member.object)
        {
            return Ok(false);
        }
        let own_arguments = kind == ApplyKind::Apply
            && self
                .scope
                .as_ref()
                .is_some_and(|scope| scope.deferred_arguments)
            && call.args.len() == 2
            && matches!(&call.args[1], Argument::Expr(expr) if is_arguments_ident(expr));
        if own_arguments {
            kind = ApplyKind::OwnArguments;
        }
        // `[..., f]` then `Dup` + the member read: `[..., f, apply/call]`
        // exactly as the general member call, so the resolved function (and
        // a shadowing own/prototype `apply`) is whatever the spec's GetValue
        // produces — the step compares it against the intrinsic.
        self.compile_expr(&member.object)?;
        self.emit(Step::Dup);
        self.compile_member_property_guarded(member)?;
        let argc = if own_arguments {
            // The `arguments` operand is not compiled: the handler forwards
            // the activation's own argument slice (the second operand is the
            // bare `arguments` reference the classification verified).
            if let Some(Argument::Expr(this_arg)) = call.args.first() {
                self.compile_expr(this_arg)?;
                1
            } else {
                0
            }
        } else {
            for argument in &call.args {
                if let Argument::Expr(expr) = argument {
                    self.compile_expr(expr)?;
                }
            }
            call.args.len() as u8
        };
        self.emit(Step::CallApply {
            argc,
            kind,
            span: site,
        });
        Ok(true)
    }

    /// Call-site recognition of the Stage-B `Math.<name>` intrinsics: a member
    /// call `x.<name>(a)` compiles to the normal member read — a shadowed
    /// `<name>`, a non-`Math` receiver or a patched accessor resolves onto the
    /// stack and is called normally — plus `Step::CallIntrinsic`, whose handler
    /// computes the operation when the resolved function is the realm's
    /// `%`-named intrinsic and the receiver/arguments allow it, falling back to
    /// the general call otherwise. Matching any recognized `<name>` is the
    /// `apply`/`call` discipline: the runtime identity check is the soundness
    /// gate, so a shadowed `<name>` simply takes the fallback.
    fn try_compile_intrinsic(
        &mut self,
        member: &syntax::ast::MemberExpr,
        call: &syntax::ast::CallExpr,
        tail: bool,
    ) -> Result<bool, JsError> {
        // A certified script's sync point needs the flush between the arguments
        // and the call, which a fused intrinsic bypasses — take the generic path.
        if self.script_sync_pending {
            return Ok(false);
        }
        let site = call_site(call);
        let kind = match &member.property {
            MemberProperty::Name(name) => {
                let property = crux::lookup(*name);
                match INTRINSICS
                    .iter()
                    .copied()
                    .find(|kind| property == JsString::from_utf8(kind.member_name()))
                {
                    Some(kind) => kind,
                    None => return Ok(false),
                }
            }
            _ => return Ok(false),
        };
        // The single-element `push` form only (the helper appends one value); a
        // multi-element push keeps the general call.
        if kind == Intrinsic::ArrayPush && call.args.len() != 1 {
            return Ok(false);
        }
        // `split`'s lane is the separator-only form; a `limit` keeps the
        // general call.
        if kind == Intrinsic::StringSplit && call.args.len() != 1 {
            return Ok(false);
        }
        // `forEach` reads its callback only; a `thisArg` or a spread argument
        // keeps the general call.
        if kind == Intrinsic::ArrayForEach && call.args.len() != 1 {
            return Ok(false);
        }
        if tail
            || member.optional
            || call.optional
            || self.chain_depth != 0
            || (call.args.is_empty() && !kind.allows_zero_args())
            || call.args.len() > FAST_CALL_MAX_ARGS
            || !call.args.iter().all(|a| matches!(a, Argument::Expr(_)))
            || expr_may_short_circuit(&member.object)
        {
            return Ok(false);
        }
        // `[..., x]` then `Dup` + the member read: `[..., x, <name>]` exactly
        // as the general member call, so the resolved function (and a shadowing
        // own/prototype `<name>`) is whatever the spec's GetValue produces —
        // the step compares it against the intrinsic.
        self.compile_expr(&member.object)?;
        self.emit(Step::Dup);
        self.compile_member_property_guarded(member)?;
        for argument in &call.args {
            if let Argument::Expr(expr) = argument {
                self.compile_expr(expr)?;
            }
        }
        self.emit(Step::CallIntrinsic {
            kind,
            argc: call.args.len() as u8,
            span: site,
        });
        Ok(true)
    }

    /// The optional-call tail: nullish callee → *undefined* (no argument
    /// evaluation); otherwise call. The short path pops three values — the
    /// receiver (the `this`/object pushed before the callee), the callee, and
    /// the dup'd callee the nullish test pushed back — so the chain leaves
    /// exactly `[undefined]` (a two-pop short leaked the receiver into the
    /// enclosing expression, shifting every later stack read).
    fn compile_optional_call_tail(
        &mut self,
        args: &[Argument],
        span: crux::Span,
    ) -> Result<(), JsError> {
        let short = self.new_label();
        let end = self.new_label();
        self.emit(Step::Dup);
        self.jump_if_nullish_keep(short);
        self.compile_call_args_guarded(args, false, span)?;
        self.jump(end);
        self.place(short);
        self.emit(Step::Pop);
        self.emit(Step::Pop);
        self.emit(Step::Pop);
        self.emit(Step::Push(Value::Undefined));
        self.emit(Step::SetChainShort);
        self.place(end);
        Ok(())
    }

    fn compile_template(&mut self, template: &syntax::ast::TemplateLiteral) -> Result<(), JsError> {
        let cooked = |index: usize| {
            template
                .quasis
                .get(index)
                .and_then(|quasi| quasi.cooked.as_deref())
                .map(JsString::from_utf16)
                .unwrap_or_else(|| JsString::from_utf8(""))
        };
        if template.exprs.is_empty() {
            // No substitutions: the literal IS the result. Pool it (boxed
            // once per body) so the interpreter pushes the pooled `Value` and
            // the JIT loads it, instead of a fresh box per evaluation.
            if const_pool_enabled() {
                let value = Value::String(Handle::new(cooked(0)));
                let index = self.intern_const(value);
                self.emit(Step::PushConst(index));
            } else {
                self.emit(Step::PushStr(cooked(0)));
            }
            return Ok(());
        }
        let last = template.exprs.len() - 1;
        for (index, expr) in template.exprs.iter().enumerate() {
            self.compile_expr(expr)?;
            // ToString of a substitution runs before the NEXT substitution's
            // expression (spec 13.2.8.6), so every one needs the fence except
            // the last — the join follows it immediately and spells it itself.
            if index < last {
                self.emit(Step::TemplateSub);
            }
        }
        let quasis: Box<[JsString]> = (0..=template.exprs.len()).map(cooked).collect();
        self.emit(Step::TemplateJoin { quasis });
        Ok(())
    }

    /// A class definition whose heritage or a computed element name contains a
    /// suspension point: the VM sets up the class scope, evaluates the
    /// heritage and each computed name in order (suspending as needed), and
    /// builds the class from the precomputed keys (spec 15.7.14).
    fn compile_class(&mut self, class: &Class) -> Result<(), JsError> {
        // An anonymous class expression evaluated as an assignment/declaration
        // initializer inherits the binding's name (NamedEvaluation) — it must
        // be in place before the static field initializers run (spec 15.7.14
        // step 8), so it is threaded here rather than applied after.
        let binding = self.pending_class_name.take().or(class.name);
        let key_count = class
            .elements
            .iter()
            .filter(|e| has_computed_public_name(e))
            .count();
        self.emit(Step::ClassBegin {
            class: Box::new(class.clone()),
            key_count,
        });
        // Every part of a class is strict mode code (spec 15.2.1): function
        // expressions/arrows in the heritage and computed keys inherit strict
        // even from a sloppy script, and so must the code that evaluates them
        // (an assignment to a non-extensible object throws).
        self.class_depth += 1;
        let saved_strict = self.strict;
        self.strict = true;
        if let Some(heritage) = &class.heritage {
            self.compile_expr(heritage)?;
            self.emit(Step::ClassHeritage);
        }
        for element in &class.elements {
            if let Some(expr) = computed_public_name(element) {
                self.compile_expr(expr)?;
                self.emit(Step::ClassKeyToPropertyKey);
            }
        }
        self.strict = saved_strict;
        self.class_depth -= 1;
        self.emit(Step::ClassFinish {
            class: Box::new(class.clone()),
            binding,
            key_count,
        });
        Ok(())
    }

    fn compile_object(&mut self, literal: &ObjectLiteral) -> Result<(), JsError> {
        // Cut 72: when the WHOLE literal is batchable (every property is a
        // static-key data init — no methods/accessors/spread/computed /
        // `__proto__` / duplicate keys / anonymous-function set_name, at most
        // INLINE_FIELDS keys), the object is unobservable while its values
        // evaluate, so the values are computed first and ONE `ObjectFast`
        // step creates the object on the pre-forked shape and adopts all
        // fields (no per-key define machinery). Anything else keeps the
        // per-property steps below.
        if let Some(names) = fast_object_names(literal) {
            for property in &literal.props {
                let ObjectProperty::Init { value, .. } = property else {
                    unreachable!("fast_object_names only passes Init props")
                };
                self.compile_expr(value)?;
            }
            self.emit(Step::ObjectFast { names });
            return Ok(());
        }
        self.emit(Step::ObjectBegin);
        for property in &literal.props {
            match property {
                ObjectProperty::Init {
                    key,
                    value,
                    shorthand,
                } => {
                    let set_name = crate::function::is_anonymous_function_definition(value);
                    match key {
                        PropertyName::Ident(id) => {
                            self.compile_expr(value)?;
                            self.emit(Step::ObjectInitName {
                                name: *id,
                                set_name,
                                shorthand: *shorthand,
                            });
                        }
                        PropertyName::Computed(key_expr) => {
                            self.compile_expr(key_expr)?;
                            // ToPropertyKey before the value evaluates (spec
                            // 13.2.5.5 step 1 vs 6.a).
                            self.emit(Step::ObjectKeyToPropertyKey);
                            self.compile_expr(value)?;
                            self.emit(Step::ObjectInitComputed { set_name });
                        }
                        PropertyName::Str(atom) => {
                            self.compile_expr(value)?;
                            self.emit(Step::ObjectInitName {
                                name: *atom,
                                set_name,
                                shorthand: false,
                            });
                        }
                        PropertyName::Number(n) => {
                            self.compile_expr(value)?;
                            let text = crux::convert::to_string(&Value::Number(*n))?;
                            let id = crux::intern(text.as_slice());
                            self.emit(Step::ObjectInitName {
                                name: id,
                                set_name,
                                shorthand: false,
                            });
                        }
                    }
                }
                ObjectProperty::Method { key, function } => match key {
                    PropertyName::Ident(id) => {
                        self.emit(Step::ObjectMethodName {
                            name: *id,
                            function: function.clone(),
                        });
                    }
                    PropertyName::Computed(key_expr) => {
                        self.compile_expr(key_expr)?;
                        self.emit(Step::ObjectMethodComputed {
                            function: function.clone(),
                        });
                    }
                    PropertyName::Str(atom) => {
                        self.emit(Step::ObjectMethodName {
                            name: *atom,
                            function: function.clone(),
                        });
                    }
                    PropertyName::Number(n) => {
                        let text = crux::convert::to_string(&Value::Number(*n))?;
                        let id = crux::intern(text.as_slice());
                        self.emit(Step::ObjectMethodName {
                            name: id,
                            function: function.clone(),
                        });
                    }
                },
                ObjectProperty::Get { key, body, span } => {
                    self.compile_accessor(key, true, None, body, *span)?;
                }
                ObjectProperty::Set {
                    key,
                    param,
                    init,
                    body,
                    span,
                } => {
                    let element = BindingElement {
                        pattern: param.clone(),
                        init: init.clone(),
                        rest: false,
                        span: body.span,
                    };
                    self.compile_accessor(key, false, Some(element), body, *span)?;
                }
                ObjectProperty::Spread(expr) => {
                    self.compile_expr(expr)?;
                    self.emit(Step::ObjectSpread);
                }
            }
        }
        Ok(())
    }

    fn compile_accessor(
        &mut self,
        key: &PropertyName,
        get: bool,
        param: Option<BindingElement>,
        body: &syntax::ast::Block,
        span: crux::Span,
    ) -> Result<(), JsError> {
        match key {
            PropertyName::Ident(id) => {
                self.emit(Step::ObjectAccessorName {
                    name: *id,
                    get,
                    param,
                    body: body.clone(),
                    span,
                });
            }
            PropertyName::Computed(key_expr) => {
                self.compile_expr(key_expr)?;
                self.emit(Step::ObjectAccessorComputed {
                    get,
                    param,
                    body: body.clone(),
                    span,
                });
            }
            PropertyName::Str(atom) => {
                self.emit(Step::ObjectAccessorName {
                    name: *atom,
                    get,
                    param,
                    body: body.clone(),
                    span,
                });
            }
            PropertyName::Number(n) => {
                let text = crux::convert::to_string(&Value::Number(*n))?;
                let id = crux::intern(text.as_slice());
                self.emit(Step::ObjectAccessorName {
                    name: id,
                    get,
                    param,
                    body: body.clone(),
                    span,
                });
            }
        }
        Ok(())
    }
}

/// The site a call publishes for the frame it runs in.
///
/// V8 reports four different things depending on the callee's shape, measured
/// against node v24.12.0 (`.notes/embedding.md` §9 has the table):
///
/// - a plain callee reports itself, which is where the call expression starts;
/// - a **named** member callee reports the property token (`o.m()` is at the
///   column of `m`, and `super.m()` with it) — unless the call is itself
///   optional, since the call's `?.` is what V8's bytecode records then;
/// - a call whose callee is any *other* member access — keyed, private — reports
///   the argument list's `(`;
/// - so does a **parenthesised** callee, plain name included, because V8 loses
///   the reference through the parentheses;
/// - and so does any call the source wrote as optional.
fn call_site(call: &syntax::ast::CallExpr) -> crux::Span {
    match &call.callee.kind {
        ExprKind::Member(member) if !call.optional => {
            match (&member.property, member.property_token) {
                (MemberProperty::Name(_), Some(token)) => token,
                _ => call.args_paren,
            }
        }
        ExprKind::Member(_) | ExprKind::Paren(_) => call.args_paren,
        _ => call.span,
    }
}

/// The certified body's capture context (Cut 3 continuation): its lexical
/// environment is the per-call declarative environment holding the captured
/// bindings.
pub(crate) fn context_env(env: &EnvRef) -> &DeclarativeEnv {
    match &**env {
        EnvRecord::Declarative(declarative) => declarative,
        _ => unreachable!("a context slot without a capture-context env"),
    }
}

/// Whether an env is transparent to the static context-chain walk: a
/// per-iteration copy (holds only the loop-head names) or a named function
/// expression's self-binding scope (holds only the function's own name) —
/// a reference to an enclosing body's captured binding must reach past
/// them.
pub(crate) fn is_context_transparent(env: &EnvRef) -> bool {
    matches!(&**env, EnvRecord::Declarative(e) if e.context_transparent.get())
}

pub fn is_compound_assign(op: &AssignOp) -> bool {
    matches!(
        op,
        AssignOp::AddAssign
            | AssignOp::SubAssign
            | AssignOp::MulAssign
            | AssignOp::DivAssign
            | AssignOp::RemAssign
            | AssignOp::ExpAssign
            | AssignOp::LeftShiftAssign
            | AssignOp::RightShiftAssign
            | AssignOp::UnsignedRightShiftAssign
            | AssignOp::BitAndAssign
            | AssignOp::BitXorAssign
            | AssignOp::BitOrAssign
    )
}

/// Whether the compiler emits a debug point per statement.
///
/// The answer is the session flag: a point is one extra step dispatch per
/// statement in the interpreter, and `--jitless` measured **+1.11%** for it
/// corpus-wide (2.35 ns a dispatch; `.notes/archive/perf/perf.md`, 2026-11-01). The compiled
/// tier pays nothing, so the product never saw it, but a normal run should not
/// pay it either. `SLAG_DEBUG_POINTS` overrides the flag (`1` on, `0` off) for
/// the same-binary A/B those numbers came from.
///
/// A session can gate this only because `Agent::set_debug_attached` recompiles
/// the bytecode on the transition: the body a session runs was built before the
/// attach, and no run-time test can remove the dispatch that makes a point
/// expensive. That is also why the protocol's per-iteration (back-edge) point
/// is not emitted yet: at 2.35 ns a dispatch it costs +6.9% on a tight loop,
/// and it needs the same recompile to be free when no session is attached.
///
/// Cached, because `std::env::var_os` costs ~140 ns and this is consulted once
/// per statement compiled.
pub(crate) fn debug_points_enabled(attached: bool) -> bool {
    static OVERRIDE: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    OVERRIDE
        .get_or_init(|| std::env::var_os("SLAG_DEBUG_POINTS").map(|value| value != "0"))
        .unwrap_or(attached)
}

/// Flatten the left spine of a left-associative `+` expression into its
/// operands in source order (`a + b + c` → `[a, b, c]`). Iterative so a
/// generated chain of thousands of terms cannot overflow the compiler stack.
fn collect_add_operand_spine<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    let mut rights: Vec<&'a Expr> = Vec::new();
    let mut cursor = expr;
    loop {
        match &cursor.kind {
            ExprKind::Binary {
                op: BinaryOp::Add,
                left,
                right,
            } => {
                rights.push(right);
                cursor = left;
            }
            _ => {
                out.push(cursor);
                break;
            }
        }
    }
    out.extend(rights.into_iter().rev());
}

/// The body's maximum value-stack depth above its entry stack pointer, in
/// slots. Stored on [`CompiledBody`] so the JIT can size its working area and
/// the interpreter can bound an activation's stack growth without recomputing
/// it per call.
///
/// A conservative straight-line bound: the compiler emits balanced push/pop
/// pairs (the interpreter's own stack discipline keeps every loop body
/// balanced, so the first-pass depth at a loop head is the depth each
/// iteration sees), and a `RunRegBody` truncates its transient use back to the
/// entry depth.
///
/// The catch-all is deliberate: steps the JIT never compiles contribute
/// nothing. That is exact for the JIT (it bails before consulting this), but it
/// is only an upper bound over JIT-compilable steps, so a consumer that runs
/// *interpreted* bodies off it must first confirm every step is modeled.
pub fn max_stack_usage(steps: &[Step]) -> usize {
    let mut depth = 0usize;
    let mut max = 0usize;
    for step in steps {
        match step {
            Step::Push(_) | Step::Dup | Step::PushAcc => depth += 1,
            Step::Pop => depth = depth.saturating_sub(1),
            // One operand in, one result out (the interpreter pops the left
            // operand and pushes the result): net zero. `Step::Binary` is the
            // two-operand form.
            Step::Binary(_) => depth = depth.saturating_sub(1),
            Step::AddChain { count } => {
                depth = depth.saturating_sub(*count as usize).saturating_add(1)
            }
            Step::BinaryImm { .. } => {}
            // The test pops; the keep variants leave the value.
            Step::JumpIfFalse(_) | Step::JumpIfTrue(_) => depth = depth.saturating_sub(1),
            // The hoist guard pops the receiver and pushes the length back on
            // a probe hit (net 0); the miss jumps to a fresh evaluation.
            Step::TypedArrayLengthHoist { .. } => {}
            // LICM: the guard reads/writes frame slots only (no stack effect).
            Step::HoistMemberGuard { .. } => {}
            Step::HoistGlobalGuard { .. } => {}
            // A store consumes the value; `UpdateLocal` pushes its result.
            Step::StoreLocal { .. } | Step::FusedStoreLocal { .. } | Step::InitLocal { .. } => {
                depth = depth.saturating_sub(1)
            }
            Step::UpdateLocal { .. } => depth += 1,
            // `SetCompletion` pops the statement's value (the interpreter's
            // handler does; a JIT no-op would accumulate one slot per
            // statement inside a loop).
            Step::SetCompletion => depth = depth.saturating_sub(1),
            // Capture-context steps: a read pushes; a write pops; the fused
            // update pushes its result. Per-iteration steps mirror them.
            Step::LoadContextSlot { .. }
            | Step::UpdateContextSlot { .. }
            | Step::LoadPerIteration { .. }
            | Step::UpdatePerIteration { .. } => depth += 1,
            Step::StoreContextSlot { .. }
            | Step::InitContextSlot { .. }
            | Step::StorePerIteration { .. } => depth = depth.saturating_sub(1),
            // Member read: pop, push the result back. Member writes pop the
            // object + value (and the cached old value for a compound op) and
            // push the stored value back.
            Step::GetMemberName { .. } => {}
            Step::GetMemberComputed => depth = depth.saturating_sub(1),
            // The computed compound/update path's duplicated `(object, key)`
            // pair, then the keep-read that consumes one copy and leaves the
            // key + the value (net -1; the object-key branch also replaces
            // the write copy of the raw key with the converted key). The JIT
            // compiles both since 2026-11-30, so the working region must
            // reserve the extra two slots `Dup2` pushes.
            Step::Dup2 => depth += 2,
            Step::GetMemberComputedKeep => depth = depth.saturating_sub(1),
            Step::AssignMemberName { op, .. } => {
                let popped = if is_compound_assign(op) { 3 } else { 2 };
                depth = depth.saturating_sub(popped).saturating_add(1);
            }
            Step::AssignMemberComputed { op } => {
                let popped = if is_compound_assign(op) { 4 } else { 3 };
                depth = depth.saturating_sub(popped).saturating_add(1);
            }
            // `o.x++`/`o.x--`: pop the object + the cached old value, push the
            // result.
            Step::UpdateMemberName { .. } => depth = depth.saturating_sub(1),
            // Super property access (Cut 61): `GetSuperBase`/`ThisValue`
            // push the base/this; the reads pop the base(+key) and push the
            // value back (net 0 / -1); the Keep pops the duplicated pair +
            // write-copy key, advances past the converted key, and pushes the
            // value (net -1); the assigns mirror the member forms; the
            // updates pop old(+key)+base and push the result; the computed
            // reference resolve consumes base+key into the reference stack;
            // the name form and `DeleteSuper` leave the work stack as-is.
            Step::GetSuperBase | Step::ThisValue => depth += 1,
            Step::GetSuperName { .. } => {}
            Step::GetSuperComputed | Step::GetSuperComputedKeep => depth = depth.saturating_sub(1),
            Step::AssignSuperName { op, .. } => {
                let popped = if is_compound_assign(op) { 3 } else { 2 };
                depth = depth.saturating_sub(popped).saturating_add(1);
            }
            Step::AssignSuperComputed { op } => {
                let popped = if is_compound_assign(op) { 4 } else { 3 };
                depth = depth.saturating_sub(popped).saturating_add(1);
            }
            Step::UpdateSuperName { .. } => depth = depth.saturating_sub(1),
            Step::UpdateSuperComputed { .. } => depth = depth.saturating_sub(2),
            Step::DeleteSuper | Step::ResolveSuperRefName { .. } => {}
            Step::ResolveSuperRefComputed => depth = depth.saturating_sub(2),
            // The register body's transient pushes (each `PushAcc`/`PushReg`)
            // are unwound by the entry-depth truncate.
            Step::RunRegBody { ops } => {
                let transient = ops
                    .iter()
                    .filter(|op| matches!(op, LeafOp::PushAcc | LeafOp::PushReg { .. }))
                    .count();
                max = max.max(depth + transient);
            }
            // The call pops `this` + callee + `argc` args and pushes the
            // result.
            Step::CallFast { argc, .. } => {
                depth = depth.saturating_sub(*argc as usize + 2).saturating_add(1);
            }
            Step::CallIntrinsic { argc, .. } => {
                depth = depth.saturating_sub(*argc as usize + 2).saturating_add(1);
            }
            // The compiled apply/call step pops the same region and pushes
            // the result. M10: the intrinsic fast path additionally copies a
            // dense `argArray`'s elements (up to `JIT_APPLY_MAX_ARGS` slots)
            // above the current stack top before the in-frame leaf run —
            // reserve the room or the copy always bails to the slow path
            // (the leaf's own frame/work fit in the slack beyond the
            // reserve, and the probe rejects a larger leaf).
            Step::CallApply { argc, .. } => {
                max = max.max(depth + crate::jit::JIT_APPLY_MAX_ARGS);
                depth = depth.saturating_sub(*argc as usize + 2).saturating_add(1);
            }
            // The vector form (Cut 49): `ArgsPush`/`ArgsSpread` consume the
            // value (it goes into the Vm's argument vector, not the work
            // stack); the vector `Call` pops `this` + callee and pushes the
            // result; the vector `TailCall` pops both and terminates.
            Step::ArgsPush | Step::ArgsSpread => depth = depth.saturating_sub(1),
            Step::Call { .. } => depth = depth.saturating_sub(1),
            Step::TailCall { .. } => depth = depth.saturating_sub(2),
            // The vector-form construct: `[callee]` on the work stack (the
            // arguments are in the Vm's vector), popped and replaced by the
            // result — net 0.
            Step::Construct { .. } => {}
            // The fast construct pops the callee and `argc` stack args and
            // pushes the constructed value.
            Step::ConstructFast { argc, .. } => {
                depth = depth.saturating_sub(*argc as usize + 1).saturating_add(1);
            }
            // A tagged template pops the tag + its `this` (2) and pushes the
            // result (1) — net -1.
            Step::TaggedTemplate(_) | Step::TailTaggedTemplate(_) => {
                depth = depth.saturating_sub(1)
            }
            // Array literals (Cut 52): `ArrayBegin` pushes the array;
            // `ArrayElement`/`ArraySpread` pop the element(s) + the array and
            // push the array back; `ArrayHole`/`ArrayEnd` keep the array on
            // the stack.
            Step::ArrayBegin => depth += 1,
            Step::ArrayElement | Step::ArraySpread => {
                depth = depth.saturating_sub(2).saturating_add(1)
            }
            Step::ArrayHole | Step::ArrayEnd => {}
            // The N element expressions pushed `count` values; ArrayFast pops
            // them all and pushes the array.
            Step::ArrayFast { count } => {
                depth = depth.saturating_sub(*count as usize).saturating_add(1)
            }
            // Object literals (Cut 53): `ObjectBegin` pushes the object; an
            // `Init` pops its value(s) + the object and pushes it back; the
            // method/accessor/key/spread steps keep it net-neutral or pop
            // the property's value.
            Step::ObjectBegin => depth += 1,
            // Cut 72: the value expressions pushed `names.len()` values;
            // ObjectFast pops them all and pushes the object.
            Step::ObjectFast { names } => {
                depth = depth.saturating_sub(names.len()).saturating_add(1)
            }
            Step::ObjectInitName { .. }
            | Step::ObjectMethodComputed { .. }
            | Step::ObjectAccessorComputed { .. }
            | Step::ObjectSpread => depth = depth.saturating_sub(2).saturating_add(1),
            Step::ObjectInitComputed { .. } => depth = depth.saturating_sub(3).saturating_add(1),
            Step::ObjectKeyToPropertyKey
            | Step::ObjectMethodName { .. }
            | Step::ObjectAccessorName { .. } => {}
            // String literals (Cut 54): `PushStr`/`PushConst` push one value; a
            // template substitution's fence is net-neutral; the join pops the
            // `n` substitution values and pushes the assembled string.
            Step::PushStr(_) | Step::PushConst(_) => depth += 1,
            Step::TemplateSub => {}
            Step::TemplateJoin { quasis } => {
                depth = depth
                    .saturating_sub(quasis.len().saturating_sub(1))
                    .saturating_add(1)
            }
            // A local read pushes its value; closure creation, `new.target`,
            // and regexp literals each push one too. These are all compiled by
            // the JIT, so omitting them undercounts the working region.
            Step::LoadLocal { .. } => depth += 1,
            Step::CreateFunction { .. } | Step::CreateArrow { .. } => depth += 1,
            Step::NewTarget | Step::RegExpLiteral { .. } => depth += 1,
            // The fused slot call pops `argc` args (the callee is the
            // frame slot) and pushes the result.
            Step::CallFastSlot { argc, .. }
            | Step::CallFastGlobal { argc, .. }
            | Step::CallFastIdent { argc, .. } => {
                depth = depth.saturating_sub(*argc as usize).saturating_add(1);
            }
            // The fused `x = f(args)` stores (Cut 65): the materialized arg
            // slots transiently raise the depth; the call replaces them with
            // the result and the store pops it (net 0).
            Step::CallFastSlotStore { arg_slots, .. }
            | Step::CallFastGlobalStore { arg_slots, .. } => {
                depth += arg_slots.len();
                // The materialized arguments are a real peak: sample it before
                // folding the call and the store back into one slot.
                max = max.max(depth);
                depth = depth
                    .saturating_sub(arg_slots.len())
                    .saturating_add(1)
                    .saturating_sub(1);
            }
            // A global read pushes the value; a global write consumes it.
            Step::LoadGlobal { .. } => depth += 1,
            Step::StoreGlobal { .. } | Step::FusedStoreGlobal { .. } => {
                depth = depth.saturating_sub(1)
            }
            // The identifier read pushes; a reference write pops and
            // re-pushes (net 0); the identifier update pops and re-pushes.
            Step::TypeofIdent { .. } => depth += 1,
            Step::LoadIdent { .. } => depth += 1,
            Step::StoreIdent { .. } => {}
            Step::ResolveIdentStore { .. } => {}
            Step::ResolveVarIdent { .. } => {}
            Step::PutVarReference => {}
            Step::UpdateIdent { .. } => {}
            // The reference machinery: `GetVarReference` pushes the value;
            // the update pops the old and pushes the result (net 0); the
            // compound pops both and pushes the result (net -1).
            Step::GetVarReference => depth += 1,
            Step::UpdateVarReference { .. } => {}
            Step::PutVarReferenceOp { .. } => depth = depth.saturating_sub(1),
            Step::PopVarReference => {}
            // Control steps (Cut 55): `Return`/`Throw` pop their value; the
            // transfers (`Exit`/`Break`/`Continue`/`FinallyEnd`) and the
            // try/block machinery leave the stack as-is.
            Step::Return | Step::Throw { .. } => depth = depth.saturating_sub(1),
            // Switch steps (Cut 56): `SwitchDisc` and `SwitchTest` pop.
            Step::SwitchDisc | Step::SwitchTest { .. } => depth = depth.saturating_sub(1),
            // for-in/for-of machinery (Cut 57): `ForInBegin`/`ForOfBegin`
            // pop the RHS; the fetch steps push the element (the `done`
            // path pushes nothing — the worst case bounds the working
            // area); `ForOfNextBindLocal` lands it in a frame slot; the
            // bind steps pop it; the env-creation steps and `ForOfClose`
            // leave the value stack as-is.
            Step::ForInBegin { .. } | Step::ForOfBegin { .. } => depth = depth.saturating_sub(1),
            Step::ForInNext { .. } | Step::ForOfNext { .. } => depth += 1,
            Step::ForOfNextBindLocal { .. } => {}
            Step::ForOfBindLocal { .. } | Step::ForOfBindGlobal { .. } => {
                depth = depth.saturating_sub(1)
            }
            Step::ForOfClose | Step::EnterPerIteration { .. } | Step::PerIteration { .. } => {}
            // Suspension (Cut 58): `Yield`/`Await` pop the value into the
            // suspension payload (the saved region is what's below).
            Step::Yield { .. } | Step::Await { .. } => depth = depth.saturating_sub(1),
            // Destructuring (Cut 59): `DestructureBegin`/`DestructureObjCoercible`
            // pop the value onto the Vm's pattern stacks; `DestructureNext`/
            // `DestructureRest`/`DestructureObjKey`/`DestructureObjKeyGet`/
            // `DestructureObjRest` push the element/key/rest value;
            // `DestructureObjKeyComputed` swaps key for value; the close/end
            // steps are net-neutral.
            Step::DestructureBegin => depth = depth.saturating_sub(1),
            Step::DestructureNext => depth += 1,
            Step::DestructureUndef { .. } => {}
            Step::DestructureRest => depth += 1,
            Step::DestructureObjCoercible => depth = depth.saturating_sub(1),
            Step::DestructureObjKey { .. } => depth += 1,
            Step::DestructureObjKeyComputed => {}
            Step::DestructureObjKeyStore => depth = depth.saturating_sub(1),
            Step::DestructureObjKeyGet => depth += 1,
            Step::DestructureObjRest { .. } => depth += 1,
            Step::DestructureClose | Step::DestructureObjEnd => {}
            // The superclass is pushed before the arguments and consumed by
            // `SuperCall`, which pushes the constructed `this`.
            Step::PushSuperCtor => depth += 1,
            Step::SuperCall => depth = depth.saturating_sub(1),
            _ => {}
        }
        max = max.max(depth);
    }
    max
}

/// The continue target of a labelled statement, when it is a loop.
fn labeled_continue_target(body: &Stmt) -> Option<(usize, usize)> {
    // The label scope is resolved against the loop scope when the loop is
    // compiled beneath it; `continue label` uses the innermost loop scope
    // whose break target the label's break target shares. We represent the
    // target by deferring to the loop scope: the label's continue target is
    // marked with a sentinel that continue_target resolves through the loop
    // scopes.
    let is_loop = matches!(
        body.kind,
        StmtKind::While { .. }
            | StmtKind::DoWhile { .. }
            | StmtKind::For { .. }
            | StmtKind::ForIn { .. }
            | StmtKind::ForOf { .. }
    );
    if is_loop { Some((usize::MAX, 0)) } else { None }
}

/// The jump targets of a step (Cut 69), mirroring
/// `crates/jit/src/compiler.rs::step_targets` — the JIT compiler's
/// back-edge detector. The runtime owns the [`Step`] enum, so the mirror
/// lives here; keep the two in sync (a target added on one side but not
/// the other skews the loop heuristic, never semantics).
fn step_targets(step: &Step) -> Vec<usize> {
    match step {
        Step::Jump(t)
        | Step::JumpIfFalse(t)
        | Step::JumpIfTrue(t)
        | Step::JumpIfFalseKeep(t)
        | Step::JumpIfTrueKeep(t)
        | Step::JumpIfNullishKeep(t)
        | Step::JumpIfNotNullishKeep(t)
        | Step::Break { target: t }
        | Step::Continue { target: t } => vec![*t],
        Step::JumpIfLtImm { target, .. }
        | Step::JumpIfLeImm { target, .. }
        | Step::JumpIfGtImm { target, .. }
        | Step::JumpIfGeImm { target, .. }
        | Step::JumpIfEqImm { target, .. }
        | Step::JumpIfNeqImm { target, .. }
        | Step::JumpIfLtGlobalImm { target, .. }
        | Step::JumpIfLeGlobalImm { target, .. }
        | Step::JumpIfGtGlobalImm { target, .. }
        | Step::JumpIfGeGlobalImm { target, .. }
        | Step::JumpIfRelLimit { target, .. } => vec![*target],
        Step::TypedArrayLengthHoist { target } => vec![*target],
        Step::FastLoopHead {
            body_start, after, ..
        } => vec![*body_start, *after],
        Step::JumpIfChainShort(t) => vec![*t],
        Step::Exit { after } => vec![*after],
        Step::SwitchTest { case } => vec![*case],
        Step::ForInNext { back, .. } | Step::ForOfNext { back, .. } => vec![*back],
        Step::ForOfNextBindLocal { back, .. } => vec![*back],
        Step::DestructureUndef { use_default } => vec![*use_default],
        _ => Vec::new(),
    }
}

/// Cut 69: whether the body contains a loop — a back edge (a step whose
/// jump targets include a step index before its own, the exact rule
/// [`step_targets`] feeds the JIT's `back_targets`), a fused/register
/// loop step whose back edge is implicit ([`Step::FastLoopHead`]/
/// [`Step::RunRegBody`]), or a self-tail-call step (the callee is
/// statically the running body itself — the interpreter's TCO loop
/// re-enters the body's entry without re-consulting the JIT, so a
/// consult-count threshold could never promote a recursive chain). All
/// of these run once with many internal iterations, so a pure count
/// would never promote them; they compile on first JIT use.
pub(crate) fn body_has_loop(steps: &[Step]) -> bool {
    for (index, step) in steps.iter().enumerate() {
        if matches!(step, Step::FastLoopHead { .. } | Step::RunRegBody { .. })
            || is_self_tail_call(step)
        {
            return true;
        }
        for target in step_targets(step) {
            if target < index {
                return true;
            }
        }
    }
    false
}

/// One normalized loop interval `[start, end]` (inclusive step indices) and
/// its nesting depth (1 = outermost).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopSpan {
    pub start: usize,
    pub end: usize,
    pub depth: usize,
}

/// The body's loop structure, with the compiler's implicit loop forms
/// normalized into intervals:
/// - an explicit back edge (a jump to an earlier step) is the interval from
///   its target header to the back-edge step, deduplicated by header (the
///   farthest back edge wins when one header has several);
/// - a `FastLoopHead` is one interval from its `body_start` to the head step,
///   not two headers (the head's own `body_start` target is the interval's
///   start, not a second loop);
/// - a `RunRegBody` is not an independent loop when it lies inside another
///   loop interval (it is that loop's fused body); a bare one is a loop;
/// - a self-tail-call is a loop interval from the body entry (step 0, its
///   TCO re-entry point) to the tail-call step.
///
/// `max_depth` is the containment depth across the normalized intervals.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoopShape {
    pub count: usize,
    pub max_depth: usize,
    pub spans: Vec<LoopSpan>,
}

impl LoopShape {
    fn inner_spans(&self) -> impl Iterator<Item = &LoopSpan> + '_ {
        self.spans.iter().filter(|span| self.is_innermost(span))
    }

    /// The innermost spans that themselves sit inside another loop.
    pub fn nested_inner_spans(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.inner_spans()
            .filter(|span| span.depth >= 2)
            .map(|span| (span.start, span.end))
    }

    fn is_innermost(&self, span: &LoopSpan) -> bool {
        !self
            .spans
            .iter()
            .any(|other| other.start > span.start && other.end <= span.end)
    }
}

/// Normalize the body's loop intervals and measure their real nesting.
pub fn body_loop_shape(steps: &[Step]) -> LoopShape {
    let last = steps.len().saturating_sub(1);
    let mut intervals: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
    for (index, step) in steps.iter().enumerate() {
        if let Step::FastLoopHead { body_start, .. } = step {
            let body_start = (*body_start).min(last);
            let (start, end) = (body_start.min(index), body_start.max(index));
            let entry = intervals.entry(start).or_insert(end);
            if end > *entry {
                *entry = end;
            }
        }
    }
    for (index, step) in steps.iter().enumerate() {
        if matches!(step, Step::FastLoopHead { .. }) {
            continue;
        }
        for target in step_targets(step) {
            if target < index {
                let entry = intervals.entry(target).or_insert(index);
                if index > *entry {
                    *entry = index;
                }
            }
        }
        if is_self_tail_call(step) {
            let entry = intervals.entry(0).or_insert(index);
            if index > *entry {
                *entry = index;
            }
        }
    }
    let mut raw: Vec<(usize, usize)> = intervals
        .iter()
        .map(|(&start, &end)| (start, end))
        .collect();
    for (index, step) in steps.iter().enumerate() {
        if matches!(step, Step::RunRegBody { .. }) {
            let enclosed = raw
                .iter()
                .any(|&(start, end)| start <= index && index <= end);
            if !enclosed {
                raw.push((index, index));
            }
        }
    }
    raw.sort_unstable();
    raw.dedup();
    let spans: Vec<LoopSpan> = raw
        .iter()
        .map(|&(start, end)| {
            let containers = raw
                .iter()
                .filter(|&&(other_start, other_end)| other_start < start && end <= other_end)
                .count();
            LoopSpan {
                start,
                end,
                depth: 1 + containers,
            }
        })
        .collect();
    LoopShape {
        count: spans.len(),
        max_depth: spans.iter().map(|span| span.depth).max().unwrap_or(0),
        spans,
    }
}

/// Whether `step` is a self-tail-call — the callee is statically the running
/// body itself. The interpreter's TCO loop re-enters the body's entry without
/// re-consulting the JIT, so such a body's iterations are unbounded within ONE
/// call.
fn is_self_tail_call(step: &Step) -> bool {
    matches!(
        step,
        Step::TailCallSelf { .. }
            | Step::TailCallSelfCheck { .. }
            | Step::TailCallSelfVector
            | Step::TailCallSelfCheckVector
    )
}

/// Whether the body contains a self-tail-call step. Such a body is exempt
/// from the JIT's compile-size cap (`crate::jit::JIT_MAX_COMPILE_STEPS`): its
/// per-call benefit is unbounded (the step *is* the TCO loop), where the cap
/// exists for bodies whose per-call benefit is bounded by their own size.
pub(crate) fn body_has_self_tail_call(steps: &[Step]) -> bool {
    steps.iter().any(is_self_tail_call)
}

/// Whether the body contains a call or construct step. One definition shared by
/// the JIT's tier gate (`prefer_register_tier` routes a loop-free call+member
/// body to the per-step tier) and the trial inliner's callee filter, so the two
/// cannot drift on which step variants count as a call.
pub fn body_has_call_step(steps: &[Step]) -> bool {
    steps.iter().any(step_is_call_or_construct)
}

fn step_is_call_or_construct(step: &Step) -> bool {
    matches!(
        step,
        Step::Call { .. }
            | Step::CallFast { .. }
            | Step::CallIntrinsic { .. }
            | Step::CallApply { .. }
            | Step::CallFastGlobal { .. }
            | Step::CallFastSlot { .. }
            | Step::CallFastIdent { .. }
            | Step::CallFastSlotStore { .. }
            | Step::CallFastGlobalStore { .. }
            | Step::Construct { .. }
            | Step::ConstructFast { .. }
    )
}

/// Whether a step allocates, calls, suspends or transfers control outside a
/// straight numeric inner loop: a call/construct (including tail, `super()` and
/// dynamic import), closure creation, array/object/regexp/template/arguments
/// allocation, destructuring, an iterator protocol step, or a suspension
/// (`yield`/`await`/`yield*`).
fn step_breaks_numeric_stencil(step: &Step) -> bool {
    step_is_call_or_construct(step)
        || matches!(
            step,
            Step::TailCallFast { .. }
                | Step::TailCall { .. }
                | Step::TailCallFastGlobal { .. }
                | Step::TailCallFastSlot { .. }
                | Step::TailCallSelf { .. }
                | Step::TailCallSelfCheck { .. }
                | Step::TailCallSelfVector
                | Step::TailCallSelfCheckVector
                | Step::SuperCall
                | Step::TaggedTemplate(_)
                | Step::TailTaggedTemplate(_)
                | Step::CreateFunction { .. }
                | Step::CreateArrow { .. }
                | Step::FunctionDecl { .. }
                | Step::FunctionDeclInit { .. }
                | Step::ClassBegin { .. }
                | Step::ClassFinish { .. }
                | Step::ClassHeritage
                | Step::ClassKeyToPropertyKey
                | Step::RegExpLiteral { .. }
                | Step::ArrayBegin
                | Step::ArrayElement
                | Step::ArraySpread
                | Step::ArrayHole
                | Step::ArrayEnd
                | Step::ArrayFast { .. }
                | Step::ObjectBegin
                | Step::ObjectFast { .. }
                | Step::ObjectInitName { .. }
                | Step::ObjectInitComputed { .. }
                | Step::ObjectKeyToPropertyKey
                | Step::ObjectMethodName { .. }
                | Step::ObjectMethodComputed { .. }
                | Step::ObjectAccessorName { .. }
                | Step::ObjectAccessorComputed { .. }
                | Step::ObjectSpread
                | Step::PushStr(_)
                | Step::TemplateSub
                | Step::TemplateJoin { .. }
                | Step::AddChain { .. }
                | Step::CreateArguments { .. }
                | Step::DeferArguments
                | Step::ArgsBase
                | Step::ArgsPush
                | Step::ArgsSpread
                | Step::Destructure { .. }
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
                | Step::ForInBegin { .. }
                | Step::ForInNext { .. }
                | Step::ForInBind { .. }
                | Step::ForInRestore
                | Step::ForOfBegin { .. }
                | Step::ForOfNext { .. }
                | Step::ForOfNextBindLocal { .. }
                | Step::ForOfBind { .. }
                | Step::ForOfBindLocal { .. }
                | Step::ForOfBindGlobal { .. }
                | Step::ForOfRestore
                | Step::ForOfClose
                | Step::AsyncForOfBegin { .. }
                | Step::AsyncForOfNext
                | Step::AsyncForOfTest { .. }
                | Step::AsyncForOfBind { .. }
                | Step::AsyncForOfRestore
                | Step::AsyncForOfClose
                | Step::Yield { .. }
                | Step::Await { .. }
                | Step::YieldStarBegin
                | Step::YieldStarNext { .. }
                | Step::YieldStarResume { .. }
                | Step::AsyncYieldStarBegin
                | Step::AsyncYieldStarNext { .. }
                | Step::AsyncYieldStarInspect { .. }
                | Step::AsyncYieldStarResume { .. }
                | Step::ImportCall { .. }
        )
}

fn is_stencil_arith(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Exp
            | BinaryOp::Mul
            | BinaryOp::Div
            | BinaryOp::Rem
            | BinaryOp::Add
            | BinaryOp::Sub
            | BinaryOp::LeftShift
            | BinaryOp::RightShift
            | BinaryOp::UnsignedRightShift
            | BinaryOp::BitAnd
            | BinaryOp::BitXor
            | BinaryOp::BitOr
    )
}

fn assign_op_is_stencil_arith(op: AssignOp) -> bool {
    matches!(
        op,
        AssignOp::AddAssign
            | AssignOp::SubAssign
            | AssignOp::MulAssign
            | AssignOp::DivAssign
            | AssignOp::RemAssign
            | AssignOp::ExpAssign
            | AssignOp::LeftShiftAssign
            | AssignOp::RightShiftAssign
            | AssignOp::UnsignedRightShiftAssign
            | AssignOp::BitAndAssign
            | AssignOp::BitXorAssign
            | AssignOp::BitOrAssign
    )
}

#[derive(Default)]
struct StencilSpanCounts {
    arith: usize,
    elem: usize,
    member_name: usize,
    local: usize,
}

/// Count a `RunRegBody`'s leaf ops in the same categories as the step stream.
/// A leaf call counts as a call (the fused body is still a call inside the
/// loop); any other heavy leaf op does not exist in the fused op set.
fn count_leaf_op(op: &LeafOp, counts: &mut StencilSpanCounts) -> bool {
    match op {
        LeafOp::CallFastSlot { .. } | LeafOp::CallFast { .. } | LeafOp::CallFastIdent { .. } => {
            return false;
        }
        LeafOp::BinReg { op, .. }
        | LeafOp::BinContext { op, .. }
        | LeafOp::BinPerIter { op, .. }
        | LeafOp::BinImm { op, .. }
        | LeafOp::BinConst { op, .. }
        | LeafOp::BinImmLocal { op, .. }
        | LeafOp::BinCtxReg { op, .. }
        | LeafOp::BinAccPop { op }
        | LeafOp::BinLeftReg { op, .. }
        | LeafOp::BinStoreReg { op, .. }
        | LeafOp::BinStoreNum { op, .. }
        | LeafOp::BinStoreInt { op, .. } => {
            if is_stencil_arith(*op) {
                counts.arith += 1;
            }
        }
        LeafOp::BinRemConst { .. } => counts.arith += 1,
        LeafOp::GetMemberComputed { .. }
        | LeafOp::GetMemberComputedLocal { .. }
        | LeafOp::StoreMemberComputed { .. }
        | LeafOp::StoreMemberComputedSlot { .. }
        | LeafOp::StoreMemberComputedLocal { .. } => counts.elem += 1,
        LeafOp::CompoundMemberComputedLocal { op, .. } => {
            counts.elem += 1;
            if assign_op_is_stencil_arith(*op) {
                counts.arith += 1;
            }
        }
        LeafOp::UpdateMemberComputedLocal { .. } => {
            counts.elem += 1;
            counts.arith += 1;
        }
        LeafOp::GetMemberName { .. }
        | LeafOp::GetMemberNameLocal { .. }
        | LeafOp::StoreMemberName { .. }
        | LeafOp::StoreMemberNameLocal { .. } => counts.member_name += 1,
        LeafOp::CompoundMemberNameLocal { op, .. } => {
            counts.member_name += 1;
            if is_stencil_arith(*op) {
                counts.arith += 1;
            }
        }
        LeafOp::LoadReg { .. }
        | LeafOp::LoadContext { .. }
        | LeafOp::LoadPerIter { .. }
        | LeafOp::LoadCounter
        | LeafOp::LoadConst(_)
        | LeafOp::StoreReg { .. }
        | LeafOp::PushAcc
        | LeafOp::PushReg { .. } => counts.local += 1,
        LeafOp::UpdateReg { .. } => {
            counts.local += 1;
            counts.arith += 1;
        }
        LeafOp::UpdateAcc { .. } => {
            counts.local += 1;
            counts.arith += 1;
        }
        // The remaining leaf ops are control/builder steps; every call is
        // rejected above and the fused op set contains no alloc/suspend op.
        LeafOp::BuilderAppend { .. }
        | LeafOp::BuilderLength { .. }
        | LeafOp::ReturnAcc
        | LeafOp::Jump(_)
        | LeafOp::JumpIfFalsy(_) => {}
    }
    true
}

fn span_is_numeric_stencil(steps: &[Step], start: usize, end: usize) -> bool {
    if start > end {
        return false;
    }
    let Some(span) = steps.get(start..=end) else {
        return false;
    };
    let mut counts = StencilSpanCounts::default();
    for step in span {
        if step_breaks_numeric_stencil(step) {
            return false;
        }
        match step {
            Step::RunRegBody { ops } => {
                for op in ops.iter() {
                    if !count_leaf_op(op, &mut counts) {
                        return false;
                    }
                }
            }
            Step::Binary(op) => {
                if is_stencil_arith(*op) {
                    counts.arith += 1;
                }
            }
            Step::BinaryImm { op, .. } => {
                if is_stencil_arith(*op) {
                    counts.arith += 1;
                }
            }
            Step::Unary(UnaryOp::Plus | UnaryOp::Minus | UnaryOp::BitNot) => {
                counts.arith += 1;
            }
            Step::GetMemberComputed
            | Step::GetMemberComputedKeep
            | Step::GetSuperComputed
            | Step::GetSuperComputedKeep
            | Step::DeleteMemberComputed => counts.elem += 1,
            Step::AssignMemberComputed { op } => {
                counts.elem += 1;
                if assign_op_is_stencil_arith(*op) {
                    counts.arith += 1;
                }
            }
            Step::UpdateMemberComputed { .. } => {
                counts.elem += 1;
                counts.arith += 1;
            }
            Step::AssignSuperComputed { op } => {
                counts.elem += 1;
                if assign_op_is_stencil_arith(*op) {
                    counts.arith += 1;
                }
            }
            Step::UpdateSuperComputed { .. } => {
                counts.elem += 1;
                counts.arith += 1;
            }
            Step::GetMemberName { .. }
            | Step::DeleteMemberName { .. }
            | Step::GetSuperName { .. }
            | Step::GetPrivate { .. }
            | Step::PrivateIn { .. } => counts.member_name += 1,
            Step::AssignMemberName { op, .. } | Step::AssignSuperName { op, .. } => {
                counts.member_name += 1;
                if assign_op_is_stencil_arith(*op) {
                    counts.arith += 1;
                }
            }
            Step::AssignPrivate { op, .. } => {
                counts.member_name += 1;
                if assign_op_is_stencil_arith(*op) {
                    counts.arith += 1;
                }
            }
            Step::UpdateMemberName { .. }
            | Step::UpdateSuperName { .. }
            | Step::UpdatePrivate { .. } => {
                counts.member_name += 1;
                counts.arith += 1;
            }
            Step::LoadLocal { .. }
            | Step::StoreLocal { .. }
            | Step::FusedStoreLocal { .. }
            | Step::InitLocal { .. }
            | Step::LoadContextSlot { .. }
            | Step::StoreContextSlot { .. }
            | Step::InitContextSlot { .. }
            | Step::LoadPerIteration { .. }
            | Step::StorePerIteration { .. }
            | Step::PushAcc
            | Step::PopAcc => counts.local += 1,
            Step::FusedCompoundLocal { op, .. } => {
                counts.local += 1;
                if is_stencil_arith(*op) {
                    counts.arith += 1;
                }
            }
            Step::UpdateLocal { .. }
            | Step::UpdateContextSlot { .. }
            | Step::UpdatePerIteration { .. }
            | Step::Inc { .. }
            | Step::Dec { .. }
            | Step::IncAcc
            | Step::DecAcc => {
                counts.local += 1;
                counts.arith += 1;
            }
            Step::UpdateIdent { .. } | Step::UpdateGlobal { .. } => counts.arith += 1,
            Step::IncGlobal { .. } | Step::DecGlobal { .. } => counts.arith += 1,
            Step::AssignIdent { op, .. } if assign_op_is_stencil_arith(*op) => {
                counts.arith += 1;
            }
            // Every call/construct/alloc/suspend/iterator-protocol step is
            // rejected by `step_breaks_numeric_stencil` above; the steps that
            // reach this fallback are control flow, stack moves, completion
            // bookkeeping, comparisons, literals' pushes and environment/
            // reference resolution, none of which is a stencil category.
            _ => {}
        }
    }
    let numeric = counts.arith + counts.elem;
    let span_len = end.saturating_sub(start) + 1;
    // A numeric stencil body is a dense inner loop computing with arithmetic
    // and element reads/writes. Require real arithmetic (not only moves), a
    // minimum compute/element density per step, and enough numeric/local work
    // against name-keyed member traffic (box2d's field-heavy loops fail here).
    numeric >= 4
        && counts.arith >= 2
        && numeric * 5 >= span_len
        && numeric >= counts.member_name
        && numeric + counts.local >= counts.member_name * 2
}

/// Whether the body's nested-loop shape is the numeric stencil the optimizing
/// tier wins on (navier-stokes' grid loops): real loop nesting and at least
/// one nested innermost loop with dense arithmetic/element work and no calls,
/// constructs, closure creation or literal allocation inside it. Calls outside
/// the inner loop are fine (navier `lin_solve` calls `set_bnd` between rows).
/// This is the pure shape predicate; the JIT's tier gate pairs it with the
/// compile-size cap and env seams.
pub fn body_opt_beneficial(steps: &[Step]) -> bool {
    let shape = body_loop_shape(steps);
    if shape.max_depth < 2 {
        return false;
    }
    shape
        .nested_inner_spans()
        .any(|(start, end)| span_is_numeric_stencil(steps, start, end))
}

/// Route B: whether `op` is one of the arithmetic shapes the register
/// executor inlines on two Numbers (the `BinaryOp` subset the JIT's
/// `inline_binary` treats as `Arith`).
fn is_inline_arith(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div
    )
}

/// The int32 arithmetic ops `plan_loop_int` runs as wrapping i32: the sum,
/// difference and product of two int32s is exact, so the low 32 bits are the
/// spec's `ToInt32`. `Div` is excluded (i32 division truncates but the spec's
/// `ToInt32(s / x)` rounds in f64 first, and `x == 0` would trap).
fn is_int_wrap(op: BinaryOp) -> bool {
    matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul)
}

/// The wrapping i32 result of `a <op> b` for the int32 lane's `Add`/`Sub`/`Mul`.
pub(crate) fn wrap_int(op: BinaryOp, a: i32, b: i32) -> i32 {
    match op {
        BinaryOp::Add => a.wrapping_add(b),
        BinaryOp::Sub => a.wrapping_sub(b),
        BinaryOp::Mul => a.wrapping_mul(b),
        _ => unreachable!("plan_loop_int admits only is_int_wrap ops"),
    }
}

/// `a <bitwise> b` on two i32s, matching the spec's `ToInt32`/`ToUint32` (the
/// shift count is masked to 5 bits; `>>>` is the zero-extended shift).
pub(crate) fn bitwise_i32(op: BinaryOp, a: i32, b: i32) -> i32 {
    match op {
        BinaryOp::BitAnd => a & b,
        BinaryOp::BitXor => a ^ b,
        BinaryOp::BitOr => a | b,
        BinaryOp::LeftShift => a.wrapping_shl((b as u32) & 0x1f),
        BinaryOp::RightShift => a.wrapping_shr((b as u32) & 0x1f),
        BinaryOp::UnsignedRightShift => ((a as u32) >> ((b as u32) & 0x1f)) as i32,
        _ => a,
    }
}

/// The `i32` value of an integral f64 inside int32 range, or `None`.
fn int32_of(n: f64) -> Option<i32> {
    if n.fract() == 0.0 && (-2147483648.0..=2147483647.0).contains(&n) {
        Some(n as i32)
    } else {
        None
    }
}

fn int32_of_value(value: Value) -> Option<i32> {
    value.as_number().and_then(int32_of)
}

/// Whether `op imm` truncates a Number to int32 keeping only its low 32 bits,
/// as an AND mask: the source's trailing `| 0` (mask `-1`, an identity) or
/// `& <non-negative int32>` (mask `m`).
fn is_int_trunc(op: BinaryOp, imm: f64) -> Option<i32> {
    match op {
        BinaryOp::BitOr if imm == 0.0 => Some(-1),
        BinaryOp::BitAnd => int32_of(imm).filter(|m| *m >= 0),
        _ => None,
    }
}

/// Whether the wrapping `op` is exact for this right operand. `Add`/`Sub` of
/// two i32s are always exact in f64; `Mul`'s product is exact only while
/// `|slot * rhs| <= 2^53`, which for an i32 slot holds for a constant rhs of
/// magnitude `<= 2^22` — a larger rhs (or a computed one) can round, and the
/// wrapping low bits then differ from `ToInt32`. So a `Mul` lane keeps only a
/// small constant rhs.
pub(crate) fn rhs_keeps_wrap_exact(op: BinaryOp, rhs: &IntRhs) -> bool {
    match op {
        BinaryOp::Mul => matches!(rhs, IntRhs::Imm(k) if k.unsigned_abs() <= (1 << 22)),
        _ => true,
    }
}

/// The bitwise/shift operators a `[LoadCounter, BinImm { op, imm }]` prefix can
/// fold (all total `ToInt32`/`ToUint32`).
fn is_bitwise(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::BitAnd
            | BinaryOp::BitXor
            | BinaryOp::BitOr
            | BinaryOp::LeftShift
            | BinaryOp::RightShift
            | BinaryOp::UnsignedRightShift
    )
}

/// Route B (int32): the exact leaf-op shape `plan_loop_int` accepts —
/// `slot = (slot <arith> rhs) | 0` (or `& mask`) as a 3- or 4-op register body,
/// and nothing else touching the slot. Returns the mask to AND after the wrap,
/// and a `prefix_len` of `0` (both shapes fold their right operand into the
/// op — the RMW is collapsed to a single [`LeafOp::BinStoreInt`]).
pub(crate) fn int_rmw_shape(
    ops: &[LeafOp],
    counter: RegInt,
) -> Option<(usize, usize, BinaryOp, IntRhs, i32)> {
    let shape = match ops {
        [
            LeafOp::BinImmLocal {
                op,
                slot,
                tdz: false,
                imm,
            },
            LeafOp::BinImm {
                op: trunc,
                imm: trunc_imm,
            },
            LeafOp::StoreReg {
                slot: store_slot,
                tdz: false,
            },
        ] if slot == store_slot && is_int_wrap(*op) => {
            let mask = is_int_trunc(*trunc, *trunc_imm)?;
            let rhs = IntRhs::Imm(int32_of(*imm)?);
            if !rhs_keeps_wrap_exact(*op, &rhs) {
                return None;
            }
            (0, *slot, *op, rhs, mask)
        }
        [
            rhs_load,
            LeafOp::BinLeftReg { op, slot },
            LeafOp::BinImm {
                op: trunc,
                imm: trunc_imm,
            },
            LeafOp::StoreReg {
                slot: store_slot,
                tdz: false,
            },
        ] if slot == store_slot && is_int_wrap(*op) => {
            let mask = is_int_trunc(*trunc, *trunc_imm)?;
            let rhs = match rhs_load {
                // A proven-int32 counter takes the guardless conversion; an
                // unproven one takes the guarded conversion (A2).
                LeafOp::LoadCounter if counter >= RegInt::Int => IntRhs::Counter,
                LeafOp::LoadCounter => IntRhs::CounterChecked,
                LeafOp::LoadConst(value) => IntRhs::Imm(int32_of_value(*value)?),
                _ => return None,
            };
            if !rhs_keeps_wrap_exact(*op, &rhs) {
                return None;
            }
            (0, *slot, *op, rhs, mask)
        }
        _ => return None,
    };
    Some(shape)
}

/// Route B (int32), A2: the general RMW tail
/// `[prefix…, BinLeftReg{op, slot}, BinImm{trunc}, StoreReg{slot}]` where the
/// prefix computes the right operand into the accumulator and the provenance
/// pass proves it `Int`. Unlike [`int_rmw_shape`] the prefix is KEPT (its
/// effects are the loop's) and the tail collapses to
/// `BinStoreInt { rhs: IntRhs::Acc }`; the prefix must not touch the carried
/// slot, whose frame value is stale while the loop runs. The one shape folded
/// out of the prefix is a proven-int32 counter's bitwise op
/// (`IntRhs::CounterBit`), which the engines can compute without running the
/// prefix's guarded integer op.
fn int_rmw_prefix_shape(
    ops: &[LeafOp],
    counter: RegInt,
    proven_int: &HashSet<usize>,
) -> Option<(usize, usize, BinaryOp, IntRhs, i32)> {
    let tail = ops.len().checked_sub(3)?;
    let (
        LeafOp::BinLeftReg { op, slot },
        LeafOp::BinImm {
            op: trunc,
            imm: trunc_imm,
        },
        LeafOp::StoreReg {
            slot: store_slot,
            tdz: false,
        },
    ) = (&ops[tail], &ops[tail + 1], &ops[tail + 2])
    else {
        return None;
    };
    if slot != store_slot || !is_int_wrap(*op) {
        return None;
    }
    let mask = is_int_trunc(*trunc, *trunc_imm)?;
    let prefix = &ops[..tail];
    if prefix.iter().any(|p| leaf_op_touches_slot(p, *slot)) {
        return None;
    }
    let (prefix_len, rhs) = match prefix {
        [LeafOp::LoadCounter, LeafOp::BinImm { op: bit, imm }]
            if is_bitwise(*bit) && counter >= RegInt::Int =>
        {
            (
                0,
                IntRhs::CounterBit {
                    op: *bit,
                    imm: int32_of(*imm)?,
                },
            )
        }
        _ => {
            if reg_int_acc_seeded(prefix, counter, proven_int) < RegInt::Int {
                return None;
            }
            (tail, IntRhs::Acc)
        }
    };
    if !rhs_keeps_wrap_exact(*op, &rhs) {
        return None;
    }
    Some((prefix_len, *slot, *op, rhs, mask))
}

/// The integrality lattice for [`IntProvenance`]: `Unknown ⊂ Integer ⊂ Int`
/// (the derived `Ord` orders the variants in that precision order).
/// `Integer` means the value is provably a Number with no fractional part, of
/// any magnitude; `Int` additionally means it lies in the signed i32 range, so
/// an `f64 as i32` conversion and a wrapping i32 op reproduce the spec's
/// `ToInt32` exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RegInt {
    Unknown,
    Integer,
    Int,
}

/// A forward provenance pass over a straight-line register run ([`LeafOp`]),
/// tracking the accumulator's integrality and every value written to a frame
/// slot. It exists to prove an operand integral without a per-iteration guard:
/// the int32 loop-accumulator lane's RHS (A2) needs `Int`, and the `%` lowering
/// drops its integrality checks for an `Integer` operator. `Unknown` is the
/// conservative floor; bitwise operators are total (`ToInt32`/`ToUint32`), so
/// they always produce an integral result, and `Add`/`Sub`/`Mul` of two
/// integrals stay integral but can leave the i32 range (overflow), so they
/// yield `Integer` — never `Int`.
pub(crate) struct IntProvenance {
    acc: RegInt,
    slots: HashMap<usize, RegInt>,
    counter: RegInt,
}

impl IntProvenance {
    fn new(counter: RegInt) -> Self {
        Self {
            acc: RegInt::Unknown,
            slots: HashMap::new(),
            counter,
        }
    }

    /// Seed the frame slots a LICM guard proved exact int32 for the whole
    /// loop (the hoisted reads whose int guard passed): the pass itself only
    /// sees slots a register op writes, and a hoisted read is written by a
    /// step before the loop, not by the body.
    fn seeded(mut self, proven_int: &HashSet<usize>) -> Self {
        for slot in proven_int {
            self.slots.insert(*slot, RegInt::Int);
        }
        self
    }

    fn slot_of(&self, slot: usize) -> RegInt {
        self.slots.get(&slot).copied().unwrap_or(RegInt::Unknown)
    }

    fn step(&mut self, op: &LeafOp) {
        match op {
            LeafOp::LoadReg { slot, .. } => self.acc = self.slot_of(*slot),
            LeafOp::LoadContext { .. } | LeafOp::LoadPerIter { .. } => {
                self.acc = RegInt::Unknown;
            }
            LeafOp::LoadCounter => self.acc = self.counter,
            LeafOp::LoadConst(value) => self.acc = const_reg_int(*value),
            LeafOp::BinImm { op, imm } => {
                let right = f64_reg_int(*imm);
                self.acc = combine_reg_int(self.acc, *op, right, *imm != 0.0);
            }
            LeafOp::BinConst { op, value } => {
                let right = const_reg_int(*value);
                let nonzero = value.as_number().is_some_and(|n| n != 0.0);
                self.acc = combine_reg_int(self.acc, *op, right, nonzero);
            }
            LeafOp::BinReg { op, slot, .. } => {
                let right = self.slot_of(*slot);
                self.acc = combine_reg_int(self.acc, *op, right, false);
            }
            LeafOp::BinLeftReg { op, slot } => {
                let left = self.slot_of(*slot);
                self.acc = combine_reg_int(left, *op, self.acc, false);
            }
            LeafOp::BinCtxReg { op, .. } => {
                self.acc = combine_reg_int(RegInt::Unknown, *op, RegInt::Unknown, false);
            }
            LeafOp::BinContext { op, .. } | LeafOp::BinPerIter { op, .. } => {
                self.acc = combine_reg_int(self.acc, *op, RegInt::Unknown, false);
            }
            LeafOp::BinAccPop { op } => {
                self.acc = combine_reg_int(RegInt::Unknown, *op, self.acc, false);
            }
            LeafOp::BinImmLocal { op, slot, imm, .. } => {
                let left = self.slot_of(*slot);
                let right = f64_reg_int(*imm);
                self.acc = combine_reg_int(left, *op, right, *imm != 0.0);
            }
            LeafOp::StoreReg { slot, .. } => {
                self.slots.insert(*slot, self.acc);
            }
            LeafOp::BinStoreReg { op, slot } => {
                let left = self.slot_of(*slot);
                let res = combine_reg_int(left, *op, self.acc, false);
                self.acc = res;
                self.slots.insert(*slot, res);
            }
            LeafOp::UpdateAcc { .. } => self.acc = update_reg_int(self.acc),
            LeafOp::UpdateReg { slot, .. } => {
                let updated = update_reg_int(self.slot_of(*slot));
                self.slots.insert(*slot, updated);
            }
            LeafOp::BinStoreInt { slot, .. } => {
                self.acc = RegInt::Int;
                self.slots.insert(*slot, RegInt::Int);
            }
            // A proven integral `%` (nonzero constant divisor) stays integral.
            LeafOp::BinRemConst { .. } => self.acc = RegInt::Integer,
            LeafOp::GetMemberName { .. }
            | LeafOp::GetMemberComputed { .. }
            | LeafOp::GetMemberNameLocal { .. }
            | LeafOp::GetMemberComputedLocal { .. }
            | LeafOp::BuilderAppend { .. }
            | LeafOp::BinStoreNum { .. } => self.acc = RegInt::Unknown,
            // These ops use the accumulator as an operand (the member object or
            // the update target) but never publish a new accumulator value, so
            // the accumulator's provenance is unchanged.
            LeafOp::StoreMemberName { .. }
            | LeafOp::StoreMemberNameLocal { .. }
            | LeafOp::StoreMemberComputed { .. }
            | LeafOp::StoreMemberComputedSlot { .. }
            | LeafOp::StoreMemberComputedLocal { .. }
            | LeafOp::CompoundMemberComputedLocal { .. }
            | LeafOp::UpdateMemberComputedLocal { .. }
            | LeafOp::ReturnAcc => {}
            _ => self.acc = RegInt::Unknown,
        }
    }
}

/// The accumulator's integrality after running the pass over `ops`, plus the
/// integrality of each written frame slot.
#[cfg(test)]
pub(crate) fn reg_int_provenance(
    ops: &[LeafOp],
    counter: RegInt,
) -> (RegInt, HashMap<usize, RegInt>) {
    reg_int_provenance_seeded(ops, counter, &HashSet::new())
}

/// [`reg_int_provenance`] with the LICM-proven int32 slots seeded.
pub(crate) fn reg_int_provenance_seeded(
    ops: &[LeafOp],
    counter: RegInt,
    proven_int: &HashSet<usize>,
) -> (RegInt, HashMap<usize, RegInt>) {
    let mut pass = IntProvenance::new(counter).seeded(proven_int);
    for op in ops {
        pass.step(op);
    }
    (pass.acc, pass.slots)
}

/// The accumulator's integrality after running the pass over `ops` — the
/// prefix query the A2 RHS proof and the `%` guard elision both use.
#[cfg(test)]
pub(crate) fn reg_int_acc(ops: &[LeafOp], counter: RegInt) -> RegInt {
    reg_int_provenance(ops, counter).0
}

/// [`reg_int_acc`] with the LICM-proven int32 slots seeded.
fn reg_int_acc_seeded(ops: &[LeafOp], counter: RegInt, proven_int: &HashSet<usize>) -> RegInt {
    reg_int_provenance_seeded(ops, counter, proven_int).0
}

/// The lattice transfer for a binary op given each operand's integrality.
/// `rhs_nonzero` is the caller's proof that the right operand is a nonzero
/// constant (only the constant forms can supply it) — `%` is integral only
/// then, since a zero divisor yields `NaN`.
pub(crate) fn combine_reg_int(
    left: RegInt,
    op: BinaryOp,
    right: RegInt,
    rhs_nonzero: bool,
) -> RegInt {
    use BinaryOp::*;
    match op {
        // `ToInt32` is total, so these are always a signed i32 bit pattern.
        BitAnd | BitXor | BitOr | LeftShift | RightShift => RegInt::Int,
        // `ToUint32` is total but can exceed the signed i32 range.
        UnsignedRightShift => RegInt::Integer,
        Add | Sub | Mul => {
            if left == RegInt::Unknown || right == RegInt::Unknown {
                RegInt::Unknown
            } else {
                RegInt::Integer
            }
        }
        Rem => {
            if left >= RegInt::Integer && right >= RegInt::Integer && rhs_nonzero {
                RegInt::Integer
            } else {
                RegInt::Unknown
            }
        }
        // `Div`/`Exp` can be fractional, the relational/`in`/`instanceof`
        // operators yield a Boolean, and the rest (comparisons) are unknown.
        _ => RegInt::Unknown,
    }
}

/// The constant's integrality: `Int` inside the i32 range, `Integer` for any
/// other finite integral Number, else `Unknown` (`NaN`, the infinities, a
/// non-Number, or a fractional value).
pub(crate) fn const_reg_int(value: Value) -> RegInt {
    value.as_number().map_or(RegInt::Unknown, f64_reg_int)
}

fn f64_reg_int(n: f64) -> RegInt {
    if int32_of(n).is_some() {
        RegInt::Int
    } else if n.is_finite() && n.fract() == 0.0 {
        RegInt::Integer
    } else {
        RegInt::Unknown
    }
}

/// `ToNumeric(x) ± 1`: an `Int` can leave the i32 range at the boundary, so
/// the update only preserves `Integer`.
fn update_reg_int(value: RegInt) -> RegInt {
    match value {
        RegInt::Unknown => RegInt::Unknown,
        _ => RegInt::Integer,
    }
}

/// `SLAG_BUILDER_LENGTH` seam (default on): whether a planned append loop may
/// also read the accumulator's `.length` (lowered to `BuilderLength`) and carry
/// other slot-independent work. That is what lets
/// `for (...) { s += x; n += s.length; }` use the builder instead of boxing `s`
/// per append. `=0` restores the exact `<load>, BinStoreReg` shape for A/B.
fn builder_length_enabled() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLAG_BUILDER_LENGTH").is_none_or(|value| value != "0"))
}

/// A leaf op that only reads a value with no user-observable side
/// effect (no getters, no calls, no coercion) — the append RHS the builder
/// planner accepts.
fn is_pure_load(op: &LeafOp) -> bool {
    matches!(
        op,
        LeafOp::LoadReg { .. }
            | LeafOp::LoadContext { .. }
            | LeafOp::LoadPerIter { .. }
            | LeafOp::LoadConst(_)
            | LeafOp::LoadCounter
    )
}

/// The four inline arithmetic shapes (`is_inline_arith`) on two f64s — the
/// register ops' fast path without the `Value` round-trip. The compile gate
/// admits only these ops here.
pub(crate) fn num_arith(op: BinaryOp, lhs: f64, rhs: f64) -> f64 {
    match op {
        BinaryOp::Add => lhs + rhs,
        BinaryOp::Sub => lhs - rhs,
        BinaryOp::Mul => lhs * rhs,
        BinaryOp::Div => lhs / rhs,
        _ => {
            debug_assert!(false, "non-arith op in num_arith");
            lhs
        }
    }
}

/// Route B: the RHS chains [`LeafOp::BinStoreNum`] can compute inline. A single
/// leading op (`LoadCounter`/`LoadConst(Number)`) or a counter-plus-immediate
/// pair (`LoadCounter` + `BinImm`) collapses into the store, dropping the
/// accumulator round-trip; anything else keeps `NumRhs::Acc`.
fn rhs_recipe(prefix: &[LeafOp], proven: &HashSet<usize>) -> Option<NumRhs> {
    match prefix {
        [LeafOp::LoadCounter] => Some(NumRhs::Counter),
        [LeafOp::LoadConst(value)] => value.as_number().map(NumRhs::Imm),
        [LeafOp::LoadReg { slot, tdz: false }] if proven.contains(slot) => {
            Some(NumRhs::Slot(*slot))
        }
        [LeafOp::LoadCounter, LeafOp::BinImm { op, imm }] if is_inline_arith(*op) => {
            Some(NumRhs::CounterImm { op: *op, imm: *imm })
        }
        [
            LeafOp::LoadCounter,
            LeafOp::BinImm { op: op1, imm: imm1 },
            LeafOp::BinImm { op: op2, imm: imm2 },
        ] if is_inline_arith(*op1) && is_inline_arith(*op2) => Some(NumRhs::CounterImm2 {
            op1: *op1,
            imm1: *imm1,
            op2: *op2,
            imm2: *imm2,
        }),
        _ => None,
    }
}

/// Route B: whether a register op reads or writes the frame slot.
fn leaf_op_touches_slot(op: &LeafOp, slot: usize) -> bool {
    let operand = |operand: &RegOperand| match operand {
        RegOperand::Reg { slot: s, .. } | RegOperand::PostInc { slot: s, .. } => *s == slot,
        _ => false,
    };
    match op {
        LeafOp::LoadReg { slot: s, .. }
        | LeafOp::BinReg { slot: s, .. }
        | LeafOp::StoreReg { slot: s, .. }
        | LeafOp::BinLeftReg { slot: s, .. }
        | LeafOp::BinStoreReg { slot: s, .. }
        | LeafOp::BinStoreNum { slot: s, .. }
        | LeafOp::BinStoreInt { slot: s, .. }
        | LeafOp::UpdateReg { slot: s, .. }
        | LeafOp::BinImmLocal { slot: s, .. }
        | LeafOp::BinCtxReg { slot: s, .. }
        | LeafOp::StoreMemberNameLocal { object_slot: s, .. }
        | LeafOp::GetMemberNameLocal { object_slot: s, .. }
        | LeafOp::PushReg { slot: s, .. } => *s == slot,
        LeafOp::CallFastSlot { callee_slot, .. } => *callee_slot == slot,
        LeafOp::StoreMemberComputedLocal { object_slot, key } => {
            *object_slot == slot || operand(key)
        }
        LeafOp::StoreMemberComputedSlot {
            object_slot,
            key,
            value,
        } => *object_slot == slot || operand(key) || operand(value),
        LeafOp::CompoundMemberComputedLocal {
            object_slot,
            key,
            rhs,
            ..
        } => *object_slot == slot || operand(key) || operand(rhs),
        LeafOp::CompoundMemberNameLocal {
            object_slot, rhs, ..
        } => *object_slot == slot || operand(rhs),
        LeafOp::UpdateMemberComputedLocal {
            object_slot, key, ..
        } => *object_slot == slot || operand(key),
        LeafOp::GetMemberComputedLocal {
            object_slot, key, ..
        } => *object_slot == slot || operand(key),
        LeafOp::StoreMemberName { value, .. } => operand(value),
        LeafOp::StoreMemberComputed { key, value } => operand(key) || operand(value),
        LeafOp::GetMemberComputed { key } => operand(key),
        _ => false,
    }
}

/// Route B: whether the step writes the frame slot (conservatively for the
/// wholesale destructuring binds, which can write any slot).
fn step_writes_slot(step: &Step, slot: usize) -> bool {
    match step {
        Step::InitLocal { slot: s }
        | Step::StoreLocal { slot: s }
        | Step::FusedStoreLocal { slot: s }
        | Step::UpdateLocal { slot: s, .. }
        | Step::Inc { slot: s }
        | Step::Dec { slot: s }
        | Step::CreateArguments { slot: s, .. }
        | Step::ForOfNextBindLocal { slot: s, .. }
        | Step::ForOfBindLocal { slot: s } => *s == slot,
        Step::FastLoopStore { var, num } => {
            matches!(var, FastLoopVar::Slot(s) if *s == slot) || *num == Some(slot)
        }
        Step::Destructure { .. } | Step::DeclInit { .. } => true,
        _ => false,
    }
}

/// Route B: whether the already-emitted prefix is straight-line — no control
/// exit and no jump that could re-enter or skip the loop's bind. That is what
/// makes "the entry init executes exactly once, unconditionally" true without
/// needing to resolve the (still unpatched) label targets. A hoist guard
/// (`HoistMemberGuard`/`HoistGlobalGuard`) is allowed: its target is a forward
/// fixup to the LICM general copy, which is emitted after this loop, so it
/// cannot re-enter or skip the bind.
fn prefix_is_straight_line(steps: &[Step]) -> bool {
    steps.iter().all(|step| {
        (step_targets(step).is_empty()
            || matches!(
                step,
                Step::HoistMemberGuard { .. } | Step::HoistGlobalGuard { .. }
            ))
            && !matches!(
                step,
                Step::Return
                    | Step::Throw { .. }
                    | Step::Break { .. }
                    | Step::Continue { .. }
                    | Step::TailCallSelf { .. }
                    | Step::TailCallSelfCheck { .. }
                    | Step::TailCallSelfVector
                    | Step::TailCallSelfCheckVector
            )
    })
}

/// Route B: whether the accumulator provably holds a Number just before
/// `ops[upto]`, mirroring the register executor's own value semantics (the
/// JIT's slice-A `acc_is_number`). Conservative: an op it cannot account for
/// loses the proof.
fn run_acc_is_number(ops: &[LeafOp], upto: usize, proven: &HashSet<usize>) -> bool {
    let mut known = false;
    for op in &ops[..upto] {
        known = match op {
            LeafOp::LoadCounter => true,
            LeafOp::LoadConst(value) => value.is_number(),
            // A guard-proven Number slot (a hoisted invariant RHS) is known.
            LeafOp::LoadReg { slot, tdz: false } if proven.contains(slot) => true,
            LeafOp::BinImm { op, .. } => known && is_inline_arith(*op),
            LeafOp::BinConst { op, value } => known && value.is_number() && is_inline_arith(*op),
            LeafOp::UpdateAcc { .. } => known,
            LeafOp::LoadReg { .. }
            | LeafOp::LoadContext { .. }
            | LeafOp::LoadPerIter { .. }
            | LeafOp::BinReg { .. }
            | LeafOp::BinContext { .. }
            | LeafOp::BinPerIter { .. }
            | LeafOp::BinCtxReg { .. }
            | LeafOp::BinImmLocal { .. }
            | LeafOp::BinAccPop { .. }
            | LeafOp::BinLeftReg { .. }
            | LeafOp::BinStoreReg { .. }
            | LeafOp::BinStoreNum { .. }
            | LeafOp::BinStoreInt { .. }
            | LeafOp::GetMemberName { .. }
            | LeafOp::GetMemberComputed { .. }
            | LeafOp::GetMemberNameLocal { .. }
            | LeafOp::GetMemberComputedLocal { .. }
            | LeafOp::CompoundMemberNameLocal { .. }
            | LeafOp::CallFastSlot { .. }
            | LeafOp::CallFast { .. }
            | LeafOp::CallFastIdent { .. } => false,
            _ => known,
        };
    }
    known
}

/// Whether the body contains a `Step::CallApply` site (M10): the JIT's
/// per-run context snapshots the realm's `apply`/`call` intrinsic bits
/// only for bodies with one.
pub(crate) fn body_has_call_apply(steps: &[Step]) -> bool {
    steps
        .iter()
        .any(|step| matches!(step, Step::CallApply { .. }))
}

/// Whether the body contains a `Step::CallIntrinsic` site: the JIT's per-run
/// context snapshots the realm's intrinsic identity bits only for such bodies.
pub(crate) fn body_has_call_intrinsic(steps: &[Step]) -> bool {
    steps
        .iter()
        .any(|step| matches!(step, Step::CallIntrinsic { .. }))
}

/// The distinct names a body reads through the env chain (`Step::LoadIdent`),
/// in first-use order: what [`Vm::global_reads_are_unshadowed`] has to check
/// before the global-value cell may serve those reads.
pub(crate) fn collect_ident_names(steps: &[Step]) -> Vec<crux::AtomId> {
    let mut names: Vec<crux::AtomId> = Vec::new();
    for step in steps {
        if let Step::LoadIdent { name }
        | Step::StoreIdent { name }
        | Step::ResolveIdentStore { name }
        | Step::CallFastIdent { name, .. } = step
            && !names.contains(name)
        {
            names.push(*name);
        }
    }
    names
}

/// Cut 25: whether `step` is safe to run on the CALLER's Vm (a certified
/// body whose every step allows it is a *leaf* — see [`CompiledBody::leaf`]).
/// Every step that re-enters the VM with a fresh frame (calls/constructs),
/// reads the running execution context — the caller's, when inlined — or
/// touches a VM stack the caller's abrupt-completion machinery walks
/// (try/pending/for-of/for-in/destructure/env) disqualifies the body. The
/// remaining steps touch only the value stack, the frame, the capture
/// context, the global cache, and the completion register, all of which the
/// inline run saves and restores.
pub(crate) fn steps_are_leaf(steps: &[Step]) -> bool {
    steps.iter().all(|step| {
        !matches!(
            step,
            // A debug point is consulted by the interpreter driver only, and a
            // leaf body runs its steps in place on the caller's `Vm` with the
            // caller's `pause_ok`: a point honoured there would try to park an
            // activation that has no `Vm` of its own. A body compiled under a
            // session is therefore never a leaf, which is the same trade the
            // session makes when it refuses the JIT and the certified nested
            // lane (`.notes/chromium-facade.md` section 14.4).
            Step::DebugCheck { .. }
                // Re-entry: a nested call/construct/tagged template runs on its
                // own Vm. A leaf must contain none, so it cannot recurse.
                | Step::Call { .. }
                | Step::CallFast { .. }
                | Step::CallIntrinsic { .. }
                | Step::CallFastGlobal { .. }
                | Step::CallFastIdent { .. }
                | Step::CallFastSlot { .. }
                | Step::CallFastSlotStore { .. }
                | Step::CallFastGlobalStore { .. }
                // `CallApply` is a call site like the rest: it resolves the
                // callee's `call`/`apply` and, when that is not the realm's
                // intrinsic, withdraws the call for the driver to perform — the
                // same re-entry every other call step disqualifies a leaf for.
                // Omitting it made a body containing one leaf-eligible, and the
                // withdrawal then escaped as "withdrawn call escaped a leaf body"
                // (deno's `node:stream` `Readable.from` is the reachable case).
                | Step::CallApply { .. }
                | Step::TailCall { .. }
                | Step::TailCallFast { .. }
                | Step::TailCallFastGlobal { .. }
                | Step::TailCallFastSlot { .. }
                | Step::TailCallSelf { .. }
                | Step::TailCallSelfCheck { .. }
                | Step::TailCallSelfVector
                | Step::TailCallSelfCheckVector
                | Step::TailTaggedTemplate(_)
                | Step::Construct { .. }
                | Step::ConstructFast { .. }
                | Step::SuperCall
                | Step::PushSuperCtor
                | Step::TaggedTemplate(_)
                | Step::ImportCall { .. }
                | Step::ImportMeta
                | Step::ArgsBase
                | Step::ArgsPush
                | Step::ArgsSpread
                // The running execution context's env: an inlined body sees
                // the caller's env, so every reference-resolution and
                // reference-machinery step is out.
                | Step::LoadIdent { .. }
                | Step::StoreIdent { .. }
                | Step::ResolveIdentStore { .. }
                | Step::ResolveVarIdent { .. }
                | Step::GetVarReference
                | Step::GetVarReferenceThis
                | Step::PutVarReference
                | Step::PutVarReferenceOp { .. }
                | Step::UpdateVarReference { .. }
                | Step::PopVarReference
                | Step::DeleteIdent { .. }
                | Step::TypeofIdent { .. }
                | Step::UpdateIdent { .. }
                | Step::ResolveMemberRefName { .. }
                | Step::ResolveMemberRefComputed
                | Step::ResolvePrivateRef { .. }
                | Step::ResolveSuperRefName { .. }
                | Step::ResolveSuperRefComputed
                | Step::GetSuperBase
                | Step::GetSuperName { .. }
                | Step::GetSuperComputed
                | Step::GetSuperKeyComputed
                | Step::GetSuperComputedKeep
                | Step::AssignSuperName { .. }
                | Step::AssignSuperComputed { .. }
                | Step::DeleteSuper
                | Step::PrivateIn { .. }
                | Step::UpdateSuperName { .. }
                | Step::UpdateSuperComputed { .. }
                | Step::UpdatePrivate { .. }
                | Step::AssignPrivate { .. }
                | Step::NewTarget
                | Step::ThisValue
                // Closure creation captures the running context's env.
                | Step::CreateFunction { .. }
                | Step::CreateArrow { .. }
                | Step::FunctionDecl { .. }
                | Step::FunctionDeclInit { .. }
                | Step::ObjectMethodName { .. }
                | Step::ObjectMethodComputed { .. }
                | Step::ObjectAccessorName { .. }
                | Step::ObjectAccessorComputed { .. }
                | Step::SetFunctionName { .. }
                // Environment machinery (block/with/try/using/per-iteration
                // envs): writes the env stack the caller's unwinds walk.
                | Step::EnterBlock { .. }
                | Step::LeaveBlock
                | Step::EnterWith
                | Step::EnterTry { .. }
                | Step::Exit { .. }
                | Step::CatchBind { .. }
                | Step::FinallyEnd
                | Step::PerIteration { .. }
                | Step::EnterLoopEnv { .. }
                | Step::EnterIterTdzEnv { .. }
                | Step::LeaveIterTdzEnv
                | Step::EnterPerIteration { .. }
                | Step::UsingInit { .. }
                | Step::DeclInit { .. }
                // The per-iteration READS are leaf-safe (Cut 28): a closure
                // body's `LoadPerIteration`/`StorePerIteration`/
                // `UpdatePerIteration` target its own captured per-iteration
                // env through `lexical_env`, which the inline run sets; the
                // env-CREATING steps above stay excluded.
                // `Break`/`Continue` (gap-close M6 follow-up): a leaf's
                // compiled run keeps the fused-loop counter in machine state
                // synced to the binding by a single `FastLoopStore` at the
                // loop's end step, and a transfer out of the loop — a `break`
                // to the loop end or a labeled `break`/`continue` to an
                // enclosing label — jumps the machine code past that step
                // mid-run, leaving the caller's Vm inconsistent when the body
                // is leaf-inlined (the JIT leaf run of such a body corrupted
                // the caller: blank output / wrong calls after the leaf
                // returned). A switch's breaks never reach a leaf (the
                // switch steps are excluded below); the leaf-eligible
                // transfers all exit the body's own loop or label, so such
                // bodies run the general path (their own frame/buffer),
                // which is exact.
                | Step::Break { .. }
                | Step::Continue { .. }
                // Iterator machinery: protocol calls plus the for-of/for-in
                // stacks the caller's break/return/throw paths close.
                | Step::ForInBegin { .. }
                | Step::ForInNext { .. }
                | Step::ForInBind { .. }
                | Step::ForInRestore
                | Step::ForOfBegin { .. }
                | Step::ForOfNext { .. }
                | Step::ForOfNextBindLocal { .. }
                | Step::ForOfBind { .. }
                | Step::ForOfBindLocal { .. }
                | Step::ForOfBindGlobal { .. }
                | Step::ForOfRestore
                | Step::ForOfClose
                | Step::AsyncForOfBegin { .. }
                | Step::AsyncForOfNext
                | Step::AsyncForOfTest { .. }
                | Step::AsyncForOfBind { .. }
                | Step::AsyncForOfRestore
                | Step::AsyncForOfClose
                | Step::ObjectSpread
                | Step::ArraySpread
                | Step::Destructure { .. }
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
                // Suspension.
                | Step::Yield { .. }
                | Step::Await { .. }
                | Step::YieldStarBegin
                | Step::YieldStarNext { .. }
                | Step::YieldStarResume { .. }
                | Step::AsyncYieldStarBegin
                | Step::AsyncYieldStarNext { .. }
                | Step::AsyncYieldStarInspect { .. }
                | Step::AsyncYieldStarResume { .. }
                // Control machinery the inline run cannot reproduce (never
                // certified, listed for completeness).
                | Step::SwitchDisc
                | Step::SwitchTest { .. }
                | Step::ClassBegin { .. }
                | Step::ClassHeritage
                | Step::ClassKeyToPropertyKey
                | Step::ClassFinish { .. }
                | Step::RegExpLiteral { .. }
                // `CreateArguments` (Cut 60): the unmapped form's
                // `vm.call_args` is only filled by `setup_certified_frame` on
                // the non-leaf path, and the mapped form reads the running
                // context's `function` (the caller's, when inlined). Both stay
                // out of leaves.
                | Step::CreateArguments { .. }
                | Step::DeferArguments
                | Step::AddChain { .. }
                // The TDZ re-arm of a block entry has no leaf form: it
                // declines the leaf lane and runs on the general path.
                | Step::ResetTdz { .. }
        ) && !string_literal_step_reads_body(step)
            // An ACTIVE builder loop must not be leaf-inlined (its
            // builder lives on the running Vm); the inert placeholder
            // (`None`) is a no-op and stays leaf-eligible.
            && !matches!(
                step,
                Step::BuilderBind { slot: Some(_) } | Step::BuilderStore { slot: Some(_) }
            )
    })
}

/// Cut 54: a step whose JIT lowering reads its payload back from the RUNNING
/// body via `JitCallContext::body` (a step-index helper). An inlined leaf's
/// helpers see the CALLER's body, so these must not inline — they run on the
/// general path with their own Vm/context instead (where `ctx.body` is the
/// callee's own). `TemplateSub` is safe (it takes its operand by value); the
/// join carries its `quasis` payload in the step.
fn string_literal_step_reads_body(step: &Step) -> bool {
    match step {
        Step::PushStr(_) | Step::TemplateJoin { .. } => true,
        Step::Push(value) => value_is_heap(value),
        // Cut 72's fused literal create reads its `names` payload back from
        // the running body. An inlined leaf's helper would see the caller's
        // body and misread an unrelated step (unreachable panic).
        Step::ObjectFast { .. } => true,
        Step::RunRegBody { ops } => ops.iter().any(leaf_op_has_heap_const),
        _ => false,
    }
}

fn value_is_heap(value: &Value) -> bool {
    matches!(value.kind(), ValueKind::String(_) | ValueKind::BigInt(_))
}

fn leaf_op_has_heap_const(op: &LeafOp) -> bool {
    let operand =
        |operand: &RegOperand| matches!(operand, RegOperand::Const(value) if value_is_heap(value));
    match op {
        LeafOp::LoadConst(value) | LeafOp::BinConst { value, .. } => value_is_heap(value),
        LeafOp::StoreMemberName { value, .. } => operand(value),
        LeafOp::StoreMemberComputed { key, value } => operand(key) || operand(value),
        LeafOp::StoreMemberComputedSlot { key, value, .. } => operand(key) || operand(value),
        LeafOp::StoreMemberComputedLocal { key, .. } => operand(key),
        LeafOp::CompoundMemberComputedLocal { key, rhs, .. } => operand(key) || operand(rhs),
        LeafOp::CompoundMemberNameLocal { rhs, .. } => operand(rhs),
        LeafOp::UpdateMemberComputedLocal { key, .. } => operand(key),
        LeafOp::GetMemberComputed { key, .. } | LeafOp::GetMemberComputedLocal { key, .. } => {
            operand(key)
        }
        _ => false,
    }
}

/// One value on the lowering's shadow stack: a `Load*`/`Push` result. `Acc`
/// is the value currently held by the register executor's accumulator (the
/// only value that can sit at the bottom of a binary pair). Carried by
/// [`LeafOp::StoreMemberName`] for the value operand (the binary ops encode
/// the operand source in their variants instead).
#[derive(Debug, Clone)]
pub enum RegOperand {
    Acc,
    /// The value was spilled onto the value stack by `PushAcc` (Cut 35
    /// slice 10): it is consumed by `BinAccPop`'s pop, not by any load.
    Spilled,
    /// The accumulator-loop counter (Cut 35 slice 16): the body read it
    /// via `Step::PushAcc`; a `LoadCounter` (or a member op's operand
    /// resolution) reads the dedicated `Vm::loop_counter` field directly —
    /// no stack round-trip since slice 21. At most two reads per run (the
    /// computed-store key + value shape; the lowering guard caps the
    /// `PushAcc` count).
    Counter,
    Reg {
        slot: usize,
        tdz: bool,
    },
    /// A post-increment/--decrement key (`a[l++] = v`): loading the operand
    /// reads the slot, writes the update back, and yields the OLD value —
    /// exactly what `Step::UpdateLocal` with `prefix: false` computes. Only
    /// the computed member store consumes it (any other position — a read
    /// key, a binary operand, a plain store value — keeps the body on the
    /// step path, where the `UpdateLocal` step's ordering is preserved).
    PostInc {
        slot: usize,
        tdz: bool,
        op: UpdateOp,
    },
    /// A capture-context binding: `depth` hops out from the leaf's body
    /// context (0 = its own). Narrow fields keep `RegOperand` at 16 bytes:
    /// a wider variant would grow every operand in a `RunRegBody` op array.
    Ctx {
        depth: u32,
        index: u32,
    },
    PerIter {
        index: usize,
    },
    Const(Value),
}

/// The frame source for a register-leaf run (Cut 35 slice 1): the caller's
/// argument region aliased directly, or a pushed frame built from the
/// copied arguments.
#[derive(Clone, Copy)]
pub(crate) enum LeafFrame<'a> {
    /// Overlay the frame on the caller's argument region at `stack[base..]`
    /// (every frame slot is a present parameter — no copy, no push).
    Alias(usize),
    /// Cut 35 slice 23: the frame IS the caller's frame at `base..` — the
    /// caller's `leaf_frame_base` stays active and `leaf_frame_offset`
    /// addresses its slots directly (a read-only-param register leaf: no
    /// copy, no push, nothing to unwind).
    CallerSlots { base: usize },
    /// Build the frame at the stack top from `args` (missing arguments stay
    /// `undefined`, spec 10.2.11).
    Pushed(&'a [Value]),
}

/// Load an operand into the accumulator (a no-op when it is already there).
fn load_operand(ops: &mut Vec<LeafOp>, operand: RegOperand) -> bool {
    match operand {
        RegOperand::Acc => true,
        RegOperand::Reg { slot, tdz } => {
            ops.push(LeafOp::LoadReg { slot, tdz });
            true
        }
        // A post-increment is only a member-store key (its write-back cannot
        // be a general load — `x = l++` stays on the step path).
        RegOperand::PostInc { .. } => false,
        RegOperand::Ctx { depth, index } => {
            ops.push(LeafOp::LoadContext { depth, index });
            true
        }
        RegOperand::PerIter { index } => {
            ops.push(LeafOp::LoadPerIter { index });
            true
        }
        RegOperand::Const(value) => {
            ops.push(LeafOp::LoadConst(value));
            true
        }
        // A spilled value sits on the value stack; only `BinAccPop` can
        // bring it back.
        RegOperand::Spilled => false,
        // The counter lives in the dedicated field; `LoadCounter` reads it.
        RegOperand::Counter => {
            ops.push(LeafOp::LoadCounter);
            true
        }
    }
}

/// A hidden frame slot beyond the named bindings, for a value the register
/// lowering must keep across an op that reuses the accumulator (the
/// `a[k & M] = (k & N)` key). Hidden slots are never named and never carry the
/// TDZ marker, so writing one is unobservable; they grow the frame by one word
/// per spill site.
fn alloc_scratch_slot(scope: &mut ScopeInfo) -> usize {
    let slot = scope.frame_size;
    scope.frame_size += 1;
    scope.tdz_store.push(false);
    // `args_alias` was computed when the frame was exactly the params. A
    // scratch slot makes the frame larger, and the inline-leaf alias gate
    // (`argc == frame_size`) would then admit a call with one extra argument
    // and let a scratch write land in the caller's argument region.
    scope.args_alias = false;
    slot
}

/// Spill the live accumulator value before an op loads into the accumulator:
/// walk the shadow from the top for its `Acc` marker and move the value into a
/// hidden scratch slot, so it is re-readable as a plain `Reg` operand. Entries
/// above the marker are virtual (re-read at their consumption), so one store
/// preserves the value. Returns `false` when a `Spilled` marker sits above a
/// live `Acc` — a state the lowering must not accept, because the scratch would
/// not be the value that entry denotes.
fn spill_live_acc(scope: &mut ScopeInfo, ops: &mut Vec<LeafOp>, stack: &mut [RegOperand]) -> bool {
    for entry in stack.iter_mut().rev() {
        match entry {
            RegOperand::Acc => {
                let slot = alloc_scratch_slot(scope);
                ops.push(LeafOp::StoreReg { slot, tdz: false });
                *entry = RegOperand::Reg { slot, tdz: false };
                return true;
            }
            RegOperand::Spilled => return false,
            _ => {}
        }
    }
    true
}

/// Spill the live accumulator in front of a register-lane call's operand
/// materialization — unless it is the LAST operand and every operand ahead of
/// it is a frame slot. `PushReg` leaves the accumulator alone, so those operands
/// materialize without disturbing the value the trailing `PushAcc` still has to
/// push; every other operand form loads through the accumulator and would
/// clobber it (a call's `this`/callee pair, as in `a.m()(x)`). The spill is not
/// free — a frame slot plus a store and a reload per call — and a computed
/// call's argument IS the accumulator (`fib(n - 1)`), so this is the hot shape.
/// Anything else spills as before.
fn spill_for_call(scope: &mut ScopeInfo, ops: &mut Vec<LeafOp>, stack: &mut [RegOperand]) -> bool {
    let safe = matches!(stack.last(), Some(RegOperand::Acc))
        && stack[..stack.len() - 1]
            .iter()
            .all(|operand| matches!(operand, RegOperand::Reg { .. }));
    if safe {
        return true;
    }
    spill_live_acc(scope, ops, stack)
}

/// Materialize a shadow operand onto the machine stack — a register-lane
/// call's `this`, callee, or argument slot. A frame slot pushes directly
/// (`PushReg` leaves the accumulator alone); every other re-readable operand
/// goes through the (by then spilled) accumulator. `false` for an operand the
/// single-accumulator model cannot re-read (a post-increment write-back, an
/// already spilled value), which keeps the step on the step path.
fn push_operand(ops: &mut Vec<LeafOp>, operand: &RegOperand) -> bool {
    if let RegOperand::Reg { slot, tdz } = operand {
        ops.push(LeafOp::PushReg {
            slot: *slot,
            tdz: *tdz,
        });
        return true;
    }
    if !load_operand(ops, operand.clone()) {
        return false;
    }
    ops.push(LeafOp::PushAcc);
    true
}

/// Collapse the `[GetMemberNameLocal, Bin*]` tail a member store of the
/// accumulator can absorb into one [`LeafOp::CompoundMemberNameLocal`]: the
/// read must name the store's own frame slot and property, so the three ops
/// are exactly one member read-modify-write (`o.x op= v`, `o.x = o.x <bop>
/// v`). The store already reads its object late for a `tdz=false` slot, so no
/// user code can write the slot between the read and the write, and the RHS
/// is a pure operand for the same reason. `false` when the tail is not that
/// shape (the caller then emits the store op alone).
///
/// The two absorbed ops belong to EARLIER steps, so a whole-body lowering must
/// not call this: it indexes jump targets by the ops a step's lowering started
/// at, and removing those ops would leave a branch entering past them.
/// Straight-line runs have no interior jump target, so they are safe.
fn fuse_member_name_rmw(ops: &mut Vec<LeafOp>, object_slot: usize, name: crux::AtomId) -> bool {
    if ops.len() < 2 {
        return false;
    }
    let (op, rhs) = match &ops[ops.len() - 1] {
        LeafOp::BinImm { op, imm } => (*op, RegOperand::Const(Value::Number(*imm))),
        LeafOp::BinConst { op, value } => (*op, RegOperand::Const(*value)),
        LeafOp::BinReg {
            op,
            slot,
            tdz: false,
        } => (
            *op,
            RegOperand::Reg {
                slot: *slot,
                tdz: false,
            },
        ),
        _ => return false,
    };
    let same_slot_and_name = matches!(
        ops[ops.len() - 2],
        LeafOp::GetMemberNameLocal {
            object_slot: read_slot,
            tdz: false,
            name: read_name,
        } if read_slot == object_slot && read_name == name
    );
    if !same_slot_and_name {
        return false;
    }
    ops.truncate(ops.len() - 2);
    ops.push(LeafOp::CompoundMemberNameLocal {
        object_slot,
        name,
        op,
        rhs,
    });
    true
}

/// Whether a computed member key operand is re-readable and stable at the
/// fused op's execution point: a `tdz=false` frame slot (getters cannot
/// reach the body's own frame slots) or a constant (immutable). Anything
/// else — a live accumulator value, a spill, a counter, a post-increment —
/// stays on the step path.
fn is_stable_computed_key(operand: &RegOperand) -> bool {
    // A `Counter` (the loop counter field) is stable like a `Const`: the
    // acc-path head updates the field only between iterations, so its
    // value cannot change between the read-side key conversion and the
    // late store-time re-read of a fused computed op.
    matches!(
        operand,
        RegOperand::Reg { tdz: false, .. } | RegOperand::Const(_) | RegOperand::Counter
    )
}

/// Lower a leaf body's straight-line step stream to register ops (Cut 35
/// slice 1). `None` means a step has no register form, the shadow stack
/// holds a value the single-accumulator model cannot address (a right-leaning
/// `a + (b + c)` temp, a `Dup`/`Pop`, a dead `return` followed by code), or
/// the body falls off the end — such bodies keep the step path. The accepted
/// shapes are the left-leaning evaluation orders the hot leaf bodies produce:
/// `return x + 1`, `return x + y` with a captured or per-iteration operand,
/// statement stores feeding a final `return`, and the per-iteration/context
/// reads of the closure bench. The `tdz` bits are precomputed from the scope
/// layout so the executor skips the check for plain `var`/param slots.
/// Lower one step into a register-op stream. `index`/`total` locate the
/// step for the `Return`-is-last rule, `scope` resolves the TDZ flags and
/// allocates a scratch slot when a live accumulator value must survive an op
/// that reuses the accumulator. Returns `None` (the step stays on the step
/// path) when the step has no register form. The state may be partially
/// mutated on rejection — the callers discard it (the whole body, or the
/// uncommitted run tail).
#[allow(clippy::too_many_arguments)]
fn lower_step(
    step: &Step,
    index: usize,
    total: usize,
    next: Option<&Step>,
    scope: &mut ScopeInfo,
    ops: &mut Vec<LeafOp>,
    stack: &mut Vec<RegOperand>,
    counter_reads: &mut usize,
    // Whether a `LoadContextSlot` at depth > 0 may lower to the outer-context
    // ops. Only the whole-body forms allow it: their ops run on the
    // interpreter's register executor (`RunRegBody` ops are also compiled by
    // the JIT, which has no outer-context form).
    allow_outer: bool,
    // Whether the lowering covers the WHOLE body (the `leaf_ops`/`reg_ops`
    // forms) rather than one straight-line segment of a loop body. A whole
    // body may be entered mid-way by a jump, so a `return` that is not the
    // last step is reachable from elsewhere and still lowers; and only a
    // whole body knows the final environment-callee call shape (`reg_ops`
    // is interpreter-only, so the JIT never sees that op).
    whole_body: bool,
    // The body's `env_constant` verdict (see `Step::CallFastIdent`). A
    // segmented loop-body run is lowered mid-body, before the verdict is
    // final, so it passes `false` — the full resolve, never a wrong binding.
    env_constant: bool,
) -> Option<()> {
    match step {
        // A debug point has no register form: lowering one would drop it, and
        // a session would run straight past its own stop (a whole-body program
        // and a lowered loop body both dispatch no steps). Refusing keeps that
        // statement, and the region around it, on the step path — the same
        // trade `steps_are_leaf` makes for the leaf lane. A body compiled with
        // no session holds no points, so the free lanes keep it.
        Step::DebugCheck { .. } => return None,
        Step::Push(value) => stack.push(RegOperand::Const(*value)),
        Step::PushAcc => {
            // At most two accumulator-loop counter reads per body: the
            // computed-store shape `o[k] = <counter-derived value>` reads
            // the counter as the key AND in the value expression. The
            // counter lives in the dedicated field and nothing in the run
            // writes it, so each read resolves the same value (slice 21:
            // no entry push — the ops read the field directly).
            if *counter_reads >= 2 {
                return None;
            }
            *counter_reads += 1;
            stack.push(RegOperand::Counter);
        }
        Step::Dup => {
            // Duplicate the top shadow operand. A loadable operand with no
            // accumulator residency duplicates freely (a `Reg`/`Const`/
            // `Ctx`/`PerIter` source is re-readable at each consumption);
            // an `Acc` value exists once in the accumulator, a `PostInc`
            // would run its write-back twice, and a `Counter` would read
            // the loop counter twice (the single-read guard counts only
            // `PushAcc` steps) — all stay on the step path.
            let top = stack.last()?;
            match top {
                RegOperand::Reg { .. }
                | RegOperand::Const(_)
                | RegOperand::Ctx { .. }
                | RegOperand::PerIter { .. } => stack.push(top.clone()),
                _ => return None,
            }
        }
        Step::Dup2 => {
            // Duplicate the top two shadow operands (the computed
            // compound/update path's `[object, key]` reference pair: the
            // read consumes the dup copies, the originals stay below for
            // the write). Same re-readability rule as `Dup` — each
            // duplicated operand must be loadable again at each
            // consumption. A `Counter` key is re-readable (the dedicated
            // loop-counter field is run-invariant, so the read-side and
            // write-side resolutions see the same value); a `PostInc`
            // would run its write-back twice and stays on the step path.
            let b = stack.pop()?;
            let a = stack.pop()?;
            if !matches!(
                a,
                RegOperand::Reg { .. }
                    | RegOperand::Const(_)
                    | RegOperand::Ctx { .. }
                    | RegOperand::PerIter { .. }
                    | RegOperand::Counter
            ) || !matches!(
                b,
                RegOperand::Reg { .. }
                    | RegOperand::Const(_)
                    | RegOperand::Ctx { .. }
                    | RegOperand::PerIter { .. }
                    | RegOperand::Counter
            ) {
                return None;
            }
            stack.push(a.clone());
            stack.push(b.clone());
            stack.push(a);
            stack.push(b);
        }
        Step::LoadLocal { slot } => {
            let tdz = scope.tdz_store.get(*slot).copied().unwrap_or(false);
            stack.push(RegOperand::Reg { slot: *slot, tdz });
        }
        Step::LoadContextSlot { depth, index } => {
            if *depth == 0 || allow_outer {
                stack.push(RegOperand::Ctx {
                    depth: *depth as u32,
                    index: *index as u32,
                });
            } else {
                return None;
            }
        }
        Step::LoadPerIteration { depth: 0, index } => {
            stack.push(RegOperand::PerIter { index: *index });
        }
        Step::Binary(op) => {
            let right = stack.pop()?;
            let left = stack.pop()?;
            if matches!(right, RegOperand::Counter) {
                // The acc-path loop counter as the RIGHT operand (the
                // `s += i` shape: `i` reads as `PushAcc`). The counter
                // lives in the dedicated field, so it loads into the
                // accumulator without touching the frame; the left
                // operand then combines exactly like the right-in-acc
                // shapes below (`BinAccPop` for a spilled left,
                // `BinLeftReg` for a late-readable frame-slot left). The
                // frame-slot read is safe late for a `tdz=false` slot:
                // nothing in the straight-line run writes it between the
                // counter load and the combine.
                //
                // `LoadCounter` overwrites the accumulator, so a value it
                // still holds (an enclosing expression's left operand) must
                // be spilled first — the `k & MASK` key followed by a
                // counter-derived value is the shape that exposed this.
                if !spill_live_acc(scope, ops, stack) {
                    return None;
                }
                ops.push(LeafOp::LoadCounter);
                match left {
                    RegOperand::Spilled => ops.push(LeafOp::BinAccPop { op: *op }),
                    RegOperand::Reg { slot, tdz: false } => {
                        ops.push(LeafOp::BinLeftReg { op: *op, slot })
                    }
                    _ => return None,
                }
                stack.push(RegOperand::Acc);
            } else if matches!(right, RegOperand::Acc) {
                // The right operand is the accumulator's live value. A
                // spilled left operand combines by popping it back
                // (`BinAccPop`); a frame-slot left operand reads the
                // slot at the combine (`BinLeftReg`) — safe only for
                // `tdz=false` slots, since the slot is read after the
                // accumulator value was computed (a member read's
                // getters cannot reach the body's own frame slots, and
                // the accepted shapes write no slot between the load
                // and the combine). Anything else (a second computed
                // value, a captured/constant left) cannot be held.
                match left {
                    RegOperand::Spilled => ops.push(LeafOp::BinAccPop { op: *op }),
                    RegOperand::Reg { slot, tdz: false } => {
                        ops.push(LeafOp::BinLeftReg { op: *op, slot })
                    }
                    _ => return None,
                }
                stack.push(RegOperand::Acc);
            } else {
                match (left, right) {
                    // Cut 35 slice 14: a captured left with a
                    // frame-slot right fuses into one op (the
                    // `(y) => x + y` leaf: `LoadContext` + `BinReg` —
                    // the env walk and the slot read have no side
                    // effects between them, so the order is unchanged).
                    (RegOperand::Ctx { depth, index }, RegOperand::Reg { slot, tdz }) => {
                        if !spill_live_acc(scope, ops, stack) {
                            return None;
                        }
                        ops.push(LeafOp::BinCtxReg {
                            op: *op,
                            depth,
                            index: index as usize,
                            slot,
                            tdz,
                        });
                        stack.push(RegOperand::Acc);
                    }
                    // Direct-RHS local compounds (`s += t` / `s += 1` with t
                    // a frame slot, a constant, or a capture): load the RHS
                    // into the accumulator and read the frame-slot LEFT at
                    // the combine (`BinLeftReg`), so a following store back
                    // into the SAME slot collapses to `BinStoreReg` — the
                    // RMW is [load RHS, BinStoreReg] instead of [LoadReg
                    // left, BinX, StoreReg]. Both reads are pure (tdz-free
                    // slots, a constant, a capture), so the swapped read
                    // order is unobservable, and the late left-read is the
                    // same contract `BinLeftReg` already has under the
                    // right-in-acc shapes.
                    (
                        RegOperand::Reg { slot, tdz: false },
                        right @ (RegOperand::Reg { tdz: false, .. }
                        | RegOperand::Const(_)
                        | RegOperand::Ctx { .. }
                        | RegOperand::PerIter { .. }),
                    ) => {
                        if !spill_live_acc(scope, ops, stack) {
                            return None;
                        }
                        if !load_operand(ops, right) {
                            return None;
                        }
                        ops.push(LeafOp::BinLeftReg { op: *op, slot });
                        stack.push(RegOperand::Acc);
                    }
                    (left, right) => {
                        if !spill_live_acc(scope, ops, stack) {
                            return None;
                        }
                        if !load_operand(ops, left) {
                            return None;
                        }
                        match right {
                            RegOperand::Reg { slot, tdz } => {
                                ops.push(LeafOp::BinReg { op: *op, slot, tdz });
                            }
                            RegOperand::Ctx { depth, index } => {
                                ops.push(LeafOp::BinContext {
                                    op: *op,
                                    depth,
                                    index,
                                });
                            }
                            RegOperand::PerIter { index } => {
                                ops.push(LeafOp::BinPerIter { op: *op, index });
                            }
                            RegOperand::Const(value) => {
                                ops.push(LeafOp::BinConst { op: *op, value });
                            }
                            // A computed, spilled, or counter right
                            // operand cannot be held while the left
                            // operand loads into the accumulator.
                            RegOperand::Acc
                            | RegOperand::Spilled
                            | RegOperand::Counter
                            | RegOperand::PostInc { .. } => {
                                return None;
                            }
                        }
                        stack.push(RegOperand::Acc);
                    }
                }
            }
        }
        Step::BinaryImm { op, imm } => {
            let left = stack.pop()?;
            match left {
                RegOperand::Reg { slot, tdz } => {
                    // Cut 35 slice 14: a frame-slot left fuses into the
                    // immediate binary (the `return x + 1` leaf: one
                    // dispatch, skipping the load). The op writes the
                    // accumulator, so a live value it still holds must be
                    // spilled first.
                    if !spill_live_acc(scope, ops, stack) {
                        return None;
                    }
                    ops.push(LeafOp::BinImmLocal {
                        op: *op,
                        slot,
                        tdz,
                        imm: *imm,
                    });
                }
                left => {
                    if !spill_live_acc(scope, ops, stack) {
                        return None;
                    }
                    if !load_operand(ops, left) {
                        return None;
                    }
                    ops.push(LeafOp::BinImm { op: *op, imm: *imm });
                }
            }
            stack.push(RegOperand::Acc);
        }
        Step::UpdateLocal { slot, op, prefix } => {
            // A statement-position local update (`l++;` / `++l;` / `l--;`):
            // the immediately-following `SetCompletion` discards the result,
            // so the run stores the update in place and pushes nothing
            // (`UpdateReg` — the shadow stays empty and the run commits at
            // that SetCompletion). An expression-position postfix update is
            // deferred as a `PostInc` operand (`a[l++] = v` keys, `x =
            // l++`): its write-back runs when the operand loads, preserving
            // evaluation order. An expression-position prefix update yields
            // the NEW value and has no register shape.
            if matches!(next, Some(Step::SetCompletion)) {
                let tdz = scope.tdz_store.get(*slot).copied().unwrap_or(false);
                ops.push(LeafOp::UpdateReg {
                    slot: *slot,
                    tdz,
                    op: *op,
                });
            } else if *prefix {
                return None;
            } else {
                let tdz = scope.tdz_store.get(*slot).copied().unwrap_or(false);
                stack.push(RegOperand::PostInc {
                    slot: *slot,
                    tdz,
                    op: *op,
                });
            }
        }
        Step::StoreLocal { slot } | Step::FusedStoreLocal { slot } => {
            let value = stack.pop()?;
            let tdz = scope.tdz_store.get(*slot).copied().unwrap_or(false);
            // Fuse a slot compound's tail: `s op= <rhs>` (or `s = s op
            // <rhs>`) whose RHS resolved into the accumulator lowers to
            // `BinLeftReg` + `StoreReg` back into the SAME slot. The store
            // directly consumes the binary's accumulator result (nothing
            // sits between them), so the pair collapses into one op — the
            // RMW loses a dispatch. Only the `tdz=false` shape fuses: a
            // `BinLeftReg` left is late-read (the lowering already rejected
            // a TDZ slot there), and a `tdz=true` store must keep its
            // uninitialized check. `fused_tail` is `Some(op)` when the
            // store's accumulator value is the direct result of a
            // `BinLeftReg` on the SAME slot — the extract-and-compare ends
            // the `ops.last()` borrow before the in-place rewrite.
            let fused_tail = if !tdz && matches!(value, RegOperand::Acc) {
                match ops.last() {
                    Some(LeafOp::BinLeftReg {
                        op,
                        slot: left_slot,
                    }) if *left_slot == *slot => Some(*op),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(op) = fused_tail {
                ops.pop();
                ops.push(LeafOp::BinStoreReg { op, slot: *slot });
                return Some(());
            }
            if !load_operand(ops, value) {
                return None;
            }
            ops.push(LeafOp::StoreReg { slot: *slot, tdz });
        }
        Step::InitLocal { slot } => {
            let value = stack.pop()?;
            if !load_operand(ops, value) {
                return None;
            }
            ops.push(LeafOp::StoreReg {
                slot: *slot,
                tdz: false,
            });
        }
        Step::AssignMemberName { name, op } => {
            // The step path leaves the assigned value on the value stack (the
            // assignment expression's result) and the register model has no
            // operand for it: only a statement-position store — whose result
            // the following, lowering-skipped `SetCompletion` discards —
            // lowers. An expression-position store (`var d = o.x = v`,
            // `return (o.x = v)`) keeps the body on the step path; lowering it
            // dropped the result, leaving the run's value stack one short, and
            // the next step popped whatever sat beneath it (a local read back
            // the directive string).
            if !matches!(next, Some(Step::SetCompletion)) {
                return None;
            }
            let value = stack.pop()?;
            match op {
                AssignOp::Assign => {
                    let object = stack.pop()?;
                    // `this.x = x` / `o.x = v` (plain `=`): the value is a
                    // direct operand, or a computed value live in the
                    // accumulator when the object is a frame slot (the
                    // store keeps the value in the accumulator and reads
                    // the object from the slot).
                    if matches!(value, RegOperand::Spilled | RegOperand::PostInc { .. }) {
                        // A `PostInc` value would run the write-back after
                        // the nullish check, inverting the step path's
                        // order (`l++` evaluates before [[Set]] throws on a
                        // nullish receiver) — keep it on the step path.
                        return None;
                    }
                    if matches!(value, RegOperand::Acc) {
                        // A computed value: only a `tdz=false` frame-slot
                        // object works (the store reads the slot at store
                        // time, so the value is never clobbered).
                        let RegOperand::Reg { slot, tdz: false } = object else {
                            return None;
                        };
                        if whole_body || !fuse_member_name_rmw(ops, slot, *name) {
                            ops.push(LeafOp::StoreMemberNameLocal {
                                object_slot: slot,
                                name: *name,
                            });
                        }
                    } else {
                        // A direct operand value: load the object into the
                        // accumulator and store (the loop Counter resolves
                        // from the dedicated field at execution time, after
                        // the object load).
                        if !load_operand(ops, object) {
                            return None;
                        }
                        ops.push(LeafOp::StoreMemberName { name: *name, value });
                    }
                }
                op @ (AssignOp::AddAssign
                | AssignOp::SubAssign
                | AssignOp::MulAssign
                | AssignOp::DivAssign
                | AssignOp::RemAssign
                | AssignOp::ExpAssign
                | AssignOp::LeftShiftAssign
                | AssignOp::RightShiftAssign
                | AssignOp::UnsignedRightShiftAssign
                | AssignOp::BitAndAssign
                | AssignOp::BitOrAssign
                | AssignOp::BitXorAssign) => {
                    // A binary compound member assign (`o.x += v`, ...):
                    // decompose into the plain binary on the cached old
                    // value (live in the accumulator) plus a plain store of
                    // the result. Sound because `o.x op= v` ≡ `o.x = o.x
                    // <bop> v` (`apply_compound` is `apply_binary` of the
                    // compound's binary op) — the store is a plain assign
                    // of the computed value, so a setter/chain receiver
                    // runs exactly once on the write. The RHS must be a
                    // pure operand (no side effects between the old read
                    // and the store), and the object a `tdz=false` frame
                    // slot (late-read contract).
                    let old = stack.pop()?;
                    let object = stack.pop()?;
                    if !matches!(old, RegOperand::Acc) {
                        return None;
                    }
                    let RegOperand::Reg {
                        slot: object_slot,
                        tdz: false,
                    } = object
                    else {
                        return None;
                    };
                    let bop = crate::expr::compound_binary(*op);
                    match value {
                        RegOperand::Reg { slot, tdz: false } => ops.push(LeafOp::BinReg {
                            op: bop,
                            slot,
                            tdz: false,
                        }),
                        RegOperand::Const(v) => ops.push(LeafOp::BinConst { op: bop, value: v }),
                        RegOperand::Ctx { depth, index } => ops.push(LeafOp::BinContext {
                            op: bop,
                            depth,
                            index,
                        }),
                        RegOperand::PerIter { index } => {
                            ops.push(LeafOp::BinPerIter { op: bop, index })
                        }
                        // The loop counter as the RHS (`o.x += i`): spill the
                        // cached old value (in the accumulator), load the
                        // counter, and combine by popping the spill back.
                        RegOperand::Counter => {
                            ops.push(LeafOp::PushAcc);
                            ops.push(LeafOp::LoadCounter);
                            ops.push(LeafOp::BinAccPop { op: bop });
                        }
                        _ => return None,
                    }
                    if whole_body || !fuse_member_name_rmw(ops, object_slot, *name) {
                        ops.push(LeafOp::StoreMemberNameLocal {
                            object_slot,
                            name: *name,
                        });
                    }
                }
                // The logical assigns (`&&=`, `||=`, `??=`) short-circuit on
                // the old value and may skip the write — no register form.
                _ => return None,
            }
        }
        Step::UpdateMemberName {
            name,
            op,
            prefix: _,
        } => {
            // A statement-position member update (`o.x++` / `o.x--`): the
            // cached old value (read by the preceding `GetMemberName`, live
            // in the accumulator) updates in place and stores back onto the
            // frame-slot object. The result (old for postfix, new for prefix)
            // is discarded at the statement boundary, so the form is
            // identical for both. An expression-position update leaves its
            // result as an operand — and this form pushes no result — so it
            // must stay on the step path: lowering `a[o.x++] = v` here drops
            // the key operand and misaligns the store (the object/key/value
            // shift, which read `this.buffer` as the key and threw "Cannot
            // set properties of null"). Gate on the statement boundary,
            // exactly like `UpdateLocal`.
            if !matches!(next, Some(Step::SetCompletion)) {
                return None;
            }
            let old = stack.pop()?;
            let object = stack.pop()?;
            if !matches!(old, RegOperand::Acc) {
                return None;
            }
            let RegOperand::Reg {
                slot: object_slot,
                tdz: false,
            } = object
            else {
                return None;
            };
            ops.push(LeafOp::UpdateAcc { op: *op });
            ops.push(LeafOp::StoreMemberNameLocal {
                object_slot,
                name: *name,
            });
        }
        Step::AssignMemberComputed {
            op: AssignOp::Assign,
        } => {
            // Expression-position stores keep their result on the value stack
            // (see `AssignMemberName`): only a statement-position store, result
            // discarded by the skipped `SetCompletion`, lowers here.
            if !matches!(next, Some(Step::SetCompletion)) {
                return None;
            }
            // `o[k] = v` (plain `=` only): the object is the accumulator,
            // the key and value direct operands. A computed value (`Acc`)
            // with a frame-slot object and key (the `o[k] = o[k] + 1`
            // shape — the value computed after the key) stores via
            // `StoreMemberComputedLocal`, which reads the object and key
            // from their slots at store time so the accumulator value is
            // never clobbered; any other computed key/value (`Acc`) cannot
            // be held while the object load overwrites the accumulator and
            // keeps the body on the step path.
            let value = stack.pop()?;
            let key = stack.pop()?;
            let object = stack.pop()?;
            if matches!(value, RegOperand::Acc) {
                // A computed value: the store keeps the value in the
                // accumulator and re-reads the object (a `tdz=false` frame
                // slot) and the key (a `Reg`/`Const` operand) at store time.
                if !is_stable_computed_key(&key) {
                    return None;
                }
                let RegOperand::Reg {
                    slot: object_slot,
                    tdz: false,
                } = object
                else {
                    return None;
                };
                ops.push(LeafOp::StoreMemberComputedLocal { object_slot, key });
                return Some(());
            }
            // A computed key (`Acc`) or a spilled value cannot be held
            // while the object load overwrites the accumulator. A `Counter`
            // (the single per-run loop-counter read, resolved from the
            // dedicated field) and a `PostInc` key (the write-back happens
            // at load time, before the store's nullish check — matching JS
            // evaluation order) are direct operands.
            if matches!(key, RegOperand::Acc | RegOperand::Spilled)
                || matches!(value, RegOperand::Acc | RegOperand::Spilled)
            {
                return None;
            }
            // A `tdz=false` frame-slot object fuses the object load into the
            // store (one dispatch instead of `LoadReg` + `StoreMemberComputed`);
            // any other receiver keeps the separate load.
            if let RegOperand::Reg {
                slot: object_slot,
                tdz: false,
            } = object
            {
                ops.push(LeafOp::StoreMemberComputedSlot {
                    object_slot,
                    key,
                    value,
                });
                return Some(());
            }
            if !load_operand(ops, object) {
                return None;
            }
            ops.push(LeafOp::StoreMemberComputed { key, value });
        }
        Step::AssignMemberComputed {
            op:
                op @ (AssignOp::AddAssign
                | AssignOp::SubAssign
                | AssignOp::MulAssign
                | AssignOp::DivAssign
                | AssignOp::RemAssign
                | AssignOp::ExpAssign
                | AssignOp::LeftShiftAssign
                | AssignOp::RightShiftAssign
                | AssignOp::UnsignedRightShiftAssign
                | AssignOp::BitAndAssign
                | AssignOp::BitOrAssign
                | AssignOp::BitXorAssign),
        } => {
            // A binary compound computed member assign (`o[k] += v`, ...):
            // one fused op (`CompoundMemberComputedLocal`) that converts the
            // key ONCE (the preceding `GetMemberComputedKeep` deferred its
            // read into this op — sound because the RHS is a pure operand
            // whose load emits no op and is stable across the read, so
            // nothing observable runs between the keep and this op), reads
            // the old value, applies the compound, and stores through the
            // same key. The object must be a `tdz=false` frame slot and the
            // key a `Reg`/`Const` operand; the RHS a pure operand
            // (`Reg`/`Const`/`Counter` — a computed `Acc`/spilled value means
            // side-effectful RHS work ran between the keep and here, whose
            // order this op cannot preserve). The logical assigns
            // (`&&=`/`||=`/`??=`) stay on the step path (they short-circuit).
            // Expression-position stores are excluded for the reason in
            // `AssignMemberName`.
            if !matches!(next, Some(Step::SetCompletion)) {
                return None;
            }
            let value = stack.pop()?;
            let key = stack.pop()?;
            let object = stack.pop()?;
            if !matches!(
                value,
                RegOperand::Reg { tdz: false, .. } | RegOperand::Const(_) | RegOperand::Counter
            ) {
                return None;
            }
            if !is_stable_computed_key(&key) {
                return None;
            }
            let RegOperand::Reg {
                slot: object_slot,
                tdz: false,
            } = object
            else {
                return None;
            };
            ops.push(LeafOp::CompoundMemberComputedLocal {
                object_slot,
                key,
                op: *op,
                rhs: value,
            });
        }
        Step::UpdateMemberComputed { op, prefix: _ } => {
            // A statement-position computed member update (`o[k]++` /
            // `o[k]--`): one fused op (`UpdateMemberComputedLocal`) with the
            // once-converted-key read, update, and store. The result (old
            // for postfix, new for prefix) is discarded at the statement
            // boundary, so the form is identical for both; an
            // expression-position update leaves its result unconsumed and
            // the run machinery keeps it on the step path.
            let key = stack.pop()?;
            let object = stack.pop()?;
            if !is_stable_computed_key(&key) {
                return None;
            }
            let RegOperand::Reg {
                slot: object_slot,
                tdz: false,
            } = object
            else {
                return None;
            };
            ops.push(LeafOp::UpdateMemberComputedLocal {
                object_slot,
                key,
                op: *op,
            });
        }
        Step::GetMemberComputedKeep => {
            // The computed compound/update path's read is deferred into the
            // fused `CompoundMemberComputedLocal`/`UpdateMemberComputedLocal`
            // op emitted at the following assign/update step (which converts
            // the key once and shares it between its internal read and
            // write). Here the duplicated `(object, key)` reference pair's
            // copies are consumed — the originals stay on the shadow for the
            // fused op. The op emits nothing: nothing observable runs between
            // this step and the assign (the RHS must be a pure operand for
            // the run to lower, which the assign's arm enforces), so the
            // deferred read is unobservable. A group that cannot lower (a
            // side-effectful RHS, an object that is not a frame slot, a
            // non-Reg/Const key) discards the whole run at the assign and
            // keeps the step path.
            let key = stack.pop()?;
            let object = stack.pop()?;
            if !is_stable_computed_key(&key) {
                return None;
            }
            if !matches!(object, RegOperand::Reg { tdz: false, .. }) {
                return None;
            }
        }
        Step::GetMemberName { name } => {
            // `o.x` (in value position): a frame-slot object fuses the
            // load into the read (`GetMemberNameLocal`, one dispatch);
            // any other object loads into the accumulator first. A live
            // accumulator below the object (the `o.a + o.b` shape) is
            // spilled so the read can overwrite it.
            let object = stack.pop()?;
            match object {
                RegOperand::Reg { slot, tdz } => {
                    if !spill_live_acc(scope, ops, stack) {
                        return None;
                    }
                    ops.push(LeafOp::GetMemberNameLocal {
                        object_slot: slot,
                        tdz,
                        name: *name,
                    });
                }
                object => {
                    if !matches!(object, RegOperand::Acc) && !spill_live_acc(scope, ops, stack) {
                        return None;
                    }
                    if !load_operand(ops, object) {
                        return None;
                    }
                    ops.push(LeafOp::GetMemberName { name: *name });
                }
            }
            stack.push(RegOperand::Acc);
        }
        Step::GetMemberComputed => {
            // `o[k]`: a frame-slot object fuses the load into the read
            // (`GetMemberComputedLocal`, one dispatch). Any other object
            // loads into the accumulator first, so a computed key cannot
            // be held then; a spilled key cannot be re-read; and a live
            // accumulator below the object is spilled before the load.
            //
            // An `Acc` key with a frame-slot object is the `k & MASK` head
            // of the typed-array loops: the key is the live accumulator and
            // the object comes from its slot, so nothing clobbers the key.
            // A live `Acc` below the key would mean the accumulator was
            // reused without a spill; refuse it rather than push the key as
            // the lower value.
            let key = stack.pop()?;
            let object = stack.pop()?;
            if matches!(key, RegOperand::Spilled) {
                return None;
            }
            match object {
                RegOperand::Reg { slot, tdz } => {
                    if matches!(key, RegOperand::Acc) {
                        if stack.iter().any(|entry| matches!(entry, RegOperand::Acc)) {
                            return None;
                        }
                    } else if !spill_live_acc(scope, ops, stack) {
                        return None;
                    }
                    ops.push(LeafOp::GetMemberComputedLocal {
                        object_slot: slot,
                        tdz,
                        key,
                    });
                }
                object => {
                    if matches!(key, RegOperand::Acc) {
                        return None;
                    }
                    if !matches!(object, RegOperand::Acc) && !spill_live_acc(scope, ops, stack) {
                        return None;
                    }
                    if !load_operand(ops, object) {
                        return None;
                    }
                    ops.push(LeafOp::GetMemberComputed { key });
                }
            }
            stack.push(RegOperand::Acc);
        }
        Step::CallFastSlot { slot, argc, span } => {
            // The register form of a frame-slot call. The arguments land on
            // the machine stack (the callee reads them there) in source
            // order, then the call op leaves its result in the accumulator.
            // A live accumulator value below the call must move to a scratch
            // slot first — the result overwrites the accumulator — and an
            // argument the single-accumulator model cannot materialize (a
            // post-increment write-back, an already spilled value) keeps the
            // step path.
            if !spill_for_call(scope, ops, stack) {
                return None;
            }
            let start = stack.len().checked_sub(*argc as usize)?;
            let args = stack.split_off(start);
            for arg in &args {
                if !push_operand(ops, arg) {
                    return None;
                }
            }
            ops.push(LeafOp::CallFastSlot {
                callee_slot: *slot,
                argc: *argc,
                span: *span,
            });
            stack.push(RegOperand::Acc);
        }
        Step::CallFast {
            argc,
            direct_eval,
            span,
        } => {
            // The stack form of the same call: `[this, callee, arg1..argN]`.
            // Every operand is materialized in source order, so the callee and
            // receiver arrive where the step path put them. Same spill rule
            // and same operand limits as `CallFastSlot`.
            if !spill_for_call(scope, ops, stack) {
                return None;
            }
            let start = stack.len().checked_sub(*argc as usize + 2)?;
            let operands = stack.split_off(start);
            for operand in &operands {
                if !push_operand(ops, operand) {
                    return None;
                }
            }
            ops.push(LeafOp::CallFast {
                argc: *argc,
                direct_eval: *direct_eval,
                span: *span,
            });
            stack.push(RegOperand::Acc);
        }
        Step::CallFastIdent { name, argc, span } => {
            // The environment-callee call: only the whole-body program admits
            // it. A segmented loop body keeps it on the step path, because the
            // JIT compiles those ops and has no environment-callee register
            // form of its own.
            if !whole_body {
                return None;
            }
            if !spill_for_call(scope, ops, stack) {
                return None;
            }
            let start = stack.len().checked_sub(*argc as usize)?;
            let args = stack.split_off(start);
            for arg in &args {
                if !push_operand(ops, arg) {
                    return None;
                }
            }
            ops.push(LeafOp::CallFastIdent {
                name: *name,
                argc: *argc,
                env_constant,
                span: *span,
            });
            stack.push(RegOperand::Acc);
        }
        // A statement's completion is only read at the body's end, where
        // the register path's `Empty` maps identically to the step path's
        // `Normal` for leaf calls and constructs — nothing to emit. The
        // statement-list and reset/normalize wrappers (a block body, a
        // loop body) carry no values, so they are skipped too.
        Step::SetCompletion
        | Step::ListBegin
        | Step::ListEnd
        | Step::ResetCompletion
        | Step::NormalizeCompletion => {}
        Step::Return => {
            // A leaf body's `return` is its last statement; dead code after
            // it (hoisted-var initializers) keeps the step path. A whole-body
            // program's branch can reach a `return` that is not last, and the
            // statements after it are reachable only by such a branch.
            if !whole_body && index + 1 != total {
                return None;
            }
            let value = stack.pop()?;
            if !load_operand(ops, value) {
                return None;
            }
            ops.push(LeafOp::ReturnAcc);
            if !stack.is_empty() {
                return None;
            }
        }
        _ => return None,
    }
    Some(())
}

/// Segment a step slice into maximal straight-line register runs. Each run
/// starts at an empty shadow stack and closes at the last statement
/// boundary (a `SetCompletion`, a self-balancing fused statement-terminal
/// store, or the slice end) where the shadow is empty and a meaningful op
/// was emitted — a non-lowerable step (a jump, an env step, a prefix
/// update, a statement-position update whose write-back is never consumed)
/// closes the run at the previous boundary and stays on the step path. The
/// list wrappers (`ListBegin`/`ListEnd`) are never absorbed INTO a run's
/// ops (they push/pop the completion state on the step path), but a run
/// bracketed directly by a matching pair — a block whose every statement
/// lowered — absorbs the pair into its span (see the post-pass below), so
/// a braced loop body's per-iteration list push/pop disappears. Returns
/// the `(start, end, ops)` runs (offsets into `steps`, in order) to
/// replace with `Step::RunRegBody`; the remaining steps run on the step
/// path.
fn lower_leaf_ops_segmented(
    steps: &[Step],
    scope: &mut ScopeInfo,
) -> Vec<(usize, usize, Box<[LeafOp]>)> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < steps.len() {
        // A leading list wrapper or `SetCompletion` stays on the step path
        // (see the inner loop) — a run never spans a list wrapper, and a run
        // must not absorb a `SetCompletion` whose statement's steps are NOT
        // in the run (the statement's value would stay on the stack — a
        // per-iteration drift in the compiled path, which pre-allocates its
        // working area from `max_stack_usage`).
        if matches!(
            steps[i],
            Step::ListBegin | Step::ListEnd | Step::SetCompletion
        ) {
            i += 1;
            continue;
        }
        let mut ops = Vec::new();
        let mut stack: Vec<RegOperand> = Vec::new();
        // Cut 35 slice 16/21: at most two counter reads per run (the counter
        // lives in the dedicated field; the guard keeps the shadow stack at
        // most two `Counter` entries — the computed-store key + value shape).
        let mut counter_reads = 0;
        let run_start = i;
        // The last (exclusive end, ops length) where the run is committed:
        // the shadow is empty, a meaningful op exists, and the boundary is a
        // statement end.
        let mut commit: Option<(usize, usize)> = None;
        while i < steps.len() {
            // `ListBegin` pushes the completion state and `ListEnd` pops it
            // on the step path — a run must end before one so the pair
            // stays balanced (the register path discards the completion it
            // would restore, so a step-path `ListEnd` must still pop what
            // its step-path `ListBegin` pushed).
            if matches!(steps[i], Step::ListBegin | Step::ListEnd) {
                break;
            }
            // A debug point ends the run: the ops dispatch nothing, so a point
            // absorbed into a run is a point the session never consults (the
            // whole loop body would run straight past a breakpoint). Ending the
            // run here leaves the point on the step path. With no session
            // attached no body holds one, so the free lane keeps the run.
            if matches!(steps[i], Step::DebugCheck { .. }) {
                break;
            }
            if lower_step(
                &steps[i],
                i,
                steps.len(),
                steps.get(i + 1),
                scope,
                &mut ops,
                &mut stack,
                &mut counter_reads,
                false,
                false,
                false,
            )
            .is_none()
            {
                break;
            }
            if stack.is_empty() && !ops.is_empty() {
                // A run may close at the slice end, at a `SetCompletion`
                // (absorbed into the run span — its statement's value was
                // consumed by the register ops), or at a self-balancing
                // fused statement-terminal store: `FusedStoreLocal`/
                // `StoreLocal`/`InitLocal` pop their own value on the step
                // path and leave nothing for a later step to pop, so a
                // braced body whose last statement is such a store (the
                // store followed only by the block's `ListEnd`) can still
                // close a run. A MEMBER store is not such a boundary — its
                // statement's step-path form leaves the assigned value on
                // the stack for the trailing `SetCompletion` to pop, so a
                // run ending at the member store would strand that pop
                // (the `a[l++] = i` buildString corruption). The run must
                // absorb the member store's `SetCompletion` with it.
                let statement_store = matches!(
                    steps[i],
                    Step::FusedStoreLocal { .. } | Step::StoreLocal { .. } | Step::InitLocal { .. }
                );
                if i == steps.len() - 1
                    || matches!(steps[i], Step::SetCompletion)
                    || statement_store
                {
                    commit = Some((i + 1, ops.len()));
                }
            }
            i += 1;
        }
        if let Some((end, ops_len)) = commit {
            runs.push((run_start, end, ops[..ops_len].to_vec().into_boxed_slice()));
            i = end;
        } else {
            i = run_start + 1;
        }
    }
    // A run bracketed directly by a `ListBegin`/`ListEnd` pair (a braced
    // block whose EVERY statement lowered into the run — nothing step-path
    // sits between the wrappers) absorbs the pair: over an all-register
    // block the wrappers are a no-op on the step path. `ListBegin` saves
    // the completion state and `ListEnd` restores it only when the body
    // left it empty, and the register ops never write the completion — so
    // dropping the pair (and its per-iteration list push/pop) is
    // unobservable. The run contains no abrupt control (breaks/jumps never
    // lower), so the pop can never be skipped. Nested all-register blocks
    // absorb outward one pair at a time.
    for run in runs.iter_mut() {
        while run.0 > 0
            && run.1 < steps.len()
            && matches!(steps[run.0 - 1], Step::ListBegin)
            && matches!(steps[run.1], Step::ListEnd)
        {
            run.0 -= 1;
            run.1 += 1;
        }
    }
    runs
}

fn lower_leaf_ops(steps: &[Step], scope: &mut ScopeInfo) -> Option<Box<[LeafOp]>> {
    let mut ops = Vec::new();
    let mut stack: Vec<RegOperand> = Vec::new();
    // Cut 35 slice 16/21: at most two accumulator-loop counter reads per
    // body (the counter lives in the dedicated field; the guard keeps at
    // most two `Counter` entries on the shadow stack).
    let mut counter_reads = 0;
    for (index, step) in steps.iter().enumerate() {
        lower_step(
            step,
            index,
            steps.len(),
            steps.get(index + 1),
            scope,
            &mut ops,
            &mut stack,
            &mut counter_reads,
            true,
            false,
            false,
        )?;
    }
    match ops.last() {
        // A `return` body completes `Return`; a fall-off body (statement
        // stores, an empty body) completes `Empty` — the leaf callers map
        // both identically, so only the stack must be clean.
        Some(LeafOp::ReturnAcc)
        | Some(LeafOp::StoreReg { .. })
        | Some(LeafOp::BinStoreReg { .. })
        | Some(LeafOp::StoreMemberName { .. })
        | Some(LeafOp::StoreMemberComputed { .. })
        | Some(LeafOp::StoreMemberComputedSlot { .. })
        | Some(LeafOp::StoreMemberComputedLocal { .. })
        | Some(LeafOp::CompoundMemberComputedLocal { .. })
        | Some(LeafOp::CompoundMemberNameLocal { .. })
        | Some(LeafOp::UpdateMemberComputedLocal { .. })
        | None => {}
        _ => return None,
    }
    if !stack.is_empty() {
        return None;
    }
    Some(ops.into_boxed_slice())
}

/// What a step carries into its execution from the branch that jumps to it: no
/// live operand, the one value in the accumulator, or a state the
/// single-accumulator model cannot describe at a join.
#[derive(Clone, Copy, PartialEq)]
enum RegJoin {
    Empty,
    Acc,
    Mixed,
}

fn reg_join_of(stack: &[RegOperand]) -> RegJoin {
    match stack {
        [] => RegJoin::Empty,
        [RegOperand::Acc] => RegJoin::Acc,
        _ => RegJoin::Mixed,
    }
}

/// Move the shadow's single live operand into the accumulator (a no-op when it
/// is already there), so a branch and its target agree on the state they carry
/// across the join. `false` for any other shadow.
fn join_into_acc(ops: &mut Vec<LeafOp>, stack: &mut Vec<RegOperand>) -> bool {
    if stack.len() != 1 {
        return false;
    }
    let value = stack.pop().expect("a one-entry shadow has its entry");
    if !load_operand(ops, value) {
        return false;
    }
    stack.push(RegOperand::Acc);
    true
}

/// Lower a whole certified body — branches included — into ONE register
/// program: the interpreter's fast lane for a body that calls out (`fib`'s
/// `n < 2 ? n : fib(n - 1) + fib(n - 2)` dispatches 13 steps per activation
/// today). Every step must lower; otherwise the body keeps the step path, so a
/// half-lowered program can never run.
///
/// `Step::Jump`/`Step::JumpIfFalse` become [`LeafOp::Jump`]/
/// [`LeafOp::JumpIfFalsy`] over OP indices: the forward pass records where each
/// step's ops begin, then the jump targets are patched (a step emits zero, one
/// or more ops, so a step index is not an op index).
///
/// A branch can also carry a live value to a shared epilogue — the compiler
/// emits `LoadLocal; Jump(ret)` on the way to another statement's `Return` —
/// and the register model can only carry it in the accumulator. Such a branch
/// loads its one live operand into `acc` and records that its target expects
/// exactly that; the target's ops are generated from the fall-through path, so
/// the two must agree (`expected` vs `arrived`). Anything richer — a value on
/// the machine stack, or two live operands — refuses the body.
fn lower_whole_body(
    steps: &[Step],
    scope: &mut ScopeInfo,
    env_constant: bool,
) -> Option<Box<[LeafOp]>> {
    let mut ops = Vec::new();
    let mut stack: Vec<RegOperand> = Vec::new();
    let mut counter_reads = 0;
    // Where each step's ops begin (a jump's STEP target resolves through it).
    let mut entry = vec![0usize; steps.len()];
    // The live state a branch promises its target, and the state the linear
    // fall-through path actually brings there.
    let mut expected: Vec<Option<RegJoin>> = vec![None; steps.len()];
    let mut arrived: Vec<RegJoin> = vec![RegJoin::Empty; steps.len()];
    // `(op index of the placeholder branch, step target, conditional)`.
    let mut fixups: Vec<(usize, usize, bool)> = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        match expected[index] {
            Some(RegJoin::Empty) => {
                if !stack.is_empty() {
                    return None;
                }
            }
            Some(RegJoin::Acc) => {
                if !join_into_acc(&mut ops, &mut stack) {
                    return None;
                }
            }
            Some(RegJoin::Mixed) | None => {}
        }
        // AFTER the join canonicalization: a branch already holds the joined
        // value in the accumulator, so it must enter past the load the
        // fall-through path needs.
        entry[index] = ops.len();
        arrived[index] = reg_join_of(&stack);
        let (live, target) = match step {
            Step::Jump(target) => {
                let live = match reg_join_of(&stack) {
                    RegJoin::Empty => RegJoin::Empty,
                    RegJoin::Acc => RegJoin::Acc,
                    RegJoin::Mixed => {
                        if !join_into_acc(&mut ops, &mut stack) {
                            return None;
                        }
                        RegJoin::Acc
                    }
                };
                fixups.push((ops.len(), *target, false));
                ops.push(LeafOp::Jump(usize::MAX));
                // Nothing falls through an unconditional jump: the rest of the
                // linear scan is reachable only through some branch, which
                // establishes the state its target expects.
                stack.clear();
                (live, *target)
            }
            Step::JumpIfFalse(target) => {
                // The branch tests the accumulator. The target's ops come from
                // the fall-through path, which therefore must arrive with
                // nothing live — `fib`'s `if (n < 2)` pops the condition and
                // leaves the shadow empty, so the two agree.
                let condition = stack.pop()?;
                if !stack.is_empty() || !load_operand(&mut ops, condition) {
                    return None;
                }
                fixups.push((ops.len(), *target, true));
                ops.push(LeafOp::JumpIfFalsy(usize::MAX));
                (RegJoin::Empty, *target)
            }
            step => {
                lower_step(
                    step,
                    index,
                    steps.len(),
                    steps.get(index + 1),
                    scope,
                    &mut ops,
                    &mut stack,
                    &mut counter_reads,
                    true,
                    true,
                    env_constant,
                )?;
                continue;
            }
        };
        if target <= index {
            if arrived[target] != live {
                return None;
            }
        } else if let Some(slot) = expected.get_mut(target) {
            match slot {
                Some(want) if *want != live => return None,
                _ => *slot = Some(live),
            }
        }
    }
    for (at, target, conditional) in fixups {
        let to = entry.get(target).copied().unwrap_or(ops.len());
        ops[at] = if conditional {
            LeafOp::JumpIfFalsy(to)
        } else {
            LeafOp::Jump(to)
        };
    }
    Some(ops.into_boxed_slice())
}

/// Whether a register operand is a per-iteration (loop-head) binding read.
fn reg_operand_is_per_iter(operand: &RegOperand) -> bool {
    matches!(operand, RegOperand::PerIter { .. })
}

/// Whether a register operand is a capture-context binding read.
fn reg_operand_is_ctx(operand: &RegOperand) -> bool {
    matches!(operand, RegOperand::Ctx { .. })
}

/// Whether a register op resolves a per-iteration binding against the
/// leaf's own `lexical_env` (`LoadPerIter`/`BinPerIter`, or an op carrying
/// a `PerIter` operand that `leaf_operand_value` reads).
fn leaf_op_reads_per_iter(op: &LeafOp) -> bool {
    match op {
        LeafOp::LoadPerIter { .. } | LeafOp::BinPerIter { .. } => true,
        LeafOp::StoreMemberName { value, .. } => reg_operand_is_per_iter(value),
        LeafOp::StoreMemberComputed { key, value } => {
            reg_operand_is_per_iter(key) || reg_operand_is_per_iter(value)
        }
        LeafOp::StoreMemberComputedSlot { key, value, .. } => {
            reg_operand_is_per_iter(key) || reg_operand_is_per_iter(value)
        }
        LeafOp::StoreMemberComputedLocal { key, .. }
        | LeafOp::UpdateMemberComputedLocal { key, .. }
        | LeafOp::GetMemberComputed { key }
        | LeafOp::GetMemberComputedLocal { key, .. } => reg_operand_is_per_iter(key),
        LeafOp::CompoundMemberComputedLocal { key, rhs, .. } => {
            reg_operand_is_per_iter(key) || reg_operand_is_per_iter(rhs)
        }
        _ => false,
    }
}

/// Whether a register op resolves a capture-context binding at depth > 0 (an
/// *enclosing* certified body's context). A depth-0 read resolves against this
/// activation's own `body_context`, which every function entry installs and the
/// same-stack lane saves/restores, so a whole-body register program can run it;
/// depth > 0 walks the enclosing chains and stays on the step path.
fn leaf_op_reads_deep_context(op: &LeafOp) -> bool {
    let deep =
        |operand: &RegOperand| matches!(operand, RegOperand::Ctx { depth, .. } if *depth != 0);
    match op {
        LeafOp::LoadContext { depth, .. }
        | LeafOp::BinContext { depth, .. }
        | LeafOp::BinCtxReg { depth, .. } => *depth != 0,
        LeafOp::StoreMemberName { value, .. } => deep(value),
        LeafOp::StoreMemberComputed { key, value } => deep(key) || deep(value),
        LeafOp::StoreMemberComputedSlot { key, value, .. } => deep(key) || deep(value),
        LeafOp::StoreMemberComputedLocal { key, .. }
        | LeafOp::UpdateMemberComputedLocal { key, .. }
        | LeafOp::GetMemberComputed { key }
        | LeafOp::GetMemberComputedLocal { key, .. } => deep(key),
        LeafOp::CompoundMemberComputedLocal { key, rhs, .. } => deep(key) || deep(rhs),
        _ => false,
    }
}

/// Whether a register op resolves a capture-context binding against the
/// leaf's own `body_context` (`LoadContext`/`BinContext`/`BinCtxReg`, or an
/// op carrying a `Ctx` operand that `leaf_operand_value` reads).
fn leaf_op_reads_context(op: &LeafOp) -> bool {
    match op {
        LeafOp::LoadContext { .. } | LeafOp::BinContext { .. } | LeafOp::BinCtxReg { .. } => true,
        LeafOp::StoreMemberName { value, .. } => reg_operand_is_ctx(value),
        LeafOp::StoreMemberComputed { key, value } => {
            reg_operand_is_ctx(key) || reg_operand_is_ctx(value)
        }
        LeafOp::StoreMemberComputedSlot { key, value, .. } => {
            reg_operand_is_ctx(key) || reg_operand_is_ctx(value)
        }
        LeafOp::StoreMemberComputedLocal { key, .. }
        | LeafOp::UpdateMemberComputedLocal { key, .. }
        | LeafOp::GetMemberComputed { key }
        | LeafOp::GetMemberComputedLocal { key, .. } => reg_operand_is_ctx(key),
        LeafOp::CompoundMemberComputedLocal { key, rhs, .. } => {
            reg_operand_is_ctx(key) || reg_operand_is_ctx(rhs)
        }
        _ => false,
    }
}

/// Compile a function body and collect its `this.*` property writes.
/// Returns `(compiled_body, (count, array))` where the tuple holds the
/// count of property names and up to 4 AtomIds (empty if the body
/// doesn't use lexical `this` or is not a constructor).
pub fn compile_body(
    function: &EcmaFunction,
    debug_points: bool,
    body_site: u64,
) -> Result<(CompiledBody, (usize, [crux::AtomId; 4])), JsError> {
    let _guard = CompilingGuard::new();
    let scope = analyze_scope(function);
    let mut compiler = Compiler {
        is_async_generator: function.is_generator && function.is_async,
        resumable: function.is_generator || function.is_async,
        scope,
        strict: function.strict,
        outer_chain: function.outer_chain.clone(),
        per_iteration_chain: function.per_iteration_chain.clone(),
        function_name: function
            .name
            .as_ref()
            .map(|name| crux::intern(name.as_slice())),
        named_expression: function.named_expression,
        debug_points,
        ..Compiler::default()
    };
    // Cut 3 continuation: the body's `arguments` slot is filled at entry —
    // the object needs the realm's intrinsics and the call's arguments, so it
    // cannot be compiled inline. A body whose only `arguments` uses forward
    // them to `apply` records a deferred marker instead (arguments/apply
    // Phase 2) and materializes the object only if a shadowed apply or the
    // legacy accessor observes it.
    if let Some(scope) = &compiler.scope
        && let Some(slot) = scope.arguments_slot
    {
        if scope.deferred_arguments {
            compiler.emit(Step::DeferArguments);
        } else {
            compiler.emit(Step::CreateArguments {
                slot,
                mapped: scope.arguments_formals.clone(),
            });
        }
    }
    // Tasklist 2.3: a body whose arrows capture `this` stores its this
    // value into the capture-context slot at entry (the this slot was filled
    // by the certified call before the steps ran; the value is fixed for the
    // run). The arrows read it through the context chain.
    if let Some(scope) = &compiler.scope
        && let (Some(this_slot), Some(context_index)) = (scope.this_slot, scope.captured_this)
    {
        compiler.emit(Step::LoadLocal { slot: this_slot });
        compiler.emit(Step::StoreContextSlot {
            depth: 0,
            index: context_index,
        });
    }
    // A certified body's top-level function declarations are hoisted: each
    // binding is initialized with its closure at entry (spec 10.2.11), and
    // the declaration statement itself evaluates to nothing (15.2.6).
    if compiler.scope.is_some() {
        for stmt in &function.body.stmts {
            if let StmtKind::FunctionDecl(function) = &stmt.kind
                && function.name.is_some()
            {
                let name = function.name.unwrap();
                let (frame_slot, context_slot) = match compiler.binding(name) {
                    BindingLoc::Slot(slot) => (Some(slot), None),
                    BindingLoc::Context(0, index) => (None, Some(index)),
                    _ => continue,
                };
                let outer_chain = compiler.closure_outer_chain();
                compiler.emit(Step::FunctionDeclInit {
                    name,
                    function: Box::new(function.clone()),
                    frame_slot,
                    context_slot,
                    outer_chain,
                    // The hoisted declaration instantiates at body entry,
                    // before this body's own loops start, so it inherits
                    // only the enclosing chain.
                    per_iteration_chain: compiler.per_iteration_chain.clone(),
                });
            }
        }
    }
    compiler.compile_statements(&function.body.stmts)?;
    compiler.resolve();
    // A per-iteration loop switches the lexical environment each iteration,
    // so the per-step context sync must run (closures created in the loop
    // body capture the per-iteration env, not the capture context).
    let env_constant = compiler.scope.is_some() && !compiler.env_changing;
    // Cut 58: a resumable body is never a leaf — an async function with no
    // `await` (or a generator with no `yield`) still routes through its
    // driver, which wraps/defers the result; the leaf path would run it
    // synchronously and return the raw value.
    let leaf = compiler.scope.is_some()
        && !function.is_async
        && !function.is_generator
        && steps_are_leaf(&compiler.steps);
    // A `RunRegBody` step's register ops can resolve captured/per-iteration
    // bindings even though the register-lowered loop body left no context
    // step in the top-level list — scan the ops too, or a leaf whose loop
    // reads a captured binding would inline with no environment installed
    // and resolve the CALLER's `body_context`.
    let leaf_needs_env = compiler.steps.iter().any(|step| {
        matches!(
            step,
            Step::LoadPerIteration { .. }
                | Step::StorePerIteration { .. }
                | Step::UpdatePerIteration { .. }
        ) || matches!(
            step,
            Step::RunRegBody { ops } if ops.iter().any(leaf_op_reads_per_iter)
        )
    });
    // A leaf reads an environment iff it has context-slot steps
    // (resolve `body_context`) or per-iteration steps (resolve
    // `lexical_env`); with neither, `run_leaf_body` skips the env work.
    let leaf_uses_env = leaf_needs_env
        || compiler.steps.iter().any(|step| {
            matches!(
                step,
                Step::LoadContextSlot { .. }
                    | Step::StoreContextSlot { .. }
                    | Step::UpdateContextSlot { .. }
            ) || matches!(
                step,
                Step::RunRegBody { ops } if ops.iter().any(leaf_op_reads_context)
            )
        });
    let leaf_ops = if leaf {
        let (steps, scope) = (&compiler.steps, &mut compiler.scope);
        lower_leaf_ops(steps, scope.as_mut().expect("a leaf is certified"))
    } else {
        None
    };
    // The interpreter's whole-body register program: a certified body that
    // branches and calls out (the recursive `fib` shape) runs as ONE register
    // program instead of a step dispatch per step. A body with handlers keeps
    // the step path — the handler table addresses step indices, and a program
    // has none — as does anything the op set cannot express, and a body that
    // reads an *enclosing* body's context (depth > 0; the activation's own
    // depth-0 context is installed as `body_context` on every entry, so a
    // captured binding read from it runs on the register lane).
    let reg_ops = if !leaf
        && compiler.scope.is_some()
        && env_constant
        && compiler.handlers.is_empty()
        && !function.is_async
        && !function.is_generator
    {
        let (steps, scope) = (&compiler.steps, &mut compiler.scope);
        lower_whole_body(steps, scope.as_mut().expect("checked above"), env_constant).filter(
            |ops| {
                !ops.iter()
                    .any(|op| leaf_op_reads_deep_context(op) || leaf_op_reads_per_iter(op))
            },
        )
    } else {
        None
    };
    let has_loop = body_has_loop(&compiler.steps);
    let has_call_apply = body_has_call_apply(&compiler.steps);
    let has_call_intrinsic = body_has_call_intrinsic(&compiler.steps);
    let ident_names = collect_ident_names(&compiler.steps);
    let max_stack = max_stack_usage(&compiler.steps);
    Ok((
        CompiledBody {
            steps: compiler.steps,
            consts: compiler.consts,
            handlers: compiler.handlers,
            strict: function.strict,
            body_site,
            script: std::cell::Cell::new(None),
            scope: compiler.scope,
            env_constant,
            leaf,
            leaf_needs_env,
            leaf_uses_env,
            leaf_ops,
            reg_ops,
            script_globals: None,
            jit_info: std::cell::Cell::new(0),
            deopt_retries: std::cell::Cell::new(0),
            jit_calls: std::cell::Cell::new(0),
            jit_work: std::cell::Cell::new(0),
            jit_deferred: std::cell::Cell::new(false),
            jit_evictions: std::cell::Cell::new(0),
            jit_used: std::cell::Cell::new(0),
            ident_names,
            has_loop,
            is_script: false,
            has_call_apply,
            has_call_intrinsic,
            max_stack,
            nested_gate: std::cell::Cell::new(None),
            construct_gate: std::cell::Cell::new(None),
            same_stack_gate: std::cell::Cell::new(None),
            certified_gate: std::cell::Cell::new(None),
            self_gate: std::cell::Cell::new(None),
            feedback: std::cell::RefCell::new(None),
            spec: std::cell::RefCell::new(None),
            respec: std::cell::Cell::new(0),
            respec_step: std::cell::Cell::new(u32::MAX),
            spec_budget: std::cell::Cell::new(u32::MAX),
            force_opt: std::cell::Cell::new(false),
        },
        compiler.this_writes,
    ))
}

/// Compile a statement list standalone (modules and top-level await).
/// `fast_script` certifies a top-level *script* for the script-level
/// binding fast path (declared `var`s read/written directly on the global
/// object); modules and eval bodies pass `false` — modules bind into the
/// module environment, and eval bodies can see (and shadow) the caller's
/// lexical environment, so neither may bypass the env walk.
pub fn compile_statements(
    stmts: &[Stmt],
    strict: bool,
    fast_script: bool,
    debug_points: bool,
) -> Result<CompiledBody, JsError> {
    let _guard = CompilingGuard::new();
    let (slots, script_globals, script_assigned) = if fast_script {
        match analyze_script_scope(stmts) {
            Some((slots, globals, assigned)) => (slots, Some(globals), Some(assigned)),
            None => (None, None, None),
        }
    } else {
        (None, None, None)
    };
    let mut compiler = Compiler {
        scope: slots.as_ref().map(|slots| slots.scope.clone()),
        script_globals,
        script_assigned,
        script_certified: slots.as_ref().map(|slots| slots.certified.clone()),
        script_var_certs: slots.as_ref().map(|slots| slots.var_certs.clone()),
        strict,
        debug_points,
        ..Compiler::default()
    };
    // Cut 16: a slotified script's prologue loads each declared var's
    // current global value into its frame slot — a re-evaluation in the
    // same realm must see the previous evaluation's value (var
    // redeclaration keeps the property) — then the script's reads/writes
    // touch only the borrow-free frame.
    if let Some(slots) = &slots {
        for (slot, name) in slots.names.iter().enumerate() {
            compiler.emit(Step::LoadGlobal { name: *name });
            compiler.emit(Step::InitLocal { slot });
        }
    }
    compiler.compile_statements(stmts)?;
    // The epilogue writes every assigned slot back to the global object (a
    // normal completion only — an uncaught throw exits the realm, so the
    // stale frame is unobservable). A declared-but-never-assigned var (e.g.
    // a read-only global like `Infinity`) is left alone — its slot only
    // mirrors the global it was prologue-loaded from.
    if let Some(slots) = &slots {
        for (slot, name) in slots.names.iter().enumerate() {
            if !slots.assigned.contains(name) {
                continue;
            }
            compiler.emit(Step::LoadLocal { slot });
            compiler.emit(Step::StoreGlobal { name: *name });
        }
    }
    compiler.resolve();
    let has_loop = body_has_loop(&compiler.steps);
    let has_call_apply = body_has_call_apply(&compiler.steps);
    let has_call_intrinsic = body_has_call_intrinsic(&compiler.steps);
    let ident_names = collect_ident_names(&compiler.steps);
    let max_stack = max_stack_usage(&compiler.steps);
    Ok(CompiledBody {
        steps: compiler.steps,
        consts: compiler.consts,
        handlers: compiler.handlers,
        strict,
        script: std::cell::Cell::new(None),
        scope: compiler.scope,
        env_constant: !compiler.env_changing,
        // Scripts are never the callee of a call, so the leaf-inline fast
        // path never sees them.
        body_site: 0,
        leaf: false,
        leaf_needs_env: false,
        leaf_uses_env: false,
        leaf_ops: None,
        reg_ops: None,
        script_globals: compiler.script_globals,
        jit_info: std::cell::Cell::new(0),
        deopt_retries: std::cell::Cell::new(0),
        jit_calls: std::cell::Cell::new(0),
        jit_work: std::cell::Cell::new(0),
        jit_deferred: std::cell::Cell::new(false),
        jit_evictions: std::cell::Cell::new(0),
        jit_used: std::cell::Cell::new(0),
        ident_names,
        has_loop,
        is_script: true,
        has_call_apply,
        has_call_intrinsic,
        max_stack,
        nested_gate: std::cell::Cell::new(None),
        construct_gate: std::cell::Cell::new(None),
        same_stack_gate: std::cell::Cell::new(None),
        certified_gate: std::cell::Cell::new(None),
        self_gate: std::cell::Cell::new(None),
        feedback: std::cell::RefCell::new(None),
        spec: std::cell::RefCell::new(None),
        respec: std::cell::Cell::new(0),
        respec_step: std::cell::Cell::new(u32::MAX),
        spec_budget: std::cell::Cell::new(u32::MAX),
        force_opt: std::cell::Cell::new(false),
    })
}

/// Compile an eval's statements against an existing frame scope: the debugger's
/// frame evaluation (`Debugger.evaluateOnCallFrame`).
///
/// The scope is the halted body's, so a name that is a slot there compiles to a
/// slot access — which is what makes a certified body's locals visible, and
/// writable, to the evaluated expression. Everything the scope does not name
/// still resolves through the environment chain, exactly as a direct eval does.
pub(crate) fn compile_eval_in_frame(
    stmts: &[Stmt],
    scope: ScopeInfo,
    strict: bool,
    debug_points: bool,
) -> Result<CompiledBody, JsError> {
    let _guard = CompilingGuard::new();
    let mut compiler = Compiler {
        scope: Some(scope),
        strict,
        debug_points,
        ..Compiler::default()
    };
    compiler.compile_statements(stmts)?;
    compiler.resolve();
    let has_loop = body_has_loop(&compiler.steps);
    let has_call_apply = body_has_call_apply(&compiler.steps);
    let has_call_intrinsic = body_has_call_intrinsic(&compiler.steps);
    let ident_names = collect_ident_names(&compiler.steps);
    let max_stack = max_stack_usage(&compiler.steps);
    Ok(CompiledBody {
        steps: compiler.steps,
        consts: compiler.consts,
        handlers: compiler.handlers,
        strict,
        script: std::cell::Cell::new(None),
        scope: compiler.scope,
        env_constant: !compiler.env_changing,
        // An evaluation is never a callee.
        body_site: 0,
        leaf: false,
        leaf_needs_env: false,
        leaf_uses_env: false,
        leaf_ops: None,
        reg_ops: None,
        script_globals: None,
        jit_info: std::cell::Cell::new(0),
        deopt_retries: std::cell::Cell::new(0),
        jit_calls: std::cell::Cell::new(0),
        jit_work: std::cell::Cell::new(0),
        jit_deferred: std::cell::Cell::new(false),
        jit_evictions: std::cell::Cell::new(0),
        jit_used: std::cell::Cell::new(0),
        ident_names,
        has_loop,
        is_script: false,
        has_call_apply,
        has_call_intrinsic,
        max_stack,
        nested_gate: std::cell::Cell::new(None),
        construct_gate: std::cell::Cell::new(None),
        same_stack_gate: std::cell::Cell::new(None),
        certified_gate: std::cell::Cell::new(None),
        self_gate: std::cell::Cell::new(None),
        feedback: std::cell::RefCell::new(None),
        spec: std::cell::RefCell::new(None),
        respec: std::cell::Cell::new(0),
        respec_step: std::cell::Cell::new(u32::MAX),
        spec_budget: std::cell::Cell::new(u32::MAX),
        force_opt: std::cell::Cell::new(false),
    })
}

// ---- Cut 3 scope analysis ----
//
// Certify a function body for the frame-slot fast path and lay out its
// frame. The certified slice: simple identifier params, `var` plus
// `let`/`const` declarations (each lexical binding gets a unique frame
// slot that starts in the TDZ and is referenced only inside its declaring
// scope; `const` is never reassigned), side-effect-free array/object
// literals, no closures, no `eval`/`with`, no `new.target`/`super`, no
// `try`/`switch`/`for-in`/`for-of`/destructuring, no tagged templates. A
// non-arrow body's `this`/`arguments` reads get frame slots the certified
// call fills (this slot, unmapped/mapped arguments object). Anything else
// returns `None` and the body compiles through the existing environment
// machinery (the correctness backstop).

/// Lay out the frame for a fast-path body, or return `None` when the body
/// needs the environment path.
fn analyze_scope(function: &EcmaFunction) -> Option<ScopeInfo> {
    // An async GENERATOR's body mixes `yield` and `await` with the
    // async-generator delegation machinery (`AsyncYieldStar*`), which the
    // JIT does not lower yet — those bodies stay on the env path. Plain
    // generators (`yield`) and async functions (`await`) certify.
    if function.is_async && function.is_generator {
        return None;
    }
    // A non-arrow body's own `arguments` reads are arguments-object reads:
    // strict gets the unmapped object, sloppy the mapped one (aliasing the
    // simple params — a body whose `var`/param shapes differ stays on the
    // env path). An arrow's `arguments` is lexical. The strict binding is
    // const-like: an assignment to `arguments` bails the body (the slot
    // path has no const enforcement; the parser rejects it in strict
    // anyway).
    let allow_arguments = function.this_mode != crate::function::ThisMode::Lexical;
    let allow_this = function.this_mode != crate::function::ThisMode::Lexical;
    // Cut 61: super property access certifies in non-arrow method/accessor
    // bodies (the home object's prototype is the base; the certified this
    // slot is the receiver). Class CONSTRUCTORS stay on the env path — a
    // derived constructor's `super()` and the this-before-super() TDZ need
    // the Function env the certified layout never creates.
    let allow_super = allow_this && !function.is_class_constructor;
    let arguments_id = crux::intern_utf8("arguments");
    let mut scan = FastScopeScan {
        allow_arguments,
        allow_this,
        allow_super,
        ..FastScopeScan::default()
    };
    if allow_arguments && function.strict {
        scan.consts.insert(arguments_id);
    }
    // Params: every param keeps a dense frame slot (`setup_frame` copies
    // `args[0..arity]` by position); a captured param *additionally* gets a
    // context binding initialized with its argument (its frame slot is
    // dead — the body reads the context).
    for (position, param) in function.params.iter().enumerate() {
        if param.rest || param.init.is_some() {
            return None;
        }
        let BindingPattern::Ident(name) = param.pattern else {
            return None;
        };
        scan.slots.insert(name, scan.next_slot);
        scan.tdz.push(false);
        scan.next_slot += 1;
        scan.param_position.insert(name, position);
    }
    let arity = scan.next_slot;
    // The names visible at the body's top level, computed before the scan —
    // a closure can reference a binding declared later, so capture resolution
    // cannot run against the incremental `slots` map. Scope-aware walks add
    // block/loop/catch bindings as they descend.
    let visible =
        function_scope_visible_bindings(&function.params, &function.body.stmts, function.strict);
    // The names the body's closures capture (Cut 3 continuation): a
    // pre-pass so the frame/context layout can be decided before any slot
    // assignment. A closure with a dynamic construct (this/arguments/eval/
    // with/...) bails the body now, before the layout is built.
    if !collect_captures(&function.body.stmts, &visible, &mut scan.captured) {
        return None;
    }
    scan.visible = visible;
    // Tasklist 2.3: an arrow in the body references `this` (the walker
    // recorded the reserved marker as a capture). A NON-ARROW body can
    // supply its own `this` (it captures the value into a context slot
    // below); an ARROW body only when its own outer chain carries the
    // marker (an enclosing certified body captured it). Class constructors
    // stay on the env path for now (their `this` is construct machinery).
    let captures_this = scan.captured.contains(&captured_this_atom());
    let this_from_chain = function
        .outer_chain
        .iter()
        .flatten()
        .any(|name| *name == captured_this_atom());
    if captures_this && !this_from_chain && (!allow_this || function.is_class_constructor) {
        return None;
    }
    scan.this_from_chain = this_from_chain;
    // Captured params get their context bindings first (context slots
    // `0..k`), so the declaration-order walk below appends the captured
    // declared bindings after them.
    for (position, param) in function.params.iter().enumerate() {
        let BindingPattern::Ident(name) = param.pattern else {
            unreachable!("the param loop checked the pattern")
        };
        if scan.captured.contains(&name) {
            scan.context_slots.insert(name, scan.context_names.len());
            scan.context_names.push(name);
            scan.context_tdz.push(false);
            scan.context_const.push(false);
            scan.context_param.push(Some(position));
        }
    }
    // Cut 6 first slice (Annex B): the body's strictness, its top-level
    // lexical names, and the body-wide hoist decisions — the enclosing-
    // lexical conflict check must see the whole body, not the incremental
    // walk (a `let` after a block function suppresses its hoist too).
    scan.strict = function.strict;
    scan.top_lexicals = crate::script::top_level_lexically_declared_names(&function.body.stmts)
        .into_iter()
        .map(|name| crux::intern_utf8(&name.to_string_lossy()))
        .collect();
    if !function.strict {
        for (_, span, hoistable) in crate::script::annex_b_function_hoists(&function.body.stmts) {
            scan.hoist_spans.insert((span.start, span.end), hoistable);
        }
    }
    if !scan.stmts(&function.body.stmts, 0) {
        return None;
    }
    // A closure capturing a lexical binding declared inside a loop body
    // observes its per-iteration freshness (the body block re-creates each
    // iteration); the certified per-iteration machinery covers only the
    // loop-head names, so such a body stays on the env path.
    if scan
        .captured
        .iter()
        .any(|name| scan.loop_body_lexicals.contains(name))
    {
        return None;
    }
    // Cut 3 continuation (mapped arguments slice): a sloppy body observing
    // `arguments` needs the mapped object aliasing its simple params — every
    // param moves into the capture context (the mapped object's accessors
    // read/write the same bindings the body's `LoadContextSlot` steps use;
    // the dead frame slot keeps `setup_frame`'s dense param copy intact). A
    // body that declares a binding named `arguments` (var/let/const/
    // function/catch/param — the parser already forbids strict) bails: the
    // env path's declaration instantiation decides whether an arguments
    // object exists at all. Duplicate param names bail too — the capture
    // context cannot hold two bindings with one name.
    let arguments_formals = if scan.observes_arguments && !function.strict {
        if body_declares_name(&function.params, &function.body.stmts, arguments_id) {
            return None;
        }
        let mut seen: HashSet<crux::AtomId> = HashSet::new();
        let mut formals = Vec::new();
        for (position, param) in function.params.iter().enumerate() {
            let BindingPattern::Ident(name) = param.pattern else {
                unreachable!("the param loop checked the pattern")
            };
            if !seen.insert(name) {
                return None;
            }
            formals.push(name);
            if !scan.captured.contains(&name) {
                scan.captured.insert(name);
                scan.context_slots.insert(name, scan.context_names.len());
                scan.context_names.push(name);
                scan.context_tdz.push(false);
                scan.context_const.push(false);
                scan.context_param.push(Some(position));
            }
        }
        Some(formals)
    } else {
        None
    };
    // The body's `arguments` binding is a frame slot filled at entry by
    // `Step::CreateArguments` (strict unmapped or sloppy mapped — the object
    // needs the realm intrinsics and the call's arguments); it is never the
    // TDZ marker.
    let arguments_slot = if scan.observes_arguments {
        let slot = scan.next_slot;
        scan.slots.insert(arguments_id, slot);
        scan.tdz.push(false);
        scan.next_slot += 1;
        Some(slot)
    } else {
        None
    };
    // Tasklist 2.3: a non-arrow body whose arrows capture `this` puts the
    // value into a capture-context slot — the certified entry stores the
    // this slot into it (compile_body emits the store), and the arrows read
    // it through the context chain (their `outer_chain` carries the marker
    // via `own_context_entry`).
    let captured_this = if captures_this && allow_this && !function.is_class_constructor {
        let index = scan.context_names.len();
        scan.context_slots.insert(captured_this_atom(), index);
        scan.context_names.push(captured_this_atom());
        scan.context_tdz.push(false);
        scan.context_const.push(false);
        scan.context_param.push(None);
        Some(index)
    } else {
        None
    };
    // The body's `this` value is a frame slot the certified call fills with
    // the OrdinaryCallBindThis result; `this` is not a name, so it has no
    // `slots`-map entry. A `super` body (Cut 61) gets the slot too — the
    // super receiver is the this binding. An arrow-capturing body gets it so
    // the entry store can copy the value into the capture context.
    let this_slot = if scan.observes_this || scan.observes_super || captured_this.is_some() {
        let slot = scan.next_slot;
        scan.tdz.push(false);
        scan.next_slot += 1;
        Some(slot)
    } else {
        None
    };
    let frame_size = scan.next_slot;
    // Cut 35 slice 23: the params are exactly the frame and none is ever
    // assigned — the body has no `this`/`arguments`/`var` slots (each
    // would push `frame_size` past `arity`) and the assigned-name
    // collection (which walks nested closures too — a closure writing a
    // captured param writes the binding) hits no param. A register leaf
    // with this flag can read its args straight from the caller's frame
    // slots at a fused call site.
    let args_alias = frame_size == arity && {
        let mut assigned = HashSet::new();
        collect_assigned_stmts(&function.body.stmts, &mut assigned);
        !function.params.iter().any(|param| {
            let BindingPattern::Ident(name) = param.pattern else {
                unreachable!("the param loop checked the pattern")
            };
            assigned.contains(&name)
        })
    };
    // Arguments/apply Phase 2: a body whose only `arguments` uses are
    // `X.apply(thisArg, arguments)` forwarding sites defers building the
    // object at entry (`Step::DeferArguments`) and each site forwards the
    // activation's own argument slice (`ApplyKind::OwnArguments`).
    let deferred_arguments = scan.observes_arguments
        && arguments_slot.is_some()
        && deferred_arguments_qualified(function);
    Some(ScopeInfo {
        frame_size,
        arity,
        slots: scan.slots,
        tdz_store: scan.tdz,
        shadow_slots: scan.shadow_slots,
        tdz_reset_scopes: scan.tdz_reset_scopes,
        shadowed_catch_params: scan.shadowed_catch_params,
        context_names: scan.context_names,
        context_tdz: scan.context_tdz,
        context_const: scan.context_const,
        context_param: scan.context_param,
        context_slots: scan.context_slots,
        context_names_shared: std::cell::Cell::new(None),
        arguments_slot,
        arguments_formals,
        deferred_arguments,
        this_slot,
        captured_this,
        args_alias,
        annex_b: scan.annex_b,
        statement_fns: scan.statement_fns,
    })
}

/// Whether a certified body qualifies for deferred arguments (arguments/apply
/// Phase 2): every reference to the implicit `arguments` binding is the
/// argArray operand of a two-argument `X.apply(thisArg, arguments)` call the
/// compiler lowers to `ApplyKind::OwnArguments`, and a mapped body assigns no
/// formal parameter.
fn deferred_arguments_qualified(function: &EcmaFunction) -> bool {
    // A resumable body's driver runs FunctionDeclarationInstantiation (and
    // rebuilds its Vm across suspensions), so its arguments object and call
    // args do not follow the ordinary-call deferred path.
    if function.is_async || function.is_generator {
        return false;
    }
    let arguments_id = crux::intern_utf8("arguments");
    if body_declares_name(&function.params, &function.body.stmts, arguments_id) {
        return false;
    }
    // Mapped arguments alias the formals: an assignment to a formal would be
    // missed by an elided object built from the original call args.
    if !function.strict {
        let mut assigned = HashSet::new();
        collect_assigned_stmts(&function.body.stmts, &mut assigned);
        if function.params.iter().any(|param| match param.pattern {
            BindingPattern::Ident(name) => assigned.contains(&name),
            _ => true,
        }) {
            return false;
        }
    }
    let mut check = DeferredArgumentsCheck::new(function.strict);
    check.stmts(&function.body.stmts) && check.sites > 0
}

/// The AST walk behind [`deferred_arguments_qualified`]. It mirrors the
/// compiler's accepted `CallApply` shape: every bare `arguments` reference
/// must be the second argument of a non-optional `obj.apply(thisArg,
/// arguments)` call that is not in tail position or an optional chain, with no
/// other arguments observation (member read, assignment, spread, arrow
/// capture, direct eval, with, or shadowing binding).
struct DeferredArgumentsCheck {
    arguments: JsString,
    apply: JsString,
    strict: bool,
    arrow_depth: usize,
    sites: usize,
}

impl DeferredArgumentsCheck {
    fn new(strict: bool) -> Self {
        Self {
            arguments: JsString::from_utf8("arguments"),
            apply: JsString::from_utf8("apply"),
            strict,
            arrow_depth: 0,
            sites: 0,
        }
    }

    fn is_arguments(&self, name: crux::AtomId) -> bool {
        crux::lookup(name) == self.arguments
    }

    fn is_apply(&self, name: crux::AtomId) -> bool {
        crux::lookup(name) == self.apply
    }

    fn stmts(&mut self, stmts: &[Stmt]) -> bool {
        stmts.iter().all(|stmt| self.stmt(stmt))
    }

    fn stmt(&mut self, stmt: &Stmt) -> bool {
        match &stmt.kind {
            StmtKind::Block(block) => self.stmts(&block.stmts),
            StmtKind::Empty | StmtKind::Debugger | StmtKind::Break(_) | StmtKind::Continue(_) => {
                true
            }
            StmtKind::Expr(expr) => self.expr(expr, false, false),
            StmtKind::VarDecl { decls, .. } => decls.iter().all(|decl| {
                self.binding_pattern(&decl.pattern)
                    && decl
                        .init
                        .as_ref()
                        .is_none_or(|init| self.expr(init, false, false))
            }),
            StmtKind::If {
                test,
                consequent,
                alternate,
            } => {
                self.expr(test, false, false)
                    && self.stmt(consequent)
                    && alternate.as_deref().is_none_or(|a| self.stmt(a))
            }
            StmtKind::While { test, body } => self.expr(test, false, false) && self.stmt(body),
            StmtKind::DoWhile { body, test } => self.stmt(body) && self.expr(test, false, false),
            StmtKind::For {
                init,
                test,
                update,
                body,
            } => {
                let init_ok = match init {
                    None => true,
                    Some(ForInit::Expr(expr)) => self.expr(expr, false, false),
                    Some(ForInit::VarDecl { decls, .. }) => decls.iter().all(|decl| {
                        self.binding_pattern(&decl.pattern)
                            && decl
                                .init
                                .as_ref()
                                .is_none_or(|init| self.expr(init, false, false))
                    }),
                };
                init_ok
                    && test
                        .as_ref()
                        .is_none_or(|test| self.expr(test, false, false))
                    && update
                        .as_ref()
                        .is_none_or(|update| self.expr(update, false, false))
                    && self.stmt(body)
            }
            StmtKind::Return(expr) => expr
                .as_ref()
                // A strict return's final call may compile as a proper tail
                // call, which `try_compile_apply_call` refuses; over-approximate
                // tail position (disqualifying a site only keeps the eager
                // object). A sloppy return is never tail-eligible.
                .is_none_or(|expr| self.expr(expr, self.strict, false)),
            StmtKind::Throw(expr) => self.expr(expr, false, false),
            StmtKind::Labeled { body, .. } => self.stmt(body),
            StmtKind::FunctionDecl(function) => {
                // A nested ordinary function has its own `arguments`; only its
                // name can shadow the outer binding, and the body is scanned by
                // its own compilation.
                function.name.is_none_or(|name| !self.is_arguments(name))
            }
            StmtKind::ForIn {
                left, right, body, ..
            }
            | StmtKind::ForOf {
                left, right, body, ..
            } => {
                let left_ok = match left {
                    ForBinding::Expr(expr) => self.expr(expr, false, false),
                    ForBinding::VarDecl { pattern, init, .. } => {
                        self.binding_pattern(pattern)
                            && init
                                .as_ref()
                                .is_none_or(|init| self.expr(init, false, false))
                    }
                };
                left_ok && self.expr(right, false, false) && self.stmt(body)
            }
            StmtKind::Try {
                block,
                handler,
                finalizer,
            } => {
                self.stmts(&block.stmts)
                    && handler.as_ref().is_none_or(|handler| {
                        handler
                            .param
                            .as_ref()
                            .is_none_or(|param| self.binding_pattern(param))
                            && self.stmts(&handler.body.stmts)
                    })
                    && finalizer
                        .as_ref()
                        .is_none_or(|finalizer| self.stmts(&finalizer.stmts))
            }
            StmtKind::Switch {
                discriminant,
                cases,
            } => {
                self.expr(discriminant, false, false)
                    && cases.iter().all(|case| {
                        case.test
                            .as_ref()
                            .is_none_or(|test| self.expr(test, false, false))
                            && self.stmts(&case.consequent)
                    })
            }
            StmtKind::UsingDecl { .. } | StmtKind::ClassDecl(_) | StmtKind::With { .. } => false,
        }
    }

    fn binding_pattern(&mut self, pattern: &BindingPattern) -> bool {
        match pattern {
            BindingPattern::Ident(_) => true,
            BindingPattern::Array(elements) => elements.iter().all(|element| match element {
                ArrayBindingElement::Hole => true,
                ArrayBindingElement::Element(element) | ArrayBindingElement::Rest(element) => {
                    self.binding_element(element)
                }
            }),
            BindingPattern::Object(props) => props.iter().all(|prop| match prop {
                syntax::ast::ObjectBindingProperty::Property { key, element, .. } => {
                    let key_ok = match key {
                        PropertyName::Computed(expr) => self.expr(expr, false, false),
                        _ => true,
                    };
                    key_ok && self.binding_element(element)
                }
                syntax::ast::ObjectBindingProperty::Rest(element) => self.binding_element(element),
            }),
        }
    }

    fn binding_element(&mut self, element: &BindingElement) -> bool {
        self.binding_pattern(&element.pattern)
            && element
                .init
                .as_ref()
                .is_none_or(|init| self.expr(init, false, false))
    }

    fn expr(&mut self, expr: &Expr, tail: bool, in_chain: bool) -> bool {
        let propagates_tail = matches!(
            expr.kind,
            ExprKind::Conditional { .. }
                | ExprKind::Logical { .. }
                | ExprKind::Paren(_)
                | ExprKind::Sequence(_)
        );
        let child_tail = tail && propagates_tail;
        let short_circuits = matches!(expr.kind, ExprKind::Call(_) | ExprKind::Member(_))
            && expr_may_short_circuit(expr);
        let child_chain = in_chain || short_circuits;
        match &expr.kind {
            // A bare `arguments` reference is only valid when consumed by the
            // OwnArguments site handled in the Call arm.
            ExprKind::Ident(name) => !self.is_arguments(*name),
            ExprKind::Literal(_) | ExprKind::This | ExprKind::Super => true,
            ExprKind::Paren(inner) => self.expr(inner, child_tail, child_chain),
            ExprKind::Unary { operand, .. } => self.expr(operand, false, child_chain),
            ExprKind::Update { target, .. } => self.expr(target, false, child_chain),
            ExprKind::Binary { left, right, .. } | ExprKind::Logical { left, right, .. } => {
                self.expr(left, false, child_chain) && self.expr(right, child_tail, child_chain)
            }
            ExprKind::Conditional {
                test,
                consequent,
                alternate,
            } => {
                self.expr(test, false, child_chain)
                    && self.expr(consequent, child_tail, child_chain)
                    && self.expr(alternate, child_tail, child_chain)
            }
            ExprKind::Assign { target, value, .. } => {
                self.expr(target, false, child_chain) && self.expr(value, false, child_chain)
            }
            ExprKind::Member(member) => {
                if matches!(member.property, MemberProperty::Private(_)) {
                    return false;
                }
                if matches!(
                    &member.property,
                    MemberProperty::Name(name) if self.is_arguments(*name)
                ) {
                    return false;
                }
                let object_ok = self.expr(&member.object, false, child_chain);
                let key_ok = match &member.property {
                    MemberProperty::Computed(key) => self.expr(key, false, child_chain),
                    _ => true,
                };
                object_ok && key_ok
            }
            ExprKind::Call(call) => {
                if callee_is_eval(&call.callee) {
                    return false;
                }
                if self.arrow_depth == 0
                    && !in_chain
                    && !tail
                    && !expr_may_short_circuit(expr)
                    && let ExprKind::Member(member) = &call.callee.kind
                    && !member.optional
                    && !call.optional
                    && !matches!(member.object.kind, ExprKind::Super)
                    && matches!(
                        &member.property,
                        MemberProperty::Name(name) if self.is_apply(*name)
                    )
                    && call.args.len() == 2
                    && let [Argument::Expr(this_arg), Argument::Expr(second)] = call.args.as_slice()
                    && let ExprKind::Ident(name) = &second.kind
                    && self.is_arguments(*name)
                {
                    if !self.expr(&member.object, false, child_chain) {
                        return false;
                    }
                    if !self.expr(this_arg, false, child_chain) {
                        return false;
                    }
                    self.sites += 1;
                    return true;
                }
                let callee_ok = self.expr(&call.callee, false, child_chain);
                let args_ok = call.args.iter().all(|arg| match arg {
                    Argument::Expr(expr) | Argument::Spread(expr) => {
                        self.expr(expr, false, child_chain)
                    }
                });
                callee_ok && args_ok
            }
            ExprKind::New(new) => {
                self.expr(&new.callee, false, child_chain)
                    && new.args.iter().all(|arg| match arg {
                        Argument::Expr(expr) | Argument::Spread(expr) => {
                            self.expr(expr, false, child_chain)
                        }
                    })
            }
            ExprKind::Array(array) => array.elements.iter().all(|element| match element {
                ArrayElement::Hole => true,
                ArrayElement::Expr(expr) | ArrayElement::Spread(expr) => {
                    self.expr(expr, false, child_chain)
                }
            }),
            ExprKind::Object(object) => object.props.iter().all(|prop| match prop {
                ObjectProperty::Method { key, .. }
                | ObjectProperty::Get { key, .. }
                | ObjectProperty::Set { key, .. } => match key {
                    PropertyName::Computed(expr) => self.expr(expr, false, child_chain),
                    _ => true,
                },
                ObjectProperty::Init { key, value, .. } => {
                    let key_ok = match key {
                        PropertyName::Computed(expr) => self.expr(expr, false, child_chain),
                        _ => true,
                    };
                    key_ok && self.expr(value, false, child_chain)
                }
                ObjectProperty::Spread(expr) => self.expr(expr, false, child_chain),
            }),
            ExprKind::Template(template) => template
                .exprs
                .iter()
                .all(|expr| self.expr(expr, false, child_chain)),
            ExprKind::TaggedTemplate { tag, quasi } => {
                self.expr(tag, false, child_chain)
                    && quasi
                        .exprs
                        .iter()
                        .all(|expr| self.expr(expr, false, child_chain))
            }
            ExprKind::Sequence(exprs) => exprs
                .iter()
                .all(|expr| self.expr(expr, child_tail, child_chain)),
            ExprKind::Function(function) => {
                // Nested ordinary functions have their own `arguments`.
                function.name.is_none_or(|name| !self.is_arguments(name))
            }
            ExprKind::Arrow { params, body, .. } => {
                // An arrow inherits the body's `arguments`: any mention fails.
                self.arrow_depth += 1;
                let params_ok = params.iter().all(|param| self.binding_element(param));
                let body_ok = match body {
                    ArrowBody::Expr(expr) => self.expr(expr, false, false),
                    ArrowBody::Block(block) => self.stmts(&block.stmts),
                };
                self.arrow_depth -= 1;
                params_ok && body_ok
            }
            ExprKind::Yield { argument, .. } => argument
                .as_ref()
                .is_none_or(|argument| self.expr(argument, false, child_chain)),
            ExprKind::Await(argument) => self.expr(argument, false, child_chain),
            ExprKind::MetaProperty { .. } => true,
            ExprKind::Class(_) | ExprKind::PrivateIn { .. } | ExprKind::ImportCall { .. } => false,
        }
    }
}

/// The bindings visible at a function's top level: params, function-scoped
/// `var`/function declarations, direct lexical declarations, and (in sloppy
/// mode) the Annex B var-hoisted block function names. The capture prepass
/// and main scan start from this set and adjust it as they enter block, loop
/// and catch scopes.
fn function_scope_visible_bindings(
    params: &[BindingElement],
    stmts: &[Stmt],
    strict: bool,
) -> HashSet<crux::AtomId> {
    let mut visible = HashSet::new();
    for param in params {
        add_pattern_bindings(&param.pattern, &mut visible);
    }
    for name in crate::script::top_level_var_declared_names(stmts) {
        visible.insert(crux::intern_utf8(&name.to_string_lossy()));
    }
    for name in crate::script::top_level_lexically_declared_names(stmts) {
        visible.insert(crux::intern_utf8(&name.to_string_lossy()));
    }
    if !strict {
        for (name, _, hoistable) in crate::script::annex_b_function_hoists(stmts) {
            if hoistable {
                visible.insert(crux::intern_utf8(&name.to_string_lossy()));
            }
        }
    }
    visible
}

/// Lexical bindings introduced by a block statement list: direct let/const/
/// class declarations and direct function declarations.
fn direct_block_bindings(stmts: &[Stmt]) -> HashSet<crux::AtomId> {
    let mut visible = HashSet::new();
    for name in crate::script::top_level_lexically_declared_names(stmts) {
        visible.insert(crux::intern_utf8(&name.to_string_lossy()));
    }
    for stmt in stmts {
        if let StmtKind::FunctionDecl(function) = &stmt.kind
            && let Some(name) = function.name
        {
            visible.insert(name);
        }
    }
    visible
}

fn add_pattern_bindings(pattern: &BindingPattern, out: &mut HashSet<crux::AtomId>) {
    let mut names = Vec::new();
    crate::script::bound_names(pattern, &mut names);
    for name in names {
        out.insert(crux::intern_utf8(&name.to_string_lossy()));
    }
}

fn for_init_lexical_bindings(init: Option<&ForInit>) -> HashSet<crux::AtomId> {
    let mut out = HashSet::new();
    if let Some(ForInit::VarDecl { kind, decls, .. }) = init
        && *kind != VarDeclKind::Var
    {
        for decl in decls {
            add_pattern_bindings(&decl.pattern, &mut out);
        }
    }
    out
}

fn for_binding_lexical_bindings(left: &ForBinding) -> HashSet<crux::AtomId> {
    let mut out = HashSet::new();
    if let ForBinding::VarDecl { kind, pattern, .. } = left
        && *kind != VarDeclKind::Var
    {
        add_pattern_bindings(pattern, &mut out);
    }
    out
}

/// Whether the body binds `name` anywhere (params, declarations, function
/// declarations and catch params at any statement depth; nested function
/// declaration bodies are included conservatively). The `arguments`
/// shadowing checks bail on any such binding.
fn body_declares_name(params: &[BindingElement], stmts: &[Stmt], name: crux::AtomId) -> bool {
    let target = crux::lookup(name);
    params
        .iter()
        .any(|param| pattern_binds(&param.pattern, &target))
        || stmts_declare_name(stmts, &target)
}

fn pattern_binds(pattern: &BindingPattern, target: &JsString) -> bool {
    let mut names = Vec::new();
    crate::script::bound_names(pattern, &mut names);
    names.iter().any(|name| name == target)
}

fn stmts_declare_name(stmts: &[Stmt], target: &JsString) -> bool {
    stmts.iter().any(|stmt| stmt_declares_name(stmt, target))
}

fn stmt_declares_name(stmt: &Stmt, target: &JsString) -> bool {
    match &stmt.kind {
        StmtKind::Block(block) => stmts_declare_name(&block.stmts, target),
        StmtKind::VarDecl { decls, .. } | StmtKind::UsingDecl { decls, .. } => decls
            .iter()
            .any(|decl| pattern_binds(&decl.pattern, target)),
        StmtKind::FunctionDecl(function) => {
            function
                .name
                .is_some_and(|name| crux::lookup(name) == *target)
                || stmts_declare_name(&function.body.stmts, target)
        }
        StmtKind::If {
            consequent,
            alternate,
            ..
        } => {
            stmt_declares_name(consequent, target)
                || alternate
                    .as_deref()
                    .is_some_and(|alternate| stmt_declares_name(alternate, target))
        }
        StmtKind::While { body, .. }
        | StmtKind::DoWhile { body, .. }
        | StmtKind::Labeled { body, .. }
        | StmtKind::With { body, .. } => stmt_declares_name(body, target),
        StmtKind::For { init, body, .. } => {
            matches!(init, Some(ForInit::VarDecl { decls, .. }) if decls.iter().any(|decl| pattern_binds(&decl.pattern, target)))
                || stmt_declares_name(body, target)
        }
        StmtKind::ForIn { left, body, .. } | StmtKind::ForOf { left, body, .. } => {
            matches!(left, ForBinding::VarDecl { pattern, .. } if pattern_binds(pattern, target))
                || stmt_declares_name(body, target)
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            stmts_declare_name(&block.stmts, target)
                || handler.as_ref().is_some_and(|handler| {
                    handler
                        .param
                        .as_ref()
                        .is_some_and(|param| pattern_binds(param, target))
                        || stmts_declare_name(&handler.body.stmts, target)
                })
                || finalizer
                    .as_ref()
                    .is_some_and(|finalizer| stmts_declare_name(&finalizer.stmts, target))
        }
        StmtKind::Switch { cases, .. } => cases
            .iter()
            .any(|case| stmts_declare_name(&case.consequent, target)),
        StmtKind::Empty
        | StmtKind::Debugger
        | StmtKind::Break(_)
        | StmtKind::Continue(_)
        | StmtKind::Expr(_)
        | StmtKind::Return(_)
        | StmtKind::Throw(_)
        | StmtKind::ClassDecl(_) => false,
    }
}

fn with_bindings(
    visible: &HashSet<crux::AtomId>,
    added: &HashSet<crux::AtomId>,
) -> HashSet<crux::AtomId> {
    let mut out = visible.clone();
    out.extend(added.iter().copied());
    out
}

// ---- Cut 3 continuation: closure capture ----

/// The names the body's closures capture (Cut 3 continuation): walk the
/// body for closure creation sites (function/arrow/method expressions and
/// function declarations) and collect the body bindings they reference —
/// the body's *own* references are not captures. Returns `false` when a
/// closure contains a construct that observes the body's bindings through
/// the environment or the body's absent `this`/`arguments`/`new.target`/
/// `super` (arrows inherit them lexically; a direct `eval`/`with` can see
/// the body's names) — such a body stays on the environment path. The
/// loop-head per-iteration capture rule is not applied here (the scan
/// checks it while walking with the open loops).
fn collect_captures(
    stmts: &[Stmt],
    visible: &HashSet<crux::AtomId>,
    captured: &mut HashSet<crux::AtomId>,
) -> bool {
    stmts.iter().all(|stmt| match &stmt.kind {
        StmtKind::Block(block) => {
            let inner = with_bindings(visible, &direct_block_bindings(&block.stmts));
            collect_captures(&block.stmts, &inner, captured)
        }
        StmtKind::Expr(expr) => collect_expr_captures(expr, visible, captured),
        StmtKind::VarDecl { decls, .. } | StmtKind::UsingDecl { decls, .. } => {
            decls.iter().all(|decl| {
                decl.init
                    .as_ref()
                    .is_none_or(|init| collect_expr_captures(init, visible, captured))
            })
        }
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            collect_expr_captures(test, visible, captured)
                && collect_captures(std::slice::from_ref(consequent.as_ref()), visible, captured)
                && alternate.as_ref().is_none_or(|a| {
                    collect_captures(std::slice::from_ref(a.as_ref()), visible, captured)
                })
        }
        StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
            collect_expr_captures(test, visible, captured)
                && collect_captures(std::slice::from_ref(body.as_ref()), visible, captured)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            let loop_visible = with_bindings(visible, &for_init_lexical_bindings(init.as_ref()));
            let init_ok = match init {
                None => true,
                Some(ForInit::Expr(expr)) => collect_expr_captures(expr, &loop_visible, captured),
                Some(ForInit::VarDecl { decls, .. }) => decls.iter().all(|decl| {
                    decl.init
                        .as_ref()
                        .is_none_or(|init| collect_expr_captures(init, &loop_visible, captured))
                }),
            };
            init_ok
                && test
                    .as_ref()
                    .is_none_or(|t| collect_expr_captures(t, &loop_visible, captured))
                && update
                    .as_ref()
                    .is_none_or(|u| collect_expr_captures(u, &loop_visible, captured))
                && collect_captures(std::slice::from_ref(body.as_ref()), &loop_visible, captured)
        }
        StmtKind::Return(expr) => expr
            .as_ref()
            .is_none_or(|e| collect_expr_captures(e, visible, captured)),
        StmtKind::Throw(expr) => collect_expr_captures(expr, visible, captured),
        StmtKind::Labeled { body, .. } => {
            collect_captures(std::slice::from_ref(body.as_ref()), visible, captured)
        }
        StmtKind::FunctionDecl(function) => {
            closure_allows(&function.params, &function.body.stmts, visible, captured)
        }
        StmtKind::ForIn {
            left, right, body, ..
        }
        | StmtKind::ForOf {
            left, right, body, ..
        } => {
            let loop_visible = with_bindings(visible, &for_binding_lexical_bindings(left));
            let left_ok = match left {
                ForBinding::Expr(expr) => collect_expr_captures(expr, &loop_visible, captured),
                ForBinding::VarDecl { init, .. } => init
                    .as_ref()
                    .is_none_or(|init| collect_expr_captures(init, &loop_visible, captured)),
            };
            left_ok
                && collect_expr_captures(right, &loop_visible, captured)
                && collect_captures(std::slice::from_ref(body.as_ref()), &loop_visible, captured)
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            let block_visible = with_bindings(visible, &direct_block_bindings(&block.stmts));
            let block_ok = collect_captures(&block.stmts, &block_visible, captured);
            let handler_ok = handler.as_ref().is_none_or(|handler| {
                let mut names = direct_block_bindings(&handler.body.stmts);
                if let Some(param) = &handler.param {
                    add_pattern_bindings(param, &mut names);
                }
                let handler_visible = with_bindings(visible, &names);
                collect_captures(&handler.body.stmts, &handler_visible, captured)
            });
            let finalizer_ok = finalizer.as_ref().is_none_or(|finalizer| {
                let finalizer_visible =
                    with_bindings(visible, &direct_block_bindings(&finalizer.stmts));
                collect_captures(&finalizer.stmts, &finalizer_visible, captured)
            });
            block_ok && handler_ok && finalizer_ok
        }
        StmtKind::Switch {
            discriminant,
            cases,
            ..
        } => {
            let mut switch_names = HashSet::new();
            for case in cases {
                switch_names.extend(direct_block_bindings(&case.consequent));
            }
            let switch_visible = with_bindings(visible, &switch_names);
            collect_expr_captures(discriminant, visible, captured)
                && cases.iter().all(|case| {
                    case.test
                        .as_ref()
                        .is_none_or(|t| collect_expr_captures(t, visible, captured))
                        && collect_captures(&case.consequent, &switch_visible, captured)
                })
        }
        StmtKind::Empty
        | StmtKind::Debugger
        | StmtKind::Break(_)
        | StmtKind::Continue(_)
        | StmtKind::ClassDecl(_)
        | StmtKind::With { .. } => true,
    })
}

/// Walk an expression for closure creation sites (function/arrow
/// expressions, object methods/getters/setters), collecting the body
/// bindings they capture. A plain reference in the body's own code is not
/// a capture — the main scan enforces the body's own dynamic-construct
/// rules.
fn collect_expr_captures(
    expr: &Expr,
    bindings: &HashSet<crux::AtomId>,
    captured: &mut HashSet<crux::AtomId>,
) -> bool {
    match &expr.kind {
        ExprKind::Function(function) => {
            closure_allows(&function.params, &function.body.stmts, bindings, captured)
        }
        ExprKind::Arrow { params, body, .. } => {
            closure_arrow_allows(params, body, bindings, captured, false)
        }
        ExprKind::Object(object) => object.props.iter().all(|prop| match prop {
            ObjectProperty::Method { key, function } => {
                key_captures(key, bindings, captured)
                    && closure_allows(&function.params, &function.body.stmts, bindings, captured)
            }
            ObjectProperty::Get { key, body, .. } => {
                key_captures(key, bindings, captured)
                    && closure_allows(&[], &body.stmts, bindings, captured)
            }
            ObjectProperty::Set { key, body, .. } => {
                key_captures(key, bindings, captured)
                    && closure_allows(&[], &body.stmts, bindings, captured)
            }
            ObjectProperty::Init { key, value, .. } => {
                key_captures(key, bindings, captured)
                    && collect_expr_captures(value, bindings, captured)
            }
            ObjectProperty::Spread(e) => collect_expr_captures(e, bindings, captured),
        }),
        ExprKind::Array(array) => array.elements.iter().all(|element| match element {
            ArrayElement::Hole => true,
            ArrayElement::Expr(e) | ArrayElement::Spread(e) => {
                collect_expr_captures(e, bindings, captured)
            }
        }),
        ExprKind::Paren(inner) => collect_expr_captures(inner, bindings, captured),
        ExprKind::Unary { operand, .. } => collect_expr_captures(operand, bindings, captured),
        ExprKind::Update { target, .. } => collect_expr_captures(target, bindings, captured),
        ExprKind::Binary { left, right, .. } => {
            collect_expr_captures(left, bindings, captured)
                && collect_expr_captures(right, bindings, captured)
        }
        ExprKind::Logical { left, right, .. } => {
            collect_expr_captures(left, bindings, captured)
                && collect_expr_captures(right, bindings, captured)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            collect_expr_captures(test, bindings, captured)
                && collect_expr_captures(consequent, bindings, captured)
                && collect_expr_captures(alternate, bindings, captured)
        }
        ExprKind::Assign { target, value, .. } => {
            collect_expr_captures(target, bindings, captured)
                && collect_expr_captures(value, bindings, captured)
        }
        ExprKind::Member(member) => {
            collect_expr_captures(&member.object, bindings, captured)
                && match &member.property {
                    MemberProperty::Computed(key) => collect_expr_captures(key, bindings, captured),
                    _ => true,
                }
        }
        ExprKind::Call(call) => {
            collect_expr_captures(&call.callee, bindings, captured)
                && call.args.iter().all(|arg| match arg {
                    Argument::Expr(e) | Argument::Spread(e) => {
                        collect_expr_captures(e, bindings, captured)
                    }
                })
        }
        ExprKind::New(new) => {
            collect_expr_captures(&new.callee, bindings, captured)
                && new.args.iter().all(|arg| match arg {
                    Argument::Expr(e) | Argument::Spread(e) => {
                        collect_expr_captures(e, bindings, captured)
                    }
                })
        }
        ExprKind::Template(template) => template
            .exprs
            .iter()
            .all(|e| collect_expr_captures(e, bindings, captured)),
        // A tagged template calls its tag and evaluates its substitutions
        // where it appears, so a closure created by either one captures the
        // body's bindings exactly like a call's callee/arguments. The prepass
        // must agree with the main scan (`FastScopeScan::expr`), which walks
        // both: a capture this prepass missed would be laid out as a frame
        // slot the closure cannot reach.
        ExprKind::TaggedTemplate { tag, quasi } => {
            collect_expr_captures(tag, bindings, captured)
                && quasi
                    .exprs
                    .iter()
                    .all(|expr| collect_expr_captures(expr, bindings, captured))
        }
        ExprKind::Sequence(exprs) => exprs
            .iter()
            .all(|e| collect_expr_captures(e, bindings, captured)),
        // The body's own dynamic constructs (this/arguments/eval/with/...)
        // and its own plain references are the main scan's business, not a
        // capture. A suspension point's ARGUMENT is a closure-creation site
        // (a `yield function () { return i; }` — Cut 58): walk it.
        ExprKind::Yield { argument, .. } => argument
            .as_ref()
            .is_none_or(|arg| collect_expr_captures(arg, bindings, captured)),
        ExprKind::Await(argument) => collect_expr_captures(argument, bindings, captured),
        ExprKind::Ident(_)
        | ExprKind::Literal(_)
        | ExprKind::This
        | ExprKind::Super
        | ExprKind::Class(_)
        | ExprKind::PrivateIn { .. }
        | ExprKind::MetaProperty { .. }
        | ExprKind::ImportCall { .. } => true,
    }
}

/// A computed property key is the enclosing code's expression (it is
/// evaluated where the object literal is, not inside a method/accessor
/// body), so it walks like any other expression of that code — a closure it
/// contains captures the enclosing body's bindings. Non-computed keys are
/// not references. Mirrors the main scan's [`FastScopeScan::property_name`]
/// (the prepass and main scan must agree on the capture set).
fn key_captures(
    key: &PropertyName,
    bindings: &HashSet<crux::AtomId>,
    captured: &mut HashSet<crux::AtomId>,
) -> bool {
    match key {
        PropertyName::Ident(_) | PropertyName::Str(_) | PropertyName::Number(_) => true,
        PropertyName::Computed(e) => collect_expr_captures(e, bindings, captured),
    }
}

/// The interned marker for a `this` captured by an arrow from an enclosing
/// certified body (tasklist 2.3): it names a synthetic capture-context
/// binding holding the enclosing non-arrow body's `this` value. The name
/// contains a control character, so no source identifier can equal it — it
/// never collides with a real binding (`function_scope_visible_bindings` and
/// the scope helpers can never produce it). Resolved once.
fn captured_this_atom() -> crux::AtomId {
    use std::sync::OnceLock;
    static ATOM: OnceLock<crux::AtomId> = OnceLock::new();
    *ATOM.get_or_init(|| crux::string::intern_utf8("\u{1}captured-this"))
}

/// The marker's canonical name (`JsString`), shared with the env layer: the
/// capture context binds it, and an env-path arrow resolving its lexical
/// `this` recognizes the binding (env.rs `DeclarativeEnv::has_captured_this`).
/// `crux::lookup` is the interned canonical handle, so handle equality with
/// the stored binding name is exact.
pub(crate) fn captured_this_name() -> JsString {
    crux::lookup(captured_this_atom())
}

/// Whether a closure can be created inside a certified body (Cut 3
/// continuation): every identifier it references that binds in the body is
/// added to `captured` (the body context-allocates it); a reference to a
/// currently-open loop-head lexical binding bails (per-iteration contexts
/// are deferred), as does any construct that observes the body's bindings
/// through the environment or the certified body's absent
/// `this`/`arguments`/`new.target`/`super` (arrows inherit them lexically;
/// a direct `eval` or `with` can see the body's names). Its own body
/// compiles separately, so everything else is that compilation's business.
/// A body whose closure fails the check stays on the environment path
/// (correct, just slower).
fn closure_allows(
    params: &[BindingElement],
    stmts: &[Stmt],
    bindings: &HashSet<crux::AtomId>,
    captured: &mut HashSet<crux::AtomId>,
) -> bool {
    // A non-arrow function (a declaration/expression/method/getter/setter)
    // has its OWN `this`/`arguments`/`new.target`, bound at its own call:
    // walking its body in the `own` mode lets those through (they are the
    // nested function's, not observations of the analyzed body) instead of
    // bailing the enclosing body's certification.
    params.iter().all(|param| {
        param
            .init
            .as_ref()
            .is_none_or(|init| closure_expr_allows(init, bindings, captured, true))
    }) && stmts
        .iter()
        .all(|stmt| closure_stmt_allows(stmt, bindings, captured, true))
}

fn closure_arrow_allows(
    params: &[BindingElement],
    body: &ArrowBody,
    bindings: &HashSet<crux::AtomId>,
    captured: &mut HashSet<crux::AtomId>,
    own: bool,
) -> bool {
    // An arrow inherits `this`/`arguments`/`new.target` lexically from the
    // innermost enclosing non-arrow: `own` stays false for an arrow created
    // directly in the analyzed body (its references observe the body's
    // bindings) and true for an arrow inside a nested non-arrow function.
    params.iter().all(|param| {
        param
            .init
            .as_ref()
            .is_none_or(|init| closure_expr_allows(init, bindings, captured, own))
    }) && match body {
        ArrowBody::Expr(expr) => closure_expr_allows(expr, bindings, captured, own),
        ArrowBody::Block(block) => block
            .stmts
            .iter()
            .all(|s| closure_stmt_allows(s, bindings, captured, own)),
    }
}

fn closure_stmt_allows(
    stmt: &Stmt,
    bindings: &HashSet<crux::AtomId>,
    captured: &mut HashSet<crux::AtomId>,
    own: bool,
) -> bool {
    match &stmt.kind {
        StmtKind::Block(block) => block
            .stmts
            .iter()
            .all(|s| closure_stmt_allows(s, bindings, captured, own)),
        StmtKind::Empty | StmtKind::Debugger | StmtKind::Break(_) | StmtKind::Continue(_) => true,
        StmtKind::Expr(expr) => closure_expr_allows(expr, bindings, captured, own),
        StmtKind::VarDecl { decls, .. } | StmtKind::UsingDecl { decls, .. } => {
            decls.iter().all(|decl| {
                // The declared names are bound here (shadowing); only the
                // initializers are references.
                decl.init
                    .as_ref()
                    .is_none_or(|init| closure_expr_allows(init, bindings, captured, own))
            })
        }
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            closure_expr_allows(test, bindings, captured, own)
                && closure_stmt_allows(consequent, bindings, captured, own)
                && alternate
                    .as_deref()
                    .is_none_or(|a| closure_stmt_allows(a, bindings, captured, own))
        }
        StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
            closure_expr_allows(test, bindings, captured, own)
                && closure_stmt_allows(body, bindings, captured, own)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            let init_ok = match init {
                None => true,
                Some(ForInit::Expr(expr)) => closure_expr_allows(expr, bindings, captured, own),
                Some(ForInit::VarDecl { decls, .. }) => decls.iter().all(|decl| {
                    decl.init
                        .as_ref()
                        .is_none_or(|init| closure_expr_allows(init, bindings, captured, own))
                }),
            };
            init_ok
                && test
                    .as_ref()
                    .is_none_or(|t| closure_expr_allows(t, bindings, captured, own))
                && update
                    .as_ref()
                    .is_none_or(|u| closure_expr_allows(u, bindings, captured, own))
                && closure_stmt_allows(body, bindings, captured, own)
        }
        StmtKind::Return(expr) => expr
            .as_ref()
            .is_none_or(|e| closure_expr_allows(e, bindings, captured, own)),
        StmtKind::Throw(expr) => closure_expr_allows(expr, bindings, captured, own),
        StmtKind::Labeled { body, .. } => closure_stmt_allows(body, bindings, captured, own),
        StmtKind::FunctionDecl(function) => {
            closure_allows(&function.params, &function.body.stmts, bindings, captured)
        }
        StmtKind::ForIn {
            left, right, body, ..
        }
        | StmtKind::ForOf {
            left, right, body, ..
        } => {
            let left_ok = match left {
                ForBinding::Expr(expr) => closure_expr_allows(expr, bindings, captured, own),
                ForBinding::VarDecl { init, .. } => init
                    .as_ref()
                    .is_none_or(|init| closure_expr_allows(init, bindings, captured, own)),
            };
            left_ok
                && closure_expr_allows(right, bindings, captured, own)
                && closure_stmt_allows(body, bindings, captured, own)
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            block
                .stmts
                .iter()
                .all(|s| closure_stmt_allows(s, bindings, captured, own))
                && handler.as_ref().is_none_or(|handler| {
                    // The catch parameter is bound; its body walks.
                    handler
                        .body
                        .stmts
                        .iter()
                        .all(|s| closure_stmt_allows(s, bindings, captured, own))
                })
                && finalizer.as_ref().is_none_or(|f| {
                    f.stmts
                        .iter()
                        .all(|s| closure_stmt_allows(s, bindings, captured, own))
                })
        }
        StmtKind::Switch {
            discriminant,
            cases,
            ..
        } => {
            closure_expr_allows(discriminant, bindings, captured, own)
                && cases.iter().all(|case| {
                    case.test
                        .as_ref()
                        .is_none_or(|t| closure_expr_allows(t, bindings, captured, own))
                        && case
                            .consequent
                            .iter()
                            .all(|s| closure_stmt_allows(s, bindings, captured, own))
                })
        }
        StmtKind::ClassDecl(_) | StmtKind::With { .. } => false,
    }
}

/// A property key is not a reference unless it is computed, and a computed
/// key is the enclosing code's expression: it is evaluated where the object
/// literal is, so it walks like any other expression of that code (including
/// a nested closure's key, which is still evaluated in the enclosing scope).
fn key_allows(
    key: &PropertyName,
    bindings: &HashSet<crux::AtomId>,
    captured: &mut HashSet<crux::AtomId>,
    own: bool,
) -> bool {
    match key {
        PropertyName::Ident(_) | PropertyName::Str(_) | PropertyName::Number(_) => true,
        PropertyName::Computed(e) => closure_expr_allows(e, bindings, captured, own),
    }
}

/// Whether `callee` is the identifier `eval` looking through parentheses: a
/// potential direct eval (spec 13.4.3 — parentheses are transparent to a
/// reference, so `(eval)(...)` is direct and cannot run on the certified
/// frame-slot path).
/// Whether `expr` is the bare identifier `arguments` (arguments/apply Phase 2
/// OwnArguments classification).
fn is_arguments_ident(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::Ident(id) if crux::lookup(*id) == JsString::from_utf8("arguments")
    )
}

fn callee_is_eval(callee: &Expr) -> bool {
    let mut callee = callee;
    while let ExprKind::Paren(inner) = &callee.kind {
        callee = inner;
    }
    matches!(
        callee.kind,
        ExprKind::Ident(id) if crux::lookup(id) == JsString::from_utf8("eval")
    )
}

fn closure_expr_allows(
    expr: &Expr,
    bindings: &HashSet<crux::AtomId>,
    captured: &mut HashSet<crux::AtomId>,
    own: bool,
) -> bool {
    match &expr.kind {
        // A read or write of a body binding is a capture: the body
        // context-allocates it. `arguments` is the special binding the fast
        // path never creates — for the ANALYZED body; inside a nested
        // non-arrow function (`own`) it is that function's own arguments
        // object. A lexical for-head binding is captured like any other —
        // the loop's per-iteration env gives the closure the
        // fresh-per-iteration value it needs.
        ExprKind::Ident(name) => {
            if !own && crux::lookup(*name) == JsString::from_utf8("arguments") {
                return false;
            }
            if bindings.contains(name) {
                captured.insert(*name);
            }
            true
        }
        ExprKind::Literal(_) => true,
        ExprKind::Array(array) => array.elements.iter().all(|element| match element {
            ArrayElement::Hole => true,
            ArrayElement::Expr(e) | ArrayElement::Spread(e) => {
                closure_expr_allows(e, bindings, captured, own)
            }
        }),
        ExprKind::Object(object) => object.props.iter().all(|prop| match prop {
            // A method/getter/setter's *body* is a nested closure, but its
            // computed key is the enclosing code's expression (evaluated where
            // the literal is), so the key walks like any other expression of
            // that code — a binding it references is a capture too.
            ObjectProperty::Method { key, function } => {
                key_allows(key, bindings, captured, own)
                    && closure_allows(&function.params, &function.body.stmts, bindings, captured)
            }
            ObjectProperty::Get { key, body, .. } => {
                key_allows(key, bindings, captured, own)
                    && closure_allows(&[], &body.stmts, bindings, captured)
            }
            ObjectProperty::Set { key, body, .. } => {
                // The setter's parameter is bound in the closure.
                key_allows(key, bindings, captured, own)
                    && closure_allows(&[], &body.stmts, bindings, captured)
            }
            ObjectProperty::Init { key, value, .. } => {
                key_allows(key, bindings, captured, own)
                    && closure_expr_allows(value, bindings, captured, own)
            }
            ObjectProperty::Spread(e) => closure_expr_allows(e, bindings, captured, own),
        }),
        ExprKind::Paren(inner) => closure_expr_allows(inner, bindings, captured, own),
        ExprKind::Unary { operand, .. } => closure_expr_allows(operand, bindings, captured, own),
        ExprKind::Update { target, .. } => closure_expr_allows(target, bindings, captured, own),
        ExprKind::Binary { left, right, .. } => {
            closure_expr_allows(left, bindings, captured, own)
                && closure_expr_allows(right, bindings, captured, own)
        }
        ExprKind::Logical { left, right, .. } => {
            closure_expr_allows(left, bindings, captured, own)
                && closure_expr_allows(right, bindings, captured, own)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            closure_expr_allows(test, bindings, captured, own)
                && closure_expr_allows(consequent, bindings, captured, own)
                && closure_expr_allows(alternate, bindings, captured, own)
        }
        ExprKind::Assign { target, value, .. } => {
            // An assignment target is a reference (writing a body binding is
            // a capture).
            closure_expr_allows(target, bindings, captured, own)
                && closure_expr_allows(value, bindings, captured, own)
        }
        ExprKind::Member(member) => {
            if matches!(member.property, MemberProperty::Private(_)) {
                return false;
            }
            let object_ok = closure_expr_allows(&member.object, bindings, captured, own);
            let key_ok = match &member.property {
                // A property name is not a reference.
                MemberProperty::Computed(key) => closure_expr_allows(key, bindings, captured, own),
                _ => true,
            };
            object_ok && key_ok
        }
        ExprKind::Call(call) => {
            if callee_is_eval(&call.callee) {
                return false;
            }
            closure_expr_allows(&call.callee, bindings, captured, own)
                && call.args.iter().all(|arg| match arg {
                    Argument::Expr(e) | Argument::Spread(e) => {
                        closure_expr_allows(e, bindings, captured, own)
                    }
                })
        }
        ExprKind::New(new) => {
            closure_expr_allows(&new.callee, bindings, captured, own)
                && new.args.iter().all(|arg| match arg {
                    Argument::Expr(e) | Argument::Spread(e) => {
                        closure_expr_allows(e, bindings, captured, own)
                    }
                })
        }
        ExprKind::Template(template) => template
            .exprs
            .iter()
            .all(|e| closure_expr_allows(e, bindings, captured, own)),
        // A tagged template is a call whose first argument is the template
        // object: the tag is a callee-like reference and the substitutions are
        // ordinary expressions, so both walk like a `Call`'s callee/arguments.
        // A direct `eval` tag keeps the call arm's rejection (a dynamic-scope
        // callee this walk cannot model).
        ExprKind::TaggedTemplate { tag, quasi } => {
            if matches!(
                &tag.kind,
                ExprKind::Ident(id) if crux::lookup(*id) == JsString::from_utf8("eval")
            ) {
                return false;
            }
            closure_expr_allows(tag, bindings, captured, own)
                && quasi
                    .exprs
                    .iter()
                    .all(|expr| closure_expr_allows(expr, bindings, captured, own))
        }
        ExprKind::Sequence(exprs) => exprs
            .iter()
            .all(|e| closure_expr_allows(e, bindings, captured, own)),
        ExprKind::Function(function) => {
            closure_allows(&function.params, &function.body.stmts, bindings, captured)
        }
        ExprKind::Arrow { params, body, .. } => {
            closure_arrow_allows(params, body, bindings, captured, own)
        }
        // `yield`/`await` suspend the closure itself, never the enclosing
        // body, so they are fine here — their operands still walk.
        ExprKind::Yield {
            argument: Some(argument),
            ..
        }
        | ExprKind::Await(argument) => closure_expr_allows(argument, bindings, captured, own),
        ExprKind::Yield { argument: None, .. } => true,
        // The analyzed body's `this` is never visible inside a closure
        // unless the closure is an arrow (then `own` is false). Under `own`
        // (a nested non-arrow function) `this` is that function's own.
        // Tasklist 2.3: an ARROW's lexical `this` no longer bails the body —
        // the walk records the reserved marker as a capture (the analyzed
        // body decides, in `analyze_scope`, whether it can supply `this`: a
        // non-arrow captures it into its context; an arrow reads it from its
        // own outer chain; either is absent -> env path).
        // `super`/class/private/import constructs stay rejected even under
        // `own` — they need machinery this walk does not model (a class body
        // could capture body bindings through methods the walk never enters),
        // so such closures still bail the body.
        ExprKind::This => {
            if own {
                true
            } else {
                captured.insert(captured_this_atom());
                true
            }
        }
        ExprKind::Super
        | ExprKind::Class(_)
        | ExprKind::PrivateIn { .. }
        | ExprKind::MetaProperty { .. }
        | ExprKind::ImportCall { .. } => false,
    }
}

/// One open lexical scope's shadow bookkeeping, in lockstep with the scan's
/// scope stack (`block_names_stack`). The flat name→slot map cannot hold two
/// live bindings with one name, so a lexical declaration that shadows a live
/// binding gets a scratch frame slot instead (`shadow_slots`) and never takes
/// the map's slot. A reference to the name inside the scope resolves to that
/// scratch slot — the compiler's `shadow_scopes` stack mirrors these frames —
/// but only once the declaration has been scanned: a reference before it (or
/// to a name the scope shadows without ever binding, like a catch parameter
/// that shadows a live binding) still bails the body.
#[derive(Default)]
struct ShadowFrame {
    /// The scope's own lexical declaration names that shadow a live binding
    /// of the same name, pre-computed at scope entry from the scope's
    /// statement list (or its for-head declarations).
    shadowing: HashSet<crux::AtomId>,
    /// The shadow bindings already declared, in scan order: name → (slot,
    /// is_const).
    declared: HashMap<crux::AtomId, (usize, bool)>,
    /// Every name the scope binds lexically, pre-computed at scope entry
    /// (`direct_block_bindings`, or the `for` head's names): a reference to
    /// one of them before its declaration is the scope's own TDZ read, not an
    /// environment read.
    bound: HashSet<crux::AtomId>,
    /// The scope's source span (the `Block`'s, the `switch` statement's, the
    /// catch body's): the id the compiler keys the block-entry TDZ re-arm on.
    /// `None` for a `for` head scope, whose declarators run once before any
    /// reference and so never needs the re-arm.
    span: Option<(u32, u32)>,
    /// Whether a reference to one of this scope's own bindings was scanned
    /// before its declaration. That TDZ read is observable again on every
    /// re-entry of the block, so the compiled block re-arms the marker at
    /// entry (`tdz_reset_scopes`).
    needs_tdz_reset: bool,
}

/// The frame layout under construction: the flat name→slot map (safe
/// because a certified body declares every lexical name at most once while it
/// is live and references it only inside its declaring scope), the per-slot TDZ
/// marks, and the `const` names (the frame has no const enforcement, so the
/// scan rejects any reassignment).
#[derive(Default)]
struct FastScopeScan {
    slots: HashMap<crux::AtomId, usize>,
    next_slot: usize,
    /// In lockstep with `slots`: `true` for a `let`/`const` slot, which the
    /// frame starts uninitialized (the TDZ marker `LoadLocal`/`StoreLocal`
    /// check).
    tdz: Vec<bool>,
    consts: HashSet<crux::AtomId>,
    /// The lexical names whose binding has been RETIRED (its declaring scope
    /// closed). A retired name's frame slot is free for reuse — the flat
    /// name→slot map is the codegen's only resolution, so a repeated name must
    /// share one slot, which is sound exactly when the live ranges are
    /// disjoint (a retired binding's scope is closed) — and a reference to a
    /// retired name from outside its scope must bail: the map would resolve it
    /// to that slot, which no longer holds the binding (or holds a later,
    /// unrelated one). The flag means "the slot exists and no live binding
    /// owns it": a later declaration that takes the slot over clears it
    /// ([`FastScopeScan::reclaim_slot`]), and closing a scope whose
    /// declarations own it sets it again.
    retired: HashSet<crux::AtomId>,
    /// The spans of the scopes whose TDZ read was seen before the binding's
    /// declaration (a `ShadowFrame::needs_tdz_reset` frame at close): the
    /// compiler emits a block-entry `ResetTdz` for these.
    tdz_reset_scopes: HashSet<(u32, u32)>,
    /// The names referenced while no slot/context binding of that name was
    /// live (an env/global read at that point). A lexical declaration that
    /// later claims the flat map's slot for one of these names would make the
    /// earlier reference resolve to its slot in the compiled body — the flat
    /// map is function-wide, while the binding is not in scope at the earlier
    /// point — so such a declaration bails the body to the env path.
    env_references: HashSet<crux::AtomId>,
    /// The block depths of the loop bodies currently being scanned: a
    /// lexical binding declared at or below one (a loop-body declaration)
    /// is fresh per iteration (spec 14.7.4.3 — the body block re-creates
    /// each iteration), which the certified per-iteration machinery covers
    /// only for the loop-head names.
    open_loop_body_depths: Vec<usize>,
    /// The lexical bindings declared inside an open loop body: a closure
    /// capturing one bails the body to the env path (the per-iteration
    /// freshness of a body-block scope is not flattenable into the capture
    /// context). A plain `for` HEAD binding is not one of these even when the
    /// `for` sits inside another loop's body: the head has its own
    /// per-iteration handling (`for_head_lexicals` + the compiler's
    /// `has_context` arm), which is why `scanning_for_head` suppresses this
    /// marking. The for-in/for-of arms allocate their heads themselves and so
    /// never reach the marking at all.
    loop_body_lexicals: HashSet<crux::AtomId>,
    /// Set while the scan is declaring a plain `for` head, so a lexical head
    /// inside another loop's body is not mistaken for a body-block lexical.
    scanning_for_head: bool,
    /// The names visible at the current scan point: the body's top-level
    /// bindings adjusted scope by scope in lockstep with `collect_captures`.
    /// The closure walkers test references against this set to find captures.
    visible: HashSet<crux::AtomId>,
    /// Param name → position (a captured param's context binding is
    /// initialized with the call argument).
    param_position: HashMap<crux::AtomId, usize>,
    /// The names a closure in the body captures (Cut 3 continuation): these
    /// get context bindings instead of frame slots. The frame/context
    /// layout for the captured declared bindings is decided in `decls`.
    captured: HashSet<crux::AtomId>,
    context_slots: HashMap<crux::AtomId, usize>,
    context_names: Vec<crux::AtomId>,
    context_tdz: Vec<bool>,
    context_const: Vec<bool>,
    context_param: Vec<Option<usize>>,
    /// Whether the body is a strict non-arrow function whose own `arguments`
    /// reads are the unmapped arguments object (Cut 3 continuation).
    allow_arguments: bool,
    /// The body references `arguments`: it gets an `arguments` slot the
    /// certified call fills with the unmapped arguments object.
    observes_arguments: bool,
    /// Whether the body is a non-arrow function whose own `this` reads are
    /// the call's `this` value (Cut 3 continuation; arrows' `this` is
    /// lexical).
    allow_this: bool,
    /// Tasklist 2.3: whether an ARROW body's lexical `this` is available
    /// from its outer chain — the enclosing certified body captured it (the
    /// [`captured_this_atom`] marker is in the function record's
    /// `outer_chain`). Direct `this` reads in such a body compile to a
    /// context-chain read instead of bailing to the env path.
    this_from_chain: bool,
    /// The body references `this`: it gets a `this` slot the certified call
    /// fills with the OrdinaryCallBindThis result.
    observes_this: bool,
    /// Whether the body is a non-arrow method/accessor whose `super` reads
    /// resolve through the home object (Cut 61): class and object-literal
    /// methods and accessors — class CONSTRUCTORS (and arrows, whose `super`
    /// is lexical) stay on the env path (a derived constructor's `super()`
    /// and the this-before-super() TDZ need the Function env).
    allow_super: bool,
    /// The body references `super` (property access or `super.m()` calls):
    /// it gets a `this` slot too — the super receiver is the this binding.
    observes_super: bool,
    /// Whether the body is strict (Cut 6 first slice): a strict body's
    /// block function declarations are block-scoped only — no Annex B var
    /// hoist.
    strict: bool,
    /// The body's top-level lexical declaration names (let/const/class/
    /// using): an Annex B block function whose name collides stays
    /// block-scoped (B.3.3.4 step 2).
    top_lexicals: HashSet<crux::AtomId>,
    /// The body-wide Annex B hoist decision per declaration span
    /// (script::annex_b_function_hoists): `false` when the name collides
    /// with a lexical in any enclosing statement list (order-independent).
    hoist_spans: HashMap<(u32, u32), bool>,
    /// The live Annex B block functions allocated so far, in declaration
    /// order (Carried to the ScopeInfo for the compiler).
    annex_b: Vec<AnnexBFunction>,
    /// The hoisted Annex B statement-position function declarations (Cut 6
    /// continuation): (span → entry) for the statement's compile.
    statement_fns: Vec<AnnexBStatementFn>,
    /// The names bound in each open block statement (Cut 6 first slice):
    /// the already-bound check is per block — a `let` or function
    /// declaration in a sibling block does not suppress this block's
    /// declaration (B.3.2.1 step 3 checks the block env's own bindings).
    block_names_stack: Vec<HashSet<crux::AtomId>>,
    /// The for-head lexical names, keyed by the for statement's depth: a
    /// reference outside the open loop (after the statement, or in a
    /// sibling scope) would leak the flat slot, so the scan rejects it.
    for_head_lexicals: HashMap<crux::AtomId, usize>,
    /// The for-head lexicals of the loops currently being scanned (the
    /// head exprs and body are inside the loop's scope; the same depth
    /// after the loop is not).
    open_for_heads: Vec<HashSet<crux::AtomId>>,
    /// In lockstep with `block_names_stack`: one frame per open scope holding
    /// the shadow bookkeeping for that scope — the names its own lexical
    /// declarations shadow (a live binding of the same name already owns the
    /// flat slot) and, for the ones whose declaration has been scanned, the
    /// scratch slot each resolves to.
    shadow_frames: Vec<ShadowFrame>,
    /// The shadowing declaration whose scratch slot was allocated by the most
    /// recent `declare_pattern_name` call, `(name, slot, is_const)`. `decls`
    /// moves it into the scope frame once the declarator's initializer has
    /// been scanned: a reference to the binding is only resolvable from
    /// there on, so a pre-declaration reference bails the body.
    pending_shadow: Option<(crux::AtomId, usize, bool)>,
    /// The span of every shadowing declaration whose value is routed to a
    /// scratch frame slot instead of the flat map's slot for its name
    /// (the compiler's `ScopeInfo::shadow_slots`).
    shadow_slots: HashMap<(u32, u32), usize>,
    /// The catch parameters left unbound for the same reason: binding one would
    /// clobber the shadowed binding's slot (the interpreter's `CatchBind` and
    /// the JIT's `catch_bind` both skip the write).
    shadowed_catch_params: HashSet<crux::AtomId>,
}

impl FastScopeScan {
    /// Open a block scope, in lockstep: an empty declared-names set that grows
    /// as the scope's declarations are scanned, and the names the scope's own
    /// lexical declarations shadow — a live binding of the enclosing body
    /// already owns the flat slot for each, so the declaration cannot have its
    /// own and a reference to it inside the scope must bail.
    fn open_scope(&mut self, stmts: &[Stmt], span: Option<(u32, u32)>) {
        let shadowed = self.shadowed_by(stmts);
        self.block_names_stack.push(HashSet::new());
        self.shadow_frames.push(ShadowFrame {
            shadowing: shadowed,
            declared: HashMap::new(),
            bound: direct_block_bindings(stmts),
            span,
            needs_tdz_reset: false,
        });
    }

    /// Open a scope frame whose shadowing set and bound names are given (the
    /// `for` statement's head lexical scope, the `switch` block).
    fn push_shadow_frame(
        &mut self,
        shadowing: HashSet<crux::AtomId>,
        bound: HashSet<crux::AtomId>,
        span: Option<(u32, u32)>,
    ) {
        self.shadow_frames.push(ShadowFrame {
            shadowing,
            declared: HashMap::new(),
            bound,
            span,
            needs_tdz_reset: false,
        });
    }

    /// Pop the innermost scope frame, recording its span when a
    /// pre-declaration TDZ read was seen inside it.
    fn pop_shadow_frame(&mut self) {
        if let Some(frame) = self.shadow_frames.pop()
            && frame.needs_tdz_reset
            && let Some(span) = frame.span
        {
            self.tdz_reset_scopes.insert(span);
        }
    }

    /// Whether `name` resolves to a shadow binding in an open scope: `false`
    /// when no open scope shadows the name, `true` when the innermost such
    /// scope has scanned its declaration (the reference is then the shadow
    /// binding's, resolved by the compiler's shadow scope stack), `None` when
    /// the reference must bail the body (before the declaration, or a shadow
    /// the scope never binds).
    fn shadow_reference(&self, name: crux::AtomId) -> Option<bool> {
        for frame in self.shadow_frames.iter().rev() {
            if frame.shadowing.contains(&name) {
                return Some(frame.declared.contains_key(&name));
            }
        }
        None
    }

    /// Whether `name` is const for a write at this point: an active shadow
    /// binding's own mutability (the outer binding's `const` does not reach
    /// it), otherwise the flat `consts` set.
    fn name_is_const(&self, name: crux::AtomId) -> bool {
        for frame in self.shadow_frames.iter().rev() {
            if let Some(&(_, is_const)) = frame.declared.get(&name) {
                return is_const;
            }
            if frame.shadowing.contains(&name) {
                // Not yet declared: the reference bails anyway.
                return true;
            }
        }
        self.consts.contains(&name)
    }

    /// The names a statement list's own lexical declarations shadow: each is a
    /// name this body already owns a live slot for, which the flat
    /// name→slot map cannot tell apart from the new binding.
    fn shadowed_by(&self, stmts: &[Stmt]) -> HashSet<crux::AtomId> {
        crate::script::top_level_lexically_declared_names(stmts)
            .into_iter()
            .map(|name| crux::intern_utf8(&name.to_string_lossy()))
            .filter(|name| {
                !self.retired.contains(name)
                    && (self.slots.contains_key(name) || self.env_references.contains(name))
            })
            .collect()
    }

    /// Close the innermost scope frame opened by `push_shadow_frame` (a `for`
    /// head scope or the `switch` block): nothing retires, the scope's
    /// shadowing names never owned a flat slot.
    fn close_shadow_frame(&mut self) {
        self.pop_shadow_frame();
    }

    /// Close the innermost block scope: its lexical bindings retire (their
    /// slots become reusable and references to them from here on bail).
    fn close_scope(&mut self) {
        if let Some(names) = self.block_names_stack.pop() {
            for name in names {
                // A block function may also own the live function-scoped
                // Annex B var binding in the flat map; that binding outlives
                // the block, so the slot is not free for a later same-name
                // declaration to take over.
                let live_annex_b_var = self
                    .annex_b
                    .iter()
                    .any(|entry| entry.name == name && entry.var_slot.is_some());
                if !live_annex_b_var {
                    self.retired.insert(name);
                }
            }
        }
        self.pop_shadow_frame();
    }

    /// Take over the slot a retired same-name binding left behind: the flag is
    /// only valid while the name's slot has no live owner, so a declaration
    /// that reuses the slot must clear it. Leaving it set would let a *later*
    /// same-name binding reuse a slot a live binding owns
    /// (`{ let q = 1; } let q = 2; { let q = 3; }` — the block would share the
    /// root binding's slot and clobber it).
    fn reclaim_slot(&mut self, name: crux::AtomId) {
        self.retired.remove(&name);
    }

    /// Extend the visible-binding set for a nested scope, returning the
    /// previous set to restore with [`FastScopeScan::leave_visible`].
    fn enter_visible(&mut self, added: &HashSet<crux::AtomId>) -> HashSet<crux::AtomId> {
        let previous = std::mem::take(&mut self.visible);
        let mut visible = previous.clone();
        visible.extend(added.iter().copied());
        self.visible = visible;
        previous
    }

    fn leave_visible(&mut self, previous: HashSet<crux::AtomId>) {
        self.visible = previous;
    }

    fn stmts(&mut self, stmts: &[Stmt], depth: usize) -> bool {
        stmts.iter().all(|stmt| self.stmt(stmt, depth))
    }

    fn stmt(&mut self, stmt: &Stmt, depth: usize) -> bool {
        match &stmt.kind {
            StmtKind::Block(block) => {
                self.open_scope(&block.stmts, Some((block.span.start, block.span.end)));
                let previous = self.enter_visible(&direct_block_bindings(&block.stmts));
                let result = self.stmts(&block.stmts, depth + 1);
                self.leave_visible(previous);
                self.close_scope();
                result
            }
            StmtKind::Empty | StmtKind::Debugger | StmtKind::Break(_) | StmtKind::Continue(_) => {
                true
            }
            StmtKind::Expr(expr) => self.expr(expr, depth),
            StmtKind::VarDecl { kind, decls } => self.decls(kind, decls, depth),
            StmtKind::If {
                test,
                consequent,
                alternate,
            } => {
                self.expr(test, depth)
                    && self.stmt(consequent, depth + 1)
                    && alternate.as_deref().is_none_or(|a| self.stmt(a, depth + 1))
            }
            StmtKind::While { test, body } => {
                // The body is a loop body like a `for`'s: a lexical it
                // declares is fresh per iteration, so a closure capturing one
                // must stay on the env path (`loop_body_lexicals`).
                self.open_loop_body_depths.push(depth + 1);
                let body_ok = self.expr(test, depth) && self.stmt(body, depth + 1);
                self.open_loop_body_depths.pop();
                body_ok
            }
            StmtKind::DoWhile { body, test } => {
                self.open_loop_body_depths.push(depth + 1);
                let body_ok = self.stmt(body, depth + 1);
                self.open_loop_body_depths.pop();
                body_ok && self.expr(test, depth)
            }
            StmtKind::For {
                init,
                test,
                update,
                body,
            } => {
                // A `using`/`await using` head registers a disposable
                // resource and binds immutably (spec 15.14.2), which the
                // certified frame slot has no machinery for — the env path
                // owns it. Matches the for-in/for-of head rejection below.
                if let Some(ForInit::VarDecl { kind, .. }) = init
                    && matches!(*kind, VarDeclKind::Using | VarDeclKind::AwaitUsing)
                {
                    return false;
                }
                // A lexical for-head binding is scoped to the for statement
                // itself (its head exprs and body): a reference at the same
                // depth after the loop would leak the flat slot, so the
                // scan rejects it (the body bails to the env path). Pattern
                // heads (Cut 59) contribute every bound name.
                let mut head_names = HashSet::new();
                let mut pattern_head_captured = false;
                if let Some(ForInit::VarDecl { kind, decls, .. }) = init
                    && *kind != VarDeclKind::Var
                {
                    for decl in decls {
                        if let BindingPattern::Ident(name) = decl.pattern {
                            head_names.insert(name);
                        } else {
                            // A captured lexical PATTERN head needs
                            // per-iteration freshness, which the certified
                            // machinery covers only for ident heads — stay on
                            // the env path. The names still scope to the loop
                            // (a reference after it would leak the flat slot).
                            let mut names = Vec::new();
                            crate::script::bound_names(&decl.pattern, &mut names);
                            for name in names {
                                let name = crux::intern_utf8(&name.to_string_lossy());
                                if self.captured.contains(&name) {
                                    pattern_head_captured = true;
                                }
                                head_names.insert(name);
                            }
                        }
                    }
                }
                // A head declaration that shadows a LIVE binding gets a
                // scratch slot (the scope frame below marks the name) and
                // never owns the flat map's slot — the outer binding keeps
                // it, so the name is not registered as a for-head lexical:
                // references after the loop must still resolve to the outer
                // binding, not bail.
                let shadow_head: HashSet<crux::AtomId> = head_names
                    .iter()
                    .copied()
                    .filter(|name| {
                        !self.retired.contains(name)
                            && (self.slots.contains_key(name) || self.env_references.contains(name))
                    })
                    .collect();
                for name in &head_names {
                    if !shadow_head.contains(name) {
                        self.for_head_lexicals.insert(*name, depth);
                    }
                }
                self.push_shadow_frame(shadow_head, head_names.clone(), None);
                self.open_for_heads.push(head_names);
                let previous = self.enter_visible(&for_init_lexical_bindings(init.as_ref()));
                let init_ok = match init {
                    None => true,
                    Some(ForInit::Expr(expr)) => self.expr(expr, depth),
                    Some(ForInit::VarDecl { kind, decls }) => {
                        // A head declaration is a loop-head binding, not a
                        // body-block lexical, even when this `for` sits
                        // inside another loop's body.
                        let outer = self.scanning_for_head;
                        self.scanning_for_head = true;
                        let ok = self.decls(kind, decls, depth);
                        self.scanning_for_head = outer;
                        ok
                    }
                };
                self.open_loop_body_depths.push(depth + 1);
                let result = !pattern_head_captured
                    && init_ok
                    && test.as_ref().is_none_or(|t| self.expr(t, depth))
                    && update.as_ref().is_none_or(|u| self.expr(u, depth))
                    && self.stmt(body, depth + 1);
                self.open_loop_body_depths.pop();
                self.open_for_heads.pop();
                self.leave_visible(previous);
                self.close_shadow_frame();
                result
            }
            StmtKind::Return(expr) => expr.as_ref().is_none_or(|e| self.expr(e, depth)),
            StmtKind::Throw(expr) => self.expr(expr, depth),
            StmtKind::Labeled { body, .. } => self.stmt(body, depth),
            StmtKind::FunctionDecl(function) => {
                // A top-level function declaration binds a function-scoped
                // name like a `var` (initialized to the function value at
                // entry — spec 10.2.11), so it certifies; the declaration
                // statement itself is empty (15.2.6).
                if depth == 0 {
                    if function.statement_position {
                        return false;
                    }
                    let Some(name) = function.name else {
                        return false;
                    };
                    if self.captured.contains(&name) && !self.context_slots.contains_key(&name) {
                        self.context_slots.insert(name, self.context_names.len());
                        self.context_names.push(name);
                        self.context_tdz.push(false);
                        self.context_const.push(false);
                        self.context_param.push(None);
                    } else if !self.captured.contains(&name) && !self.slots.contains_key(&name) {
                        let slot = self.next_slot;
                        self.tdz.push(false);
                        self.next_slot += 1;
                        self.slots.insert(name, slot);
                    }
                    return true;
                }
                // Cut 6 continuation (Annex B): a statement-position
                // function declaration (`if (x) function f() {}`) — the
                // hoisted var binding is the only observable binding (the
                // env path's transient block env is unobservable), so the
                // statement instantiates the closure into its slot. The
                // hoist conditions match the block-level form; a dead
                // declaration (parameter/lexical conflict, async/generator)
                // compiles to nothing.
                if function.statement_position {
                    let Some(name) = function.name else {
                        return false;
                    };
                    let hoisted = !self.strict
                        && !function.is_async
                        && !function.is_generator
                        && !self.top_lexicals.contains(&name)
                        && !self.param_position.contains_key(&name)
                        && self
                            .hoist_spans
                            .get(&(function.span.start, function.span.end))
                            .copied()
                            .unwrap_or(false);
                    if hoisted {
                        // A captured name's var binding lives in the capture
                        // context (like any captured var); otherwise the
                        // function-scoped frame slot (reused when a `var` or
                        // top-level declaration already claims it).
                        let (frame_slot, context_slot) = if self.captured.contains(&name)
                            && !self.context_slots.contains_key(&name)
                        {
                            let index = self.context_names.len();
                            self.context_slots.insert(name, index);
                            self.context_names.push(name);
                            self.context_tdz.push(false);
                            self.context_const.push(false);
                            self.context_param.push(None);
                            (None, Some(index))
                        } else if self.captured.contains(&name) {
                            (None, self.context_slots.get(&name).copied())
                        } else if !self.slots.contains_key(&name) {
                            let slot = self.next_slot;
                            self.tdz.push(false);
                            self.next_slot += 1;
                            self.slots.insert(name, slot);
                            (Some(slot), None)
                        } else {
                            (self.slots.get(&name).copied(), None)
                        };
                        self.statement_fns.push(AnnexBStatementFn {
                            name,
                            span: function.span,
                            frame_slot,
                            context_slot,
                        });
                    }
                    return true;
                }
                // Cut 6 first slice (Annex B): a block-level function
                // declaration binds a block-scoped binding (initialized at
                // block entry) and, when the hoist applies, the
                // function-scoped var binding. Statement-position
                // declarations (bare `if (x) function f() {}`) and
                // declarations whose name a closure captures (the per-block
                // binding must be reachable through the env chain) stay on
                // the env path.
                let Some(name) = function.name else {
                    return false;
                };
                if self.captured.contains(&name) {
                    return false;
                }
                // Already bound in this block (an earlier function
                // declaration, or a catch parameter): the block binding must
                // end up holding the *last* declaration (B.3.3.4), and the
                // certified flat slots are written once at block entry. Bail to
                // the env path, which instantiates every declaration. A
                // same-block lexical is an early error and never reaches here.
                if self
                    .block_names_stack
                    .last()
                    .is_some_and(|names| names.contains(&name))
                {
                    return false;
                }
                // The hoist (B.3.3.4): a sloppy plain declaration whose
                // name is not a top-level lexical, a parameter, or any
                // enclosing statement list's lexical. The var binding
                // reuses an existing function-scoped slot (`var` or a
                // top-level function declaration of the same name) or gets
                // a fresh one.
                let var_slot = if !self.strict
                    && !function.is_async
                    && !function.is_generator
                    && !self.top_lexicals.contains(&name)
                    && !self.param_position.contains_key(&name)
                    && self
                        .hoist_spans
                        .get(&(function.span.start, function.span.end))
                        .copied()
                        .unwrap_or(false)
                {
                    match self.slots.get(&name) {
                        Some(slot) => Some(*slot),
                        None => {
                            let slot = self.next_slot;
                            self.tdz.push(false);
                            self.next_slot += 1;
                            self.slots.insert(name, slot);
                            Some(slot)
                        }
                    }
                } else {
                    None
                };
                let block_slot = self.next_slot;
                self.tdz.push(false);
                self.next_slot += 1;
                self.annex_b.push(AnnexBFunction {
                    name,
                    span: function.span,
                    function: Box::new(function.clone()),
                    block_slot,
                    var_slot,
                });
                if let Some(top) = self.block_names_stack.last_mut() {
                    top.insert(name);
                }
                true
            }
            StmtKind::ForIn {
                left, right, body, ..
            }
            | StmtKind::ForOf {
                left, right, body, ..
            } => {
                // Cut 3 continuation (for-of/for-in heads): a certified head
                // is a plain Ident VarDecl (var/let/const) whose binding is a
                // flat slot or the capture context, written per iteration.
                // Destructuring heads, expression targets (member/ident
                // assignment references), and `using` heads bind through the
                // environment machinery and keep the whole body on the env
                // path.
                if matches!(&stmt.kind, StmtKind::ForOf { is_await: true, .. }) {
                    return false;
                }
                let (kind, pattern, init) = match left {
                    ForBinding::VarDecl {
                        kind,
                        pattern,
                        init,
                    } => (*kind, pattern, init.as_ref()),
                    ForBinding::Expr(_) => return false,
                };
                if matches!(kind, VarDeclKind::Using | VarDeclKind::AwaitUsing) {
                    return false;
                }
                let BindingPattern::Ident(name) = pattern else {
                    return false;
                };
                let lexical = kind != VarDeclKind::Var;
                let previous = self.enter_visible(&for_binding_lexical_bindings(left));
                let result = if lexical {
                    // A lexical head binding is scoped to the loop: a
                    // reference outside it (later, or in a sibling scope)
                    // would leak the flat slot, and a binding still live
                    // needs a second slot the flat maps cannot express.
                    // A RETIRED binding's slot is reusable — its scope is
                    // closed, so the live ranges are disjoint.
                    // A reference earlier in the body read an env/global of
                    // this name: a flat slot here would capture it.
                    if self.env_references.contains(name) {
                        return false;
                    }
                    if !self.retired.contains(name)
                        && (self.slots.contains_key(name) || self.context_slots.contains_key(name))
                    {
                        return false;
                    }
                    if kind == VarDeclKind::Const {
                        self.consts.insert(*name);
                    }
                    if self.captured.contains(name) && !self.context_slots.contains_key(name) {
                        self.context_slots.insert(*name, self.context_names.len());
                        self.context_names.push(*name);
                        self.context_tdz.push(true);
                        self.context_const.push(kind == VarDeclKind::Const);
                        self.context_param.push(None);
                    } else if !self.captured.contains(name) && !self.slots.contains_key(name) {
                        let slot = self.next_slot;
                        self.tdz.push(true);
                        self.next_slot += 1;
                        self.slots.insert(*name, slot);
                    }
                    // The head is scoped to the loop: a reference outside
                    // the open loop would leak the flat slot.
                    self.for_head_lexicals.insert(*name, depth);
                    self.reclaim_slot(*name);
                    let mut head_names = HashSet::new();
                    head_names.insert(*name);
                    self.open_for_heads.push(head_names);
                    self.open_loop_body_depths.push(depth + 1);
                    let result = init.is_none_or(|init| self.expr(init, depth))
                        && self.expr(right, depth)
                        && self.stmt(body, depth + 1);
                    self.open_loop_body_depths.pop();
                    self.open_for_heads.pop();
                    result
                } else {
                    // A `var` head is function-scoped (hoisted): reuse the
                    // existing slot/context binding or allocate one.
                    if self.captured.contains(name) && !self.context_slots.contains_key(name) {
                        self.context_slots.insert(*name, self.context_names.len());
                        self.context_names.push(*name);
                        self.context_tdz.push(false);
                        self.context_const.push(false);
                        self.context_param.push(None);
                    } else if !self.captured.contains(name) && !self.slots.contains_key(name) {
                        let slot = self.next_slot;
                        self.tdz.push(false);
                        self.next_slot += 1;
                        self.slots.insert(*name, slot);
                    }
                    self.open_loop_body_depths.push(depth + 1);
                    let result = init.is_none_or(|init| self.expr(init, depth))
                        && self.expr(right, depth)
                        && self.stmt(body, depth + 1);
                    self.open_loop_body_depths.pop();
                    result
                };
                self.leave_visible(previous);
                result
            }
            StmtKind::Try {
                block,
                handler,
                finalizer,
            } => {
                // The try block is a block scope at depth + 1.
                self.open_scope(&block.stmts, Some((block.span.start, block.span.end)));
                let previous = self.enter_visible(&direct_block_bindings(&block.stmts));
                let try_ok = self.stmts(&block.stmts, depth + 1);
                self.leave_visible(previous);
                self.close_scope();
                // The catch binds its parameter in a scope of its own (the
                // parameter env sits between the block env and the body env).
                // A simple Ident parameter gets a flat slot, written by
                // `CatchBind` at catch entry — its per-entry freshness is
                // unobservable without closures, so a captured parameter
                // (whose closure must see the fresh binding) and a
                // destructuring parameter (the pattern bindings need the env
                // machinery) keep the body on the env path. The catch body is
                // scanned one depth deeper than the try block so a try-block
                // reference to the parameter bails (it is not in scope there).
                let catch_ok = match handler {
                    None => true,
                    Some(handler) => {
                        let mut unbound_param: Option<crux::AtomId> = None;
                        if let Some(param) = &handler.param {
                            let BindingPattern::Ident(name) = param else {
                                return false;
                            };
                            // A capture needs the env (its closure must see
                            // the fresh binding). A RETIRED non-TDZ slot is
                            // reusable: the scopes are disjoint, and the
                            // parameter is written directly (no TDZ-checked
                            // store), so a reused slot must not be a
                            // `let`/`const` one.
                            let reusable = self.retired.contains(name)
                                && self.slots.get(name).is_some_and(|&slot| !self.tdz[slot]);
                            if self.captured.contains(name) || self.context_slots.contains_key(name)
                            {
                                return false;
                            }
                            // An earlier env read of this name would be
                            // captured by a flat slot for the parameter.
                            if self.env_references.contains(name) {
                                return false;
                            }
                            if self.slots.contains_key(name) && !reusable {
                                // The parameter shadows a LIVE frame binding of
                                // the same name, which the flat map cannot hold
                                // twice. The parameter is left UNBOUND — the
                                // catch body never mentions it, or a reference
                                // bails below — so the shadowed binding keeps
                                // its slot and value (even a read of it after
                                // the catch stays correct).
                                unbound_param = Some(*name);
                                self.shadowed_catch_params.insert(*name);
                            } else if !reusable {
                                let slot = self.next_slot;
                                self.tdz.push(false);
                                self.next_slot += 1;
                                self.slots.insert(*name, slot);
                            }
                            self.reclaim_slot(*name);
                        }
                        self.open_scope(
                            &handler.body.stmts,
                            Some((handler.body.span.start, handler.body.span.end)),
                        );
                        if let Some(param) = &handler.param
                            && let BindingPattern::Ident(name) = param
                        {
                            if let Some(top) = self.block_names_stack.last_mut() {
                                // The parameter shadows a same-name block function
                                // declaration in the catch body (it is a lexical
                                // binding in the enclosing scope).
                                top.insert(*name);
                            }
                            if let Some(frame) = self.shadow_frames.last_mut() {
                                frame.bound.insert(*name);
                            }
                        }
                        if let Some(name) = unbound_param
                            && let Some(frame) = self.shadow_frames.last_mut()
                        {
                            // The elided parameter has no slot of its own: the
                            // scope shadows the name without ever binding it, so
                            // every reference to it bails (see
                            // `shadow_reference`).
                            frame.shadowing.insert(name);
                        }
                        let mut catch_names = direct_block_bindings(&handler.body.stmts);
                        if let Some(param) = &handler.param {
                            add_pattern_bindings(param, &mut catch_names);
                        }
                        let previous = self.enter_visible(&catch_names);
                        let body_ok = self.stmts(&handler.body.stmts, depth + 2);
                        self.leave_visible(previous);
                        self.close_scope();
                        if let Some(name) = unbound_param {
                            // The elided parameter never owned the slot, so the
                            // body's close must not retire the shadowed
                            // binding's slot out from under its own references.
                            self.reclaim_slot(name);
                        }
                        body_ok
                    }
                };
                let finalizer_ok = finalizer.as_ref().is_none_or(|f| {
                    self.open_scope(&f.stmts, Some((f.span.start, f.span.end)));
                    let previous = self.enter_visible(&direct_block_bindings(&f.stmts));
                    let ok = self.stmts(&f.stmts, depth + 1);
                    self.leave_visible(previous);
                    self.close_scope();
                    ok
                });
                try_ok && catch_ok && finalizer_ok
            }
            StmtKind::Switch {
                discriminant,
                cases,
                ..
            } => {
                // The discriminant and case tests evaluate BEFORE the switch
                // block's bindings initialize (the tests run first in the
                // compiled step stream), so they scan at the outer depth — a
                // test referencing a case-body lexical bails (it would read a
                // TDZ slot). The case consequents share ONE block scope (the
                // compiled `EnterBlock` holds all their declarations), so they
                // scan together at depth + 1 under a single block-names frame.
                if !self.expr(discriminant, depth) {
                    return false;
                }
                let tests_ok = cases
                    .iter()
                    .all(|case| case.test.as_ref().is_none_or(|t| self.expr(t, depth)));
                let mut shadowed = HashSet::new();
                for case in cases {
                    shadowed.extend(self.shadowed_by(&case.consequent));
                }
                self.block_names_stack.push(HashSet::new());
                let mut switch_names = HashSet::new();
                for case in cases {
                    switch_names.extend(direct_block_bindings(&case.consequent));
                }
                self.push_shadow_frame(
                    shadowed,
                    switch_names.clone(),
                    Some((stmt.span.start, stmt.span.end)),
                );
                if let Some(frame) = self.shadow_frames.last_mut() {
                    // A `switch` block's lexical declarations are visible in
                    // every case, but entering a case directly runs none of
                    // the earlier cases' declarations — so the bindings are in
                    // TDZ unless a previous case initialized them, and the
                    // block re-arms the marker at every entry (the case
                    // consequents do not run in source order, so the scan's
                    // pre-declaration-read mark cannot see this).
                    frame.needs_tdz_reset = !switch_names.is_empty();
                }
                let previous = self.enter_visible(&switch_names);
                let body_ok = cases.iter().all(|case| {
                    // An Annex B block function declaration DIRECTLY in a
                    // case consequent needs the block-scope copy machinery
                    // the compiler activates only for `StmtKind::Block` (the
                    // case bodies compile as bare statement lists) — bail to
                    // the env path. A function nested in a block inside the
                    // consequent is fine (the inner Block arm activates it).
                    !case
                        .consequent
                        .iter()
                        .any(|stmt| matches!(stmt.kind, StmtKind::FunctionDecl(_)))
                        && self.stmts(&case.consequent, depth + 1)
                });
                self.leave_visible(previous);
                self.close_scope();
                tests_ok && body_ok
            }
            StmtKind::UsingDecl { .. } | StmtKind::ClassDecl(_) | StmtKind::With { .. } => false,
        }
    }

    fn decls(&mut self, kind: &VarDeclKind, decls: &[VarDeclarator], depth: usize) -> bool {
        let lexical = *kind != VarDeclKind::Var;
        for decl in decls {
            if !self.declare_pattern(
                &decl.pattern,
                lexical,
                *kind == VarDeclKind::Const,
                depth,
                Some(decl.span),
            ) {
                return false;
            }
            // A shadowing declaration's scratch slot: the binding becomes
            // resolvable to references only once its initializer has been
            // scanned, so a reference in the initializer itself (the spec's
            // TDZ) or before the statement keeps the body on the env path.
            let pending_shadow = self.pending_shadow.take();
            if let Some(init) = &decl.init
                && !self.expr(init, depth)
            {
                return false;
            }
            if let Some((name, slot, is_const)) = pending_shadow
                && let Some(frame) = self.shadow_frames.last_mut()
            {
                frame.declared.insert(name, (slot, is_const));
            }
        }
        true
    }

    /// Allocate every name a destructuring declaration pattern binds (Cut
    /// 59): the frame/context slot layout and the lexical bookkeeping
    /// (`declared_depth`, consts, block/loop-body scoping) apply per name
    /// exactly as the `Ident`-pattern fast path does; defaults and computed
    /// keys scan as expressions. The certified path compiles the pattern to
    /// the primitive `Destructure*` steps with slot binds, so any pattern
    /// shape (nested patterns, defaults, rest) certifies. `span` is the
    /// declarator's, and is only used to recognise a simple `Ident` pattern
    /// whose value the compiler must route to a scratch slot (see
    /// `declare_pattern_name`); a pattern binding passes `None`.
    fn declare_pattern(
        &mut self,
        pattern: &BindingPattern,
        lexical: bool,
        is_const: bool,
        depth: usize,
        span: Option<crux::Span>,
    ) -> bool {
        match pattern {
            BindingPattern::Ident(name) => {
                self.declare_pattern_name(*name, lexical, is_const, depth, span)
            }
            BindingPattern::Array(elements) => elements.iter().all(|element| match element {
                ArrayBindingElement::Hole => true,
                ArrayBindingElement::Element(element) | ArrayBindingElement::Rest(element) => {
                    self.declare_pattern_element(element, lexical, is_const, depth)
                }
            }),
            BindingPattern::Object(props) => props.iter().all(|prop| match prop {
                syntax::ast::ObjectBindingProperty::Property { key, element, .. } => {
                    let key_ok = match key {
                        PropertyName::Computed(expr) => self.expr(expr, depth),
                        _ => true,
                    };
                    key_ok && self.declare_pattern_element(element, lexical, is_const, depth)
                }
                syntax::ast::ObjectBindingProperty::Rest(element) => {
                    self.declare_pattern_element(element, lexical, is_const, depth)
                }
            }),
        }
    }

    fn declare_pattern_element(
        &mut self,
        element: &BindingElement,
        lexical: bool,
        is_const: bool,
        depth: usize,
    ) -> bool {
        self.declare_pattern(&element.pattern, lexical, is_const, depth, None)
            && element
                .init
                .as_ref()
                .is_none_or(|init| self.expr(init, depth))
    }

    fn declare_pattern_name(
        &mut self,
        name: crux::AtomId,
        lexical: bool,
        is_const: bool,
        depth: usize,
        span: Option<crux::Span>,
    ) -> bool {
        if lexical {
            // A lexical binding must be unique *while live* (the flat slot
            // maps cannot tell two scopes apart) and referenced only
            // within its scope; the per-iteration freshness of a `for`-head
            // binding is unobservable without closures, which the scan
            // rejects. A RETIRED binding's slot is exempt: its scope is
            // closed, so the live ranges are disjoint and one slot serves
            // both — which is what the map needs (one slot per name).
            let reusable = self.retired.contains(&name)
                && !self.captured.contains(&name)
                && !self.context_slots.contains_key(&name);
            let shadowing = !reusable
                && (self.slots.contains_key(&name)
                    || self.context_slots.contains_key(&name)
                    || self.env_references.contains(&name));
            if shadowing {
                // The declaration shadows a LIVE binding of the same name,
                // which the flat map cannot hold twice. It is left out of the
                // map and its value goes to a scratch frame slot
                // (`shadow_slots`), so the shadowed binding keeps its own. The
                // scope frame marks the name as resolvable to references once
                // this declarator has been scanned (`decls`); nothing before
                // that resolves to the scratch slot.
                let Some(span) = span.filter(|_| {
                    self.shadow_frames
                        .last()
                        .is_some_and(|frame| frame.shadowing.contains(&name))
                        && !self.captured.contains(&name)
                }) else {
                    return false;
                };
                let slot = self.next_slot;
                self.tdz.push(true);
                self.next_slot += 1;
                self.shadow_slots.insert((span.start, span.end), slot);
                self.pending_shadow = Some((name, slot, is_const));
                return true;
            }
            if is_const {
                self.consts.insert(name);
            }
            // Cut 6 first slice: a same-block lexical makes a later
            // block function declaration dead (the block env already
            // binds the name).
            if let Some(top) = self.block_names_stack.last_mut() {
                top.insert(name);
            }
            // A binding declared inside an open loop body is fresh per
            // iteration (the body block re-creates each iteration): a
            // closure capturing it must stay on the env path — the
            // certified per-iteration machinery covers only the
            // loop-head names. A plain `for` head is one of those names.
            if !self.scanning_for_head
                && self
                    .open_loop_body_depths
                    .iter()
                    .any(|&body_depth| depth >= body_depth)
            {
                self.loop_body_lexicals.insert(name);
            }
            self.reclaim_slot(name);
        }
        // A lexical binding that claims a fresh slot/context binding for a
        // name an earlier reference read through the environment would make
        // that reference resolve to this (not yet in scope) binding in the
        // compiled body: the flat maps are function-wide. Stay on the env
        // path. (`var` is hoisted, so its forward references are the same
        // binding and need no guard.)
        if lexical && self.env_references.contains(&name) {
            return false;
        }
        // A captured binding lives in the capture context; a `var`
        // redeclaration reuses its existing slot/context binding.
        if self.captured.contains(&name) && !self.context_slots.contains_key(&name) {
            self.context_slots.insert(name, self.context_names.len());
            self.context_names.push(name);
            self.context_tdz.push(lexical);
            self.context_const.push(is_const);
            self.context_param.push(None);
        } else if !self.captured.contains(&name) && !self.slots.contains_key(&name) {
            let slot = self.next_slot;
            self.tdz.push(lexical);
            self.next_slot += 1;
            self.slots.insert(name, slot);
        }
        true
    }

    /// Whether a destructuring ASSIGNMENT target (`[a, b] = v`, `({x} = o)`)
    /// certifies (Cut 59): every element target is an identifier (a
    /// slot/context/global store) or a nested pattern; member targets need
    /// the reference machinery and reject the body. Defaults and computed
    /// keys scan as expressions.
    fn destructure_assign_target(&mut self, target: &Expr, depth: usize) -> bool {
        match &target.kind {
            ExprKind::Array(array) => array.elements.iter().all(|element| match element {
                ArrayElement::Hole => true,
                ArrayElement::Expr(expr) | ArrayElement::Spread(expr) => {
                    self.destructure_assign_element(expr, depth)
                }
            }),
            ExprKind::Object(object) => object.props.iter().all(|prop| match prop {
                ObjectProperty::Init { key, value, .. } => {
                    let key_ok = match key {
                        PropertyName::Computed(expr) => self.expr(expr, depth),
                        _ => true,
                    };
                    key_ok && self.destructure_assign_element(value, depth)
                }
                ObjectProperty::Spread(value) => self.destructure_assign_element(value, depth),
                _ => false,
            }),
            ExprKind::Paren(inner) => self.destructure_assign_target(inner, depth),
            _ => false,
        }
    }

    fn destructure_assign_element(&mut self, expr: &Expr, depth: usize) -> bool {
        match &expr.kind {
            ExprKind::Assign {
                op: AssignOp::Assign,
                target,
                value,
                ..
            } => self.destructure_assign_leaf(target, depth) && self.expr(value, depth),
            _ => self.destructure_assign_leaf(expr, depth),
        }
    }

    fn destructure_assign_leaf(&mut self, expr: &Expr, depth: usize) -> bool {
        match &expr.kind {
            ExprKind::Ident(name) => {
                // A `const` binding cannot be reassigned (the frame slot
                // has no const enforcement).
                !self.name_is_const(*name) && self.expr(expr, depth)
            }
            ExprKind::Array(_) | ExprKind::Object(_) => self.destructure_assign_target(expr, depth),
            ExprKind::Paren(inner) => self.destructure_assign_leaf(inner, depth),
            // A member target needs the reference machinery.
            _ => false,
        }
    }

    fn expr(&mut self, expr: &Expr, depth: usize) -> bool {
        match &expr.kind {
            ExprKind::Literal(_) => true,
            // Array/object literals are side-effect-free, but their contents
            // are scanned: a method/getter/setter (a closure) or a closure
            // element could capture a certified slot, and a computed key is
            // an expression.
            ExprKind::Array(array) => array.elements.iter().all(|element| match element {
                ArrayElement::Hole => true,
                ArrayElement::Expr(expr) | ArrayElement::Spread(expr) => self.expr(expr, depth),
            }),
            ExprKind::Object(object) => object.props.iter().all(|prop| match prop {
                // A method/getter/setter is a closure, like a function value
                // in an `Init`: it can capture a body binding (recorded via
                // `closure_allows`) and its computed key is an expression.
                // `closure_allows` still rejects `super`/`eval`/`with` inside
                // it, so a home-object method keeps the body on the env path.
                ObjectProperty::Method { key, function } => {
                    self.property_name(key, depth)
                        && closure_allows(
                            &function.params,
                            &function.body.stmts,
                            &self.visible,
                            &mut self.captured,
                        )
                }
                ObjectProperty::Get { key, body, .. } => {
                    self.property_name(key, depth)
                        && closure_allows(&[], &body.stmts, &self.visible, &mut self.captured)
                }
                ObjectProperty::Set { key, body, .. } => {
                    self.property_name(key, depth)
                        && closure_allows(&[], &body.stmts, &self.visible, &mut self.captured)
                }
                ObjectProperty::Init { key, value, .. } => {
                    self.property_name(key, depth) && self.expr(value, depth)
                }
                ObjectProperty::Spread(expr) => self.expr(expr, depth),
            }),
            // `arguments` is the special unmapped/mapped binding the fast
            // path doesn't create — a reference must fall back to the
            // environment machinery. A lexical reference must sit inside
            // its declaring scope (equal or deeper block depth).
            ExprKind::Ident(name) => {
                // A name an open scope shadows resolves to the scope's own
                // scratch slot once the declaration has been scanned; before
                // that (or when the scope shadows the name without binding it,
                // as a catch parameter that shadows a live binding does) the
                // flat map would resolve it to the shadowed binding's slot —
                // reading that value where the spec reads the shadowing one (or
                // throws on its TDZ) — so the body bails.
                if self.shadow_reference(*name) == Some(false) {
                    return false;
                }
                let text = crux::lookup(*name);
                if text == JsString::from_utf8("arguments") {
                    // Cut 3 continuation (unmapped slice): a strict
                    // non-arrow body's own `arguments` reads get an
                    // `arguments` slot the certified call fills; a sloppy
                    // body needs the mapped object (deferred) and an arrow's
                    // `arguments` is lexical.
                    if !self.allow_arguments {
                        return false;
                    }
                    self.observes_arguments = true;
                    return true;
                }
                // A for-head lexical is scoped to its loop: a reference
                // outside the open loop (after the statement, or in a
                // sibling scope) would leak the flat slot — bail to the env
                // path.
                if self.for_head_lexicals.contains_key(name)
                    && !self.open_for_heads.iter().any(|set| set.contains(name))
                {
                    return false;
                }
                // A retired binding (its scope closed) must not be reached
                // from outside its scope: the flat slot map is final, so the
                // codegen would resolve this reference to that slot — the
                // binding is gone, or a later binding reused the slot. Reach
                // is an enclosing open scope (`block_names_stack`), or an
                // Annex B block function's live function-scoped binding (its
                // own slot, B.3.3.3). A name that is not a body binding at
                // all falls through as the env/global read it is.
                let block_scoped_only = self
                    .annex_b
                    .iter()
                    .all(|entry| entry.name != *name || entry.var_slot.is_none());
                if !self.retired.contains(name)
                    || !block_scoped_only
                    || self.block_names_stack.iter().any(|set| set.contains(name))
                {
                    // A reference with no live slot/context binding of this
                    // name is either the open scope's own TDZ read (a scope
                    // binds the name but has not scanned its declaration yet)
                    // or an env/global read. A TDZ read marks the declaring
                    // scope: the compiled block re-arms the marker at entry
                    // (`tdz_reset_scopes`), so a re-entered block throws
                    // again instead of reading the previous execution's
                    // value. An env/global read is recorded so a lexical
                    // declaration scanned later cannot claim the flat map's
                    // slot for a binding that is not in scope here.
                    if !self.slots.contains_key(name) && !self.context_slots.contains_key(name) {
                        if let Some(frame) = self
                            .shadow_frames
                            .iter_mut()
                            .rev()
                            .find(|frame| frame.bound.contains(name))
                        {
                            frame.needs_tdz_reset = true;
                        } else {
                            self.env_references.insert(*name);
                        }
                    }
                    return true;
                }
                false
            }
            ExprKind::Paren(inner) => self.expr(inner, depth),
            ExprKind::Unary { operand, .. } => self.expr(operand, depth),
            ExprKind::Update { target, .. } => {
                // The frame has no const enforcement: a `const` target must
                // bail.
                !matches!(target.kind, ExprKind::Ident(name) if self.name_is_const(name))
                    && self.expr(target, depth)
            }
            ExprKind::Binary { left, right, .. } => {
                self.expr(left, depth) && self.expr(right, depth)
            }
            ExprKind::Logical { left, right, .. } => {
                self.expr(left, depth) && self.expr(right, depth)
            }
            ExprKind::Conditional {
                test,
                consequent,
                alternate,
            } => {
                self.expr(test, depth)
                    && self.expr(consequent, depth)
                    && self.expr(alternate, depth)
            }
            ExprKind::Assign { target, value, .. } => {
                if matches!(target.kind, ExprKind::Object(_) | ExprKind::Array(_)) {
                    // Destructuring assignment (Cut 59): every element
                    // target is an identifier (slot/context/global store) or
                    // a nested pattern — member targets need the reference
                    // machinery. Defaults and computed keys scan below.
                    return self.destructure_assign_target(target, depth);
                }
                // A `const` binding cannot be reassigned (the frame slot
                // has no const enforcement).
                !matches!(target.kind, ExprKind::Ident(name) if self.name_is_const(name))
                    && self.expr(target, depth)
                    && self.expr(value, depth)
            }
            ExprKind::Member(member) => {
                if matches!(member.property, MemberProperty::Private(_)) {
                    return false;
                }
                // A `.arguments` member read is the web-legacy
                // `Function.prototype.arguments` accessor, which hands out
                // this body's live arguments object — the object must exist
                // even though the identifier `arguments` never appears. The
                // extra slot only costs a body that mentions the name.
                if self.allow_arguments
                    && matches!(
                        &member.property,
                        MemberProperty::Name(name) if *name == crux::intern_utf8("arguments")
                    )
                {
                    self.observes_arguments = true;
                }
                let object_ok = self.expr(&member.object, depth);
                let key_ok = match &member.property {
                    MemberProperty::Computed(key) => self.expr(key, depth),
                    _ => true,
                };
                object_ok && key_ok
            }
            ExprKind::Call(call) => {
                if callee_is_eval(&call.callee) {
                    return false;
                }
                let callee_ok = self.expr(&call.callee, depth);
                let args_ok = call.args.iter().all(|arg| match arg {
                    Argument::Expr(expr) => self.expr(expr, depth),
                    Argument::Spread(expr) => self.expr(expr, depth),
                });
                callee_ok && args_ok
            }
            ExprKind::New(new) => {
                let callee_ok = self.expr(&new.callee, depth);
                let args_ok = new.args.iter().all(|arg| match arg {
                    Argument::Expr(expr) => self.expr(expr, depth),
                    Argument::Spread(expr) => self.expr(expr, depth),
                });
                callee_ok && args_ok
            }
            ExprKind::Template(template) => template.exprs.iter().all(|e| self.expr(e, depth)),
            ExprKind::Sequence(exprs) => exprs.iter().all(|e| self.expr(e, depth)),

            ExprKind::This => {
                // Cut 3 continuation (this slots): a non-arrow body's own
                // `this` reads get a `this` slot the certified call fills
                // with the OrdinaryCallBindThis result; an arrow's `this` is
                // lexical — tasklist 2.3 certifies it when the enclosing
                // certified body captured it (the marker is in the outer
                // chain; the compile resolves it to a context read).
                if !self.allow_this {
                    return self.this_from_chain;
                }
                self.observes_this = true;
                true
            }
            ExprKind::Super => {
                // Cut 61: a method/accessor body's `super` — the base is the
                // home object's prototype, the receiver the certified this
                // slot. A closure (arrow) containing `super` bails the
                // enclosing body via `closure_expr_allows` (its `super` is
                // lexical); a class constructor's `super()` stays env-path.
                if !self.allow_super {
                    return false;
                }
                self.observes_super = true;
                true
            }
            ExprKind::MetaProperty { meta, property } => {
                // Cut 62: `new.target` certifies in non-arrow bodies — the
                // certified `NewTarget` step reads the per-run
                // `current_new_target` (the frame-slot model has no
                // FunctionEnv). An arrow's `new.target` is lexical (the
                // enclosing function's — like `this`), so it bails here;
                // `import.meta` (modules — never certified anyway) stays on
                // the env path.
                self.allow_this
                    && crux::lookup(*meta) == JsString::from_utf8("new")
                    && crux::lookup(*property) == JsString::from_utf8("target")
            }
            ExprKind::Class(_) | ExprKind::PrivateIn { .. } | ExprKind::ImportCall { .. } => false,
            ExprKind::TaggedTemplate { tag, quasi } => {
                // Cut 78: a tagged template certifies — the tag and the
                // substitution expressions scan like any other expression,
                // and the compiled `TaggedTemplate` step runs the tag via
                // the general call machinery (an FFI helper), exactly like a
                // vector-form call. A TAIL-position tagged template still
                // bails at JIT emit (`TailTaggedTemplate` is un-lowered),
                // keeping the body interpreted — safe, just not compiled.
                self.expr(tag, depth) && quasi.exprs.iter().all(|expr| self.expr(expr, depth))
            }
            // A generator/async body's suspension points (Cut 58): the
            // argument scans like any other expression. A `yield*`
            // delegation (`delegate: true`) stays on the env path — its
            // `YieldStar*` machinery steps are not JIT-lowered.
            ExprKind::Yield {
                delegate: false,
                argument,
                ..
            } => argument.as_ref().is_none_or(|arg| self.expr(arg, depth)),
            ExprKind::Yield { delegate: true, .. } => false,
            ExprKind::Await(argument) => self.expr(argument, depth),
            ExprKind::Function(function) => {
                // Cut 3 continuation (closure capture): a closure created by
                // a certified body — its references to body bindings are
                // captures (the body context-allocates them); a construct
                // that observes the body's absent `this`/`arguments`/
                // `new.target`/`super` (arrows inherit them lexically; a
                // direct `eval`/`with` can see the body's names) bails the
                // body. Its own body compiles separately.
                closure_allows(
                    &function.params,
                    &function.body.stmts,
                    &self.visible,
                    &mut self.captured,
                )
            }
            ExprKind::Arrow { params, body, .. } => {
                closure_arrow_allows(params, body, &self.visible, &mut self.captured, false)
            }
        }
    }

    fn property_name(&mut self, name: &PropertyName, depth: usize) -> bool {
        match name {
            PropertyName::Ident(_) | PropertyName::Str(_) | PropertyName::Number(_) => true,
            PropertyName::Computed(expr) => self.expr(expr, depth),
        }
    }
}

// ---- Script-level bindings (fast scripts) ----
//
// Certify a top-level *script* for direct global-object access: every
// declared `var`/function name becomes a `LoadGlobal`/`StoreGlobal`
// binding, skipping the env-chain resolve walk that top-level reads pay
// today (the bench loops and host tools are top-level scripts). Script
// instantiation already created the global properties, so a fast read is
// guaranteed to resolve; undeclared names stay on the env path (the
// ReferenceError / host-global cases). Modules and eval bodies never take
// this path — modules bind into the module environment, and eval bodies
// can see (and shadow) the caller's lexical environment.

/// The declared var names of a certified script, laid out as frame slots
/// (Cut 16): the script runs with its vars in the borrow-free frame, and
/// the prologue/epilogue sync them to the global object. The per-access
/// cost drops from the global fast path (direct-mapped probe + `Rc` clone
/// of the global handle + `RefCell` borrow + key compare) to a plain frame
/// read/write — V8's model for non-escaping script vars (context slots).
struct ScriptSlots {
    scope: ScopeInfo,
    /// Slot order → declared name (the prologue/epilogue sync steps).
    names: Vec<crux::AtomId>,
    /// The vars the script assigns (initializer, `=`/compound, `++`/`--`,
    /// for-of head): only these need the epilogue write-back — a declared
    /// read-only global like `Infinity` must not be written just because it
    /// was declared.
    assigned: HashSet<crux::AtomId>,
    /// The global-blind top-level functions and the vars holding a certified
    /// value: a call through one is not a sync point (the compiler flushes the
    /// slotified globals around every other call).
    certified: HashSet<crux::AtomId>,
    var_certs: HashMap<crux::AtomId, bool>,
}

/// Analyze a top-level script for the certified binding paths: the
/// The vars the script assigns (initializers, `=`/compound assignments,
/// `++`/`--`, for-of heads) — the epilogue write-back set (Cut 16).
/// Collected as a prepass: the certified-function analysis needs it to
/// reject assignments to certified names, and the slot scan needs it
/// read-only. Mirrors the assignments the slot scan records; a destructuring
/// pattern keeps the script off the frame path either way, so only Ident
/// targets are collected.
fn collect_script_assigned(stmts: &[Stmt], assigned: &mut HashSet<crux::AtomId>) {
    for stmt in stmts {
        collect_assigned_stmt(stmt, assigned);
    }
}

fn collect_assigned_stmt(stmt: &Stmt, assigned: &mut HashSet<crux::AtomId>) {
    match &stmt.kind {
        StmtKind::Block(block) => collect_script_assigned(&block.stmts, assigned),
        StmtKind::Expr(expr) => collect_assigned_expr(expr, assigned),
        StmtKind::VarDecl { decls, .. } => {
            for decl in decls {
                if let BindingPattern::Ident(name) = &decl.pattern
                    && decl.init.is_some()
                {
                    assigned.insert(*name);
                }
                if let Some(init) = &decl.init {
                    collect_assigned_expr(init, assigned);
                }
            }
        }
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            collect_assigned_expr(test, assigned);
            collect_assigned_stmt(consequent, assigned);
            if let Some(alternate) = alternate {
                collect_assigned_stmt(alternate, assigned);
            }
        }
        StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
            collect_assigned_expr(test, assigned);
            collect_assigned_stmt(body, assigned);
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            match init {
                Some(ForInit::Expr(expr)) => collect_assigned_expr(expr, assigned),
                Some(ForInit::VarDecl { decls, .. }) => {
                    for decl in decls {
                        if let BindingPattern::Ident(name) = &decl.pattern
                            && decl.init.is_some()
                        {
                            assigned.insert(*name);
                        }
                        if let Some(init) = &decl.init {
                            collect_assigned_expr(init, assigned);
                        }
                    }
                }
                None => {}
            }
            if let Some(test) = test {
                collect_assigned_expr(test, assigned);
            }
            if let Some(update) = update {
                collect_assigned_expr(update, assigned);
            }
            collect_assigned_stmt(body, assigned);
        }
        StmtKind::Return(expr) => {
            if let Some(expr) = expr {
                collect_assigned_expr(expr, assigned);
            }
        }
        StmtKind::Throw(expr) => collect_assigned_expr(expr, assigned),
        StmtKind::Labeled { body, .. } => collect_assigned_stmt(body, assigned),
        StmtKind::ForOf {
            left, right, body, ..
        }
        | StmtKind::ForIn { left, right, body } => {
            // The head target itself is written each iteration, and an
            // expression target (`for (f in obj)`) writes that name.
            match left {
                ForBinding::Expr(expr) => {
                    record_assign_target(expr, assigned);
                    collect_assigned_expr(expr, assigned);
                }
                ForBinding::VarDecl { pattern, init, .. } => {
                    if let BindingPattern::Ident(name) = pattern {
                        assigned.insert(*name);
                    }
                    if let Some(init) = init {
                        collect_assigned_expr(init, assigned);
                    }
                }
            }
            collect_assigned_expr(right, assigned);
            collect_assigned_stmt(body, assigned);
        }
        StmtKind::Switch {
            discriminant,
            cases,
        } => {
            collect_assigned_expr(discriminant, assigned);
            for case in cases {
                if let Some(test) = &case.test {
                    collect_assigned_expr(test, assigned);
                }
                collect_assigned_stmts(&case.consequent, assigned);
            }
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            collect_assigned_stmts(&block.stmts, assigned);
            if let Some(handler) = handler {
                collect_assigned_stmts(&handler.body.stmts, assigned);
            }
            if let Some(finalizer) = finalizer {
                collect_assigned_stmts(&finalizer.stmts, assigned);
            }
        }
        // A class declaration initializes its binding; `with` hosts arbitrary
        // scopes, so its body is walked conservatively (an over-approximation,
        // which only ever refuses a site).
        StmtKind::ClassDecl(class) => {
            if let Some(name) = class.name {
                assigned.insert(name);
            }
        }
        StmtKind::With { body, .. } => collect_assigned_stmt(body, assigned),
        StmtKind::UsingDecl { decls, .. } => {
            for decl in decls {
                if let BindingPattern::Ident(name) = &decl.pattern {
                    assigned.insert(*name);
                }
                if let Some(init) = &decl.init {
                    collect_assigned_expr(init, assigned);
                }
            }
        }
        StmtKind::Empty | StmtKind::Debugger | StmtKind::Break(_) | StmtKind::Continue(_) => {}
        // A function body can assign a declared name (an uncertified
        // function's write lands on the global object) — the prepass must
        // walk it so the fused-call never-assigned check sees the write.
        StmtKind::FunctionDecl(function) => collect_assigned_stmts(&function.body.stmts, assigned),
    }
}

fn collect_assigned_stmts(stmts: &[Stmt], assigned: &mut HashSet<crux::AtomId>) {
    for stmt in stmts {
        collect_assigned_stmt(stmt, assigned);
    }
}

fn collect_assigned_expr(expr: &Expr, assigned: &mut HashSet<crux::AtomId>) {
    match &expr.kind {
        ExprKind::Paren(inner) => collect_assigned_expr(inner, assigned),
        ExprKind::Unary { operand, .. } => collect_assigned_expr(operand, assigned),
        ExprKind::Update { target, .. } => {
            record_assign_target(target, assigned);
            collect_assigned_expr(target, assigned);
        }
        ExprKind::Binary { left, right, .. } | ExprKind::Logical { left, right, .. } => {
            collect_assigned_expr(left, assigned);
            collect_assigned_expr(right, assigned);
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            collect_assigned_expr(test, assigned);
            collect_assigned_expr(consequent, assigned);
            collect_assigned_expr(alternate, assigned);
        }
        ExprKind::Assign { target, value, .. } => {
            record_assign_target(target, assigned);
            collect_assigned_expr(target, assigned);
            collect_assigned_expr(value, assigned);
        }
        ExprKind::Member(member) => {
            collect_assigned_expr(&member.object, assigned);
            if let MemberProperty::Computed(key) = &member.property {
                collect_assigned_expr(key, assigned);
            }
        }
        ExprKind::Array(array) => {
            for element in &array.elements {
                match element {
                    ArrayElement::Hole => {}
                    ArrayElement::Expr(e) | ArrayElement::Spread(e) => {
                        collect_assigned_expr(e, assigned)
                    }
                }
            }
        }
        ExprKind::Object(object) => {
            for prop in &object.props {
                match prop {
                    ObjectProperty::Method { key, function } => {
                        if let PropertyName::Computed(key_expr) = key {
                            collect_assigned_expr(key_expr, assigned);
                        }
                        collect_assigned_stmts(&function.body.stmts, assigned);
                    }
                    ObjectProperty::Get { key, body, .. } => {
                        if let PropertyName::Computed(key_expr) = key {
                            collect_assigned_expr(key_expr, assigned);
                        }
                        collect_assigned_stmts(&body.stmts, assigned);
                    }
                    ObjectProperty::Set { key, body, .. } => {
                        if let PropertyName::Computed(key_expr) = key {
                            collect_assigned_expr(key_expr, assigned);
                        }
                        collect_assigned_stmts(&body.stmts, assigned);
                    }
                    ObjectProperty::Init { key, value, .. } => {
                        if let PropertyName::Computed(key_expr) = key {
                            collect_assigned_expr(key_expr, assigned);
                        }
                        collect_assigned_expr(value, assigned);
                    }
                    ObjectProperty::Spread(e) => collect_assigned_expr(e, assigned),
                }
            }
        }
        ExprKind::Template(template) => {
            for e in &template.exprs {
                collect_assigned_expr(e, assigned);
            }
        }
        ExprKind::Sequence(exprs) => {
            for e in exprs {
                collect_assigned_expr(e, assigned);
            }
        }
        ExprKind::Call(call) => {
            collect_assigned_expr(&call.callee, assigned);
            for arg in &call.args {
                match arg {
                    Argument::Expr(e) | Argument::Spread(e) => collect_assigned_expr(e, assigned),
                }
            }
        }
        ExprKind::New(new) => {
            collect_assigned_expr(&new.callee, assigned);
            for arg in &new.args {
                match arg {
                    Argument::Expr(e) | Argument::Spread(e) => collect_assigned_expr(e, assigned),
                }
            }
        }
        // A function/arrow body can assign a declared name (an uncertified
        // closure's write lands on the global object) — walk it for the
        // fused-call never-assigned check.
        ExprKind::Function(function) => collect_assigned_stmts(&function.body.stmts, assigned),
        ExprKind::Arrow { body, .. } => match body {
            syntax::ast::ArrowBody::Expr(expr) => collect_assigned_expr(expr, assigned),
            syntax::ast::ArrowBody::Block(block) => collect_assigned_stmts(&block.stmts, assigned),
        },
        ExprKind::Ident(_)
        | ExprKind::Literal(_)
        | ExprKind::This
        | ExprKind::Super
        | ExprKind::Class(_)
        | ExprKind::TaggedTemplate { .. }
        | ExprKind::PrivateIn { .. }
        | ExprKind::Yield { .. }
        | ExprKind::Await(_)
        | ExprKind::MetaProperty { .. }
        | ExprKind::ImportCall { .. } => {}
    }
}

// ---- Gap-close M6 slice 2: the hoisted-loop purity walkers ----
//
// A loop whose `RECV.length` test limit is hoisted needs its body + update
// to be "length-pure": nothing may run user code (a call, a getter/setter
// via a member access — anything that could detach/resize/redefine the
// view) and the only member access allowed is a `RECV.length` READ or a
// `RECV[expr] = v` STORE (element writes and own-prop defines cannot change
// the accessor-served length; other receivers could alias RECV through a
// global, so they are excluded entirely).

/// LICM: a member-read hoist plan — the reads to hoist (with whether the value
/// must also exclude BigInt/Symbol, because it feeds a hoisted invariant RHS),
/// the VALUE-operand slots the guard checks, and the invariant RHS expressions
/// to precompute into hidden slots.
struct MemberHoistPlan<'a> {
    reads: Vec<(usize, crux::AtomId, bool)>,
    prim_slots: Vec<usize>,
    exprs: Vec<&'a Expr>,
    /// Invariant global reads to hoist: `(name, env)` — `env` marks a
    /// `BindingLoc::Env` name (a dynamic resolve, gated on
    /// `globals_unshadowed`).
    globals: Vec<(crux::AtomId, bool)>,
}

/// LICM slice: the invariant member reads a loop body exposes and the
/// identifiers it reads as VALUES. The guard checks those slots hold
/// non-object primitives, so no operand coercion can re-enter user code and
/// mutate a hoisted receiver, and the read values are own data properties.
#[derive(Default)]
struct MemberHoistScan<'a> {
    reads: Vec<(crux::AtomId, crux::AtomId)>,
    value_names: HashSet<crux::AtomId>,
    /// The RHS of every assignment seen, as invariant-RHS hoist candidates.
    assign_values: Vec<&'a Expr>,
}

/// LICM: whether `expr` is invariant across the loop — built only from literals
/// (never BigInt/RegExp) and the already-hoisted data reads, with no
/// value-operand identifier. Collects the reads it uses and whether it applies
/// any operator (a bare read needs no expression hoist).
fn expr_invariant_rhs(
    expr: &Expr,
    receivers: &HashSet<crux::AtomId>,
    hoisted: &HashSet<(crux::AtomId, crux::AtomId)>,
    used: &mut Vec<(crux::AtomId, crux::AtomId)>,
    has_op: &mut bool,
) -> bool {
    match &expr.kind {
        ExprKind::Literal(lit) => !matches!(
            lit,
            syntax::ast::Literal::RegExp { .. } | syntax::ast::Literal::BigInt(_)
        ),
        ExprKind::Paren(inner) => expr_invariant_rhs(inner, receivers, hoisted, used, has_op),
        ExprKind::Unary { op, operand } => {
            if matches!(op, UnaryOp::Delete) {
                return false;
            }
            *has_op = true;
            expr_invariant_rhs(operand, receivers, hoisted, used, has_op)
        }
        ExprKind::Binary { op, left, right } => {
            if matches!(op, BinaryOp::In | BinaryOp::Instanceof) {
                return false;
            }
            *has_op = true;
            expr_invariant_rhs(left, receivers, hoisted, used, has_op)
                && expr_invariant_rhs(right, receivers, hoisted, used, has_op)
        }
        ExprKind::Logical { left, right, .. } => {
            *has_op = true;
            expr_invariant_rhs(left, receivers, hoisted, used, has_op)
                && expr_invariant_rhs(right, receivers, hoisted, used, has_op)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            *has_op = true;
            expr_invariant_rhs(test, receivers, hoisted, used, has_op)
                && expr_invariant_rhs(consequent, receivers, hoisted, used, has_op)
                && expr_invariant_rhs(alternate, receivers, hoisted, used, has_op)
        }
        ExprKind::Sequence(exprs) => {
            *has_op = true;
            exprs
                .iter()
                .all(|e| expr_invariant_rhs(e, receivers, hoisted, used, has_op))
        }
        ExprKind::Member(MemberExpr {
            object,
            property: MemberProperty::Name(prop),
            optional: false,
            ..
        }) => {
            let mut receiver = object;
            while let ExprKind::Paren(inner) = &receiver.kind {
                receiver = inner;
            }
            let ExprKind::Ident(name) = &receiver.kind else {
                return false;
            };
            if receivers.contains(name) && hoisted.contains(&(*name, *prop)) {
                used.push((*name, *prop));
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Whether `stmt` declares a lexical (`let`/`const`) binding anywhere in its
/// statement subtree. Only the statement kinds the purity scan admits need
/// walking.
fn stmt_contains_lexical_decl(stmt: &Stmt) -> bool {
    match &stmt.kind {
        StmtKind::VarDecl { kind, .. } => *kind != VarDeclKind::Var,
        StmtKind::Block(block) => block.stmts.iter().any(stmt_contains_lexical_decl),
        StmtKind::If {
            consequent,
            alternate,
            ..
        } => {
            stmt_contains_lexical_decl(consequent)
                || alternate
                    .as_ref()
                    .is_some_and(|a| stmt_contains_lexical_decl(a))
        }
        StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } => {
            stmt_contains_lexical_decl(body)
        }
        StmtKind::For { init, body, .. } => {
            let head_lexical = matches!(
                init,
                Some(ForInit::VarDecl { kind, .. }) if *kind != VarDeclKind::Var
            );
            head_lexical || stmt_contains_lexical_decl(body)
        }
        _ => false,
    }
}

/// Whether `expr` is safe to run per iteration across the hoisted loop's two
/// copies without user code (see `MemberHoistScan`). Records every value
/// identifier and every identifier-receiver named member read.
fn expr_member_hoist_scan<'a>(expr: &'a Expr, scan: &mut MemberHoistScan<'a>) -> bool {
    match &expr.kind {
        ExprKind::Literal(lit) => !matches!(lit, syntax::ast::Literal::RegExp { .. }),
        ExprKind::Ident(name) => {
            scan.value_names.insert(*name);
            true
        }
        ExprKind::Paren(inner) => expr_member_hoist_scan(inner, scan),
        ExprKind::Unary { op, operand } => {
            !matches!(op, UnaryOp::Delete) && expr_member_hoist_scan(operand, scan)
        }
        ExprKind::Update { target, .. } => {
            // A bare `++`/`--` on a binding; a member update is a write.
            if let ExprKind::Ident(name) = &target.kind {
                scan.value_names.insert(*name);
                true
            } else {
                false
            }
        }
        ExprKind::Binary { op, left, right } => {
            !matches!(op, BinaryOp::In | BinaryOp::Instanceof)
                && expr_member_hoist_scan(left, scan)
                && expr_member_hoist_scan(right, scan)
        }
        ExprKind::Logical { left, right, .. } => {
            expr_member_hoist_scan(left, scan) && expr_member_hoist_scan(right, scan)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            expr_member_hoist_scan(test, scan)
                && expr_member_hoist_scan(consequent, scan)
                && expr_member_hoist_scan(alternate, scan)
        }
        ExprKind::Sequence(exprs) => exprs.iter().all(|e| expr_member_hoist_scan(e, scan)),
        ExprKind::Assign { target, value, .. } => {
            // Only a plain binding target; a member/element write could alias
            // a hoisted receiver or run a setter.
            if let ExprKind::Ident(name) = &target.kind {
                scan.value_names.insert(*name);
                scan.assign_values.push(value);
                expr_member_hoist_scan(value, scan)
            } else {
                false
            }
        }
        ExprKind::Member(MemberExpr {
            object,
            property: MemberProperty::Name(prop),
            optional: false,
            ..
        }) => {
            let mut receiver = object;
            while let ExprKind::Paren(inner) = &receiver.kind {
                receiver = inner;
            }
            if let ExprKind::Ident(name) = &receiver.kind {
                scan.reads.push((*name, *prop));
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Whether `stmt` may appear in a hoisted member-read loop's body (see
/// `MemberHoistScan`). Control transfers are excluded like the length hoist:
/// the fused loop copies must keep their flow inside.
fn stmt_member_hoist_scan<'a>(stmt: &'a Stmt, scan: &mut MemberHoistScan<'a>) -> bool {
    match &stmt.kind {
        StmtKind::Empty | StmtKind::Debugger => true,
        StmtKind::Block(block) => block.stmts.iter().all(|s| stmt_member_hoist_scan(s, scan)),
        StmtKind::Expr(expr) => expr_member_hoist_scan(expr, scan),
        StmtKind::VarDecl { decls, .. } => decls.iter().all(|decl| {
            matches!(&decl.pattern, BindingPattern::Ident(_))
                && decl
                    .init
                    .as_ref()
                    .is_none_or(|init| expr_member_hoist_scan(init, scan))
        }),
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            expr_member_hoist_scan(test, scan)
                && stmt_member_hoist_scan(consequent, scan)
                && alternate
                    .as_ref()
                    .is_none_or(|a| stmt_member_hoist_scan(a, scan))
        }
        StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
            expr_member_hoist_scan(test, scan) && stmt_member_hoist_scan(body, scan)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            let init_ok = match init {
                None => true,
                Some(ForInit::Expr(expr)) => expr_member_hoist_scan(expr, scan),
                Some(ForInit::VarDecl { decls, .. }) => decls.iter().all(|decl| {
                    matches!(&decl.pattern, BindingPattern::Ident(_))
                        && decl
                            .init
                            .as_ref()
                            .is_none_or(|init| expr_member_hoist_scan(init, scan))
                }),
            };
            init_ok
                && test
                    .as_ref()
                    .is_none_or(|t| expr_member_hoist_scan(t, scan))
                && update
                    .as_ref()
                    .is_none_or(|u| expr_member_hoist_scan(u, scan))
                && stmt_member_hoist_scan(body, scan)
        }
        StmtKind::Labeled { .. }
        | StmtKind::Break(_)
        | StmtKind::Continue(_)
        | StmtKind::Return(_)
        | StmtKind::Throw(_)
        | StmtKind::FunctionDecl(_)
        | StmtKind::ClassDecl(_)
        | StmtKind::UsingDecl { .. }
        | StmtKind::Try { .. }
        | StmtKind::Switch { .. }
        | StmtKind::With { .. }
        | StmtKind::ForIn { .. }
        | StmtKind::ForOf { .. } => false,
    }
}

/// Whether `expr` may appear in a hoisted loop's body (see the module note).
fn expr_is_hoist_pure(expr: &Expr, recv: crux::AtomId, length_atom: crux::AtomId) -> bool {
    match &expr.kind {
        ExprKind::Literal(_) | ExprKind::Ident(_) | ExprKind::This => true,
        ExprKind::Paren(inner) => expr_is_hoist_pure(inner, recv, length_atom),
        ExprKind::Unary { op, operand } => {
            !matches!(op, UnaryOp::Delete) && expr_is_hoist_pure(operand, recv, length_atom)
        }
        ExprKind::Update { target, .. } => {
            // A bare `++`/`--` on a binding; an update of RECV is already
            // rejected by the assigned scan.
            matches!(&target.kind, ExprKind::Ident(_))
                && expr_is_hoist_pure(target, recv, length_atom)
        }
        ExprKind::Binary { left, right, .. } | ExprKind::Logical { left, right, .. } => {
            expr_is_hoist_pure(left, recv, length_atom)
                && expr_is_hoist_pure(right, recv, length_atom)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            expr_is_hoist_pure(test, recv, length_atom)
                && expr_is_hoist_pure(consequent, recv, length_atom)
                && expr_is_hoist_pure(alternate, recv, length_atom)
        }
        ExprKind::Sequence(exprs) => exprs
            .iter()
            .all(|e| expr_is_hoist_pure(e, recv, length_atom)),
        ExprKind::Template(template) => template
            .exprs
            .iter()
            .all(|e| expr_is_hoist_pure(e, recv, length_atom)),
        ExprKind::Assign {
            op, target, value, ..
        } => {
            let target_ok = match &target.kind {
                // A binding assignment (RECV itself excluded by the assigned
                // scan); compound forms read/write the binding, which is
                // fine.
                ExprKind::Ident(_) => expr_is_hoist_pure(target, recv, length_atom),
                // The allowed element store: `RECV[expr] = v` (plain assign
                // only — the compound form's read runs through the general
                // member rule). For canonical keys this is the pure
                // IntegerIndexedElementSet write; a non-canonical key defines
                // an own property (or no-ops), which cannot change the
                // accessor-served length. Only the key is recursed — the
                // member expression itself is the special-cased target.
                ExprKind::Member(MemberExpr {
                    object,
                    property: MemberProperty::Computed(key),
                    optional: false,
                    ..
                }) if matches!(op, AssignOp::Assign) => {
                    matches!(&object.kind, ExprKind::Ident(name) if *name == recv)
                        && expr_is_hoist_pure(key, recv, length_atom)
                }
                _ => false,
            };
            target_ok && expr_is_hoist_pure(value, recv, length_atom)
        }
        ExprKind::Member(MemberExpr {
            object,
            property: MemberProperty::Name(prop),
            optional: false,
            ..
        }) => {
            // The allowed read: `RECV.length` (probe-served — no accessor
            // invocation, exact). Any other member access is rejected.
            *prop == length_atom
                && matches!(&object.kind, ExprKind::Ident(name) if *name == recv)
                && expr_is_hoist_pure(object, recv, length_atom)
        }
        ExprKind::Call(_)
        | ExprKind::New(_)
        | ExprKind::Member(_)
        | ExprKind::Array(_)
        | ExprKind::Object(_)
        | ExprKind::Function(_)
        | ExprKind::Class(_)
        | ExprKind::Arrow { .. }
        | ExprKind::TaggedTemplate { .. }
        | ExprKind::PrivateIn { .. }
        | ExprKind::Super
        | ExprKind::Yield { .. }
        | ExprKind::Await(_)
        | ExprKind::MetaProperty { .. }
        | ExprKind::ImportCall { .. } => false,
    }
}

/// Whether `stmt` may appear in a hoisted loop's body (see the module note).
fn stmt_is_hoist_pure(stmt: &Stmt, recv: crux::AtomId, length_atom: crux::AtomId) -> bool {
    match &stmt.kind {
        // Break/continue/return/throw exit the hoisted loop's fused copy —
        // the JIT's fused canonical loop has pre-existing control-transfer
        // bugs (break/continue in a fused body corrupt the machine state),
        // so only bodies whose control flow stays inside (if/while/for with
        // no out-of-body transfer) hoist.
        StmtKind::Empty | StmtKind::Debugger => true,
        StmtKind::Block(block) => block
            .stmts
            .iter()
            .all(|s| stmt_is_hoist_pure(s, recv, length_atom)),
        StmtKind::Expr(expr) => expr_is_hoist_pure(expr, recv, length_atom),
        StmtKind::VarDecl { decls, .. } => decls.iter().all(|decl| {
            matches!(&decl.pattern, BindingPattern::Ident(_))
                && decl
                    .init
                    .as_ref()
                    .is_none_or(|init| expr_is_hoist_pure(init, recv, length_atom))
        }),
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            expr_is_hoist_pure(test, recv, length_atom)
                && stmt_is_hoist_pure(consequent, recv, length_atom)
                && alternate
                    .as_ref()
                    .is_none_or(|a| stmt_is_hoist_pure(a, recv, length_atom))
        }
        StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
            expr_is_hoist_pure(test, recv, length_atom)
                && stmt_is_hoist_pure(body, recv, length_atom)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            let init_ok = match init {
                None => true,
                Some(ForInit::Expr(expr)) => expr_is_hoist_pure(expr, recv, length_atom),
                Some(ForInit::VarDecl { decls, .. }) => decls.iter().all(|decl| {
                    matches!(&decl.pattern, BindingPattern::Ident(_))
                        && decl
                            .init
                            .as_ref()
                            .is_none_or(|init| expr_is_hoist_pure(init, recv, length_atom))
                }),
            };
            init_ok
                && test
                    .as_ref()
                    .is_none_or(|t| expr_is_hoist_pure(t, recv, length_atom))
                && update
                    .as_ref()
                    .is_none_or(|u| expr_is_hoist_pure(u, recv, length_atom))
                && stmt_is_hoist_pure(body, recv, length_atom)
        }
        StmtKind::Labeled { .. } => false,
        StmtKind::Break(_) | StmtKind::Continue(_) | StmtKind::Return(_) | StmtKind::Throw(_) => {
            false
        }
        StmtKind::FunctionDecl(_)
        | StmtKind::ClassDecl(_)
        | StmtKind::UsingDecl { .. }
        | StmtKind::Try { .. }
        | StmtKind::Switch { .. }
        | StmtKind::With { .. }
        | StmtKind::ForIn { .. }
        | StmtKind::ForOf { .. } => false,
    }
}

/// The top-level function-declaration names that are "global-blind" (Cut 35
/// slice 3): a fixpoint — a function certifies when its body never observes
/// the global object given the already-certified names (a body may read a
/// certified name's stable entry-instantiated global binding, so a function
/// whose body calls/reads another certifies after it). Recursion never
/// certifies (a function cannot read its own name in the pass before it is
/// certified). An assigned name is never a candidate: its global binding
/// could change, so reading it is unsafe.
fn certified_functions(
    names: &[crux::AtomId],
    assigned: &HashSet<crux::AtomId>,
    stmts: &[Stmt],
) -> HashSet<crux::AtomId> {
    let declared: HashSet<crux::AtomId> = names.iter().copied().collect();
    let mut candidates: Vec<&syntax::ast::Function> = Vec::new();
    for stmt in stmts {
        if let StmtKind::FunctionDecl(function) = &stmt.kind
            && let Some(name) = function.name
            && !assigned.contains(&name)
        {
            candidates.push(function);
        }
    }
    let mut certified: HashSet<crux::AtomId> = HashSet::new();
    loop {
        let mut changed = false;
        for function in &candidates {
            let Some(name) = function.name else {
                continue;
            };
            if certified.contains(&name) {
                continue;
            }
            if certified_fn_allows(function, &declared, &certified) {
                certified.insert(name);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    certified
}

/// Whether a top-level function declaration is "global-blind": its body can
/// never observe the global object while the script's frame slots are
/// authoritative. The body may read/write only its own params and locals,
/// undeclared names (real, never-stale global properties), and the stable
/// entry-instantiated bindings of other certified functions; it may not
/// reference any other declared var (a stale slot on the global object),
/// call anything else, or create closures. Conservative — a shape that could
/// observe the global object keeps the whole script on the global path.
fn certified_fn_allows(
    function: &syntax::ast::Function,
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
) -> bool {
    if function.is_async || function.is_generator || function.statement_position {
        return false;
    }
    if !certified_params_allow(&function.params, declared, certified) {
        return false;
    }
    certified_stmts_allows(&function.body.stmts, declared, certified)
}

/// Whether calling the function runs no user code before its body that could
/// observe the global object: every parameter is a plain identifier (a
/// destructuring pattern's property gets are user code) and every default
/// initializer is itself global-blind (a default like `_ = probe = …` runs
/// before the body, so a "global-blind body" says nothing about it). A call
/// site certification accepts emits no sync, so the parameters must be safe
/// for the same reason the body is.
fn certified_params_allow(
    params: &[BindingElement],
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
) -> bool {
    params.iter().all(|param| {
        matches!(&param.pattern, BindingPattern::Ident(_))
            && param
                .init
                .as_ref()
                .is_none_or(|init| certified_expr_allows(init, declared, certified))
    })
}

fn certified_stmts_allows(
    stmts: &[Stmt],
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
) -> bool {
    stmts
        .iter()
        .all(|stmt| certified_stmt_allows(stmt, declared, certified))
}

fn certified_stmt_allows(
    stmt: &Stmt,
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
) -> bool {
    match &stmt.kind {
        StmtKind::Block(block) => certified_stmts_allows(&block.stmts, declared, certified),
        StmtKind::Empty | StmtKind::Debugger | StmtKind::Break(_) | StmtKind::Continue(_) => true,
        StmtKind::Expr(expr) => certified_expr_allows(expr, declared, certified),
        StmtKind::VarDecl { kind, decls } => {
            *kind == VarDeclKind::Var
                && decls.iter().all(|decl| {
                    matches!(&decl.pattern, BindingPattern::Ident(_))
                        && decl
                            .init
                            .as_ref()
                            .is_none_or(|init| certified_expr_allows(init, declared, certified))
                })
        }
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            certified_expr_allows(test, declared, certified)
                && certified_stmt_allows(consequent, declared, certified)
                && alternate
                    .as_deref()
                    .is_none_or(|stmt| certified_stmt_allows(stmt, declared, certified))
        }
        StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
            certified_expr_allows(test, declared, certified)
                && certified_stmt_allows(body, declared, certified)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            let init_ok = match init {
                None => true,
                Some(ForInit::Expr(expr)) => certified_expr_allows(expr, declared, certified),
                Some(ForInit::VarDecl { kind, decls }) => {
                    *kind == VarDeclKind::Var
                        && decls.iter().all(|decl| {
                            matches!(&decl.pattern, BindingPattern::Ident(_))
                                && decl.init.as_ref().is_none_or(|init| {
                                    certified_expr_allows(init, declared, certified)
                                })
                        })
                }
            };
            init_ok
                && test
                    .as_ref()
                    .is_none_or(|expr| certified_expr_allows(expr, declared, certified))
                && update
                    .as_ref()
                    .is_none_or(|expr| certified_expr_allows(expr, declared, certified))
                && certified_stmt_allows(body, declared, certified)
        }
        StmtKind::Return(expr) => expr
            .as_ref()
            .is_none_or(|expr| certified_expr_allows(expr, declared, certified)),
        StmtKind::Throw(expr) => certified_expr_allows(expr, declared, certified),
        StmtKind::Labeled { body, .. } => certified_stmt_allows(body, declared, certified),
        StmtKind::ForOf {
            left, right, body, ..
        } => {
            matches!(
                left,
                ForBinding::VarDecl {
                    pattern: BindingPattern::Ident(_),
                    ..
                }
            ) && certified_expr_allows(right, declared, certified)
                && certified_stmt_allows(body, declared, certified)
        }
        // Nested functions/closures/classes, `with`, `try`, `switch`,
        // `for-in`, `using`: a shape that could observe the global object.
        StmtKind::FunctionDecl(_)
        | StmtKind::ClassDecl(_)
        | StmtKind::With { .. }
        | StmtKind::Try { .. }
        | StmtKind::Switch { .. }
        | StmtKind::ForIn { .. }
        | StmtKind::UsingDecl { .. } => false,
    }
}

fn certified_expr_allows(
    expr: &Expr,
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
) -> bool {
    match &expr.kind {
        ExprKind::Ident(name) => {
            let text = crux::lookup(*name).to_string_lossy();
            if matches!(
                text.as_str(),
                "globalThis" | "global" | "window" | "self" | "top" | "parent" | "frames"
            ) {
                return false;
            }
            // A declared name reads the stale slot on the global object —
            // unless it is a certified function's stable global binding.
            !declared.contains(name) || certified.contains(name)
        }
        ExprKind::Literal(_) => true,
        ExprKind::Paren(inner) => certified_expr_allows(inner, declared, certified),
        ExprKind::Unary { operand, .. } => certified_expr_allows(operand, declared, certified),
        ExprKind::Update { target, .. } => certified_expr_allows(target, declared, certified),
        ExprKind::Binary { left, right, .. } | ExprKind::Logical { left, right, .. } => {
            certified_expr_allows(left, declared, certified)
                && certified_expr_allows(right, declared, certified)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            certified_expr_allows(test, declared, certified)
                && certified_expr_allows(consequent, declared, certified)
                && certified_expr_allows(alternate, declared, certified)
        }
        ExprKind::Assign { target, value, .. } => {
            certified_expr_allows(target, declared, certified)
                && certified_expr_allows(value, declared, certified)
        }
        ExprKind::Member(member) => {
            // `this` may BE the global object (a plain call to a script-level
            // function passes it, in sloppy mode and inside a certified body
            // alike), so a member access through it is only current when the key
            // is not one of the script's declared names — those are exactly the
            // ones the frame slots mirror. A certified function's own name is
            // exempt: its global binding is never assigned.
            let through_this = matches!(member.object.kind, ExprKind::This);
            let object_ok =
                through_this || certified_expr_allows(&member.object, declared, certified);
            let key_ok = match &member.property {
                MemberProperty::Name(name) if through_this => {
                    !declared.contains(name) || certified.contains(name)
                }
                MemberProperty::Computed(_) if through_this => false,
                MemberProperty::Computed(key) => certified_expr_allows(key, declared, certified),
                _ => true,
            };
            object_ok && key_ok
        }
        ExprKind::Array(array) => array.elements.iter().all(|element| match element {
            ArrayElement::Hole => true,
            ArrayElement::Expr(e) | ArrayElement::Spread(e) => {
                certified_expr_allows(e, declared, certified)
            }
        }),
        ExprKind::Object(object) => object.props.iter().all(|prop| match prop {
            ObjectProperty::Method { .. }
            | ObjectProperty::Get { .. }
            | ObjectProperty::Set { .. } => false,
            ObjectProperty::Init { key, value, .. } => {
                let key_ok = match key {
                    PropertyName::Ident(_) | PropertyName::Str(_) | PropertyName::Number(_) => true,
                    PropertyName::Computed(key_expr) => {
                        certified_expr_allows(key_expr, declared, certified)
                    }
                };
                key_ok && certified_expr_allows(value, declared, certified)
            }
            ObjectProperty::Spread(e) => certified_expr_allows(e, declared, certified),
        }),
        ExprKind::Template(template) => template
            .exprs
            .iter()
            .all(|expr| certified_expr_allows(expr, declared, certified)),
        ExprKind::Sequence(exprs) => exprs
            .iter()
            .all(|expr| certified_expr_allows(expr, declared, certified)),
        // A certified closure (global-blind body) may be created and escape
        // — calling it later reads only its captured env, never the global
        // object. `this`/`super`/uncertified closures/classes are out.
        ExprKind::Function(function) => certified_fn_allows(function, declared, certified),
        ExprKind::Arrow {
            is_async,
            params,
            body,
        } => certified_arrow_allows(*is_async, params, body, declared, certified),
        ExprKind::This
        | ExprKind::Super
        | ExprKind::Call(_)
        | ExprKind::New(_)
        | ExprKind::Class(_)
        | ExprKind::TaggedTemplate { .. }
        | ExprKind::PrivateIn { .. }
        | ExprKind::Yield { .. }
        | ExprKind::Await(_)
        | ExprKind::MetaProperty { .. }
        | ExprKind::ImportCall { .. } => false,
    }
}

/// A certified arrow/function-expression closure: the same body scan as a
/// certified declaration. `Function` expressions go through
/// `certified_fn_allows` (same struct shape); an arrow's body may be a
/// bare expression.
fn certified_arrow_allows(
    is_async: bool,
    params: &[BindingElement],
    body: &syntax::ast::ArrowBody,
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
) -> bool {
    if is_async || !certified_params_allow(params, declared, certified) {
        return false;
    }
    match body {
        syntax::ast::ArrowBody::Expr(expr) => certified_expr_allows(expr, declared, certified),
        syntax::ast::ArrowBody::Block(block) => {
            certified_stmts_allows(&block.stmts, declared, certified)
        }
    }
}

/// Whether an expression evaluates to a "certified value": holding or
/// calling it cannot observe the frame-slot globals. A certified closure, a
/// literal, or a certified-call result (the callee's return is certified).
/// Used for the certified-return analysis and the top-level call gate (a
/// var assigned a certified value may be called).
fn certified_value_expr(
    expr: &Expr,
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
    return_certs: &HashMap<crux::AtomId, bool>,
    var_certs: &HashMap<crux::AtomId, bool>,
) -> bool {
    match &expr.kind {
        ExprKind::Literal(_) => true,
        ExprKind::Paren(inner) => {
            certified_value_expr(inner, declared, certified, return_certs, var_certs)
        }
        ExprKind::Function(function) => certified_fn_allows(function, declared, certified),
        ExprKind::Arrow {
            is_async,
            params,
            body,
        } => certified_arrow_allows(*is_async, params, body, declared, certified),
        ExprKind::Ident(name) => var_certs.get(name).copied().unwrap_or(false),
        ExprKind::Call(call) => match &call.callee.kind {
            ExprKind::Ident(name) => {
                certified.contains(name) && return_certs.get(name).copied().unwrap_or(false)
            }
            _ => false,
        },
        ExprKind::Unary { operand, .. } => {
            certified_value_expr(operand, declared, certified, return_certs, var_certs)
        }
        ExprKind::Binary { left, right, .. } | ExprKind::Logical { left, right, .. } => {
            certified_value_expr(left, declared, certified, return_certs, var_certs)
                && certified_value_expr(right, declared, certified, return_certs, var_certs)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            certified_value_expr(test, declared, certified, return_certs, var_certs)
                && certified_value_expr(consequent, declared, certified, return_certs, var_certs)
                && certified_value_expr(alternate, declared, certified, return_certs, var_certs)
        }
        ExprKind::Array(array) => array.elements.iter().all(|element| match element {
            ArrayElement::Hole => true,
            ArrayElement::Expr(e) | ArrayElement::Spread(e) => {
                certified_value_expr(e, declared, certified, return_certs, var_certs)
            }
        }),
        ExprKind::Object(object) => object.props.iter().all(|prop| match prop {
            ObjectProperty::Method { .. }
            | ObjectProperty::Get { .. }
            | ObjectProperty::Set { .. } => false,
            ObjectProperty::Init { key, value, .. } => {
                let key_ok = match key {
                    PropertyName::Ident(_) | PropertyName::Str(_) | PropertyName::Number(_) => true,
                    PropertyName::Computed(key_expr) => {
                        certified_expr_allows(key_expr, declared, certified)
                    }
                };
                key_ok && certified_value_expr(value, declared, certified, return_certs, var_certs)
            }
            ObjectProperty::Spread(e) => {
                certified_value_expr(e, declared, certified, return_certs, var_certs)
            }
        }),
        ExprKind::Template(template) => template
            .exprs
            .iter()
            .all(|e| certified_value_expr(e, declared, certified, return_certs, var_certs)),
        ExprKind::Sequence(exprs) => exprs
            .iter()
            .all(|e| certified_value_expr(e, declared, certified, return_certs, var_certs)),
        _ => false,
    }
}

/// The certified-return set (Cut 35 slice 3): a certified top-level
/// function's return value is certified when every `return` in its body is
/// a certified value (a literal, a certified closure, or a call to a
/// certified-return function). Fixpoint over the certified declarations —
/// the return value never feeds back into the body certification, so this
/// settles after the function set does. `var_certs` is never consulted: a
/// certified body cannot read a declared var, so an `Ident` return is a
/// param/local (unknown — uncertified).
fn certified_return_certs(
    stmts: &[Stmt],
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
) -> HashMap<crux::AtomId, bool> {
    let decls: Vec<&syntax::ast::Function> = stmts
        .iter()
        .filter_map(|stmt| match &stmt.kind {
            StmtKind::FunctionDecl(function)
                if function.name.is_some_and(|name| certified.contains(&name)) =>
            {
                Some(function)
            }
            _ => None,
        })
        .collect();
    let mut certs: HashMap<crux::AtomId, bool> = certified.iter().map(|n| (*n, false)).collect();
    loop {
        let mut changed = false;
        for function in &decls {
            let Some(name) = function.name else {
                continue;
            };
            if certs[&name] {
                continue;
            }
            if fn_returns_certified(function, declared, certified, &certs) {
                certs.insert(name, true);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    certs
}

fn fn_returns_certified(
    function: &syntax::ast::Function,
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
    return_certs: &HashMap<crux::AtomId, bool>,
) -> bool {
    let var_certs = HashMap::new();
    returns_all_certified(
        &function.body.stmts,
        declared,
        certified,
        return_certs,
        &var_certs,
    )
}

fn returns_all_certified(
    stmts: &[Stmt],
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
    return_certs: &HashMap<crux::AtomId, bool>,
    var_certs: &HashMap<crux::AtomId, bool>,
) -> bool {
    for stmt in stmts {
        let ok = match &stmt.kind {
            StmtKind::Block(block) => {
                returns_all_certified(&block.stmts, declared, certified, return_certs, var_certs)
            }
            StmtKind::If {
                consequent,
                alternate,
                ..
            } => {
                returns_all_certified(
                    std::slice::from_ref(consequent.as_ref()),
                    declared,
                    certified,
                    return_certs,
                    var_certs,
                ) && alternate.as_deref().is_none_or(|stmt| {
                    returns_all_certified(
                        std::slice::from_ref(stmt),
                        declared,
                        certified,
                        return_certs,
                        var_certs,
                    )
                })
            }
            StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } => returns_all_certified(
                std::slice::from_ref(body),
                declared,
                certified,
                return_certs,
                var_certs,
            ),
            StmtKind::For { body, .. } => returns_all_certified(
                std::slice::from_ref(body),
                declared,
                certified,
                return_certs,
                var_certs,
            ),
            StmtKind::Labeled { body, .. } => returns_all_certified(
                std::slice::from_ref(body),
                declared,
                certified,
                return_certs,
                var_certs,
            ),
            StmtKind::Return(expr) => expr.as_ref().is_none_or(|expr| {
                certified_value_expr(expr, declared, certified, return_certs, var_certs)
            }),
            _ => true,
        };
        if !ok {
            return false;
        }
    }
    true
}

/// The vars assigned a certified value (Cut 35 slice 3): a top-level
/// `name = <certified value>` (initializer or plain `=` with an identifier
/// target) makes the var's value safe to call — a certified closure, a
/// literal, or a certified-call result. Multiple assignments AND (any
/// uncertified assignment makes the var unknown); compound/`++`/`--`
/// assignments mark the var unknown. Source order, so `var g = f` after
/// `var f = make(2)` sees `f`'s cert.
fn collect_var_certs(
    stmts: &[Stmt],
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
    return_certs: &HashMap<crux::AtomId, bool>,
    var_certs: &mut HashMap<crux::AtomId, bool>,
) {
    for stmt in stmts {
        var_certs_stmt(stmt, declared, certified, return_certs, var_certs);
    }
}

fn var_certs_stmt(
    stmt: &Stmt,
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
    return_certs: &HashMap<crux::AtomId, bool>,
    var_certs: &mut HashMap<crux::AtomId, bool>,
) {
    match &stmt.kind {
        StmtKind::Block(block) => {
            collect_var_certs(&block.stmts, declared, certified, return_certs, var_certs)
        }
        StmtKind::Expr(expr) => var_certs_expr(expr, declared, certified, return_certs, var_certs),
        StmtKind::VarDecl { decls, .. } => {
            for decl in decls {
                if let BindingPattern::Ident(name) = &decl.pattern
                    && let Some(init) = &decl.init
                {
                    let cert =
                        certified_value_expr(init, declared, certified, return_certs, var_certs);
                    var_certs
                        .entry(*name)
                        .and_modify(|c| *c &= cert)
                        .or_insert(cert);
                }
            }
        }
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            var_certs_expr(test, declared, certified, return_certs, var_certs);
            var_certs_stmt(consequent, declared, certified, return_certs, var_certs);
            if let Some(alternate) = alternate {
                var_certs_stmt(alternate, declared, certified, return_certs, var_certs);
            }
        }
        StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
            var_certs_expr(test, declared, certified, return_certs, var_certs);
            var_certs_stmt(body, declared, certified, return_certs, var_certs);
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            match init {
                Some(ForInit::Expr(expr)) => {
                    var_certs_expr(expr, declared, certified, return_certs, var_certs)
                }
                Some(ForInit::VarDecl { decls, .. }) => {
                    for decl in decls {
                        if let BindingPattern::Ident(name) = &decl.pattern
                            && let Some(init) = &decl.init
                        {
                            let cert = certified_value_expr(
                                init,
                                declared,
                                certified,
                                return_certs,
                                var_certs,
                            );
                            var_certs
                                .entry(*name)
                                .and_modify(|c| *c &= cert)
                                .or_insert(cert);
                        }
                    }
                }
                None => {}
            }
            if let Some(test) = test {
                var_certs_expr(test, declared, certified, return_certs, var_certs);
            }
            if let Some(update) = update {
                var_certs_expr(update, declared, certified, return_certs, var_certs);
            }
            var_certs_stmt(body, declared, certified, return_certs, var_certs);
        }
        StmtKind::Return(expr) => {
            if let Some(expr) = expr {
                var_certs_expr(expr, declared, certified, return_certs, var_certs);
            }
        }
        StmtKind::Throw(expr) => var_certs_expr(expr, declared, certified, return_certs, var_certs),
        StmtKind::Labeled { body, .. } => {
            var_certs_stmt(body, declared, certified, return_certs, var_certs)
        }
        StmtKind::ForOf { right, body, .. } => {
            var_certs_expr(right, declared, certified, return_certs, var_certs);
            var_certs_stmt(body, declared, certified, return_certs, var_certs);
        }
        StmtKind::Empty
        | StmtKind::Debugger
        | StmtKind::Break(_)
        | StmtKind::Continue(_)
        | StmtKind::FunctionDecl(_)
        | StmtKind::ClassDecl(_)
        | StmtKind::With { .. }
        | StmtKind::Try { .. }
        | StmtKind::Switch { .. }
        | StmtKind::ForIn { .. }
        | StmtKind::UsingDecl { .. } => {}
    }
}

fn var_certs_expr(
    expr: &Expr,
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
    return_certs: &HashMap<crux::AtomId, bool>,
    var_certs: &mut HashMap<crux::AtomId, bool>,
) {
    match &expr.kind {
        ExprKind::Paren(inner) => {
            var_certs_expr(inner, declared, certified, return_certs, var_certs)
        }
        ExprKind::Unary { operand, .. } => {
            var_certs_expr(operand, declared, certified, return_certs, var_certs)
        }
        ExprKind::Update { target, .. } => {
            if let Some(name) = assign_target_name(target) {
                var_certs.insert(name, false);
            }
            var_certs_expr(target, declared, certified, return_certs, var_certs);
        }
        ExprKind::Binary { left, right, .. } | ExprKind::Logical { left, right, .. } => {
            var_certs_expr(left, declared, certified, return_certs, var_certs);
            var_certs_expr(right, declared, certified, return_certs, var_certs);
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            var_certs_expr(test, declared, certified, return_certs, var_certs);
            var_certs_expr(consequent, declared, certified, return_certs, var_certs);
            var_certs_expr(alternate, declared, certified, return_certs, var_certs);
        }
        ExprKind::Assign {
            target, value, op, ..
        } => {
            if let Some(name) = assign_target_name(target) {
                let cert = if *op == AssignOp::Assign {
                    certified_value_expr(value, declared, certified, return_certs, var_certs)
                } else {
                    // A compound assignment produces an unknown value.
                    false
                };
                var_certs
                    .entry(name)
                    .and_modify(|c| *c &= cert)
                    .or_insert(cert);
            }
            var_certs_expr(target, declared, certified, return_certs, var_certs);
            var_certs_expr(value, declared, certified, return_certs, var_certs);
        }
        ExprKind::Member(member) => {
            var_certs_expr(&member.object, declared, certified, return_certs, var_certs);
            if let MemberProperty::Computed(key) = &member.property {
                var_certs_expr(key, declared, certified, return_certs, var_certs);
            }
        }
        ExprKind::Array(array) => {
            for element in &array.elements {
                match element {
                    ArrayElement::Hole => {}
                    ArrayElement::Expr(e) | ArrayElement::Spread(e) => {
                        var_certs_expr(e, declared, certified, return_certs, var_certs)
                    }
                }
            }
        }
        ExprKind::Object(object) => {
            for prop in &object.props {
                match prop {
                    ObjectProperty::Method { .. }
                    | ObjectProperty::Get { .. }
                    | ObjectProperty::Set { .. } => {}
                    ObjectProperty::Init { key, value, .. } => {
                        if let PropertyName::Computed(key_expr) = key {
                            var_certs_expr(key_expr, declared, certified, return_certs, var_certs);
                        }
                        var_certs_expr(value, declared, certified, return_certs, var_certs);
                    }
                    ObjectProperty::Spread(e) => {
                        var_certs_expr(e, declared, certified, return_certs, var_certs)
                    }
                }
            }
        }
        ExprKind::Template(template) => {
            for e in &template.exprs {
                var_certs_expr(e, declared, certified, return_certs, var_certs);
            }
        }
        ExprKind::Sequence(exprs) => {
            for e in exprs {
                var_certs_expr(e, declared, certified, return_certs, var_certs);
            }
        }
        ExprKind::Call(call) => {
            var_certs_expr(&call.callee, declared, certified, return_certs, var_certs);
            for arg in &call.args {
                match arg {
                    Argument::Expr(e) | Argument::Spread(e) => {
                        var_certs_expr(e, declared, certified, return_certs, var_certs)
                    }
                }
            }
        }
        ExprKind::New(new) => {
            var_certs_expr(&new.callee, declared, certified, return_certs, var_certs);
            for arg in &new.args {
                match arg {
                    Argument::Expr(e) | Argument::Spread(e) => {
                        var_certs_expr(e, declared, certified, return_certs, var_certs)
                    }
                }
            }
        }
        ExprKind::Ident(_)
        | ExprKind::Literal(_)
        | ExprKind::This
        | ExprKind::Super
        | ExprKind::Function(_)
        | ExprKind::Arrow { .. }
        | ExprKind::Class(_)
        | ExprKind::TaggedTemplate { .. }
        | ExprKind::PrivateIn { .. }
        | ExprKind::Yield { .. }
        | ExprKind::Await(_)
        | ExprKind::MetaProperty { .. }
        | ExprKind::ImportCall { .. } => {}
    }
}

/// The identifier target of an assignment/update, if it writes a plain
/// variable (parentheses are transparent).
fn assign_target_name(expr: &Expr) -> Option<crux::AtomId> {
    match &expr.kind {
        ExprKind::Ident(name) => Some(*name),
        ExprKind::Paren(inner) => assign_target_name(inner),
        _ => None,
    }
}

/// Whether evaluating `expr` can write the named variable — directly, via
/// an assignment/update target. A certified script's expressions can write
/// a declared var only this way (certified calls never touch the slots), so
/// this is the full check for the `CallFastSlot` ordering guarantee.
fn expr_assigns_name(expr: &Expr, name: crux::AtomId) -> bool {
    match &expr.kind {
        ExprKind::Paren(inner) => expr_assigns_name(inner, name),
        ExprKind::Assign { target, value, .. } => {
            assign_target_name(target) == Some(name)
                || expr_assigns_name(target, name)
                || expr_assigns_name(value, name)
        }
        ExprKind::Update { target, .. } => {
            assign_target_name(target) == Some(name) || expr_assigns_name(target, name)
        }
        ExprKind::Unary { operand, .. } => expr_assigns_name(operand, name),
        ExprKind::Binary { left, right, .. } | ExprKind::Logical { left, right, .. } => {
            expr_assigns_name(left, name) || expr_assigns_name(right, name)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            expr_assigns_name(test, name)
                || expr_assigns_name(consequent, name)
                || expr_assigns_name(alternate, name)
        }
        ExprKind::Member(member) => {
            expr_assigns_name(&member.object, name)
                || match &member.property {
                    MemberProperty::Computed(key) => expr_assigns_name(key, name),
                    _ => false,
                }
        }
        ExprKind::Array(array) => array.elements.iter().any(|element| match element {
            ArrayElement::Hole => false,
            ArrayElement::Expr(e) | ArrayElement::Spread(e) => expr_assigns_name(e, name),
        }),
        ExprKind::Object(object) => object.props.iter().any(|prop| match prop {
            ObjectProperty::Method { .. }
            | ObjectProperty::Get { .. }
            | ObjectProperty::Set { .. } => false,
            ObjectProperty::Init { key, value, .. } => {
                (match key {
                    PropertyName::Ident(_) | PropertyName::Str(_) | PropertyName::Number(_) => {
                        false
                    }
                    PropertyName::Computed(key_expr) => expr_assigns_name(key_expr, name),
                }) || expr_assigns_name(value, name)
            }
            ObjectProperty::Spread(e) => expr_assigns_name(e, name),
        }),
        ExprKind::Template(template) => template.exprs.iter().any(|e| expr_assigns_name(e, name)),
        ExprKind::Sequence(exprs) => exprs.iter().any(|e| expr_assigns_name(e, name)),
        ExprKind::Call(call) => {
            expr_assigns_name(&call.callee, name)
                || call.args.iter().any(|arg| match arg {
                    Argument::Expr(e) | Argument::Spread(e) => expr_assigns_name(e, name),
                })
        }
        ExprKind::New(new) => {
            expr_assigns_name(&new.callee, name)
                || new.args.iter().any(|arg| match arg {
                    Argument::Expr(e) | Argument::Spread(e) => expr_assigns_name(e, name),
                })
        }
        ExprKind::Ident(_)
        | ExprKind::Literal(_)
        | ExprKind::This
        | ExprKind::Super
        | ExprKind::Function(_)
        | ExprKind::Arrow { .. }
        | ExprKind::Class(_)
        | ExprKind::TaggedTemplate { .. }
        | ExprKind::PrivateIn { .. }
        | ExprKind::Yield { .. }
        | ExprKind::Await(_)
        | ExprKind::MetaProperty { .. }
        | ExprKind::ImportCall { .. } => false,
    }
}

/// Whether the expression contains a call-like node (`Call`, `New`, tagged
/// template) anywhere — such a node can run arbitrary code (a builtin that
/// writes the global callee, an uncertified function that assigns it), so a
/// fused callee-after-args read is unsafe with one in the arguments.
/// Whether executing a statement list can reach a call — the only thing that
/// makes a sync point inside it. A nested function's body does not run here
/// (the call that runs it is itself an expression, which `expr_contains_call`
/// sees), and a shape this walk does not model answers `true`: the only
/// consumer is the decision to pre-flush a loop, so over-answering is safe.
fn stmt_may_call(stmt: &Stmt) -> bool {
    match &stmt.kind {
        StmtKind::Block(block) => block.stmts.iter().any(stmt_may_call),
        StmtKind::Empty | StmtKind::Debugger | StmtKind::Break(_) | StmtKind::Continue(_) => false,
        StmtKind::Expr(expr) => expr_contains_call(expr),
        StmtKind::VarDecl { decls, .. } => decls
            .iter()
            .any(|decl| decl.init.as_ref().is_some_and(expr_contains_call)),
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            expr_contains_call(test)
                || stmt_may_call(consequent)
                || alternate.as_deref().is_some_and(stmt_may_call)
        }
        StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
            expr_contains_call(test) || stmt_may_call(body)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            let init_calls = match init {
                None => false,
                Some(ForInit::Expr(expr)) => expr_contains_call(expr),
                Some(ForInit::VarDecl { decls, .. }) => decls
                    .iter()
                    .any(|decl| decl.init.as_ref().is_some_and(expr_contains_call)),
            };
            init_calls
                || test.as_ref().is_some_and(expr_contains_call)
                || update.as_ref().is_some_and(expr_contains_call)
                || stmt_may_call(body)
        }
        StmtKind::Return(expr) => expr.as_ref().is_some_and(expr_contains_call),
        StmtKind::Throw(expr) => expr_contains_call(expr),
        StmtKind::Labeled { body, .. } => stmt_may_call(body),
        StmtKind::ForOf { right, body, .. } | StmtKind::ForIn { right, body, .. } => {
            expr_contains_call(right) || stmt_may_call(body)
        }
        // A declaration's own body runs later, not here.
        StmtKind::FunctionDecl(_) | StmtKind::ClassDecl(_) => false,
        // `try`/`switch`/`with`/`using` are never admitted to a certified
        // script; answer conservatively rather than model them.
        StmtKind::With { .. }
        | StmtKind::Try { .. }
        | StmtKind::Switch { .. }
        | StmtKind::UsingDecl { .. } => true,
    }
}

fn expr_contains_call(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Paren(inner) => expr_contains_call(inner),
        ExprKind::Unary { operand, .. } => expr_contains_call(operand),
        ExprKind::Update { target, .. } => expr_contains_call(target),
        ExprKind::Binary { left, right, .. } | ExprKind::Logical { left, right, .. } => {
            expr_contains_call(left) || expr_contains_call(right)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            expr_contains_call(test)
                || expr_contains_call(consequent)
                || expr_contains_call(alternate)
        }
        ExprKind::Assign { target, value, .. } => {
            expr_contains_call(target) || expr_contains_call(value)
        }
        ExprKind::Member(member) => {
            expr_contains_call(&member.object)
                || match &member.property {
                    MemberProperty::Computed(key) => expr_contains_call(key),
                    _ => false,
                }
        }
        ExprKind::Array(array) => array.elements.iter().any(|element| match element {
            ArrayElement::Hole => false,
            ArrayElement::Expr(e) | ArrayElement::Spread(e) => expr_contains_call(e),
        }),
        ExprKind::Object(object) => object.props.iter().any(|prop| match prop {
            ObjectProperty::Method { .. }
            | ObjectProperty::Get { .. }
            | ObjectProperty::Set { .. } => false,
            ObjectProperty::Init { key, value, .. } => {
                (match key {
                    PropertyName::Ident(_) | PropertyName::Str(_) | PropertyName::Number(_) => {
                        false
                    }
                    PropertyName::Computed(key_expr) => expr_contains_call(key_expr),
                }) || expr_contains_call(value)
            }
            ObjectProperty::Spread(e) => expr_contains_call(e),
        }),
        ExprKind::Template(template) => template.exprs.iter().any(expr_contains_call),
        ExprKind::Sequence(exprs) => exprs.iter().any(expr_contains_call),
        ExprKind::Call(_) | ExprKind::New(_) | ExprKind::TaggedTemplate { .. } => true,
        ExprKind::Ident(_)
        | ExprKind::Literal(_)
        | ExprKind::This
        | ExprKind::Super
        | ExprKind::Function(_)
        | ExprKind::Arrow { .. }
        | ExprKind::Class(_)
        | ExprKind::PrivateIn { .. }
        | ExprKind::Yield { .. }
        | ExprKind::Await(_)
        | ExprKind::MetaProperty { .. }
        | ExprKind::ImportCall { .. } => false,
    }
}

/// `ScriptSlots` layout when the script is a closed world whose declared
/// vars can live in frame slots, or the plain declared-name set when the
/// script qualifies only for direct global-object access (today's path —
/// anything that could observe the global object mid-script). `None` when
/// a construct could change binding resolution entirely (a `with`, a
/// `switch` with lexical cases, a `for-in`, a destructuring catch parameter,
/// or a direct `eval` call), and for a `try`/`catch` whose catch parameter
/// shares a declared top-level name — the handler's reference must resolve to
/// the parameter, not to the global object.
/// Whether a nested block declares a function or class whose name is also a
/// declared top-level binding. Such a declaration shadows the top-level
/// binding for the block's extent, but the fast-script compiler resolves a
/// declared name to the global object / frame slot regardless of the open
/// block, so such a script must take the environment path.
fn block_decl_shadows_declared(stmts: &[Stmt], declared: &HashSet<crux::AtomId>) -> bool {
    fn shadows_in_block(block: &Block, declared: &HashSet<crux::AtomId>) -> bool {
        block.stmts.iter().any(|stmt| match &stmt.kind {
            StmtKind::FunctionDecl(f) => f.name.is_some_and(|n| declared.contains(&n)),
            StmtKind::ClassDecl(c) => c.name.is_some_and(|n| declared.contains(&n)),
            _ => false,
        })
    }
    stmts.iter().any(|stmt| {
        let mut nested: Vec<&Stmt> = Vec::new();
        match &stmt.kind {
            StmtKind::Block(block) => {
                return shadows_in_block(block, declared)
                    || block_decl_shadows_declared(&block.stmts, declared);
            }
            StmtKind::If {
                consequent,
                alternate,
                ..
            } => {
                nested.push(consequent);
                if let Some(alt) = alternate {
                    nested.push(alt);
                }
            }
            StmtKind::While { body, .. }
            | StmtKind::DoWhile { body, .. }
            | StmtKind::Labeled { body, .. }
            | StmtKind::For { body, .. }
            | StmtKind::ForIn { body, .. }
            | StmtKind::ForOf { body, .. } => nested.push(body),
            StmtKind::Try {
                block,
                handler,
                finalizer,
            } => {
                if shadows_in_block(block, declared)
                    || block_decl_shadows_declared(&block.stmts, declared)
                {
                    return true;
                }
                if let Some(handler) = handler
                    && (shadows_in_block(&handler.body, declared)
                        || block_decl_shadows_declared(&handler.body.stmts, declared))
                {
                    return true;
                }
                if let Some(finalizer) = finalizer
                    && (shadows_in_block(finalizer, declared)
                        || block_decl_shadows_declared(&finalizer.stmts, declared))
                {
                    return true;
                }
            }
            StmtKind::Switch { cases, .. } => {
                return cases
                    .iter()
                    .any(|case| block_decl_shadows_declared(&case.consequent, declared));
            }
            _ => {}
        }
        nested
            .iter()
            .any(|stmt| block_decl_shadows_declared(std::slice::from_ref(*stmt), declared))
    })
}

fn analyze_script_scope(
    stmts: &[Stmt],
) -> Option<(
    Option<ScriptSlots>,
    HashSet<crux::AtomId>,
    HashSet<crux::AtomId>,
)> {
    let mut names = Vec::new();
    for name in crate::script::top_level_var_declared_names(stmts) {
        names.push(crux::intern_utf8(&name.to_string_lossy()));
    }
    let declared: HashSet<crux::AtomId> = names.iter().copied().collect();
    if block_decl_shadows_declared(stmts, &declared) {
        return None;
    }
    let mut catch_params = Vec::new();
    if !script_scan_allows(stmts, &mut catch_params) {
        return None;
    }
    if catch_params.iter().any(|param| names.contains(param)) {
        return None;
    }
    let globals: HashSet<crux::AtomId> = declared.clone();
    // Cut 35 slice 3: the assigned set is a prepass (the slot scan and the
    // certified-function analysis both need it), and the certified top-level
    // functions stay on the global object — their stable entry-instantiated
    // bindings — instead of taking a frame slot.
    let mut assigned = HashSet::new();
    collect_script_assigned(stmts, &mut assigned);
    let certified = certified_functions(&names, &assigned, stmts);
    let return_certs = certified_return_certs(stmts, &declared, &certified);
    let mut var_certs = HashMap::new();
    collect_var_certs(stmts, &declared, &certified, &return_certs, &mut var_certs);
    let slots = {
        let mut scan = FastScopeScan::default();
        let slot_names: Vec<crux::AtomId> = names
            .iter()
            .copied()
            .filter(|name| !certified.contains(name))
            .collect();
        for name in &slot_names {
            scan.slots.insert(*name, scan.next_slot);
            scan.tdz.push(false);
            scan.next_slot += 1;
        }
        // A script with nothing to slotify (no declared `var` name outside the
        // certified functions) gets no frame and stays on the ordinary path: the
        // certified-script machinery exists to keep declared vars in slots, and a
        // zero-slot frame would only change which engine runs the body.
        (!slot_names.is_empty() && script_slots_allows(stmts, &declared, &certified)).then(|| {
            ScriptSlots {
                scope: ScopeInfo {
                    frame_size: scan.next_slot,
                    arity: 0,
                    slots: scan.slots,
                    tdz_store: scan.tdz,
                    shadow_slots: HashMap::new(),
                    tdz_reset_scopes: HashSet::new(),
                    shadowed_catch_params: HashSet::new(),
                    context_names: Vec::new(),
                    context_tdz: Vec::new(),
                    context_const: Vec::new(),
                    context_param: Vec::new(),
                    context_slots: HashMap::new(),
                    context_names_shared: std::cell::Cell::new(None),
                    arguments_slot: None,
                    arguments_formals: None,
                    deferred_arguments: false,
                    this_slot: None,
                    captured_this: None,
                    args_alias: false,
                    annex_b: Vec::new(),
                    statement_fns: Vec::new(),
                },
                names: slot_names,
                assigned: assigned.clone(),
                certified,
                var_certs,
            }
        })
    };
    Some((slots, globals, assigned))
}

/// Whether the script may keep its declared `var`s in frame slots (Cut 16).
///
/// The slots are authoritative for the script's whole run except inside a
/// *sync point*: a call whose callee is not a certified global-blind function
/// may read or write a declared name through the global object, so the compiler
/// flushes the assigned slots to the global object before it and reloads every
/// declared one after (see `Compiler::emit_script_global_flush`) — that is what
/// keeps a script with `console.log`/`Date.now`/`p.get()` on the certified path
/// instead of running it interpreted. `new` is a sync point for the same reason.
///
/// A closure value is admitted when its own body is global-blind: it can then be
/// invoked from anywhere — a `valueOf` run by an operator, a getter run by a
/// member read, a callback a builtin calls — and still never touch a slot. An
/// empty `this` is not admitted (at script level it IS the global object), but a
/// member access *through* it is, as long as the key is not a declared name;
/// that is the same staleness test the body scan uses.
///
/// What still rejects a script is what no flush can fix: `super`, classes and
/// object methods/getters/setters, `with`, destructuring patterns, a bare
/// `this`, and any `globalThis`-family identifier (a member access on it reaches
/// the real global object). `declared` is the script's declared-name set,
/// `certified` the global-blind function set (Cut 35 slice 3).
fn script_slots_allows(
    stmts: &[Stmt],
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
) -> bool {
    stmts
        .iter()
        .all(|stmt| script_slots_stmt_allows(stmt, declared, certified))
}

fn script_slots_stmt_allows(
    stmt: &Stmt,
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
) -> bool {
    match &stmt.kind {
        StmtKind::Block(block) => script_slots_allows(&block.stmts, declared, certified),
        StmtKind::Empty | StmtKind::Debugger | StmtKind::Break(_) | StmtKind::Continue(_) => true,
        StmtKind::Expr(expr) => script_slots_expr_allows(expr, declared, certified),
        StmtKind::VarDecl { decls, .. } => decls.iter().all(|decl| {
            // A destructuring pattern resolves through the environment
            // machinery, bypassing the frame slots — such a script must stay
            // on the global path.
            matches!(&decl.pattern, BindingPattern::Ident(_))
                && decl
                    .init
                    .as_ref()
                    .is_none_or(|init| script_slots_expr_allows(init, declared, certified))
        }),
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            script_slots_expr_allows(test, declared, certified)
                && script_slots_stmt_allows(consequent, declared, certified)
                && alternate
                    .as_deref()
                    .is_none_or(|stmt| script_slots_stmt_allows(stmt, declared, certified))
        }
        StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
            script_slots_expr_allows(test, declared, certified)
                && script_slots_stmt_allows(body, declared, certified)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            let init_ok = match init {
                None => true,
                Some(ForInit::Expr(expr)) => script_slots_expr_allows(expr, declared, certified),
                Some(ForInit::VarDecl { decls, .. }) => decls.iter().all(|decl| {
                    matches!(&decl.pattern, BindingPattern::Ident(_))
                        && decl
                            .init
                            .as_ref()
                            .is_none_or(|init| script_slots_expr_allows(init, declared, certified))
                }),
            };
            init_ok
                && test
                    .as_ref()
                    .is_none_or(|expr| script_slots_expr_allows(expr, declared, certified))
                && update
                    .as_ref()
                    .is_none_or(|expr| script_slots_expr_allows(expr, declared, certified))
                && script_slots_stmt_allows(body, declared, certified)
        }
        StmtKind::Return(expr) => expr
            .as_ref()
            .is_none_or(|expr| script_slots_expr_allows(expr, declared, certified)),
        StmtKind::Throw(expr) => script_slots_expr_allows(expr, declared, certified),
        StmtKind::Labeled { body, .. } => script_slots_stmt_allows(body, declared, certified),
        StmtKind::ForOf {
            left, right, body, ..
        } => {
            // The for-of head binds each element — an assignment (collected
            // by the prepass).
            matches!(
                left,
                ForBinding::VarDecl {
                    pattern: BindingPattern::Ident(_),
                    ..
                }
            ) && script_slots_expr_allows(right, declared, certified)
                && script_slots_stmt_allows(body, declared, certified)
        }
        StmtKind::ForIn { left, right, body } => {
            // A simple `var` ident head binds each key straight to the slot
            // (`ForOfBindLocal`), exactly like a for-of head; the enumeration
            // is VM-side (`ForInBegin`'s key snapshot). `k` is an assignment
            // (collected by the prepass) — the loop rewrites it every
            // iteration, so it must be flushed at a sync point and written
            // back by the epilogue.
            match left {
                ForBinding::VarDecl {
                    kind: VarDeclKind::Var,
                    pattern: BindingPattern::Ident(_),
                    init,
                    ..
                } => {
                    init.as_ref()
                        .is_none_or(|init| script_slots_expr_allows(init, declared, certified))
                        && script_slots_expr_allows(right, declared, certified)
                        && script_slots_stmt_allows(body, declared, certified)
                }
                _ => false,
            }
        }
        // Cut 35 slice 3: a certified (global-blind) top-level function
        // declaration cannot observe the slotified globals, so it no longer
        // disqualifies the frame path. An UNCERTIFIED one still does: its body
        // may observe them, and its value can escape into a property that an
        // operator or a member read invokes implicitly — never a sync point.
        StmtKind::FunctionDecl(function) => {
            function.name.is_some_and(|name| certified.contains(&name))
        }
        StmtKind::ClassDecl(_)
        | StmtKind::With { .. }
        | StmtKind::Try { .. }
        | StmtKind::Switch { .. }
        | StmtKind::UsingDecl { .. } => false,
    }
}

/// Whether an assignment target keeps the frame slots authoritative: a plain
/// identifier or a member reference does; a destructuring pattern binds by name
/// through the environment machinery.
fn script_assignment_target_allows(
    target: &Expr,
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
) -> bool {
    match &target.kind {
        ExprKind::Ident(_) | ExprKind::Member(_) => {
            script_slots_expr_allows(target, declared, certified)
        }
        ExprKind::Paren(inner) => script_assignment_target_allows(inner, declared, certified),
        _ => false,
    }
}

fn script_slots_expr_allows(
    expr: &Expr,
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
) -> bool {
    match &expr.kind {
        ExprKind::Ident(name) => {
            let text = crux::lookup(*name).to_string_lossy();
            !matches!(
                text.as_str(),
                "globalThis" | "global" | "window" | "self" | "top" | "parent" | "frames"
            )
        }
        // A closure is a value that can be invoked from anywhere, including an
        // operator's `valueOf` or a member read's getter — neither is a sync
        // point. It is therefore admitted only when it can never observe the
        // slots: a global-blind body (the same scan a certified top-level
        // function goes through). A class is out: its methods, statics and
        // computed keys are the same hazard one level out.
        ExprKind::Function(function) => certified_fn_allows(function, declared, certified),
        ExprKind::Arrow {
            is_async,
            params,
            body,
        } => certified_arrow_allows(*is_async, params, body, declared, certified),
        ExprKind::This | ExprKind::Super | ExprKind::Class(_) => false,
        ExprKind::Call(call) => {
            // A call is a SYNC POINT, not a bail: the compiler flushes the
            // slotified globals to the global object before it and reloads them
            // after (see `Compiler::emit_script_global_flush`), so a callee that
            // reads or writes a declared name sees the real binding. The callee
            // expression and the arguments must still be allowed — that is what
            // keeps `this`, `super`, classes and the rest out.
            script_slots_expr_allows(&call.callee, declared, certified)
                && call.args.iter().all(|arg| match arg {
                    Argument::Expr(e) | Argument::Spread(e) => {
                        script_slots_expr_allows(e, declared, certified)
                    }
                })
        }
        ExprKind::New(new) => {
            // A constructor is a sync point like a call (see the `Call` arm):
            // its body can read or write a declared name through the global
            // object.
            script_slots_expr_allows(&new.callee, declared, certified)
                && new.args.iter().all(|arg| match arg {
                    Argument::Expr(e) | Argument::Spread(e) => {
                        script_slots_expr_allows(e, declared, certified)
                    }
                })
        }
        ExprKind::Object(object) => object.props.iter().all(|prop| match prop {
            ObjectProperty::Method { .. }
            | ObjectProperty::Get { .. }
            | ObjectProperty::Set { .. } => false,
            ObjectProperty::Init { key, value, .. } => {
                let key_ok = match key {
                    PropertyName::Ident(_) | PropertyName::Str(_) | PropertyName::Number(_) => true,
                    PropertyName::Computed(key_expr) => {
                        script_slots_expr_allows(key_expr, declared, certified)
                    }
                };
                key_ok && script_slots_expr_allows(value, declared, certified)
            }
            ObjectProperty::Spread(expr) => script_slots_expr_allows(expr, declared, certified),
        }),
        ExprKind::Literal(_) => true,
        ExprKind::Array(array) => array.elements.iter().all(|element| match element {
            ArrayElement::Hole => true,
            ArrayElement::Expr(expr) | ArrayElement::Spread(expr) => {
                script_slots_expr_allows(expr, declared, certified)
            }
        }),
        ExprKind::Paren(inner) => script_slots_expr_allows(inner, declared, certified),
        ExprKind::Unary { operand, .. } => script_slots_expr_allows(operand, declared, certified),
        ExprKind::Update { target, .. } => script_slots_expr_allows(target, declared, certified),
        ExprKind::Binary { left, right, .. } => {
            script_slots_expr_allows(left, declared, certified)
                && script_slots_expr_allows(right, declared, certified)
        }
        ExprKind::Logical { left, right, .. } => {
            script_slots_expr_allows(left, declared, certified)
                && script_slots_expr_allows(right, declared, certified)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            script_slots_expr_allows(test, declared, certified)
                && script_slots_expr_allows(consequent, declared, certified)
                && script_slots_expr_allows(alternate, declared, certified)
        }
        ExprKind::Assign { target, value, .. } => {
            // A destructuring target binds by NAME through the pattern
            // machinery, which never touches the frame slots — the script's
            // copy of the bound name would go stale (and `collect_script_assigned`
            // does not see the pattern's names either). Ident/member targets
            // compile to slot/global steps.
            script_assignment_target_allows(target, declared, certified)
                && script_slots_expr_allows(value, declared, certified)
        }
        ExprKind::Member(member) => {
            // A member access through `this` is admitted only for a key that is
            // not a declared name: at script level (and in a plain call) `this`
            // IS the global object, whose property for a declared name is the
            // stale slot. Every other object is checked as usual — an alias to
            // the global object would have to come from a declared name or the
            // `globalThis` family, and both are rejected.
            let through_this = matches!(member.object.kind, ExprKind::This);
            let object_ok =
                through_this || script_slots_expr_allows(&member.object, declared, certified);
            let key_ok = match &member.property {
                MemberProperty::Name(name) if through_this => {
                    !declared.contains(name) || certified.contains(name)
                }
                MemberProperty::Computed(_) if through_this => false,
                MemberProperty::Computed(key) => script_slots_expr_allows(key, declared, certified),
                _ => true,
            };
            object_ok && key_ok
        }
        ExprKind::Template(template) => template
            .exprs
            .iter()
            .all(|expr| script_slots_expr_allows(expr, declared, certified)),
        ExprKind::Sequence(exprs) => exprs
            .iter()
            .all(|expr| script_slots_expr_allows(expr, declared, certified)),
        ExprKind::PrivateIn { .. }
        | ExprKind::TaggedTemplate { .. }
        | ExprKind::Yield { .. }
        | ExprKind::Await(_)
        | ExprKind::MetaProperty { .. }
        | ExprKind::ImportCall { .. } => false,
    }
}

/// Whether a call cannot observe the slotified globals, so it needs no
/// flush/reload: its callee is a certified (global-blind) top-level function, or
/// a var the analysis proved holds a certified value. Every other callee — a
/// member call (`console.log`, `arr.push`), an uncertified function, an
/// arbitrary expression — is a sync point.
fn script_call_is_certified(
    callee: &Expr,
    certified: &HashSet<crux::AtomId>,
    var_certs: &HashMap<crux::AtomId, bool>,
) -> bool {
    match &callee.kind {
        ExprKind::Ident(name) => {
            certified.contains(name) || var_certs.get(name).copied().unwrap_or(false)
        }
        _ => false,
    }
}

/// Record the name an assignment/update writes: an identifier target (or a
/// parenthesized identifier); member/array targets write properties, not
/// the object's binding.
fn record_assign_target(expr: &Expr, assigned: &mut HashSet<crux::AtomId>) {
    match &expr.kind {
        ExprKind::Ident(name) => {
            assigned.insert(*name);
        }
        ExprKind::Paren(inner) => record_assign_target(inner, assigned),
        _ => {}
    }
}

// ---- Cut 17: accumulator loop counter body scan ----

/// The identifier an assignment/update writes, unwrapping parentheses
/// (`(i) = 5` and `(i)++` update the covered reference).
fn acc_target_name(target: &Expr) -> Option<crux::AtomId> {
    match &target.kind {
        ExprKind::Ident(name) => Some(*name),
        ExprKind::Paren(inner) => acc_target_name(inner),
        _ => None,
    }
}

/// Whether an expression provably evaluates to a Number (Cut 35 slice 22):
/// the accumulator-path loop counter lives in an `f64` field, so every
/// value that enters it must be a Number. A numeric literal qualifies, as
/// does `+expr` (it always yields a Number — or throws, and the throw
/// propagates before the store, never a BigInt), and `-expr` whose operand
/// is itself provably a Number (unary minus on a BigInt would yield a
/// BigInt). Everything else — idents, strings, calls, binary `+` (string
/// concat) — is rejected, falling back to the slot path.
fn expr_is_number(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Literal(syntax::ast::Literal::Number(_)) => true,
        ExprKind::Unary {
            op: UnaryOp::Plus, ..
        } => true,
        ExprKind::Unary {
            op: UnaryOp::Minus,
            operand,
        } => expr_is_number(operand),
        ExprKind::Paren(inner) => expr_is_number(inner),
        _ => false,
    }
}

/// Whether the loop init provably stores a Number into the counter binding
/// (Cut 35 slice 22): `FastLoopBind` moves the init into the f64
/// `loop_counter` field, so the init must be a Number. A missing init, an
/// expression head, or a `var` head that doesn't write the counter leaves
/// the slot's pre-loop value unknown. When multiple declarations bind the
/// counter, the last one's initializer wins (each initializer compiles in
/// order), so only it needs the Number check.
fn for_init_counter_number(init: Option<&ForInit>, name: crux::AtomId) -> bool {
    match init {
        Some(ForInit::VarDecl { decls, .. }) => decls
            .iter()
            .rev()
            .find(|decl| matches!(&decl.pattern, BindingPattern::Ident(n) if *n == name))
            .is_some_and(|decl| decl.init.as_ref().is_some_and(expr_is_number)),
        _ => false,
    }
}

/// Whether a statement subtree uses the loop counter safely for the
/// accumulator (see `Compiler::acc_body_safe`).
fn acc_stmt_safe(stmt: &Stmt, name: crux::AtomId) -> bool {
    match &stmt.kind {
        StmtKind::Block(block) => block.stmts.iter().all(|s| acc_stmt_safe(s, name)),
        StmtKind::Empty | StmtKind::Debugger | StmtKind::Break(_) | StmtKind::Continue(_) => true,
        StmtKind::Expr(expr) => acc_expr_safe(expr, name, true),
        StmtKind::VarDecl { decls, .. } => decls.iter().all(|decl| {
            // A declaration (or re-declaration) of the counter rebinds it
            // through the slot, which is stale mid-loop.
            !matches!(&decl.pattern, BindingPattern::Ident(n) if *n == name)
                && decl
                    .init
                    .as_ref()
                    .is_none_or(|init| acc_expr_safe(init, name, false))
        }),
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            acc_expr_safe(test, name, false)
                && acc_stmt_safe(consequent, name)
                && alternate.as_deref().is_none_or(|s| acc_stmt_safe(s, name))
        }
        StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
            acc_expr_safe(test, name, false) && acc_stmt_safe(body, name)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            let init_ok = match init {
                None => true,
                Some(ForInit::Expr(expr)) => acc_expr_safe(expr, name, false),
                Some(ForInit::VarDecl { decls, .. }) => decls.iter().all(|decl| {
                    !matches!(&decl.pattern, BindingPattern::Ident(n) if *n == name)
                        && decl
                            .init
                            .as_ref()
                            .is_none_or(|init| acc_expr_safe(init, name, false))
                }),
            };
            init_ok
                && test
                    .as_ref()
                    .is_none_or(|expr| acc_expr_safe(expr, name, false))
                && update
                    .as_ref()
                    .is_none_or(|expr| acc_expr_safe(expr, name, false))
                && acc_stmt_safe(body, name)
        }
        StmtKind::Return(expr) => expr
            .as_ref()
            .is_none_or(|expr| acc_expr_safe(expr, name, false)),
        StmtKind::Throw(expr) => acc_expr_safe(expr, name, false),
        StmtKind::Labeled { body, .. } => acc_stmt_safe(body, name),
        StmtKind::ForOf {
            left, right, body, ..
        } => {
            // A for-of head over the counter rebinds it per element.
            !matches!(
                left,
                ForBinding::VarDecl {
                    pattern: BindingPattern::Ident(n),
                    ..
                } if *n == name
            ) && acc_expr_safe(right, name, false)
                && acc_stmt_safe(body, name)
        }
        // Rejected by the certified-body/script scans before the accumulator
        // can fire (a slot counter implies a certified body); kept
        // exhaustive.
        StmtKind::FunctionDecl(_)
        | StmtKind::ClassDecl(_)
        | StmtKind::With { .. }
        | StmtKind::Try { .. }
        | StmtKind::ForIn { .. }
        | StmtKind::UsingDecl { .. } => false,
        // A switch is safe for the accumulator when it only reads the counter
        // and its cases are safe: an unlabeled `break` breaks the switch (not
        // the loop), and an unlabeled `continue` continues the loop, so the
        // late counter sync stays correct. A labeled transfer out of the loop
        // is rejected separately by `acc_body_label_transfers_inside`.
        StmtKind::Switch {
            discriminant,
            cases,
        } => {
            acc_expr_safe(discriminant, name, false)
                && cases.iter().all(|case| {
                    case.test
                        .as_ref()
                        .is_none_or(|test| acc_expr_safe(test, name, false))
                        && case.consequent.iter().all(|s| acc_stmt_safe(s, name))
                })
        }
    }
}

/// Whether every labeled `break`/`continue` in an accumulator-path loop body
/// targets a label declared INSIDE the body. The acc path keeps the counter
/// in the `loop_counter` field and syncs it back to the binding with a
/// single `FastLoopStore` at the loop's END step; a labeled transfer to a
/// label outside the body (the loop's own label or an enclosing label) jumps
/// past that step, leaving the binding with its pre-loop value — observable
/// after the transfer. Unlabeled transfers always target the innermost
/// breakable construct inside the body or the loop itself, so they land at
/// or before the end step and are safe. Nested function bodies are not
/// walked: their breaks/continues can never reach this loop (an early error
/// if they cross a function boundary).
fn acc_body_label_transfers_inside(body: &Stmt) -> bool {
    fn walk(stmt: &Stmt, enclosing: &HashSet<crux::AtomId>) -> bool {
        match &stmt.kind {
            StmtKind::Block(block) => block.stmts.iter().all(|s| walk(s, enclosing)),
            StmtKind::Labeled { label, body } => {
                let mut labels = enclosing.clone();
                labels.insert(*label);
                walk(body, &labels)
            }
            StmtKind::If {
                consequent,
                alternate,
                ..
            } => {
                walk(consequent, enclosing)
                    && alternate.as_deref().is_none_or(|s| walk(s, enclosing))
            }
            StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } => walk(body, enclosing),
            StmtKind::For { body, .. } | StmtKind::ForOf { body, .. } => walk(body, enclosing),
            StmtKind::Break(Some(label)) | StmtKind::Continue(Some(label)) => {
                enclosing.contains(label)
            }
            StmtKind::Break(None) | StmtKind::Continue(None) => true,
            // Function/class declarations and the remaining statement kinds
            // hold no transfers that can reach this loop (or are rejected
            // from acc bodies by `acc_stmt_safe` anyway), so they are safe.
            _ => true,
        }
    }
    walk(body, &HashSet::new())
}

/// Whether an expression subtree uses the loop counter safely for the
/// accumulator. `statement` marks the expression's position: a simple
/// `counter = expr` or `counter++`/`counter--` is allowed only as a
/// statement (the loop protocol discards its value; in value position the
/// compiled `PopAcc`/`IncAcc` would not produce the expression's result).
fn acc_expr_safe(expr: &Expr, name: crux::AtomId, statement: bool) -> bool {
    match &expr.kind {
        // A read of the counter is always safe (any expression position).
        ExprKind::Ident(_) => true,
        ExprKind::Paren(inner) => acc_expr_safe(inner, name, statement),
        ExprKind::Assign {
            target, value, op, ..
        } => {
            let target_ok = match acc_target_name(target) {
                Some(target_name) => {
                    target_name != name
                        || (statement
                            && *op == AssignOp::Assign
                            // Cut 35 slice 22: the acc-path counter lives
                            // in an f64 field, so a statement-position
                            // `counter = expr` may enter the field only with
                            // a provably-Number expression (a String/BigInt
                            // result would corrupt the raw counter — those
                            // loops fall back to the slot path).
                            && expr_is_number(value))
                }
                None => true,
            };
            target_ok && acc_expr_safe(target, name, false) && acc_expr_safe(value, name, false)
        }
        ExprKind::Update { target, .. } => {
            let target_ok = match acc_target_name(target) {
                Some(target_name) => target_name != name || statement,
                None => true,
            };
            target_ok && acc_expr_safe(target, name, false)
        }
        ExprKind::Array(array) => array.elements.iter().all(|element| match element {
            ArrayElement::Hole => true,
            ArrayElement::Expr(e) | ArrayElement::Spread(e) => acc_expr_safe(e, name, false),
        }),
        ExprKind::Object(object) => object.props.iter().all(|prop| match prop {
            ObjectProperty::Method { .. }
            | ObjectProperty::Get { .. }
            | ObjectProperty::Set { .. } => false,
            ObjectProperty::Init { key, value, .. } => {
                let key_ok = match key {
                    PropertyName::Ident(_) | PropertyName::Str(_) | PropertyName::Number(_) => true,
                    PropertyName::Computed(key_expr) => acc_expr_safe(key_expr, name, false),
                };
                key_ok && acc_expr_safe(value, name, false)
            }
            ObjectProperty::Spread(e) => acc_expr_safe(e, name, false),
        }),
        ExprKind::Literal(_) => true,
        ExprKind::Unary { operand, .. } => acc_expr_safe(operand, name, false),
        ExprKind::Binary { left, right, .. } => {
            acc_expr_safe(left, name, false) && acc_expr_safe(right, name, false)
        }
        ExprKind::Logical { left, right, .. } => {
            acc_expr_safe(left, name, false) && acc_expr_safe(right, name, false)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            acc_expr_safe(test, name, false)
                && acc_expr_safe(consequent, name, false)
                && acc_expr_safe(alternate, name, false)
        }
        ExprKind::Member(member) => {
            let object_ok = acc_expr_safe(&member.object, name, false);
            let key_ok = match &member.property {
                MemberProperty::Computed(key) => acc_expr_safe(key, name, false),
                _ => true,
            };
            object_ok && key_ok
        }
        ExprKind::Call(call) => {
            acc_expr_safe(&call.callee, name, false)
                && call.args.iter().all(|arg| match arg {
                    Argument::Expr(e) | Argument::Spread(e) => acc_expr_safe(e, name, false),
                })
        }
        ExprKind::New(new) => {
            acc_expr_safe(&new.callee, name, false)
                && new.args.iter().all(|arg| match arg {
                    Argument::Expr(e) | Argument::Spread(e) => acc_expr_safe(e, name, false),
                })
        }
        ExprKind::Template(template) => {
            template.exprs.iter().all(|e| acc_expr_safe(e, name, false))
        }
        ExprKind::Sequence(exprs) => exprs.iter().all(|e| acc_expr_safe(e, name, false)),
        ExprKind::This
        | ExprKind::Super
        | ExprKind::Function(_)
        | ExprKind::Arrow { .. }
        | ExprKind::Class(_)
        | ExprKind::PrivateIn { .. }
        | ExprKind::TaggedTemplate { .. }
        | ExprKind::Yield { .. }
        | ExprKind::Await(_)
        | ExprKind::MetaProperty { .. }
        | ExprKind::ImportCall { .. } => false,
    }
}

fn script_scan_allows(stmts: &[Stmt], catch_params: &mut Vec<crux::AtomId>) -> bool {
    stmts
        .iter()
        .all(|stmt| script_stmt_allows(stmt, catch_params))
}

fn script_stmt_allows(stmt: &Stmt, catch_params: &mut Vec<crux::AtomId>) -> bool {
    match &stmt.kind {
        StmtKind::Block(block) => script_scan_allows(&block.stmts, catch_params),
        StmtKind::Empty | StmtKind::Debugger | StmtKind::Break(_) | StmtKind::Continue(_) => true,
        StmtKind::Expr(expr) => script_expr_allows(expr),
        StmtKind::VarDecl { kind, decls } => {
            *kind == VarDeclKind::Var
                && decls
                    .iter()
                    .all(|decl| decl.init.as_ref().is_none_or(script_expr_allows))
        }
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            script_expr_allows(test)
                && script_stmt_allows(consequent, catch_params)
                && alternate
                    .as_deref()
                    .is_none_or(|stmt| script_stmt_allows(stmt, catch_params))
        }
        StmtKind::While { test, body } | StmtKind::DoWhile { body, test } => {
            script_expr_allows(test) && script_stmt_allows(body, catch_params)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            let init_ok = match init {
                None => true,
                Some(ForInit::Expr(expr)) => script_expr_allows(expr),
                Some(ForInit::VarDecl { kind, decls }) => {
                    *kind == VarDeclKind::Var
                        && decls
                            .iter()
                            .all(|decl| decl.init.as_ref().is_none_or(script_expr_allows))
                }
            };
            init_ok
                && test.as_ref().is_none_or(script_expr_allows)
                && update.as_ref().is_none_or(script_expr_allows)
                && script_stmt_allows(body, catch_params)
        }
        StmtKind::Return(expr) => expr.as_ref().is_none_or(script_expr_allows),
        StmtKind::Throw(expr) => script_expr_allows(expr),
        StmtKind::Labeled { body, .. } => script_stmt_allows(body, catch_params),
        StmtKind::FunctionDecl(_) | StmtKind::ClassDecl(_) => true,
        // A `try` is transparent to the fast path like any other block: its
        // `var`s hoist to the script scope and its block envs hold no
        // top-level name. The one resolution hazard is the catch PARAMETER,
        // which `CatchBind` binds at runtime in its own env: a parameter name
        // that is also a declared top-level name would resolve to the global
        // object through the fast path instead of to the parameter, so the
        // name is collected here and `analyze_script_scope` refuses the
        // script. A destructuring parameter has no single name to compare and
        // keeps the conservative refusal.
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            let mut ok = script_scan_allows(&block.stmts, catch_params);
            if let Some(handler) = handler {
                ok = ok
                    && match &handler.param {
                        None => true,
                        Some(BindingPattern::Ident(name)) => {
                            catch_params.push(*name);
                            true
                        }
                        Some(BindingPattern::Object(_) | BindingPattern::Array(_)) => false,
                    };
                ok = ok && script_scan_allows(&handler.body.stmts, catch_params);
            }
            ok && finalizer
                .as_ref()
                .is_none_or(|block| script_scan_allows(&block.stmts, catch_params))
        }
        // `with` re-resolves every name against an object env; a `switch` case
        // can hold lexical declarations; `using` is lexical. All fall back to
        // the env path.
        StmtKind::With { .. } | StmtKind::Switch { .. } | StmtKind::UsingDecl { .. } => false,
        // A `for-of` with a simple `var` ident head binds via the global
        // cell / frame slot (`ForOfBindGlobal`/`ForOfBindLocal`) with no
        // per-iteration environment — the iterator protocol, the per-step
        // length/element re-read, and the close machinery are all VM-side
        // — so the loop stays on the fast-script path. A lexical head
        // (per-iteration environments), a destructuring head, or a body
        // with env-path statements keeps the whole script on the env path.
        StmtKind::ForOf {
            left, right, body, ..
        } => {
            matches!(
                left,
                ForBinding::VarDecl {
                    kind: VarDeclKind::Var,
                    pattern: BindingPattern::Ident(_),
                    ..
                }
            ) && script_expr_allows(right)
                && script_stmt_allows(body, catch_params)
        }
        // A `for-in` with a simple `var` ident head binds via the frame slot /
        // global cell like a `for-of` head — the enumeration and the per-step
        // key snapshot are VM-side — so it no longer drops the script's frame.
        // A lexical head (per-iteration environments), a destructuring head, or
        // a body with env-path statements keeps the whole script on the env
        // path.
        StmtKind::ForIn { left, right, body } => match left {
            ForBinding::VarDecl {
                kind: VarDeclKind::Var,
                pattern: BindingPattern::Ident(_),
                init,
                ..
            } => {
                init.as_ref().is_none_or(script_expr_allows)
                    && script_expr_allows(right)
                    && script_stmt_allows(body, catch_params)
            }
            _ => false,
        },
    }
}

fn script_expr_allows(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Literal(_)
        | ExprKind::Ident(_)
        | ExprKind::This
        | ExprKind::Function(_)
        | ExprKind::Arrow { .. }
        | ExprKind::Class(_)
        | ExprKind::Array(_)
        | ExprKind::Object(_) => true,
        ExprKind::Paren(inner) => script_expr_allows(inner),
        ExprKind::Unary { operand, .. } => script_expr_allows(operand),
        ExprKind::Update { target, .. } => script_expr_allows(target),
        ExprKind::Binary { left, right, .. } => {
            script_expr_allows(left) && script_expr_allows(right)
        }
        ExprKind::Logical { left, right, .. } => {
            script_expr_allows(left) && script_expr_allows(right)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            script_expr_allows(test)
                && script_expr_allows(consequent)
                && script_expr_allows(alternate)
        }
        ExprKind::Assign { target, value, .. } => {
            script_expr_allows(target) && script_expr_allows(value)
        }
        ExprKind::Member(member) => {
            if matches!(member.property, MemberProperty::Private(_)) {
                return false;
            }
            script_expr_allows(&member.object)
                && match &member.property {
                    MemberProperty::Computed(key) => script_expr_allows(key),
                    _ => true,
                }
        }
        ExprKind::Call(call) => {
            // A direct `eval` call can see and change the script's
            // resolution; bail conservatively (matches the fast-body
            // certification).
            if matches!(&call.callee.kind, ExprKind::Ident(id)
                if crux::lookup(*id) == JsString::from_utf8("eval"))
            {
                return false;
            }
            script_expr_allows(&call.callee)
                && call.args.iter().all(|arg| match arg {
                    Argument::Expr(expr) => script_expr_allows(expr),
                    Argument::Spread(expr) => script_expr_allows(expr),
                })
        }
        ExprKind::New(new) => {
            script_expr_allows(&new.callee)
                && new.args.iter().all(|arg| match arg {
                    Argument::Expr(expr) => script_expr_allows(expr),
                    Argument::Spread(expr) => script_expr_allows(expr),
                })
        }
        ExprKind::Template(template) => template.exprs.iter().all(script_expr_allows),
        ExprKind::TaggedTemplate { tag, quasi } => {
            script_expr_allows(tag) && quasi.exprs.iter().all(script_expr_allows)
        }
        ExprKind::Sequence(exprs) => exprs.iter().all(script_expr_allows),
        ExprKind::MetaProperty { .. } => true,
        ExprKind::ImportCall { .. } => true,
        ExprKind::PrivateIn { .. } => false,
        ExprKind::Super => false,
        ExprKind::Yield { .. } | ExprKind::Await(_) => false,
    }
}

#[cfg(test)]
mod loop_shape_tests {
    use super::*;

    fn stencil_inner() -> Vec<Step> {
        vec![
            Step::LoadLocal { slot: 0 },
            Step::LoadLocal { slot: 1 },
            Step::GetMemberComputed,
            Step::LoadLocal { slot: 2 },
            Step::Binary(BinaryOp::Mul),
            Step::Binary(BinaryOp::Add),
            Step::AssignMemberComputed {
                op: AssignOp::Assign,
            },
            Step::UpdateLocal {
                slot: 1,
                op: UpdateOp::Increment,
                prefix: false,
            },
        ]
    }

    fn loop_with(inner: Vec<Step>, header_slot: usize) -> Vec<Step> {
        let start = 0usize;
        let mut steps = vec![Step::LoadLocal { slot: header_slot }];
        steps.extend(inner);
        steps.push(Step::Jump(start));
        steps
    }

    fn nested_loop(inner: Vec<Step>) -> Vec<Step> {
        let mut steps = vec![Step::LoadLocal { slot: 0 }];
        let inner_start = steps.len();
        steps.push(Step::LoadLocal { slot: 1 });
        steps.extend(inner);
        steps.push(Step::Jump(inner_start));
        steps.push(Step::Jump(0));
        steps
    }

    #[test]
    fn a_fused_loop_head_and_its_run_body_are_one_loop() {
        let steps = vec![
            Step::RunRegBody { ops: Box::new([]) },
            Step::FastLoopHead {
                var: FastLoopVar::Counter,
                op: BinaryOp::LessThan,
                limit: RelLimit::Imm(10.0),
                inc: UpdateOp::Increment,
                body_start: 0,
                after: 2,
            },
        ];
        let shape = body_loop_shape(&steps);
        assert_eq!(shape.count, 1);
        assert_eq!(shape.max_depth, 1);
        assert!(!body_opt_beneficial(&steps));
    }

    #[test]
    fn sequential_loops_count_two_but_do_not_nest() {
        let mut steps = loop_with(stencil_inner(), 0);
        let second_start = steps.len();
        steps.push(Step::LoadLocal { slot: 0 });
        steps.extend(stencil_inner());
        steps.push(Step::Jump(second_start));
        let shape = body_loop_shape(&steps);
        assert_eq!(shape.count, 2);
        assert_eq!(shape.max_depth, 1);
        assert!(!body_opt_beneficial(&steps));
    }

    #[test]
    fn nested_loops_report_depth_and_numeric_stencil_benefit() {
        let steps = nested_loop(stencil_inner());
        let shape = body_loop_shape(&steps);
        assert_eq!(shape.count, 2);
        assert_eq!(shape.max_depth, 2);
        assert!(body_opt_beneficial(&steps));
    }

    #[test]
    fn a_fused_fast_loop_inside_an_outer_loop_is_nested() {
        let ops: Box<[LeafOp]> = vec![
            LeafOp::LoadReg {
                slot: 1,
                tdz: false,
            },
            LeafOp::LoadReg {
                slot: 2,
                tdz: false,
            },
            LeafOp::GetMemberComputed {
                key: RegOperand::Reg {
                    slot: 2,
                    tdz: false,
                },
            },
            LeafOp::BinStoreReg {
                op: BinaryOp::Mul,
                slot: 1,
            },
            LeafOp::BinStoreReg {
                op: BinaryOp::Add,
                slot: 1,
            },
            LeafOp::StoreMemberComputed {
                key: RegOperand::Reg {
                    slot: 2,
                    tdz: false,
                },
                value: RegOperand::Reg {
                    slot: 1,
                    tdz: false,
                },
            },
        ]
        .into_boxed_slice();
        let steps = vec![
            Step::LoadLocal { slot: 0 },
            Step::RunRegBody { ops },
            Step::FastLoopHead {
                var: FastLoopVar::Counter,
                op: BinaryOp::LessThan,
                limit: RelLimit::Imm(10.0),
                inc: UpdateOp::Increment,
                body_start: 1,
                after: 3,
            },
            Step::Jump(0),
        ];
        let shape = body_loop_shape(&steps);
        assert_eq!(shape.count, 2);
        assert_eq!(shape.max_depth, 2);
        assert!(body_opt_beneficial(&steps));
    }

    #[test]
    fn a_call_outside_the_inner_loop_still_benefits() {
        let mut steps = vec![Step::LoadLocal { slot: 0 }];
        let inner_start = steps.len();
        steps.push(Step::LoadLocal { slot: 1 });
        steps.extend(stencil_inner());
        steps.push(Step::Jump(inner_start));
        steps.push(Step::CallFast {
            argc: 2,
            direct_eval: false,
            span: crux::Span::empty(0),
        });
        steps.push(Step::Jump(0));
        assert!(body_opt_beneficial(&steps));
    }

    #[test]
    fn calls_constructs_literals_and_suspensions_inside_the_inner_loop_disqualify() {
        let blockers = vec![
            Step::CallFast {
                argc: 0,
                direct_eval: false,
                span: crux::Span::empty(0),
            },
            Step::Construct {
                span: crux::Span::empty(0),
            },
            Step::ArrayBegin,
            Step::ObjectBegin,
            Step::ImportCall {
                has_options: false,
                phase: syntax::ast::ImportPhase::Import,
            },
            Step::CreateArguments {
                slot: 0,
                mapped: None,
            },
            Step::Await {
                span: crux::Span::empty(0),
            },
            Step::Yield { delegate: false },
            Step::TemplateSub,
            Step::TemplateJoin {
                quasis: Vec::new().into_boxed_slice(),
            },
            Step::ArgsBase,
            Step::DestructureRest,
        ];
        for blocker in blockers {
            let mut inner = stencil_inner();
            inner.push(blocker);
            let steps = nested_loop(inner);
            assert!(!body_opt_beneficial(&steps));
        }
    }

    #[test]
    fn member_name_heavy_inner_loops_are_not_stencil_shaped() {
        let name = crux::intern_utf8("x");
        let mut inner = stencil_inner();
        for _ in 0..6 {
            inner.push(Step::GetMemberName { name });
        }
        let steps = nested_loop(inner);
        assert!(!body_opt_beneficial(&steps));
    }

    #[test]
    fn multiple_back_edges_to_one_header_are_one_loop() {
        let steps = vec![
            Step::LoadLocal { slot: 0 },
            Step::LoadLocal { slot: 1 },
            Step::Jump(0),
            Step::Jump(0),
        ];
        let shape = body_loop_shape(&steps);
        assert_eq!(shape.count, 1);
        assert_eq!(shape.max_depth, 1);
        assert_eq!(
            shape.spans[0],
            LoopSpan {
                start: 0,
                end: 3,
                depth: 1,
            }
        );
    }

    #[test]
    fn for_in_and_for_of_back_edges_are_loops() {
        let for_of = vec![
            Step::LoadLocal { slot: 0 },
            Step::ForOfBegin {
                top: 0,
                end: 2,
                cursor: (0, 1),
            },
            Step::ForOfNextBindLocal {
                slot: 2,
                done: 2,
                back: 0,
                cursor: (0, 1),
            },
        ];
        let shape = body_loop_shape(&for_of);
        assert_eq!(shape.count, 1);
        assert_eq!(shape.max_depth, 1);
        assert_eq!(
            shape.spans[0],
            LoopSpan {
                start: 0,
                end: 2,
                depth: 1,
            }
        );
        let for_in = vec![
            Step::LoadLocal { slot: 0 },
            Step::ForInBegin { top: 0, end: 2 },
            Step::ForInNext { done: 2, back: 0 },
        ];
        let shape = body_loop_shape(&for_in);
        assert_eq!(shape.count, 1);
        assert_eq!(shape.max_depth, 1);
        assert_eq!(
            shape.spans[0],
            LoopSpan {
                start: 0,
                end: 2,
                depth: 1,
            }
        );
    }

    #[test]
    fn an_orphan_run_reg_body_is_one_loop() {
        let steps = vec![
            Step::LoadLocal { slot: 0 },
            Step::RunRegBody { ops: Box::new([]) },
        ];
        let shape = body_loop_shape(&steps);
        assert_eq!(shape.count, 1);
        assert_eq!(shape.max_depth, 1);
        assert_eq!(
            shape.spans[0],
            LoopSpan {
                start: 1,
                end: 1,
                depth: 1,
            }
        );
    }

    #[test]
    fn depth_two_with_a_non_stencil_inner_span_is_not_beneficial() {
        let steps = nested_loop(vec![
            Step::LoadLocal { slot: 0 },
            Step::GetMemberComputed,
            Step::AssignMemberComputed {
                op: AssignOp::Assign,
            },
        ]);
        let shape = body_loop_shape(&steps);
        assert_eq!(shape.count, 2);
        assert_eq!(shape.max_depth, 2);
        assert_eq!(shape.inner_spans().count(), 1);
        assert!(!body_opt_beneficial(&steps));
    }

    #[test]
    fn malformed_loop_bounds_do_not_panic() {
        let steps = vec![
            Step::LoadLocal { slot: 0 },
            Step::FastLoopHead {
                var: FastLoopVar::Counter,
                op: BinaryOp::LessThan,
                limit: RelLimit::Imm(10.0),
                inc: UpdateOp::Increment,
                body_start: usize::MAX,
                after: usize::MAX,
            },
        ];
        let shape = body_loop_shape(&steps);
        assert!(
            shape
                .spans
                .iter()
                .all(|span| span.start <= span.end && span.end < steps.len())
        );
        assert!(!body_opt_beneficial(&steps));
        assert!(!span_is_numeric_stencil(&steps, 0, usize::MAX));
        assert!(!span_is_numeric_stencil(&steps, 1, 0));
    }

    #[test]
    fn compound_arithmetic_steps_count_toward_stencil_arithmetic() {
        let inner = vec![
            Step::GetMemberComputed,
            Step::AssignMemberComputed {
                op: AssignOp::AddAssign,
            },
            Step::GetMemberComputed,
            Step::AssignMemberComputed {
                op: AssignOp::MulAssign,
            },
            Step::LoadLocal { slot: 0 },
            Step::LoadLocal { slot: 1 },
        ];
        let steps = nested_loop(inner);
        assert!(body_opt_beneficial(&steps));

        let inner = vec![
            Step::GetMemberComputed,
            Step::FusedCompoundLocal {
                slot: 0,
                op: BinaryOp::Add,
                rhs: CompoundRhs::Imm(1.0),
            },
            Step::GetMemberComputed,
            Step::FusedCompoundLocal {
                slot: 1,
                op: BinaryOp::Mul,
                rhs: CompoundRhs::Imm(2.0),
            },
        ];
        let steps = nested_loop(inner);
        assert!(body_opt_beneficial(&steps));

        let ops: Box<[LeafOp]> = vec![
            LeafOp::GetMemberComputed {
                key: RegOperand::Counter,
            },
            LeafOp::CompoundMemberComputedLocal {
                object_slot: 0,
                key: RegOperand::Counter,
                op: AssignOp::AddAssign,
                rhs: RegOperand::Counter,
            },
            LeafOp::GetMemberComputed {
                key: RegOperand::Counter,
            },
            LeafOp::CompoundMemberComputedLocal {
                object_slot: 1,
                key: RegOperand::Counter,
                op: AssignOp::MulAssign,
                rhs: RegOperand::Counter,
            },
            LeafOp::UpdateMemberComputedLocal {
                object_slot: 0,
                key: RegOperand::Counter,
                op: UpdateOp::Increment,
            },
        ]
        .into_boxed_slice();
        let steps = nested_loop(vec![Step::RunRegBody { ops }]);
        assert!(body_opt_beneficial(&steps));
    }

    #[test]
    fn a_self_tail_call_alone_is_one_loop_from_entry() {
        let steps = vec![Step::Push(Value::Undefined), Step::TailCallSelf { argc: 1 }];
        let shape = body_loop_shape(&steps);
        assert_eq!(shape.count, 1);
        assert_eq!(shape.max_depth, 1);
        assert_eq!(
            shape.spans[0],
            LoopSpan {
                start: 0,
                end: 1,
                depth: 1,
            }
        );
    }

    #[test]
    fn a_self_tail_call_with_a_normal_loop_wraps_from_entry() {
        let steps = vec![
            Step::LoadLocal { slot: 0 },
            Step::LoadLocal { slot: 1 },
            Step::LoadLocal { slot: 2 },
            Step::Jump(1),
            Step::TailCallSelf { argc: 0 },
        ];
        let shape = body_loop_shape(&steps);
        assert_eq!(shape.count, 2);
        assert_eq!(shape.max_depth, 2);
        assert!(shape.spans.contains(&LoopSpan {
            start: 0,
            end: 4,
            depth: 1,
        }));
        assert!(shape.spans.contains(&LoopSpan {
            start: 1,
            end: 3,
            depth: 2,
        }));
    }
}
