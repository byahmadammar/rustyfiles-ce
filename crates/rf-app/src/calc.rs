//! Simple arithmetic typed into the quick search: `+ - * /`, parentheses, decimals with a dot or a comma. Pure: nothing leaves the
//! machine.

/// A query longer than this is not a sum (it also bounds how deep the parentheses can go).
const MAX_CHARS: usize = 100;

/// The answer to `query` when it is a calculation, written with a comma if the query used one. `None` for everything else, a number
/// on its own included, and for what has no answer worth showing (a division by zero, a number too large to be exact).
pub fn answer(query: &str) -> Option<String> {
    let query = query.trim();
    if query.len() > MAX_CHARS
        || !query
            .bytes()
            .all(|b| b.is_ascii_digit() || b" .,+-*/()".contains(&b))
    {
        return None;
    }
    let mut p = Parser {
        rest: query.as_bytes(),
        operations: 0,
    };
    let v = p.sum()?;
    if p.peek().is_some() || p.operations == 0 {
        return None;
    }
    write(v, query.contains(','))
}

struct Parser<'a> {
    rest: &'a [u8],
    /// Operators between two values (a sign is not one): without any there is nothing to calculate.
    operations: u32,
}

impl Parser<'_> {
    /// The next character that is not a space.
    fn peek(&mut self) -> Option<u8> {
        while let [b' ', rest @ ..] = self.rest {
            self.rest = rest;
        }
        self.rest.first().copied()
    }

    fn take(&mut self) {
        self.rest = &self.rest[1..];
    }

    fn sum(&mut self) -> Option<f64> {
        let mut v = self.product()?;
        while let Some(op @ (b'+' | b'-')) = self.peek() {
            self.take();
            self.operations += 1;
            let mut w = self.product()?;
            if op == b'-' {
                w = -w;
            }
            let r = v + w;
            // what is left of two numbers that cancel out is rounding ("0.1+0.2-0.3" is 0)
            v = if r.abs() < 1e-12 * v.abs().max(w.abs()) {
                0.0
            } else {
                r
            };
        }
        Some(v)
    }

    fn product(&mut self) -> Option<f64> {
        let mut v = self.value()?;
        while let Some(op @ (b'*' | b'/')) = self.peek() {
            self.take();
            self.operations += 1;
            let w = self.value()?;
            if op == b'*' {
                v *= w;
            } else if w == 0.0 {
                return None;
            } else {
                v /= w;
            }
        }
        Some(v)
    }

    /// A number or a sum in parentheses, with any signs before it.
    fn value(&mut self) -> Option<f64> {
        match self.peek()? {
            b'+' => {
                self.take();
                self.value()
            }
            b'-' => {
                self.take();
                self.value().map(|v| -v)
            }
            b'(' => {
                self.take();
                let v = self.sum()?;
                if self.peek() != Some(b')') {
                    return None;
                }
                self.take();
                Some(v)
            }
            _ => {
                let len = self
                    .rest
                    .iter()
                    .take_while(|b| b.is_ascii_digit() || matches!(b, b'.' | b','))
                    .count();
                let (number, rest) = self.rest.split_at(len);
                self.rest = rest;
                // a second separator ("1.000,5") does not parse: what was meant is not guessed
                std::str::from_utf8(number)
                    .ok()?
                    .replace(',', ".")
                    .parse()
                    .ok()
            }
        }
    }
}

/// Twelve significant digits without trailing zeros (whole numbers in full).
fn write(v: f64, comma: bool) -> Option<String> {
    if !v.is_finite() || v.abs() >= 1e15 {
        return None;
    }
    if v == 0.0 {
        return Some("0".to_string());
    }
    let decimals = (11 - v.abs().log10().floor() as i32).clamp(0, 30) as usize;
    let mut s = format!("{v:.decimals$}");
    if s.contains('.') {
        s.truncate(s.trim_end_matches('0').trim_end_matches('.').len());
    }
    Some(if comma { s.replace('.', ",") } else { s })
}

#[cfg(test)]
mod tests {
    use super::answer;

    #[test]
    fn calculations() {
        for (query, expected) in [
            ("2+2*3", "8"),
            ("(2+2)*3", "12"),
            (" 10 / 4 ", "2.5"),
            ("10-2-3", "5"),
            ("100/10/5", "2"),
            ("-3+5", "2"),
            ("2*-3", "-6"),
            ("2--3", "5"),
            ("((1+2))*(3+4)", "21"),
            ("1,5+1", "2,5"),
            (".5+1", "1.5"),
            ("0.1+0.2", "0.3"),
            ("0.1+0.2-0.3", "0"),
            ("5-5", "0"),
            ("1/3", "0.333333333333"),
            ("100000*100000", "10000000000"),
            ("1/10000000", "0.0000001"),
        ] {
            assert_eq!(answer(query).as_deref(), Some(expected), "{query}");
        }
    }

    #[test]
    fn what_is_not_a_calculation_has_no_answer() {
        for query in [
            "",
            "42",
            "-5",
            "(5)",
            "3,5",
            "2+",
            "*2",
            "(2+3",
            "2+3)",
            "()",
            "2 3",
            "2(3)",
            "2**3",
            "1.000,5+1",
            "1/0",
            "1/(1-1)",
            "10000000000*10000000",
            "notepad",
            "7-zip",
            "*.psd",
        ] {
            assert_eq!(answer(query), None, "{query}");
        }
        assert_eq!(answer(&"(".repeat(10_000)), None);
    }
}
