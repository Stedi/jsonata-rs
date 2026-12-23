use std::str::Chars;
use std::{char, str};

use crate::wtf8::{CodePoint, Wtf8Buf};
use crate::{Error, Result};

use super::RegexLiteral;

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    // Token indicating the end of the token stream
    Start,

    // Token indicating the end of the token stream
    End,

    // Tokens that are ignored (but could be used for concrete trees later)
    Whitespace,
    Comment,

    // Single character operators
    Period,
    LeftBracket,
    RightBracket,
    LeftBrace,
    RightBrace,
    LeftParen,
    RightParen,
    Comma,
    At,
    Hash,
    SemiColon,
    Colon,
    QuestionMark,
    Plus,
    Minus,
    Asterisk,
    ForwardSlash,
    PercentSign,
    Pipe,
    Equal,
    RightAngleBracket,
    LeftAngleBracket,
    Caret,
    Ampersand,
    Tilde,

    // Double character operators
    Range,
    Bind,
    NotEqual,
    GreaterEqual,
    LessEqual,
    Descendent,
    Apply,
    Coalesce,
    Default,

    // Named operators
    Or,
    In,
    And,

    // Literal values
    Null,
    Bool(bool),
    Str(Wtf8Buf),
    Number(f64),
    Regex(Box<RegexLiteral>),

    // Identifiers
    Name(String),
    Var(String),
    TemplateStart(&'static str),
    TemplateText(Wtf8Buf),
    TemplateEnd(&'static str),
}

impl std::fmt::Display for TokenKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use TokenKind::*;
        match self {
            Start => write!(f, "(start)"),
            End => write!(f, "(end)"),
            Whitespace => write!(f, "(whitespace)"),
            Comment => write!(f, "(comment)"),
            Period => write!(f, "."),
            LeftBracket => write!(f, "["),
            RightBracket => write!(f, "]"),
            LeftBrace => write!(f, "{{"),
            RightBrace => write!(f, "}}"),
            LeftParen => write!(f, "("),
            RightParen => write!(f, ")"),
            Comma => write!(f, ","),
            At => write!(f, "@"),
            Hash => write!(f, "#"),
            SemiColon => write!(f, ";"),
            Colon => write!(f, ":"),
            QuestionMark => write!(f, "?"),
            Plus => write!(f, "+"),
            Minus => write!(f, "-"),
            Asterisk => write!(f, "*"),
            ForwardSlash => write!(f, "/"),
            PercentSign => write!(f, "%"),
            Pipe => write!(f, "|"),
            Equal => write!(f, "="),
            RightAngleBracket => write!(f, ">"),
            LeftAngleBracket => write!(f, "<"),
            Caret => write!(f, "^"),
            Ampersand => write!(f, "&"),
            Tilde => write!(f, "~"),
            Range => write!(f, ".."),
            Bind => write!(f, ":="),
            NotEqual => write!(f, "!="),
            GreaterEqual => write!(f, ">="),
            LessEqual => write!(f, "<="),
            Descendent => write!(f, "**"),
            Apply => write!(f, "~>"),
            Coalesce => write!(f, "??"),
            Default => write!(f, "?:"),
            Or => write!(f, "or"),
            In => write!(f, "in"),
            And => write!(f, "and"),
            Null => write!(f, "null"),
            Bool(v) => write!(f, "{}", v),
            Str(v) => write!(f, "\"{}\"", v),
            Regex(v) => write!(f, "/{}/", v.as_pattern()),
            Number(v) => write!(f, "{}", v),
            Name(v) => write!(f, "{}", v),
            Var(v) => write!(f, "${}", v),
            TemplateStart(v) => write!(f, "{}", v),
            TemplateText(v) => write!(f, "{}", v),
            TemplateEnd(v) => write!(f, "{}", v),
        }
    }
}

impl TokenKind {
    /// True if a forward slash following this token should be interpreted as the start of a regular expression literal.
    fn can_precede_regex(&self) -> bool {
        use TokenKind::*;
        matches!(
            self,
            Start
                | Apply
                | Coalesce
                | Default
                | LeftBrace
                | LeftParen
                | LeftBracket
                | Comma
                | Colon
                | QuestionMark
                | SemiColon
                | Period
                | Range
                | Plus
                | Minus
                | Ampersand
                | ForwardSlash
                | Pipe
                | Bind
                | At
                | Hash
                | Caret
                | And
                | Or
                | In
                | Equal
                | NotEqual
                | LeftAngleBracket
                | RightAngleBracket
                | LessEqual
                | GreaterEqual
        )
    }

    fn can_precede_template_open(&self) -> bool {
        !matches!(
            self,
            TokenKind::Null
                | TokenKind::Bool(_)
                | TokenKind::Str(_)
                | TokenKind::Number(_)
                | TokenKind::Regex(_)
                | TokenKind::Name(_)
                | TokenKind::Var(_)
                | TokenKind::RightParen
                | TokenKind::RightBracket
                | TokenKind::RightBrace
                | TokenKind::Asterisk
                | TokenKind::Descendent
                | TokenKind::PercentSign
                | TokenKind::TemplateEnd(_)
        )
    }
}

#[derive(Debug, Clone, Copy)]
struct TemplateState {
    close: &'static str,
    depth: usize,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub char_index: usize,
    pub byte_index: usize,
    pub len: usize,
}

/// Tokenizer for JSONata syntax.
#[derive(Debug)]
pub struct Tokenizer<'a> {
    input: &'a str,
    chars: Chars<'a>,
    previous_token_kind: TokenKind,
    templates: Vec<TemplateState>,

    /// Internal buffer used for building strings
    buffer: Wtf8Buf,

    /// The current bytes index into the input
    byte_index: usize,

    /// The current char index into the input (used for errors)
    char_index: usize,

    /// The starting byte index of the current token being generated (used for errors)
    start_byte_index: usize,

    /// The starting char index of the current token being generated (used for errors)
    start_char_index: usize,
}

const NULL: char = '\0';

#[inline]
fn is_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'   // \t
        | '\u{000A}' // \n
        | '\u{000B}' // vertical tab
        | '\u{000C}' // form feed
        | '\u{000D}' // \r
        | '\u{0020}' // space
    )
}

#[inline]
fn is_name_start(c: char) -> bool {
    c.is_alphabetic() || c == '$' || c == '_'
}

#[inline]
fn is_operator(c: char) -> bool {
    matches!(
        c,
        '.' | '['
            | ']'
            | '{'
            | '}'
            | '('
            | ')'
            | ','
            | '@'
            | '#'
            | ';'
            | ':'
            | '?'
            | '+'
            | '-'
            | '*'
            | '/'
            | '%'
            | '|'
            | '='
            | '<'
            | '>'
            | '^'
            | '&'
            | '!'
            | '~'
    )
}

impl<'a> Tokenizer<'a> {
    pub fn new(input: &'a str) -> Self {
        Self {
            input,
            chars: input.chars(),
            previous_token_kind: TokenKind::Start,
            templates: Vec::new(),
            buffer: Wtf8Buf::with_capacity(32),
            byte_index: 0,
            char_index: 0,
            start_byte_index: 0,
            start_char_index: 0,
        }
    }

    pub fn eof(&self) -> bool {
        self.chars.as_str().is_empty()
    }

    fn bump(&mut self) -> char {
        match self.chars.next() {
            Some(c) => {
                self.byte_index += c.len_utf8();
                self.char_index += 1;
                c
            }
            None => NULL,
        }
    }

    fn peek(&mut self) -> char {
        self.chars.clone().next().unwrap_or(NULL)
    }

    fn eat_while(&mut self, mut predicate: impl FnMut(char) -> bool) {
        while predicate(self.peek()) && !self.eof() {
            self.bump();
        }
    }

    fn token_string(&self) -> String {
        String::from(&self.input[self.start_byte_index..self.byte_index])
    }

    pub fn string_from_token(&self, token: &Token) -> String {
        String::from(&self.input[token.byte_index..token.byte_index + token.len])
    }

    fn get_hex_digit(&mut self) -> Result<u16> {
        let ch = self.bump();
        if ch.len_utf8() != 1 {
            // Not a single byte
            return Err(Error::S0104InvalidUnicodeEscape(self.start_char_index));
        }
        let ch = ch as u8;
        Ok(match ch {
            b'0'..=b'9' => ch - b'0',
            b'a'..=b'f' => ch + 10 - b'a',
            b'A'..=b'F' => ch + 10 - b'A',
            _ => return Err(Error::S0104InvalidUnicodeEscape(self.start_char_index)),
        } as u16)
    }

    fn get_codepoint(&mut self) -> Result<u16> {
        Ok((self.get_hex_digit()? << 12)
            | (self.get_hex_digit()? << 8)
            | (self.get_hex_digit()? << 4)
            | self.get_hex_digit()?)
    }

    fn scan_template_escape(&mut self) -> Result<CodePoint> {
        const TEMPLATE_ESCAPES: &[char] = &['{', '}', '<', '>', '«', '»'];
        let escaped = match self.bump() {
            '\\' => '\\',
            '"' => '"',
            '/' => '/',
            'b' => '\x08',
            'f' => '\x0c',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'u' => return Ok(CodePoint::from_u16(self.get_codepoint()?)),
            c if TEMPLATE_ESCAPES.contains(&c) => c,
            c => return Err(Error::S0103UnsupportedEscape(self.start_char_index, c)),
        };
        Ok(CodePoint::from_char(escaped))
    }

    fn is_template_close(&self, close: &str) -> bool {
        self.chars.as_str().starts_with(close)
    }

    fn next_template_token(&mut self, close: &'static str) -> Result<TokenKind> {
        if self.eof() {
            return Ok(TokenKind::End);
        }

        if self.is_template_close(close) {
            for _ in close.chars() {
                self.bump();
            }
            self.templates.pop();
            return Ok(TokenKind::TemplateEnd(close));
        }

        if self.peek() == '{' {
            self.bump();
            if let Some(state) = self.templates.last_mut() {
                state.depth += 1;
            }
            return Ok(TokenKind::LeftBrace);
        }

        let mut text = Wtf8Buf::new();
        loop {
            match self.bump() {
                '\\' => {
                    let escaped = self.scan_template_escape()?;
                    text.push_code_point(escaped);
                }
                '}' => {
                    return Err(Error::S0108UnescapedTemplateBrace(self.char_index));
                }
                c => text.push_char(c),
            }
            if self.eof() {
                break;
            }
            if self.peek() == '{' || self.is_template_close(close) {
                break;
            }
        }

        Ok(TokenKind::TemplateText(text))
    }

    pub fn next_token(&mut self) -> Result<Token> {
        use TokenKind::*;

        let kind = loop {
            self.start_byte_index = self.byte_index;
            self.start_char_index = self.char_index;

            if let Some(&state) = self.templates.last() {
                if state.depth == 0 {
                    let kind = self.next_template_token(state.close)?;
                    break kind;
                }
            }

            let kind = match self.bump() {
                NULL => End,

                c if is_whitespace(c) => {
                    self.eat_while(is_whitespace);
                    Whitespace
                }

                // Comments, forward-slashes or regexp
                '/' => match self.peek() {
                    '*' => {
                        // Skip the *
                        self.bump();

                        loop {
                            // Eat until the next *
                            self.eat_while(|c| c != '*');

                            // Check for unterminated comments
                            if self.eof() {
                                return Err(Error::S0106UnterminatedComment(self.start_char_index));
                            }

                            // Skip the *
                            self.bump();

                            // Is this the end of the comment?
                            if self.peek() == '/' {
                                self.bump();
                                break;
                            }
                        }

                        Comment
                    }
                    _ if self.previous_token_kind.can_precede_regex() => {
                        // Attempt to parse as regex
                        let mut buffer = String::new();
                        let mut is_escape = false;
                        let mut in_char_class = false;
                        let mut paren_depth: usize = 0;

                        // Parse the regex pattern between slashes
                        loop {
                            match self.peek() {
                                '\\' => {
                                    self.bump();
                                    is_escape = !is_escape;
                                    buffer.push('\\');
                                }
                                '/' if !is_escape && !in_char_class && paren_depth == 0 => {
                                    self.bump();
                                    break;
                                }
                                '[' if !is_escape => {
                                    self.bump();
                                    in_char_class = true;
                                    buffer.push('[');
                                }
                                ']' if !is_escape => {
                                    self.bump();
                                    in_char_class = false;
                                    buffer.push(']');
                                }
                                '(' if !is_escape && !in_char_class => {
                                    self.bump();
                                    paren_depth += 1;
                                    buffer.push('(');
                                }
                                ')' if !is_escape && !in_char_class => {
                                    self.bump();
                                    paren_depth = paren_depth.saturating_sub(1);
                                    buffer.push(')');
                                }
                                c => {
                                    if self.eof() {
                                        return Err(Error::S0302UnterminatedRegex(
                                            self.start_char_index,
                                        ));
                                    }
                                    self.bump();
                                    buffer.push(c);
                                    is_escape = false;
                                }
                            }
                        }

                        // Check for an empty regex pattern
                        if buffer.is_empty() {
                            return Err(Error::S0301EmptyRegex(self.start_char_index));
                        }

                        // Parse regex flags
                        let mut multi_line = false;
                        let mut case_insensitive = false;
                        loop {
                            match self.peek() {
                                'i' if !case_insensitive => {
                                    case_insensitive = true;
                                    self.bump();
                                }
                                'm' if !multi_line => {
                                    multi_line = true;
                                    self.bump();
                                }
                                _ => break,
                            }
                        }

                        // Build the regex with the specified flags
                        let regex_literal =
                            RegexLiteral::new(&buffer, case_insensitive, multi_line).map_err(
                                |e| Error::S0303InvalidRegex(self.start_char_index, e.to_string()),
                            )?;

                        Regex(Box::new(regex_literal))
                    }
                    _ => ForwardSlash,
                },

                '.' => match self.peek() {
                    '.' => {
                        self.bump();
                        Range
                    }
                    _ => Period,
                },

                ':' => match self.peek() {
                    '=' => {
                        self.bump();
                        Bind
                    }
                    _ => Colon,
                },

                '!' => match self.peek() {
                    '=' => {
                        self.bump();
                        NotEqual
                    }
                    _ => {
                        return Err(Error::S0204UnknownOperator(
                            self.start_char_index,
                            "!".to_string(),
                        ))
                    }
                },

                '*' => match self.peek() {
                    '*' => {
                        self.bump();
                        Descendent
                    }
                    _ => Asterisk,
                },

                '~' => match self.peek() {
                    '>' => {
                        self.bump();
                        Apply
                    }
                    _ => Tilde,
                },

                '>' => match self.peek() {
                    '=' => {
                        self.bump();
                        GreaterEqual
                    }
                    _ => RightAngleBracket,
                },

                '<' => match self.peek() {
                    '=' => {
                        self.bump();
                        LessEqual
                    }
                    '<' if self.previous_token_kind.can_precede_template_open() => {
                        self.bump();
                        self.templates.push(TemplateState {
                            close: ">>",
                            depth: 0,
                        });
                        TemplateStart("<<")
                    }
                    _ => LeftAngleBracket,
                },

                '«' => {
                    self.templates.push(TemplateState {
                        close: "»",
                        depth: 0,
                    });
                    TemplateStart("«")
                }

                '[' => LeftBracket,
                ']' => RightBracket,
                '{' => {
                    if let Some(state) = self.templates.last_mut() {
                        state.depth += 1;
                    }
                    LeftBrace
                }
                '}' => {
                    if let Some(state) = self.templates.last_mut() {
                        state.depth = state.depth.saturating_sub(1);
                    }
                    RightBrace
                }
                '(' => LeftParen,
                ')' => RightParen,
                ',' => Comma,
                '@' => At,
                '#' => Hash,
                ';' => SemiColon,
                '?' => match self.peek() {
                    '?' => {
                        self.bump();
                        Coalesce
                    }
                    ':' => {
                        self.bump();
                        Default
                    }
                    _ => QuestionMark,
                },
                '+' => Plus,
                '-' => Minus,
                '%' => PercentSign,
                '|' => Pipe,
                '=' => Equal,
                '^' => Caret,
                '&' => Ampersand,

                // Backtick identifiers like a.`b`.c
                '`' => {
                    let start_byte_index = self.byte_index;

                    // Eat until the next `
                    self.eat_while(|c| c != '`');

                    // Check for unterminated quotes
                    if self.eof() {
                        return Err(Error::S0105UnterminatedQuoteProp(self.start_char_index));
                    }

                    let token = Name(String::from(&self.input[start_byte_index..self.byte_index]));

                    // Skip the final `
                    self.bump();

                    token
                }

                // String literals
                quote @ ('\'' | '"') => {
                    loop {
                        match self.bump() {
                            // Supported escape sequences
                            '\\' => match self.bump() {
                                '\\' => self.buffer.push_char('\\'),
                                '"' => self.buffer.push_char('"'),
                                '/' => self.buffer.push_char('/'),
                                'b' => self.buffer.push_char('\x08'),
                                'f' => self.buffer.push_char('\x0c'),
                                'n' => self.buffer.push_char('\n'),
                                'r' => self.buffer.push_char('\r'),
                                't' => self.buffer.push_char('\t'),

                                // 2-byte hex UTF-16 escape like \u0010.
                                // Adjacent lead+trail surrogate escapes merge into a
                                // supplementary scalar value via Wtf8Buf; lone surrogates
                                // are preserved losslessly as WTF-8 code points.
                                'u' => {
                                    let codepoint = self.get_codepoint()?;
                                    self.buffer.push_code_point(CodePoint::from_u16(codepoint));
                                }
                                c => {
                                    return Err(Error::S0103UnsupportedEscape(
                                        self.start_char_index,
                                        c,
                                    ));
                                }
                            },

                            // End of string
                            c if c == quote => {
                                break;
                            }

                            c => {
                                // Check for unterminated strings
                                if self.eof() {
                                    return Err(Error::S0101UnterminatedStringLiteral(
                                        self.start_char_index,
                                    ));
                                }

                                self.buffer.push_char(c);
                            }
                        }
                    }

                    let token = Str(self.buffer.clone());

                    // The buffer gets cleared for the next string
                    self.buffer.clear();

                    token
                }

                // Numbers
                c @ '0'..='9' => self.scan_number(c)?,

                // Names
                c if is_name_start(c) => {
                    self.eat_while(|c| !(is_whitespace(c) || is_operator(c)));

                    if c == '$' {
                        Var(String::from(
                            &self.input[self.start_byte_index + 1..self.byte_index],
                        ))
                    } else {
                        match &self.input[self.start_byte_index..self.byte_index] {
                            "or" => Or,
                            "in" => In,
                            "and" => And,
                            "true" => Bool(true),
                            "false" => Bool(false),
                            "null" => Null,
                            _ => Name(String::from(
                                &self.input[self.start_byte_index..self.byte_index],
                            )),
                        }
                    }
                }

                _ => {
                    return Err(Error::S0204UnknownOperator(
                        self.start_char_index,
                        self.token_string(),
                    ));
                }
            };

            if !matches!(kind, Whitespace | Comment) {
                break kind;
            }
        };

        self.previous_token_kind =
            if matches!(kind, Or | In | And) && self.previous_token_kind.can_precede_regex() {
                // When `or`, `in`, or `and` appears in prefix position it acts as a field name,
                // so a following `/` is division (e.g. `in / 2`), not a regex literal.
                Name(String::new())
            } else {
                kind.clone()
            };

        let token = Token {
            kind,
            char_index: self.char_index,
            byte_index: self.start_byte_index,
            len: self.byte_index - self.start_byte_index,
        };

        Ok(token)
    }

    fn scan_number(&mut self, first: char) -> Result<TokenKind> {
        if first != '0' {
            self.eat_while(|c| c.is_ascii_digit());
        }

        if matches!(self.chars.as_str().as_bytes(), [b'.', b'0'..=b'9', ..]) {
            self.bump();
            self.eat_while(|c| c.is_ascii_digit());
        }

        match self.chars.as_str().as_bytes() {
            [b'e' | b'E', b'0'..=b'9', ..] => {
                self.bump();
                self.eat_while(|c| c.is_ascii_digit());
            }
            [b'e' | b'E', b'+' | b'-', b'0'..=b'9', ..] => {
                self.bump();
                self.bump();
                self.eat_while(|c| c.is_ascii_digit());
            }
            _ => {}
        }

        let slice = &self.input[self.start_byte_index..self.byte_index];

        let n = slice
            .parse::<f64>()
            .map_err(|_e| Error::S0201SyntaxError(self.char_index, slice.to_string()))?;

        if !n.is_finite() {
            return Err(Error::S0102LexedNumberOutOfRange(
                self.start_char_index,
                self.token_string(),
            ));
        }

        Ok(TokenKind::Number(n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_tokens(t: Tokenizer) -> Result<Vec<Token>> {
        let mut tokens = Vec::new();
        let mut t = t;
        loop {
            match t.next_token() {
                Ok(token) if token.kind == TokenKind::End => {
                    tokens.push(token);
                    break;
                }
                Ok(token) => {
                    tokens.push(token);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(tokens)
    }

    #[test]
    fn comment() {
        let mut t = Tokenizer::new("/* This is a comment */");
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::End));
    }

    #[test]
    fn operators() {
        let mut t = Tokenizer::new("@..[]{}()=^&,~>#+<=:=>=!=?-***");
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::At));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Range));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::LeftBracket
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::RightBracket
        ));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::LeftBrace));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::RightBrace
        ));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::LeftParen));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::RightParen
        ));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Equal));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Caret));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Ampersand));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Comma));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Apply));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Hash));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Plus));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::LessEqual));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Bind));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::GreaterEqual
        ));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::NotEqual));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::QuestionMark
        ));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Minus));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Descendent
        ));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Asterisk));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::End));
    }

    #[test]
    fn strings() {
        let mut t = Tokenizer::new("\"There's a string here\" 'and another here'");
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Str(s) if s == "There's a string here"
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Str(s) if s == "and another here"
        ));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::End));
    }

    #[test]
    fn unicode_escapes() {
        let mut t = Tokenizer::new("\"\\u2d63\\u2d53\\u2d4d\"");
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Str(s) if s ==  "ⵣⵓⵍ"
        ));
    }

    #[test]
    fn backtick_names() {
        let mut t = Tokenizer::new("  `hello`    `world`");
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Name(s) if s == "hello"
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Name(s) if s == "world"
        ));
    }

    #[test]
    fn variables() {
        let mut t = Tokenizer::new("  $one   $two   $three  ");
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Var(s) if s == "one"
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Var(s) if s == "two"
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Var(s) if s == "three"
        ));
    }

    #[test]
    fn name_operators() {
        let mut t = Tokenizer::new("or in and");
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Or));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::In));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::And));
    }

    #[test]
    fn values() {
        let mut t = Tokenizer::new("true false null");
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Bool(true)
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Bool(false)
        ));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Null));
    }

    #[test]
    fn regex() {
        for expr in [
            "/[0-9]+/",
            r#"$matches("100", /[0-9]+/)"#,
            "path.to.object[stringProperty ~> /[0-9]+/",
            "$matcher := /[0-9]+/",
            "$m = /[0-9]+/",
            "$m != /[0-9]+/",
            "$m < /[0-9]+/",
            "$m <= /[0-9]+/",
            "$m > /[0-9]+/",
            "$m >= /[0-9]+/",
            "false or /[0-9]+/",
            "false and /[0-9]+/",
        ] {
            let tokens = collect_tokens(Tokenizer::new(expr)).unwrap();

            assert!(
                tokens
                    .iter()
                    .any(|t| matches!(&t.kind, TokenKind::Regex(s) if s.as_pattern() == "[0-9]+")),
                "Should contain the expected regex token: {}",
                expr
            );

            assert!(
                !tokens
                    .iter()
                    .any(|t| matches!(&t.kind, TokenKind::ForwardSlash)),
                "Should not contain a forward slash token: {}",
                expr
            );
        }
    }

    #[test]
    fn regex_with_flags() {
        // Case-insensitive flag test with basic pattern
        let kind = Tokenizer::new("/^[a-z]+$/i").next_token().unwrap().kind;
        if let TokenKind::Regex(r) = kind {
            // There's not a function on the `regress::Regex` to check its flags directly.
            assert!(r.is_match("ABC"));
            assert!(!r.is_match("\nABC\n"));
        } else {
            panic!("Expected regex token")
        };

        // Multiline flag test with simple pattern
        let kind = Tokenizer::new("/^[a-z]+$/m").next_token().unwrap().kind;
        if let TokenKind::Regex(r) = kind {
            // There's not a function on the `regress::Regex` to check its flags directly.
            assert!(!r.is_match("ABC"));
            assert!(r.is_match("\nabc\n"));
        } else {
            panic!("Expected regex token")
        };

        // Case-insensitive and multiline flags together
        let kind = Tokenizer::new("/^[a-z]+$/im").next_token().unwrap().kind;
        if let TokenKind::Regex(r) = kind {
            // There's not a function on the `regress::Regex` to check its flags directly.
            assert!(r.is_match("ABC"));
            assert!(r.is_match("\nABC\n"));
        } else {
            panic!("Expected regex token")
        };
    }

    /// To verify we don't mistake a division operator for a regex
    #[test]
    fn division() {
        for expr in [
            "$foo(1/2)",
            "$foo(1 / 2)",
            "1/2",
            "x/2",
            "$bar / $baz",
            "null / 2",
            "true / false",
        ] {
            let tokens = collect_tokens(Tokenizer::new(expr)).unwrap();
            assert!(
                !tokens
                    .iter()
                    .any(|t| matches!(&t.kind, TokenKind::Regex(_))),
                "Should not contain a regex: {}",
                expr
            );

            assert!(
                tokens
                    .iter()
                    .any(|t| matches!(&t.kind, TokenKind::ForwardSlash)),
                "Should contain a forward slash token: {}",
                expr
            );
        }
    }

    #[test]
    fn numbers() {
        let mut t = Tokenizer::new("0 1 0.234 5.678 0e0 1e1 1e-1 1e+1 2.234E-2 0.000000000001");
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Number(n) if (n - 0.0_f64).abs() < f64::EPSILON
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Number(n) if (n - 1.0_f64).abs() < f64::EPSILON
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Number(n) if (n - 0.234_f64).abs() < f64::EPSILON
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Number(n) if (n - 5.678_f64).abs() < f64::EPSILON
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Number(n) if (n - 0_f64).abs() < f64::EPSILON
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Number(n) if (n - 10_f64).abs() < f64::EPSILON
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Number(n) if (n - 1e-1_f64).abs() < f64::EPSILON
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Number(n) if (n - 10_f64).abs() < f64::EPSILON
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Number(n) if (n - 2.234E-2_f64).abs() < f64::EPSILON
        ));
        assert!(matches!(
            t.next_token().unwrap().kind,
            TokenKind::Number(n) if (n - 0.000000000001_f64).abs() < f64::EPSILON
        ));
    }

    #[test]
    fn underscore_identifiers() {
        let mut t = Tokenizer::new("_ _id a._b _1 $_foo $1");
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Name(s) if s == "_"));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Name(s) if s == "_id"));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Name(s) if s == "a"));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Period));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Name(s) if s == "_b"));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Name(s) if s == "_1"));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Var(s) if s == "_foo"));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Var(s) if s == "1"));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::End));
    }

    #[test]
    fn block_comments_consecutive_asterisks() {
        for expr in [
            "/**/ 1",
            "/***/ 1",
            "/* doc **/ 1",
            "/* * */ 1",
            "/* ** */ 1",
            "/** / **/ 1",
            "/* a ***/ 1",
            "/* a ****/ 1",
        ] {
            let mut t = Tokenizer::new(expr);
            assert!(
                matches!(t.next_token().unwrap().kind, TokenKind::Number(n) if (n - 1.0).abs() < f64::EPSILON),
                "Failed for comment expression: {}",
                expr
            );
            assert!(matches!(t.next_token().unwrap().kind, TokenKind::End));
        }

        for unterminated in ["/*", "/* unterminated *", "/* unterminated **"] {
            let err = Tokenizer::new(unterminated).next_token().unwrap_err();
            assert!(
                matches!(err, Error::S0106UnterminatedComment(0)),
                "Expected S0106 for {:?}, got {:?}",
                unterminated,
                err
            );
        }
    }

    #[test]
    fn string_escape_forward_slash() {
        let mut t = Tokenizer::new(r#""a\/b" 'a\/b'"#);
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Str(s) if s == "a/b"));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::Str(s) if s == "a/b"));
        assert!(matches!(t.next_token().unwrap().kind, TokenKind::End));

        let err = Tokenizer::new(r"'it\'s'").next_token().unwrap_err();
        assert!(matches!(err, Error::S0103UnsupportedEscape(0, '\'')));
    }

    #[test]
    fn regex_escapes_and_char_classes() {
        for (expr, expected_pattern, sample) in [
            (r"/\\/", r"\\", r"\"),
            (r"/a\\/", r"a\\", r"a\"),
            (r"/\\\\/", r"\\\\", r"\\"),
            (r"/a\/b/", r"a\/b", "a/b"),
            (r"/[/]/", r"[/]", "/"),
            (r"/[a/b]/", r"[a/b]", "/"),
            (r"/[\]/]/", r"[\]/]", "]"),
            (r"/[\\]/", r"[\\]", r"\"),
            (r"/[a\/b]/", r"[a\/b]", "/"),
            (r"/\[/", r"\[", "["),
            (r"/[[/]/", r"[[/]", "/"),
            (r"/[(]/", r"[(]", "("),
            (r"/\{[^{]*}/", r"\{[^{]*}", "{b}"),
            (r"/[^}]{/", r"[^}]{", "x{"),
            (r"/\{[^}]*}/", r"\{[^}]*}", "{b}"),
            (r"/(a/b)/", r"(a/b)", "a/b"),
            (r"/((a/b)/c)/", r"((a/b)/c)", "a/b/c"),
            (r"/\(/", r"\(", "("),
            (r"/(\)/a)/", r"(\)/a)", ")/a"),
            (r"/([)]/a)/", r"([)]/a)", ")/a"),
            (r"/\\(a/b)/", r"\\(a/b)", r"\a/b"),
        ] {
            let tokens = collect_tokens(Tokenizer::new(expr)).unwrap_or_else(|e| {
                panic!("Failed to tokenize regex {}: {:?}", expr, e);
            });
            assert_eq!(tokens.len(), 2, "Expected regex + End for {}", expr);
            match &tokens[0].kind {
                TokenKind::Regex(r) => {
                    assert_eq!(r.as_pattern(), expected_pattern, "Pattern for {}", expr);
                    assert!(
                        r.is_match(sample),
                        "Regex {} should match {:?}",
                        expr,
                        sample
                    );
                }
                other => panic!("Expected Regex for {}, got {:?}", expr, other),
            }
        }

        assert!(matches!(
            Tokenizer::new("//").next_token().unwrap_err(),
            Error::S0301EmptyRegex(0)
        ));
        assert!(matches!(
            Tokenizer::new("/[/").next_token().unwrap_err(),
            Error::S0302UnterminatedRegex(0)
        ));
        assert!(matches!(
            Tokenizer::new(r"/a\/").next_token().unwrap_err(),
            Error::S0302UnterminatedRegex(0)
        ));
        assert!(matches!(
            Tokenizer::new("/(a/").next_token().unwrap_err(),
            Error::S0302UnterminatedRegex(0)
        ));
        assert!(matches!(
            Tokenizer::new("/a)/").next_token().unwrap_err(),
            Error::S0303InvalidRegex(0, _)
        ));
    }

    #[test]
    fn regex_flag_errors() {
        for (expr, expected_token) in [
            ("/a/ii", "i"),
            ("/a/mm", "m"),
            ("/a/g", "g"),
            ("/a/ig", "g"),
            ("/a/imi", "i"),
            ("/a/imim", "im"),
        ] {
            let err = crate::Expression::parse(expr).unwrap_err();
            assert!(
                matches!(err, Error::S0201SyntaxError(_, ref tok) if tok == expected_token),
                "Expected S0201 ({}) for {}, got {:?}",
                expected_token,
                expr,
                err
            );
        }

        let err = crate::Expression::parse("/[z-a]/").unwrap_err();
        assert!(
            matches!(err, Error::S0303InvalidRegex(0, _)),
            "Expected S0303 for invalid regex pattern, got {:?}",
            err
        );
    }

    #[test]
    fn regex_preceding_tokens() {
        for expr in [
            r#"{"re": /a/}"#,
            "true ? /a/ : /b/",
            "(1; /a/)",
            "a./a/",
            "[1../a/]",
            "1 + /a/",
            "1 - /a/",
            r#""x" & /a/"#,
            "1 / /a/",
            "{} ~> |/a/|{}|",
            "|a|/a/|",
        ] {
            let tokens = collect_tokens(Tokenizer::new(expr)).unwrap_or_else(|e| {
                panic!("Failed to tokenize {}: {:?}", expr, e);
            });
            assert!(
                tokens
                    .iter()
                    .any(|t| matches!(&t.kind, TokenKind::Regex(r) if r.as_pattern() == "a")),
                "Should contain /a/ regex token in: {}",
                expr
            );
        }

        // Verify ternary has BOTH /a/ and /b/ as regex tokens
        let ternary = collect_tokens(Tokenizer::new("true ? /a/ : /b/")).unwrap();
        let regex_patterns: Vec<&str> = ternary
            .iter()
            .filter_map(|t| match &t.kind {
                TokenKind::Regex(r) => Some(r.as_pattern()),
                _ => None,
            })
            .collect();
        assert_eq!(regex_patterns, vec!["a", "b"]);

        // Verify division stays division after wildcard, descendent, parent, `in`, and closing delimiters
        for expr in ["* / 2", "** / 2", "% / 2", "in / 2", "(1) / 2", "a[0] / 2"] {
            let tokens = collect_tokens(Tokenizer::new(expr)).unwrap();
            assert!(
                tokens
                    .iter()
                    .any(|t| matches!(t.kind, TokenKind::ForwardSlash)),
                "Should tokenize / as ForwardSlash in: {}",
                expr
            );
            assert!(
                !tokens.iter().any(|t| matches!(t.kind, TokenKind::Regex(_))),
                "Should not tokenize / as Regex in: {}",
                expr
            );
        }
    }

    #[test]
    fn regex_and_division_after_in_and_binary_operators() {
        for expr in [
            "1 in /a/",
            "1 in /a/i",
            "in in /a/",
            "a.in in /a/",
            "* in /a/",
            "«x» in /a/",
            "or or /a/",
            "and and /a/",
            "a @ /a/",
            "a # /a/",
            "a ^ /a/",
        ] {
            let tokens = collect_tokens(Tokenizer::new(expr)).unwrap_or_else(|e| {
                panic!("Failed to tokenize {}: {:?}", expr, e);
            });
            assert!(
                tokens
                    .iter()
                    .any(|t| matches!(&t.kind, TokenKind::Regex(r) if r.as_pattern() == "a")),
                "Should contain /a/ regex token in: {}",
                expr
            );
            assert!(
                !tokens
                    .iter()
                    .any(|t| matches!(t.kind, TokenKind::ForwardSlash)),
                "Should not contain ForwardSlash in: {}",
                expr
            );
        }

        // Keyword operators in prefix position are field names, so `/` stays division
        for expr in [
            "in / 2",
            "or / 2",
            "and / 2",
            "a.in / 2",
            "a.or / 2",
            "a.and / 2",
            "1 + in / 2",
            "1 in in / 2",
        ] {
            let tokens = collect_tokens(Tokenizer::new(expr)).unwrap_or_else(|e| {
                panic!("Failed to tokenize {}: {:?}", expr, e);
            });
            assert!(
                tokens
                    .iter()
                    .any(|t| matches!(t.kind, TokenKind::ForwardSlash)),
                "Should tokenize / as ForwardSlash in: {}",
                expr
            );
            assert!(
                !tokens.iter().any(|t| matches!(t.kind, TokenKind::Regex(_))),
                "Should not tokenize / as Regex in: {}",
                expr
            );
        }

        // Prefix keyword field name followed by `<<` parses `<` then template `<<...>>`
        for expr in ["in<<<b>>", "or<<<b>>", "and<<<b>>"] {
            let tokens = collect_tokens(Tokenizer::new(expr)).unwrap();
            assert_eq!(tokens[1].kind, TokenKind::LeftAngleBracket, "expr: {expr}");
            assert_eq!(
                tokens[2].kind,
                TokenKind::TemplateStart("<<"),
                "expr: {expr}"
            );
        }

        // Binary `in` followed by `<<` starts a template directly
        let tokens = collect_tokens(Tokenizer::new(r#""b" in <<b>>"#)).unwrap();
        assert_eq!(tokens[1].kind, TokenKind::In);
        assert_eq!(tokens[2].kind, TokenKind::TemplateStart("<<"));
    }

    #[test]
    fn subnormal_floats_are_accepted() {
        for (expr, expected) in [
            ("1e-308", 1e-308_f64),
            ("1e-309", 1e-309_f64),
            ("5e-324", 5e-324_f64),
        ] {
            let tok = Tokenizer::new(expr).next_token().unwrap();
            assert!(
                matches!(tok.kind, TokenKind::Number(n) if n == expected),
                "Expected Number({expected}) for {expr}, got {:?}",
                tok.kind
            );
        }

        for (expr, expected_pos, expected_tok) in [("10e1000", 0, "10e1000"), ("1e309", 0, "1e309")]
        {
            let err = Tokenizer::new(expr).next_token().unwrap_err();
            assert!(
                matches!(err, Error::S0102LexedNumberOutOfRange(pos, ref tok) if pos == expected_pos && tok == expected_tok),
                "Expected S0102({expected_pos}, {expected_tok}) for {expr}, got {:?}",
                err
            );
        }

        let mut t = Tokenizer::new("-1e309");
        assert_eq!(t.next_token().unwrap().kind, TokenKind::Minus);
        let err = t.next_token().unwrap_err();
        assert!(
            matches!(err, Error::S0102LexedNumberOutOfRange(1, ref tok) if tok == "1e309"),
            "Expected S0102(1, \"1e309\") for -1e309, got {:?}",
            err
        );
    }

    #[test]
    fn number_grammar_boundaries() {
        use TokenKind::*;

        let cases: &[(&str, Vec<TokenKind>)] = &[
            ("00", vec![Number(0.0), Number(0.0), End]),
            ("01", vec![Number(0.0), Number(1.0), End]),
            ("00.5", vec![Number(0.0), Number(0.5), End]),
            ("01.5", vec![Number(0.0), Number(1.5), End]),
            ("-00", vec![Minus, Number(0.0), Number(0.0), End]),
            ("-01", vec![Minus, Number(0.0), Number(1.0), End]),
            ("0", vec![Number(0.0), End]),
            ("0.5", vec![Number(0.5), End]),
            ("0e0", vec![Number(0.0), End]),
            ("0E+0", vec![Number(0.0), End]),
            ("0e-0", vec![Number(0.0), End]),
            ("0.0e0", vec![Number(0.0), End]),
            ("1e+2", vec![Number(100.0), End]),
            ("1e-2", vec![Number(0.01), End]),
            ("1E2", vec![Number(100.0), End]),
            ("1E+2", vec![Number(100.0), End]),
            ("1E-2", vec![Number(0.01), End]),
            ("1.", vec![Number(1.0), Period, End]),
            ("0.", vec![Number(0.0), Period, End]),
            ("1.0.", vec![Number(1.0), Period, End]),
            ("1..2", vec![Number(1.0), Range, Number(2.0), End]),
            ("0..2", vec![Number(0.0), Range, Number(2.0), End]),
            ("1.e2", vec![Number(1.0), Period, Name("e2".into()), End]),
            ("0.1.2", vec![Number(0.1), Period, Number(2.0), End]),
            ("1e1.2", vec![Number(10.0), Period, Number(2.0), End]),
            ("1e", vec![Number(1.0), Name("e".into()), End]),
            ("1e+", vec![Number(1.0), Name("e".into()), Plus, End]),
            ("1e-", vec![Number(1.0), Name("e".into()), Minus, End]),
            ("1E", vec![Number(1.0), Name("E".into()), End]),
            ("1E+", vec![Number(1.0), Name("E".into()), Plus, End]),
            ("1E-", vec![Number(1.0), Name("E".into()), Minus, End]),
            (
                "1e+x",
                vec![Number(1.0), Name("e".into()), Plus, Name("x".into()), End],
            ),
            ("1e0e0", vec![Number(1.0), Name("e0".into()), End]),
        ];

        for (expr, expected) in cases {
            let actual: Vec<TokenKind> = collect_tokens(Tokenizer::new(expr))
                .unwrap_or_else(|e| panic!("Failed to tokenize {expr}: {e:?}"))
                .into_iter()
                .map(|t| t.kind)
                .collect();
            assert_eq!(&actual, expected, "Token mismatch for {expr:?}");
        }
    }

    #[test]
    fn lone_surrogate_escapes_preserve_code_points() {
        for (input, expected) in [
            (r#""\uD800\n""#, vec![0xD800, '\n' as u32]),
            (r#""\uD800xu""#, vec![0xD800, 'x' as u32, 'u' as u32]),
            (r#""\uDC00\u0041""#, vec![0xDC00, 'A' as u32]),
            (r#""\uD800\u0041""#, vec![0xD800, 'A' as u32]),
            (r#""\uD83D\uDE02""#, vec!['😂' as u32]),
            (r#""\uDC00\uD800""#, vec![0xDC00, 0xD800]),
        ] {
            let tok = Tokenizer::new(input).next_token().unwrap();
            let TokenKind::Str(ref s) = tok.kind else {
                panic!("expected Str token for {input}, got {:?}", tok.kind);
            };
            let actual: Vec<u32> = s.as_wtf8().code_points().map(CodePoint::to_u32).collect();
            assert_eq!(actual, expected, "mismatch for {input}");
        }
    }

    #[test]
    fn template_escape_sequences_and_lone_surrogates() {
        for (input, expected) in [
            ("«\\b\\f\\r»", "\x08\x0c\r"),
            ("«\\uD800\\n»", "\\uD800\n"),
            ("«\\uD800xu»", "\\uD800xu"),
            ("«\\uDC00\\u0041»", "\\uDC00A"),
            ("«\\uD800\\u0041»", "\\uD800A"),
            ("«\\uDC00\\uD800»", "\\uDC00\\uD800"),
        ] {
            let tokens = collect_tokens(Tokenizer::new(input)).unwrap();
            assert_eq!(tokens.len(), 4, "unexpected tokens for {input}: {tokens:?}");
            assert_eq!(tokens[0].kind, TokenKind::TemplateStart("«"));
            let TokenKind::TemplateText(ref text) = tokens[1].kind else {
                panic!("expected template text for {input}");
            };
            assert_eq!(text.as_wtf8().to_escaped_utf8(), expected, "{input}");
            assert_eq!(tokens[2].kind, TokenKind::TemplateEnd("»"));
            assert_eq!(tokens[3].kind, TokenKind::End);
        }
    }
}
