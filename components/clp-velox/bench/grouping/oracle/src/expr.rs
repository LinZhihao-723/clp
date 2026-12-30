//! Filters of the oracle: comparisons of a field with a literal, `LIKE`, `IS [NOT] NULL`, `AND`,
//! `OR`, `NOT` and parentheses, with the three-valued logic of SQL. A comparison between values of
//! different types is NULL.

#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Missing,
    Null,
    Bool(bool),
    Int(i128),
    Float(f64),
    Str(Box<str>),
    Nested,
}

impl Val {
    /// Milliseconds since the epoch of a timestamp such as `2023-03-21T23:34:54.576-04:00`.
    pub fn epoch_ms(&self) -> Option<i64> {
        let Self::Str(s) = self else { return None };
        let b = s.as_bytes();
        if b.len() != 29 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[19] != b'.' {
            return None;
        }
        let num = |from: usize, to: usize| s.get(from..to)?.parse::<i64>().ok();
        let (y, m, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
        let (hour, min, sec, ms) = (num(11, 13)?, num(14, 16)?, num(17, 19)?, num(20, 23)?);
        let sign = match b[23] {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let offset = sign * (num(24, 26)? * 60 + num(27, 29)?);
        // Days since 1970-01-01 in the proleptic Gregorian calendar, with years starting in March.
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
        let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
        Some((((days * 24 + hour) * 60 + min - offset) * 60 + sec) * 1000 + ms)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug)]
pub enum Expr {
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Cmp { slot: usize, is_time: bool, op: Op, value: Val },
    Like(usize, String),
    IsNull(usize),
}

impl Expr {
    pub fn eval(&self, row: &[(u64, Val)]) -> Option<bool> {
        match self {
            Self::And(a, b) => match (a.eval(row), b.eval(row)) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            },
            Self::Or(a, b) => match (a.eval(row), b.eval(row)) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            },
            Self::Not(a) => a.eval(row).map(|v| !v),
            Self::Cmp { slot, is_time, op, value } => {
                let field = &row[*slot].1;
                let ordering = if *is_time {
                    let Val::Int(b) = value else { return None };
                    i128::from(field.epoch_ms()?).partial_cmp(b)
                } else {
                    match (field, value) {
                        (Val::Int(a), Val::Int(b)) => a.partial_cmp(b),
                        (Val::Int(a), Val::Float(b)) => (*a as f64).partial_cmp(b),
                        (Val::Float(a), Val::Int(b)) => a.partial_cmp(&(*b as f64)),
                        (Val::Float(a), Val::Float(b)) => a.partial_cmp(b),
                        (Val::Bool(a), Val::Bool(b)) => a.partial_cmp(b),
                        (Val::Str(a), Val::Str(b)) => a.partial_cmp(b),
                        _ => None,
                    }
                }?;
                Some(match op {
                    Op::Eq => ordering.is_eq(),
                    Op::Ne => ordering.is_ne(),
                    Op::Lt => ordering.is_lt(),
                    Op::Le => ordering.is_le(),
                    Op::Gt => ordering.is_gt(),
                    Op::Ge => ordering.is_ge(),
                })
            }
            Self::Like(slot, pattern) => match &row[*slot].1 {
                Val::Str(s) => Some(like(s, pattern)),
                _ => None,
            },
            Self::IsNull(slot) => Some(matches!(row[*slot].1, Val::Missing | Val::Null)),
        }
    }
}

/// `%` stands for any text. `_` is an ordinary character.
fn like(text: &str, pattern: &str) -> bool {
    let parts: Vec<_> = pattern.split('%').collect();
    if parts.len() == 1 {
        return text == pattern;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if text.len() < first.len() + last.len() || !text.starts_with(first) || !text.ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    parts[1..parts.len() - 1].iter().all(|part| match rest.find(part) {
        Some(i) => {
            rest = &rest[i + part.len()..];
            true
        }
        None => false,
    })
}

struct Parser<'a> {
    tokens: Vec<String>,
    next: usize,
    slot: &'a mut dyn FnMut(&str) -> usize,
}

pub fn parse(text: &str, slot: &mut dyn FnMut(&str) -> usize) -> Result<Expr, String> {
    let mut parser = Parser { tokens: tokenize(text)?, next: 0, slot };
    let expr = parser.or()?;
    match parser.peek() {
        "" => Ok(expr),
        rest => Err(format!("unexpected {rest}")),
    }
}

fn tokenize(text: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let mut token = c.to_string();
        match c {
            c if c.is_whitespace() => continue,
            '(' | ')' => {}
            '\'' => loop {
                match chars.next() {
                    Some('\'') => break,
                    Some(c) => token.push(c),
                    None => return Err("open string".to_owned()),
                }
            },
            '=' | '!' | '<' | '>' => {
                if let Some(c) = chars.next_if_eq(&'=') {
                    token.push(c);
                }
            }
            _ => {
                while let Some(c) = chars.next_if(|c| !c.is_whitespace() && !"()'=!<>".contains(*c)) {
                    token.push(c);
                }
            }
        }
        tokens.push(token);
    }
    Ok(tokens)
}

impl Parser<'_> {
    fn peek(&self) -> &str {
        self.tokens.get(self.next).map_or("", String::as_str)
    }

    fn take(&mut self) -> String {
        self.next += 1;
        self.tokens.get(self.next - 1).cloned().unwrap_or_default()
    }

    fn accept(&mut self, token: &str) -> bool {
        let found = self.peek() == token;
        self.next += usize::from(found);
        found
    }

    fn or(&mut self) -> Result<Expr, String> {
        let mut left = self.and()?;
        while self.accept("OR") {
            left = Expr::Or(left.into(), self.and()?.into());
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Expr, String> {
        let mut left = self.leaf()?;
        while self.accept("AND") {
            left = Expr::And(left.into(), self.leaf()?.into());
        }
        Ok(left)
    }

    fn leaf(&mut self) -> Result<Expr, String> {
        if self.accept("NOT") {
            return Ok(Expr::Not(self.leaf()?.into()));
        }
        if self.accept("(") {
            let inner = self.or()?;
            return if self.accept(")") { Ok(inner) } else { Err("missing )".to_owned()) };
        }
        let name = self.take();
        let path = name.trim_start_matches('@');
        let slot = (self.slot)(path);
        let op = match self.take().as_str() {
            "=" => Op::Eq,
            "!=" => Op::Ne,
            "<" => Op::Lt,
            "<=" => Op::Le,
            ">" => Op::Gt,
            ">=" => Op::Ge,
            "LIKE" => {
                let pattern = self.take();
                let pattern = pattern.strip_prefix('\'').ok_or("LIKE needs a string")?;
                return Ok(Expr::Like(slot, pattern.to_owned()));
            }
            "IS" => {
                let not = self.accept("NOT");
                if !self.accept("NULL") {
                    return Err("IS needs NULL".to_owned());
                }
                let is_null = Expr::IsNull(slot);
                return Ok(if not { Expr::Not(is_null.into()) } else { is_null });
            }
            other => return Err(format!("unknown operator {other}")),
        };
        let literal = self.take();
        let value = if let Some(s) = literal.strip_prefix('\'') {
            Val::Str(s.into())
        } else if let Ok(v) = literal.parse::<i128>() {
            Val::Int(v)
        } else if let Ok(v) = literal.parse::<f64>() {
            Val::Float(v)
        } else if let Ok(v) = literal.parse::<bool>() {
            Val::Bool(v)
        } else {
            return Err(format!("bad literal {literal}"));
        };
        Ok(Expr::Cmp { slot, is_time: path != name, op, value })
    }
}
