//! The conditional-expression language of `depends_on` and friends.
//!
//! A `DocType` field may declare a condition (`mandatory_depends_on`,
//! `read_only_depends_on`, `depends_on`, `collapsible_depends_on`). The
//! expression is metadata, so it must never be handed to a JavaScript or Python
//! engine: a metadata author would become a code author. This module implements
//! the deliberately small, side-effect-free subset Frappe uses in practice:
//!
//! - field references (`status`, or `doc.status` for Frappe-style expressions);
//! - the special variables `__islocal` (the document has no stored row yet) and
//!   `__unsaved` (the document is new or has unsaved changes), bare or as
//!   `doc.__islocal`;
//! - `parent.<field>` for a child-table row whose parent document the context
//!   provides;
//! - string (`'open'`, `"open"`), number, `true`/`false`/`null` (and Python's
//!   `True`/`False`/`None`) literals;
//! - list literals (`('a', 'b')`, `['a', 'b']`) and membership (`in`,
//!   `not in`);
//! - `==`/`===` and `!=`/`!==`, `>`, `<`, `>=`, `<=`, `&&`, `||`, `!` (plus the
//!   Python spellings `and`, `or`, `not`), parentheses and a unary minus;
//! - member access on a resolved value: `.length` (lists and text) and
//!   `.includes(x)` (lists and text), e.g. `doc.items.length`;
//! - an optional `eval:` prefix.
//!
//! Dots are member access, so a field name itself may not contain one. Every
//! other member, an unknown root with a dot, a method call, arithmetic, or a
//! special variable the caller did not supply is a typed [`RuleError`] — never a
//! silent `false`. Callers decide the policy:
//!
//! * the Desk fails **open** (a typo must not hide a control the user needs to
//!   save the form) — see `ferris-desk-core::rules`;
//! * the document engine fails **closed** (an expression it cannot prove must
//!   not silently switch a required/read-only rule off) — see
//!   `ferris-document`'s validation.
//!
//! Pure `std`, no database: the grammar is compiled by both the native server
//! and the wasm32 Desk build. The one projection from a document value lives
//! behind `native`, because `ferris-core` is optional in that build.

use std::cmp::Ordering;
use std::fmt;

/// A resolved operand: a field's current value or an expression literal.
#[derive(Debug, Clone, PartialEq)]
pub enum RuleValue {
    /// Text or a value that is not a check box (numbers arrive as text).
    Text(String),
    /// A `Check` field's boolean state.
    Bool(bool),
    /// A numeric literal.
    Number(f64),
    /// A list literal (`in`'s right-hand side, or a bare list).
    List(Vec<Self>),
}

impl RuleValue {
    /// JS-like truthiness with the one convention the framework already uses for
    /// stored values: `"0"` and `"false"` are false, not just the empty string.
    #[must_use]
    pub fn truthy(&self) -> bool {
        match self {
            Self::Text(text) => {
                let text = text.trim();
                !text.is_empty() && text != "0" && !text.eq_ignore_ascii_case("false")
            }
            Self::Bool(value) => *value,
            Self::Number(number) => *number != 0.0,
            Self::List(items) => !items.is_empty(),
        }
    }

    /// The value in the shape a string comparison expects. A check box has no
    /// text of its own; it compares as the `"1"`/`"0"` it is stored as.
    fn as_text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Bool(true) => "1".to_string(),
            Self::Bool(false) => "0".to_string(),
            Self::Number(number) => number.to_string(),
            Self::List(items) => items
                .iter()
                .map(Self::as_text)
                .collect::<Vec<_>>()
                .join(","),
        }
    }

    fn as_number(&self) -> Option<f64> {
        match self {
            Self::Text(text) => text.trim().parse::<f64>().ok(),
            Self::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
            Self::Number(number) => Some(*number),
            Self::List(_) => None,
        }
    }
}

/// Project a stored document value onto the rule language.
///
/// `Check` columns arrive as [`RuleValue::Bool`] from a reconstructed document
/// and as `"1"`/`"0"` from a raw body; both are truthy exactly the way the Desk
/// evaluates them. A missing field already arrives as `Value::Null`.
///
/// This is the one projection: the document engine and the server-side action
/// runner call it instead of each keeping a copy that can drift. It lives behind
/// `native` because that is the only build with `ferris-core`.
#[cfg(feature = "native")]
#[must_use]
pub fn rule_value(value: &ferris_core::Value) -> RuleValue {
    match value {
        ferris_core::Value::Bool(flag) => RuleValue::Bool(*flag),
        ferris_core::Value::String(text) => RuleValue::Text(text.clone()),
        ferris_core::Value::Array(items) => RuleValue::List(items.iter().map(rule_value).collect()),
        ferris_core::Value::Object(_) | ferris_core::Value::Null => RuleValue::Text(String::new()),
        // The rule language is `f64`-based; this is a comparison projection,
        // never the storage path.
        ferris_core::Value::Number(_) | ferris_core::Value::Decimal(_) => {
            RuleValue::Number(value.as_f64().unwrap_or(0.0))
        }
    }
}

/// Whether an expression is malformed or merely outside what this context can
/// answer.
///
/// Both are refused, but the distinction matters to a caller: a
/// [`Self::Unsupported`] error for `__islocal` or `parent.x` means the grammar
/// accepted the expression and the *supplier* of the context has to provide the
/// missing state; [`Self::Syntax`] means the metadata itself is wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleErrorKind {
    /// The expression is not in the language.
    Syntax,
    /// The expression is in the language but the context cannot resolve it
    /// (a missing `is_new`/`is_dirty`/`parent`, an unknown member, …).
    Unsupported,
}

/// Why an expression was refused.
///
/// The message is meant for a validation error shown to the metadata author; it
/// names the offset in the original expression so a typo is findable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleError {
    /// Zero-based character offset in the expression (after the `eval:` prefix).
    pub position: usize,
    pub message: String,
    /// Whether the metadata is malformed or the context is incomplete.
    pub kind: RuleErrorKind,
}

impl RuleError {
    fn new(position: usize, message: impl Into<String>) -> Self {
        Self {
            position,
            message: message.into(),
            kind: RuleErrorKind::Syntax,
        }
    }

    fn unsupported(position: usize, message: impl Into<String>) -> Self {
        Self {
            position,
            message: message.into(),
            kind: RuleErrorKind::Unsupported,
        }
    }
}

impl fmt::Display for RuleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self.kind {
            RuleErrorKind::Syntax => "invalid condition",
            RuleErrorKind::Unsupported => "unsupported condition",
        };
        write!(
            formatter,
            "{label} at character {}: {}",
            self.position + 1,
            self.message
        )
    }
}

impl std::error::Error for RuleError {}

type RuleResult<T> = std::result::Result<T, RuleError>;

/// The shape every caller already uses for a field lookup.
pub type FieldLookup<'a> = dyn Fn(&str) -> Option<RuleValue> + 'a;

/// The document state a condition may ask for beyond its own fields.
///
/// Every fact is optional: [`Default`] is the "the caller did not supply this"
/// context, so `__islocal`, `__unsaved` and `parent.x` are refused with a typed
/// [`RuleErrorKind::Unsupported`] instead of resolving to a falsy empty value.
/// A caller that *does* know the state (the Desk form, a server validating a
/// child row) fills in the fields it has.
#[derive(Clone, Copy, Default)]
pub struct RuleContext<'a> {
    /// `__islocal`: the document has no stored row yet.
    pub is_new: Option<bool>,
    /// `__unsaved`: the document is new or has changes that are not saved.
    pub is_dirty: Option<bool>,
    /// The parent document, for a child-table row's `parent.<field>`.
    pub parent: Option<&'a FieldLookup<'a>>,
}

/// Evaluate `expression` against `lookup` with the default (empty) context.
///
/// An empty expression (or the bare `eval:` prefix) means "true". An unknown
/// *field* resolves to the empty string, which is falsy, the same way an
/// undefined value behaves in JavaScript. Anything the parser does not
/// understand — including a special variable the context does not carry — is an
/// error, never a silent `false`.
///
/// # Errors
///
/// Returns [`RuleError`] for a malformed expression, a token the language does
/// not define, or a construction the context cannot resolve, including the
/// character offset.
pub fn evaluate(expression: &str, lookup: &dyn Fn(&str) -> Option<RuleValue>) -> RuleResult<bool> {
    evaluate_with(expression, lookup, &RuleContext::default())
}

/// Evaluate `expression` against `lookup` and `context`.
///
/// This is [`evaluate`] plus the document state (`__islocal`, `__unsaved`,
/// `parent.<field>`) a child-table or form caller can provide. The context is
/// still explicit: omitting a fact is a typed error, not `false`.
///
/// # Errors
///
/// Same as [`evaluate`], plus [`RuleErrorKind::Unsupported`] when the expression
/// uses a fact the context does not provide.
pub fn evaluate_with(
    expression: &str,
    lookup: &dyn Fn(&str) -> Option<RuleValue>,
    context: &RuleContext<'_>,
) -> RuleResult<bool> {
    let expression = expression.trim();
    let expression = expression
        .strip_prefix("eval:")
        .map_or(expression, str::trim);
    if expression.is_empty() {
        return Ok(true);
    }
    let tokens = tokenize(expression)?;
    let value = Parser::new(&tokens, expression.chars().count(), lookup, context).parse()?;
    Ok(value.truthy())
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Text(String),
    Number(f64),
    True,
    False,
    Null,
    Eq,
    Ne,
    Ge,
    Le,
    Gt,
    Lt,
    And,
    Or,
    Not,
    In,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Dot,
    Minus,
}

#[derive(Debug, Clone)]
struct Spanned {
    token: Token,
    at: usize,
}

/// Split an expression into tokens, or fail on a character the language does not
/// define.
#[allow(clippy::too_many_lines)] // One branch per token kind; splitting hides the grammar.
fn tokenize(input: &str) -> RuleResult<Vec<Spanned>> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let current = chars[i];
        if current.is_whitespace() {
            i += 1;
            continue;
        }
        // `===`/`!==` are exact aliases of `==`/`!=`: Frappe expressions are
        // frequently written by people with a JavaScript habit, and refusing
        // them used to switch the rule off. Checked before the two-character
        // operators so the third character is not left as a stray token.
        if i + 2 < chars.len() {
            let strict = match (current, chars[i + 1], chars[i + 2]) {
                ('=', '=', '=') => Some(Token::Eq),
                ('!', '=', '=') => Some(Token::Ne),
                _ => None,
            };
            if let Some(token) = strict {
                tokens.push(Spanned { token, at: i });
                i += 3;
                continue;
            }
        }
        if i + 1 < chars.len() {
            let pair = (current, chars[i + 1]);
            let two_char = match pair {
                ('=', '=') => Some(Token::Eq),
                ('!', '=') => Some(Token::Ne),
                ('>', '=') => Some(Token::Ge),
                ('<', '=') => Some(Token::Le),
                ('&', '&') => Some(Token::And),
                ('|', '|') => Some(Token::Or),
                _ => None,
            };
            if let Some(token) = two_char {
                tokens.push(Spanned { token, at: i });
                i += 2;
                continue;
            }
        }
        let at = i;
        let token = match current {
            '>' => {
                i += 1;
                Token::Gt
            }
            '<' => {
                i += 1;
                Token::Lt
            }
            '!' => {
                i += 1;
                Token::Not
            }
            '-' => {
                i += 1;
                Token::Minus
            }
            '(' => {
                i += 1;
                Token::LParen
            }
            ')' => {
                i += 1;
                Token::RParen
            }
            '[' => {
                i += 1;
                Token::LBracket
            }
            ']' => {
                i += 1;
                Token::RBracket
            }
            ',' => {
                i += 1;
                Token::Comma
            }
            // A dot after a value is member access. A leading `.5` was already
            // consumed by the number branch above, so this is unambiguous.
            '.' => {
                i += 1;
                Token::Dot
            }
            '\'' | '"' => {
                let quote = current;
                i += 1;
                let mut text = String::new();
                let mut closed = false;
                while i < chars.len() {
                    let character = chars[i];
                    if character == '\\' {
                        i += 1;
                        if i < chars.len() {
                            text.push(chars[i]);
                            i += 1;
                        } else {
                            return Err(RuleError::new(at, "unterminated escape sequence"));
                        }
                    } else if character == quote {
                        i += 1;
                        closed = true;
                        break;
                    } else {
                        text.push(character);
                        i += 1;
                    }
                }
                if !closed {
                    return Err(RuleError::new(at, "unterminated string literal"));
                }
                Token::Text(text)
            }
            character
                if character.is_ascii_digit()
                    || (character == '.'
                        && i + 1 < chars.len()
                        && chars[i + 1].is_ascii_digit()) =>
            {
                let start = i;
                let mut seen_dot = false;
                while i < chars.len() {
                    let character = chars[i];
                    if character.is_ascii_digit() {
                        i += 1;
                    } else if character == '.' && !seen_dot {
                        seen_dot = true;
                        i += 1;
                    } else {
                        break;
                    }
                }
                let raw: String = chars[start..i].iter().collect();
                Token::Number(
                    raw.parse::<f64>()
                        .map_err(|_| RuleError::new(start, "invalid number literal"))?,
                )
            }
            character if character.is_ascii_alphabetic() || character == '_' => {
                let start = i;
                i += 1;
                while i < chars.len() {
                    let character = chars[i];
                    // No dot here: `doc.items.length` is three identifiers
                    // joined by member access, not one identifier.
                    if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                let word: String = chars[start..i].iter().collect();
                match word.as_str() {
                    "true" | "True" => Token::True,
                    "false" | "False" => Token::False,
                    "null" | "None" => Token::Null,
                    "and" => Token::And,
                    "or" => Token::Or,
                    "not" => Token::Not,
                    "in" => Token::In,
                    _ => Token::Ident(word),
                }
            }
            _ => {
                return Err(RuleError::new(
                    at,
                    format!("unsupported character `{current}`"),
                ));
            }
        };
        tokens.push(Spanned { token, at });
    }
    Ok(tokens)
}

struct Parser<'t, 'c> {
    tokens: &'t [Spanned],
    lookup: &'c dyn Fn(&str) -> Option<RuleValue>,
    context: &'c RuleContext<'c>,
    position: usize,
    end: usize,
}

impl<'t, 'c> Parser<'t, 'c> {
    const fn new(
        tokens: &'t [Spanned],
        end: usize,
        lookup: &'c dyn Fn(&str) -> Option<RuleValue>,
        context: &'c RuleContext<'c>,
    ) -> Self {
        Self {
            tokens,
            lookup,
            context,
            position: 0,
            end,
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position).map(|spanned| &spanned.token)
    }

    fn peek_next(&self) -> Option<&Token> {
        self.tokens
            .get(self.position + 1)
            .map(|spanned| &spanned.token)
    }

    fn at(&self) -> usize {
        self.tokens
            .get(self.position)
            .map_or(self.end, |spanned| spanned.at)
    }

    fn advance(&mut self) -> Option<&Token> {
        let token = self.tokens.get(self.position).map(|spanned| &spanned.token);
        if token.is_some() {
            self.position += 1;
        }
        token
    }

    fn eat(&mut self, token: &Token) -> bool {
        if self.peek() == Some(token) {
            self.position += 1;
            true
        } else {
            false
        }
    }

    fn error<T>(&self, message: impl Into<String>) -> RuleResult<T> {
        Err(RuleError::new(self.at(), message))
    }

    fn parse(&mut self) -> RuleResult<RuleValue> {
        let value = self.parse_or()?;
        if self.position == self.tokens.len() {
            Ok(value)
        } else {
            self.error("unexpected token after the expression")
        }
    }

    fn parse_or(&mut self) -> RuleResult<RuleValue> {
        let mut left = self.parse_and()?;
        while self.eat(&Token::Or) {
            let right = self.parse_and()?;
            left = RuleValue::Bool(left.truthy() || right.truthy());
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> RuleResult<RuleValue> {
        let mut left = self.parse_equality()?;
        while self.eat(&Token::And) {
            let right = self.parse_equality()?;
            left = RuleValue::Bool(left.truthy() && right.truthy());
        }
        Ok(left)
    }

    fn parse_equality(&mut self) -> RuleResult<RuleValue> {
        let mut left = self.parse_comparison()?;
        loop {
            if self.eat(&Token::Eq) {
                let right = self.parse_comparison()?;
                left = RuleValue::Bool(equal(&left, &right));
            } else if self.eat(&Token::Ne) {
                let right = self.parse_comparison()?;
                left = RuleValue::Bool(!equal(&left, &right));
            } else if self.eat(&Token::In) {
                let right = self.parse_membership()?;
                left = RuleValue::Bool(membership(&left, &right, false));
            } else if self.peek() == Some(&Token::Not) && self.peek_next() == Some(&Token::In) {
                self.position += 2;
                let right = self.parse_membership()?;
                left = RuleValue::Bool(membership(&left, &right, true));
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_comparison(&mut self) -> RuleResult<RuleValue> {
        let mut left = self.parse_unary()?;
        loop {
            let operator = match self.peek() {
                Some(Token::Gt) => Token::Gt,
                Some(Token::Lt) => Token::Lt,
                Some(Token::Ge) => Token::Ge,
                Some(Token::Le) => Token::Le,
                _ => return Ok(left),
            };
            self.position += 1;
            let right = self.parse_unary()?;
            let ordering = compare(&left, &right);
            left = RuleValue::Bool(matches!(
                (operator, ordering),
                (Token::Gt, Some(Ordering::Greater))
                    | (Token::Lt, Some(Ordering::Less))
                    | (Token::Ge, Some(Ordering::Greater | Ordering::Equal))
                    | (Token::Le, Some(Ordering::Less | Ordering::Equal))
            ));
        }
    }

    fn parse_unary(&mut self) -> RuleResult<RuleValue> {
        if self.eat(&Token::Not) {
            let value = self.parse_unary()?;
            return Ok(RuleValue::Bool(!value.truthy()));
        }
        if self.eat(&Token::Minus) {
            let value = self.parse_unary()?;
            return match value {
                RuleValue::Number(number) => Ok(RuleValue::Number(-number)),
                other => {
                    let Some(number) = other.as_number() else {
                        return self.error("unary minus needs a number");
                    };
                    Ok(RuleValue::Number(-number))
                }
            };
        }
        self.parse_primary()
    }

    /// The right-hand side of `in`/`not in`: a bracketed list or one value.
    fn parse_membership(&mut self) -> RuleResult<RuleValue> {
        let closer = match self.peek() {
            Some(Token::LParen) => Token::RParen,
            Some(Token::LBracket) => Token::RBracket,
            _ => return self.parse_comparison(),
        };
        self.position += 1;
        let mut items = Vec::new();
        if self.eat(&closer) {
            return Ok(RuleValue::List(items));
        }
        loop {
            items.push(self.parse_or()?);
            if self.eat(&closer) {
                break;
            }
            if !self.eat(&Token::Comma) {
                return self.error("expected `,` or the end of the list");
            }
            // A trailing comma is accepted, the way Python and JS accept it.
            if self.eat(&closer) {
                break;
            }
        }
        Ok(RuleValue::List(items))
    }

    fn parse_primary(&mut self) -> RuleResult<RuleValue> {
        let at = self.at();
        match self.advance().cloned() {
            Some(Token::LParen) => {
                let value = self.parse_or()?;
                if !self.eat(&Token::RParen) {
                    return self.error("expected `)`");
                }
                Ok(value)
            }
            Some(Token::LBracket) => {
                let mut items = Vec::new();
                if self.eat(&Token::RBracket) {
                    return Ok(RuleValue::List(items));
                }
                loop {
                    items.push(self.parse_or()?);
                    if self.eat(&Token::RBracket) {
                        break;
                    }
                    if !self.eat(&Token::Comma) {
                        return self.error("expected `,` or `]`");
                    }
                    if self.eat(&Token::RBracket) {
                        break;
                    }
                }
                Ok(RuleValue::List(items))
            }
            Some(Token::Text(text)) => Ok(RuleValue::Text(text)),
            Some(Token::Number(number)) => Ok(RuleValue::Number(number)),
            Some(Token::True) => Ok(RuleValue::Bool(true)),
            Some(Token::False) => Ok(RuleValue::Bool(false)),
            Some(Token::Null) => Ok(RuleValue::Text(String::new())),
            Some(Token::Ident(name)) => self.parse_path(at, &name),
            Some(token) => self.error(format!("unexpected token {token:?}")),
            None => self.error("unexpected end of expression"),
        }
    }

    /// Resolve an identifier and its `.member` chain.
    ///
    /// Only `doc.` and `parent.` are roots that take members. A bare identifier
    /// stays a plain field reference (the existing grammar), and any other
    /// dotted identifier is refused instead of being looked up as one impossible
    /// field name — the bug that made `doc.kind === 'x'` false in silence.
    fn parse_path(&mut self, at: usize, root: &str) -> RuleResult<RuleValue> {
        let mut members: Vec<(usize, String)> = Vec::new();
        while self.peek() == Some(&Token::Dot) {
            let dot_at = self.at();
            self.position += 1;
            let member_at = self.at();
            match self.advance().cloned() {
                Some(Token::Ident(name)) => members.push((member_at, name)),
                Some(token) => {
                    return Err(RuleError::unsupported(
                        dot_at,
                        format!("expected a member name after `.`, found {token:?}"),
                    ));
                }
                None => {
                    return Err(RuleError::unsupported(
                        dot_at,
                        "expected a member name after `.`",
                    ));
                }
            }
        }

        match root {
            "__islocal" | "__unsaved" => {
                if let Some((member_at, member)) = members.first() {
                    return Err(RuleError::unsupported(
                        *member_at,
                        format!("`{root}.{member}` is not a supported expression"),
                    ));
                }
                self.special_state(at, root)
            }
            "parent" => {
                let Some((_, field)) = members.first() else {
                    return Err(RuleError::unsupported(
                        at,
                        "`parent` needs a field (`parent.<field>`)",
                    ));
                };
                let Some(parent) = self.context.parent else {
                    return Err(RuleError::unsupported(
                        at,
                        format!(
                            "`parent.{field}` is not available in this context (no parent \
                             document)"
                        ),
                    ));
                };
                let base = parent(field).unwrap_or_else(|| RuleValue::Text(String::new()));
                self.apply_members(base, &members[1..])
            }
            "doc" => {
                let Some((_, field)) = members.first() else {
                    // A field literally named `doc` keeps its old meaning.
                    return Ok(self.field("doc"));
                };
                // Frappe also spells the special variables as `doc.__islocal`;
                // both spellings mean the document's state, not a column.
                if matches!(field.as_str(), "__islocal" | "__unsaved") {
                    if let Some((member_at, member)) = members.get(1) {
                        return Err(RuleError::unsupported(
                            *member_at,
                            format!("`doc.{field}.{member}` is not a supported expression"),
                        ));
                    }
                    return self.special_state(at, field);
                }
                let base = self.field(field);
                self.apply_members(base, &members[1..])
            }
            _ => {
                if let Some((member_at, member)) = members.first() {
                    return Err(RuleError::unsupported(
                        *member_at,
                        format!(
                            "unknown identifier `{root}.{member}`: only `doc.` and `parent.` \
                             take a member"
                        ),
                    ));
                }
                Ok(self.field(root))
            }
        }
    }

    /// `__islocal`/`__unsaved` from the context, or a typed error when the
    /// context does not carry them.
    fn special_state(&self, at: usize, name: &str) -> RuleResult<RuleValue> {
        let known = if name == "__islocal" {
            self.context.is_new
        } else {
            self.context.is_dirty
        };
        known.map(RuleValue::Bool).ok_or_else(|| {
            RuleError::unsupported(
                at,
                format!("`{name}` needs the document's state and this context does not provide it"),
            )
        })
    }

    /// A named field of the current document; an unknown one is the empty
    /// string, the same as an undefined value in JavaScript.
    fn field(&self, name: &str) -> RuleValue {
        (self.lookup)(name).unwrap_or_else(|| RuleValue::Text(String::new()))
    }

    /// Apply the `.member` chain that follows a resolved root value.
    fn apply_members(
        &mut self,
        mut value: RuleValue,
        members: &[(usize, String)],
    ) -> RuleResult<RuleValue> {
        for (at, member) in members {
            value = match member.as_str() {
                "length" => length_of(*at, &value)?,
                "includes" => self.parse_includes(*at, &value)?,
                other => {
                    return Err(RuleError::unsupported(
                        *at,
                        format!(
                            "unknown member `.{other}`: the language supports `.length` and \
                             `.includes(...)`"
                        ),
                    ));
                }
            };
        }
        Ok(value)
    }

    /// `value.includes(argument)` on a list or a text.
    fn parse_includes(&mut self, at: usize, base: &RuleValue) -> RuleResult<RuleValue> {
        if !matches!(base, RuleValue::List(_) | RuleValue::Text(_)) {
            return Err(RuleError::unsupported(
                at,
                "`.includes(...)` is only defined for lists and text",
            ));
        }
        if !self.eat(&Token::LParen) {
            return Err(RuleError::unsupported(
                at,
                "`.includes(...)` needs exactly one argument",
            ));
        }
        let argument = self.parse_or()?;
        if !self.eat(&Token::RParen) {
            return self.error("expected `)` after the `includes` argument");
        }
        Ok(RuleValue::Bool(membership(&argument, base, false)))
    }
}

/// `.length` of a list or a text.
///
/// Text counts Unicode scalar values, the way Python's `len` does; a check box
/// or a number has no length and is refused instead of answering `0`.
// A length cannot come close to `f64`'s 2^53 exact-integer limit.
#[allow(clippy::cast_precision_loss)]
fn length_of(at: usize, value: &RuleValue) -> RuleResult<RuleValue> {
    match value {
        RuleValue::List(items) => Ok(RuleValue::Number(items.len() as f64)),
        RuleValue::Text(text) => Ok(RuleValue::Number(text.chars().count() as f64)),
        RuleValue::Bool(_) | RuleValue::Number(_) => Err(RuleError::unsupported(
            at,
            "`.length` is only defined for lists and text",
        )),
    }
}

fn equal(left: &RuleValue, right: &RuleValue) -> bool {
    match (left.as_number(), right.as_number()) {
        (Some(left), Some(right)) => (left - right).abs() < f64::EPSILON,
        _ => left.as_text() == right.as_text(),
    }
}

/// Whether `left` belongs to `right`.
///
/// A list answers membership element by element; text follows Python's `in`
/// (substring), which is how a `Select` value is checked against a list of
/// options written as a string. Anything else compares by equality.
fn membership(left: &RuleValue, right: &RuleValue, negate: bool) -> bool {
    let found = match right {
        RuleValue::List(items) => items.iter().any(|item| equal(left, item)),
        RuleValue::Text(text) => text.contains(&left.as_text()),
        other => equal(left, other),
    };
    found != negate
}

fn compare(left: &RuleValue, right: &RuleValue) -> Option<Ordering> {
    match (left.as_number(), right.as_number()) {
        (Some(left), Some(right)) => left.partial_cmp(&right),
        _ => Some(left.as_text().cmp(&right.as_text())),
    }
}

#[cfg(test)]
mod tests;
