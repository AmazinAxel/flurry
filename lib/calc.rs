// Sums typed into the launcher: + - * / ^, brackets, 15%, sqrt, ln, log (base 10), pi, e.
// No sin or cos: whether they mean degrees can't be seen in the result.

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
    depth: u32,
    /// an operator, a bracket or a name was used: more than a plain number
    sum: bool,
}

/// The result as text, None if `text` isn't a whole sum (a plain number isn't one). A leading = is
/// fine: it keeps the first digit from matching an app or a tmux session.
pub fn eval(text: &str) -> Option<String> {
    let text = text.trim_start();
    let s: Vec<u8> = text.strip_prefix('=').unwrap_or(text).bytes().filter(|b| *b != b' ').map(|b| b.to_ascii_lowercase()).collect();
    let mut p = Parser { s: &s, at: 0, depth: 0, sum: false };
    let v = p.sum()?;
    (p.at == s.len() && p.sum && s.iter().any(u8::is_ascii_digit) && v.is_finite()).then(|| format(v))
}

/// 12 digits: what floating point adds past them (0.1+0.2) isn't part of the answer.
fn format(v: f64) -> String {
    // whole, and as exact as a float gets
    if v.fract() == 0.0 && v.abs() < 9e15 {
        return format!("{:.0}", v + 0.0); // (no -0)
    }
    let digits = 11 - v.abs().log10().floor() as i32;
    if !(0..=20).contains(&digits) {
        // tiny, or more than 12 digits before the point
        let (m, e) = format!("{v:.11e}").split_once('e').map(|(m, e)| (m.to_string(), e.to_string())).unwrap_or_default();
        return format!("{}e{e}", trim(&m));
    }
    trim(&format!("{v:.*}", digits as usize)).to_string()
}

fn trim(s: &str) -> &str {
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.') } else { s }
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.at).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        let hit = self.peek() == Some(c);
        if hit {
            self.at += 1;
            self.sum = true;
        }
        hit
    }

    fn sum(&mut self) -> Option<f64> {
        let mut v = self.product()?;
        loop {
            if self.eat(b'+') {
                v += self.product()?;
            } else if self.eat(b'-') {
                v -= self.product()?;
            } else {
                return Some(v);
            }
        }
    }

    fn product(&mut self) -> Option<f64> {
        let mut v = self.signed()?;
        loop {
            if self.eat(b'*') || self.eat(b'x') {
                v *= self.signed()?;
            } else if self.eat(b'/') {
                v /= self.signed()?;
            } else if self.peek().is_some_and(|c| c == b'(' || c.is_ascii_alphabetic()) {
                v *= self.power()?; // 2(3+4), 2pi
            } else {
                return Some(v);
            }
        }
    }

    /// The sign binds looser than a power: -2^2 is -4.
    fn signed(&mut self) -> Option<f64> {
        if self.peek() == Some(b'-') {
            self.at += 1; // (a negative number alone is no sum)
            self.enter()?;
            let v = self.signed()?;
            self.depth -= 1;
            return Some(-v);
        }
        self.power()
    }

    fn power(&mut self) -> Option<f64> {
        let mut v = self.atom()?;
        while self.eat(b'%') {
            v /= 100.0;
        }
        if self.eat(b'^') {
            self.enter()?;
            v = v.powf(self.signed()?);
            self.depth -= 1;
        }
        Some(v)
    }

    /// Each level is a few stack frames: a long run of brackets must not overflow the stack.
    fn enter(&mut self) -> Option<()> {
        self.depth += 1;
        (self.depth < 64).then_some(())
    }

    fn atom(&mut self) -> Option<f64> {
        if self.eat(b'(') {
            self.enter()?;
            let v = self.sum()?;
            self.depth -= 1;
            return self.eat(b')').then_some(v);
        }
        let from = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_alphabetic() && c != b'x') {
            self.at += 1;
        }
        let f: fn(f64) -> f64 = match &self.s[from..self.at] {
            b"" => return self.number(),
            b"pi" => return self.named(std::f64::consts::PI),
            b"e" => return self.named(std::f64::consts::E),
            b"sqrt" => f64::sqrt,
            b"ln" => f64::ln,
            b"log" => f64::log10,
            _ => return None,
        };
        (self.peek() == Some(b'(')).then(|| self.atom()).flatten().map(f)
    }

    fn named(&mut self, v: f64) -> Option<f64> {
        self.sum = true;
        Some(v)
    }

    /// 1250, 1,250, .5, 6.02e23. A comma elsewhere than before three digits is no number here.
    fn number(&mut self) -> Option<f64> {
        let digits = |p: &Self, at: usize| p.s[at..].iter().take_while(|c| c.is_ascii_digit()).count();
        let mut text = String::new();
        let take = |p: &mut Self, n: usize, text: &mut String| {
            text.extend(p.s[p.at..p.at + n].iter().map(|&b| b as char));
            p.at += n;
        };
        let n = digits(self, self.at);
        take(self, n, &mut text);
        while !text.is_empty() && self.peek() == Some(b',') {
            if digits(self, self.at + 1) != 3 {
                return None;
            }
            self.at += 1;
            take(self, 3, &mut text);
        }
        if self.peek() == Some(b'.') {
            let n = digits(self, self.at + 1);
            take(self, n + 1, &mut text);
        }
        if !text.bytes().any(|c| c.is_ascii_digit()) {
            return None;
        }
        // an exponent, not the number e
        if self.peek() == Some(b'e') {
            let sign = matches!(self.s.get(self.at + 1), Some(b'+' | b'-')) as usize;
            let n = digits(self, self.at + 1 + sign);
            // (2e-1 is 0.2 as everywhere else; 2e is twice e)
            if n > 0 {
                take(self, 1 + sign + n, &mut text);
            }
        }
        text.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::eval;

    #[test]
    fn sums() {
        for (text, want) in [
            ("2+2", "4"),
            ("= 1+1", "2"),
            ("12 * 3.5 - 1", "41"),
            ("2+3*4^2", "50"),
            ("2^3^2", "512"),
            ("-2^2", "-4"),
            ("2*-3", "-6"),
            ("2(3+4)", "14"),
            ("0.1+0.2", "0.3"),
            ("1/3", "0.333333333333"),
            ("15%*80", "12"),
            ("12x3", "36"),
            ("1,250*2", "2500"),
            ("sqrt(2)", "1.41421356237"),
            ("2pi", "6.28318530718"),
            ("log(1000)", "3"),
            ("ln(e^2)", "2"),
            ("6.02e23/2", "3.01e23"),
            ("1/8000000", "0.000000125"),
            ("1e-9*2", "0.000000002"),
            ("2^100", "1.26765060023e30"),
            ("999999999999*10", "9999999999990"),
            ("100000*100000", "10000000000"),
            ("5-5", "0"),
        ] {
            assert_eq!(eval(text).as_deref(), Some(want), "{text}");
        }
    }

    #[test]
    fn not_sums() {
        for text in ["", "5", "-5", "3.5", "7zip", "e", "pi", "exp", "files", "x", "2x", "2+", "(2", "2)", "1/0", "1,5*2", "sqrt2", "sqrt(", "1.2.3+1", "é+2", "2**3", "--", "=", "=5", "==1+1"] {
            assert_eq!(eval(text), None, "{text}");
        }
        assert_eq!(eval(&("(".repeat(5000) + "1" + &")".repeat(5000))), None);
        assert_eq!(eval(&("-".repeat(5000) + "1+1")), None);
    }
}
