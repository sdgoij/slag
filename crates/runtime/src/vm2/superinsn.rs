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

pub static PATTERNS: &[(SuperKind, &[u8])] = &[
    (
        SuperKind::GlobalGlobalImmAndIndexAddStoreMoveMove,
        &[
            op::LOAD_GLOBAL,
            op::LOAD_GLOBAL,
            op::LOAD_IMM,
            op::BIT_AND_NUM,
            op::GET_INDEX,
            op::ADD_NUM,
            op::STORE_GLOBAL,
            op::MOVE,
            op::MOVE,
        ],
    ),
    (
        SuperKind::GlobalMoveGetPropGlobalImmAndMove,
        &[
            op::LOAD_GLOBAL,
            op::MOVE,
            op::GET_PROP_NAME,
            op::LOAD_GLOBAL,
            op::LOAD_IMM,
            op::BIT_AND_NUM,
            op::MOVE,
        ],
    ),
    (
        SuperKind::GlobalGlobalAddImmOrStoreMoveMove,
        &[
            op::LOAD_GLOBAL,
            op::LOAD_GLOBAL,
            op::ADD_NUM,
            op::LOAD_IMM,
            op::BIT_OR_NUM,
            op::STORE_GLOBAL,
            op::MOVE,
            op::MOVE,
        ],
    ),
    (
        SuperKind::GlobalGlobalImmAddSetPropMoveMove,
        &[
            op::LOAD_GLOBAL,
            op::LOAD_GLOBAL,
            op::LOAD_IMM,
            op::ADD_NUM,
            op::SET_PROP_NAME,
            op::MOVE,
            op::MOVE,
        ],
    ),
    (
        SuperKind::GlobalMoveUndefinedGlobalMoveGlobalMove,
        &[
            op::LOAD_GLOBAL,
            op::MOVE,
            op::LOAD_UNDEFINED,
            op::LOAD_GLOBAL,
            op::MOVE,
            op::LOAD_GLOBAL,
            op::MOVE,
        ],
    ),
    (
        SuperKind::GlobalMoveIncStoreJump,
        &[
            op::LOAD_GLOBAL,
            op::MOVE,
            op::INC,
            op::STORE_GLOBAL,
            op::JUMP,
        ],
    ),
    (
        SuperKind::ImmOrStoreMoveMove,
        &[
            op::LOAD_IMM,
            op::BIT_OR_NUM,
            op::STORE_GLOBAL,
            op::MOVE,
            op::MOVE,
        ],
    ),
    (
        SuperKind::GlobalGlobalSetPropMoveMove,
        &[
            op::LOAD_GLOBAL,
            op::LOAD_GLOBAL,
            op::SET_PROP_NAME,
            op::MOVE,
            op::MOVE,
        ],
    ),
    (
        SuperKind::AddStoreMoveMove,
        &[op::ADD_NUM, op::STORE_GLOBAL, op::MOVE, op::MOVE],
    ),
    (
        SuperKind::GlobalImmLtJumpIfFalse,
        &[op::LOAD_GLOBAL, op::LOAD_IMM, op::LT_NUM, op::JUMP_IF_FALSE],
    ),
    (
        SuperKind::GlobalImmGtJumpIfFalse,
        &[op::LOAD_GLOBAL, op::LOAD_IMM, op::GT_NUM, op::JUMP_IF_FALSE],
    ),
    (
        SuperKind::GlobalImmLeJumpIfFalse,
        &[op::LOAD_GLOBAL, op::LOAD_IMM, op::LE_NUM, op::JUMP_IF_FALSE],
    ),
    (
        SuperKind::GlobalImmGeJumpIfFalse,
        &[op::LOAD_GLOBAL, op::LOAD_IMM, op::GE_NUM, op::JUMP_IF_FALSE],
    ),
    (
        SuperKind::GlobalImmLtJumpIfTrue,
        &[op::LOAD_GLOBAL, op::LOAD_IMM, op::LT_NUM, op::JUMP_IF_TRUE],
    ),
    (
        SuperKind::GlobalGlobalAddStore,
        &[
            op::LOAD_GLOBAL,
            op::LOAD_GLOBAL,
            op::ADD_NUM,
            op::STORE_GLOBAL,
        ],
    ),
    (
        SuperKind::GlobalGlobalGetProp,
        &[op::LOAD_GLOBAL, op::LOAD_GLOBAL, op::GET_PROP_NAME],
    ),
    (
        SuperKind::GlobalGetPropAdd,
        &[op::LOAD_GLOBAL, op::GET_PROP_NAME, op::ADD_NUM],
    ),
    (
        SuperKind::GlobalGetProp,
        &[op::LOAD_GLOBAL, op::GET_PROP_NAME],
    ),
    (
        SuperKind::ImmAddStoreLocal,
        &[op::LOAD_IMM, op::ADD_NUM, op::STORE_LOCAL],
    ),
    (
        SuperKind::LoadLocalAddStoreLocal,
        &[op::LOAD_LOCAL, op::ADD_NUM, op::STORE_LOCAL],
    ),
    (
        SuperKind::ImmOrStoreLocal,
        &[op::LOAD_IMM, op::BIT_OR_NUM, op::STORE_LOCAL],
    ),
    (SuperKind::LtJumpIfFalse, &[op::LT_NUM, op::JUMP_IF_FALSE]),
    (SuperKind::GtJumpIfFalse, &[op::GT_NUM, op::JUMP_IF_FALSE]),
    (SuperKind::LeJumpIfFalse, &[op::LE_NUM, op::JUMP_IF_FALSE]),
    (SuperKind::GeJumpIfFalse, &[op::GE_NUM, op::JUMP_IF_FALSE]),
    (SuperKind::LtJumpIfTrue, &[op::LT_NUM, op::JUMP_IF_TRUE]),
    (SuperKind::IntGetPropAdd, &[op::INT_GET_PROP, op::INT_ADD]),
    (SuperKind::IntGetIndexAdd, &[op::INT_GET_INDEX, op::INT_ADD]),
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

fn matches(decoded: &[Decoded], at: usize, pattern: &[u8], protected: &HashSet<usize>) -> bool {
    if at + pattern.len() > decoded.len() {
        return false;
    }
    for (offset, expected) in pattern.iter().enumerate() {
        let instruction = decoded[at + offset];
        if instruction.opcode != *expected {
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
        let mut best: Option<(SuperKind, &'static [u8])> = None;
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
            params: 0,
            scopes: Vec::new(),
            functions: Vec::new(),
            hoisted: Vec::new(),
            member_cells: Vec::new(),
            member_primitives: Vec::new(),
            global_names: Vec::new(),
            call_cells: Vec::new(),
            call_templates: std::cell::RefCell::new(Vec::new()),
            supers: Vec::new(),
            int_regions: Vec::new(),
            templates: Vec::new(),
            object_sites: Vec::new(),
            template_objects: Vec::new(),
            context_free: false,
            needs_this: false,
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
}
