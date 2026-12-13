use super::*;

/// Render a compiled body for `--print-bytecode` (the Cut 5 debugging
/// tool): the binding layout header, then one line per step. Jump targets
/// are the already-resolved step indices (the fixups were applied at
/// compile end).
pub fn debug_print_body(body: &CompiledBody) {
    if let Some(scope) = &body.scope {
        println!(
            "frame: {} slots, arity {}, {} tdz marks",
            scope.frame_size,
            scope.arity,
            scope.tdz_store.len()
        );
        let mut slots: Vec<_> = scope.slots.iter().collect();
        slots.sort_by_key(|(_, slot)| **slot);
        for (name, slot) in slots {
            println!("  slot {slot}: {}", crux::lookup(*name).to_string_lossy());
        }
    }
    if let Some(globals) = &body.script_globals {
        let mut names: Vec<String> = globals
            .iter()
            .map(|name| crux::lookup(*name).to_string_lossy())
            .collect();
        names.sort();
        println!("script globals: {}", names.join(", "))
    }
    println!("env_constant: {}", body.env_constant);
    for (index, step) in body.steps.iter().enumerate() {
        // A `FunctionDeclInit` carries the whole declaration AST; print just
        // the binding so the step stream stays readable.
        if let Step::FunctionDeclInit {
            name,
            frame_slot,
            context_slot,
            ..
        } = step
        {
            println!(
                "{index:4}: FunctionDeclInit({} -> frame {frame_slot:?}, context {context_slot:?})",
                crux::lookup(*name).to_string_lossy()
            );
        } else if let Step::PushConst(pool) = step {
            // Show what the index resolves to in the body's constant pool.
            match body.consts.get(*pool as usize) {
                Some(value) => println!("{index:4}: PushConst({pool}) = {value:?}"),
                None => println!("{index:4}: PushConst({pool}) = <missing>"),
            }
        } else {
            println!("{index:4}: {step:?}");
        }
    }
}

/// The pretty-printed step stream as a String — the `--print-bytecode` dump
/// without capturing stdout, so hosts (the CLI, wasm bindings) can render it
/// themselves.
pub fn debug_body_to_string(body: &CompiledBody) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if let Some(scope) = &body.scope {
        writeln!(
            out,
            "frame: {} slots, arity {}, {} tdz marks",
            scope.frame_size,
            scope.arity,
            scope.tdz_store.len()
        )
        .ok();
        let mut slots: Vec<_> = scope.slots.iter().collect();
        slots.sort_by_key(|(_, slot)| **slot);
        for (name, slot) in slots {
            writeln!(
                out,
                "  slot {slot}: {}",
                crux::lookup(*name).to_string_lossy()
            )
            .ok();
        }
    }
    if let Some(globals) = &body.script_globals {
        let mut names: Vec<String> = globals
            .iter()
            .map(|name| crux::lookup(*name).to_string_lossy())
            .collect();
        names.sort();
        writeln!(out, "script globals: {}", names.join(", ")).ok();
    }
    writeln!(out, "env_constant: {}", body.env_constant).ok();
    for (index, step) in body.steps.iter().enumerate() {
        if let Step::FunctionDeclInit {
            name,
            frame_slot,
            context_slot,
            ..
        } = step
        {
            writeln!(
                out,
                "{index:4}: FunctionDeclInit({} -> frame {frame_slot:?}, context {context_slot:?})",
                crux::lookup(*name).to_string_lossy()
            )
            .ok();
        } else if let Step::PushConst(pool) = step {
            // Show what the index resolves to in the body's constant pool.
            match body.consts.get(*pool as usize) {
                Some(value) => writeln!(out, "{index:4}: PushConst({pool}) = {value:?}").ok(),
                None => writeln!(out, "{index:4}: PushConst({pool}) = <missing>").ok(),
            };
        } else {
            writeln!(out, "{index:4}: {step:?}").ok();
        }
    }
    out
}
