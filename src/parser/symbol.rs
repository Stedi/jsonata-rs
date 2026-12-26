use crate::{Error, Result};

use super::ast::*;
use super::tokenizer::{Token, TokenKind};
use super::Parser;

pub trait Symbol {
    fn left_binding_power(&self) -> u32;
    fn null_denotation(&self, parser: &mut Parser) -> Result<Ast>;
    fn left_denotation(&self, parser: &mut Parser, left: Ast) -> Result<Ast>;
}

impl Symbol for Token {
    fn left_binding_power(&self) -> u32 {
        use TokenKind::*;
        match &self.kind {
            Bind => 10,
            QuestionMark => 20,
            Or => 25,
            And => 30,
            NotEqual | GreaterEqual | LessEqual | Apply | In | Equal | RightAngleBracket
            | LeftAngleBracket | Caret | Coalesce | Default => 40,
            Ampersand | Plus | Minus => 50,
            Asterisk | Descendent | ForwardSlash | PercentSign => 60,
            LeftBrace => 70,
            Period => 75,
            LeftBracket | LeftParen => 80,
            At | Hash => 80,
            _ => 0,
        }
    }

    fn null_denotation(&self, parser: &mut Parser) -> Result<Ast> {
        match self.kind {
            TokenKind::Null => Ok(Ast::new(AstKind::Null, self.char_index)),
            TokenKind::Bool(ref v) => Ok(Ast::new(AstKind::Bool(*v), self.char_index)),
            TokenKind::Str(ref v) => Ok(Ast::new(AstKind::String(v.clone()), self.char_index)),
            TokenKind::TemplateStart(open) => {
                let close = if open == "«" { "»" } else { ">>" };
                let mut parts = Vec::new();
                loop {
                    match parser.token().kind {
                        TokenKind::TemplateText(ref text) => {
                            parts.push(TemplatePart::Text(text.clone()));
                            parser.next_token()?;
                        }
                        TokenKind::LeftBrace => {
                            let brace_pos = parser.token().char_index;
                            parser.next_token()?;
                            if parser.token().kind != TokenKind::RightBrace {
                                let mut expr = parser.expression(0)?;
                                expr.char_index = brace_pos;
                                parts.push(TemplatePart::Expr(Box::new(expr)));
                            }
                            parser.expect(TokenKind::RightBrace)?;
                        }
                        TokenKind::TemplateEnd(_) => {
                            parser.next_token()?;
                            return Ok(Ast::new(AstKind::Template(parts), self.char_index));
                        }
                        TokenKind::End => {
                            return Err(Error::S0107UnterminatedTemplate(
                                parser.token().char_index,
                                close.to_string(),
                            ));
                        }
                        _ => {
                            return Err(Error::S0201SyntaxError(
                                parser.token().char_index,
                                parser.tokenizer.string_from_token(parser.token()),
                            ));
                        }
                    }
                }
            }
            TokenKind::Number(v) => Ok(Ast::new(AstKind::Number(v), self.char_index)),
            TokenKind::Regex(ref v) => Ok(Ast::new(AstKind::Regex(v.clone()), self.char_index)),
            TokenKind::Name(ref v) => Ok(Ast::new(AstKind::Name(v.clone()), self.char_index)),
            TokenKind::Var(ref v) => Ok(Ast::new(AstKind::Var(v.clone()), self.char_index)),
            TokenKind::And => Ok(Ast::new(
                AstKind::Name(String::from("and")),
                self.char_index,
            )),
            TokenKind::Or => Ok(Ast::new(AstKind::Name(String::from("or")), self.char_index)),
            TokenKind::In => Ok(Ast::new(AstKind::Name(String::from("in")), self.char_index)),
            TokenKind::Minus => Ok(Ast::new(
                AstKind::Unary(UnaryOp::Minus(Box::new(parser.expression(70)?))),
                self.char_index,
            )),
            TokenKind::Asterisk => Ok(Ast::new(AstKind::Wildcard, self.char_index)),
            TokenKind::Descendent => Ok(Ast::new(AstKind::Descendent, self.char_index)),
            TokenKind::PercentSign => Ok(Ast::new(AstKind::Parent(None), self.char_index)),

            // Block of expressions
            TokenKind::LeftParen => {
                let mut expressions = Vec::new();

                while parser.token().kind != TokenKind::RightParen {
                    expressions.push(parser.expression(0)?);
                    if parser.token().kind != TokenKind::SemiColon {
                        break;
                    }
                    parser.expect(TokenKind::SemiColon)?;
                }
                parser.expect(TokenKind::RightParen)?;

                Ok(Ast::new(AstKind::Block(expressions), self.char_index))
            }

            // Array constructor
            TokenKind::LeftBracket => {
                let mut expressions = Vec::new();

                if parser.token().kind != TokenKind::RightBracket {
                    loop {
                        let mut item = parser.expression(0)?;

                        if parser.token().kind == TokenKind::Range {
                            parser.expect(TokenKind::Range)?;
                            item = Ast::new(
                                AstKind::Binary(
                                    BinaryOp::Range,
                                    Box::new(item),
                                    Box::new(parser.expression(0)?),
                                ),
                                self.char_index,
                            )
                        }

                        expressions.push(item);

                        if parser.token().kind != TokenKind::Comma {
                            break;
                        }

                        parser.expect(TokenKind::Comma)?;
                    }
                }
                parser.expect(TokenKind::RightBracket)?;

                Ok(Ast::new(
                    AstKind::Unary(UnaryOp::ArrayConstructor(expressions)),
                    self.char_index,
                ))
            }

            // Object constructor
            TokenKind::LeftBrace => Ok(Ast::new(
                AstKind::Unary(UnaryOp::ObjectConstructor(parse_object(parser)?)),
                self.char_index,
            )),

            // Object transformer
            TokenKind::Pipe => {
                let pattern = Box::new(parser.expression(0)?);

                parser.expect(TokenKind::Pipe)?;

                let update = Box::new(parser.expression(0)?);

                let delete = if parser.token().kind == TokenKind::Comma {
                    parser.expect(TokenKind::Comma)?;
                    Some(Box::new(parser.expression(0)?))
                } else {
                    None
                };

                parser.expect(TokenKind::Pipe)?;

                Ok(Ast::new(
                    AstKind::Transform {
                        pattern,
                        update,
                        delete,
                    },
                    self.char_index,
                ))
            }

            TokenKind::End => Err(Error::S0207UnexpectedEnd(self.char_index)),

            _ => Err(Error::S0211InvalidUnary(
                self.char_index,
                self.kind.to_string(),
            )),
        }
    }

    fn left_denotation(&self, parser: &mut Parser, mut left: Ast) -> Result<Ast> {
        macro_rules! binary {
            ($n:tt) => {
                Ok(Ast::new(
                    AstKind::Binary(
                        BinaryOp::$n,
                        Box::new(left),
                        Box::new(parser.expression(self.left_binding_power())?),
                    ),
                    self.char_index,
                ))
            };
        }

        match self.kind {
            TokenKind::Period => binary!(Map),
            TokenKind::Plus => binary!(Add),
            TokenKind::Minus => binary!(Subtract),
            TokenKind::Asterisk => binary!(Multiply),
            TokenKind::ForwardSlash => binary!(Divide),
            TokenKind::PercentSign => binary!(Modulus),
            TokenKind::Equal => binary!(Equal),
            TokenKind::LeftAngleBracket => binary!(LessThan),
            TokenKind::RightAngleBracket => binary!(GreaterThan),
            TokenKind::NotEqual => binary!(NotEqual),
            TokenKind::LessEqual => binary!(LessThanEqual),
            TokenKind::GreaterEqual => binary!(GreaterThanEqual),
            TokenKind::Ampersand => binary!(Concat),
            TokenKind::And => binary!(And),
            TokenKind::Or => binary!(Or),
            TokenKind::In => binary!(In),
            TokenKind::Apply => binary!(Apply),
            TokenKind::Coalesce => Ok(Ast::new(
                AstKind::Binary(
                    BinaryOp::Coalesce,
                    Box::new(left),
                    Box::new(parser.expression(0)?),
                ),
                self.char_index,
            )),
            TokenKind::Default => Ok(Ast::new(
                AstKind::Binary(
                    BinaryOp::Default,
                    Box::new(left),
                    Box::new(parser.expression(0)?),
                ),
                self.char_index,
            )),

            // Function calls or lambda definitions
            TokenKind::LeftParen => {
                let mut args = Vec::new();
                let mut is_partial = false;
                let mut is_lambda = false;

                if parser.token().kind != TokenKind::RightParen {
                    loop {
                        match parser.token().kind {
                            TokenKind::QuestionMark => {
                                is_partial = true;
                                args.push(Ast::new(AstKind::PartialArg, parser.token().char_index));
                                parser.expect(TokenKind::QuestionMark)?;
                            }
                            _ => {
                                args.push(parser.expression(0)?);
                            }
                        }
                        if parser.token().kind != TokenKind::Comma {
                            break;
                        }
                        parser.expect(TokenKind::Comma)?;
                    }
                }
                parser.expect(TokenKind::RightParen)?;

                let name = match left.kind {
                    AstKind::Name(ref name) => {
                        // If the name of the function is 'function' or λ, then this is a function definition (lambda function)
                        if name == "function" || name == "λ" {
                            is_lambda = true;

                            // All of the args must be Variable nodes
                            for arg in &args {
                                if !matches!(arg.kind, AstKind::Var(..)) {
                                    return Err(Error::S0208InvalidFunctionParam(
                                        arg.char_index,
                                        invalid_param_token(&arg.kind),
                                    ));
                                }
                            }
                        }
                        name.clone()
                    }
                    AstKind::Var(ref name) => name.clone(),
                    AstKind::String(ref text) => text.to_string_lossy().into_owned(),
                    AstKind::Number(n) => n.to_string(),
                    AstKind::Bool(b) => b.to_string(),
                    _ => String::new(),
                };

                let func: Ast;

                if is_lambda {
                    let signature = if parser.token().kind == TokenKind::LeftAngleBracket {
                        let sig_pos = parser.token().char_index;
                        let mut depth = 1usize;
                        let mut sig = String::from("<");
                        while depth > 0
                            && parser.token().kind != TokenKind::LeftBrace
                            && parser.token().kind != TokenKind::End
                        {
                            parser.next_token()?;
                            match parser.token().kind {
                                TokenKind::RightAngleBracket => depth -= 1,
                                TokenKind::LeftAngleBracket => depth += 1,
                                _ => {}
                            }
                            sig.push_str(&parser.token().kind.to_string());
                        }
                        parser.expect(TokenKind::RightAngleBracket)?;
                        Some(Box::new(Signature::parse(&sig, sig_pos)?))
                    } else {
                        None
                    };
                    parser.expect(TokenKind::LeftBrace)?;
                    let body = Box::new(parser.expression(0)?);
                    func = Ast::new(
                        AstKind::Lambda(Box::new(LambdaAst {
                            name,
                            args,
                            body,
                            signature,
                            thunk: false,
                        })),
                        self.char_index,
                    );
                    parser.expect(TokenKind::RightBrace)?;
                } else {
                    func = Ast::new(
                        AstKind::Function(Box::new(FunctionAst {
                            name,
                            proc: Box::new(left),
                            args,
                            is_partial,
                        })),
                        self.char_index,
                    );
                }

                Ok(func)
            }

            // Variable assignment
            TokenKind::Bind => {
                let AstKind::Var(ref name) = left.kind else {
                    return Err(Error::S0212ExpectedVarLeft(left.char_index));
                };
                let mut right = parser.expression(self.left_binding_power() - 1)?;
                if let AstKind::Lambda(ref mut lambda) = right.kind {
                    lambda.name.clone_from(name);
                }

                Ok(Ast::new(
                    AstKind::Binary(BinaryOp::Bind, Box::new(left), Box::new(right)),
                    self.char_index,
                ))
            }

            // Order by expression
            TokenKind::Caret => {
                let mut terms = Vec::new();

                parser.expect(TokenKind::LeftParen)?;
                loop {
                    let mut descending = false;
                    if parser.token().kind == TokenKind::LeftAngleBracket {
                        parser.expect(TokenKind::LeftAngleBracket)?;
                    } else if parser.token().kind == TokenKind::RightAngleBracket {
                        parser.expect(TokenKind::RightAngleBracket)?;
                        descending = true;
                    }

                    terms.push((parser.expression(0)?, descending));

                    if parser.token().kind != TokenKind::Comma {
                        break;
                    }
                    parser.expect(TokenKind::Comma)?;
                }
                parser.expect(TokenKind::RightParen)?;

                Ok(Ast::new(
                    AstKind::OrderBy(Box::new(left), terms),
                    self.char_index,
                ))
            }

            // Context variable bind
            TokenKind::At => {
                let rhs = parser.expression(self.left_binding_power())?;

                if !matches!(rhs.kind, AstKind::Var(..)) {
                    return Err(Error::S0214ExpectedVarRight(
                        rhs.char_index,
                        "@".to_string(),
                    ));
                }

                Ok(Ast::new(
                    AstKind::Binary(BinaryOp::FocusBind, Box::new(left), Box::new(rhs)),
                    self.char_index,
                ))
            }

            // Positional variable bind
            TokenKind::Hash => {
                let rhs = parser.expression(self.left_binding_power())?;

                if !matches!(rhs.kind, AstKind::Var(..)) {
                    return Err(Error::S0214ExpectedVarRight(
                        rhs.char_index,
                        "#".to_string(),
                    ));
                }

                Ok(Ast::new(
                    AstKind::Binary(BinaryOp::IndexBind, Box::new(left), Box::new(rhs)),
                    self.char_index,
                ))
            }

            // Ternary conditional
            TokenKind::QuestionMark => {
                let truthy = Box::new(parser.expression(0)?);

                let falsy = if parser.token().kind == TokenKind::Colon {
                    parser.expect(TokenKind::Colon)?;
                    Some(Box::new(parser.expression(0)?))
                } else {
                    None
                };

                Ok(Ast::new(
                    AstKind::Ternary {
                        cond: Box::new(left),
                        truthy,
                        falsy,
                    },
                    self.char_index,
                ))
            }

            // Object group by
            TokenKind::LeftBrace => Ok(Ast::new(
                AstKind::GroupBy(Box::new(left), parse_object(parser)?),
                self.char_index,
            )),

            // Array predicate or index
            TokenKind::LeftBracket => {
                if parser.token().kind == TokenKind::RightBracket {
                    // Empty predicate means maintain singleton arrays in the output

                    let mut step = &mut left;

                    // Walk back through left hand sides to find something that's not an array
                    // predicate
                    while let AstKind::Binary(BinaryOp::Predicate, ref mut left, ..) = step.kind {
                        step = left
                    }

                    step.keep_array = true;

                    parser.expect(TokenKind::RightBracket)?;

                    Ok(left)
                } else {
                    let rhs = parser.expression(0)?;
                    parser.expect(TokenKind::RightBracket)?;
                    Ok(Ast::new(
                        AstKind::Binary(BinaryOp::Predicate, Box::new(left), Box::new(rhs)),
                        self.char_index,
                    ))
                }
            }

            _ => Err(Error::S0201SyntaxError(
                self.char_index,
                parser.tokenizer.string_from_token(self),
            )),
        }
    }
}

fn invalid_param_token(kind: &AstKind) -> String {
    match kind {
        AstKind::Null => "null".to_string(),
        AstKind::Bool(v) => v.to_string(),
        AstKind::String(s) => format!("\"{s}\""),
        AstKind::Number(n) => n.to_string(),
        AstKind::Regex(r) => format!("/{}/", r.as_pattern()),
        AstKind::Name(s) => s.clone(),
        AstKind::Var(s) => format!("${s}"),
        AstKind::Unary(UnaryOp::Minus(_)) => "-".to_string(),
        AstKind::Unary(UnaryOp::ArrayConstructor(_)) => "[".to_string(),
        AstKind::Unary(UnaryOp::ObjectConstructor(_)) | AstKind::GroupBy(..) => "{".to_string(),
        AstKind::Binary(op, ..) => op.to_string(),
        AstKind::OrderBy(..) => "^".to_string(),
        AstKind::Block(..) | AstKind::Function(..) | AstKind::Lambda(..) => "(".to_string(),
        AstKind::Wildcard => "*".to_string(),
        AstKind::Descendent => "**".to_string(),
        AstKind::Parent(_) => "%".to_string(),
        AstKind::PartialArg | AstKind::Ternary { .. } => "?".to_string(),
        AstKind::Transform { .. } => "|".to_string(),
        AstKind::Empty
        | AstKind::Template(_)
        | AstKind::Path(_)
        | AstKind::Filter(_)
        | AstKind::Sort(_)
        | AstKind::Index(_) => String::new(),
    }
}

/// Parses an object definition.
fn parse_object(parser: &mut Parser) -> Result<Object> {
    let mut object: Object = Vec::new();
    if parser.token().kind != TokenKind::RightBrace {
        loop {
            let key = parser.expression(0)?;
            parser.expect(TokenKind::Colon)?;
            let value = parser.expression(0)?;
            object.push((key, value));
            if parser.token().kind != TokenKind::Comma {
                break;
            }
            parser.expect(TokenKind::Comma)?;
        }
    }
    parser.expect(TokenKind::RightBrace)?;
    Ok(object)
}

#[cfg(test)]
mod tests {
    use super::{AstKind, BinaryOp};
    use crate::{Error, Expression};

    #[test]
    fn unterminated_template_reports_expected_closing_delimiter() {
        let err = Expression::parse("«unterminated").unwrap_err();
        assert_eq!(err.code(), "S0107");
        assert!(
            matches!(&err, Error::S0107UnterminatedTemplate(_, close) if close == "»"),
            "expected closing delimiter `»`, got {err:?}"
        );
        assert!(err.to_string().contains("`»`"), "got: {err}");

        let err = Expression::parse("<<unterminated").unwrap_err();
        assert_eq!(err.code(), "S0107");
        assert!(
            matches!(&err, Error::S0107UnterminatedTemplate(_, close) if close == ">>"),
            "expected closing delimiter `>>`, got {err:?}"
        );
        assert!(err.to_string().contains("`>>`"), "got: {err}");

        let err = Expression::parse("«bad } brace»").unwrap_err();
        assert_eq!(err.code(), "S0108");
        assert!(matches!(err, Error::S0108UnescapedTemplateBrace(_)));
        assert!(err.to_string().contains("`}`"), "got: {err}");
    }

    #[test]
    fn coalesce_and_default_parse_rhs_with_binding_power_zero() {
        type AstCheck = fn(&AstKind) -> bool;
        let rhs_cases: [(&str, AstCheck); 9] = [
            ("b and c", |k| {
                matches!(k, AstKind::Binary(BinaryOp::And, _, _))
            }),
            ("b or c", |k| {
                matches!(k, AstKind::Binary(BinaryOp::Or, _, _))
            }),
            ("b ?: c", |k| {
                matches!(k, AstKind::Binary(BinaryOp::Default, _, _))
            }),
            ("b ?? c", |k| {
                matches!(k, AstKind::Binary(BinaryOp::Coalesce, _, _))
            }),
            ("b ? c : d", |k| matches!(k, AstKind::Ternary { .. })),
            ("b ~> $string()", |k| {
                matches!(k, AstKind::Binary(BinaryOp::Apply, _, _))
            }),
            ("b & c", |k| {
                matches!(k, AstKind::Binary(BinaryOp::Concat, _, _))
            }),
            ("b + c", |k| {
                matches!(k, AstKind::Binary(BinaryOp::Add, _, _))
            }),
            ("$x := c", |k| {
                matches!(k, AstKind::Binary(BinaryOp::Bind, _, _))
            }),
        ];

        for (op_str, expected_op) in [("??", BinaryOp::Coalesce), ("?:", BinaryOp::Default)] {
            for (rhs_src, expected_rhs) in rhs_cases {
                let expr = format!("a {op_str} {rhs_src}");
                let parsed = Expression::parse(&expr).unwrap();
                match &parsed.ast().kind {
                    AstKind::Binary(op, _, rhs) => {
                        assert_eq!(*op, expected_op, "unexpected root op for `{expr}`");
                        assert!(
                            expected_rhs(&rhs.kind),
                            "expected `{rhs_src}` inside RHS for `{expr}`, got {:?}",
                            rhs.kind
                        );
                    }
                    other => panic!("expected binary {expected_op:?} for `{expr}`, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn coalesce_and_default_rhs_precedence_evaluation() {
        let data = r#"{"a":1,"b":2,"f":false,"z":0,"s":"hi"}"#;
        let cases = [
            ("a ?? b and false", "1"),
            ("missing ?? f and true", "false"),
            ("a ?? false or true", "1"),
            ("f ?? a ?: b", "false"),
            ("missing ?? f ?: b", "2"),
            ("a ?? b ?? 99", "1"),
            ("a ?? false ? 10 : 20", "1"),
            ("missing ?? false ? 10 : 20", "20"),
            ("a ?? b ~> $string()", "1"),
            ("missing ?? b ~> $string()", "\"2\""),
            ("a ?? s & \"!\"", "1"),
            ("missing ?? s & \"!\"", "\"hi!\""),
            ("a ?? b + 3", "1"),
            ("missing ?? b + 3", "5"),
            ("a ?: b and false", "1"),
            ("f ?: true and false", "false"),
            ("a ?: false or true", "1"),
            ("a ?: f ?: b", "1"),
            ("f ?: z ?: b", "2"),
            ("a ?: f ?? b", "1"),
            ("f ?: missing ?? b", "2"),
            ("a ?: false ? 10 : 20", "1"),
            ("f ?: true ? 10 : 20", "10"),
            ("a ?: b ~> $string()", "1"),
            ("f ?: b ~> $string()", "\"2\""),
            ("a ?: s & \"!\"", "1"),
            ("f ?: s & \"!\"", "\"hi!\""),
            ("a ?: b + 3", "1"),
            ("f ?: b + 3", "5"),
            ("($x := 0; 1 ?? $x := 2; $x)", "0"),
            ("($x := 0; 1 ?: $x := 2; $x)", "0"),
            ("false and missing ?? true", "false"),
            ("true or f ?: false", "true"),
        ];

        for (expr, expected) in cases {
            let compiled = Expression::parse(expr).unwrap();
            let result = compiled.evaluate_json(data).unwrap();
            assert_eq!(result.as_deref(), Some(expected), "expr: `{expr}`");
        }
    }
}
