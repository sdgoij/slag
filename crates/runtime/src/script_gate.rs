//! Shared AST gate for certified top-level scripts.
//!
//! Certifies a script for the fast-script binding paths: direct global-object
//! access for every declared `var`/function name, and (when `slot_allowed`)
//! frame slots for the declared vars. The default IR compiler and VM2 consume
//! the same analysis and predicates so both engines agree on which scripts
//! qualify and on the slot order.

use std::collections::{HashMap, HashSet};

use crux::string::JsString;
use syntax::ast::{
    Argument, ArrayElement, AssignOp, BindingElement, BindingPattern, Block, Expr, ExprKind,
    ForBinding, ForInit, MemberProperty, ObjectProperty, PropertyName, Stmt, StmtKind, VarDeclKind,
};

/// A top-level script's certified binding analysis.
///
/// `None` when a construct could change binding resolution entirely (a `with`,
/// a `switch` with lexical cases, a destructuring catch parameter, or a direct
/// `eval` call), and for a `try`/`catch` whose catch parameter shares a
/// declared top-level name — the handler's reference must resolve to the
/// parameter, not to the global object. Otherwise the script qualifies for the
/// direct global-object path, and `slot_allowed` says whether its declared
/// vars can live in frame slots.
pub(crate) struct ScriptGate {
    /// The declared var/function names in slot layout order.
    pub(crate) declared: Vec<crux::AtomId>,
    /// Declared names that get frame slots (certified functions excluded), in
    /// slot order.
    pub(crate) slot_names: Vec<crux::AtomId>,
    /// The vars the script assigns (initializer, `=`/compound, `++`/`--`,
    /// for-of/for-in heads): only these need the epilogue write-back.
    pub(crate) assigned: HashSet<crux::AtomId>,
    /// The global-blind top-level function names.
    pub(crate) certified: HashSet<crux::AtomId>,
    /// Per-var certified-value info: a var assigned a certified value may be
    /// called without a sync point.
    pub(crate) var_certs: HashMap<crux::AtomId, bool>,
    /// Whether the script qualifies for frame slots: at least one slot name
    /// and the slot gate allows every statement.
    pub(crate) slot_allowed: bool,
}

/// Analyze a top-level script for the certified binding paths.
pub(crate) fn analyze_script(stmts: &[Stmt]) -> Option<ScriptGate> {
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
    let slot_names: Vec<crux::AtomId> = names
        .iter()
        .copied()
        .filter(|name| !certified.contains(name))
        .collect();
    // A script with nothing to slotify (no declared `var` name outside the
    // certified functions) gets no frame and stays on the ordinary path: the
    // certified-script machinery exists to keep declared vars in slots, and a
    // zero-slot frame would only change which engine runs the body.
    let slot_allowed = !slot_names.is_empty() && script_slots_allows(stmts, &declared, &certified);
    Some(ScriptGate {
        declared: names,
        slot_names,
        assigned,
        certified,
        var_certs,
        slot_allowed,
    })
}

/// The vars the script assigns (initializers, `=`/compound assignments,
/// `++`/`--`, for-of heads) — the epilogue write-back set (Cut 16).
/// Collected as a prepass: the certified-function analysis needs it to
/// reject assignments to certified names, and the slot scan needs it
/// read-only. Mirrors the assignments the slot scan records; a destructuring
/// pattern keeps the script off the frame path either way, so only Ident
/// targets are collected.
pub(crate) fn collect_script_assigned(stmts: &[Stmt], assigned: &mut HashSet<crux::AtomId>) {
    for stmt in stmts {
        collect_assigned_stmt(stmt, assigned);
    }
}

pub(crate) fn collect_assigned_stmt(stmt: &Stmt, assigned: &mut HashSet<crux::AtomId>) {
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
            }
        }
        StmtKind::Empty | StmtKind::Debugger | StmtKind::Break(_) | StmtKind::Continue(_) => {}
        // A function body can assign a declared name (an uncertified
        // function's write lands on the global object) — the prepass must
        // walk it so the fused-call never-assigned check sees the write.
        StmtKind::FunctionDecl(function) => collect_assigned_stmts(&function.body.stmts, assigned),
    }
}

pub(crate) fn collect_assigned_stmts(stmts: &[Stmt], assigned: &mut HashSet<crux::AtomId>) {
    for stmt in stmts {
        collect_assigned_stmt(stmt, assigned);
    }
}

pub(crate) fn collect_assigned_expr(expr: &Expr, assigned: &mut HashSet<crux::AtomId>) {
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
                    ObjectProperty::Method { .. }
                    | ObjectProperty::Get { .. }
                    | ObjectProperty::Set { .. } => {}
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

/// Record the name an assignment/update writes: an identifier target (or a
/// parenthesized identifier); member/array targets write properties, not
/// the object's binding.
pub(crate) fn record_assign_target(expr: &Expr, assigned: &mut HashSet<crux::AtomId>) {
    match &expr.kind {
        ExprKind::Ident(name) => {
            assigned.insert(*name);
        }
        ExprKind::Paren(inner) => record_assign_target(inner, assigned),
        _ => {}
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
pub(crate) fn expr_assigns_name(expr: &Expr, name: crux::AtomId) -> bool {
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
pub(crate) fn stmt_may_call(stmt: &Stmt) -> bool {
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

pub(crate) fn expr_contains_call(expr: &Expr) -> bool {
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

/// Whether a nested block declares a function or class whose name is also a
/// declared top-level binding. Such a declaration shadows the top-level
/// binding for the block's extent, but the fast-script compiler resolves a
/// declared name to the global object / frame slot regardless of the open
/// block, so such a script must take the environment path.
pub(crate) fn block_decl_shadows_declared(
    stmts: &[Stmt],
    declared: &HashSet<crux::AtomId>,
) -> bool {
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
pub(crate) fn script_slots_allows(
    stmts: &[Stmt],
    declared: &HashSet<crux::AtomId>,
    certified: &HashSet<crux::AtomId>,
) -> bool {
    stmts
        .iter()
        .all(|stmt| script_slots_stmt_allows(stmt, declared, certified))
}

pub(crate) fn script_slots_stmt_allows(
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
pub(crate) fn script_assignment_target_allows(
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

pub(crate) fn script_slots_expr_allows(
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
pub(crate) fn script_call_is_certified(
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

pub(crate) fn script_scan_allows(stmts: &[Stmt], catch_params: &mut Vec<crux::AtomId>) -> bool {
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
mod tests {
    use super::*;
    use crate::ir::compile_statements;

    fn atoms(names: &[&str]) -> Vec<crux::AtomId> {
        names.iter().map(|name| crux::intern_utf8(name)).collect()
    }

    fn set(names: &[&str]) -> HashSet<crux::AtomId> {
        atoms(names).into_iter().collect()
    }

    fn analyze(source: &str) -> Option<ScriptGate> {
        let program = parser::parse_script(source).expect("parse");
        analyze_script(&program.body)
    }

    fn assert_matches_default_compiler(source: &str, gate: Option<&ScriptGate>) {
        let program = parser::parse_script(source).expect("parse");
        let body = compile_statements(&program.body, false, true, false).expect("compile");
        match gate {
            None => {
                assert!(body.script_globals.is_none(), "source: {source}");
                assert!(body.scope.is_none(), "source: {source}");
            }
            Some(gate) => {
                let expected: HashSet<crux::AtomId> = gate.declared.iter().copied().collect();
                assert_eq!(
                    body.script_globals.as_ref(),
                    Some(&expected),
                    "source: {source}"
                );
                assert_eq!(body.scope.is_some(), gate.slot_allowed, "source: {source}");
                if let Some(scope) = &body.scope {
                    assert_eq!(scope.frame_size, gate.slot_names.len(), "source: {source}");
                    assert_eq!(scope.arity, 0, "source: {source}");
                    assert!(scope.tdz_store.iter().all(|tdz| !*tdz), "source: {source}");
                    for (slot, name) in gate.slot_names.iter().enumerate() {
                        assert_eq!(scope.slots.get(name), Some(&slot), "source: {source}");
                    }
                }
            }
        }
    }

    fn expect_gate(
        source: &str,
        declared: &[&str],
        slot_names: &[&str],
        assigned: &[&str],
        certified: &[&str],
        slot_allowed: bool,
    ) {
        let gate = analyze(source).unwrap_or_else(|| panic!("gate bailed: {source}"));
        assert_eq!(gate.declared, atoms(declared), "source: {source}");
        assert_eq!(gate.slot_names, atoms(slot_names), "source: {source}");
        assert_eq!(gate.assigned, set(assigned), "source: {source}");
        assert_eq!(gate.certified, set(certified), "source: {source}");
        assert_eq!(gate.slot_allowed, slot_allowed, "source: {source}");
        assert_matches_default_compiler(source, Some(&gate));
    }

    #[test]
    fn gate_table_matches_default_compiler() {
        expect_gate(
            "var s = 0; for (var i = 0; i < 10; i++) { s = (s + i) | 0; }",
            &["s", "i"],
            &["s", "i"],
            &["s", "i"],
            &[],
            true,
        );
        expect_gate(
            "function f() { return 1; } var x = f();",
            &["f", "x"],
            &["x"],
            &["x"],
            &["f"],
            true,
        );
        expect_gate(
            "function f() { return x; } var x = 1;",
            &["f", "x"],
            &["f", "x"],
            &["x"],
            &[],
            false,
        );
        expect_gate(
            "var x = 0; var f = function () { return x; }; f();",
            &["x", "f"],
            &["x", "f"],
            &["x", "f"],
            &[],
            false,
        );
        expect_gate(
            "var x = 1; globalThis.x = 2;",
            &["x"],
            &["x"],
            &["x"],
            &[],
            false,
        );
        expect_gate(
            "var x = 1; var g = this;",
            &["x", "g"],
            &["x", "g"],
            &["x", "g"],
            &[],
            false,
        );
        expect_gate("var x = 1; this.x = 2;", &["x"], &["x"], &["x"], &[], false);
        expect_gate("var o = {}; o.x = 1; o", &["o"], &["o"], &["o"], &[], true);
        expect_gate("var {a} = {a: 1};", &["a"], &["a"], &[], &[], false);
        expect_gate("var a = 0; [a] = [1];", &["a"], &["a"], &["a"], &[], false);
        expect_gate(
            "class C {} var x = 1;",
            &["x"],
            &["x"],
            &["x", "C"],
            &[],
            false,
        );
        expect_gate(
            "try { } catch (e) { } var x = 1;",
            &["x"],
            &["x"],
            &["x"],
            &[],
            false,
        );
        expect_gate(
            "var x = 0; for (var k in {}) { x = x + k; }",
            &["x", "k"],
            &["x", "k"],
            &["x", "k"],
            &[],
            true,
        );
        expect_gate(
            "var f = function () { return 1; }; f();",
            &["f"],
            &["f"],
            &["f"],
            &[],
            true,
        );
    }

    #[test]
    fn gate_bails_on_hard_shapes() {
        for source in [
            "let x = 1; var y = x;",
            "switch (1) { case 1: break; } var x = 1;",
            "var x = 0; eval(\"1\");",
            "try { } catch (x) { } var x = 1;",
            "var f = 1; { function f() {} }",
            "var x = 0; with ({}) { x = 1; }",
        ] {
            let gate = analyze(source);
            assert!(gate.is_none(), "source: {source}");
            assert_matches_default_compiler(source, gate.as_ref());
        }
    }

    #[test]
    fn certified_value_vars_are_recorded() {
        let gate = analyze("var f = function () { return 1; }; f();").expect("gate");
        let f = crux::intern_utf8("f");
        assert_eq!(gate.var_certs.get(&f), Some(&true));
        let call = parser::parse_script("f()").expect("parse");
        let StmtKind::Expr(expr) = &call.body[0].kind else {
            panic!("expected expression statement");
        };
        let ExprKind::Call(call) = &expr.kind else {
            panic!("expected call");
        };
        assert!(script_call_is_certified(
            &call.callee,
            &gate.certified,
            &gate.var_certs
        ));
    }
}
