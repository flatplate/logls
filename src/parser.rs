//! Hand-written lexer and recursive-descent parser.
//!
//! ```text
//! program   := statement*
//! statement := atom "."                       fact
//!            | atom ":-" literal ("," literal)* "."
//!            | "?-" atom "."                  query
//! literal   := ("!" | "not")? ("@"? atom) | term cmp term     cmp: = != < <= > >=
//! atom      := ident ("(" (term ("," term)*)? ")")?
//! term      := Variable | _ | ident | "string" | integer
//! ```
//!
//! `@name(...)` calls an external function (see the `function` module).
//! Variables start with an uppercase letter or `_`; `%` and `//` start comments.

use crate::ast::{Atom, CmpOp, Const, Literal, Program, Rule, Term};
use crate::error::Error;

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Ident(String),
    Var(String),
    Wildcard,
    Int(i64),
    Str(String),
    LParen,
    RParen,
    Comma,
    Dot,
    If,
    Query,
    Not,
    At,
    Cmp(CmpOp),
    Eof,
}

impl Tok {
    fn describe(&self) -> String {
        match self {
            Tok::Ident(s) => format!("identifier `{s}`"),
            Tok::Var(s) => format!("variable `{s}`"),
            Tok::Wildcard => "`_`".into(),
            Tok::Int(i) => format!("integer `{i}`"),
            Tok::Str(s) => format!("string {s:?}"),
            Tok::LParen => "`(`".into(),
            Tok::RParen => "`)`".into(),
            Tok::Comma => "`,`".into(),
            Tok::Dot => "`.`".into(),
            Tok::If => "`:-`".into(),
            Tok::Query => "`?-`".into(),
            Tok::Not => "negation".into(),
            Tok::At => "`@`".into(),
            Tok::Cmp(op) => format!("`{}`", op.symbol()),
            Tok::Eof => "end of input".into(),
        }
    }
}

#[derive(Clone, Copy)]
struct Pos {
    line: usize,
    col: usize,
}

fn error(pos: Pos, msg: impl Into<String>) -> Error {
    Error::Parse {
        line: pos.line,
        col: pos.col,
        msg: msg.into(),
    }
}

struct Lexer {
    chars: Vec<char>,
    i: usize,
    pos: Pos,
}

impl Lexer {
    fn peek(&self) -> Option<char> {
        self.peek_at(0)
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.chars.get(self.i + n).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.i += 1;
        if c == '\n' {
            self.pos.line += 1;
            self.pos.col = 1;
        } else {
            self.pos.col += 1;
        }
        Some(c)
    }

    fn skip_trivia(&mut self) {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.bump();
                }
                Some('%') => self.skip_line(),
                Some('/') if self.peek_at(1) == Some('/') => self.skip_line(),
                _ => return,
            }
        }
    }

    fn skip_line(&mut self) {
        while !matches!(self.peek(), None | Some('\n')) {
            self.bump();
        }
    }

    fn tokens(mut self) -> Result<Vec<(Tok, Pos)>, Error> {
        let mut out = Vec::new();
        loop {
            self.skip_trivia();
            let pos = self.pos;
            let Some(c) = self.peek() else {
                out.push((Tok::Eof, pos));
                return Ok(out);
            };
            let tok = match c {
                '!' | '<' | '>' if self.peek_at(1) == Some('=') => {
                    self.bump();
                    self.bump();
                    Tok::Cmp(match c {
                        '!' => CmpOp::Ne,
                        '<' => CmpOp::Le,
                        _ => CmpOp::Ge,
                    })
                }
                '<' | '>' | '=' => {
                    self.bump();
                    Tok::Cmp(match c {
                        '<' => CmpOp::Lt,
                        '>' => CmpOp::Gt,
                        _ => CmpOp::Eq,
                    })
                }
                '(' | ')' | ',' | '.' | '!' | '@' => {
                    self.bump();
                    match c {
                        '@' => Tok::At,
                        '(' => Tok::LParen,
                        ')' => Tok::RParen,
                        ',' => Tok::Comma,
                        '.' => Tok::Dot,
                        _ => Tok::Not,
                    }
                }
                ':' | '?' => {
                    self.bump();
                    if self.bump() != Some('-') {
                        return Err(error(pos, format!("expected `{c}-`")));
                    }
                    if c == ':' {
                        Tok::If
                    } else {
                        Tok::Query
                    }
                }
                '"' => self.string(pos)?,
                c if c.is_ascii_digit()
                    || (c == '-' && self.peek_at(1).is_some_and(|d| d.is_ascii_digit())) =>
                {
                    self.int(pos)?
                }
                c if c.is_alphabetic() || c == '_' => self.word(),
                c => return Err(error(pos, format!("unexpected character {c:?}"))),
            };
            out.push((tok, pos));
        }
    }

    fn string(&mut self, start: Pos) -> Result<Tok, Error> {
        self.bump(); // opening quote
        let mut s = String::new();
        loop {
            match self.bump() {
                None => return Err(error(start, "unterminated string")),
                Some('"') => return Ok(Tok::Str(s)),
                Some('\\') => match self.bump() {
                    Some('n') => s.push('\n'),
                    Some('t') => s.push('\t'),
                    Some(c @ ('"' | '\\')) => s.push(c),
                    other => return Err(error(self.pos, format!("bad escape sequence {other:?}"))),
                },
                Some(c) => s.push(c),
            }
        }
    }

    fn int(&mut self, start: Pos) -> Result<Tok, Error> {
        let mut s = String::new();
        if self.peek() == Some('-') {
            s.push('-');
            self.bump();
        }
        while let Some(c) = self.peek().filter(char::is_ascii_digit) {
            s.push(c);
            self.bump();
        }
        s.parse()
            .map(Tok::Int)
            .map_err(|_| error(start, format!("integer `{s}` out of range")))
    }

    fn word(&mut self) -> Tok {
        let mut s = String::new();
        while let Some(c) = self.peek().filter(|&c| c.is_alphanumeric() || c == '_') {
            s.push(c);
            self.bump();
        }
        let first = s.chars().next().unwrap();
        match s.as_str() {
            "_" => Tok::Wildcard,
            "not" => Tok::Not,
            _ if first.is_uppercase() || first == '_' => Tok::Var(s),
            _ => Tok::Ident(s),
        }
    }
}

struct Parser {
    toks: Vec<(Tok, Pos)>,
    i: usize,
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.toks[self.i].0
    }

    fn next(&mut self) -> (Tok, Pos) {
        let t = self.toks[self.i].clone();
        if self.i + 1 < self.toks.len() {
            self.i += 1;
        }
        t
    }

    fn eat(&mut self, tok: &Tok) -> bool {
        if self.peek() == tok {
            self.next();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, tok: Tok) -> Result<(), Error> {
        let (got, pos) = self.next();
        if got == tok {
            Ok(())
        } else {
            Err(error(
                pos,
                format!("expected {}, found {}", tok.describe(), got.describe()),
            ))
        }
    }

    fn program(&mut self, program: &mut Program) -> Result<(), Error> {
        while *self.peek() != Tok::Eof {
            if self.eat(&Tok::Query) {
                program.queries.push(self.atom()?);
            } else {
                let head = self.atom()?;
                let mut body = Vec::new();
                if self.eat(&Tok::If) {
                    loop {
                        body.push(self.literal()?);
                        if !self.eat(&Tok::Comma) {
                            break;
                        }
                    }
                }
                program.rules.push(Rule { head, body });
            }
            self.expect(Tok::Dot)?;
        }
        Ok(())
    }

    fn literal(&mut self) -> Result<Literal, Error> {
        let negated = self.eat(&Tok::Not);
        if self.eat(&Tok::At) {
            let Atom { pred, args } = self.atom()?;
            return Ok(Literal::Call {
                func: pred,
                args,
                negated,
            });
        }
        if negated {
            return Ok(Literal::neg(self.atom()?));
        }
        // An identifier starts an atom unless a comparison operator follows it
        // (`kind = function_declaration` vs `node(N)`).
        let starts_atom = matches!(self.peek(), Tok::Ident(_))
            && !matches!(self.toks.get(self.i + 1), Some((Tok::Cmp(_), _)));
        if starts_atom {
            return Ok(Literal::pos(self.atom()?));
        }
        let left = self.term()?;
        let (tok, pos) = self.next();
        let Tok::Cmp(op) = tok else {
            return Err(error(
                pos,
                format!("expected a comparison operator, found {}", tok.describe()),
            ));
        };
        Ok(Literal::cmp(left, op, self.term()?))
    }

    fn atom(&mut self) -> Result<Atom, Error> {
        let (tok, pos) = self.next();
        let Tok::Ident(pred) = tok else {
            return Err(error(
                pos,
                format!("expected a predicate name, found {}", tok.describe()),
            ));
        };
        let mut args = Vec::new();
        if self.eat(&Tok::LParen) && !self.eat(&Tok::RParen) {
            loop {
                args.push(self.term()?);
                match self.next() {
                    (Tok::Comma, _) => continue,
                    (Tok::RParen, _) => break,
                    (tok, pos) => {
                        return Err(error(
                            pos,
                            format!("expected `,` or `)`, found {}", tok.describe()),
                        ))
                    }
                }
            }
        }
        Ok(Atom { pred, args })
    }

    fn term(&mut self) -> Result<Term, Error> {
        match self.next() {
            (Tok::Var(v), _) => Ok(Term::Var(v)),
            (Tok::Wildcard, _) => Ok(Term::Wildcard),
            (Tok::Int(i), _) => Ok(Term::Const(Const::Int(i))),
            (Tok::Ident(s) | Tok::Str(s), _) => Ok(Term::Const(Const::Sym(s))),
            (tok, pos) => Err(error(
                pos,
                format!("expected a term, found {}", tok.describe()),
            )),
        }
    }
}

pub(crate) fn parse_into(src: &str, program: &mut Program) -> Result<(), Error> {
    let lexer = Lexer {
        chars: src.chars().collect(),
        i: 0,
        pos: Pos { line: 1, col: 1 },
    };
    let mut parser = Parser {
        toks: lexer.tokens()?,
        i: 0,
    };
    parser.program(program)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_display() {
        let src = r#"
            % comments are ignored
            edge(a, "B c"). edge(-3, 42).
            rain.
            path(X, Y) :- edge(X, Y).
            lonely(X) :- node(X), !edge(X, _), not edge(_, X). // trailing comment
            near(X, Y) :- p(X, Y), X < Y, X <= 3, Y > -1, Y >= X, X != Y, a = X.
            name(F, N) :- path(F), @rsplit(F, "/", _, N), !@concat("x", _, N).
            ?- path(a, X).
        "#;
        let program = Program::parse(src).unwrap();
        let printed = program.to_string();
        assert_eq!(
            printed,
            "edge(a, \"B c\").\nedge(-3, 42).\nrain.\npath(X, Y) :- edge(X, Y).\n\
             lonely(X) :- node(X), !edge(X, _), !edge(_, X).\n\
             near(X, Y) :- p(X, Y), X < Y, X <= 3, Y > -1, Y >= X, X != Y, a = X.\n\
             name(F, N) :- path(F), @rsplit(F, \"/\", _, N), !@concat(x, _, N).\n?- path(a, X).\n"
        );
        assert_eq!(Program::parse(&printed).unwrap().rules, program.rules);
    }

    #[test]
    fn reports_position() {
        let err = Program::parse("p(a).\nq(X) :- p(X)\nr(b).").unwrap_err();
        assert_eq!(
            err,
            Error::Parse {
                line: 3,
                col: 1,
                msg: "expected `.`, found identifier `r`".into()
            }
        );
    }
}
