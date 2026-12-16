//! Compile-time superinstruction fusion from the declarative pattern table.
//!
//! Patterns are opcode sequences, not authored semantics: the fused executor
//! runs the matched instructions' original steps in order. Fusion refuses any
//! group whose later instruction is a branch target so an absolute jump always
//! lands on an instruction boundary, and it remaps every jump immediate after
//! rewriting the code array.

use std::collections::HashSet;

use super::bytecode::{
    Chunk, SuperInsn, SuperKind, SuperStep, has_imm, op, pack, super_op, unpack,
};

/// One pattern element: an exact opcode, or a load/store family that accepts
/// both the global and local forms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PatternElem {
    Exact(u8),
    Load,
    Store,
}

impl PatternElem {
    fn matches(self, opcode: u8) -> bool {
        match self {
            PatternElem::Exact(expected) => opcode == expected,
            PatternElem::Load => matches!(opcode, op::LOAD_GLOBAL | op::LOAD_LOCAL),
            PatternElem::Store => matches!(opcode, op::STORE_GLOBAL | op::STORE_LOCAL),
        }
    }
}

use PatternElem::{Exact, Load, Store};

pub static PATTERNS: &[(SuperKind, &[PatternElem])] = &[
    (
        SuperKind::GlobalGlobalImmAndIndexAddStoreMoveMove,
        &[
            Load,
            Load,
            Exact(op::LOAD_IMM),
            Exact(op::BIT_AND_NUM),
            Exact(op::GET_INDEX),
            Exact(op::ADD_NUM),
            Store,
            Exact(op::MOVE),
            Exact(op::MOVE),
        ],
    ),
    (
        SuperKind::GlobalMoveGetPropGlobalImmAndMove,
        &[
            Load,
            Exact(op::MOVE),
            Exact(op::GET_PROP_NAME),
            Load,
            Exact(op::LOAD_IMM),
            Exact(op::BIT_AND_NUM),
            Exact(op::MOVE),
        ],
    ),
    (
        SuperKind::GlobalGlobalAddImmOrStoreMoveMove,
        &[
            Load,
            Load,
            Exact(op::ADD_NUM),
            Exact(op::LOAD_IMM),
            Exact(op::BIT_OR_NUM),
            Store,
            Exact(op::MOVE),
            Exact(op::MOVE),
        ],
    ),
    (
        SuperKind::GlobalGlobalImmAddSetPropMoveMove,
        &[
            Load,
            Load,
            Exact(op::LOAD_IMM),
            Exact(op::ADD_NUM),
            Exact(op::SET_PROP_NAME),
            Exact(op::MOVE),
            Exact(op::MOVE),
        ],
    ),
    (
        SuperKind::GlobalMoveUndefinedGlobalMoveGlobalMove,
        &[
            Load,
            Exact(op::MOVE),
            Exact(op::LOAD_UNDEFINED),
            Load,
            Exact(op::MOVE),
            Load,
            Exact(op::MOVE),
        ],
    ),
    (
        SuperKind::GlobalMoveIncStoreJump,
        &[
            Load,
            Exact(op::MOVE),
            Exact(op::INC),
            Store,
            Exact(op::JUMP),
        ],
    ),
    (
        SuperKind::ImmOrStoreMoveMove,
        &[
            Exact(op::LOAD_IMM),
            Exact(op::BIT_OR_NUM),
            Store,
            Exact(op::MOVE),
            Exact(op::MOVE),
        ],
    ),
    (
        SuperKind::GlobalGlobalSetPropMoveMove,
        &[
            Load,
            Load,
            Exact(op::SET_PROP_NAME),
            Exact(op::MOVE),
            Exact(op::MOVE),
        ],
    ),
    (
        SuperKind::AddStoreMoveMove,
        &[Exact(op::ADD_NUM), Store, Exact(op::MOVE), Exact(op::MOVE)],
    ),
    (
        SuperKind::GlobalImmLtJumpIfFalse,
        &[
            Load,
            Exact(op::LOAD_IMM),
            Exact(op::LT_NUM),
            Exact(op::JUMP_IF_FALSE),
        ],
    ),
    (
        SuperKind::GlobalImmGtJumpIfFalse,
        &[
            Load,
            Exact(op::LOAD_IMM),
            Exact(op::GT_NUM),
            Exact(op::JUMP_IF_FALSE),
        ],
    ),
    (
        SuperKind::GlobalImmLeJumpIfFalse,
        &[
            Load,
            Exact(op::LOAD_IMM),
            Exact(op::LE_NUM),
            Exact(op::JUMP_IF_FALSE),
        ],
    ),
    (
        SuperKind::GlobalImmGeJumpIfFalse,
        &[
            Load,
            Exact(op::LOAD_IMM),
            Exact(op::GE_NUM),
            Exact(op::JUMP_IF_FALSE),
        ],
    ),
    (
        SuperKind::GlobalImmLtJumpIfTrue,
        &[
            Load,
            Exact(op::LOAD_IMM),
            Exact(op::LT_NUM),
            Exact(op::JUMP_IF_TRUE),
        ],
    ),
    (
        SuperKind::GlobalGlobalAddStore,
        &[Load, Load, Exact(op::ADD_NUM), Store],
    ),
    (
        SuperKind::GlobalGlobalGetProp,
        &[Load, Load, Exact(op::GET_PROP_NAME)],
    ),
    (
        SuperKind::GlobalGetPropAdd,
        &[Load, Exact(op::GET_PROP_NAME), Exact(op::ADD_NUM)],
    ),
    (SuperKind::GlobalGetProp, &[Load, Exact(op::GET_PROP_NAME)]),
    (
        SuperKind::ImmAddStoreLocal,
        &[
            Exact(op::LOAD_IMM),
            Exact(op::ADD_NUM),
            Exact(op::STORE_LOCAL),
        ],
    ),
    (
        SuperKind::LoadLocalAddStoreLocal,
        &[
            Exact(op::LOAD_LOCAL),
            Exact(op::ADD_NUM),
            Exact(op::STORE_LOCAL),
        ],
    ),
    (
        SuperKind::ImmOrStoreLocal,
        &[
            Exact(op::LOAD_IMM),
            Exact(op::BIT_OR_NUM),
            Exact(op::STORE_LOCAL),
        ],
    ),
    (
        SuperKind::LtJumpIfFalse,
        &[Exact(op::LT_NUM), Exact(op::JUMP_IF_FALSE)],
    ),
    (
        SuperKind::GtJumpIfFalse,
        &[Exact(op::GT_NUM), Exact(op::JUMP_IF_FALSE)],
    ),
    (
        SuperKind::LeJumpIfFalse,
        &[Exact(op::LE_NUM), Exact(op::JUMP_IF_FALSE)],
    ),
    (
        SuperKind::GeJumpIfFalse,
        &[Exact(op::GE_NUM), Exact(op::JUMP_IF_FALSE)],
    ),
    (
        SuperKind::LtJumpIfTrue,
        &[Exact(op::LT_NUM), Exact(op::JUMP_IF_TRUE)],
    ),
    (
        SuperKind::IntGetPropAdd,
        &[Exact(op::INT_GET_PROP), Exact(op::INT_ADD)],
    ),
    (
        SuperKind::IntGetIndexAdd,
        &[Exact(op::INT_GET_INDEX), Exact(op::INT_ADD)],
    ),
    (
        SuperKind::MemberAddImmSetProp,
        &[
            Load,
            Exact(op::GET_PROP_NAME),
            Exact(op::LOAD_IMM),
            Exact(op::ADD_NUM),
            Exact(op::SET_PROP_NAME),
        ],
    ),
    (
        SuperKind::MemberAddRegSetProp,
        &[
            Load,
            Exact(op::GET_PROP_NAME),
            Load,
            Exact(op::ADD_NUM),
            Exact(op::SET_PROP_NAME),
        ],
    ),
    (
        SuperKind::LocalIncStoreJump,
        &[
            Exact(op::LOAD_LOCAL),
            Exact(op::INC),
            Exact(op::STORE_LOCAL),
            Exact(op::JUMP),
        ],
    ),
    (
        SuperKind::GlobalGlobalGetPropAddStore,
        &[
            Load,
            Load,
            Exact(op::GET_PROP_NAME),
            Exact(op::ADD_NUM),
            Store,
        ],
    ),
    (
        SuperKind::AddMaskedIndexPropStore,
        &[
            Load,
            Load,
            Load,
            Exact(op::LOAD_IMM),
            Exact(op::BIT_AND_NUM),
            Exact(op::GET_INDEX),
            Exact(op::GET_PROP_NAME),
            Exact(op::ADD_NUM),
            Store,
        ],
    ),
    (
        SuperKind::SwitchCompareJump,
        &[
            Exact(op::LOAD_IMM),
            Exact(op::STRICT_EQ),
            Exact(op::JUMP_IF_TRUE),
        ],
    ),
    (
        SuperKind::LoadGetPropStore,
        &[Load, Exact(op::GET_PROP_NAME), Store],
    ),
    (
        SuperKind::AddSumStore,
        &[
            Load,
            Load,
            Load,
            Exact(op::ADD_NUM),
            Load,
            Exact(op::ADD_NUM),
            Exact(op::ADD_NUM),
            Store,
        ],
    ),
    (
        SuperKind::AddComputedStore,
        &[
            Load,
            Load,
            Load,
            Exact(op::GET_INDEX),
            Exact(op::ADD_NUM),
            Store,
        ],
    ),
    (
        SuperKind::LoadLoadAndStore,
        &[Load, Load, Exact(op::BIT_AND_NUM), Store],
    ),
    (
        SuperKind::AddNestedMaskedIndex,
        &[
            Load,
            Load,
            Load,
            Load,
            Exact(op::LOAD_IMM),
            Exact(op::BIT_AND_NUM),
            Exact(op::GET_INDEX),
            Exact(op::GET_INDEX),
            Exact(op::ADD_NUM),
        ],
    ),
    (
        SuperKind::LoadLoadSetProp,
        &[Load, Load, Exact(op::SET_PROP_NAME)],
    ),
];

#[derive(Clone, Copy)]
struct Decoded {
    start: usize,
    len: usize,
    opcode: u8,
    a: u8,
    b: u8,
    c: u8,
    imm: u32,
}

fn is_jump(opcode: u8) -> bool {
    matches!(
        opcode,
        op::JUMP
            | op::JUMP_IF_FALSE
            | op::JUMP_IF_TRUE
            | op::JUMP_IF_NOT_NULLISH
            | op::INT_JUMP_IF_FALSE_LT
            | op::INT_JUMP_IF_FALSE_LE
            | op::INT_JUMP_IF_FALSE_GT
            | op::INT_JUMP_IF_FALSE_GE
            | op::INT_INC_JUMP
            | op::INT_DEC_JUMP
            | op::BUILDER_ENTER
            | op::FOR_IN_NEXT
            | op::TRY_PUSH
            | op::TRY_PUSH_FINALLY
            | op::FOR_OF_BEGIN
            | op::FOR_OF_NEXT
            | op::ITER_BEGIN
    )
}

fn decode(code: &[u32]) -> Vec<Decoded> {
    let mut decoded = Vec::new();
    let mut ip = 0;
    while ip < code.len() {
        let (opcode, a, b, c) = unpack(code[ip]);
        let len = if has_imm(opcode) { 2 } else { 1 };
        if ip + len > code.len() {
            break;
        }
        let imm = if len == 2 { code[ip + 1] } else { 0 };
        decoded.push(Decoded {
            start: ip,
            len,
            opcode,
            a,
            b,
            c,
            imm,
        });
        ip += len;
    }
    decoded
}

fn matches(
    decoded: &[Decoded],
    at: usize,
    pattern: &[PatternElem],
    protected: &HashSet<usize>,
) -> bool {
    if at + pattern.len() > decoded.len() {
        return false;
    }
    for (offset, expected) in pattern.iter().enumerate() {
        let instruction = decoded[at + offset];
        if !expected.matches(instruction.opcode) {
            return false;
        }
        if offset > 0 && protected.contains(&instruction.start) {
            return false;
        }
    }
    true
}

pub fn fuse_chunk(chunk: &mut Chunk) {
    if chunk.code.is_empty() {
        return;
    }
    let decoded = decode(&chunk.code);
    let mut protected = HashSet::new();
    for instruction in &decoded {
        if is_jump(instruction.opcode) {
            protected.insert(instruction.imm as usize);
        }
    }
    let old_len = chunk.code.len();
    let mut new_code = Vec::with_capacity(chunk.code.len());
    let mut remap = vec![None; old_len + 1];
    let mut jump_patches: Vec<(usize, usize)> = Vec::new();
    let mut supers: Vec<SuperInsn> = Vec::new();
    let mut index = 0;
    while index < decoded.len() {
        let mut best: Option<(SuperKind, &'static [PatternElem])> = None;
        for (kind, pattern) in PATTERNS {
            if pattern.len() >= 2
                && matches(&decoded, index, pattern, &protected)
                && best.is_none_or(|(_, current)| pattern.len() > current.len())
            {
                best = Some((*kind, pattern));
            }
        }
        if let Some((kind, pattern)) = best {
            let start = decoded[index].start;
            remap[start] = Some(new_code.len());
            let super_index = supers.len();
            let steps: Vec<SuperStep> = decoded[index..index + pattern.len()]
                .iter()
                .map(|instruction| SuperStep {
                    opcode: instruction.opcode,
                    a: instruction.a,
                    b: instruction.b,
                    c: instruction.c,
                    imm: instruction.imm,
                })
                .collect();
            supers.push(SuperInsn::make(kind, &steps));
            new_code.push(pack(super_op(kind), 0, 0, 0));
            new_code.push(super_index as u32);
            index += pattern.len();
        } else {
            let instruction = decoded[index];
            remap[instruction.start] = Some(new_code.len());
            new_code.push(pack(
                instruction.opcode,
                instruction.a,
                instruction.b,
                instruction.c,
            ));
            if instruction.len == 2 {
                if is_jump(instruction.opcode) {
                    jump_patches.push((new_code.len(), instruction.imm as usize));
                    new_code.push(0);
                } else {
                    new_code.push(instruction.imm);
                }
            }
            index += 1;
        }
    }
    remap[old_len] = Some(new_code.len());
    let map_target = |target: usize| -> u32 {
        remap
            .get(target)
            .and_then(|mapped| *mapped)
            .unwrap_or(target) as u32
    };
    for (position, target) in jump_patches {
        new_code[position] = map_target(target);
    }
    for super_insn in &mut supers {
        for step in super_insn.steps.iter_mut() {
            if is_jump(step.opcode) {
                step.imm = map_target(step.imm as usize);
            }
        }
    }
    for region in &mut chunk.int_regions {
        region.fallback = map_target(region.fallback as usize);
        region.exit = map_target(region.exit as usize);
    }
    chunk.code = new_code;
    chunk.supers = supers;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm2::bytecode::Chunk;

    fn empty_chunk(code: Vec<u32>) -> Chunk {
        Chunk {
            code,
            consts: Vec::new(),
            registers: 4,
            strict: false,
            dynamic_env: false,
            params: 0,
            scopes: Vec::new(),
            functions: Vec::new(),
            hoisted: Vec::new(),
            member_cells: Vec::new(),
            member_primitives: Vec::new(),
            global_names: Vec::new(),
            binding_cells: Vec::new(),
            call_cells: Vec::new(),
            supers: Vec::new(),
            int_regions: Vec::new(),
            has_int_regions: false,
            templates: Vec::new(),
            object_sites: Vec::new(),
            fast_objects: Vec::new(),
            template_objects: Vec::new(),
            classes: Vec::new(),
            context_free: false,
            env_leaf: false,
            method_leaf: false,
            needs_this: false,
            this_slot: None,
            script_slots: Vec::new().into_boxed_slice(),
            script_flushes: Vec::new(),
            rest_param: None,
        }
    }

    #[test]
    fn fusion_is_a_noop_when_no_pattern_matches() {
        let code = vec![
            pack(op::LOAD_UNDEFINED, 1, 0, 0),
            pack(op::LOAD_NULL, 2, 0, 0),
        ];
        let mut chunk = empty_chunk(code.clone());
        fuse_chunk(&mut chunk);
        assert_eq!(chunk.code, code);
        assert!(chunk.supers.is_empty());
    }

    #[test]
    fn fusion_rewrites_a_matching_pattern_and_remaps_jumps() {
        let code = vec![
            pack(op::LOAD_IMM, 1, 0, 0),
            7,
            pack(op::ADD_NUM, 2, 1, 2),
            pack(op::STORE_LOCAL, 3, 2, 0),
            pack(op::JUMP, 0, 0, 0),
            0,
        ];
        let mut chunk = empty_chunk(code);
        fuse_chunk(&mut chunk);
        assert_eq!(chunk.supers.len(), 1);
        assert_eq!(chunk.supers[0].steps().len(), 3);
        let (opcode, _, _, _) = unpack(chunk.code[0]);
        assert_eq!(opcode, op::SUPER_IMM_ADD_STORE_LOCAL);
    }

    #[test]
    fn local_loop_test_fuses_with_local_load_step() {
        let code = vec![
            pack(op::LOAD_LOCAL, 1, 2, 0),
            pack(op::LOAD_IMM, 3, 0, 0),
            10,
            pack(op::LT_NUM, 4, 1, 3),
            pack(op::JUMP_IF_FALSE, 4, 0, 0),
            6,
        ];
        let mut chunk = empty_chunk(code);
        fuse_chunk(&mut chunk);
        assert_eq!(chunk.supers.len(), 1);
        let insn = &chunk.supers[0];
        assert_eq!(insn.kind, SuperKind::GlobalImmLtJumpIfFalse);
        let steps = insn.steps();
        assert_eq!(steps[0].opcode, op::LOAD_LOCAL);
        assert_eq!((steps[0].a, steps[0].b), (1, 2));
        assert_eq!(steps[1].opcode, op::LOAD_IMM);
        assert_eq!(steps[2].opcode, op::LT_NUM);
        assert_eq!(steps[3].opcode, op::JUMP_IF_FALSE);
        let (opcode, _, _, _) = unpack(chunk.code[0]);
        assert_eq!(opcode, op::SUPER_GLOBAL_IMM_LT_JUMP_IF_FALSE);
    }

    #[test]
    fn mixed_global_and_local_operands_fuse_with_actual_opcodes() {
        let code = vec![
            pack(op::LOAD_LOCAL, 1, 2, 0),
            pack(op::LOAD_GLOBAL, 3, 0, 0),
            0,
            pack(op::ADD_NUM, 4, 1, 3),
            pack(op::STORE_LOCAL, 5, 4, 0),
        ];
        let mut chunk = empty_chunk(code);
        fuse_chunk(&mut chunk);
        assert_eq!(chunk.supers.len(), 1);
        let insn = &chunk.supers[0];
        assert_eq!(insn.kind, SuperKind::GlobalGlobalAddStore);
        let steps = insn.steps();
        assert_eq!(steps[0].opcode, op::LOAD_LOCAL);
        assert_eq!(steps[1].opcode, op::LOAD_GLOBAL);
        assert_eq!(steps[1].imm, 0);
        assert_eq!(steps[2].opcode, op::ADD_NUM);
        assert_eq!(steps[3].opcode, op::STORE_LOCAL);
        assert_eq!((steps[3].a, steps[3].b), (5, 4));
    }

    #[test]
    fn longer_pattern_keeps_precedence_over_local_shortcut() {
        let code = vec![
            pack(op::LOAD_IMM, 1, 0, 0),
            12,
            pack(op::BIT_OR_NUM, 2, 1, 3),
            pack(op::STORE_LOCAL, 4, 2, 0),
            pack(op::MOVE, 5, 2, 0),
            pack(op::MOVE, 6, 2, 0),
        ];
        let mut chunk = empty_chunk(code);
        fuse_chunk(&mut chunk);
        assert_eq!(chunk.supers.len(), 1);
        assert_eq!(chunk.supers[0].kind, SuperKind::ImmOrStoreMoveMove);
        assert_eq!(chunk.supers[0].steps()[2].opcode, op::STORE_LOCAL);
    }

    #[test]
    fn pattern_table_has_no_duplicate_element_sequences() {
        for (index, (_, pattern)) in PATTERNS.iter().enumerate() {
            for (other, (_, other_pattern)) in PATTERNS.iter().enumerate().skip(index + 1) {
                assert_ne!(
                    *pattern, *other_pattern,
                    "patterns at {index} and {other} are identical"
                );
            }
        }
    }
}
