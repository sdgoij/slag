//! Legacy (exception-handling MVP) instructions rewritten into `try_table`
//! form at decode time.
//!
//! The current exception-handling proposal replaced `try`/`catch`/`catch_all`/
//! `delegate`/`rethrow` (opcodes 0x06/0x07/0x19/0x18/0x09) with `try_table`,
//! but toolchains still emit the legacy forms (the emscripten build of
//! `vscode-textmate` uses `try`/`catch_all`/`rethrow`/`delegate`). The decoder
//! emits marker instructions for them and this pass rewrites each function
//! body into code the validator, the interpreter and the Cranelift compiler
//! already implement, so there is one exception implementation, not two.
//!
//! # The translation
//!
//! A legacy `try bt A catch_all B end` becomes (with `$exn` a hidden exnref
//! local appended to the function's locals):
//!
//! ```text
//! block $carry (result bt)          ;; the try's own label
//!   block $h (result exnref)        ;; the catch clause's branch target
//!     try_table (result bt) (catch_all_ref 0)
//!       A
//!     end
//!     br $carry                     ;; normal completion
//!   end
//!   local.set $exn                  ;; the caught exception
//!   B
//!   br $carry
//! end
//! ```
//!
//! Every handler block and every clause body sits *outside* the `try_table`
//! that dispatches to it, so a `rethrow` (which becomes `local.get $exn;
//! throw_ref`) propagates from the clause's handler position to the enclosing
//! legacy try's `try_table` — the legacy rule that a rethrow skips the catch
//! scope it rethrows from. That identity is why the handler code is laid out
//! outside the `try_table` rather than inside it.
//!
//! A legacy `catch tag` clause becomes a `catch_ref` clause whose clause block
//! results are the tag's parameters plus the exnref, and the clause body
//! starts by storing the exnref into its hidden local (leaving the tag's
//! parameters on the stack, the legacy catch payload).
//!
//! A legacy `try bt A delegate l` delegates exceptions to the handler context
//! at legacy label `l` — the position of the construct `l` names: *inside* a
//! legacy try with catch clauses (its handlers serve the exception), *outside*
//! any other construct. The delegating try becomes
//!
//! ```text
//! block $carry (bt)
//!   block $h (result exnref)
//!     try_table (bt) (catch_all_ref 0)
//!       A
//!     end
//!     br $carry
//!   end
//!   local.set $exn_pad               ;; the pad's hidden local
//!   br $pad                          ;; the pad label of the delegate target
//! end
//! ```
//!
//! and every construct that is a delegate target is wrapped with the landing
//! pad that label `$pad` names:
//!
//! ```text
//! block $carry_t (bt)               ;; the construct's results
//!   block $pad (result [])          ;; the delegate landing pad
//!     <the construct>
//!     br $carry_t
//!   end
//!   local.get $exn_pad
//!   throw_ref                       ;; rethrown where the target label is
//! end
//! ```
//!
//! For a legacy try with catch clauses the pad wraps its *body*, inside its
//! `try_table`, so the rethrow is delivered to that try's own clauses — the
//! legacy rule that delegating to a try's label reaches its handlers. A
//! delegate target that is itself a delegated try is followed to that try's
//! own target, so no pad is ever needed inside a handler-less try.

use crate::binary::Error;
use crate::instr::{Catch, Instr};
use crate::module::{ImportDesc, Module};
use crate::types::{BlockType, FuncType, RefType, SubType, ValType};

/// The hidden local type: a nullable exception reference (the `ref` a
/// `catch_ref` clause delivers is non-null, a subtype of this).
const EXNREF: ValType = ValType::Ref(RefType::EXN);

/// Whether any legacy exception-handling instruction is present. The decoder
/// checks this first so modules that do not use legacy EH pay one pass.
pub(crate) fn has_legacy(instrs: &[Instr]) -> bool {
    instrs.iter().any(|instr| {
        matches!(
            instr,
            Instr::LegacyTry(_)
                | Instr::LegacyCatch(_)
                | Instr::LegacyCatchAll
                | Instr::LegacyDelegate(_)
                | Instr::LegacyRethrow(_)
        )
    })
}

/// Rewrite a function body that carries legacy exception-handling
/// instructions into `try_table` form. Hidden exnref locals are appended to
/// `locals`; new block types are appended to `module.types` (existing type
/// indices are unchanged).
pub(crate) fn translate(
    instrs: Vec<Instr>,
    func_type: &FuncType,
    locals: &mut Vec<ValType>,
    module: &mut Module,
) -> Result<Vec<Instr>, Error> {
    // Id 0 is the function label; every construct node gets its own id.
    let mut parser = Parser {
        instrs: &instrs,
        pos: 0,
        info: vec![NodeInfo::default()],
    };
    let (nodes, stop) = parser.parse_seq()?;
    if !matches!(stop, Stop::Eof) {
        return Err(Error::Malformed("unexpected block terminator"));
    }
    let Parser { info, .. } = parser;
    let mut info = info;
    // Resolve each `delegate` to the construct whose label it names (following
    // delegated tries to their own targets) and mark those targets.
    let mut marked = vec![false; info.len()];
    let mut stack = vec![0usize];
    collect(&nodes, &mut stack, &mut info, &mut marked)?;
    // Hidden exnref locals: one per catch clause, one per delegate target.
    // Id 0 is the function label: a function-level delegate pad.
    let mut nodes = nodes;
    let nparams = func_type.params.len();
    if marked[0] {
        let index = nparams + locals.len();
        locals.push(EXNREF);
        info[0].pad_local = Some(index as u32);
    }
    assign(&mut nodes, nparams, locals, module, &mut info, &marked)?;
    let info_len = info.len();
    let mut emitter = Emitter {
        module,
        out: Vec::new(),
        labs: 1,
        orig: vec![Orig {
            out_index: 0,
            clause_local: None,
        }],
        info,
        pad_label: vec![None; info_len],
    };
    if emitter.info[0].pad_local.is_some() {
        let carry_bt = results_bt(emitter.module, func_type.results.clone());
        let carry = emitter.open(Instr::Block(carry_bt));
        let pad = emitter.open(Instr::Block(BlockType::Empty));
        emitter.pad_label[0] = Some(pad);
        for node in &nodes {
            emitter.emit_node(node)?;
        }
        emitter.br_to(carry);
        emitter.close();
        let local = emitter.info[0]
            .pad_local
            .expect("the function pad has a hidden local");
        emitter.out.push(Instr::LocalGet(local));
        emitter.out.push(Instr::ThrowRef);
        emitter.close();
    } else {
        for node in &nodes {
            emitter.emit_node(node)?;
        }
    }
    Ok(emitter.out)
}

// ---- the tree the flat instruction stream is parsed into ----

#[derive(Default)]
struct NodeInfo {
    /// For a legacy try with a `delegate` clause: the id of the construct
    /// whose label it names, resolved through any delegated tries on the way.
    delegate_target: Option<usize>,
    /// The hidden exnref local when this construct is a delegate target.
    pad_local: Option<u32>,
}

#[derive(Clone, Copy)]
enum ClauseKind {
    Catch(u32),
    CatchAll,
}

struct Clause {
    kind: ClauseKind,
    body: Vec<Node>,
    exn_local: u32,
    blocktype: BlockType,
}

struct Node {
    id: usize,
    kind: NodeKind,
}

enum NodeKind {
    Instr(Instr),
    Block {
        bt: BlockType,
        body: Vec<Node>,
    },
    Loop {
        bt: BlockType,
        body: Vec<Node>,
    },
    If {
        bt: BlockType,
        then_body: Vec<Node>,
        else_body: Option<Vec<Node>>,
    },
    TryTable {
        bt: BlockType,
        catches: Vec<Catch>,
        body: Vec<Node>,
    },
    LegacyTry {
        bt: BlockType,
        body: Vec<Node>,
        clauses: Vec<Clause>,
        delegate: Option<u32>,
    },
}

enum Stop {
    Eof,
    End,
    Else,
    Catch(u32),
    CatchAll,
    Delegate(u32),
}

struct Parser<'a> {
    instrs: &'a [Instr],
    pos: usize,
    info: Vec<NodeInfo>,
}

impl Parser<'_> {
    fn node(&mut self, kind: NodeKind) -> Node {
        let id = self.info.len();
        self.info.push(NodeInfo::default());
        Node { id, kind }
    }

    /// Parse a sequence of nodes up to the terminator that ends it (a closing
    /// token, or the end of the body at the top level). The terminator is
    /// consumed.
    fn parse_seq(&mut self) -> Result<(Vec<Node>, Stop), Error> {
        let mut nodes = Vec::new();
        loop {
            let Some(instr) = self.instrs.get(self.pos) else {
                return Ok((nodes, Stop::Eof));
            };
            let instr = instr.clone();
            match instr {
                Instr::End => {
                    self.pos += 1;
                    return Ok((nodes, Stop::End));
                }
                Instr::Else => {
                    self.pos += 1;
                    return Ok((nodes, Stop::Else));
                }
                Instr::LegacyCatch(tag) => {
                    self.pos += 1;
                    return Ok((nodes, Stop::Catch(tag)));
                }
                Instr::LegacyCatchAll => {
                    self.pos += 1;
                    return Ok((nodes, Stop::CatchAll));
                }
                Instr::LegacyDelegate(label) => {
                    self.pos += 1;
                    return Ok((nodes, Stop::Delegate(label)));
                }
                Instr::Block(bt) => {
                    self.pos += 1;
                    let (body, stop) = self.parse_seq()?;
                    if !matches!(stop, Stop::End) {
                        return Err(Error::Malformed("block without end"));
                    }
                    nodes.push(self.node(NodeKind::Block { bt, body }));
                }
                Instr::Loop(bt) => {
                    self.pos += 1;
                    let (body, stop) = self.parse_seq()?;
                    if !matches!(stop, Stop::End) {
                        return Err(Error::Malformed("loop without end"));
                    }
                    nodes.push(self.node(NodeKind::Loop { bt, body }));
                }
                Instr::If(bt) => {
                    self.pos += 1;
                    let (then_body, stop) = self.parse_seq()?;
                    let else_body = match stop {
                        Stop::End => None,
                        Stop::Else => {
                            let (else_body, stop) = self.parse_seq()?;
                            if !matches!(stop, Stop::End) {
                                return Err(Error::Malformed("if without end"));
                            }
                            Some(else_body)
                        }
                        _ => return Err(Error::Malformed("if without end")),
                    };
                    nodes.push(self.node(NodeKind::If {
                        bt,
                        then_body,
                        else_body,
                    }));
                }
                Instr::TryTable { blocktype, catches } => {
                    self.pos += 1;
                    let (body, stop) = self.parse_seq()?;
                    if !matches!(stop, Stop::End) {
                        return Err(Error::Malformed("try_table without end"));
                    }
                    nodes.push(self.node(NodeKind::TryTable {
                        bt: blocktype,
                        catches,
                        body,
                    }));
                }
                Instr::LegacyTry(bt) => {
                    self.pos += 1;
                    let (body, stop) = self.parse_seq()?;
                    let (clauses, delegate) = match stop {
                        Stop::End => (Vec::new(), None),
                        Stop::Delegate(label) => (Vec::new(), Some(label)),
                        Stop::Catch(_) | Stop::CatchAll => {
                            let mut clauses = Vec::new();
                            let mut kind = match stop {
                                Stop::Catch(tag) => ClauseKind::Catch(tag),
                                _ => ClauseKind::CatchAll,
                            };
                            loop {
                                let (cbody, stop) = self.parse_seq()?;
                                clauses.push(Clause {
                                    kind,
                                    body: cbody,
                                    exn_local: 0,
                                    blocktype: BlockType::Empty,
                                });
                                match stop {
                                    Stop::Catch(tag) => kind = ClauseKind::Catch(tag),
                                    Stop::CatchAll => kind = ClauseKind::CatchAll,
                                    Stop::End => break,
                                    Stop::Else | Stop::Delegate(_) | Stop::Eof => {
                                        return Err(Error::Malformed("malformed legacy try"));
                                    }
                                }
                            }
                            (clauses, None)
                        }
                        Stop::Else | Stop::Eof => {
                            return Err(Error::Malformed("malformed legacy try"));
                        }
                    };
                    nodes.push(self.node(NodeKind::LegacyTry {
                        bt,
                        body,
                        clauses,
                        delegate,
                    }));
                }
                other => {
                    self.pos += 1;
                    nodes.push(self.node(NodeKind::Instr(other)));
                }
            }
        }
    }
}

// ---- pass 1: resolve delegate targets and mark them ----

fn collect(
    nodes: &[Node],
    stack: &mut Vec<usize>,
    info: &mut [NodeInfo],
    marked: &mut [bool],
) -> Result<(), Error> {
    for node in nodes {
        // Resolve this node's delegate before descending: an inner delegate
        // may name this try, and it must see the resolved target.
        if let NodeKind::LegacyTry {
            delegate: Some(label),
            ..
        } = &node.kind
        {
            let Some(entry) = stack.len().checked_sub(1 + *label as usize) else {
                return Err(Error::Malformed("unknown label"));
            };
            let mut target = stack[entry];
            while let Some(next) = info[target].delegate_target {
                target = next;
            }
            info[node.id].delegate_target = Some(target);
            marked[target] = true;
        }
        match &node.kind {
            NodeKind::Instr(_) => {}
            NodeKind::Block { body, .. } | NodeKind::Loop { body, .. } => {
                stack.push(node.id);
                collect(body, stack, info, marked)?;
                stack.pop();
            }
            NodeKind::If {
                then_body,
                else_body,
                ..
            } => {
                stack.push(node.id);
                collect(then_body, stack, info, marked)?;
                if let Some(else_body) = else_body {
                    collect(else_body, stack, info, marked)?;
                }
                stack.pop();
            }
            NodeKind::TryTable { body, .. } => {
                stack.push(node.id);
                collect(body, stack, info, marked)?;
                stack.pop();
            }
            NodeKind::LegacyTry { body, clauses, .. } => {
                stack.push(node.id);
                collect(body, stack, info, marked)?;
                for clause in clauses {
                    // Clause handler code sees the try's own label at depth 0.
                    collect(&clause.body, stack, info, marked)?;
                }
                stack.pop();
            }
        }
    }
    Ok(())
}

// ---- pass 2: allocate the hidden locals and the clause block types ----

fn assign(
    nodes: &mut [Node],
    nparams: usize,
    locals: &mut Vec<ValType>,
    module: &mut Module,
    info: &mut [NodeInfo],
    marked: &[bool],
) -> Result<(), Error> {
    for node in nodes {
        let id = node.id;
        if marked[id] {
            let index = nparams + locals.len();
            locals.push(EXNREF);
            info[id].pad_local = Some(index as u32);
        }
        match &mut node.kind {
            NodeKind::Instr(_) => {}
            NodeKind::Block { body, .. } | NodeKind::Loop { body, .. } => {
                assign(body, nparams, locals, module, info, marked)?;
            }
            NodeKind::If {
                then_body,
                else_body,
                ..
            } => {
                assign(then_body, nparams, locals, module, info, marked)?;
                if let Some(else_body) = else_body {
                    assign(else_body, nparams, locals, module, info, marked)?;
                }
            }
            NodeKind::TryTable { body, .. } => {
                assign(body, nparams, locals, module, info, marked)?;
            }
            NodeKind::LegacyTry { body, clauses, .. } => {
                assign(body, nparams, locals, module, info, marked)?;
                for clause in clauses.iter_mut() {
                    let index = nparams + locals.len();
                    locals.push(EXNREF);
                    clause.exn_local = index as u32;
                    clause.blocktype = clause_blocktype(module, clause.kind)?;
                    assign(&mut clause.body, nparams, locals, module, info, marked)?;
                }
            }
        }
    }
    Ok(())
}

// ---- pass 3: emit the translated body ----

#[derive(Clone, Copy)]
struct Orig {
    /// The absolute output-label index (the function label is 0) a branch to
    /// this original label targets.
    out_index: usize,
    /// The hidden local holding the caught exception while emitting a legacy
    /// catch clause's handler code (`rethrow` names it by label depth).
    clause_local: Option<u32>,
}

struct Emitter<'m> {
    module: &'m mut Module,
    out: Vec<Instr>,
    /// How many output labels are open (the function label is 1).
    labs: usize,
    /// The original label stack, outermost first.
    orig: Vec<Orig>,
    info: Vec<NodeInfo>,
    /// The absolute output index of each delegate target's pad block.
    pad_label: Vec<Option<usize>>,
}

impl Emitter<'_> {
    fn open(&mut self, instr: Instr) -> usize {
        let index = self.labs;
        self.out.push(instr);
        self.labs += 1;
        index
    }

    fn close(&mut self) {
        self.out.push(Instr::End);
        self.labs -= 1;
    }

    fn br_to(&mut self, out_index: usize) {
        let depth = (self.labs - 1 - out_index) as u32;
        self.out.push(Instr::Br(depth));
    }

    /// A branch depth to `label` in the original label space, in the output
    /// label space.
    fn remap(&self, label: u32) -> Result<u32, Error> {
        let Some(entry) = self.orig.len().checked_sub(1 + label as usize) else {
            return Err(Error::Malformed("unknown label"));
        };
        let out_index = self.orig[entry].out_index;
        if out_index >= self.labs {
            return Err(Error::Malformed("unknown label"));
        }
        Ok((self.labs - 1 - out_index) as u32)
    }

    fn remap_catch(&self, catch: Catch) -> Result<Catch, Error> {
        Ok(match catch {
            Catch::Tag { tag, label } => Catch::Tag {
                tag,
                label: self.remap(label)?,
            },
            Catch::TagRef { tag, label } => Catch::TagRef {
                tag,
                label: self.remap(label)?,
            },
            Catch::All { label } => Catch::All {
                label: self.remap(label)?,
            },
            Catch::AllRef { label } => Catch::AllRef {
                label: self.remap(label)?,
            },
        })
    }

    fn emit_node(&mut self, node: &Node) -> Result<(), Error> {
        let pad_inside =
            matches!(&node.kind, NodeKind::LegacyTry { clauses, .. } if !clauses.is_empty());
        if self.info[node.id].pad_local.is_some() && !pad_inside {
            return self.emit_wrapped(node);
        }
        self.emit_node_inner(node)
    }

    /// Emit a delegate-target construct wrapped with its landing pad.
    fn emit_wrapped(&mut self, node: &Node) -> Result<(), Error> {
        let carry_bt = self.carry_bt(node);
        let carry = self.open(Instr::Block(carry_bt));
        let pad = self.open(Instr::Block(BlockType::Empty));
        self.pad_label[node.id] = Some(pad);
        self.emit_node_inner(node)?;
        self.br_to(carry);
        self.close();
        let local = self.info[node.id]
            .pad_local
            .expect("a wrapped node is a delegate target");
        self.out.push(Instr::LocalGet(local));
        self.out.push(Instr::ThrowRef);
        self.close();
        Ok(())
    }

    /// The results-carrying block type wrapping a delegate-target construct:
    /// the construct's own operand signature, except that an `if` also
    /// consumes its condition, which sits above the block parameters.
    fn carry_bt(&mut self, node: &Node) -> BlockType {
        match &node.kind {
            NodeKind::If { bt, .. } => {
                let (mut params, results) = resolve_bt(self.module, bt);
                params.push(ValType::I32);
                BlockType::Type(intern_type(self.module, params, results))
            }
            NodeKind::Block { bt, .. }
            | NodeKind::Loop { bt, .. }
            | NodeKind::TryTable { bt, .. }
            | NodeKind::LegacyTry { bt, .. } => *bt,
            NodeKind::Instr(_) => BlockType::Empty,
        }
    }

    fn emit_node_inner(&mut self, node: &Node) -> Result<(), Error> {
        match &node.kind {
            NodeKind::Instr(instr) => self.emit_plain(instr),
            NodeKind::Block { bt, body } => {
                let idx = self.open(Instr::Block(*bt));
                self.orig.push(Orig {
                    out_index: idx,
                    clause_local: None,
                });
                for child in body {
                    self.emit_node(child)?;
                }
                self.orig.pop();
                self.close();
                Ok(())
            }
            NodeKind::Loop { bt, body } => {
                let idx = self.open(Instr::Loop(*bt));
                self.orig.push(Orig {
                    out_index: idx,
                    clause_local: None,
                });
                for child in body {
                    self.emit_node(child)?;
                }
                self.orig.pop();
                self.close();
                Ok(())
            }
            NodeKind::If {
                bt,
                then_body,
                else_body,
            } => {
                let idx = self.open(Instr::If(*bt));
                self.orig.push(Orig {
                    out_index: idx,
                    clause_local: None,
                });
                for child in then_body {
                    self.emit_node(child)?;
                }
                if let Some(else_body) = else_body {
                    self.out.push(Instr::Else);
                    for child in else_body {
                        self.emit_node(child)?;
                    }
                }
                self.orig.pop();
                self.close();
                Ok(())
            }
            NodeKind::TryTable { bt, catches, body } => {
                // The clause labels are relative to the labels enclosing the
                // try_table, which is the original stack before this
                // construct's own label is pushed.
                let catches = catches
                    .iter()
                    .map(|catch| self.remap_catch(*catch))
                    .collect::<Result<Vec<_>, _>>()?;
                let idx = self.open(Instr::TryTable {
                    blocktype: *bt,
                    catches,
                });
                self.orig.push(Orig {
                    out_index: idx,
                    clause_local: None,
                });
                for child in body {
                    self.emit_node(child)?;
                }
                self.orig.pop();
                self.close();
                Ok(())
            }
            NodeKind::LegacyTry {
                bt,
                body,
                clauses,
                delegate,
            } => {
                if delegate.is_some() {
                    self.emit_delegated_try(node, bt, body)
                } else if clauses.is_empty() {
                    // No clause: a block that catches nothing.
                    let idx = self.open(Instr::Block(*bt));
                    self.orig.push(Orig {
                        out_index: idx,
                        clause_local: None,
                    });
                    for child in body {
                        self.emit_node(child)?;
                    }
                    self.orig.pop();
                    self.close();
                    Ok(())
                } else {
                    self.emit_clause_try(node, bt, body, clauses)
                }
            }
        }
    }

    fn emit_plain(&mut self, instr: &Instr) -> Result<(), Error> {
        match instr {
            Instr::Br(label) => {
                let depth = self.remap(*label)?;
                self.out.push(Instr::Br(depth));
            }
            Instr::BrIf(label) => {
                let depth = self.remap(*label)?;
                self.out.push(Instr::BrIf(depth));
            }
            Instr::BrTable { targets, default } => {
                let targets = targets
                    .iter()
                    .map(|label| self.remap(*label))
                    .collect::<Result<Vec<_>, _>>()?;
                let default = self.remap(*default)?;
                self.out.push(Instr::BrTable { targets, default });
            }
            Instr::BrOnNull(label) => {
                let depth = self.remap(*label)?;
                self.out.push(Instr::BrOnNull(depth));
            }
            Instr::BrOnNonNull(label) => {
                let depth = self.remap(*label)?;
                self.out.push(Instr::BrOnNonNull(depth));
            }
            Instr::BrOnCast { label, from, to } => {
                let depth = self.remap(*label)?;
                self.out.push(Instr::BrOnCast {
                    label: depth,
                    from: *from,
                    to: *to,
                });
            }
            Instr::BrOnCastFail { label, from, to } => {
                let depth = self.remap(*label)?;
                self.out.push(Instr::BrOnCastFail {
                    label: depth,
                    from: *from,
                    to: *to,
                });
            }
            Instr::LegacyRethrow(label) => {
                let Some(entry) = self.orig.len().checked_sub(1 + *label as usize) else {
                    return Err(Error::Malformed("unknown label"));
                };
                let Some(local) = self.orig[entry].clause_local else {
                    return Err(Error::Malformed("rethrow outside a catch clause"));
                };
                self.out.push(Instr::LocalGet(local));
                self.out.push(Instr::ThrowRef);
            }
            Instr::LegacyTry(_)
            | Instr::LegacyCatch(_)
            | Instr::LegacyCatchAll
            | Instr::LegacyDelegate(_) => {
                return Err(Error::Malformed("misplaced legacy exception instruction"));
            }
            other => self.out.push(other.clone()),
        }
        Ok(())
    }

    /// `try bt A delegate l`: the body runs under a `catch_all_ref` that
    /// stores the exception and branches to the delegate target's pad.
    fn emit_delegated_try(
        &mut self,
        node: &Node,
        bt: &BlockType,
        body: &[Node],
    ) -> Result<(), Error> {
        let Some(target) = self.info[node.id].delegate_target else {
            return Err(Error::Malformed("invalid delegate"));
        };
        let Some(local) = self.info[target].pad_local else {
            return Err(Error::Malformed("invalid delegate"));
        };
        let Some(pad) = self.pad_label[target] else {
            return Err(Error::Malformed("invalid delegate"));
        };
        let carry = self.open(Instr::Block(*bt));
        self.open(Instr::Block(BlockType::Val(EXNREF)));
        self.open(Instr::TryTable {
            blocktype: *bt,
            catches: vec![Catch::AllRef { label: 0 }],
        });
        self.orig.push(Orig {
            out_index: carry,
            clause_local: None,
        });
        for child in body {
            self.emit_node(child)?;
        }
        self.orig.pop();
        self.close();
        self.br_to(carry);
        self.close();
        self.out.push(Instr::LocalSet(local));
        self.br_to(pad);
        self.close();
        Ok(())
    }

    /// `try bt A (catch tag B)* end` (at least one clause).
    fn emit_clause_try(
        &mut self,
        node: &Node,
        bt: &BlockType,
        body: &[Node],
        clauses: &[Clause],
    ) -> Result<(), Error> {
        let n = clauses.len();
        let carry = self.open(Instr::Block(*bt));
        // Clause blocks nest last-clause outermost so that closing them emits
        // the clause bodies in source order. From inside the try_table the
        // clause i's block is label i.
        let mut h = vec![0usize; n];
        for i in (0..n).rev() {
            h[i] = self.open(Instr::Block(clauses[i].blocktype));
        }
        let catches = clauses
            .iter()
            .enumerate()
            .map(|(i, clause)| {
                let label = (self.labs - 1 - h[i]) as u32;
                match clause.kind {
                    ClauseKind::Catch(tag) => Catch::TagRef { tag, label },
                    ClauseKind::CatchAll => Catch::AllRef { label },
                }
            })
            .collect();
        self.open(Instr::TryTable {
            blocktype: *bt,
            catches,
        });
        self.orig.push(Orig {
            out_index: carry,
            clause_local: None,
        });
        if let Some(local) = self.info[node.id].pad_local {
            // A delegate target: this try's own handlers serve delegated
            // exceptions, so the pad sits inside the try_table and its
            // `throw_ref` is caught by the clauses above.
            let inner_carry = self.open(Instr::Block(*bt));
            let pad = self.open(Instr::Block(BlockType::Empty));
            self.pad_label[node.id] = Some(pad);
            for child in body {
                self.emit_node(child)?;
            }
            self.br_to(inner_carry);
            self.close();
            self.out.push(Instr::LocalGet(local));
            self.out.push(Instr::ThrowRef);
            self.close();
        } else {
            for child in body {
                self.emit_node(child)?;
            }
        }
        self.orig.pop();
        self.close();
        self.br_to(carry);
        for clause in clauses {
            self.close();
            self.out.push(Instr::LocalSet(clause.exn_local));
            self.orig.push(Orig {
                out_index: carry,
                clause_local: Some(clause.exn_local),
            });
            for child in &clause.body {
                self.emit_node(child)?;
            }
            self.orig.pop();
            self.br_to(carry);
        }
        self.close();
        Ok(())
    }
}

// ---- type helpers ----

fn resolve_bt(module: &Module, bt: &BlockType) -> (Vec<ValType>, Vec<ValType>) {
    match bt {
        BlockType::Empty => (Vec::new(), Vec::new()),
        BlockType::Val(ty) => (Vec::new(), vec![*ty]),
        BlockType::Type(index) => module
            .func_at(*index)
            .map(|func| (func.params.clone(), func.results.clone()))
            .unwrap_or_default(),
    }
}

/// The block type for a block with these results and no parameters.
fn results_bt(module: &mut Module, results: Vec<ValType>) -> BlockType {
    match results.len() {
        0 => BlockType::Empty,
        1 => BlockType::Val(results[0]),
        _ => BlockType::Type(intern_type(module, Vec::new(), results)),
    }
}

fn clause_blocktype(module: &mut Module, kind: ClauseKind) -> Result<BlockType, Error> {
    match kind {
        ClauseKind::CatchAll => Ok(BlockType::Val(EXNREF)),
        ClauseKind::Catch(tag) => {
            let mut results = tag_params(module, tag)?;
            if results.is_empty() {
                return Ok(BlockType::Val(EXNREF));
            }
            results.push(EXNREF);
            Ok(BlockType::Type(intern_type(module, Vec::new(), results)))
        }
    }
}

/// A tag's parameter types: the signature its thrown payload carries.
fn tag_params(module: &Module, tag: u32) -> Result<Vec<ValType>, Error> {
    let mut index = 0u32;
    for import in &module.imports {
        if let ImportDesc::Tag(type_index) = import.desc {
            if index == tag {
                return module
                    .func_at(type_index)
                    .map(|func| func.params.clone())
                    .ok_or(Error::Malformed("unknown tag"));
            }
            index += 1;
        }
    }
    let local = tag
        .checked_sub(index)
        .ok_or(Error::Malformed("unknown tag"))?;
    let type_index = *module
        .tags
        .get(local as usize)
        .ok_or(Error::Malformed("unknown tag"))?;
    module
        .func_at(type_index)
        .map(|func| func.params.clone())
        .ok_or(Error::Malformed("unknown tag"))
}

/// The type index of a function type with these params/results, appending one
/// to the module's type section when no existing type matches (existing type
/// indices are unaffected).
fn intern_type(module: &mut Module, params: Vec<ValType>, results: Vec<ValType>) -> u32 {
    if let Some(index) = module.types.iter().position(|ty| {
        ty.composite
            .as_func()
            .is_some_and(|func| func.params == params && func.results == results)
    }) {
        return index as u32;
    }
    module.types.push(SubType::func(params, results));
    if !module.rec_groups.is_empty() {
        module.rec_groups.push(1);
    }
    (module.types.len() - 1) as u32
}
