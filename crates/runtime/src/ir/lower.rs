//! De-fusion: translate a compiled [`Step`] body into the core [`isa`]
//! instruction set.
//!
//! The engine's `Step` stream is the optimized form: many instructions are
//! fused combinations of the core operations. This pass expands each `Step`
//! back into core ops that reproduce its interpreter arm, keeping the machine
//! model the VM uses — a value stack, an optional accumulator, frame slots and
//! capture-context slots — and the same pool/side-table indices where the
//! core op documents one.
//!
//! # Two-pass labels
//!
//! A core jump stores a signed relative displacement, but a `Step` jump carries
//! an absolute step index. The pass emits a placeholder with the right opcode,
//! records `(instruction, target-step)`, and patches every placeholder with
//! [`Inst::with_jump`] once the step-to-instruction map is known. A target may
//! be `steps.len()` (the body's end).
//!
//! # Operand conventions the core interpreter must match
//!
//! `isa.rs` defines the field widths but leaves several family encodings open.
//! This pass fixes them as follows:
//!
//! - `Unary`/`Binary`/`Compare` `a` = the `syntax::ast` op discriminant.
//! - `IncDec` `a` = `update_op | (prefix << 1)`; `b` = frame slot.
//! - `IncLocal` `a` = 1 increment / 0 decrement; `b` = frame slot. It is
//!   stack-neutral; `IncDec` (same `a` layout) pushes the old value for a
//!   postfix form and the new value for a prefix form.
//! - `Compare` `a` = comparison; it pops two values and pushes a boolean, which
//!   the `JumpIf*` family consumes from the top of the stack.
//! - `LoadContext`/`StoreContext`/`LoadPerIteration`/`StorePerIteration`
//!   `a` = depth, `b` = slot.
//! - `Delete` `a` = 0 ident / 1 member / 2 super; `b` = atom or `NONE_B`.
//! - `Typeof` `a` = 0 top / 1 ident; `b` = atom or `NONE_B`.
//! - `GetMember`/`SetMember`/`GetSuper`/`SetSuper` `a` = 1 when the key is
//!   computed, else 0; `b` = atom id or `NONE_B`. The compound/update reads add
//!   `a` = 2 for the keep form (the converted key stays for the write), and
//!   `GetSuper` `a` = 3 is the keep form while `a` = 2 recomputes the base from
//!   the running method (`GetSuperKeyComputed`, which pops only the key).
//! - `Completion` `a` = set 0 / reset 1 / normalize 2 / save 3 / restore 4 /
//!   list-begin 5 / list-end 6; `imm` = handler index for save/restore.
//! - `Destructure` `a` = begin 0 / next 1 / rest 2 / close 3 / undef 6 /
//!   object-coercible 7 / object-key 8 / object-key-computed 9 /
//!   object-key-store 10 / object-key-get 11 / object-rest 12 / object-end 13 /
//!   pattern 14 / decl-init 15; `imm` addresses the side table the case names
//!   (and is a jump target for undef).
//! - `Class` `a` = begin 0 / heritage 1 / key 2 / finish 3.
//! - `Switch` `a` = discriminant 0 / test 1; `imm` = case target for test.
//! - `Yield` `a` = delegate flag.
//! - `ArgsSpread` `a` = 0 begins an argument build (pushes the stack base onto
//!   `args_base_stack`); `a` = 1 spreads the top of the stack. The call-family
//!   vector forms take `a = `[`NONE_A`] and read the argument count from that
//!   base.
//! - `ForInBegin`/`ForOfBegin`: `b` = top, `imm` = end (absolute instruction
//!   indices).
//! - `ForInNext`/`ForOfNext`: `b` = done, `imm` = back (absolute indices).
//!   `ForOfNext` reads a bind slot from `a` when `a != 0xFF`; 0xFF means the
//!   element stays on the value stack.
//! - `ForInBind`/`ForOfBind`: `a` = 0 local (`b` = slot), 1 global (`imm` =
//!   atom), 2 pattern (`imm` = `for_bindings` index).
//! - `ObjectKey` `a` = attributes: bit 0 computed, bit 1 set-name, bit 2
//!   shorthand; `imm` = atom id (unused when computed).
//! - `NewObject` `a` = 0 incremental (`imm = NONE`), 1 whole-literal
//!   fast-create (`imm` = name slice), 4 arguments object (`b` = slot, `imm` =
//!   mapped-formal name slice).
//! - `NewArray` `a` = 0 starts the incremental (hole-bearing) form; `a` = 1 is
//!   the fused fast create with `imm` = element count.
//!
//! Atom operands ride in `imm`, which is 32-bit: the interner is process-global
//! and grows past `u16::MAX`. Slot operands stay narrow (`u16`/`u8`); a payload
//! that does not fit, or a core op that does not exist for a `Step`, lowers to
//! [`Op::Trap`]. The notable families are named at the arm that emits the trap.
//!
//! # Storage
//!
//! [`lower_body`] builds a [`CoreBody`]: the instruction stream plus the pools
//! its operands index. Literals (`Push`, `PushStr`, `BinaryImm` and the
//! `JumpIf*Imm` family) are interned into `consts`, seeded with the source
//! body's pool so an existing `PushConst` index stays valid. Family payloads
//! live in [`SideTables`] and are addressed as follows:
//!
//! - `CreateClosure`/`CreateArrow` `imm`: a closure site (also used for the
//!   object method/accessor and `FunctionDeclInit` sites).
//! - `EnterBlock` `imm`: a declaration site; `Class` `imm`: a class declaration
//!   site (`a` selects begin/heritage/key/finish).
//! - `PerIteration` `imm`: a name list; `a` selects each-iteration (0),
//!   first-entry (1) or TDZ-entry (2).
//! - `Destructure` `imm`: a pattern, property key or excluded key set, selected
//!   by `a` (`imm` is a jump target only for the undef case).
//! - `NewRegExp`/`TemplateJoin`/`TaggedTemplate` `imm`: the regexp, quasi or
//!   tagged-template site. `NewObject` `a`/`imm`: see the operand list above.
//! - `Call`/`TailCall` `imm` = 1 for a direct eval; `TaggedTemplate` `imm` = a
//!   site index and `a` = the substitution count. The vector forms take
//!   `a = `[`NONE_A`] and read the count from `args_base_stack`.
//! - `LoadGlobal`/`StoreGlobal` `a` = 1: a `global_pairs` flush/reload list in
//!   `imm`. `CallSlot`/`CallGlobal` `imm`: an `arg_slot_lists` index.
//! - `JumpIfFalse` `a` = 1/2: a member/global hoist guard in `b`, jumping to
//!   `target` when the guard misses. `JumpIfCompare` `b`: a `rel_limits` index;
//!   `Binary` `b` = [`NONE_B`]: the right operand is `compound_rhs[imm]`.
//!
//! The register lane is lowered, not trapped: a `RunRegBody` step becomes one
//! `Op::RunRegBody` addressing its leaf program in `reg_bodies`, and a fused loop
//! head becomes one `Op::FastLoopHead` addressing its `loop_heads` entry. The
//! accumulator counter forms lower too: `PushAcc`/`PopAcc`/`IncAcc`/`DecAcc`
//! become the same-named ops, `FastLoopBind`/`FastLoopStore` address a
//! `loop_vars` entry (with the optional `loop_num` slot in `b`), and the counter
//! compound RHS rides in `compound_rhs` like every other RHS shape. The
//! reference machinery (the member/super update forms and the pre-resolved
//! reference steps), private reference targets, the implicit-callee self-tail-call
//! forms, and any logical-assign shape the op set cannot express remain
//! [`Op::Trap`].
#![allow(dead_code)]

use crux::handle::Handle;
use crux::value::Value;
use syntax::ast::{AssignOp, BinaryOp, UpdateOp};

use super::core_body::{
    ClosureSite, CoreBody, DeclSite, GlobalGuard, LoopHead, MemberGuard, SideTables, YieldStarSite,
    count_loop_sites, handler_carrier,
};
use super::isa::{CALL_APPLY, CALL_CALL, CALL_DIRECT_EVAL, Inst, NONE, NONE_A, NONE_B, Op};
use super::{ApplyKind, CatchHandler, CompiledBody, FastLoopVar, Handler, RelLimit, Step};

const COMPLETION_SET: u8 = 0;
const COMPLETION_RESET: u8 = 1;
const COMPLETION_NORMALIZE: u8 = 2;
const COMPLETION_SAVE: u8 = 3;
const COMPLETION_RESTORE: u8 = 4;
const COMPLETION_LIST_BEGIN: u8 = 5;
const COMPLETION_LIST_END: u8 = 6;

const DESTRUCTURE_BEGIN: u8 = 0;
const DESTRUCTURE_NEXT: u8 = 1;
const DESTRUCTURE_REST: u8 = 2;
const DESTRUCTURE_CLOSE: u8 = 3;
const DESTRUCTURE_UNDEF: u8 = 6;
const DESTRUCTURE_OBJ_COERCIBLE: u8 = 7;
const DESTRUCTURE_OBJ_KEY_COMPUTED: u8 = 9;
const DESTRUCTURE_OBJ_KEY_STORE: u8 = 10;
const DESTRUCTURE_OBJ_KEY_GET: u8 = 11;
const DESTRUCTURE_OBJ_END: u8 = 13;

const CLASS_BEGIN: u8 = 0;
const CLASS_HERITAGE: u8 = 1;
const CLASS_KEY: u8 = 2;
const CLASS_FINISH: u8 = 3;

const SWITCH_DISC: u8 = 0;
const SWITCH_TEST: u8 = 1;

/// `ForOfNext`'s `a` when the element stays on the value stack.
const NO_FOR_OF_BIND: u8 = 0xFF;

/// `NewObject`'s `a`: the literal kind the `imm` table index names.
const NEW_OBJECT_INCREMENTAL: u8 = 0;
const NEW_OBJECT_FAST: u8 = 1;
/// The sloppy mapped-form arguments object (`imm` = declared formal names).
const NEW_OBJECT_ARGUMENTS_MAPPED: u8 = 5;
/// The strict/unmapped arguments object.
const NEW_OBJECT_ARGUMENTS: u8 = 4;

/// `PerIteration`'s `a`: which per-iteration environment the name list builds.
const PER_ITERATION_EACH: u8 = 0;
const PER_ITERATION_ENTER: u8 = 1;
const PER_ITERATION_TDZ: u8 = 2;

/// `Destructure` sub-cases beyond the `isa` list: the whole-pattern forms reuse
/// the op with a dedicated case each.
const DESTRUCTURE_OBJ_KEY: u8 = 8;
const DESTRUCTURE_OBJ_REST: u8 = 12;
const DESTRUCTURE_PATTERN: u8 = 14;
const DESTRUCTURE_DECL_INIT: u8 = 15;

/// `LoadGlobal`/`StoreGlobal` `a` when `imm` addresses a `global_pairs` list.
const GLOBAL_PAIRS: u8 = 1;

/// `JumpIfFalse` `a` when `b` addresses a loop-invariant-read guard.
const GUARD_MEMBER: u8 = 1;
const GUARD_GLOBAL: u8 = 2;

/// Translate a whole `Step` body into a [`CoreBody`]: the core instructions
/// plus the constant pool and side tables their operands index.
pub fn lower_body(body: &CompiledBody) -> CoreBody {
    let mut lower = Lowerer {
        consts: body.consts.clone(),
        out: Vec::with_capacity(body.steps.len()),
        side: SideTables::default(),
        step_start: vec![0; body.steps.len() + 1],
        patches: Vec::new(),
        arg_frames: Vec::new(),
    };
    for (index, step) in body.steps.iter().enumerate() {
        lower.step_start[index] = lower.out.len();
        lower.lower_step(step);
    }
    lower.step_start[body.steps.len()] = lower.out.len();
    lower.patch();
    let end = lower.out.len();
    let step_start = std::mem::take(&mut lower.step_start);
    let at = |step: usize| step_start.get(step).copied().unwrap_or(end);
    // The handler table moves into instruction-index space with the rest of the
    // program: `run_core` keeps `Vm::ip` as an instruction index, so the try
    // machinery's ranges and catch/finally targets must share that space.
    let handlers: Vec<Handler> = body
        .handlers
        .iter()
        .map(|handler| Handler {
            start: at(handler.start),
            try_end: at(handler.try_end),
            catch: handler.catch.map(|catch| CatchHandler {
                start: at(catch.start),
                end: at(catch.end),
            }),
            finally: handler.finally.map(&at),
            finally_end: at(handler.finally_end),
        })
        .collect();
    let carrier = std::rc::Rc::new(handler_carrier(&handlers, body.strict, body.env_constant));
    let loop_sites = count_loop_sites(&lower.out, &lower.side);
    CoreBody {
        code: lower.out,
        consts: lower.consts,
        side: lower.side,
        handlers,
        carrier,
        jit_info: std::cell::Cell::new(0),
        deopt_retries: std::cell::Cell::new(0),
        jit_work: std::cell::Cell::new(0),
        jit_calls: std::cell::Cell::new(0),
        jit_used: std::cell::Cell::new(0),
        jit_evictions: std::cell::Cell::new(0),
        jit_budget_retry: std::cell::Cell::new(0),
        jit_retry_work: std::cell::Cell::new(0),
        jit_threshold: std::cell::Cell::new(0),
        jit_threshold_gen: std::cell::Cell::new(u64::MAX),
        jit_deferred_reported: std::cell::Cell::new(false),
        loop_sites,
        feedback: std::cell::RefCell::new(None),
    }
}

#[derive(Clone, Copy)]
enum PatchField {
    /// Signed instruction-relative displacement in `imm`.
    ImmRel,
    /// Absolute instruction index in `b`.
    BAbs,
    /// Absolute instruction index in `imm`.
    ImmAbs,
    /// The `yield_star_sites[i]` field whose `Step`-index target needs
    /// translating into instruction space (the site itself is a side-table
    /// payload, so the target cannot ride in an instruction operand).
    SiteLoopTop(u32),
    SiteDone(u32),
    SiteYieldAt(u32),
    /// The `loop_heads[i]` body/exit target of a fused loop head.
    SiteHeadBody(u32),
    SiteHeadAfter(u32),
}

struct Patch {
    at: usize,
    field: PatchField,
    target: usize,
}

struct Lowerer {
    consts: Vec<Value>,
    out: Vec<Inst>,
    side: SideTables,
    step_start: Vec<usize>,
    patches: Vec<Patch>,
    /// The plain-argument count of each in-progress `ArgsBase` call. The
    /// arguments themselves stay on the value stack; the count is the runtime
    /// base's companion. Spread arguments are dynamic and counted by
    /// `ArgsSpread` at run time.
    arg_frames: Vec<u32>,
}

impl Lowerer {
    fn op(&mut self, op: Op) {
        self.out.push(Inst::new(op));
    }

    fn op_a(&mut self, op: Op, a: u8) {
        self.out.push(Inst::new(op).with_a(a));
    }

    fn op_b(&mut self, op: Op, b: u16) {
        self.out.push(Inst::new(op).with_b(b));
    }

    fn op_ab(&mut self, op: Op, a: u8, b: u16) {
        self.out.push(Inst::new(op).with_a(a).with_b(b));
    }

    fn op_imm(&mut self, op: Op, imm: u32) {
        self.out.push(Inst::new(op).with_imm(imm));
    }

    fn op_a_imm(&mut self, op: Op, a: u8, imm: u32) {
        self.out.push(Inst::new(op).with_a(a).with_imm(imm));
    }

    fn op_ab_imm(&mut self, op: Op, a: u8, b: u16, imm: u32) {
        self.out
            .push(Inst::new(op).with_a(a).with_b(b).with_imm(imm));
    }

    fn trap(&mut self) {
        self.out.push(Inst::new(Op::Trap));
    }

    /// Emit a frame-slot addressing op.
    fn slot_op(&mut self, op: Op, slot: usize) {
        self.slot_op_a(op, 0, slot);
    }

    fn slot_op_a(&mut self, op: Op, a: u8, slot: usize) {
        match u16::try_from(slot) {
            Ok(b) => self.op_ab(op, a, b),
            Err(_) => self.trap(),
        }
    }

    fn slot_op_a_imm(&mut self, op: Op, a: u8, slot: usize, imm: u32) {
        match u16::try_from(slot) {
            Ok(b) => self.op_ab_imm(op, a, b, imm),
            Err(_) => self.trap(),
        }
    }

    /// Emit an atom-addressing op. The atom rides in `imm`, which is 32-bit:
    /// the interner is process-global and grows past `u16::MAX`, so a narrow
    /// `b` field cannot carry it.
    fn atom_op(&mut self, op: Op, atom: u32) {
        self.op_imm(op, atom);
    }

    fn atom_op_a(&mut self, op: Op, a: u8, atom: u32) {
        self.op_a_imm(op, a, atom);
    }

    fn context_op(&mut self, op: Op, depth: usize, index: usize) {
        match (u8::try_from(depth), u16::try_from(index)) {
            (Ok(a), Ok(b)) => self.op_ab(op, a, b),
            _ => self.trap(),
        }
    }

    fn jump(&mut self, op: Op, target: usize) {
        let at = self.out.len();
        self.out.push(Inst::new(op));
        self.patches.push(Patch {
            at,
            field: PatchField::ImmRel,
            target,
        });
    }

    fn jump_a(&mut self, op: Op, a: u8, target: usize) {
        let at = self.out.len();
        self.out.push(Inst::new(op).with_a(a));
        self.patches.push(Patch {
            at,
            field: PatchField::ImmRel,
            target,
        });
    }

    /// Emit `op` with `a`, patching `b` to `first` and `imm` to `second`.
    fn two_target(&mut self, op: Op, a: u8, first: usize, second: usize) {
        let at = self.out.len();
        self.out.push(Inst::new(op).with_a(a));
        self.patches.push(Patch {
            at,
            field: PatchField::BAbs,
            target: first,
        });
        self.patches.push(Patch {
            at,
            field: PatchField::ImmAbs,
            target: second,
        });
    }

    /// Pop the plain-argument count a call step consumes.
    fn take_arg_count(&mut self) -> Option<u32> {
        self.arg_frames.pop()
    }

    /// Encode a `for-of` head's fast-array cursor slots in `ForOfBegin`'s `a`
    /// field (1 + `SideTables::for_of_cursors` index; 0 = no cursor).
    fn for_of_cursor_a(&mut self, cursor: (usize, usize)) -> u8 {
        if cursor == super::NO_FOR_OF_CURSOR || self.side.for_of_cursors.len() >= 254 {
            return 0;
        }
        (self.side.push_for_of_cursor(cursor) as u8) + 1
    }

    /// A loop-invariant-read guard: fall through when the guard holds, jump to
    /// `target` (the compiler's general loop) when it does not.
    fn guard_jump(&mut self, kind: u8, index: u32, target: usize) {
        let Ok(b) = u16::try_from(index) else {
            self.trap();
            return;
        };
        let at = self.out.len();
        self.out
            .push(Inst::new(Op::JumpIfFalse).with_a(kind).with_b(b));
        self.patches.push(Patch {
            at,
            field: PatchField::ImmRel,
            target,
        });
    }

    /// Compare the value on the stack against `rel_limits[b]`, jumping over the
    /// following unconditional jump when `op` holds and to `target` when it does
    /// not. The limit is kept in the side table instead of being pushed.
    fn compare_limit_jump(&mut self, op: BinaryOp, limit: RelLimit, target: usize) {
        let index = self.side.push_rel_limit(limit);
        let Ok(b) = u16::try_from(index) else {
            self.trap();
            return;
        };
        let at = self.out.len();
        let skip = at + 2;
        self.out.push(
            Inst::new(Op::JumpIfCompare)
                .with_a(op as u8)
                .with_b(b)
                .with_jump(at, skip),
        );
        self.jump(Op::Jump, target);
    }

    /// Apply `++`/`--` to the value on top of the stack: ToNumeric, not the
    /// binary operator (`x++` on an object converts through ToNumeric, where
    /// `x += 1` would concatenate its primitive string form). Leaves
    /// `[result, new]` so the following store consumes the new value and the
    /// postfix result (the converted old value) stays on the stack.
    fn emit_update(&mut self, op: UpdateOp, prefix: bool) {
        self.op_a(Op::UpdateValue, update_a(op, prefix));
    }

    fn patch(&mut self) {
        let end = self.out.len();
        let starts = &self.step_start;
        for patch in std::mem::take(&mut self.patches) {
            let to = starts.get(patch.target).copied().unwrap_or(end);
            let inst = self.out[patch.at];
            match patch.field {
                PatchField::ImmRel => self.out[patch.at] = inst.with_jump(patch.at, to),
                PatchField::BAbs => {
                    self.out[patch.at] = inst.with_b(u16::try_from(to).unwrap_or(NONE_B));
                }
                PatchField::ImmAbs => self.out[patch.at] = inst.with_imm(to as u32),
                PatchField::SiteLoopTop(index) => {
                    if let Some(site) = self.side.yield_star_sites.get_mut(index as usize) {
                        site.loop_top = to;
                    }
                }
                PatchField::SiteDone(index) => {
                    if let Some(site) = self.side.yield_star_sites.get_mut(index as usize) {
                        site.done = to;
                    }
                }
                PatchField::SiteYieldAt(index) => {
                    if let Some(site) = self.side.yield_star_sites.get_mut(index as usize) {
                        site.yield_at = to;
                    }
                }
                PatchField::SiteHeadBody(index) => {
                    if let Some(site) = self.side.loop_heads.get_mut(index as usize) {
                        site.body_start = to;
                    }
                }
                PatchField::SiteHeadAfter(index) => {
                    if let Some(site) = self.side.loop_heads.get_mut(index as usize) {
                        site.after = to;
                    }
                }
            }
        }
    }

    /// Intern a value into the constant pool, reusing an entry with identical
    /// bits.
    fn intern(&mut self, value: Value) -> u32 {
        let bits = value.bits();
        if let Some(index) = self.consts.iter().position(|pooled| pooled.bits() == bits) {
            return index as u32;
        }
        let index = self.consts.len() as u32;
        self.consts.push(value);
        index
    }

    /// Push a pooled constant.
    fn push_value(&mut self, value: Value) {
        let index = self.intern(value);
        self.op_imm(Op::Const, index);
    }

    /// Compare the value on the stack against `imm`, jumping over the following
    /// unconditional jump when `op` holds and to `target` when it does not.
    fn compare_imm_jump(&mut self, op: BinaryOp, imm: f64, target: usize) {
        let index = self.intern(Value::Number(imm));
        let Ok(b) = u16::try_from(index) else {
            self.trap();
            return;
        };
        let at = self.out.len();
        let skip = at + 2;
        self.out.push(
            Inst::new(Op::JumpIfCompareImm)
                .with_a(op as u8)
                .with_b(b)
                .with_jump(at, skip),
        );
        self.jump(Op::Jump, target);
    }

    /// `slot <op> imm`, jumping to `target` when the test is false.
    fn compare_slot_imm(&mut self, slot: usize, op: BinaryOp, imm: f64, target: usize) {
        self.slot_op(Op::LoadLocal, slot);
        self.compare_imm_jump(op, imm, target);
    }

    /// `name <op> imm`, jumping to `target` when the test is false.
    fn compare_global_imm(&mut self, name: u32, op: BinaryOp, imm: f64, target: usize) {
        self.atom_op(Op::LoadGlobal, name);
        self.compare_imm_jump(op, imm, target);
    }

    fn assign_ident(&mut self, name: u32, op: AssignOp, set_name: bool) {
        if set_name {
            if matches!(
                op,
                AssignOp::Assign
                    | AssignOp::AndAssign
                    | AssignOp::OrAssign
                    | AssignOp::NullishAssign
            ) {
                // The executed path's NamedEvaluation, just before the store.
                self.atom_op(Op::SetFunctionName, name);
            } else {
                // The compound path has no core op for the name inference.
                self.trap();
                return;
            }
        }
        match op {
            AssignOp::Assign => self.atom_op(Op::StoreIdent, name),
            // The short-circuit decision already ran; the store discards the
            // kept old value and stores the right-hand side.
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
                self.atom_op_a(Op::StoreIdent, 2, name);
            }
            compound => match assign_binary(compound) {
                Some(binary) => {
                    self.op_a(Op::Binary, binary as u8);
                    self.atom_op(Op::StoreIdent, name);
                }
                None => self.trap(),
            },
        }
    }

    fn assign_member(&mut self, name: Option<u32>, op: AssignOp) {
        let computed = name.is_none();
        let a = u8::from(computed);
        match op {
            AssignOp::Assign => match name {
                Some(name) => self.atom_op(Op::SetMember, name),
                None => self.op_ab(Op::SetMember, a, NONE_B),
            },
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => self.trap(),
            compound => match assign_binary(compound) {
                Some(binary) => {
                    self.op_a(Op::Binary, binary as u8);
                    match name {
                        Some(name) => self.atom_op(Op::SetMember, name),
                        None => self.op_ab(Op::SetMember, a, NONE_B),
                    }
                }
                None => self.trap(),
            },
        }
    }

    fn assign_super(&mut self, name: Option<u32>, op: AssignOp) {
        let computed = name.is_none();
        let a = u8::from(computed);
        match op {
            AssignOp::Assign => match name {
                Some(name) => self.atom_op(Op::SetSuper, name),
                None => self.op_ab(Op::SetSuper, a, NONE_B),
            },
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => self.trap(),
            compound => match assign_binary(compound) {
                Some(binary) => {
                    self.op_a(Op::Binary, binary as u8);
                    match name {
                        Some(name) => self.atom_op(Op::SetSuper, name),
                        None => self.op_ab(Op::SetSuper, a, NONE_B),
                    }
                }
                None => self.trap(),
            },
        }
    }

    fn inc_global(&mut self, name: u32, op: UpdateOp) {
        self.atom_op_a(Op::UpdateGlobal, update_a(op, true), name);
        // The statement form leaves nothing on the stack.
        self.op(Op::Pop);
    }

    /// The fused `x = f(args)` for a slot callee: the argument slot list and
    /// the callee slot ride in `CallSlot`, and the result stores to `store_slot`.
    fn call_slot_store(&mut self, callee_slot: usize, arg_slots: &[usize], store_slot: usize) {
        let Ok(argc) = u8::try_from(arg_slots.len()) else {
            self.trap();
            return;
        };
        let index = self.side.push_arg_slot_list(arg_slots.to_vec());
        self.slot_op_a_imm(Op::CallSlot, argc, callee_slot, index);
        self.slot_op(Op::StoreLocal, store_slot);
    }

    /// The fused `x = f(args)` for a global callee.
    fn call_global_store(&mut self, name: u32, arg_slots: &[usize], store_slot: usize) {
        let Ok(argc) = u8::try_from(arg_slots.len()) else {
            self.trap();
            return;
        };
        let index = self.side.push_arg_slot_list(arg_slots.to_vec());
        let Ok(slots) = u16::try_from(index) else {
            self.trap();
            return;
        };
        self.op_ab_imm(Op::CallGlobal, argc, slots, name);
        self.slot_op(Op::StoreLocal, store_slot);
    }

    /// A `FastLoopBind`/`FastLoopStore`: the loop's binding (a frame slot or a
    /// declared global) rides in `loop_vars[imm]`, and `b` carries the optional
    /// `loop_num` frame slot (the Number route) or [`NONE_B`].
    fn loop_counter_op(&mut self, op: Op, var: FastLoopVar, num: Option<usize>) {
        let b = match num {
            Some(slot) => match u16::try_from(slot) {
                Ok(b) => b,
                Err(_) => {
                    self.trap();
                    return;
                }
            },
            None => NONE_B,
        };
        let index = self.side.push_loop_var(var);
        self.op_ab_imm(op, 0, b, index);
    }

    fn fast_loop_head(
        &mut self,
        var: FastLoopVar,
        op: BinaryOp,
        limit: RelLimit,
        inc: UpdateOp,
        body_start: usize,
        after: usize,
    ) {
        // One core op for increment + re-test + back-jump: the side table
        // carries the counter form and the limit, and the two `Step`-index
        // targets are translated to instruction indices once the whole stream
        // is lowered (they ride in the table, not the instruction).
        let index = self.side.push_loop_head(LoopHead {
            var,
            op,
            limit,
            inc,
            body_start: 0,
            after: 0,
        });
        let at = self.out.len();
        self.op_imm(Op::FastLoopHead, index);
        self.patches.push(Patch {
            at,
            field: PatchField::SiteHeadBody(index),
            target: body_start,
        });
        self.patches.push(Patch {
            at,
            field: PatchField::SiteHeadAfter(index),
            target: after,
        });
    }

    #[allow(clippy::too_many_lines)]
    fn lower_step(&mut self, step: &Step) {
        match step {
            Step::DebugCheck { .. } => self.op(Op::DebugCheck),

            Step::Push(value) => self.push_value(*value),
            Step::Pop => self.op(Op::Pop),
            Step::Dup => self.op(Op::Dup),
            Step::Dup2 => self.op(Op::Dup2),

            Step::Unary(op) => self.op_a(Op::Unary, *op as u8),
            Step::Binary(op) => self.op_a(Op::Binary, *op as u8),
            Step::BinaryImm { op, imm } => {
                let index = self.intern(Value::Number(*imm));
                self.op_a_imm(Op::BinaryImm, *op as u8, index);
            }

            Step::GetMemberName { name } => self.atom_op(Op::GetMember, *name),
            Step::GetMemberComputed => self.op_ab(Op::GetMember, 1, NONE_B),
            Step::GetMemberComputedKeep => self.op_ab(Op::GetMember, 2, NONE_B),
            Step::GetSuperName { name } => self.atom_op(Op::GetSuper, *name),
            Step::GetSuperComputed => self.op_ab(Op::GetSuper, 1, NONE_B),
            Step::GetSuperKeyComputed => self.op_ab(Op::GetSuper, 2, NONE_B),
            Step::GetSuperComputedKeep => self.op_ab(Op::GetSuper, 3, NONE_B),
            Step::GetPrivate { atom } => self.atom_op(Op::GetPrivate, *atom),
            Step::ThisValue => self.op(Op::This),

            Step::LoadIdent { name } => self.atom_op(Op::LoadIdent, *name),
            Step::LoadLocal { slot } => self.slot_op(Op::LoadLocal, *slot),
            Step::StoreLocal { slot } => self.slot_op(Op::StoreLocal, *slot),
            Step::FusedStoreLocal { slot } => {
                self.op(Op::Dup);
                self.slot_op(Op::StoreLocal, *slot);
                self.op_a(Op::Completion, COMPLETION_SET);
            }
            Step::FusedStoreGlobal { name } => {
                self.op(Op::Dup);
                self.atom_op(Op::StoreGlobal, *name);
                self.op_a(Op::Completion, COMPLETION_SET);
            }
            Step::InitLocal { slot } => self.slot_op(Op::InitLocal, *slot),
            Step::FusedCompoundLocal { slot, op, rhs } => {
                // Every RHS shape, including the enclosing accumulator loop's
                // counter, rides in `compound_rhs`; `Op::Binary` reads a
                // `Counter` entry from `Vm::loop_counter`.
                let index = self.side.push_compound_rhs(*rhs);
                self.slot_op(Op::LoadLocal, *slot);
                self.op_ab_imm(Op::Binary, *op as u8, NONE_B, index);
                self.slot_op(Op::StoreLocal, *slot);
            }
            Step::UpdateLocal { slot, op, prefix } => {
                self.slot_op_a(Op::IncDec, update_a(*op, *prefix), *slot);
            }
            Step::Inc { slot } => self.slot_op_a(Op::IncLocal, 1, *slot),
            Step::Dec { slot } => self.slot_op_a(Op::IncLocal, 0, *slot),

            Step::GetSuperBase => self.op(Op::SuperBase),
            // The this-binding check has no value of its own: `This` runs it
            // (an uninitialized derived-constructor `this` throws) and `Pop`
            // discards the value.
            Step::SuperThisCheck => {
                self.op(Op::This);
                self.op(Op::Pop);
            }

            Step::AssignIdent { name, op, set_name } => {
                self.assign_ident(*name, *op, *set_name);
            }
            Step::AssignMemberName { name, op } => self.assign_member(Some(*name), *op),
            Step::AssignMemberComputed { op } => self.assign_member(None, *op),
            Step::AssignSuperName { name, op } => self.assign_super(Some(*name), *op),
            Step::AssignSuperComputed { op } => self.assign_super(None, *op),
            Step::AssignPrivate { atom, op } => {
                self.atom_op_a(Op::AssignPrivate, *op as u8, *atom);
            }

            // The destructure family. Patterns, key lists and for-head binds
            // ride in the side tables the `Destructure` sub-cases address.
            Step::Destructure { pattern } => {
                let index = self.side.push_pattern(pattern.clone());
                self.op_a_imm(Op::Destructure, DESTRUCTURE_PATTERN, index);
            }
            Step::DestructureBegin => self.op_a(Op::Destructure, DESTRUCTURE_BEGIN),
            Step::DestructureNext => self.op_a(Op::Destructure, DESTRUCTURE_NEXT),
            Step::DestructureUndef { use_default } => {
                self.jump_a(Op::Destructure, DESTRUCTURE_UNDEF, *use_default);
            }
            Step::DestructureRest => self.op_a(Op::Destructure, DESTRUCTURE_REST),
            Step::DestructureObjCoercible => {
                self.op_a(Op::Destructure, DESTRUCTURE_OBJ_COERCIBLE);
            }
            Step::DestructureObjKey { key } => {
                let index = self.side.push_property_key(key.clone());
                self.op_a_imm(Op::Destructure, DESTRUCTURE_OBJ_KEY, index);
            }
            Step::DestructureObjKeyComputed => {
                self.op_a(Op::Destructure, DESTRUCTURE_OBJ_KEY_COMPUTED);
            }
            Step::DestructureObjKeyStore => {
                self.op_a(Op::Destructure, DESTRUCTURE_OBJ_KEY_STORE);
            }
            Step::DestructureObjKeyGet => self.op_a(Op::Destructure, DESTRUCTURE_OBJ_KEY_GET),
            Step::DestructureObjRest { excluded } => {
                let index = self.side.push_excluded_keys(excluded.clone());
                self.op_a_imm(Op::Destructure, DESTRUCTURE_OBJ_REST, index);
            }
            Step::DestructureClose => self.op_a(Op::Destructure, DESTRUCTURE_CLOSE),
            Step::DestructureObjEnd => self.op_a(Op::Destructure, DESTRUCTURE_OBJ_END),
            Step::DeclInit { pattern } => {
                let index = self.side.push_pattern(pattern.clone());
                self.op_a_imm(Op::Destructure, DESTRUCTURE_DECL_INIT, index);
            }

            // The pre-resolved-reference machinery: the references live on
            // `Vm::var_ref_stack`, and the ops mirror the interpreter's
            // helpers one for one.
            Step::ResolveVarIdent { name } => self.atom_op(Op::ResolveVarIdent, *name),
            Step::ResolveMemberRefName { name } => self.atom_op(Op::ResolveMemberRefName, *name),
            Step::ResolveMemberRefComputed => self.op(Op::ResolveMemberRefComputed),
            Step::ResolvePrivateRef { atom } => self.atom_op(Op::ResolvePrivateRef, *atom),
            Step::ResolveSuperRefName { name } => self.atom_op(Op::ResolveSuperRefName, *name),
            Step::ResolveSuperRefComputed => self.op(Op::ResolveSuperRefComputed),
            Step::GetVarReference => self.op(Op::GetVarReference),
            Step::GetVarReferenceThis => self.op(Op::GetVarReferenceThis),
            Step::PutVarReference => self.op(Op::PutVarReference),
            Step::PopVarReference => self.op(Op::PopVarReference),
            Step::PutVarReferenceOp { op } => self.op_a(Op::PutVarReferenceOp, *op as u8),
            Step::UpdateVarReference { op, prefix } => {
                self.op_a(Op::UpdateVarReference, update_a(*op, *prefix));
            }
            Step::SetFunctionName { name } => self.atom_op(Op::SetFunctionName, *name),
            Step::SetChainShort => self.op(Op::SetChainShort),
            Step::ClearChainShort => self.op(Op::ClearChainShort),
            Step::JumpIfChainShort(target) => self.jump(Op::JumpIfChainShort, *target),
            Step::UsingInit { pattern, is_await } => {
                let index = self.side.push_pattern(pattern.clone());
                self.op_a_imm(Op::UsingInit, u8::from(*is_await), index);
            }

            Step::UpdateIdent { name, op, prefix } => {
                self.atom_op(Op::LoadIdent, *name);
                self.emit_update(*op, *prefix);
                // `StoreIdent` pops the new value and pushes it back; drop that
                // copy so the postfix result is what remains.
                self.atom_op(Op::StoreIdent, *name);
                self.op(Op::Pop);
            }
            Step::UpdateMemberName { name, op, prefix } => {
                self.atom_op_a(Op::UpdateMember, update_a(*op, *prefix), *name);
            }
            Step::UpdateMemberComputed { op, prefix } => {
                self.op_ab(Op::UpdateMember, update_a(*op, *prefix) | 4, NONE_B);
            }
            Step::UpdateSuperName { .. } | Step::UpdateSuperComputed { .. } => {
                // The compiler routes `super.x++` through the pre-resolved
                // reference steps, so the dedicated update forms never reach
                // the lowering.
                self.trap();
            }
            Step::UpdatePrivate { atom, op, prefix } => {
                self.atom_op_a(Op::UpdatePrivate, update_a(*op, *prefix), *atom);
            }

            Step::DeleteIdent { name } => self.atom_op(Op::Delete, *name),
            Step::DeleteMemberName { name } => self.atom_op_a(Op::Delete, 1, *name),
            Step::DeleteMemberComputed => self.op_a_imm(Op::Delete, 1, NONE),
            Step::DeleteSuper => self.op_a_imm(Op::Delete, 2, NONE),
            Step::TypeofTop => self.op_ab(Op::Typeof, 0, NONE_B),
            Step::TypeofIdent { name } => self.atom_op_a(Op::Typeof, 1, *name),
            Step::PrivateIn { atom } => self.atom_op(Op::PrivateIn, *atom),

            // The vector-argument calls read their count from the `ArgsBase`
            // base; `ArgsPush` emits nothing so the values stay on the stack in
            // the layout `Call`/`TailCall`/`Construct` expect.
            Step::Call { direct_eval, .. } => {
                let _ = self.take_arg_count();
                self.op_ab_imm(Op::Call, NONE_A, NONE_B, direct_eval_flag(*direct_eval));
            }
            Step::CallFast {
                argc, direct_eval, ..
            } => self.op_ab_imm(Op::Call, *argc, NONE_B, direct_eval_flag(*direct_eval)),
            Step::CallIntrinsic { kind, argc, .. } => {
                self.op_ab(Op::CallIntrinsic, *kind as u8, *argc as u16);
            }
            Step::CallApply { argc, kind, .. } => {
                let imm = match kind {
                    ApplyKind::Apply => CALL_APPLY,
                    ApplyKind::Call => CALL_CALL,
                };
                self.op_ab_imm(Op::Call, *argc, NONE_B, imm);
            }
            Step::CallFastGlobal { name, argc, .. } => {
                self.op_ab_imm(Op::CallGlobal, *argc, NONE_B, *name);
            }
            Step::CallFastSlot { slot, argc, .. } => {
                self.slot_op_a_imm(Op::CallSlot, *argc, *slot, NONE);
            }
            Step::CallFastIdent { name, argc, .. } => {
                self.atom_op_a(Op::CallIdent, *argc, *name);
            }
            Step::CallFastSlotStore {
                callee_slot,
                arg_slots,
                store_slot,
                ..
            } => self.call_slot_store(*callee_slot, arg_slots, *store_slot),
            Step::CallFastGlobalStore {
                name,
                arg_slots,
                store_slot,
                ..
            } => self.call_global_store(*name, arg_slots, *store_slot),
            Step::TailCallFast { argc, direct_eval } => {
                self.op_a_imm(Op::TailCall, *argc, direct_eval_flag(*direct_eval))
            }
            Step::TailCall { direct_eval } => {
                let _ = self.take_arg_count();
                self.op_a_imm(Op::TailCall, NONE_A, direct_eval_flag(*direct_eval));
            }
            Step::TailCallFastGlobal { name, argc } => {
                self.atom_op_a(Op::TailCallGlobal, *argc, *name);
            }
            Step::TailCallFastSlot { slot, argc } => {
                self.slot_op_a(Op::TailCallSlot, *argc, *slot);
            }
            Step::TailCallSelf { argc } => {
                // The callee is statically the running body itself: rebind the
                // frame in place and re-enter the body's entry (`ip == 0`, which
                // is the first step's first instruction).
                self.op_a(Op::TailCallSelf, *argc);
            }
            Step::TailCallSelfCheck { argc } => self.op_a(Op::TailCallSelfCheck, *argc),
            Step::TailCallSelfVector => {
                // The vector self-tail forms consume an `ArgsBase`.
                let _ = self.take_arg_count();
                self.op(Op::TailCallSelfVector);
            }
            Step::TailCallSelfCheckVector => {
                let _ = self.take_arg_count();
                self.op(Op::TailCallSelfCheckVector);
            }
            Step::TaggedTemplate(template) => {
                let index = self.side.push_template_literal(template.clone());
                match self
                    .take_arg_count()
                    .and_then(|count| u8::try_from(count).ok())
                {
                    Some(argc) => self.op_a_imm(Op::TaggedTemplate, argc, index),
                    None => self.trap(),
                }
            }
            Step::TailTaggedTemplate(template) => {
                let index = self.side.push_template_literal(template.clone());
                match self
                    .take_arg_count()
                    .and_then(|count| u8::try_from(count).ok())
                {
                    Some(argc) => self.op_a_imm(Op::TailTaggedTemplate, argc, index),
                    None => self.trap(),
                }
            }
            Step::PushSuperCtor => self.op(Op::SuperCtor),
            Step::SuperCall => {
                let _ = self.take_arg_count();
                self.op_a_imm(Op::SuperCall, NONE_A, 1);
            }
            Step::Construct { .. } => {
                let _ = self.take_arg_count();
                self.op_a(Op::Construct, NONE_A);
            }
            // The plain-argument form keeps its count in the step; the args
            // are already on the value stack in the layout `Op::Construct`
            // drains (no `ArgsBase` protocol).
            Step::ConstructFast { argc, .. } => self.op_a(Op::Construct, *argc),

            Step::RegExpLiteral { pattern, flags } => {
                let index = self.side.push_regexp(pattern.clone(), flags.clone());
                self.op_imm(Op::NewRegExp, index);
            }
            Step::CreateFunction {
                function,
                strict,
                named,
                outer_chain,
                per_iteration_chain,
                site,
            } => {
                let index = self.side.push_closure(ClosureSite::Function {
                    function: function.clone(),
                    strict: *strict,
                    named: named.clone(),
                    outer_chain: outer_chain.clone(),
                    per_iteration_chain: per_iteration_chain.clone(),
                    site: site.clone(),
                });
                self.op_imm(Op::CreateClosure, index);
            }
            Step::CreateArrow {
                is_async,
                params,
                body,
                strict,
                named,
                outer_chain,
                per_iteration_chain,
                span,
                site,
            } => {
                let index = self.side.push_closure(ClosureSite::Arrow {
                    is_async: *is_async,
                    params: params.clone(),
                    body: body.clone(),
                    strict: *strict,
                    named: named.clone(),
                    outer_chain: outer_chain.clone(),
                    per_iteration_chain: per_iteration_chain.clone(),
                    span: *span,
                    site: site.clone(),
                });
                self.op_imm(Op::CreateArrow, index);
            }
            Step::NewTarget => self.op(Op::NewTarget),

            Step::ArrayBegin => self.op(Op::NewArray),
            Step::ArrayElement => self.op(Op::ArrayElement),
            Step::ArraySpread => self.op(Op::ArraySpread),
            Step::ArrayHole => self.op(Op::ArrayHole),
            Step::ArrayEnd => self.op(Op::ArrayEnd),
            Step::ArrayFast { count } => self.op_a_imm(Op::NewArray, 1, *count),

            Step::ClassBegin { class, key_count } => {
                let index = self.side.push_declaration(DeclSite::ClassBegin {
                    class: class.clone(),
                    key_count: *key_count,
                });
                self.op_a_imm(Op::Class, CLASS_BEGIN, index);
            }
            Step::ClassHeritage => self.op_a(Op::Class, CLASS_HERITAGE),
            Step::ClassKeyToPropertyKey => self.op_a(Op::Class, CLASS_KEY),
            Step::ClassFinish {
                class,
                binding,
                key_count,
            } => {
                let index = self.side.push_declaration(DeclSite::ClassFinish {
                    class: class.clone(),
                    binding: *binding,
                    key_count: *key_count,
                });
                self.op_a_imm(Op::Class, CLASS_FINISH, index);
            }

            Step::ObjectBegin => self.op_a_imm(Op::NewObject, NEW_OBJECT_INCREMENTAL, NONE),
            Step::ObjectFast { names } => {
                let index = self.side.push_name_slice(names.clone());
                self.op_ab_imm(Op::NewObject, NEW_OBJECT_FAST, NONE_B, index);
            }
            Step::ObjectInitName {
                name,
                set_name,
                shorthand,
            } => {
                let attrs = (u8::from(*set_name) << 1) | (u8::from(*shorthand) << 2);
                self.atom_op_a(Op::ObjectKey, attrs, *name);
            }
            Step::ObjectInitComputed { set_name } => {
                let attrs = 1 | (u8::from(*set_name) << 1);
                self.op_ab(Op::ObjectKey, attrs, NONE_B);
            }
            Step::ObjectKeyToPropertyKey => self.op(Op::ObjectKeyToPropertyKey),
            Step::ObjectMethodName { name, function } => {
                let index = self.side.push_closure(ClosureSite::MethodName {
                    name: *name,
                    function: function.clone(),
                });
                self.op_imm(Op::CreateClosure, index);
            }
            Step::ObjectMethodComputed { function } => {
                let index = self.side.push_closure(ClosureSite::MethodComputed {
                    function: function.clone(),
                });
                self.op_imm(Op::CreateClosure, index);
            }
            Step::ObjectAccessorName {
                name,
                get,
                param,
                body,
                span,
            } => {
                let index = self.side.push_closure(ClosureSite::AccessorName {
                    name: *name,
                    get: *get,
                    param: param.clone(),
                    body: body.clone(),
                    span: *span,
                });
                self.op_imm(Op::CreateClosure, index);
            }
            Step::ObjectAccessorComputed {
                get,
                param,
                body,
                span,
            } => {
                let index = self.side.push_closure(ClosureSite::AccessorComputed {
                    get: *get,
                    param: param.clone(),
                    body: body.clone(),
                    span: *span,
                });
                self.op_imm(Op::CreateClosure, index);
            }
            Step::ObjectSpread => self.op(Op::ObjectSpread),

            Step::PushStr(text) => {
                self.push_value(Value::String(Handle::new(text.clone())));
            }
            Step::PushConst(index) => self.op_imm(Op::Const, *index),
            // The fence runs the substitution's `ToString` before the next
            // substitution evaluates; the join then spells each value itself.
            Step::TemplateSub => self.op_a(Op::TemplateSub, 0),
            Step::TemplateJoin { quasis } => {
                let index = self.side.push_template(quasis.to_vec());
                self.op_imm(Op::TemplateJoin, index);
            }

            // `ArgsBase` records the stack base; plain arguments stay on the
            // value stack and a spread appends its elements to them. The call
            // reads the count from the base.
            Step::ArgsBase => {
                self.op_a(Op::ArgsSpread, 0);
                self.arg_frames.push(0);
            }
            Step::ArgsPush => {
                if let Some(top) = self.arg_frames.last_mut() {
                    *top += 1;
                }
            }
            Step::ArgsSpread => {
                self.op_a(Op::ArgsSpread, 1);
            }

            Step::EnterBlock { decls } => {
                let index = self.side.push_declaration(DeclSite::Block(decls.clone()));
                self.op_imm(Op::EnterBlock, index);
            }
            Step::LeaveBlock => self.op(Op::LeaveBlock),
            Step::FunctionDecl { stmt } => {
                let index = self.side.push_declaration(DeclSite::Function(stmt.clone()));
                self.op_imm(Op::EnterBlock, index);
            }
            Step::FunctionDeclInit {
                name,
                function,
                frame_slot,
                context_slot,
                outer_chain,
                per_iteration_chain,
            } => {
                let index = self.side.push_closure(ClosureSite::Declaration {
                    name: *name,
                    function: function.clone(),
                    frame_slot: *frame_slot,
                    context_slot: *context_slot,
                    outer_chain: outer_chain.clone(),
                    per_iteration_chain: per_iteration_chain.clone(),
                });
                self.op_imm(Op::CreateClosure, index);
            }

            Step::ResetCompletion => self.op_a(Op::Completion, COMPLETION_RESET),
            Step::NormalizeCompletion => self.op_a(Op::Completion, COMPLETION_NORMALIZE),
            Step::ListBegin => self.op_a(Op::Completion, COMPLETION_LIST_BEGIN),
            Step::ListEnd => self.op_a(Op::Completion, COMPLETION_LIST_END),
            Step::SaveCompletion { handler } => {
                self.op_a_imm(Op::Completion, COMPLETION_SAVE, *handler as u32);
            }
            Step::RestoreCompletion { handler } => {
                self.op_a_imm(Op::Completion, COMPLETION_RESTORE, *handler as u32);
            }
            Step::SetCompletion => self.op_a(Op::Completion, COMPLETION_SET),

            Step::EnterTry { handler } => self.op_imm(Op::EnterTry, *handler as u32),
            Step::Exit { after } => self.jump(Op::ExitTry, *after),
            Step::CatchBind { param, decls } => {
                let index = self.side.push_declaration(DeclSite::Catch {
                    param: param.clone(),
                    decls: decls.clone(),
                });
                self.op_imm(Op::EnterBlock, index);
            }
            Step::FinallyEnd => self.op(Op::FinallyEnd),
            Step::EnterWith => self.op(Op::EnterWith),

            Step::PerIteration { names } => {
                let index = self.side.push_name_list(names.clone());
                self.op_a_imm(Op::PerIteration, PER_ITERATION_EACH, index);
            }
            Step::EnterPerIteration { names } => {
                let index = self.side.push_name_list(names.clone());
                self.op_a_imm(Op::PerIteration, PER_ITERATION_ENTER, index);
            }
            Step::EnterLoopEnv { kind, decls } => {
                let index = self.side.push_declaration(DeclSite::Loop {
                    kind: *kind,
                    decls: decls.clone(),
                });
                self.op_imm(Op::EnterBlock, index);
            }
            Step::EnterIterTdzEnv { names } => {
                let index = self.side.push_name_list(names.clone());
                self.op_a_imm(Op::PerIteration, PER_ITERATION_TDZ, index);
            }
            // Popping a TDZ env matches the block leave's stack effect.
            Step::LeaveIterTdzEnv => self.op(Op::LeaveBlock),

            Step::ForInBegin { top, end } => self.two_target(Op::ForInBegin, 0, *top, *end),
            Step::ForInNext { done, back } => self.two_target(Op::ForInNext, 0, *done, *back),
            Step::ForInBind { left } => {
                let index = self.side.push_for_binding(left.clone());
                self.op_a_imm(Op::ForInBind, 2, index);
            }
            Step::ForInRestore => self.op(Op::ForInRestore),
            Step::ForOfBegin { top, end, cursor } => {
                let a = self.for_of_cursor_a(*cursor);
                self.two_target(Op::ForOfBegin, a, *top, *end);
            }
            Step::ForOfNext { done, back } => {
                self.two_target(Op::ForOfNext, NO_FOR_OF_BIND, *done, *back);
            }
            Step::ForOfNextBindLocal {
                slot,
                done,
                back,
                cursor,
            } => match u8::try_from(*slot) {
                Ok(a) => {
                    if *cursor != super::NO_FOR_OF_CURSOR {
                        let at = self.out.len() as u32;
                        self.side.push_for_of_bind_cursor(at, *cursor);
                    }
                    self.two_target(Op::ForOfNext, a, *done, *back);
                }
                Err(_) => self.trap(),
            },
            Step::ForOfBind { left } => {
                let index = self.side.push_for_binding(left.clone());
                self.op_a_imm(Op::ForOfBind, 2, index);
            }
            Step::ForOfBindLocal { slot } => self.slot_op_a(Op::ForOfBind, 0, *slot),
            Step::ForOfBindGlobal { name } => self.atom_op_a(Op::ForOfBind, 1, *name),
            Step::ForOfRestore => self.op(Op::ForOfRestore),
            Step::ForOfClose => self.op(Op::ForOfClose),

            Step::AsyncForOfBegin { top, end } => {
                self.two_target(Op::AsyncForOfBegin, 0, *top, *end);
            }
            Step::AsyncForOfNext => self.op(Op::AsyncForOfNext),
            Step::AsyncForOfTest { done } => {
                let at = self.out.len();
                self.out.push(Inst::new(Op::AsyncForOfTest));
                self.patches.push(Patch {
                    at,
                    field: PatchField::ImmAbs,
                    target: *done,
                });
            }
            Step::AsyncForOfBind { left } => {
                let index = self.side.push_for_binding(left.clone());
                self.op_a_imm(Op::AsyncForOfBind, 2, index);
            }
            Step::AsyncForOfRestore => self.op(Op::AsyncForOfRestore),
            Step::AsyncForOfClose => self.op(Op::AsyncForOfClose),

            Step::SwitchDisc => self.op_a(Op::Switch, SWITCH_DISC),
            Step::SwitchTest { case } => {
                let at = self.out.len();
                self.out.push(Inst::new(Op::Switch).with_a(SWITCH_TEST));
                self.patches.push(Patch {
                    at,
                    field: PatchField::ImmAbs,
                    target: *case,
                });
            }

            Step::Jump(target) => self.jump(Op::Jump, *target),
            Step::JumpIfFalse(target) => self.jump(Op::JumpIfFalse, *target),
            Step::JumpIfTrue(target) => self.jump(Op::JumpIfTrue, *target),
            Step::JumpIfFalseKeep(target) => self.jump(Op::JumpIfFalseKeep, *target),
            Step::JumpIfTrueKeep(target) => self.jump(Op::JumpIfTrueKeep, *target),
            Step::JumpIfNullishKeep(target) => self.jump(Op::JumpIfNullish, *target),
            Step::JumpIfNotNullishKeep(target) => self.jump(Op::JumpIfNotNullish, *target),
            Step::JumpIfLtImm { slot, imm, target } => {
                self.compare_slot_imm(*slot, BinaryOp::LessThan, *imm, *target);
            }
            Step::JumpIfLeImm { slot, imm, target } => {
                self.compare_slot_imm(*slot, BinaryOp::LessEqual, *imm, *target);
            }
            Step::JumpIfGtImm { slot, imm, target } => {
                self.compare_slot_imm(*slot, BinaryOp::GreaterThan, *imm, *target);
            }
            Step::JumpIfGeImm { slot, imm, target } => {
                self.compare_slot_imm(*slot, BinaryOp::GreaterEqual, *imm, *target);
            }
            Step::JumpIfEqImm { slot, imm, target } => {
                self.compare_slot_imm(*slot, BinaryOp::StrictEqual, *imm, *target);
            }
            Step::JumpIfNeqImm { slot, imm, target } => {
                self.compare_slot_imm(*slot, BinaryOp::StrictNotEqual, *imm, *target);
            }
            Step::JumpIfRelLimit {
                op,
                slot,
                limit,
                target,
            } => {
                self.slot_op(Op::LoadLocal, *slot);
                self.compare_limit_jump(*op, *limit, *target);
            }

            Step::TypedArrayLengthHoist { target } => {
                let at = self.out.len();
                self.out.push(Inst::new(Op::TypedArrayLengthHoist));
                self.patches.push(Patch {
                    at,
                    field: PatchField::ImmAbs,
                    target: *target,
                });
            }
            Step::HoistMemberGuard {
                reads,
                prim_slots,
                numbers,
                int_slots,
                target,
            } => {
                let index = self.side.push_member_guard(MemberGuard {
                    reads: reads.clone(),
                    prim_slots: prim_slots.clone(),
                    numbers: *numbers,
                    int_slots: int_slots.clone(),
                    target: *target,
                });
                self.guard_jump(GUARD_MEMBER, index, *target);
            }
            Step::HoistGlobalGuard { reads, env, target } => {
                let index = self.side.push_global_guard(GlobalGuard {
                    reads: reads.clone(),
                    env: *env,
                    target: *target,
                });
                self.guard_jump(GUARD_GLOBAL, index, *target);
            }

            Step::LoadGlobal { name } => self.atom_op(Op::LoadGlobal, *name),
            Step::StoreGlobal { name } => self.atom_op(Op::StoreGlobal, *name),
            Step::ScriptGlobalFlush { pairs } => {
                let index = self.side.push_global_pairs(pairs.clone());
                self.op_ab_imm(Op::StoreGlobal, GLOBAL_PAIRS, NONE_B, index);
            }
            Step::ScriptGlobalReload { pairs } => {
                let index = self.side.push_global_pairs(pairs.clone());
                self.op_ab_imm(Op::LoadGlobal, GLOBAL_PAIRS, NONE_B, index);
            }
            Step::ResolveIdentStore { name } => self.atom_op(Op::ResolveIdentStore, *name),
            Step::StoreIdent { name } => self.atom_op_a(Op::StoreIdent, 1, *name),
            Step::UpdateGlobal { name, op, prefix } => {
                self.atom_op_a(Op::UpdateGlobal, update_a(*op, *prefix), *name);
            }
            Step::IncGlobal { name } => self.inc_global(*name, UpdateOp::Increment),
            Step::DecGlobal { name } => self.inc_global(*name, UpdateOp::Decrement),
            Step::JumpIfLtGlobalImm { name, imm, target } => {
                self.compare_global_imm(*name, BinaryOp::LessThan, *imm, *target);
            }
            Step::JumpIfLeGlobalImm { name, imm, target } => {
                self.compare_global_imm(*name, BinaryOp::LessEqual, *imm, *target);
            }
            Step::JumpIfGtGlobalImm { name, imm, target } => {
                self.compare_global_imm(*name, BinaryOp::GreaterThan, *imm, *target);
            }
            Step::JumpIfGeGlobalImm { name, imm, target } => {
                self.compare_global_imm(*name, BinaryOp::GreaterEqual, *imm, *target);
            }

            Step::FastLoopHead {
                var,
                op,
                limit,
                inc,
                body_start,
                after,
            } => self.fast_loop_head(*var, *op, *limit, *inc, *body_start, *after),
            Step::FastLoopBind { var, num } => {
                self.loop_counter_op(Op::FastLoopBind, *var, *num);
            }
            Step::FastLoopStore { var, num } => {
                self.loop_counter_op(Op::FastLoopStore, *var, *num);
            }
            Step::BuilderBind { slot } => match slot {
                Some(slot) => self.slot_op(Op::BuilderBind, *slot),
                None => self.op(Op::Nop),
            },
            Step::BuilderStore { slot } => match slot {
                Some(slot) => self.slot_op(Op::BuilderStore, *slot),
                None => self.op(Op::Nop),
            },

            // The register-lane body is the core ISA's pre-built fusion
            // artifact: the whole certified loop body runs in one dispatch
            // over its leaf program.
            Step::RunRegBody { ops } => {
                let index = self.side.push_reg_body(ops.clone());
                self.op_imm(Op::RunRegBody, index);
            }

            Step::PushAcc => self.op(Op::PushAcc),
            Step::PopAcc => self.op(Op::PopAcc),
            Step::IncAcc => self.op(Op::IncAcc),
            Step::DecAcc => self.op(Op::DecAcc),

            Step::LoadContextSlot { depth, index } => {
                self.context_op(Op::LoadContext, *depth, *index);
            }
            Step::StoreContextSlot { depth, index } => {
                self.context_op(Op::StoreContext, *depth, *index);
            }
            Step::InitContextSlot { index } => self.slot_op(Op::InitContext, *index),
            Step::UpdateContextSlot {
                depth,
                index,
                op,
                prefix,
            } => {
                self.context_op(Op::LoadContext, *depth, *index);
                self.emit_update(*op, *prefix);
                self.context_op(Op::StoreContext, *depth, *index);
            }
            Step::LoadPerIteration { depth, index } => {
                self.context_op(Op::LoadPerIteration, *depth, *index);
            }
            Step::StorePerIteration { depth, index } => {
                self.context_op(Op::StorePerIteration, *depth, *index);
            }
            Step::UpdatePerIteration {
                depth,
                index,
                op,
                prefix,
            } => {
                self.context_op(Op::LoadPerIteration, *depth, *index);
                self.emit_update(*op, *prefix);
                self.context_op(Op::StorePerIteration, *depth, *index);
            }
            Step::CreateArguments { slot, mapped } => {
                let Ok(b) = u16::try_from(*slot) else {
                    self.trap();
                    return;
                };
                let (kind, names): (u8, Box<[crux::AtomId]>) = match mapped {
                    Some(names) => (
                        NEW_OBJECT_ARGUMENTS_MAPPED,
                        names.clone().into_boxed_slice(),
                    ),
                    None => (NEW_OBJECT_ARGUMENTS, Vec::new().into_boxed_slice()),
                };
                let index = self.side.push_name_slice(names);
                self.op_ab_imm(Op::NewObject, kind, b, index);
            }

            // Abrupt control routes through pending finallys; the op carries the
            // absolute instruction target and `control_transfer` unwinds.
            Step::Break { target } => {
                let at = self.out.len();
                self.out.push(Inst::new(Op::Break));
                self.patches.push(Patch {
                    at,
                    field: PatchField::ImmAbs,
                    target: *target,
                });
            }
            Step::Continue { target } => {
                let at = self.out.len();
                self.out.push(Inst::new(Op::Continue));
                self.patches.push(Patch {
                    at,
                    field: PatchField::ImmAbs,
                    target: *target,
                });
            }
            Step::InvalidAssignmentTarget => self.op(Op::ThrowReferenceError),
            Step::Return => self.op(Op::Return),
            Step::Throw { .. } => self.op(Op::Throw),

            Step::Yield { delegate } => self.op_a(Op::Yield, u8::from(*delegate)),
            Step::Await { .. } => self.op(Op::Await),
            Step::YieldStarBegin => self.op(Op::YieldStar),
            Step::YieldStarNext { done } => {
                let index = self.side.push_yield_star_site(YieldStarSite {
                    loop_top: 0,
                    done: 0,
                    yield_at: 0,
                });
                self.patches.push(Patch {
                    at: self.out.len(),
                    field: PatchField::SiteDone(index),
                    target: *done,
                });
                self.op_imm(Op::YieldStarNext, index);
            }
            Step::YieldStarResume {
                loop_top,
                done,
                yield_at,
            } => {
                let index = self.side.push_yield_star_site(YieldStarSite {
                    loop_top: 0,
                    done: 0,
                    yield_at: 0,
                });
                let at = self.out.len();
                self.patches.extend([
                    Patch {
                        at,
                        field: PatchField::SiteLoopTop(index),
                        target: *loop_top,
                    },
                    Patch {
                        at,
                        field: PatchField::SiteDone(index),
                        target: *done,
                    },
                    Patch {
                        at,
                        field: PatchField::SiteYieldAt(index),
                        target: *yield_at,
                    },
                ]);
                self.op_imm(Op::YieldStarResume, index);
            }
            Step::AsyncYieldStarBegin => self.op(Op::AsyncYieldStarBegin),
            Step::AsyncYieldStarNext { done: _ } => self.op(Op::AsyncYieldStarNext),
            Step::AsyncYieldStarInspect { done } => {
                let at = self.out.len();
                self.out.push(Inst::new(Op::AsyncYieldStarInspect));
                self.patches.push(Patch {
                    at,
                    field: PatchField::ImmAbs,
                    target: *done,
                });
            }
            Step::AsyncYieldStarResume {
                loop_top,
                done: _,
                inspect,
            } => self.two_target(Op::AsyncYieldStarResume, 0, *loop_top, *inspect),

            Step::ImportCall { has_options, phase } => {
                self.op_a_imm(Op::ImportCall, 1 + u8::from(*has_options), *phase as u32);
            }
            Step::ImportMeta => self.op(Op::ImportMeta),
        }
    }
}

/// The call op's `imm`: `1` marks a direct eval, `NONE` an ordinary call.
fn direct_eval_flag(direct_eval: bool) -> u32 {
    if direct_eval { CALL_DIRECT_EVAL } else { NONE }
}

/// `IncDec`'s `a`: the update op in bit 0 and the prefix flag in bit 1.
fn update_a(op: UpdateOp, prefix: bool) -> u8 {
    u8::from(op == UpdateOp::Decrement) | (u8::from(prefix) << 1)
}

fn assign_binary(op: AssignOp) -> Option<BinaryOp> {
    Some(match op {
        AssignOp::AddAssign => BinaryOp::Add,
        AssignOp::SubAssign => BinaryOp::Sub,
        AssignOp::MulAssign => BinaryOp::Mul,
        AssignOp::DivAssign => BinaryOp::Div,
        AssignOp::RemAssign => BinaryOp::Rem,
        AssignOp::ExpAssign => BinaryOp::Exp,
        AssignOp::LeftShiftAssign => BinaryOp::LeftShift,
        AssignOp::RightShiftAssign => BinaryOp::RightShift,
        AssignOp::UnsignedRightShiftAssign => BinaryOp::UnsignedRightShift,
        AssignOp::BitAndAssign => BinaryOp::BitAnd,
        AssignOp::BitXorAssign => BinaryOp::BitXor,
        AssignOp::BitOrAssign => BinaryOp::BitOr,
        AssignOp::Assign | AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
            return None;
        }
    })
}
