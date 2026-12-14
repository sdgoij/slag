//! Lower the existing `syntax::ast` to VM2 bytecode.
//!
//! Phase 1 compiles a *script body* only. Function declarations in that body
//! were already instantiated by `global_declaration_instantiation` before the
//! body runs, and calls (including calls to those functions) go through the
//! existing `crate::function::call`, so function bodies keep the `Step`/JIT
//! machinery. Anything this compiler cannot represent exactly is refused with
//! a `VM2 does not implement …` error rather than compiled to a wrong result.

use std::collections::HashMap;

use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::string::JsString;
use crux::value::Value;
use syntax::ast::{
    Argument, ArrayElement, AssignOp, BinaryOp, BindingPattern, ForInit, LogicalOp, MemberExpr,
    MemberProperty, ObjectProperty, Program, PropertyName, Stmt, StmtKind, UnaryOp, UpdateOp,
    VarDeclKind, VarDeclarator,
};

use super::bytecode::{Chunk, op};

/// Compile a script body. A top-level `function` declaration is a no-op here:
/// `global_declaration_instantiation` has already created and bound it.
pub fn compile_script(program: &Program, strict: bool) -> Result<Chunk, JsError> {
    // A `--gc-stress` collection runs after every allocation, and the pool is
    // boxed before the chunk is handed to the executor's root source. Suppress
    // those collections for the compile window exactly as the `Step` compiler
    // does (`CompilingGuard`).
    let _guard = crate::ir::CompilingGuard::new();
    let mut compiler = Compiler::new(strict);
    for stmt in &program.body {
        if matches!(stmt.kind, StmtKind::FunctionDecl(_)) {
            continue;
        }
        compiler.compile_stmt(stmt)?;
    }
    Ok(compiler.finish())
}

struct Compiler {
    code: Vec<u32>,
    consts: Vec<Value>,
    names: HashMap<crux::AtomId, u32>,
    numbers: HashMap<u64, u32>,
    strict: bool,
    next_reg: u16,
    max_reg: u16,
}

impl Compiler {
    fn new(strict: bool) -> Self {
        Self {
            code: Vec::new(),
            consts: Vec::new(),
            names: HashMap::new(),
            numbers: HashMap::new(),
            strict,
            // r0 is the script completion register; expression results live
            // above it.
            next_reg: 1,
            max_reg: 1,
        }
    }

    fn finish(self) -> Chunk {
        Chunk {
            code: self.code,
            consts: self.consts,
            registers: self.max_reg,
            strict: self.strict,
        }
    }

    fn unsupported<T>(&self, what: &str) -> Result<T, JsError> {
        Err(JsError::new(
            ErrorKind::SyntaxError,
            format!("VM2 does not implement {what}"),
        ))
    }

    // ---- emission ----

    fn emit(&mut self, op: u8, a: u8, b: u8, c: u8) -> usize {
        let at = self.code.len();
        self.code.push(super::bytecode::pack(op, a, b, c));
        at
    }

    fn emit_imm(&mut self, op: u8, a: u8, b: u8, c: u8, imm: u32) -> usize {
        let at = self.emit(op, a, b, c);
        self.code.push(imm);
        at
    }

    fn here(&self) -> u32 {
        self.code.len() as u32
    }

    fn patch(&mut self, instruction: usize, target: u32) {
        if let Some(slot) = self.code.get_mut(instruction + 1) {
            *slot = target;
        }
    }

    // ---- registers ----

    fn alloc(&mut self) -> Result<u8, JsError> {
        if self.next_reg > u8::MAX as u16 {
            return self.unsupported("more than 256 registers in one body");
        }
        let register = self.next_reg as u8;
        self.next_reg += 1;
        if self.next_reg > self.max_reg {
            self.max_reg = self.next_reg;
        }
        Ok(register)
    }

    fn alloc_range(&mut self, count: u16) -> Result<u8, JsError> {
        let base = self.next_reg;
        if base + count > u8::MAX as u16 + 1 {
            return self.unsupported("more than 256 registers in one body");
        }
        let register = base as u8;
        self.next_reg = base + count;
        if self.next_reg > self.max_reg {
            self.max_reg = self.next_reg;
        }
        Ok(register)
    }

    // ---- constants ----

    fn intern_name(&mut self, atom: crux::AtomId) -> u32 {
        if let Some(&index) = self.names.get(&atom) {
            return index;
        }
        let name = crux::lookup(atom);
        let index = self.consts.len() as u32;
        self.consts.push(Value::String(Handle::new(name)));
        self.names.insert(atom, index);
        index
    }

    fn intern_number(&mut self, number: f64) -> u32 {
        let bits = number.to_bits();
        if let Some(&index) = self.numbers.get(&bits) {
            return index;
        }
        let index = self.consts.len() as u32;
        self.consts.push(Value::Number(number));
        self.numbers.insert(bits, index);
        index
    }

    fn intern_string(&mut self, units: &[u16]) -> u32 {
        let index = self.consts.len() as u32;
        self.consts
            .push(Value::String(Handle::new(JsString::from_utf16(units))));
        index
    }

    fn intern_bigint(&mut self, value: &crux::BigInt) -> u32 {
        let index = self.consts.len() as u32;
        self.consts.push(Value::BigInt(Handle::new(value.clone())));
        index
    }

    // ---- expressions ----

    fn compile_expr(&mut self, expr: &syntax::ast::Expr) -> Result<u8, JsError> {
        use syntax::ast::ExprKind;
        match &expr.kind {
            ExprKind::Literal(literal) => self.compile_literal(literal),
            ExprKind::Ident(atom) => {
                let dest = self.alloc()?;
                let name = self.intern_name(*atom);
                self.emit_imm(op::LOAD_GLOBAL, dest, 0, 0, name);
                Ok(dest)
            }
            ExprKind::Paren(inner) => self.compile_expr(inner),
            ExprKind::Sequence(exprs) => {
                let dest = self.alloc()?;
                let base = self.next_reg;
                for item in exprs {
                    let value = self.compile_expr(item)?;
                    self.emit(op::MOVE, dest, value, 0);
                    self.next_reg = base;
                }
                Ok(dest)
            }
            ExprKind::Array(literal) => self.compile_array(literal),
            ExprKind::Object(literal) => self.compile_object(literal),
            ExprKind::Unary { op: unary, operand } => self.compile_unary(*unary, operand),
            ExprKind::Update { op, prefix, target } => self.compile_update(*op, *prefix, target),
            ExprKind::Binary {
                op: binary,
                left,
                right,
            } => self.compile_binary(*binary, left, right),
            ExprKind::Logical {
                op: logical,
                left,
                right,
            } => self.compile_logical(*logical, left, right),
            ExprKind::Assign {
                op: assign,
                target,
                value,
            } => self.compile_assign(*assign, target, value),
            ExprKind::Conditional {
                test,
                consequent,
                alternate,
            } => self.compile_conditional(test, consequent, alternate),
            ExprKind::Member(member) => self.compile_member(member),
            ExprKind::Call(call) => self.compile_call(call),
            ExprKind::This => self.unsupported("`this` at script top level"),
            ExprKind::Super => self.unsupported("`super`"),
            ExprKind::Function(_) => self.unsupported("function expressions"),
            ExprKind::Arrow { .. } => self.unsupported("arrow functions"),
            ExprKind::Class(_) => self.unsupported("class expressions"),
            ExprKind::New(_) => self.unsupported("`new` expressions"),
            ExprKind::PrivateIn { .. } => self.unsupported("private brand checks"),
            ExprKind::TaggedTemplate { .. } => self.unsupported("tagged templates"),
            ExprKind::Template(_) => self.unsupported("template literals"),
            ExprKind::Yield { .. } => self.unsupported("`yield`"),
            ExprKind::Await(_) => self.unsupported("`await`"),
            ExprKind::MetaProperty { .. } => self.unsupported("`new.target`/`import.meta`"),
            ExprKind::ImportCall { .. } => self.unsupported("dynamic `import()`"),
        }
    }

    fn compile_literal(&mut self, literal: &syntax::ast::Literal) -> Result<u8, JsError> {
        use syntax::ast::Literal;
        let dest = self.alloc()?;
        match literal {
            Literal::Null => {
                self.emit(op::LOAD_NULL, dest, 0, 0);
            }
            Literal::Boolean(true) => {
                self.emit(op::LOAD_TRUE, dest, 0, 0);
            }
            Literal::Boolean(false) => {
                self.emit(op::LOAD_FALSE, dest, 0, 0);
            }
            Literal::Number(number) => {
                // Preserve -0.0 and any non-integral or out-of-range value by
                // taking the constant pool; the immediate path is the common
                // integer literal.
                let small = *number >= i32::MIN as f64
                    && *number <= i32::MAX as f64
                    && number.fract() == 0.0
                    && !(*number == 0.0 && number.is_sign_negative());
                if small {
                    self.emit_imm(op::LOAD_IMM, dest, 0, 0, (*number as i32) as u32);
                } else {
                    let index = self.intern_number(*number);
                    self.emit_imm(op::LOAD_CONST, dest, 0, 0, index);
                }
            }
            Literal::Str(units) => {
                let index = self.intern_string(units);
                self.emit_imm(op::LOAD_CONST, dest, 0, 0, index);
            }
            Literal::BigInt(value) => {
                let index = self.intern_bigint(value);
                self.emit_imm(op::LOAD_CONST, dest, 0, 0, index);
            }
            Literal::RegExp { .. } => {
                return self.unsupported("regular expression literals");
            }
        }
        Ok(dest)
    }

    fn compile_unary(
        &mut self,
        unary: UnaryOp,
        operand: &syntax::ast::Expr,
    ) -> Result<u8, JsError> {
        use syntax::ast::ExprKind;
        let dest = self.alloc()?;
        match unary {
            UnaryOp::Delete => self.unsupported("`delete`"),
            UnaryOp::Void => {
                let base = self.next_reg;
                let _ = self.compile_expr(operand)?;
                self.next_reg = base;
                self.emit(op::LOAD_UNDEFINED, dest, 0, 0);
                Ok(dest)
            }
            UnaryOp::Typeof => {
                if let ExprKind::Ident(atom) = &operand.kind {
                    let name = self.intern_name(*atom);
                    self.emit_imm(op::TYPEOF_NAME, dest, 0, 0, name);
                } else {
                    let base = self.next_reg;
                    let value = self.compile_expr(operand)?;
                    self.emit(op::TYPEOF, dest, value, 0);
                    self.next_reg = base;
                }
                Ok(dest)
            }
            UnaryOp::Plus => self.compile_unary_value(unary, operand, dest),
            UnaryOp::Minus => self.compile_unary_value(unary, operand, dest),
            UnaryOp::BitNot => self.compile_unary_value(unary, operand, dest),
            UnaryOp::Not => self.compile_unary_value(unary, operand, dest),
        }
    }

    fn compile_unary_value(
        &mut self,
        unary: UnaryOp,
        operand: &syntax::ast::Expr,
        dest: u8,
    ) -> Result<u8, JsError> {
        let base = self.next_reg;
        let value = self.compile_expr(operand)?;
        let opcode = match unary {
            UnaryOp::Plus => op::PLUS,
            UnaryOp::Minus => op::NEG,
            UnaryOp::BitNot => op::BIT_NOT,
            UnaryOp::Not => op::NOT,
            UnaryOp::Delete | UnaryOp::Void | UnaryOp::Typeof => {
                return self.unsupported("this unary operator");
            }
        };
        self.emit(opcode, dest, value, 0);
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_binary(
        &mut self,
        binary: BinaryOp,
        left: &syntax::ast::Expr,
        right: &syntax::ast::Expr,
    ) -> Result<u8, JsError> {
        let dest = self.alloc()?;
        let base = self.next_reg;
        let left = self.compile_expr(left)?;
        let right = self.compile_expr(right)?;
        self.emit(binary_opcode(binary), dest, left, right);
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_logical(
        &mut self,
        logical: LogicalOp,
        left: &syntax::ast::Expr,
        right: &syntax::ast::Expr,
    ) -> Result<u8, JsError> {
        let dest = self.alloc()?;
        let base = self.next_reg;
        let left = self.compile_expr(left)?;
        self.emit(op::MOVE, dest, left, 0);
        self.next_reg = base;
        let branch = match logical {
            LogicalOp::And => self.emit_imm(op::JUMP_IF_FALSE, dest, 0, 0, 0),
            LogicalOp::Or => self.emit_imm(op::JUMP_IF_TRUE, dest, 0, 0, 0),
            LogicalOp::Nullish => self.emit_imm(op::JUMP_IF_NOT_NULLISH, dest, 0, 0, 0),
        };
        let right = self.compile_expr(right)?;
        self.emit(op::MOVE, dest, right, 0);
        self.next_reg = base;
        let end = self.here();
        self.patch(branch, end);
        Ok(dest)
    }

    fn compile_conditional(
        &mut self,
        test: &syntax::ast::Expr,
        consequent: &syntax::ast::Expr,
        alternate: &syntax::ast::Expr,
    ) -> Result<u8, JsError> {
        let dest = self.alloc()?;
        let base = self.next_reg;
        let test = self.compile_expr(test)?;
        let branch = self.emit_imm(op::JUMP_IF_FALSE, test, 0, 0, 0);
        self.next_reg = base;
        let consequent = self.compile_expr(consequent)?;
        self.emit(op::MOVE, dest, consequent, 0);
        let skip = self.emit_imm(op::JUMP, 0, 0, 0, 0);
        self.next_reg = base;
        let alternate_at = self.here();
        self.patch(branch, alternate_at);
        let alternate = self.compile_expr(alternate)?;
        self.emit(op::MOVE, dest, alternate, 0);
        self.next_reg = base;
        let end = self.here();
        self.patch(skip, end);
        Ok(dest)
    }

    fn compile_assign(
        &mut self,
        assign: AssignOp,
        target: &syntax::ast::Expr,
        value: &syntax::ast::Expr,
    ) -> Result<u8, JsError> {
        use syntax::ast::ExprKind;
        match &target.kind {
            ExprKind::Ident(atom) => {
                let dest = self.alloc()?;
                let base = self.next_reg;
                let name = self.intern_name(*atom);
                match assign {
                    AssignOp::Assign => {
                        let value = self.compile_expr(value)?;
                        self.emit_imm(op::STORE_GLOBAL, value, 0, 0, name);
                        self.emit(op::MOVE, dest, value, 0);
                    }
                    AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
                        return self.unsupported("logical assignment");
                    }
                    _ => {
                        let old = self.alloc()?;
                        self.emit_imm(op::LOAD_GLOBAL, old, 0, 0, name);
                        let value = self.compile_expr(value)?;
                        let binary = binary_opcode(crate::expr::compound_binary(assign));
                        self.emit(binary, dest, old, value);
                        self.emit_imm(op::STORE_GLOBAL, dest, 0, 0, name);
                    }
                }
                self.next_reg = base;
                Ok(dest)
            }
            ExprKind::Member(member) => self.compile_assign_member(assign, member, value),
            _ => self.unsupported("this assignment target"),
        }
    }

    fn compile_assign_member(
        &mut self,
        assign: AssignOp,
        member: &MemberExpr,
        value: &syntax::ast::Expr,
    ) -> Result<u8, JsError> {
        if member.optional {
            return self.unsupported("optional chaining");
        }
        let dest = self.alloc()?;
        let base = self.next_reg;
        let object = self.compile_expr(&member.object)?;
        let key = self.compile_key(member)?;
        match assign {
            AssignOp::Assign => {
                let value = self.compile_expr(value)?;
                self.emit_set(object, &key, value);
                self.emit(op::MOVE, dest, value, 0);
            }
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
                return self.unsupported("logical assignment");
            }
            _ => {
                let old = self.alloc()?;
                self.emit_get(old, object, &key);
                let value = self.compile_expr(value)?;
                let binary = binary_opcode(crate::expr::compound_binary(assign));
                self.emit(binary, dest, old, value);
                self.emit_set(object, &key, dest);
            }
        }
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_update(
        &mut self,
        update: UpdateOp,
        prefix: bool,
        target: &syntax::ast::Expr,
    ) -> Result<u8, JsError> {
        use syntax::ast::ExprKind;
        let opcode = match update {
            UpdateOp::Increment => op::INC,
            UpdateOp::Decrement => op::DEC,
        };
        match &target.kind {
            ExprKind::Ident(atom) => {
                let dest = self.alloc()?;
                let base = self.next_reg;
                let name = self.intern_name(*atom);
                if prefix {
                    self.emit_imm(op::LOAD_GLOBAL, dest, 0, 0, name);
                    self.emit(opcode, dest, 0, 0);
                    self.emit_imm(op::STORE_GLOBAL, dest, 0, 0, name);
                } else {
                    let old = self.alloc()?;
                    self.emit_imm(op::LOAD_GLOBAL, old, 0, 0, name);
                    self.emit(op::MOVE, dest, old, 0);
                    self.emit(opcode, old, 0, 0);
                    self.emit_imm(op::STORE_GLOBAL, old, 0, 0, name);
                }
                self.next_reg = base;
                Ok(dest)
            }
            ExprKind::Member(member) => {
                if member.optional {
                    return self.unsupported("optional chaining");
                }
                let dest = self.alloc()?;
                let base = self.next_reg;
                let object = self.compile_expr(&member.object)?;
                let key = self.compile_key(member)?;
                if prefix {
                    self.emit_get(dest, object, &key);
                    self.emit(opcode, dest, 0, 0);
                    self.emit_set(object, &key, dest);
                } else {
                    let old = self.alloc()?;
                    self.emit_get(old, object, &key);
                    self.emit(op::MOVE, dest, old, 0);
                    self.emit(opcode, old, 0, 0);
                    self.emit_set(object, &key, old);
                }
                self.next_reg = base;
                Ok(dest)
            }
            _ => self.unsupported("this update target"),
        }
    }

    fn compile_member(&mut self, member: &MemberExpr) -> Result<u8, JsError> {
        if member.optional {
            return self.unsupported("optional chaining");
        }
        let dest = self.alloc()?;
        let base = self.next_reg;
        let object = self.compile_expr(&member.object)?;
        let key = self.compile_key(member)?;
        self.emit_get(dest, object, &key);
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_call(&mut self, call: &syntax::ast::CallExpr) -> Result<u8, JsError> {
        use syntax::ast::ExprKind;
        if call.optional {
            return self.unsupported("optional calls");
        }
        if call
            .args
            .iter()
            .any(|argument| matches!(argument, Argument::Spread(_)))
        {
            return self.unsupported("spread arguments");
        }
        let dest = self.alloc()?;
        let base = self.next_reg;
        let argc = call.args.len();
        if argc > 200 {
            return self.unsupported("calls with more than 200 arguments");
        }
        let block = self.alloc_range(2 + argc as u16)?;
        match &call.callee.kind {
            ExprKind::Member(member) if !member.optional => {
                let mark = self.next_reg;
                let object = self.compile_expr(&member.object)?;
                self.emit(op::MOVE, block + 1, object, 0);
                self.next_reg = mark;
                match &member.property {
                    MemberProperty::Name(atom) => {
                        let name = self.intern_name(*atom);
                        self.emit_imm(op::GET_PROP_NAME, block, block + 1, 0, name);
                    }
                    MemberProperty::Computed(key) => {
                        let mark = self.next_reg;
                        let key = self.compile_expr(key)?;
                        self.emit(op::GET_PROP_COMPUTED, block, block + 1, key);
                        self.next_reg = mark;
                    }
                    MemberProperty::Private(_) => {
                        return self.unsupported("private member calls");
                    }
                }
            }
            _ => {
                let mark = self.next_reg;
                let callee = self.compile_expr(&call.callee)?;
                self.emit(op::MOVE, block, callee, 0);
                self.emit(op::LOAD_UNDEFINED, block + 1, 0, 0);
                self.next_reg = mark;
            }
        }
        for (index, argument) in call.args.iter().enumerate() {
            let Argument::Expr(argument) = argument else {
                return self.unsupported("spread arguments");
            };
            let mark = self.next_reg;
            let value = self.compile_expr(argument)?;
            self.emit(op::MOVE, block + 2 + index as u8, value, 0);
            self.next_reg = mark;
        }
        self.emit(op::CALL, dest, block, argc as u8);
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_array(&mut self, literal: &syntax::ast::ArrayLiteral) -> Result<u8, JsError> {
        let count = literal.elements.len();
        if count > 255 {
            return self.unsupported("array literals with more than 255 elements");
        }
        let dest = self.alloc()?;
        let base = self.next_reg;
        let elements = self.alloc_range(count as u16)?;
        for (index, element) in literal.elements.iter().enumerate() {
            let ArrayElement::Expr(expr) = element else {
                return self.unsupported("array holes and spread");
            };
            let mark = self.next_reg;
            let value = self.compile_expr(expr)?;
            self.emit(op::MOVE, elements + index as u8, value, 0);
            self.next_reg = mark;
        }
        self.emit(op::NEW_ARRAY, dest, elements, count as u8);
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_object(&mut self, literal: &syntax::ast::ObjectLiteral) -> Result<u8, JsError> {
        let dest = self.alloc()?;
        let base = self.next_reg;
        self.emit(op::NEW_OBJECT, dest, 0, 0);
        for property in &literal.props {
            let ObjectProperty::Init {
                key,
                value,
                shorthand: _,
            } = property
            else {
                return self.unsupported("methods, accessors and spread in object literals");
            };
            let name = match key {
                PropertyName::Ident(atom) => self.intern_name(*atom),
                PropertyName::Str(atom) => self.intern_name(*atom),
                PropertyName::Number(_) => return self.unsupported("numeric object keys"),
                PropertyName::Computed(_) => return self.unsupported("computed object keys"),
            };
            let mark = self.next_reg;
            let value = self.compile_expr(value)?;
            self.emit_imm(op::SET_PROP_NAME, dest, value, 0, name);
            self.next_reg = mark;
        }
        self.next_reg = base;
        Ok(dest)
    }

    // ---- property-key plumbing ----

    fn compile_key(&mut self, member: &MemberExpr) -> Result<Key, JsError> {
        match &member.property {
            MemberProperty::Name(atom) => Ok(Key::Name(self.intern_name(*atom))),
            MemberProperty::Computed(expr) => Ok(Key::Computed(self.compile_expr(expr)?)),
            MemberProperty::Private(_) => self.unsupported("private member access"),
        }
    }

    fn emit_get(&mut self, dest: u8, object: u8, key: &Key) {
        match key {
            Key::Name(name) => {
                self.emit_imm(op::GET_PROP_NAME, dest, object, 0, *name);
            }
            Key::Computed(register) => {
                // The index op is the same computed read with an integer-key
                // fast path; any other key falls back to ToPropertyKey.
                self.emit(op::GET_INDEX, dest, object, *register);
            }
        }
    }

    fn emit_set(&mut self, object: u8, key: &Key, value: u8) {
        match key {
            Key::Name(name) => {
                self.emit_imm(op::SET_PROP_NAME, object, value, 0, *name);
            }
            Key::Computed(register) => {
                self.emit(op::SET_INDEX, object, *register, value);
            }
        }
    }

    // ---- statements ----

    fn compile_stmt(&mut self, stmt: &Stmt) -> Result<(), JsError> {
        let mark = self.next_reg;
        let result = self.compile_stmt_inner(stmt);
        self.next_reg = mark;
        result
    }

    fn compile_stmt_inner(&mut self, stmt: &Stmt) -> Result<(), JsError> {
        match &stmt.kind {
            StmtKind::Block(block) => {
                for statement in &block.stmts {
                    self.compile_stmt(statement)?;
                }
                Ok(())
            }
            StmtKind::Empty => Ok(()),
            StmtKind::Expr(expr) => {
                let value = self.compile_expr(expr)?;
                // r0 is the script completion register.
                self.emit(op::MOVE, 0, value, 0);
                Ok(())
            }
            StmtKind::If {
                test,
                consequent,
                alternate,
            } => self.compile_if(test, consequent, alternate.as_deref()),
            StmtKind::VarDecl { kind, decls } => self.compile_var_decl(*kind, decls),
            StmtKind::For {
                init,
                test,
                update,
                body,
            } => self.compile_for(init.as_ref(), test.as_ref(), update.as_ref(), body),
            StmtKind::While { test, body } => self.compile_while(test, body),
            StmtKind::DoWhile { body, test } => self.compile_do_while(body, test),
            StmtKind::Throw(expr) => {
                let value = self.compile_expr(expr)?;
                self.emit(op::THROW, value, 0, 0);
                Ok(())
            }
            StmtKind::FunctionDecl(_) => {
                self.unsupported("function declarations in nested positions")
            }
            StmtKind::Return(_) => self.unsupported("`return` outside a function body"),
            StmtKind::ClassDecl(_) => self.unsupported("class declarations"),
            StmtKind::Labeled { .. } => self.unsupported("labelled statements"),
            StmtKind::Break(_) => self.unsupported("`break`"),
            StmtKind::Continue(_) => self.unsupported("`continue`"),
            StmtKind::ForIn { .. } => self.unsupported("`for-in`"),
            StmtKind::ForOf { .. } => self.unsupported("`for-of`"),
            StmtKind::Try { .. } => self.unsupported("`try` statements"),
            StmtKind::Switch { .. } => self.unsupported("`switch` statements"),
            StmtKind::With { .. } => self.unsupported("`with` statements"),
            StmtKind::UsingDecl { .. } => self.unsupported("`using` declarations"),
            StmtKind::Debugger => self.unsupported("`debugger`"),
        }
    }

    fn compile_if(
        &mut self,
        test: &syntax::ast::Expr,
        consequent: &Stmt,
        alternate: Option<&Stmt>,
    ) -> Result<(), JsError> {
        let mark = self.next_reg;
        let test = self.compile_expr(test)?;
        let branch = self.emit_imm(op::JUMP_IF_FALSE, test, 0, 0, 0);
        self.next_reg = mark;
        self.compile_stmt(consequent)?;
        self.next_reg = mark;
        match alternate {
            Some(alternate) => {
                let skip = self.emit_imm(op::JUMP, 0, 0, 0, 0);
                let alternate_at = self.here();
                self.patch(branch, alternate_at);
                self.compile_stmt(alternate)?;
                self.next_reg = mark;
                let end = self.here();
                self.patch(skip, end);
            }
            None => {
                let end = self.here();
                self.patch(branch, end);
            }
        }
        Ok(())
    }

    fn compile_var_decl(
        &mut self,
        kind: VarDeclKind,
        decls: &[VarDeclarator],
    ) -> Result<(), JsError> {
        if kind != VarDeclKind::Var {
            return self.unsupported("`let`/`const` declarations");
        }
        for declarator in decls {
            let Some(init) = &declarator.init else {
                continue;
            };
            let BindingPattern::Ident(atom) = &declarator.pattern else {
                return self.unsupported("destructuring declarations");
            };
            let mark = self.next_reg;
            let value = self.compile_expr(init)?;
            let name = self.intern_name(*atom);
            self.emit_imm(op::STORE_GLOBAL, value, 0, 0, name);
            self.next_reg = mark;
        }
        Ok(())
    }

    fn compile_for(
        &mut self,
        init: Option<&ForInit>,
        test: Option<&syntax::ast::Expr>,
        update: Option<&syntax::ast::Expr>,
        body: &Stmt,
    ) -> Result<(), JsError> {
        let mark = self.next_reg;
        if let Some(init) = init {
            match init {
                ForInit::Expr(expr) => {
                    let _ = self.compile_expr(expr)?;
                }
                ForInit::VarDecl { kind, decls } => self.compile_var_decl(*kind, decls)?,
            }
            self.next_reg = mark;
        }
        let top = self.here();
        let branch = if let Some(test) = test {
            let test = self.compile_expr(test)?;
            let branch = self.emit_imm(op::JUMP_IF_FALSE, test, 0, 0, 0);
            self.next_reg = mark;
            Some(branch)
        } else {
            None
        };
        self.compile_stmt(body)?;
        self.next_reg = mark;
        if let Some(update) = update {
            let _ = self.compile_expr(update)?;
            self.next_reg = mark;
        }
        self.emit_imm(op::JUMP, 0, 0, 0, top);
        if let Some(branch) = branch {
            let end = self.here();
            self.patch(branch, end);
        }
        Ok(())
    }

    fn compile_while(&mut self, test: &syntax::ast::Expr, body: &Stmt) -> Result<(), JsError> {
        let mark = self.next_reg;
        let top = self.here();
        let test = self.compile_expr(test)?;
        let branch = self.emit_imm(op::JUMP_IF_FALSE, test, 0, 0, 0);
        self.next_reg = mark;
        self.compile_stmt(body)?;
        self.next_reg = mark;
        self.emit_imm(op::JUMP, 0, 0, 0, top);
        let end = self.here();
        self.patch(branch, end);
        Ok(())
    }

    fn compile_do_while(&mut self, body: &Stmt, test: &syntax::ast::Expr) -> Result<(), JsError> {
        let mark = self.next_reg;
        let top = self.here();
        self.compile_stmt(body)?;
        self.next_reg = mark;
        let test = self.compile_expr(test)?;
        self.emit_imm(op::JUMP_IF_TRUE, test, 0, 0, top);
        self.next_reg = mark;
        Ok(())
    }
}

/// A property key operand: a pooled name, or a register holding a computed key.
enum Key {
    Name(u32),
    Computed(u8),
}

fn binary_opcode(binary: BinaryOp) -> u8 {
    match binary {
        BinaryOp::Exp => op::EXP,
        BinaryOp::Mul => op::MUL,
        BinaryOp::Div => op::DIV,
        BinaryOp::Rem => op::REM,
        BinaryOp::Add => op::ADD,
        BinaryOp::Sub => op::SUB,
        BinaryOp::LeftShift => op::SHL,
        BinaryOp::RightShift => op::SHR,
        BinaryOp::UnsignedRightShift => op::USHR,
        BinaryOp::LessThan => op::LT,
        BinaryOp::GreaterThan => op::GT,
        BinaryOp::LessEqual => op::LE,
        BinaryOp::GreaterEqual => op::GE,
        BinaryOp::In => op::IN,
        BinaryOp::Instanceof => op::INSTANCEOF,
        BinaryOp::Equal => op::EQ,
        BinaryOp::NotEqual => op::NE,
        BinaryOp::StrictEqual => op::STRICT_EQ,
        BinaryOp::StrictNotEqual => op::STRICT_NE,
        BinaryOp::BitAnd => op::BIT_AND,
        BinaryOp::BitXor => op::BIT_XOR,
        BinaryOp::BitOr => op::BIT_OR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(source: &str) -> Result<Chunk, JsError> {
        let program = parser::parse_script(source)?;
        compile_script(&program, false)
    }

    #[test]
    fn arithmetic_loop_compiles() {
        let chunk = match compile("var s = 0; for (var i = 0; i < 10; i++) { s = (s + i) | 0; }") {
            Ok(chunk) => chunk,
            Err(error) => panic!("compile failed: {}", error.message),
        };
        assert!(!chunk.code.is_empty());
        assert!(chunk.registers >= 1);
    }

    #[test]
    fn unsupported_construct_names_itself() {
        let error = match compile("let x = 1;") {
            Ok(_) => panic!("expected a compile error"),
            Err(error) => error,
        };
        assert!(
            error.message.contains("VM2 does not implement"),
            "{}",
            error.message
        );
    }
}
