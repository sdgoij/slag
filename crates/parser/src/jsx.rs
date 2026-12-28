//! JSX element parsing, gated behind `Parser.jsx` (default off, so spec
//! parsing is untouched).
//!
//! Each element desugars at parse time into a call to the configured classic
//! factory (`rlx.h` by default, or e.g. `React.createElement`), so the existing
//! expression/bytecode pipeline needs no new IR.
//!
//! Supported today:
//!   - element names: single identifiers (`<div>`), dashed/namespaced names
//!     (`<my-element>`, `<svg:path>` — intrinsic string types), and dotted
//!     member paths (`<Form.Field>`). A single capitalized identifier
//!     desugars to an identifier reference (a component); everything else to
//!     a string literal (an intrinsic).
//!   - attributes: `name` (true), `name="string"`, `name={expr}`, dashed
//!     names (`data-id`), and spread attributes (`{...props}`).
//!   - children: JSXText, nested elements, `{expr}` containers, and
//!     fragments (`<>...</>`, configurable between an array of children,
//!     a factory call on a fragment path, or unsupported).
//!
//! JSXText is scanned from the raw source between constructs (never
//! tokenized), so text that would lex as comments, strings, or operators is
//! ordinary text; the cleaned text follows Babel's JSX whitespace rules
//! (indented blank lines collapse, in-line single spaces survive). After a
//! text run the lexer is repositioned (`TokenStream::seek`) at the next
//! `<`/`{` boundary. Name separators (`.`, `-`, `:`) are only treated as
//! name characters when they abut the preceding identifier (no whitespace),
//! matching the JSX grammar.

use std::fmt;
use std::sync::Arc;

use crux::{AtomId, JsError, Span, intern_utf8};
use syntax::{
    Argument, ArrayElement, ArrayLiteral, CallExpr, Expr, ExprKind, LexGoal, Literal, MemberExpr,
    MemberProperty, ObjectLiteral, ObjectProperty, PropertyName, TokenKind,
};

use crate::expr::parse_assignment;
use crate::parser::Parser;

/// A validated dotted JavaScript identifier path, such as `React.createElement`
/// or `rlx.h`, used as a JSX factory or fragment expression.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct JsxPath {
    segments: Vec<String>,
}

impl JsxPath {
    /// Parses and validates a dotted identifier path.
    pub fn parse(text: &str) -> Result<Self, JsxConfigError> {
        if text.is_empty() {
            return Err(JsxConfigError::new("JSX path must not be empty"));
        }
        let mut segments = Vec::new();
        for segment in text.split('.') {
            if !is_js_identifier(segment) {
                return Err(JsxConfigError::new(format!(
                    "invalid JSX identifier path `{text}`"
                )));
            }
            segments.push(segment.to_owned());
        }
        Ok(Self { segments })
    }

    /// The validated path segments, at least one.
    pub fn segments(&self) -> &[String] {
        &self.segments
    }
}

fn is_js_identifier(segment: &str) -> bool {
    let mut chars = segment.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let starts = first == '_' || first == '$' || first.is_alphabetic();
    starts && chars.all(|c| c == '_' || c == '$' || c.is_alphanumeric())
}

/// How a JSX fragment (`<>…</>`) lowers.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum JsxFragment {
    /// Legacy rlx behavior: a fragment becomes an array literal.
    Array,
    /// A fragment becomes `factory(fragment_path, {}, ...children)`.
    Element(JsxPath),
    /// Using a fragment literal is an error naming the missing setting.
    Unsupported,
}

/// A JSX lowering configuration.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct JsxConfig {
    /// The active transform. Classic is the only transform today; an automatic
    /// runtime variant can be added without changing the entry points.
    pub transform: JsxTransform,
}

/// The JSX transforms a configuration can select.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum JsxTransform {
    /// Classic factory lowering: `factory(tag, props, ...children)`.
    Classic {
        factory: JsxPath,
        fragment: JsxFragment,
    },
}

impl JsxConfig {
    /// The legacy configuration: `rlx.h(...)` calls with array fragments.
    pub fn rlx() -> Self {
        Self {
            transform: JsxTransform::Classic {
                factory: JsxPath {
                    segments: vec!["rlx".to_owned(), "h".to_owned()],
                },
                fragment: JsxFragment::Array,
            },
        }
    }

    /// A classic factory and fragment path, e.g.
    /// `JsxConfig::classic("React.createElement", "React.Fragment")`.
    pub fn classic(factory: &str, fragment: &str) -> Result<Self, JsxConfigError> {
        Ok(Self {
            transform: JsxTransform::Classic {
                factory: JsxPath::parse(factory)?,
                fragment: JsxFragment::Element(JsxPath::parse(fragment)?),
            },
        })
    }

    /// A classic factory with fragments unsupported: using `<>…</>` then
    /// reports a configuration error instead of lowering to an array.
    pub fn classic_without_fragments(factory: &str) -> Result<Self, JsxConfigError> {
        Ok(Self {
            transform: JsxTransform::Classic {
                factory: JsxPath::parse(factory)?,
                fragment: JsxFragment::Unsupported,
            },
        })
    }

    /// Wraps an already-constructed transform (used by snapshot restore).
    pub fn from_transform(transform: JsxTransform) -> Self {
        Self { transform }
    }
}

/// A JSX configuration error (invalid factory/fragment path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsxConfigError {
    message: String,
}

impl JsxConfigError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The human-readable reason the configuration was rejected.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for JsxConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for JsxConfigError {}

/// A parsed JSX name: its segments (for closing-tag matching and member
/// paths), whether it was a dotted member path, and its full raw text
/// (including any `-`/`:` separators).
struct JsxName {
    /// One interned identifier per segment (`a.b-c` → `[a, b, c]`).
    parts: Vec<AtomId>,
    /// True when `.` joined the segments: desugars to a member expression.
    is_member: bool,
    /// The full name text, separators included.
    text: Vec<u16>,
}

/// Parse one JSX element or fragment (the caller has confirmed `jsx` is
/// enabled and the current token is `<`).
pub(crate) fn parse_element(parser: &mut Parser<'_>) -> Result<Expr, JsError> {
    parser.enter_nesting()?;
    let result = parse_element_inner(parser);
    parser.leave_nesting();
    result
}

fn parse_element_inner(parser: &mut Parser<'_>) -> Result<Expr, JsError> {
    let start = parser.peek()?.span.start;
    let Some(config) = parser.jsx.clone() else {
        return Err(parser.error_at(start, "JSX is not enabled"));
    };
    if next_unit_is(parser, b'>')? {
        // A fragment: `<>…</>` lowers according to the configured fragment
        // strategy (an array of children by default for rlx).
        parser.next()?; // `<`
        parser.next()?; // `>`
        let mut children: Vec<Expr> = Vec::new();
        let end = parse_children(parser, &config, &[], &mut children)?;
        return lower_fragment(parser, &config, children, start, end);
    }
    parser.next()?; // `<`
    let name = read_name(parser)?;
    let (props, self_closing, open_end) = parse_attributes(parser)?;

    let mut children: Vec<Expr> = Vec::new();
    let end = if self_closing {
        open_end
    } else {
        parse_children(parser, &config, &name.parts, &mut children)?
    };

    let tag = element_tag(&name, start, end);
    let factory = factory_callee(&config, start, end);
    Ok(build_element_call(
        factory, tag, props, children, start, end,
    ))
}

/// The classic factory callee expression for `config`.
fn factory_callee(config: &JsxConfig, start: u32, end: u32) -> Expr {
    match &config.transform {
        JsxTransform::Classic { factory, .. } => path_expr(factory, start, end),
    }
}

/// Builds the dotted identifier expression for a validated JSX path.
fn path_expr(path: &JsxPath, start: u32, end: u32) -> Expr {
    let (first, rest) = path
        .segments()
        .split_first()
        .expect("validated JSX path has at least one segment");
    let properties: Vec<AtomId> = rest.iter().map(|segment| intern_utf8(segment)).collect();
    member_path(ident_expr(intern_utf8(first), start, end), &properties, end)
}

/// Builds `factory(tag, props, ...children)` with the element's span.
fn build_element_call(
    callee: Expr,
    tag: Expr,
    props: Vec<ObjectProperty>,
    children: Vec<Expr>,
    start: u32,
    end: u32,
) -> Expr {
    let props_expr = Expr {
        span: Span::new(start, end),
        kind: ExprKind::Object(ObjectLiteral {
            props,
            rest_trailing_comma: false,
            span: Span::new(start, end),
        }),
    };
    let mut args = vec![Argument::Expr(tag), Argument::Expr(props_expr)];
    for child in children {
        args.push(Argument::Expr(child));
    }
    Expr {
        span: Span::new(start, end),
        kind: ExprKind::Call(CallExpr {
            callee: Box::new(callee),
            args,
            optional: false,
            // The lowering builds this call, so there is no argument list in the
            // source to name: it reports the span it was built with.
            args_paren: Span::new(start, end),
            span: Span::new(start, end),
        }),
    }
}

/// Lowers a fragment's children according to `config`'s fragment strategy.
fn lower_fragment(
    parser: &mut Parser<'_>,
    config: &JsxConfig,
    children: Vec<Expr>,
    start: u32,
    end: u32,
) -> Result<Expr, JsError> {
    let JsxTransform::Classic { factory, fragment } = &config.transform;
    match fragment {
        JsxFragment::Array => Ok(fragment_expr(children, start, end)),
        JsxFragment::Element(fragment_path) => {
            let callee = path_expr(factory, start, end);
            let tag = path_expr(fragment_path, start, end);
            Ok(build_element_call(
                callee,
                tag,
                Vec::new(),
                children,
                start,
                end,
            ))
        }
        JsxFragment::Unsupported => Err(parser.error_at(
            start,
            "JSX fragment used without a configured fragment expression",
        )),
    }
}

/// Whether the code unit right after the peeked token is `want`. The token
/// itself is not consumed; used to tell `</` (close) and `<>` (fragment)
/// from element names without lexing the following `/` under the RegExp
/// goal.
fn next_unit_is(parser: &mut Parser<'_>, want: u8) -> Result<bool, JsError> {
    let tok = parser.peek()?.clone();
    let next = parser.source_slice(Span::new(tok.span.end, tok.span.end + 1));
    Ok(next.first() == Some(&(want as u16)))
}

/// One identifier segment of a JSX name: keywords are fine in JSX name
/// positions (they are plain Identifier tokens with a keyword
/// classification). Returns the interned name and its raw source text.
fn read_name_part(parser: &mut Parser<'_>) -> Result<(AtomId, Vec<u16>), JsError> {
    let tok = parser.peek()?.clone();
    let TokenKind::Identifier(atom) = tok.kind else {
        return Err(parser.unexpected(&tok));
    };
    parser.next()?;
    let units = parser.source_slice(tok.span);
    Ok((atom, units))
}

/// Whether `parser.prev` (the last consumed token) ends exactly where the
/// peeked token starts: no whitespace between them. JSX name separators must
/// abut the segments they join.
fn abuts_prev(parser: &mut Parser<'_>) -> Result<bool, JsError> {
    let start = parser.peek()?.span.start;
    let end = parser.prev.as_ref().unwrap().span.end;
    Ok(start == end)
}

/// Reads a JSX name: `name`, `name-name`, `name:name`, or `a.b.c`.
fn read_name(parser: &mut Parser<'_>) -> Result<JsxName, JsError> {
    let first_start = parser.peek()?.span.start;
    let (first, _) = read_name_part(parser)?;
    let mut parts = vec![first];
    let mut is_member = false;
    loop {
        let separator = if abuts_prev(parser)? && parser.at_punct(TokenKind::Dot)?
            || abuts_prev(parser)? && parser.at_punct(TokenKind::Minus)?
            || abuts_prev(parser)? && parser.at_punct(TokenKind::Colon)?
        {
            let tok = parser.peek()?.clone();
            parser.next()?;
            Some(tok.kind)
        } else {
            None
        };
        let Some(kind) = separator else { break };
        if kind == TokenKind::Dot {
            is_member = true;
        }
        let (part, _) = read_name_part(parser)?;
        parts.push(part);
    }
    let last_end = parser.prev.as_ref().unwrap().span.end;
    let text = parser.source_slice(Span::new(first_start, last_end));
    Ok(JsxName {
        parts,
        is_member,
        text,
    })
}

/// Reads the attribute list, ending at `>` (children follow) or `/>`
/// (self-closing). Returns the properties, whether the element is
/// self-closing, and the offset just past the `>`.
fn parse_attributes(parser: &mut Parser<'_>) -> Result<(Vec<ObjectProperty>, bool, u32), JsError> {
    let mut props: Vec<ObjectProperty> = Vec::new();
    loop {
        if parser.at_punct(TokenKind::GreaterThan)? {
            let gt = parser.peek()?.clone();
            parser.next()?;
            return Ok((props, false, gt.span.end));
        }
        if parser.at_punct(TokenKind::Slash)? {
            parser.next()?; // `/`
            let gt = parser.peek()?.clone();
            parser.expect_punct(TokenKind::GreaterThan)?;
            return Ok((props, true, gt.span.end));
        }
        if parser.at_punct(TokenKind::LeftBrace)? {
            // Spread attribute: `{...expr}`.
            parser.next()?; // `{`
            if !parser.eat_punct(TokenKind::Ellipsis)? {
                let tok = parser.peek()?.clone();
                return Err(parser.unexpected(&tok));
            }
            let expr = parse_assignment(parser, true)?;
            parser.expect_punct(TokenKind::RightBrace)?;
            props.push(ObjectProperty::Spread(expr));
            continue;
        }
        let name_tok = parser.peek()?.clone();
        let TokenKind::Identifier(atom) = name_tok.kind else {
            return Err(parser.unexpected(&name_tok));
        };
        let name = read_name(parser)?;
        let key = name_key(&name, atom);
        let value = if parser.eat_punct(TokenKind::Equal)? {
            if matches!(parser.peek()?.kind, TokenKind::StringLiteral { .. }) {
                let tok = parser.peek()?.clone();
                parser.next()?;
                let TokenKind::StringLiteral { value, .. } = tok.kind else {
                    unreachable!("peeked a string literal")
                };
                Expr {
                    span: tok.span,
                    kind: ExprKind::Literal(Literal::Str(Arc::from(value.as_slice()))),
                }
            } else if parser.at_punct(TokenKind::LeftBrace)? {
                parser.next()?; // `{`
                let expr = parse_assignment(parser, true)?;
                parser.expect_punct(TokenKind::RightBrace)?;
                expr
            } else {
                let tok = parser.peek()?.clone();
                return Err(parser.unexpected(&tok));
            }
        } else {
            // A bare attribute name is shorthand for `true`.
            Expr {
                span: Span::new(name_tok.span.start, name_tok.span.start),
                kind: ExprKind::Literal(Literal::Boolean(true)),
            }
        };
        props.push(ObjectProperty::Init {
            key,
            value,
            shorthand: false,
        });
    }
}

/// The property key for an attribute: an identifier for plain names, a
/// string for dashed/namespaced ones.
fn name_key(name: &JsxName, single_atom: AtomId) -> PropertyName {
    if name.parts.len() == 1 && !name.is_member {
        PropertyName::Ident(single_atom)
    } else {
        PropertyName::Str(crux::intern(&name.text))
    }
}

/// After an open tag's `>`, parses children until the matching close tag.
/// Each gap between constructs is scanned as raw JSXText from the source
/// (never tokenized), then the lexer is repositioned at the `<`/`{` that
/// ends it. Returns the offset past the close tag's `>`.
fn parse_children(
    parser: &mut Parser<'_>,
    config: &JsxConfig,
    open_parts: &[AtomId],
    out: &mut Vec<Expr>,
) -> Result<u32, JsError> {
    loop {
        let pos = parser.prev.as_ref().unwrap().span.end as usize;
        let tail = parser.source_slice(Span::new(pos as u32, parser.source.len() as u32));
        // The first `<` or `{` ends the text run (raw text may contain
        // anything else, including comment-like and string-like characters).
        let mut text_end: Option<usize> = None;
        for (offset, &unit) in tail.iter().enumerate() {
            if unit == b'<' as u16 || unit == b'{' as u16 {
                text_end = Some(pos + offset);
                break;
            }
        }
        match text_end {
            None => {
                // Ran out of source before a close tag could appear.
                return Err(parser.error_at(pos as u32, "Unterminated JSX element"));
            }
            Some(end) => {
                let cleaned = clean_text(&tail[..end - pos]);
                if !cleaned.is_empty() {
                    out.push(Expr {
                        span: Span::new(pos as u32, end as u32),
                        kind: ExprKind::Literal(Literal::Str(Arc::from(&cleaned[..]))),
                    });
                }
                let kind = tail[end - pos];
                let after = tail.get(end - pos + 1).copied();
                if kind == b'{' as u16 {
                    parser.stream.seek(end);
                    parser.next()?; // `{`
                    let expr = parse_assignment(parser, true)?;
                    parser.expect_punct(TokenKind::RightBrace)?;
                    out.push(expr);
                } else if after == Some(b'/' as u16) {
                    parser.stream.seek(end);
                    return parse_close_tag(parser, open_parts);
                } else if after == Some(b'>' as u16) {
                    // A nested fragment: `<>…</>`.
                    parser.stream.seek(end);
                    let start = parser.next()?.span.start; // `<`
                    parser.next()?; // `>`
                    parser.enter_nesting()?;
                    let mut fragment: Vec<Expr> = Vec::new();
                    let fragment_end = parse_children(parser, config, &[], &mut fragment);
                    parser.leave_nesting();
                    let fragment_end = fragment_end?;
                    let lowered = lower_fragment(parser, config, fragment, start, fragment_end)?;
                    out.push(lowered);
                } else {
                    parser.stream.seek(end);
                    out.push(parse_element(parser)?);
                }
            }
        }
    }
}

/// `</name>` (or `</>` for a fragment) — validates the name against the open
/// tag and consumes the `>`.
fn parse_close_tag(parser: &mut Parser<'_>, open_parts: &[AtomId]) -> Result<u32, JsError> {
    parser.next()?; // `<`
    let slash = parser.next_with_goal(LexGoal::Div)?;
    if slash.kind != TokenKind::Slash {
        return Err(parser.unexpected(&slash));
    }
    if open_parts.is_empty() {
        // Fragment close: `</>` carries no name to validate.
        let gt = parser.peek()?.clone();
        parser.expect_punct(TokenKind::GreaterThan)?;
        return Ok(gt.span.end);
    }
    let name = read_name(parser)?;
    if name.parts != open_parts {
        return Err(parser.error_at(
            slash.span.start,
            "Expected closing tag </...> to match the opening tag",
        ));
    }
    let gt = parser.peek()?.clone();
    parser.expect_punct(TokenKind::GreaterThan)?;
    Ok(gt.span.end)
}

/// A fragment (`<>…</>`) in rlx mode desugars to an array literal: `h`
/// flattens array children and `render` walks array roots/fragments, so no
/// special element type is needed.
fn fragment_expr(children: Vec<Expr>, start: u32, end: u32) -> Expr {
    let elements = children.into_iter().map(ArrayElement::Expr).collect();
    Expr {
        span: Span::new(start, end),
        kind: ExprKind::Array(ArrayLiteral {
            elements,
            rest_trailing_comma: false,
            span: Span::new(start, end),
        }),
    }
}

/// Cleans raw JSXText with Babel's rules: tabs become spaces, leading
/// whitespace is trimmed on continuation lines, trailing whitespace is
/// trimmed on every line but the last, and blank/whitespace-only lines
/// collapse. In-line single spaces survive, so `<a>x</a> <a>y</a>` keeps
/// the space while indentation between block elements does not.
fn clean_text(raw: &[u16]) -> Vec<u16> {
    // Split into lines on \n, \r, and \r\n.
    let mut lines: Vec<&[u16]> = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'\n' as u16 || raw[i] == b'\r' as u16 {
            lines.push(&raw[start..i]);
            if raw[i] == b'\r' as u16 && i + 1 < raw.len() && raw[i + 1] == b'\n' as u16 {
                i += 1;
            }
            start = i + 1;
        }
        i += 1;
    }
    lines.push(&raw[start..]);

    let space = b' ' as u16;
    let mut last_non_empty = 0;
    for (idx, line) in lines.iter().enumerate() {
        if line
            .iter()
            .any(|&unit| unit != space && unit != b'\t' as u16)
        {
            last_non_empty = idx;
        }
    }
    let mut out: Vec<u16> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let is_first = idx == 0;
        let is_last = idx + 1 == lines.len();
        let mut cleaned: Vec<u16> = Vec::with_capacity(line.len());
        for &unit in line.iter() {
            cleaned.push(if unit == b'\t' as u16 { space } else { unit });
        }
        if !is_first {
            while cleaned.first() == Some(&space) {
                cleaned.remove(0);
            }
        }
        if !is_last {
            while cleaned.last() == Some(&space) {
                cleaned.pop();
            }
        }
        if !cleaned.is_empty() {
            if idx != last_non_empty {
                out.extend_from_slice(&cleaned);
                out.push(space);
            } else {
                out.extend_from_slice(&cleaned);
            }
        }
    }
    out
}

/// The type argument for an element: a member path for dotted names, an
/// identifier reference for single capitalized names (a component), and a
/// string literal (the intrinsic name) otherwise.
fn element_tag(name: &JsxName, start: u32, end: u32) -> Expr {
    if name.is_member {
        return member_path(ident_expr(name.parts[0], start, end), &name.parts[1..], end);
    }
    if name.parts.len() == 1 {
        let uppercase = name
            .text
            .first()
            .map(|&unit| (b'A' as u16..=b'Z' as u16).contains(&unit))
            .unwrap_or(false);
        if uppercase {
            return ident_expr(name.parts[0], start, end);
        }
    }
    Expr {
        span: Span::new(start, end),
        kind: ExprKind::Literal(Literal::Str(Arc::from(&name.text[..]))),
    }
}

fn ident_expr(name: AtomId, start: u32, end: u32) -> Expr {
    Expr {
        span: Span::new(start, end),
        kind: ExprKind::Ident(name),
    }
}

/// Builds `base.p1.p2…` as a MemberExpression chain.
fn member_path(mut base: Expr, properties: &[AtomId], end: u32) -> Expr {
    let start = base.span.start;
    for &property in properties {
        base = Expr {
            span: Span::new(start, end),
            kind: ExprKind::Member(MemberExpr {
                object: Box::new(base),
                property: MemberProperty::Name(property),
                // A JSX member path is built from the tags as they are read, so
                // there is no token span to keep for a call's site.
                property_token: None,
                optional: false,
                span: Span::new(start, end),
            }),
        };
    }
    base
}

#[cfg(test)]
mod tests {
    use super::{JsxConfig, JsxFragment, JsxPath, JsxTransform};
    use crate::{
        parse_module, parse_module_with_jsx, parse_script, parse_script_jsx, parse_script_with_jsx,
    };
    use syntax::{
        Argument, Expr, ExprKind, Literal, MemberProperty, ModuleItem, PropertyName, StmtKind,
    };

    fn expr_of(source: &str, config: &JsxConfig) -> Expr {
        let program = parse_script_with_jsx(source, config)
            .unwrap_or_else(|error| panic!("expected {source:?} to parse: {error}"));
        assert_eq!(program.body.len(), 1);
        let stmt = program.body.into_iter().next().unwrap();
        let StmtKind::Expr(expr) = stmt.kind else {
            panic!("expected an expression statement for {source:?}");
        };
        expr
    }

    fn path_of(expr: &Expr) -> String {
        match &expr.kind {
            ExprKind::Ident(atom) => crux::lookup(*atom).to_string_lossy(),
            ExprKind::Member(member) => {
                let MemberProperty::Name(atom) = member.property else {
                    panic!("expected a named member in a JSX path");
                };
                format!(
                    "{}.{}",
                    path_of(&member.object),
                    crux::lookup(atom).to_string_lossy()
                )
            }
            other => panic!("expected an identifier path, got {other:?}"),
        }
    }

    fn text_of(expr: &Expr) -> String {
        match &expr.kind {
            ExprKind::Literal(Literal::Str(units)) => String::from_utf16_lossy(units),
            other => panic!("expected a string literal, got {other:?}"),
        }
    }

    fn call_parts(expr: &Expr) -> (String, Vec<&Expr>) {
        let ExprKind::Call(call) = &expr.kind else {
            panic!("expected a call, got {:?}", expr.kind);
        };
        let callee = path_of(&call.callee);
        let args = call
            .args
            .iter()
            .map(|arg| match arg {
                Argument::Expr(expr) => expr,
                Argument::Spread(_) => panic!("expected a plain JSX child argument"),
            })
            .collect();
        (callee, args)
    }

    fn classic() -> JsxConfig {
        JsxConfig::classic("React.createElement", "React.Fragment")
            .expect("valid classic JSX config")
    }

    #[test]
    fn jsx_is_off_by_default() {
        // Without the jsx entry point, `<` is only ever an operator, so a
        // script starting with one is a syntax error (spec parsing intact).
        assert!(parse_script("const v = <box/>;").is_err());
        // Relational expressions keep working under the default goal.
        assert!(parse_script("const r = a < b;").is_ok());
    }

    #[test]
    fn self_closing_elements_parse() {
        assert!(parse_script_jsx("const v = <box/>;").is_ok());
        assert!(parse_script_jsx("const v = <box />;").is_ok());
        // A capitalized name is a component reference, a dotted name a member.
        assert!(parse_script_jsx("const v = <Demo/>;").is_ok());
        assert!(parse_script_jsx("const v = <Form.Field/>;").is_ok());
    }

    #[test]
    fn dashed_and_namespaced_names_parse() {
        assert!(parse_script_jsx("const v = <my-box data-id=\"x\"/>;").is_ok());
        assert!(parse_script_jsx("const v = <my-element>text</my-element>;").is_ok());
        assert!(parse_script_jsx("const v = <svg:path/>;").is_ok());
    }

    #[test]
    fn attributes_accept_all_value_forms_and_spreads() {
        assert!(parse_script_jsx("const v = <box a=\"x\" b={1} c/>;").is_ok());
        assert!(parse_script_jsx("const v = <box value={speed} min={0} max={400}/>;").is_ok());
        assert!(parse_script_jsx("const v = <box {...props}/>;").is_ok());
        assert!(parse_script_jsx("const v = <box {...props} a={1} data-n=\"n\"/>;").is_ok());
    }

    #[test]
    fn fragments_parse() {
        assert!(parse_script_jsx("const v = <>a<b/>c</>;").is_ok());
        assert!(parse_script_jsx("const v = <panel><>nested</></panel>;").is_ok());
        assert!(parse_script_jsx("const v = <></>;").is_ok());
    }

    #[test]
    fn elements_nest_and_contain_expressions() {
        assert!(parse_script_jsx(
            "const v = (\n  <panel>\n    <label>{\"Settings\"}</label>\n    <button>{\"Go\"}</button>\n  </panel>\n);"
        )
        .is_ok());
        // Expression containers may themselves hold JSX.
        assert!(parse_script_jsx("const v = <box>{<inner/>}</box>;").is_ok());
    }

    #[test]
    fn text_children_parse() {
        assert!(parse_script_jsx("const v = <box>hello world</box>;").is_ok());
        // Comment-like and string-like text is raw, not lexed as JS.
        assert!(parse_script_jsx("const v = <box>50% off // sale</box>;").is_ok());
        assert!(parse_script_jsx("const v = <box>say \"hi\"</box>;").is_ok());
        // Indented blank lines between elements collapse; text flows.
        assert!(
            parse_script_jsx("const v = (\n  <box>\n    hello\n    <b>world</b>\n  </box>\n);")
                .is_ok()
        );
    }

    #[test]
    fn mismatched_close_tags_error() {
        let error = parse_script_jsx("const v = <box></other>;").unwrap_err();
        assert!(error.to_string().contains("closing tag"), "{error}");
    }

    #[test]
    fn unterminated_elements_error() {
        assert!(parse_script_jsx("const v = <box>hello").is_err());
        assert!(parse_script_jsx("const v = <>hello").is_err());
    }

    #[test]
    fn jsx_mode_keeps_relational_operators_working() {
        assert!(parse_script_jsx("const r = a < b && c > d;").is_ok());
    }

    #[test]
    fn jsx_config_validates_identifier_paths() {
        assert!(JsxConfig::classic("React.createElement", "React.Fragment").is_ok());
        assert!(JsxConfig::classic("h", "Fragment").is_ok());
        assert!(JsxConfig::classic("globalThis.React.createElement", "F").is_ok());
        for bad in ["", "a..b", "a b", "a()", "1a", ".a", "a.", "a-b", "a/b"] {
            assert!(
                JsxConfig::classic(bad, "F").is_err(),
                "factory {bad:?} must be invalid"
            );
            assert!(
                JsxConfig::classic("h", bad).is_err(),
                "fragment {bad:?} must be invalid"
            );
        }
    }

    #[test]
    fn rlx_config_keeps_the_legacy_lowering() {
        let config = JsxConfig::rlx();
        let expr = expr_of("<box a=\"x\">hi</box>;", &config);
        let (callee, args) = call_parts(&expr);
        assert_eq!(callee, "rlx.h");
        assert_eq!(args.len(), 3);
        assert_eq!(text_of(args[0]), "box");
        let ExprKind::Object(props) = &args[1].kind else {
            panic!("expected a props object");
        };
        assert_eq!(props.props.len(), 1);
        assert_eq!(text_of(args[2]), "hi");
        // Array fragments are the legacy rlx shape.
        let fragment = expr_of("<>a<b/></>;", &config);
        assert!(matches!(fragment.kind, ExprKind::Array(_)));
    }

    #[test]
    fn classic_factory_lowers_elements_props_and_children() {
        let config = classic();
        let expr = expr_of("<box a=\"x\" b={1} c {...p}><inner/></box>;", &config);
        let (callee, args) = call_parts(&expr);
        assert_eq!(callee, "React.createElement");
        assert_eq!(args.len(), 3);
        assert_eq!(text_of(args[0]), "box");
        let ExprKind::Object(props) = &args[1].kind else {
            panic!("expected a props object");
        };
        assert_eq!(props.props.len(), 4);
        assert!(matches!(
            &props.props[0],
            syntax::ObjectProperty::Init { key: PropertyName::Ident(atom), .. }
                if crux::lookup(*atom).to_string_lossy() == "a"
        ));
        assert!(matches!(props.props[3], syntax::ObjectProperty::Spread(_)));
        let (child_callee, child_args) = call_parts(args[2]);
        assert_eq!(child_callee, "React.createElement");
        assert_eq!(child_args.len(), 2);
        assert_eq!(text_of(child_args[0]), "inner");
    }

    #[test]
    fn classic_fragments_call_the_configured_fragment_path() {
        let config = classic();
        let expr = expr_of("<>a<b/></>;", &config);
        let (callee, args) = call_parts(&expr);
        assert_eq!(callee, "React.createElement");
        assert_eq!(args.len(), 4);
        assert_eq!(path_of(args[0]), "React.Fragment");
        let ExprKind::Object(props) = &args[1].kind else {
            panic!("expected an empty props object for the fragment");
        };
        assert!(props.props.is_empty());
        assert_eq!(text_of(args[2]), "a");
        let (child_callee, _) = call_parts(args[3]);
        assert_eq!(child_callee, "React.createElement");
    }

    #[test]
    fn classic_tags_keep_component_member_and_intrinsic_forms() {
        let config = JsxConfig::classic("h", "F").unwrap();
        let component_expr = expr_of("<Box/>;", &config);
        let (_, component) = call_parts(&component_expr);
        assert_eq!(path_of(component[0]), "Box");
        let member_expr = expr_of("<Form.Field/>;", &config);
        let (_, member) = call_parts(&member_expr);
        assert_eq!(path_of(member[0]), "Form.Field");
        let intrinsic_expr = expr_of("<my-box/>;", &config);
        let (_, intrinsic) = call_parts(&intrinsic_expr);
        assert_eq!(text_of(intrinsic[0]), "my-box");
        let dotted_expr = expr_of("<svg:path/>;", &config);
        let (_, dotted) = call_parts(&dotted_expr);
        assert_eq!(text_of(dotted[0]), "svg:path");
    }

    #[test]
    fn unsupported_fragments_report_a_configuration_error() {
        let config = JsxConfig::classic_without_fragments("h").unwrap();
        assert!(parse_script_with_jsx("<box/>;", &config).is_ok());
        let error = parse_script_with_jsx("<>a</>;", &config).unwrap_err();
        assert!(
            error.message.contains("fragment"),
            "unexpected error: {}",
            error.message
        );
        assert!(parse_script_with_jsx("<box><>a</></box>;", &config).is_err());
    }

    #[test]
    fn module_jsx_is_opt_in_and_uses_the_config() {
        let config = classic();
        assert!(parse_module("const v = <box/>;").is_err());
        let module = parse_module_with_jsx(
            "import x from './x.js';\nconst v = <box/>;\nexport default v;",
            &config,
        )
        .expect("module JSX parses");
        assert!(matches!(module.body[0], ModuleItem::Import(_)));
        assert!(matches!(module.body[1], ModuleItem::Stmt(_)));
        assert!(matches!(module.body[2], ModuleItem::Export(_)));
    }

    #[test]
    fn deeply_nested_jsx_is_guarded() {
        let config = JsxConfig::rlx();
        let depth = 100;
        let source = format!("{}x{}", "<a>".repeat(depth), "</a>".repeat(depth));
        assert!(parse_script_with_jsx(&source, &config).is_err());
    }

    #[test]
    fn jsx_config_derives_equality_and_hash() {
        let path = JsxPath::parse("a.b.c").unwrap();
        assert_eq!(path.segments(), ["a", "b", "c"]);
        assert_eq!(
            JsxConfig::rlx(),
            JsxConfig::from_transform(JsxTransform::Classic {
                factory: JsxPath::parse("rlx.h").unwrap(),
                fragment: JsxFragment::Array,
            })
        );
    }
}
