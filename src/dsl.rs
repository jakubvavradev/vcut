//! Pipe DSL: lexer + recursive-descent parser (grammar in ARCHITECTURE.md).
//! Errors carry "line L:C" so an agent can fix the exact spot.
use crate::media::Res;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Unit {
    None,
    S,
    Ms,
    F,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Str(String),
    Num(f64, Unit),
    Ident(String),
    Range(Box<Val>, Box<Val>),
    Ramp(Box<Val>, Box<Val>),
    Chain(Vec<Call>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Arg {
    pub key: Option<String>,
    pub val: Val,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub name: String,
    pub args: Vec<Arg>,
    pub line: usize,
    pub col: usize,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Num(f64, Unit),
    Pipe,
    LParen,
    RParen,
    Comma,
    Colon,
    DotDot,
    Arrow,
    Eof,
}

fn show(t: &Tok) -> String {
    match t {
        Tok::Ident(s) => format!("'{s}'"),
        Tok::Str(s) => format!("\"{s}\""),
        Tok::Num(v, _) => format!("{v}"),
        Tok::Pipe => "'|'".into(),
        Tok::LParen => "'('".into(),
        Tok::RParen => "')'".into(),
        Tok::Comma => "','".into(),
        Tok::Colon => "':'".into(),
        Tok::DotDot => "'..'".into(),
        Tok::Arrow => "'->'".into(),
        Tok::Eof => "end of script".into(),
    }
}

fn lex(src: &str) -> Res<Vec<(Tok, usize, usize)>> {
    let cs: Vec<char> = src.chars().collect();
    let (mut i, mut line, mut ls) = (0usize, 1usize, 0usize);
    let mut out = vec![];
    while i < cs.len() {
        let c = cs[i];
        let col = i - ls + 1;
        let next = cs.get(i + 1).copied();
        let tok = match c {
            '\n' => {
                i += 1;
                line += 1;
                ls = i;
                continue;
            }
            c if c.is_whitespace() => {
                i += 1;
                continue;
            }
            '#' => {
                while i < cs.len() && cs[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '|' => {
                i += 1;
                Tok::Pipe
            }
            '(' => {
                i += 1;
                Tok::LParen
            }
            ')' => {
                i += 1;
                Tok::RParen
            }
            ',' => {
                i += 1;
                Tok::Comma
            }
            ':' => {
                i += 1;
                Tok::Colon
            }
            '.' if next == Some('.') => {
                i += 2;
                Tok::DotDot
            }
            '-' if next == Some('>') => {
                i += 2;
                Tok::Arrow
            }
            '"' => {
                let mut s = String::new();
                i += 1;
                loop {
                    match cs.get(i) {
                        None => return Err(format!("line {line}:{col}: unterminated string").into()),
                        Some('"') => {
                            i += 1;
                            break;
                        }
                        Some('\\') => {
                            s.push(match cs.get(i + 1) {
                                Some('n') => '\n',
                                Some(&c) => c,
                                None => '\\',
                            });
                            i += 2;
                        }
                        Some(&c) => {
                            if c == '\n' {
                                line += 1;
                                ls = i + 1;
                            }
                            s.push(c);
                            i += 1;
                        }
                    }
                }
                Tok::Str(s)
            }
            c if c.is_ascii_digit() || ((c == '-' || c == '.') && next.is_some_and(|d| d.is_ascii_digit())) => {
                let st = i;
                if c == '-' {
                    i += 1;
                }
                while i < cs.len() && cs[i].is_ascii_digit() {
                    i += 1;
                }
                if cs.get(i) == Some(&'.') && cs.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
                    i += 1;
                    while i < cs.len() && cs[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let v: f64 = cs[st..i]
                    .iter()
                    .collect::<String>()
                    .parse()
                    .map_err(|_| format!("line {line}:{col}: bad number"))?;
                let rest: String = cs[i..].iter().take(2).collect();
                let (unit, n) = if rest.starts_with("ms") {
                    (Unit::Ms, 2)
                } else if rest.starts_with('s') {
                    (Unit::S, 1)
                } else if rest.starts_with('f') {
                    (Unit::F, 1)
                } else if rest.starts_with('x') {
                    (Unit::None, 1)
                } else {
                    (Unit::None, 0)
                };
                i += n;
                if cs.get(i).is_some_and(|c| c.is_alphanumeric() || *c == '_') {
                    return Err(format!(
                        "line {line}:{col}: bad number suffix (units: 1.5s, 300ms, 12f, 1.2x; quote other values like \"1080x1920\")"
                    )
                    .into());
                }
                Tok::Num(v, unit)
            }
            c if c.is_alphabetic() || c == '_' => {
                let st = i;
                while i < cs.len() && (cs[i].is_alphanumeric() || cs[i] == '_') {
                    i += 1;
                }
                Tok::Ident(cs[st..i].iter().collect())
            }
            c => return Err(format!("line {line}:{col}: unexpected character '{c}'").into()),
        };
        out.push((tok, line, col));
    }
    out.push((Tok::Eof, line, i - ls + 1));
    Ok(out)
}

struct Parser {
    t: Vec<(Tok, usize, usize)>,
    i: usize,
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.t[self.i].0
    }
    fn peek2(&self) -> &Tok {
        &self.t[(self.i + 1).min(self.t.len() - 1)].0
    }
    fn err<T>(&self, m: &str) -> Res<T> {
        let (_, l, c) = &self.t[self.i];
        Err(format!("line {l}:{c}: {m}, found {}", show(self.peek())).into())
    }
    fn eat(&mut self, t: &Tok) -> bool {
        let hit = self.peek() == t;
        if hit {
            self.i += 1;
        }
        hit
    }

    fn chain(&mut self) -> Res<Vec<Call>> {
        let mut v = vec![self.call()?];
        while self.eat(&Tok::Pipe) {
            v.push(self.call()?);
        }
        Ok(v)
    }

    fn call(&mut self) -> Res<Call> {
        let (_, line, col) = self.t[self.i].clone();
        let Tok::Ident(name) = self.peek().clone() else {
            return self.err("expected an operation like clip(...)");
        };
        self.i += 1;
        if !self.eat(&Tok::LParen) {
            return self.err(&format!("expected '(' after {name}"));
        }
        let mut args = vec![];
        while !self.eat(&Tok::RParen) {
            if !args.is_empty() && !self.eat(&Tok::Comma) {
                return self.err(&format!("expected ',' or ')' in {name}(...)"));
            }
            if self.eat(&Tok::RParen) {
                break; // trailing comma
            }
            let key = match (self.peek().clone(), self.peek2()) {
                (Tok::Ident(k), Tok::Colon) => {
                    self.i += 2;
                    Some(k)
                }
                _ => None,
            };
            args.push(Arg { key, val: self.value()? });
        }
        Ok(Call { name, args, line, col })
    }

    fn value(&mut self) -> Res<Val> {
        let a = self.primary()?;
        if self.eat(&Tok::DotDot) {
            return Ok(Val::Range(Box::new(a), Box::new(self.primary()?)));
        }
        if self.eat(&Tok::Arrow) {
            return Ok(Val::Ramp(Box::new(a), Box::new(self.primary()?)));
        }
        Ok(a)
    }

    fn primary(&mut self) -> Res<Val> {
        match self.peek().clone() {
            Tok::Str(s) => {
                self.i += 1;
                Ok(Val::Str(s))
            }
            Tok::Num(v, u) => {
                self.i += 1;
                Ok(Val::Num(v, u))
            }
            Tok::Ident(s) => {
                if *self.peek2() == Tok::LParen {
                    Ok(Val::Chain(self.chain()?))
                } else {
                    self.i += 1;
                    Ok(Val::Ident(s))
                }
            }
            _ => self.err("expected a value (\"text\", 1.5s, 120..450, 1.0 -> 1.2, name or clip(...))"),
        }
    }
}

pub fn parse(src: &str) -> Res<Vec<Call>> {
    let mut p = Parser { t: lex(src)?, i: 0 };
    let c = p.chain()?;
    if *p.peek() != Tok::Eof {
        return p.err("expected '|' or end of script");
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_spec_example() {
        let src = r#"
            clip("input.mp4", frame: 120..450)   # first shot
              | speed(1.15)
              | fade_in(0.3s)
              | text("Key Insight", pos: bottom_center, font_size: 48, style: pill_dark, from: 0.5s, to: 3.0s)
              | overlay("logo.png", pos: top_right, scale: 0.15, opacity: 0.8)
              | zoom(1.0 -> 1.15, ease: ease_in_out)
              | concat(clip("input.mp4", frame: 890..1200) | crossfade(0.4s))
              | export("output.mp4", preset: fast)
        "#;
        let c = parse(src).unwrap();
        assert_eq!(c.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
                   ["clip", "speed", "fade_in", "text", "overlay", "zoom", "concat", "export"]);
        assert_eq!(c[0].args[1].key.as_deref(), Some("frame"));
        assert_eq!(c[0].args[1].val, Val::Range(Box::new(Val::Num(120.0, Unit::None)), Box::new(Val::Num(450.0, Unit::None))));
        assert_eq!(c[5].args[0].val, Val::Ramp(Box::new(Val::Num(1.0, Unit::None)), Box::new(Val::Num(1.15, Unit::None))));
        assert_eq!(c[2].args[0].val, Val::Num(0.3, Unit::S));
        let Val::Chain(inner) = &c[6].args[0].val else { panic!() };
        assert_eq!(inner[1].name, "crossfade");
        assert_eq!((c[3].line, c[3].col), (5, 17));
    }

    #[test]
    fn errors_point_at_the_spot() {
        let e = parse("clip(\"a.mp4\")\n  | text(\"hi\" pos: top)").unwrap_err().to_string();
        assert!(e.starts_with("line 2:15: expected ',' or ')'"), "{e}");
        let e = parse("clip(\"a\", t: 1.5q..2)").unwrap_err().to_string();
        assert!(e.contains("line 1:14: bad number suffix"), "{e}");
        assert!(parse("clip(\"a\") |").is_err());
        assert_eq!(parse("x(300ms, -40, 12f)").unwrap()[0].args[2].val, Val::Num(12.0, Unit::F));
    }
}
