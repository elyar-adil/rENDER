use std::borrow::Cow;
use std::sync::Arc;

use super::{JsBigInt, JsError, JsErrorKind, RuntimeLimits};
use crate::bigint::digit_count_fits;
use crate::utf16::{JsString, push_code_point};

/// UTF-16 program text can contain isolated surrogate code units, including
/// in eval, Function source, `RegExp` literals and templates. The lexer still
/// uses fast UTF-8 byte offsets: only isolated units have a sparse side table.
/// A real U+FFFD remains distinguishable from a surrogate at every offset.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SourceText {
    text: String,
    surrogates: Option<Arc<[(usize, u16)]>>,
}

impl SourceText {
    pub(super) fn from_js(source: &JsString) -> Self {
        let mut text = String::with_capacity(source.len());
        let mut surrogates = Vec::new();
        for item in char::decode_utf16(source.units().iter().copied()) {
            match item {
                Ok(character) => text.push(character),
                Err(error) => {
                    surrogates.push((text.len(), error.unpaired_surrogate()));
                    text.push(char::REPLACEMENT_CHARACTER);
                }
            }
        }
        Self {
            text,
            surrogates: (!surrogates.is_empty()).then(|| Arc::from(surrogates)),
        }
    }

    fn slice(source: &str, surrogates: &[(usize, u16)], from: usize, to: usize) -> Self {
        let start = surrogates.partition_point(|(offset, _)| *offset < from);
        let end = surrogates.partition_point(|(offset, _)| *offset < to);
        let mapped = (start < end).then(|| {
            Arc::from(
                surrogates[start..end]
                    .iter()
                    .map(|(offset, unit)| (offset - from, *unit))
                    .collect::<Vec<_>>(),
            )
        });
        Self {
            text: source[from..to].to_owned(),
            surrogates: mapped,
        }
    }

    pub(super) fn as_str(&self) -> &str {
        &self.text
    }
}

/// Recover the original code units of a UTF-8 slice using its offsets.
pub(super) fn source_units(
    source: &str,
    surrogates: &[(usize, u16)],
    from: usize,
    to: usize,
) -> JsString {
    let slice = &source[from..to];
    let start = surrogates.partition_point(|(offset, _)| *offset < from);
    let end = surrogates.partition_point(|(offset, _)| *offset < to);
    if start == end {
        return JsString::from(slice);
    }
    let mut units = Vec::with_capacity(slice.len());
    let mut cursor = start;
    for (offset, character) in slice.char_indices() {
        if cursor < end && surrogates[cursor].0 == offset + from {
            units.push(surrogates[cursor].1);
            cursor += 1;
        } else {
            push_code_point(&mut units, u32::from(character));
        }
    }
    JsString::from_unit_vec(units)
}

/// Reserved words in every context (ECMA-262 12.7.2, Table 37 minus the
/// contextual and strict-only words). Spelled with an escape they are a
/// syntax error wherever a name is needed, and fine as a property name.
const ESCAPE_RESTRICTED_WORDS: &[&str] = &[
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "new",
    "null",
    "return",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
];

#[derive(Clone, Debug, PartialEq)]
pub(super) enum TokenKind<'src> {
    /// The usual spelling borrows source bytes. Only a Unicode escape
    /// requires assembling a separate string before parsing.
    Identifier(Cow<'src, str>),
    /// A reserved word spelled with a Unicode escape, such as `if`. It is
    /// not a keyword and never an identifier (ECMA-262 12.7.2), so only a
    /// property name may use it.
    EscapedReserved(Box<str>),
    /// `#name`, the private-name form used by class fields and methods.
    PrivateName(Box<str>),
    String(JsString),
    Number(f64),
    // Keep infrequent, larger payloads out of every punctuation token.
    /// A `BigInt` literal: an integer with the `n` suffix (ECMA-262 12.9.6).
    BigInt(Box<JsBigInt>),
    RegexLiteral(Box<(JsString, String)>),
    Template(Box<[TemplatePart]>),
    Let,
    Const,
    Var,
    Function,
    Return,
    New,
    Throw,
    Try,
    Catch,
    Finally,
    If,
    Else,
    While,
    Do,
    For,
    Break,
    Continue,
    Delete,
    Typeof,
    Void,
    In,
    Instanceof,
    Switch,
    Case,
    Default,
    True,
    False,
    Null,
    This,
    Dot,
    Ellipsis,
    Comma,
    Semicolon,
    LeftParen,
    RightParen,
    LeftBrace,
    RightBrace,
    LeftBracket,
    RightBracket,
    Colon,
    Plus,
    PlusPlus,
    PlusEqual,
    Minus,
    MinusMinus,
    MinusEqual,
    Star,
    StarStar,
    StarStarEqual,
    StarEqual,
    Slash,
    SlashEqual,
    Percent,
    PercentEqual,
    Bang,
    Equal,
    EqualEqual,
    EqualEqualEqual,
    BangEqual,
    BangEqualEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    LeftShift,
    LeftShiftEqual,
    RightShift,
    RightShiftEqual,
    UnsignedRightShift,
    UnsignedRightShiftEqual,
    Ampersand,
    AmpersandEqual,
    AndAnd,
    AndAndEqual,
    Pipe,
    PipeEqual,
    OrOr,
    OrOrEqual,
    Caret,
    CaretEqual,
    Tilde,
    Question,
    QuestionQuestion,
    /// `?.` (not when a digit follows: `a?.5:1` is a conditional).
    QuestionDot,
    QuestionQuestionEqual,
    Arrow,
    Eof,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum TemplatePart {
    /// One template character chunk. `cooked` is the value an untagged template
    /// literal contributes, with escapes resolved; `raw` is the unprocessed
    /// source text of the same chunk, which is what a template object's `raw`
    /// property and therefore `String.raw` hand to a tag function.
    Quasi {
        // An invalid escape has no cooked value in a tagged template. The
        // parser rejects it if the template has no tag (ECMA-262 12.9.6).
        cooked: Option<JsString>,
        raw: JsString,
    },
    Expression(SourceText),
}

#[derive(Clone, Debug, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "token flags occupy padding and are read directly during parsing"
)]
pub(super) struct Token<'src> {
    pub kind: TokenKind<'src>,
    pub offset: usize,
    /// The byte offset just past the token's last character, which is what a
    /// function's source text ends at (`Function.prototype.toString`).
    pub end: usize,
    /// Whether a line terminator (or a comment containing one) precedes this
    /// token. Restricted productions such as `return` need this for correct
    /// automatic semicolon insertion.
    pub after_newline: bool,
    /// Whether the identifier spelling contained a Unicode escape. An escaped
    /// spelling never acts as a keyword (ECMA-262 12.7.2), so the parser
    /// refuses it where a keyword is required.
    pub escaped: bool,
    /// Whether the literal uses legacy syntax (Annex B.1.1, B.1.2): a number
    /// with a leading zero, a string with a legacy octal escape, or a template
    /// chunk with an escape that only a tagged template may use. Strict code
    /// refuses the first two, and an untagged template refuses the last.
    pub legacy_syntax: bool,
    /// Set only on a `(` whose matching `)` is followed by `=>`. A newline
    /// before the arrow is still a syntax error, checked by the parser.
    pub arrow_parameters: bool,
}

/// A large bundle would otherwise keep both a contiguous, overallocated
/// token array and its whole syntax tree alive through the end of parsing.
/// Logical indices stay stable when the parser releases a consumed block.
#[derive(Debug, Default)]
pub(super) struct Tokens<'src> {
    blocks: Vec<Vec<Token<'src>>>,
    len: usize,
    first_live: usize,
    pub(super) surrogates: Option<Arc<[(usize, u16)]>>,
}

impl<'src> std::ops::Index<usize> for Tokens<'src> {
    type Output = Token<'src>;

    fn index(&self, index: usize) -> &Self::Output {
        &self.blocks[index / Self::BLOCK_LEN][index % Self::BLOCK_LEN]
    }
}

impl<'src> Tokens<'src> {
    // 384 KiB on x64. Only allocate a full block after filling the first
    // one, so tiny inline scripts and template substitutions stay cheap.
    pub(super) const BLOCK_LEN: usize = 8192;

    fn push(&mut self, token: Token<'src>) {
        if self.len.is_multiple_of(Self::BLOCK_LEN) {
            let capacity = if self.len == 0 { 0 } else { Self::BLOCK_LEN };
            self.blocks.push(Vec::with_capacity(capacity));
        }
        self.blocks
            .last_mut()
            .expect("allocated a token block")
            .push(token);
        self.len += 1;
    }

    pub(super) fn get(&self, index: usize) -> Option<&Token<'src>> {
        self.blocks
            .get(index / Self::BLOCK_LEN)?
            .get(index % Self::BLOCK_LEN)
    }

    fn mark_arrow_parameters(&mut self, index: usize) {
        let opener = &mut self.blocks[index / Self::BLOCK_LEN][index % Self::BLOCK_LEN];
        debug_assert!(matches!(opener.kind, TokenKind::LeftParen));
        opener.arrow_parameters = true;
    }

    pub(super) fn last(&self) -> Option<&Token<'src>> {
        self.blocks.last()?.last()
    }

    #[cfg(test)]
    fn iter(&self) -> impl DoubleEndedIterator<Item = &Token<'src>> {
        self.blocks.iter().flatten()
    }

    pub(super) fn discard_before(&mut self, index: usize) {
        let first_needed = index / Self::BLOCK_LEN;
        while self.first_live < first_needed {
            self.blocks[self.first_live] = Vec::new();
            self.first_live += 1;
        }
    }
}

pub(super) fn tokenize<'src>(
    source: &'src str,
    limits: &RuntimeLimits,
) -> Result<Tokens<'src>, JsError> {
    tokenize_source(source, limits, false, true, None)
}

/// Tokenize module code. In a module `await` is always the operator
/// (ECMA-262 16.2.1), so a `/` after it opens a regex literal.
pub(super) fn tokenize_module<'src>(
    source: &'src str,
    limits: &RuntimeLimits,
) -> Result<Tokens<'src>, JsError> {
    tokenize_source(source, limits, true, true, None)
}

/// A template substitution is a fragment of the existing source, not an
/// independent Script or Module. Its first character is not at source start.
#[cfg(test)]
pub(super) fn tokenize_fragment<'src>(
    source: &'src str,
    limits: &RuntimeLimits,
    module_code: bool,
) -> Result<Tokens<'src>, JsError> {
    tokenize_source(source, limits, module_code, false, None)
}

pub(super) fn tokenize_source_text<'src>(
    source: &'src SourceText,
    limits: &RuntimeLimits,
    module_code: bool,
    initial_goal: bool,
) -> Result<Tokens<'src>, JsError> {
    tokenize_source(
        &source.text,
        limits,
        module_code,
        initial_goal,
        source.surrogates.as_ref(),
    )
}

fn tokenize_source<'src>(
    source: &'src str,
    limits: &RuntimeLimits,
    module_code: bool,
    initial_goal: bool,
    surrogates: Option<&'src Arc<[(usize, u16)]>>,
) -> Result<Tokens<'src>, JsError> {
    if source.len() > limits.max_source_bytes {
        return Err(JsError::new(
            JsErrorKind::ResourceLimit,
            format!(
                "script contains {} bytes, exceeding the {} byte limit",
                source.len(),
                limits.max_source_bytes
            ),
            None,
        ));
    }
    let mut tokens = Lexer {
        source,
        surrogates: surrogates.map_or(&[], |map| map.as_ref()),
        offset: 0,
        tokens: Tokens::default(),
        max_tokens: limits.max_tokens,
        brace_stack: Vec::new(),
        parens: Parentheses::default(),
        last_block_close: true,
        newline: false,
        escaped_name: false,
        legacy_syntax: false,
        module_code,
        initial_goal,
    }
    .run()?;
    tokens.surrogates = surrogates.cloned();
    Ok(tokens)
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent token state (newline, escape, legacy syntax, block close)"
)]
struct Lexer<'src> {
    source: &'src str,
    surrogates: &'src [(usize, u16)],
    offset: usize,
    tokens: Tokens<'src>,
    max_tokens: usize,
    /// Whether each open `{` likely starts a block (statement, function, or
    /// control-flow body) instead of an object literal. Decides whether the
    /// matching `}` may be followed by a regex literal.
    brace_stack: Vec<bool>,
    parens: Parentheses,
    /// Whether the most recently closed `{}` was a block.
    last_block_close: bool,
    /// Whether a line terminator was seen since the previous token.
    newline: bool,
    /// Whether the identifier being scanned contained a Unicode escape. Taken
    /// by the next `push`, which records it on the token.
    escaped_name: bool,
    /// Whether the literal being scanned uses legacy syntax (see
    /// [`Token::legacy_syntax`]). Taken by the next `push`, like `escaped_name`.
    legacy_syntax: bool,
    /// Whether the source is module code, where `await` is a reserved operator.
    module_code: bool,
    /// Only an actual Script/Module begins in `InputElementHashbangOrRegExp`.
    /// Template substitutions are part of their enclosing source text.
    initial_goal: bool,
}

/// Match parentheses in one pass. The last match matters only when the
/// preceding token is `)`, including when comments or whitespace intervene.
#[derive(Default)]
struct Parentheses {
    open: Vec<usize>,
    closed: Option<usize>,
}

/// ECMA-262 12.2 `WhiteSpace`: tab, vertical tab, form feed, space, no-break
/// space, the byte-order mark, and the Unicode `Zs` (space separator) category.
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\t' | '\u{b}' | '\u{c}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

/// ECMA-262 12.3 `LineTerminator`.
fn is_js_line_terminator(character: char) -> bool {
    matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

impl<'src> Lexer<'src> {
    #[allow(clippy::too_many_lines)]
    fn run(mut self) -> Result<Tokens<'src>, JsError> {
        // ECMA-262 HashbangComment is only recognized in the initial
        // Script/Module lexical goal, at the literal beginning of the source.
        // Keep the original offsets and let normal trivia scan the
        // LineTerminator, just as with a single-line comment.
        if self.initial_goal && self.source.starts_with("#!") {
            self.line_comment();
        }
        while let Some((kind, start)) = self.next_token()? {
            self.push(kind, start)?;
        }
        self.push(TokenKind::Eof, self.offset)?;
        Ok(self.tokens)
    }

    /// Scan the next token, skipping whitespace and comments first, and return
    /// its kind with its start offset. `None` once the source is exhausted.
    #[allow(clippy::too_many_lines)]
    fn next_token(&mut self) -> Result<Option<(TokenKind<'src>, usize)>, JsError> {
        while let Some(character) = self.peek() {
            // ECMA-262 WhiteSpace includes <ZWNBSP> (U+FEFF); source files
            // saved with a UTF-8 byte-order mark must still tokenize.
            if is_js_whitespace(character) || is_js_line_terminator(character) {
                if is_js_line_terminator(character) {
                    self.newline = true;
                }
                self.advance();
                continue;
            }
            let start = self.offset;
            let kind = match character {
                '.' if self.source[self.offset..].starts_with("...") => {
                    self.advance();
                    self.advance();
                    self.advance();
                    TokenKind::Ellipsis
                }
                '.' if self
                    .peek_second()
                    .is_some_and(|value| value.is_ascii_digit()) =>
                {
                    self.number()?
                }
                '.' => self.single(TokenKind::Dot),
                ',' => self.single(TokenKind::Comma),
                ';' => self.single(TokenKind::Semicolon),
                '(' => {
                    self.parens.open.push(self.tokens.len);
                    self.single(TokenKind::LeftParen)
                }
                ')' => {
                    self.parens.closed = self.parens.open.pop();
                    self.single(TokenKind::RightParen)
                }
                '{' => {
                    self.advance();
                    self.enter_brace();
                    TokenKind::LeftBrace
                }
                '}' => {
                    self.advance();
                    self.exit_brace();
                    TokenKind::RightBrace
                }
                '[' => self.single(TokenKind::LeftBracket),
                ']' => self.single(TokenKind::RightBracket),
                ':' => self.single(TokenKind::Colon),
                '?' if self.peek_second() == Some('?') => {
                    self.advance();
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        TokenKind::QuestionQuestionEqual
                    } else {
                        TokenKind::QuestionQuestion
                    }
                }
                '?' if self.peek_second() == Some('.')
                    && !self.peek_third().is_some_and(|next| next.is_ascii_digit()) =>
                {
                    self.advance();
                    self.advance();
                    TokenKind::QuestionDot
                }
                '?' => self.single(TokenKind::Question),
                '~' => self.single(TokenKind::Tilde),
                '+' if self.peek_second() == Some('+') => {
                    self.advance();
                    self.advance();
                    TokenKind::PlusPlus
                }
                '+' if self.peek_second() == Some('=') => {
                    self.advance();
                    self.advance();
                    TokenKind::PlusEqual
                }
                '+' => self.single(TokenKind::Plus),
                '-' if (self.newline || (self.initial_goal && self.tokens.len == 0))
                    && self.source[start..].starts_with("-->") =>
                {
                    self.html_comment(start, 3)?;
                    continue;
                }
                '-' if self.peek_second() == Some('-') => {
                    self.advance();
                    self.advance();
                    TokenKind::MinusMinus
                }
                '-' if self.peek_second() == Some('=') => {
                    self.advance();
                    self.advance();
                    TokenKind::MinusEqual
                }
                '-' => self.single(TokenKind::Minus),
                '*' if self.peek_second() == Some('*') && self.peek_third() == Some('=') => {
                    self.advance();
                    self.advance();
                    self.advance();
                    TokenKind::StarStarEqual
                }
                '*' if self.peek_second() == Some('*') => {
                    self.advance();
                    self.advance();
                    TokenKind::StarStar
                }
                '*' if self.peek_second() == Some('=') => {
                    self.advance();
                    self.advance();
                    TokenKind::StarEqual
                }
                '*' => self.single(TokenKind::Star),
                '/' if self.peek_second() == Some('=') && !self.regex_allowed() => {
                    self.advance();
                    self.advance();
                    TokenKind::SlashEqual
                }
                '%' if self.peek_second() == Some('=') => {
                    self.advance();
                    self.advance();
                    TokenKind::PercentEqual
                }
                '%' => self.single(TokenKind::Percent),
                '=' => self.equals(),
                '!' => self.bang(),
                '<' if self.source[start..].starts_with("<!--") => {
                    self.html_comment(start, 4)?;
                    continue;
                }
                '<' => self.less(),
                '>' => self.greater(),
                '&' if self.peek_second() == Some('&') => {
                    self.advance();
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        TokenKind::AndAndEqual
                    } else {
                        TokenKind::AndAnd
                    }
                }
                '&' if self.peek_second() == Some('=') => {
                    self.advance();
                    self.advance();
                    TokenKind::AmpersandEqual
                }
                '&' => self.single(TokenKind::Ampersand),
                '|' if self.peek_second() == Some('|') => {
                    self.advance();
                    self.advance();
                    if self.peek() == Some('=') {
                        self.advance();
                        TokenKind::OrOrEqual
                    } else {
                        TokenKind::OrOr
                    }
                }
                '|' if self.peek_second() == Some('=') => {
                    self.advance();
                    self.advance();
                    TokenKind::PipeEqual
                }
                '|' => self.single(TokenKind::Pipe),
                '^' if self.peek_second() == Some('=') => {
                    self.advance();
                    self.advance();
                    TokenKind::CaretEqual
                }
                '^' => self.single(TokenKind::Caret),
                '/' if self.peek_second() == Some('/') => {
                    self.line_comment();
                    continue;
                }
                '/' if self.peek_second() == Some('*') => {
                    self.block_comment(start)?;
                    continue;
                }
                '/' if self.regex_allowed() => self.regex_literal(start)?,
                '/' => self.single(TokenKind::Slash),
                '\'' | '"' => self.string(character)?,
                '`' => self.template()?,
                '0'..='9' => self.number()?,
                '\\' if self.peek_second() == Some('u') => self.identifier()?,
                '#' => self.private_name(start)?,
                value if is_identifier_start(value) => self.identifier()?,
                _ => {
                    return Err(JsError::syntax(
                        format!("unsupported character {character:?}"),
                        start,
                    ));
                }
            };
            return Ok(Some((kind, start)));
        }
        Ok(None)
    }

    fn single(&mut self, kind: TokenKind<'src>) -> TokenKind<'src> {
        self.advance();
        kind
    }

    /// Decide whether the `/` at the cursor opens a regex literal instead of a
    /// division operator, using the standard "previous token" heuristic.
    fn regex_allowed(&self) -> bool {
        match self.tokens.last().map(|token| &token.kind) {
            None => true,
            Some(TokenKind::RightBrace) => self.last_block_close,
            // A regexp may follow the closing parenthesis of a control
            // statement (`if (x) /re/.test(x)`).  Treating every `)` as an
            // expression value misclassifies the slash as division and leaves
            // the regexp escape (for example `\w`) as an unsupported token.
            Some(TokenKind::RightParen) if self.paren_closes_control_head() => true,
            Some(TokenKind::Identifier(name)) if self.module_code && name == "await" => true,
            Some(kind) => !matches!(
                kind,
                TokenKind::Identifier(_)
                    | TokenKind::PrivateName(_)
                    | TokenKind::String(_)
                    | TokenKind::Number(_)
                    | TokenKind::BigInt(_)
                    | TokenKind::RegexLiteral(_)
                    | TokenKind::Template(_)
                    | TokenKind::True
                    | TokenKind::False
                    | TokenKind::Null
                    | TokenKind::This
                    | TokenKind::RightParen
                    | TokenKind::RightBracket
                    | TokenKind::PlusPlus
                    | TokenKind::MinusMinus
            ),
        }
    }

    /// From a just-closed parenthesis, look back before its matching opener.
    fn before_paren(&self, distance: usize) -> Option<&TokenKind<'src>> {
        let index = self.parens.closed?.checked_sub(distance)?;
        Some(&self.tokens[index].kind)
    }

    fn paren_closes_control_head(&self) -> bool {
        matches!(
            self.before_paren(1),
            Some(
                TokenKind::If
                    | TokenKind::While
                    | TokenKind::For
                    | TokenKind::Switch
                    | TokenKind::Catch
            )
        )
    }

    /// Record one `{` and classify it as a block or object literal opener.
    fn enter_brace(&mut self) {
        let is_block = self.brace_opens_block();
        self.brace_stack.push(is_block);
    }

    /// Record one `}` and remember whether its `{` opened a block, which
    /// controls whether a following `/` starts a regex literal (e.g. the
    /// statement after `return}` in a function body) or division (e.g. the
    /// numerator after `{a:1}`).
    fn exit_brace(&mut self) {
        self.last_block_close = self.brace_stack.pop().unwrap_or(true);
    }

    /// Classify a `{` from the token immediately before it. Value positions
    /// (`return {a:1}`, `x = {…}`, `[{}]`) open object literals; statement
    /// keywords, separators, arrows, and the start of a script open blocks.
    fn brace_opens_block(&self) -> bool {
        let Some(last) = self.tokens.last() else {
            return true;
        };
        match last.kind {
            TokenKind::RightParen => self.paren_opens_block(),
            TokenKind::Identifier(_)
            | TokenKind::String(_)
            | TokenKind::Number(_)
            | TokenKind::BigInt(_)
            | TokenKind::RegexLiteral(_)
            | TokenKind::Template(_)
            | TokenKind::True
            | TokenKind::False
            | TokenKind::Null
            | TokenKind::This
            | TokenKind::Return
            | TokenKind::Typeof
            | TokenKind::New
            | TokenKind::In
            | TokenKind::Instanceof
            | TokenKind::Delete
            | TokenKind::Void
            | TokenKind::Throw
            | TokenKind::Dot
            | TokenKind::Comma
            | TokenKind::Question
            | TokenKind::Colon
            | TokenKind::Equal
            | TokenKind::Plus
            | TokenKind::PlusEqual
            | TokenKind::Minus
            | TokenKind::MinusEqual
            | TokenKind::Star
            | TokenKind::StarEqual
            | TokenKind::StarStar
            | TokenKind::StarStarEqual
            | TokenKind::Slash
            | TokenKind::SlashEqual
            | TokenKind::Percent
            | TokenKind::PercentEqual
            | TokenKind::Bang
            | TokenKind::Less
            | TokenKind::LessEqual
            | TokenKind::Greater
            | TokenKind::GreaterEqual
            | TokenKind::LeftShift
            | TokenKind::LeftShiftEqual
            | TokenKind::RightShift
            | TokenKind::RightShiftEqual
            | TokenKind::UnsignedRightShift
            | TokenKind::UnsignedRightShiftEqual
            | TokenKind::Ampersand
            | TokenKind::AmpersandEqual
            | TokenKind::AndAnd
            | TokenKind::AndAndEqual
            | TokenKind::Pipe
            | TokenKind::PipeEqual
            | TokenKind::OrOr
            | TokenKind::OrOrEqual
            | TokenKind::Caret
            | TokenKind::CaretEqual
            | TokenKind::Tilde
            | TokenKind::QuestionQuestion
            | TokenKind::QuestionQuestionEqual
            | TokenKind::RightBracket
            | TokenKind::RightBrace
            | TokenKind::LeftParen
            | TokenKind::LeftBracket
            | TokenKind::PlusPlus
            | TokenKind::MinusMinus => false,
            // Statement keywords, separators, arrows, and braces begin
            // block-shaped constructs.
            _ => true,
        }
    }

    /// Disambiguate `) {`: it closes a function or control-flow head when the
    /// token before the matching `(` is such a keyword, and starts an object
    /// literal otherwise (e.g. `(cond) ? {a:1} : {b:2}` or `(value) {}`).
    fn paren_opens_block(&self) -> bool {
        match self.before_paren(1) {
            Some(TokenKind::Function) => true,
            // Named functions and methods have a name between the keyword
            // or member separator and the opening parenthesis.
            Some(TokenKind::Identifier(_) | TokenKind::PrivateName(_)) => {
                let before_name = self.before_paren(2);
                matches!(
                    before_name,
                    Some(
                        TokenKind::Function
                            | TokenKind::Star
                            | TokenKind::LeftBrace
                            | TokenKind::RightBrace
                            | TokenKind::Comma
                            | TokenKind::Semicolon
                    )
                ) || matches!(
                    before_name,
                    Some(TokenKind::Identifier(name))
                        if matches!(name.as_ref(), "get" | "set" | "async" | "static")
                )
            }
            _ => self.paren_closes_control_head(),
        }
    }

    fn source_code_point(&self, offset: usize, character: char) -> u32 {
        if character == char::REPLACEMENT_CHARACTER
            && let Ok(index) = self
                .surrogates
                .binary_search_by_key(&offset, |(offset, _)| *offset)
        {
            return u32::from(self.surrogates[index].1);
        }
        u32::from(character)
    }

    /// Scan a regex literal body plus flags. `/` inside a character class
    /// never terminates the literal, per the ECMAScript lexical grammar.
    fn regex_literal(&mut self, start: usize) -> Result<TokenKind<'src>, JsError> {
        self.advance();
        let mut pattern = Vec::new();
        let mut in_class = false;
        loop {
            let Some(character) = self.peek() else {
                return Err(JsError::syntax("unterminated regex literal", start));
            };
            // ECMA-262 12.9.5: a RegularExpressionChar is any SourceCharacter but
            // a LineTerminator, and so is the character after a backslash.
            if is_js_line_terminator(character) {
                return Err(JsError::syntax("newline in regex literal", self.offset));
            }
            let point = self.source_code_point(self.offset, character);
            self.advance();
            match character {
                '\\' => {
                    let Some(escaped) = self.peek() else {
                        return Err(JsError::syntax("unterminated regex escape", self.offset));
                    };
                    if is_js_line_terminator(escaped) {
                        return Err(JsError::syntax("newline in regex literal", self.offset));
                    }
                    let point = self.source_code_point(self.offset, escaped);
                    self.advance();
                    push_code_point(&mut pattern, u32::from('\\'));
                    push_code_point(&mut pattern, point);
                }
                '[' => {
                    in_class = true;
                    push_code_point(&mut pattern, point);
                }
                ']' => {
                    in_class = false;
                    push_code_point(&mut pattern, point);
                }
                '/' if !in_class => break,
                _ => push_code_point(&mut pattern, point),
            }
        }
        let mut flags = String::new();
        while let Some(character) = self.peek()
            && character.is_ascii_alphabetic()
        {
            self.advance();
            if flags.contains(character) {
                return Err(JsError::syntax(
                    format!("duplicate regex flag {character:?}"),
                    start,
                ));
            }
            flags.push(character);
        }
        if self.peek().is_some_and(is_identifier_start) {
            return Err(JsError::syntax("invalid regex flag", start));
        }
        Ok(TokenKind::RegexLiteral(Box::new((
            JsString::from_unit_vec(pattern),
            flags,
        ))))
    }

    fn equals(&mut self) -> TokenKind<'src> {
        self.advance();
        if self.peek() == Some('>') {
            self.advance();
            if matches!(
                self.tokens.last().map(|token| &token.kind),
                Some(TokenKind::RightParen)
            ) && let Some(index) = self.parens.closed
            {
                self.tokens.mark_arrow_parameters(index);
            }
            return TokenKind::Arrow;
        }
        if self.peek() != Some('=') {
            return TokenKind::Equal;
        }
        self.advance();
        if self.peek() == Some('=') {
            self.advance();
            TokenKind::EqualEqualEqual
        } else {
            TokenKind::EqualEqual
        }
    }

    fn bang(&mut self) -> TokenKind<'src> {
        self.advance();
        if self.peek() != Some('=') {
            return TokenKind::Bang;
        }
        self.advance();
        if self.peek() == Some('=') {
            self.advance();
            TokenKind::BangEqualEqual
        } else {
            TokenKind::BangEqual
        }
    }

    fn less(&mut self) -> TokenKind<'src> {
        self.advance();
        if self.peek() == Some('<') {
            self.advance();
            if self.peek() == Some('=') {
                self.advance();
                return TokenKind::LeftShiftEqual;
            }
            return TokenKind::LeftShift;
        }
        if self.peek() == Some('=') {
            self.advance();
            TokenKind::LessEqual
        } else {
            TokenKind::Less
        }
    }

    fn greater(&mut self) -> TokenKind<'src> {
        self.advance();
        if self.peek() == Some('>') {
            self.advance();
            if self.peek() == Some('>') {
                self.advance();
                if self.peek() == Some('=') {
                    self.advance();
                    return TokenKind::UnsignedRightShiftEqual;
                }
                return TokenKind::UnsignedRightShift;
            }
            if self.peek() == Some('=') {
                self.advance();
                return TokenKind::RightShiftEqual;
            }
            return TokenKind::RightShift;
        }
        if self.peek() == Some('=') {
            self.advance();
            TokenKind::GreaterEqual
        } else {
            TokenKind::Greater
        }
    }

    /// Scan `#` followed by an identifier: a private name. The `#` itself is
    /// not part of the name; the class evaluator scopes names per class body.
    fn private_name(&mut self, start: usize) -> Result<TokenKind<'src>, JsError> {
        self.advance();
        let first = self.identifier_character(start)?;
        if !is_identifier_start(first) {
            return Err(JsError::syntax("expected a private name after '#'", start));
        }
        let mut name = String::from(first);
        while let Some(character) = self.peek() {
            let character = if character == '\\' && self.peek_second() == Some('u') {
                self.identifier_escape(start)?
            } else if is_identifier_continue(character) {
                self.advance();
                character
            } else {
                break;
            };
            if !is_identifier_continue(character) {
                return Err(JsError::syntax("invalid private name character", start));
            }
            name.push(character);
        }
        Ok(TokenKind::PrivateName(name.into_boxed_str()))
    }

    fn identifier(&mut self) -> Result<TokenKind<'src>, JsError> {
        let start = self.offset;
        // next_token has checked the first character. Scan unescaped names
        // in place, including non-ASCII names, and avoid constructing a
        // String even for keywords. Escaped names are uncommon.
        let mut end = start;
        while let Some(&byte) = self.source.as_bytes().get(end) {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') {
                end += 1;
            } else if !byte.is_ascii() {
                let c = self.source[end..].chars().next().expect("non-empty suffix");
                if !is_identifier_continue(c) {
                    break;
                }
                end += c.len_utf8();
            } else {
                break;
            }
        }
        self.offset = end;
        let identifier = &self.source[start..end];
        if self.source[end..].starts_with("\\u") {
            let mut decoded = identifier.to_owned();
            while let Some(character) = self.peek() {
                let character = if character == '\\' && self.peek_second() == Some('u') {
                    self.identifier_escape(start)?
                } else if is_identifier_continue(character) {
                    self.advance();
                    character
                } else {
                    break;
                };
                if decoded.is_empty() && !is_identifier_start(character) {
                    return Err(JsError::syntax("invalid identifier start", start));
                }
                if !is_identifier_continue(character) {
                    return Err(JsError::syntax("invalid identifier character", start));
                }
                decoded.push(character);
            }
            // An escaped spelling is never a keyword (ECMA-262 12.7.2).
            return Ok(if ESCAPE_RESTRICTED_WORDS.contains(&decoded.as_str()) {
                TokenKind::EscapedReserved(decoded.into_boxed_str())
            } else {
                TokenKind::Identifier(Cow::Owned(decoded))
            });
        }
        Ok(match identifier {
            "let" => TokenKind::Let,
            "const" => TokenKind::Const,
            "var" => TokenKind::Var,
            "function" => TokenKind::Function,
            "return" => TokenKind::Return,
            "new" => TokenKind::New,
            "throw" => TokenKind::Throw,
            "try" => TokenKind::Try,
            "catch" => TokenKind::Catch,
            "finally" => TokenKind::Finally,
            "if" => TokenKind::If,
            "else" => TokenKind::Else,
            "while" => TokenKind::While,
            "do" => TokenKind::Do,
            "for" => TokenKind::For,
            "break" => TokenKind::Break,
            "continue" => TokenKind::Continue,
            "delete" => TokenKind::Delete,
            "typeof" => TokenKind::Typeof,
            "void" => TokenKind::Void,
            "in" => TokenKind::In,
            "instanceof" => TokenKind::Instanceof,
            "switch" => TokenKind::Switch,
            "case" => TokenKind::Case,
            "default" => TokenKind::Default,
            "true" => TokenKind::True,
            "false" => TokenKind::False,
            "null" => TokenKind::Null,
            "this" => TokenKind::This,
            _ => TokenKind::Identifier(Cow::Borrowed(identifier)),
        })
    }

    fn identifier_character(&mut self, start: usize) -> Result<char, JsError> {
        if self.peek() == Some('\\') {
            self.identifier_escape(start)
        } else {
            let character = self
                .peek()
                .expect("identifier scanning starts at a source character");
            self.advance();
            Ok(character)
        }
    }

    fn identifier_escape(&mut self, start: usize) -> Result<char, JsError> {
        self.escaped_name = true;
        self.advance();
        if self.peek() != Some('u') {
            return Err(JsError::syntax(
                "invalid Unicode escape in identifier",
                start,
            ));
        }
        self.advance();

        let digits_start = self.offset;
        let value = if self.peek() == Some('{') {
            self.advance();
            let digits_start = self.offset;
            while self.peek().is_some_and(|value| value.is_ascii_hexdigit()) {
                self.advance();
            }
            if self.offset == digits_start || self.offset - digits_start > 6 {
                return Err(JsError::syntax(
                    "invalid Unicode escape in identifier",
                    start,
                ));
            }
            let value = u32::from_str_radix(&self.source[digits_start..self.offset], 16)
                .map_err(|_| JsError::syntax("invalid Unicode escape in identifier", start))?;
            if self.peek() != Some('}') {
                return Err(JsError::syntax(
                    "invalid Unicode escape in identifier",
                    start,
                ));
            }
            self.advance();
            value
        } else {
            for _ in 0..4 {
                if !self.peek().is_some_and(|value| value.is_ascii_hexdigit()) {
                    return Err(JsError::syntax(
                        "invalid Unicode escape in identifier",
                        start,
                    ));
                }
                self.advance();
            }
            u32::from_str_radix(&self.source[digits_start..self.offset], 16)
                .map_err(|_| JsError::syntax("invalid Unicode escape in identifier", start))?
        };
        char::from_u32(value)
            .ok_or_else(|| JsError::syntax("invalid Unicode escape in identifier", start))
    }

    #[allow(
        clippy::cast_precision_loss,
        reason = "ECMAScript numeric literals are rounded to binary64 Number values"
    )]
    fn number(&mut self) -> Result<TokenKind<'src>, JsError> {
        let start = self.offset;
        if self.peek() == Some('0') {
            let radix = match self.peek_second() {
                Some('x' | 'X') => Some(16),
                Some('o' | 'O') => Some(8),
                Some('b' | 'B') => Some(2),
                _ => None,
            };
            if let Some(radix) = radix {
                self.advance();
                self.advance();
                let digits_start = self.offset;
                let digits = self.digit_run(|value| value.is_digit(radix));
                if digits == 0 {
                    return Err(JsError::syntax("invalid numeric literal", start));
                }
                let text = number_digits(&self.source[digits_start..self.offset]);
                if self.peek() == Some('n') {
                    self.advance();
                    if self.peek().is_some_and(is_identifier_continue) {
                        return Err(JsError::syntax("invalid numeric literal", start));
                    }
                    return bigint_literal(&text, radix, start)
                        .map(Box::new)
                        .map(TokenKind::BigInt);
                }
                if self.peek().is_some_and(is_identifier_continue) {
                    return Err(JsError::syntax("invalid numeric literal", start));
                }
                return Ok(TokenKind::Number(radix_digits_to_number(&text, radix)));
            }
        }
        // A leading zero before a digit makes a LegacyOctalIntegerLiteral or a
        // NonOctalDecimalIntegerLiteral (Annex B.1.1), which strict code refuses.
        // Neither admits a NumericLiteralSeparator (ECMA-262 12.8.6).
        let legacy = self.peek() == Some('0')
            && self
                .peek_second()
                .is_some_and(|value| value.is_ascii_digit());
        self.legacy_syntax = legacy;
        // A separator cannot follow a leading zero (`0_1` is not a literal).
        if self.peek() == Some('0') && self.peek_second() == Some('_') {
            return Err(JsError::syntax("invalid numeric literal", start));
        }
        let integer_digits = self.digit_run(|value| value.is_ascii_digit());
        if legacy && self.source[start..self.offset].contains('_') {
            return Err(JsError::syntax("invalid numeric literal", start));
        }
        if self.peek() == Some('n') {
            // A BigInt literal is a plain integer: a fraction or an exponent
            // makes `n` invalid. A leading zero before more digits is the legacy
            // octal form, which takes no suffix (`01n`, `08n`).
            let legacy_octal = self.source[start..].starts_with('0') && integer_digits > 1;
            let text = number_digits(&self.source[start..self.offset]);
            self.advance();
            if legacy_octal || self.peek().is_some_and(is_identifier_continue) {
                return Err(JsError::syntax("invalid numeric literal", start));
            }
            return bigint_literal(&text, 10, start)
                .map(Box::new)
                .map(TokenKind::BigInt);
        }
        if self.peek() == Some('.') {
            self.advance();
            self.digit_run(|value| value.is_ascii_digit());
        }
        if self.peek().is_some_and(|value| matches!(value, 'e' | 'E')) {
            self.advance();
            if self.peek().is_some_and(|value| matches!(value, '+' | '-')) {
                self.advance();
            }
            if self.digit_run(|value| value.is_ascii_digit()) == 0 {
                return Err(JsError::syntax("invalid numeric literal", start));
            }
        }
        if self.peek().is_some_and(is_identifier_start) {
            return Err(JsError::syntax("invalid numeric literal", start));
        }
        // NumericLiteralSeparator (ECMA-262 12.8.6): the underscores are not part
        // of the value.
        let text = number_digits(&self.source[start..self.offset]);
        text.parse::<f64>()
            .map(TokenKind::Number)
            .map_err(|_| JsError::syntax("invalid numeric literal", start))
    }

    /// Consumes one run of digits, with `_` separators allowed only between two
    /// digits (ECMA-262 12.8.6). Returns how many digits were consumed.
    fn digit_run(&mut self, is_digit: impl Fn(char) -> bool) -> usize {
        let mut count = 0;
        loop {
            match self.peek() {
                Some(value) if is_digit(value) => {
                    self.advance();
                    count += 1;
                }
                Some('_') if count > 0 && self.peek_second().is_some_and(&is_digit) => {
                    self.advance();
                }
                _ => return count,
            }
        }
    }

    fn string(&mut self, quote: char) -> Result<TokenKind<'src>, JsError> {
        let start = self.offset;
        self.advance();
        // The value is a code-unit sequence (ECMA-262 6.1.4), so escapes push
        // units directly: `\uD83D` is one unit and a lone surrogate survives.
        let mut value: Vec<u16> = Vec::new();
        while let Some(character) = self.peek() {
            let point = self.source_code_point(self.offset, character);
            self.advance();
            if character == quote {
                return Ok(TokenKind::String(JsString::from_unit_vec(value)));
            }
            if character == '\\' {
                let escaped = self
                    .peek()
                    .ok_or_else(|| JsError::syntax("unterminated string escape", self.offset))?;
                let escape_point = self.source_code_point(self.offset, escaped);
                self.advance();
                let escaped = match escaped {
                    '\n' | '\u{2028}' | '\u{2029}' => continue,
                    '\r' => {
                        if self.peek() == Some('\n') {
                            self.advance();
                        }
                        continue;
                    }
                    '0' if !self.peek().is_some_and(|value| value.is_ascii_digit()) => 0,
                    'n' => u32::from('\n'),
                    'r' => u32::from('\r'),
                    't' => u32::from('\t'),
                    'b' => 0x08,
                    'f' => 0x0c,
                    'v' => 0x0b,
                    '\\' => u32::from('\\'),
                    '\'' => u32::from('\''),
                    '"' => u32::from('"'),
                    'x' => self.hex_escape(2)?,
                    'u' => self.unicode_escape()?,
                    // A LegacyOctalEscapeSequence (Annex B.1.2), which strict code
                    // refuses. `\8` and `\9` are NonOctalDecimalEscapeSequences and
                    // stand for their own character.
                    digit @ '0'..='7' => {
                        self.legacy_syntax = true;
                        self.legacy_octal_escape(digit)
                    }
                    digit @ ('8' | '9') => {
                        self.legacy_syntax = true;
                        u32::from(digit)
                    }
                    _ => escape_point,
                };
                push_code_point(&mut value, escaped);
            } else if matches!(character, '\n' | '\r') {
                return Err(JsError::syntax("newline in string literal", self.offset));
            } else {
                push_code_point(&mut value, point);
            }
        }
        Err(JsError::syntax("unterminated string literal", start))
    }

    /// The value of a `LegacyOctalEscapeSequence` (ECMA-262 B.1.2) whose first digit
    /// `first` is consumed: up to two more octal digits, or one when `first` is 4
    /// to 7, because `FourToSeven OctalDigit` is the longest form for those.
    fn legacy_octal_escape(&mut self, first: char) -> u32 {
        let mut value = first.to_digit(8).unwrap_or(0);
        let more = if first <= '3' { 2 } else { 1 };
        for _ in 0..more {
            let Some(digit) = self.peek().and_then(|character| character.to_digit(8)) else {
                break;
            };
            value = value * 8 + digit;
            self.advance();
        }
        value
    }

    /// A `\xHH` escape: a code point below 0x100, always a scalar.
    fn hex_escape(&mut self, digits: usize) -> Result<u32, JsError> {
        let start = self.offset;
        for _ in 0..digits {
            if !self.peek().is_some_and(|value| value.is_ascii_hexdigit()) {
                return Err(JsError::syntax("invalid hexadecimal escape", start));
            }
            self.advance();
        }
        u32::from_str_radix(&self.source[start..self.offset], 16)
            .map_err(|_| JsError::syntax("invalid hexadecimal escape", start))
    }

    /// A `\uXXXX` or `\u{...}` escape as a code point. A surrogate value is
    /// returned as itself: each escape contributes its own code unit, so
    /// `😀` is the same two units as the astral scalar, and `\uD83D`
    /// alone stays a lone unit (ECMA-262 6.1.4, 12.9.4.1).
    fn unicode_escape(&mut self) -> Result<u32, JsError> {
        if self.peek() == Some('{') {
            let start = self.offset;
            self.advance();
            let digits_start = self.offset;
            while self.peek().is_some_and(|value| value.is_ascii_hexdigit()) {
                self.advance();
            }
            if self.offset == digits_start || self.peek() != Some('}') {
                return Err(JsError::syntax("invalid Unicode escape", start));
            }
            let value = u32::from_str_radix(&self.source[digits_start..self.offset], 16)
                .map_err(|_| JsError::syntax("invalid Unicode escape", start))?;
            self.advance();
            if value > 0x10_ffff {
                return Err(JsError::syntax("invalid Unicode escape", start));
            }
            return Ok(value);
        }
        self.hex_escape_value(4)
    }

    fn hex_escape_value(&mut self, digits: usize) -> Result<u32, JsError> {
        let start = self.offset;
        for _ in 0..digits {
            if !self.peek().is_some_and(|value| value.is_ascii_hexdigit()) {
                return Err(JsError::syntax("invalid hexadecimal escape", start));
            }
            self.advance();
        }
        u32::from_str_radix(&self.source[start..self.offset], 16)
            .map_err(|_| JsError::syntax("invalid hexadecimal escape", start))
    }

    fn template(&mut self) -> Result<TokenKind<'src>, JsError> {
        let start = self.offset;
        self.advance();
        let mut parts = Vec::new();
        let mut text: Vec<u16> = Vec::new();
        let mut valid = true;
        // Byte offset where the current chunk's source text begins, so its raw
        // value can be sliced out verbatim once the chunk's end is reached.
        let mut quasi_start = self.offset;
        loop {
            let Some(character) = self.peek() else {
                return Err(JsError::syntax("unterminated template literal", start));
            };
            let point = self.source_code_point(self.offset, character);
            self.advance();
            match character {
                '`' => {
                    parts.push(TemplatePart::Quasi {
                        cooked: valid.then(|| JsString::from_unit_vec(text)),
                        raw: self.template_raw_value(quasi_start, self.offset - 1),
                    });
                    return Ok(TokenKind::Template(parts.into_boxed_slice()));
                }
                '$' if self.peek() == Some('{') => {
                    // The quasi's raw value ends *before* the `${`, which is
                    // why the slice is taken while the offset still points just
                    // past the `$`.
                    let raw = self.template_raw_value(quasi_start, self.offset - 1);
                    self.advance();
                    parts.push(TemplatePart::Quasi {
                        cooked: valid.then(|| JsString::from_unit_vec(std::mem::take(&mut text))),
                        raw,
                    });
                    text.clear();
                    valid = true;
                    parts.push(TemplatePart::Expression(
                        self.template_interpolation(start)?,
                    ));
                    quasi_start = self.offset;
                }
                '\\' => {
                    let escaped = self.peek().ok_or_else(|| {
                        JsError::syntax("unterminated template escape", self.offset)
                    })?;
                    let escape_point = self.source_code_point(self.offset, escaped);
                    self.advance();
                    let escaped = match escaped {
                        '\n' | '\u{2028}' | '\u{2029}' => continue,
                        '\r' => {
                            if self.peek() == Some('\n') {
                                self.advance();
                            }
                            continue;
                        }
                        '0' if !self.peek().is_some_and(|value| value.is_ascii_digit()) => 0,
                        'n' => u32::from('\n'),
                        'r' => u32::from('\r'),
                        't' => u32::from('\t'),
                        'b' => 0x08,
                        'f' => 0x0c,
                        'v' => 0x0b,
                        'x' => {
                            if let Ok(value) = self.hex_escape(2) {
                                value
                            } else {
                                valid = false;
                                continue;
                            }
                        }
                        'u' => {
                            if let Ok(value) = self.unicode_escape() {
                                value
                            } else {
                                valid = false;
                                continue;
                            }
                        }
                        // NotEscapeSequence is valid raw text with an
                        // undefined cooked value only when tagged; ordinary
                        // untagged parsing rejects it regardless of strictness.
                        '0'..='9' => {
                            valid = false;
                            continue;
                        }
                        _ => escape_point,
                    };
                    push_code_point(&mut text, escaped);
                }
                '\r' => {
                    if self.peek() == Some('\n') {
                        self.advance();
                    }
                    push_code_point(&mut text, u32::from('\n'));
                }
                _ => push_code_point(&mut text, point),
            }
        }
    }

    /// ECMA-262 12.9.6 `TRV`: the raw value of a template character sequence,
    /// with `CR` and `CR LF` folded to `LF` so the raw text agrees with the
    /// cooked one. Slicing the source rather than re-accumulating characters is
    /// what keeps `\\n` distinguishable from a line continuation in `raw`.
    fn template_raw_value(&self, from: usize, to: usize) -> JsString {
        if self.surrogates.is_empty() {
            return JsString::from(
                self.source[from..to]
                    .replace("\r\n", "\n")
                    .replace('\r', "\n"),
            );
        }
        let original = source_units(self.source, self.surrogates, from, to);
        let mut units = Vec::with_capacity(original.len());
        let mut input = original.units().iter().copied().peekable();
        while let Some(unit) = input.next() {
            if unit == 0x0d {
                if input.peek() == Some(&0x0a) {
                    input.next();
                }
                units.push(0x0a);
            } else {
                units.push(unit);
            }
        }
        JsString::from_unit_vec(units)
    }

    /// Find the `}` that closes a `${` substitution by scanning the expression
    /// with the ordinary token rules. A character scan cannot tell a regex
    /// literal such as `/'/g` from a string, so it would lose the brace. The
    /// expression's tokens are discarded here: the parser reads the returned
    /// text again. The enclosing token state is restored afterwards.
    fn template_interpolation(&mut self, template_start: usize) -> Result<SourceText, JsError> {
        let expression_start = self.offset;
        let outer_tokens = std::mem::take(&mut self.tokens);
        let outer_braces = std::mem::take(&mut self.brace_stack);
        let outer_parens = std::mem::take(&mut self.parens);
        let outer_last_block_close = self.last_block_close;
        let outer_newline = std::mem::take(&mut self.newline);
        let outer_escaped = std::mem::take(&mut self.escaped_name);
        let outer_legacy = std::mem::take(&mut self.legacy_syntax);
        let outer_initial_goal = std::mem::take(&mut self.initial_goal);
        let mut depth = 0_u32;
        let result = loop {
            match self.next_token() {
                Ok(Some((kind, start))) => {
                    let left_brace = matches!(kind, TokenKind::LeftBrace);
                    let right_brace = matches!(kind, TokenKind::RightBrace);
                    // Every expression token is pushed so the next `regex vs
                    // division` decision sees the real predecessor: in
                    // `${width/2}` the slash is division, and treating it as a
                    // regexp desynchronises the rest of the template. The list
                    // is discarded with the saved outer state below.
                    if let Err(error) = self.push(kind, start) {
                        break Err(error);
                    }
                    if left_brace {
                        depth = depth.saturating_add(1);
                    } else if right_brace {
                        if depth == 0 {
                            break Ok(SourceText::slice(
                                self.source,
                                self.surrogates,
                                expression_start,
                                start,
                            ));
                        }
                        depth = depth.saturating_sub(1);
                    }
                }
                Ok(None) => {
                    break Err(JsError::syntax(
                        "unterminated template interpolation",
                        template_start,
                    ));
                }
                Err(error) => break Err(error),
            }
        };
        self.tokens = outer_tokens;
        self.brace_stack = outer_braces;
        self.parens = outer_parens;
        self.last_block_close = outer_last_block_close;
        self.newline = outer_newline;
        self.escaped_name = outer_escaped;
        self.legacy_syntax = outer_legacy;
        self.initial_goal = outer_initial_goal;
        result
    }

    /// A single-line comment ends before any `LineTerminator`, which includes a
    /// carriage return and the Unicode line and paragraph separators (ECMA-262 12.4).
    fn line_comment(&mut self) {
        self.advance();
        self.advance();
        self.line_comment_tail();
    }

    /// Annex B.1.3: an HTML open comment is allowed anywhere in a Script;
    /// a close comment is only allowed before any token on a source line
    /// (including after a multi-line comment that contains a terminator).
    /// These are never comments in Module source.
    fn html_comment(&mut self, start: usize, prefix_length: usize) -> Result<(), JsError> {
        if self.module_code {
            return Err(JsError::syntax(
                "HTML-like comment is not allowed in module source",
                start,
            ));
        }
        // The matched prefixes consist exclusively of ASCII bytes.
        self.offset += prefix_length;
        self.line_comment_tail();
        Ok(())
    }

    fn line_comment_tail(&mut self) {
        while self
            .peek()
            .is_some_and(|value| !is_js_line_terminator(value))
        {
            self.advance();
        }
    }

    fn block_comment(&mut self, start: usize) -> Result<(), JsError> {
        self.advance();
        self.advance();
        while let Some(character) = self.peek() {
            if character == '*' && self.peek_second() == Some('/') {
                self.advance();
                self.advance();
                return Ok(());
            }
            // A comment that contains a line terminator counts as one (ECMA-262 12.4).
            if is_js_line_terminator(character) {
                self.newline = true;
            }
            self.advance();
        }
        Err(JsError::syntax("unterminated block comment", start))
    }

    fn push(&mut self, kind: TokenKind<'src>, offset: usize) -> Result<(), JsError> {
        if self.tokens.len >= self.max_tokens {
            return Err(JsError::new(
                JsErrorKind::ResourceLimit,
                format!("script exceeds the {} token limit", self.max_tokens),
                Some(offset),
            ));
        }
        self.tokens.push(Token {
            kind,
            offset,
            end: self.offset,
            after_newline: std::mem::take(&mut self.newline),
            escaped: std::mem::take(&mut self.escaped_name),
            legacy_syntax: std::mem::take(&mut self.legacy_syntax),
            arrow_parameters: false,
        });
        Ok(())
    }

    fn peek(&self) -> Option<char> {
        self.source[self.offset..].chars().next()
    }

    fn peek_second(&self) -> Option<char> {
        let mut characters = self.source[self.offset..].chars();
        characters.next()?;
        characters.next()
    }

    fn peek_third(&self) -> Option<char> {
        self.source[self.offset..].chars().nth(2)
    }

    fn advance(&mut self) {
        if let Some(character) = self.peek() {
            self.offset += character.len_utf8();
        }
    }
}

/// ECMAScript accepts arbitrarily long binary, octal and hexadecimal integer
/// literals. Keep the most significant 53 bits and use the remaining bits to
/// round to the nearest binary64 value (ties to even).
#[allow(
    clippy::cast_precision_loss,
    reason = "top contains at most 53 significant bits, exactly representable as binary64"
)]
fn radix_digits_to_number(digits: &str, radix: u32) -> f64 {
    let bits_per_digit = radix.trailing_zeros() as usize;
    let Some(first_nonzero) = digits.find(|digit: char| digit != '0') else {
        return 0.0;
    };
    let significant = &digits[first_nonzero..];
    let first = significant
        .chars()
        .next()
        .and_then(|digit| digit.to_digit(radix))
        .expect("lexer already validated radix digits");
    let first_bits = (u32::BITS - first.leading_zeros()) as usize;
    let bit_len = first_bits + (significant.len() - 1) * bits_per_digit;
    if bit_len > 1024 {
        return f64::INFINITY;
    }

    let mut top = 0_u64;
    let mut guard = false;
    let mut sticky = false;
    let mut bit_index = 0;
    for (index, digit) in significant.chars().enumerate() {
        let value = digit
            .to_digit(radix)
            .expect("lexer already validated radix digits");
        let width = if index == 0 {
            first_bits
        } else {
            bits_per_digit
        };
        for shift in (0..width).rev() {
            let bit = (value >> shift) & 1 != 0;
            match bit_index.cmp(&53) {
                std::cmp::Ordering::Less => top = (top << 1) | u64::from(bit),
                std::cmp::Ordering::Equal => guard = bit,
                std::cmp::Ordering::Greater => sticky |= bit,
            }
            bit_index += 1;
        }
    }

    if bit_len <= 53 {
        return top as f64;
    }
    if guard && (sticky || top & 1 != 0) {
        top += 1;
    }
    let exponent = i32::try_from(bit_len - 53).expect("bounded by binary64 exponent range");
    (top as f64) * 2_f64.powi(exponent)
}

/// The value of a `BigInt` literal's digits, with separators already removed.
/// A run too long to represent is a `SyntaxError` here rather than a long wait.
fn bigint_literal(digits: &str, radix: u32, start: usize) -> Result<JsBigInt, JsError> {
    if !digit_count_fits(digits.len()) {
        return Err(JsError::syntax(
            "BigInt literal exceeds the supported size",
            start,
        ));
    }
    JsBigInt::parse_digits(digits, radix)
        .ok_or_else(|| JsError::syntax("invalid numeric literal", start))
}

/// Most literals have no separators and parse directly from the source.
fn number_digits(text: &str) -> Cow<'_, str> {
    if text.contains('_') {
        Cow::Owned(text.replace('_', ""))
    } else {
        Cow::Borrowed(text)
    }
}

pub(crate) fn is_identifier_start(character: char) -> bool {
    // ECMA-262 IdentifierStart is ID_Start, not normalization-stable
    // XID_Start. Keep the common ASCII path free of property-table lookups.
    if character.is_ascii() {
        return character.is_ascii_alphabetic() || matches!(character, '_' | '$');
    }
    icu_properties::CodePointSetData::new::<icu_properties::props::IdStart>().contains(character)
}

pub(crate) fn is_identifier_continue(character: char) -> bool {
    if character.is_ascii() {
        return character.is_ascii_alphanumeric() || matches!(character, '_' | '$');
    }
    matches!(character, '\u{200c}' | '\u{200d}')
        || icu_properties::CodePointSetData::new::<icu_properties::props::IdContinue>()
            .contains(character)
}

#[cfg(test)]
mod tests {
    use super::{TemplatePart, TokenKind, tokenize};
    use crate::RuntimeLimits;

    #[test]
    fn only_the_matching_parenthesis_of_an_arrow_is_marked() {
        let source = "((x = (y) => y, z = `${(foo(1))}`) /* gap */ => x(z))(a); (b); c => c";
        let tokens = tokenize(source, &RuntimeLimits::default()).unwrap();
        let starts = tokens
            .iter()
            .filter(|token| token.arrow_parameters)
            .map(|token| {
                assert!(matches!(token.kind, TokenKind::LeftParen));
                token.offset
            })
            .collect::<Vec<_>>();
        assert_eq!(starts, [1, source.find("(y)").unwrap()]);

        let body = "call();".repeat(super::Tokens::BLOCK_LEN / 2);
        let text = format!("(x = function() {{ {body} }}) => x");
        let tokens = tokenize(&text, &RuntimeLimits::default()).unwrap();
        assert!(tokens[0].arrow_parameters);
    }

    #[test]
    fn releasing_token_blocks_preserves_absolute_indices_and_limits() {
        let block = super::Tokens::BLOCK_LEN;
        let text = ";".repeat(2 * block + 1);
        let mut tokens = tokenize(&text, &RuntimeLimits::default()).unwrap();
        assert_eq!(tokens.len, text.len() + 1);
        assert_eq!(tokens.blocks.len(), 3);
        tokens.discard_before(block - 1);
        assert!(tokens.get(0).is_some());
        tokens.discard_before(block);
        assert_eq!(tokens.blocks[0].capacity(), 0);
        assert!(tokens.get(block - 1).is_none());
        assert_eq!(tokens.get(block).unwrap().offset, block);
        tokens.discard_before(2 * block);
        assert_eq!(tokens.blocks[1].capacity(), 0);
        assert_eq!(tokens.get(2 * block).unwrap().offset, 2 * block);
        assert!(matches!(tokens.last().unwrap().kind, TokenKind::Eof));
        let limits = RuntimeLimits {
            max_tokens: block,
            ..RuntimeLimits::default()
        };
        let error = tokenize(&text, &limits).unwrap_err();
        assert_eq!(error.kind(), crate::JsErrorKind::ResourceLimit);
        assert_eq!(error.offset(), Some(block));
    }

    #[test]
    fn ordinary_identifiers_borrow_the_source_and_only_escapes_need_owned_names() {
        use std::borrow::Cow;

        let text = r"$_value0 中文α1 name\u0061 \u0061\u{62}v";
        let tokens = tokenize(text, &RuntimeLimits::default()).unwrap();
        assert!(matches!(
            &tokens[0].kind,
            TokenKind::Identifier(Cow::Borrowed("$_value0"))
        ));
        assert!(matches!(
            &tokens[1].kind,
            TokenKind::Identifier(Cow::Borrowed("中文α1"))
        ));
        assert!(
            matches!(&tokens[2].kind, TokenKind::Identifier(Cow::Owned(name)) if name == "namea")
        );
        assert!(
            matches!(&tokens[3].kind, TokenKind::Identifier(Cow::Owned(name)) if name == "abv")
        );
        assert!(!tokens[1].escaped);
        assert!(tokens[2].escaped);
        assert!(tokens[3].escaped);
        for spelling in [r"\u0030bad", r"prefix\u0020", r"\u{110000}"] {
            assert!(
                tokenize(spelling, &RuntimeLimits::default()).is_err(),
                "{spelling}"
            );
        }
    }

    #[test]
    fn numeric_separators_do_not_change_radix_or_exponent_values() {
        let source = "10.25e1 1_0.2_5e1 0xF_F 0xFF 0b10_01n 9n 5_00n 500n";
        let tokens = tokenize(source, &RuntimeLimits::default()).unwrap();
        for index in (0..8).step_by(2) {
            assert_eq!(tokens[index].kind, tokens[index + 1].kind);
        }
    }

    #[test]
    fn accepts_large_radix_literals_and_rounds_ties_to_even() {
        for (source, expected) in [
            ("0x10000000000000000", 18_446_744_073_709_551_616.0),
            ("0x20000000000001", 9_007_199_254_740_992.0),
            ("0x20000000000003", 9_007_199_254_740_996.0),
            (
                "0b100000000000000000000000000000000000000000000000000000",
                9_007_199_254_740_992.0,
            ),
            ("0o1000000000000000000000", 9_223_372_036_854_775_808.0),
        ] {
            let tokens = tokenize(source, &RuntimeLimits::default()).expect(source);
            assert_eq!(tokens[0].kind, TokenKind::Number(expected), "{source}");
        }
        let huge = format!("0x{}", "f".repeat(500));
        let tokens = tokenize(&huge, &RuntimeLimits::default()).expect("large hex literal");
        assert_eq!(tokens[0].kind, TokenKind::Number(f64::INFINITY));
    }

    #[test]
    fn hashbang_is_initial_trivia_only_and_preserves_source_offsets() {
        let limits = RuntimeLimits::default();
        let comment = "#! /usr/bin/env js 🚀";
        for terminator in ["\n", "\r", "\r\n", "\u{2028}", "\u{2029}"] {
            let source = format!("{comment}{terminator}let x=1;");
            let script = tokenize(&source, &limits).unwrap();
            let module = super::tokenize_module(&source, &limits).unwrap();
            for tokens in [&script, &module] {
                assert_eq!(tokens[0].kind, TokenKind::Let);
                assert_eq!(tokens[0].offset, comment.len() + terminator.len());
                assert!(tokens[0].after_newline);
            }
        }
        let tokens = tokenize(comment, &limits).unwrap();
        assert_eq!(tokens[0].kind, TokenKind::Eof);
        for source in [
            " #!bad",
            "\u{feff}#!bad",
            "\n#!bad",
            "// trivia\n#!bad",
            "/* trivia */#!bad",
            "#!first\n#!second",
            "function f(){\n#!bad\n}",
            "`${#!bad}`",
        ] {
            assert!(tokenize(source, &limits).is_err(), "{source}");
            assert!(super::tokenize_module(source, &limits).is_err(), "{source}");
        }
    }

    #[test]
    fn annex_b_html_comments_follow_the_script_lexical_goal_and_line_start() {
        let limits = RuntimeLimits::default();
        for source in [
            "<!-- ignore\nlet x=1;",
            "   /**/ -->ignore\nlet x=1;",
            "/*\n*/ /**/ -->ignore\nlet x=1;",
            "0/*\r*/-->ignore\nlet x=1;",
            "0\u{2028}-->ignore\nlet x=1;",
            "0\u{2029}-->ignore\nlet x=1;",
            "0;<!--ignore\nlet x=1;",
        ] {
            let script = tokenize(source, &limits).unwrap();
            assert!(script.iter().any(|token| token.kind == TokenKind::Let));
            assert!(
                !script
                    .iter()
                    .any(|token| matches!(&token.kind,TokenKind::Identifier(n) if n=="ignore"))
            );
            assert!(super::tokenize_module(source, &limits).is_err(), "{source}");
        }
        for source in ["a-->b", "a /**/ -->b"] {
            for tokens in [
                tokenize(source, &limits).unwrap(),
                super::tokenize_module(source, &limits).unwrap(),
            ] {
                assert_eq!(tokens[1].kind, TokenKind::MinusMinus);
                assert_eq!(tokens[2].kind, TokenKind::Greater);
            }
        }
        let tokens = super::tokenize_fragment("-->x", &limits, false).unwrap();
        assert_eq!(tokens[0].kind, TokenKind::MinusMinus);
        let tokens = super::tokenize_fragment("\n-->x\n1", &limits, false).unwrap();
        // A real line break inside the fragment does enable a close comment.
        assert_eq!(tokens[0].kind, TokenKind::Number(1.0));
        assert!(super::tokenize_fragment("#!ignored\n1", &limits, false).is_err());
        // Exercise parser re-lexing without inventing a fresh source goal.
        for source in ["`${\n-->ignored\n1}`", "`${<!--ignored\n1}`"] {
            assert!(
                crate::CompiledScript::compile(source, &limits).is_ok(),
                "{source}"
            );
            assert!(
                crate::CompiledScript::compile_module(source, &limits).is_err(),
                "{source}"
            );
        }
        for source in ["`${-->ignored\n1}`", "`${#!ignored\n1}`"] {
            assert!(
                crate::CompiledScript::compile(source, &limits).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn tokenizes_member_calls_strings_and_control_flow() {
        let tokens = tokenize(
            "if (value >= 2 && value !== 3) { const node = document.getElementById('message'); }",
            &RuntimeLimits::default(),
        )
        .expect("supported source should tokenize");
        assert!(tokens.iter().any(|token| token.kind == TokenKind::If));
        assert!(
            tokens
                .iter()
                .any(|token| token.kind == TokenKind::GreaterEqual)
        );
        assert!(tokens.iter().any(|token| token.kind == TokenKind::AndAnd));
        assert!(
            tokens
                .iter()
                .any(|token| token.kind == TokenKind::BangEqualEqual)
        );
        assert!(
            tokens
                .iter()
                .any(|token| { token.kind == TokenKind::Identifier("getElementById".into()) })
        );
        assert!(
            tokens
                .iter()
                .any(|token| token.kind == TokenKind::String("message".into()))
        );
    }

    #[test]
    fn tokenizes_unicode_escaped_identifiers_and_keywords() {
        let tokens = tokenize(
            r"let \u{61} = 1; \u0069f (true) {}",
            &RuntimeLimits::default(),
        )
        .expect("Unicode escapes in identifiers should tokenize");

        assert!(
            tokens
                .iter()
                .any(|token| token.kind == TokenKind::Identifier("a".into()))
        );
        // An escaped spelling of a keyword is not that keyword (ECMA-262 12.7.2).
        assert!(
            tokens
                .iter()
                .any(|token| token.kind == TokenKind::EscapedReserved("if".into()))
        );
        assert!(!tokens.iter().any(|token| token.kind == TokenKind::If));
    }

    #[test]
    fn rejects_unicode_escaped_non_identifier_start() {
        let error = tokenize(r"\u0030name", &RuntimeLimits::default())
            .expect_err("an identifier cannot start with a digit");
        assert_eq!(error.kind(), crate::JsErrorKind::Syntax);
    }

    #[test]
    fn tokenizes_bitwise_shift_and_compound_operators() {
        let tokens = tokenize(
            "mask &= 3; mask |= 4; mask ^= 1; mask <<= 2; mask >>= 1; mask >>>= 1; ~mask;",
            &RuntimeLimits::default(),
        )
        .expect("bitwise operators should tokenize");
        for expected in [
            TokenKind::AmpersandEqual,
            TokenKind::PipeEqual,
            TokenKind::CaretEqual,
            TokenKind::LeftShiftEqual,
            TokenKind::RightShiftEqual,
            TokenKind::UnsignedRightShiftEqual,
            TokenKind::Tilde,
        ] {
            assert!(tokens.iter().any(|token| token.kind == expected));
        }
    }

    #[test]
    fn a_regex_literal_body_excludes_every_line_terminator() {
        // ECMA-262 12.9.5: a RegularExpressionChar is a SourceCharacter but not a
        // LineTerminator, and so is the character after a backslash. U+2028 and
        // U+2029 are line terminators too, not only LF and CR.
        for source in [
            "/a\u{2028}b/",
            "/a\u{2029}b/",
            "/a\\\u{2028}b/",
            "/a\\\u{2029}b/",
            "/a\nb/",
            "/a\\\rb/",
        ] {
            assert!(
                tokenize(source, &RuntimeLimits::default()).is_err(),
                "{source:?} must not tokenize as a regex literal"
            );
        }
        // U+180E is not white space since Unicode 6.3, so it is a legal body
        // character.
        assert!(tokenize("/\u{180e}/", &RuntimeLimits::default()).is_ok());
    }

    #[test]
    fn template_interpolation_lexes_division_as_division() {
        // A `/` inside `${...}` is division: treating it as a regexp start
        // swallows the rest of the template and every token after it.
        let source = "const s = `x ${width/2} y ${height/3} z`;";
        let tokens =
            tokenize(source, &RuntimeLimits::default()).expect("the template must tokenize");
        let expressions: Vec<&str> = tokens
            .iter()
            .find_map(|token| match &token.kind {
                TokenKind::Template(parts) => Some(parts),
                _ => None,
            })
            .expect("one template token")
            .iter()
            .filter_map(|part| match part {
                TemplatePart::Expression(text) => Some(text.as_str()),
                TemplatePart::Quasi { .. } => None,
            })
            .collect();
        assert_eq!(
            expressions,
            ["width/2", "height/3"],
            "both interpolations keep their division operator"
        );

        // A regexp inside an interpolation still lexes as one, including a `}`
        // in its body, which the brace scan must not mistake for the end.
        let source = "const s = `${/[}]/.test(value)}`;";
        let tokens =
            tokenize(source, &RuntimeLimits::default()).expect("the template must tokenize");
        let expression = tokens
            .iter()
            .find_map(|token| match &token.kind {
                TokenKind::Template(parts) => parts.iter().find_map(|part| match part {
                    TemplatePart::Expression(text) => Some(text.as_str()),
                    TemplatePart::Quasi { .. } => None,
                }),
                _ => None,
            })
            .expect("an interpolation");
        assert_eq!(
            expression, "/[}]/.test(value)",
            "the regexp body, including its closing brace, stays in the expression"
        );
    }

    #[test]
    fn tokenizes_regex_after_a_named_function_or_method_body() {
        // A regex literal may follow a function declaration's closing brace.
        // The token before `(` is the function's name, not the `function`
        // keyword, so the brace must still classify as a block.
        for source in [
            r"function Fn(e){return e}/(?:^|;\s*)gt=/.test(document.cookie);",
            r"function* g(){}/x/.test('x');",
            r"async function h(){}/x/.test('x');",
            r"const o={m(){}/x/.test('x')};",
            r"class C{static m(){}/x/.test('x')}",
        ] {
            let tokens = tokenize(source, &RuntimeLimits::default())
                .unwrap_or_else(|error| panic!("{source}: {error}"));
            assert_eq!(
                tokens
                    .iter()
                    .filter(|token| matches!(token.kind, TokenKind::RegexLiteral(_)))
                    .count(),
                1,
                "{source}"
            );
        }
        // A slash after a call remains division even when the callee is named.
        tokenize(
            "function f(){}; var x = f() / 2;",
            &RuntimeLimits::default(),
        )
        .expect("division after a call still tokenizes");
    }

    #[test]
    fn tokenizes_regex_after_control_condition() {
        let tokens = tokenize(
            r"if (value) /^on\w+/.test(value); if (value) /[\\/]/.test(value);",
            &RuntimeLimits::default(),
        )
        .expect("a regexp after an if condition must not be parsed as division");
        assert_eq!(
            tokens
                .iter()
                .filter(|token| matches!(token.kind, TokenKind::RegexLiteral(_)))
                .count(),
            2
        );
        tokenize(
            r#"if("function"==typeof t[c])/^on\w+/.test(c)?fn():other();"#,
            &RuntimeLimits::default(),
        )
        .expect("regex in a minified if condition should tokenize");
    }
}
