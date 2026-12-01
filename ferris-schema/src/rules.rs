//! The conditional-expression language of `depends_on` and friends.
//!
//! A `DocType` field may declare a condition (`mandatory_depends_on`,
//! `read_only_depends_on`, `depends_on`, `collapsible_depends_on`). The
//! expression is metadata, so it must never be handed to a JavaScript or Python
//! engine: a metadata author would become a code author. This module implements
//! the deliberately small, side-effect-free subset Frappe uses in practice:
//!
//! - field references (`status`, or `doc.status` for Frappe-style expressions);
//! - string (`'open'`, `"open"`), number, `true`/`false`/`null` (and Python's
//!   `True`/`False`/`None`) literals;
//! - list literals (`('a', 'b')`, `['a', 'b']`) and membership (`in`,
//!   `not in`);
//! - `==`, `!=`, `>`, `<`, `>=`, `<=`, `&&`, `||`, `!` (plus the Python
//!   spellings `and`, `or`, `not`), parentheses and a unary minus;
//! - an optional `eval:` prefix.
//!
//! Arithmetic, function calls and property access beyond the `doc.` prefix are
//! **not** part of the language. [`evaluate`] returns a [`RuleError`] for
//! anything it does not understand; callers decide the policy:
//!
//! * the Desk fails **open** (a typo must not hide a control the user needs to
//!   save the form) — see `ferris-desk-core::rules`;
//! * the document engine fails **closed** (an expression it cannot prove must
//!   not silently switch a required/read-only rule off) — see
//!   `ferris-document`'s validation.
//!
//! Pure `std`, no database and no `ferris-core`: this module is compiled by both
//! the native server and the wasm32 Desk build.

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

/// Why an expression was refused.
///
/// The message is meant for a validation error shown to the metadata author; it
/// names the offset in the original expression so a typo is findable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleError {
    /// Zero-based character offset in the expression (after the `eval:` prefix).
    pub position: usize,
    pub message: String,
}

impl RuleError {
    fn new(position: usize, message: impl Into<String>) -> Self {
        Self {
            position,
            message: message.into(),
        }
    }
}

impl fmt::Display for RuleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalid condition at character {}: {}",
            self.position + 1,
            self.message
        )
    }
}

impl std::error::Error for RuleError {}

type RuleResult<T> = std::result::Result<T, RuleError>;

/// Evaluate `expression` against `lookup`.
///
/// An empty expression (or the bare `eval:` prefix) means "true". An unknown
/// *field* resolves to the empty string, which is falsy, the same way an
/// undefined value behaves in JavaScript. Anything the parser does not
/// understand is an error, never a silent `false`.
///
/// # Errors
///
/// Returns [`RuleError`] for a malformed expression or a token the language does
/// not define, including the character offset.
pub fn evaluate(expression: &str, lookup: &dyn Fn(&str) -> Option<RuleValue>) -> RuleResult<bool> {
    let expression = expression.trim();
    let expression = expression
        .strip_prefix("eval:")
        .map_or(expression, str::trim);
    if expression.is_empty() {
        return Ok(true);
    }
    let tokens = tokenize(expression)?;
    let value = Parser::new(&tokens, expression.chars().count()).parse(lookup)?;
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
                    if character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.') {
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

struct Parser<'a> {
    tokens: &'a [Spanned],
    position: usize,
    end: usize,
}

impl<'a> Parser<'a> {
    const fn new(tokens: &'a [Spanned], end: usize) -> Self {
        Self {
            tokens,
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

    fn parse(&mut self, lookup: &dyn Fn(&str) -> Option<RuleValue>) -> RuleResult<RuleValue> {
        let value = self.parse_or(lookup)?;
        if self.position == self.tokens.len() {
            Ok(value)
        } else {
            self.error("unexpected token after the expression")
        }
    }

    fn parse_or(&mut self, lookup: &dyn Fn(&str) -> Option<RuleValue>) -> RuleResult<RuleValue> {
        let mut left = self.parse_and(lookup)?;
        while self.eat(&Token::Or) {
            let right = self.parse_and(lookup)?;
            left = RuleValue::Bool(left.truthy() || right.truthy());
        }
        Ok(left)
    }

    fn parse_and(&mut self, lookup: &dyn Fn(&str) -> Option<RuleValue>) -> RuleResult<RuleValue> {
        let mut left = self.parse_equality(lookup)?;
        while self.eat(&Token::And) {
            let right = self.parse_equality(lookup)?;
            left = RuleValue::Bool(left.truthy() && right.truthy());
        }
        Ok(left)
    }

    fn parse_equality(
        &mut self,
        lookup: &dyn Fn(&str) -> Option<RuleValue>,
    ) -> RuleResult<RuleValue> {
        let mut left = self.parse_comparison(lookup)?;
        loop {
            if self.eat(&Token::Eq) {
                let right = self.parse_comparison(lookup)?;
                left = RuleValue::Bool(equal(&left, &right));
            } else if self.eat(&Token::Ne) {
                let right = self.parse_comparison(lookup)?;
                left = RuleValue::Bool(!equal(&left, &right));
            } else if self.eat(&Token::In) {
                let right = self.parse_membership(lookup)?;
                left = RuleValue::Bool(membership(&left, &right, false));
            } else if self.peek() == Some(&Token::Not) && self.peek_next() == Some(&Token::In) {
                self.position += 2;
                let right = self.parse_membership(lookup)?;
                left = RuleValue::Bool(membership(&left, &right, true));
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_comparison(
        &mut self,
        lookup: &dyn Fn(&str) -> Option<RuleValue>,
    ) -> RuleResult<RuleValue> {
        let mut left = self.parse_unary(lookup)?;
        loop {
            let operator = match self.peek() {
                Some(Token::Gt) => Token::Gt,
                Some(Token::Lt) => Token::Lt,
                Some(Token::Ge) => Token::Ge,
                Some(Token::Le) => Token::Le,
                _ => return Ok(left),
            };
            self.position += 1;
            let right = self.parse_unary(lookup)?;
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

    fn parse_unary(&mut self, lookup: &dyn Fn(&str) -> Option<RuleValue>) -> RuleResult<RuleValue> {
        if self.eat(&Token::Not) {
            let value = self.parse_unary(lookup)?;
            return Ok(RuleValue::Bool(!value.truthy()));
        }
        if self.eat(&Token::Minus) {
            let value = self.parse_unary(lookup)?;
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
        self.parse_primary(lookup)
    }

    /// The right-hand side of `in`/`not in`: a bracketed list or one value.
    fn parse_membership(
        &mut self,
        lookup: &dyn Fn(&str) -> Option<RuleValue>,
    ) -> RuleResult<RuleValue> {
        let closer = match self.peek() {
            Some(Token::LParen) => Token::RParen,
            Some(Token::LBracket) => Token::RBracket,
            _ => return self.parse_comparison(lookup),
        };
        self.position += 1;
        let mut items = Vec::new();
        if self.eat(&closer) {
            return Ok(RuleValue::List(items));
        }
        loop {
            items.push(self.parse_or(lookup)?);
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

    fn parse_primary(
        &mut self,
        lookup: &dyn Fn(&str) -> Option<RuleValue>,
    ) -> RuleResult<RuleValue> {
        match self.advance().cloned() {
            Some(Token::LParen) => {
                let value = self.parse_or(lookup)?;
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
                    items.push(self.parse_or(lookup)?);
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
            Some(Token::Ident(name)) => {
                let name = name.strip_prefix("doc.").unwrap_or(&name);
                Ok(lookup(name).unwrap_or_else(|| RuleValue::Text(String::new())))
            }
            Some(token) => self.error(format!("unexpected token {token:?}")),
            None => self.error("unexpected end of expression"),
        }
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
