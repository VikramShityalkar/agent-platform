//! `calculator`: a tiny arithmetic parser (numbers, `+ - * / % ^`, parentheses,
//! unary minus). No variables, no functions, no identifiers at all — anything
//! that is not math is rejected (doc 03 §6.3).

#[derive(Debug, PartialEq)]
pub struct CalcError(pub String);

const MAX_LEN: usize = 1000;
const MAX_DEPTH: usize = 64;

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
    depth: usize,
}

/// Evaluate an expression.
///
/// # Errors
/// [`CalcError`] for anything that isn't a well-formed arithmetic expression,
/// division by zero, or a non-finite result.
pub fn eval(expr: &str) -> Result<f64, CalcError> {
    if expr.len() > MAX_LEN {
        return Err(CalcError("expression too long".into()));
    }
    let mut p = Parser {
        s: expr.as_bytes(),
        pos: 0,
        depth: 0,
    };
    let v = p.expr()?;
    p.ws();
    if p.pos != p.s.len() {
        return Err(CalcError(format!(
            "unexpected character at position {}",
            p.pos
        )));
    }
    if v.is_finite() {
        Ok(v)
    } else {
        Err(CalcError("result is not a finite number".into()))
    }
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.pos < self.s.len() && self.s[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.s.get(self.pos).copied()
    }

    // expr := term (('+'|'-') term)*
    fn expr(&mut self) -> Result<f64, CalcError> {
        let mut v = self.term()?;
        while let Some(op @ (b'+' | b'-')) = self.peek() {
            self.pos += 1;
            let r = self.term()?;
            v = if op == b'+' { v + r } else { v - r };
        }
        Ok(v)
    }

    // term := unary (('*'|'/'|'%') unary)*
    fn term(&mut self) -> Result<f64, CalcError> {
        let mut v = self.unary()?;
        while let Some(op @ (b'*' | b'/' | b'%')) = self.peek() {
            self.pos += 1;
            let r = self.unary()?;
            if (op == b'/' || op == b'%') && r == 0.0 {
                return Err(CalcError("division by zero".into()));
            }
            v = match op {
                b'*' => v * r,
                b'/' => v / r,
                _ => v % r,
            };
        }
        Ok(v)
    }

    // unary := '-' unary | '+' unary | power      (so -2^2 = -(2^2))
    fn unary(&mut self) -> Result<f64, CalcError> {
        match self.peek() {
            Some(b'-') => {
                self.pos += 1;
                self.nested(Parser::unary).map(|v| -v)
            }
            Some(b'+') => {
                self.pos += 1;
                self.nested(Parser::unary)
            }
            _ => self.power(),
        }
    }

    // power := atom ('^' unary)?   (right-associative; 2^-1 allowed)
    fn power(&mut self) -> Result<f64, CalcError> {
        let base = self.atom()?;
        if self.peek() == Some(b'^') {
            self.pos += 1;
            let exp = self.nested(Parser::unary)?;
            return Ok(base.powf(exp));
        }
        Ok(base)
    }

    fn nested(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<f64, CalcError>,
    ) -> Result<f64, CalcError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(CalcError("expression nested too deeply".into()));
        }
        let v = f(self);
        self.depth -= 1;
        v
    }

    // atom := number | '(' expr ')'
    fn atom(&mut self) -> Result<f64, CalcError> {
        match self.peek() {
            Some(b'(') => {
                self.pos += 1;
                let v = self.nested(Parser::expr)?;
                if self.peek() != Some(b')') {
                    return Err(CalcError("missing ')'".into()));
                }
                self.pos += 1;
                Ok(v)
            }
            Some(c) if c.is_ascii_digit() || c == b'.' => {
                let start = self.pos;
                while self.pos < self.s.len()
                    && (self.s[self.pos].is_ascii_digit() || self.s[self.pos] == b'.')
                {
                    self.pos += 1;
                }
                // Optional exponent: 1e3, 2.5E-4
                if self.pos < self.s.len() && matches!(self.s[self.pos], b'e' | b'E') {
                    let save = self.pos;
                    self.pos += 1;
                    if self.pos < self.s.len() && matches!(self.s[self.pos], b'+' | b'-') {
                        self.pos += 1;
                    }
                    let digits = self.pos;
                    while self.pos < self.s.len() && self.s[self.pos].is_ascii_digit() {
                        self.pos += 1;
                    }
                    if self.pos == digits {
                        self.pos = save;
                    }
                }
                std::str::from_utf8(&self.s[start..self.pos])
                    .ok()
                    .and_then(|t| t.parse::<f64>().ok())
                    .ok_or_else(|| CalcError(format!("invalid number at position {start}")))
            }
            Some(_) => Err(CalcError(format!(
                "unexpected character at position {}",
                self.pos
            ))),
            None => Err(CalcError("unexpected end of expression".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arithmetic() {
        assert_eq!(eval("(2 + 3) * 4 / 5").unwrap(), 4.0);
        assert_eq!(eval("2 ^ 3 ^ 2").unwrap(), 512.0);
        assert_eq!(eval("-2 ^ 2").unwrap(), -4.0);
        assert_eq!(eval("2 ^ -1").unwrap(), 0.5);
        assert_eq!(eval("10 % 4").unwrap(), 2.0);
        assert_eq!(eval("1.5e3 + .5").unwrap(), 1500.5);
        assert_eq!(eval(" - - 3 ").unwrap(), 3.0);
    }

    #[test]
    fn rejects_non_math() {
        for bad in [
            "",
            "abc",
            "2 + x",
            "sqrt(4)",
            "1; drop table",
            "__import__('os')",
            "2 +",
            "(1",
            "1)",
            "1..2",
            "system(\"ls\")",
            "0x10",
            "1 2",
            "${HOME}",
            "e3",
        ] {
            assert!(eval(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn rejects_bad_results_and_abuse() {
        assert_eq!(eval("1/0").unwrap_err().0, "division by zero");
        assert!(eval("10 ^ 1000").is_err());
        assert!(eval(&"(".repeat(200)).is_err());
        assert!(
            eval(&format!("{}1", "-".repeat(500))).is_err(),
            "deep unary nesting is bounded"
        );
        assert!(eval(&"1+".repeat(600)).is_err(), "length is bounded");
    }
}
