// Minimal JSON (sway IPC replies, bluetooth-order.json).

use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Default)]
pub enum Json {
    #[default]
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(BTreeMap<String, Json>),
}

impl Json {
    pub fn get(&self, k: &str) -> &Json {
        static NULL: Json = Json::Null;
        match self {
            Json::Obj(m) => m.get(k).unwrap_or(&NULL),
            _ => &NULL,
        }
    }
    pub fn arr(&self) -> &[Json] {
        match self {
            Json::Arr(a) => a,
            _ => &[],
        }
    }
    pub fn str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn num(&self) -> Option<f64> {
        match self {
            Json::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn int(&self) -> Option<i64> {
        self.num().map(|n| n as i64)
    }
    pub fn bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

pub fn parse(s: &str) -> Option<Json> {
    let mut p = P { s: s.as_bytes(), i: 0, depth: 0 };
    let v = p.value()?;
    p.ws();
    (p.i == p.s.len()).then_some(v)
}

/// nesting limit, so hostile input can't overflow the stack
const MAX_DEPTH: u32 = 128;

struct P<'a> {
    s: &'a [u8],
    i: usize,
    depth: u32,
}

impl P<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn value(&mut self) -> Option<Json> {
        if self.depth >= MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let v = self.value_inner();
        self.depth -= 1;
        v
    }
    fn value_inner(&mut self) -> Option<Json> {
        self.ws();
        match *self.s.get(self.i)? {
            b'{' => {
                self.i += 1;
                let mut m = BTreeMap::new();
                if self.eat(b'}') {
                    return Some(Json::Obj(m));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    if !self.eat(b':') {
                        return None;
                    }
                    m.insert(k, self.value()?);
                    if self.eat(b'}') {
                        return Some(Json::Obj(m));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut a = vec![];
                if self.eat(b']') {
                    return Some(Json::Arr(a));
                }
                loop {
                    a.push(self.value()?);
                    if self.eat(b']') {
                        return Some(Json::Arr(a));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            b'"' => self.string().map(Json::Str),
            b't' => self.lit("true", Json::Bool(true)),
            b'f' => self.lit("false", Json::Bool(false)),
            b'n' => self.lit("null", Json::Null),
            _ => {
                let start = self.i;
                while self.i < self.s.len() && matches!(self.s[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                    self.i += 1;
                }
                std::str::from_utf8(&self.s[start..self.i]).ok()?.parse().ok().map(Json::Num)
            }
        }
    }
    fn lit(&mut self, word: &str, v: Json) -> Option<Json> {
        if self.s[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Some(v)
        } else {
            None
        }
    }
    fn string(&mut self) -> Option<String> {
        if self.s.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        // the common escape-free string: one slice, validated once
        let run = self.s[self.i..].iter().position(|&c| c == b'"' || c == b'\\')?;
        if self.s[self.i + run] == b'"' {
            let s = std::str::from_utf8(&self.s[self.i..self.i + run]).ok()?.to_owned();
            self.i += run + 1;
            return Some(s);
        }
        let mut out = self.s[self.i..self.i + run].to_vec();
        self.i += run;
        while let Some(&c) = self.s.get(self.i) {
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let e = *self.s.get(self.i)?;
                    self.i += 1;
                    match e {
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'r' => out.push(b'\r'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'u' => {
                            let mut cp = u32::from_str_radix(std::str::from_utf8(self.s.get(self.i..self.i + 4)?).ok()?, 16).ok()?;
                            self.i += 4;
                            if (0xd800..0xdc00).contains(&cp) && self.s.get(self.i..self.i + 2) == Some(b"\\u") {
                                let lo = u32::from_str_radix(std::str::from_utf8(self.s.get(self.i + 2..self.i + 6)?).ok()?, 16).ok()?;
                                // an unpaired high surrogate becomes U+FFFD and the next escape is read on its own
                                if (0xdc00..=0xdfff).contains(&lo) {
                                    self.i += 6;
                                    cp = 0x10000 + ((cp - 0xd800) << 10) + (lo - 0xdc00);
                                }
                            }
                            let mut b = [0; 4];
                            out.extend_from_slice(char::from_u32(cp).unwrap_or('\u{fffd}').encode_utf8(&mut b).as_bytes());
                        }
                        c => out.push(c),
                    }
                }
                c => out.push(c),
            }
        }
        None
    }
}

pub fn quote(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o += "\\\"",
            '\\' => o += "\\\\",
            '\n' => o += "\\n",
            c if (c as u32) < 0x20 => o += &format!("\\u{:04x}", c as u32),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sway_like_tree() {
        let j = parse(r#"{"nodes":[{"num":2,"name":"2","focus":[5],"floating_nodes":[]}],"x":-1.5e2,"ok":true,"s":"a\"é"}"#).unwrap();
        assert_eq!(j.get("nodes").arr()[0].get("num").int(), Some(2));
        assert_eq!(j.get("x").num(), Some(-150.0));
        assert_eq!(j.get("s").str(), Some("a\"é"));
        assert_eq!(j.get("missing"), &Json::Null);
    }

    #[test]
    fn deep_nesting_rejected() {
        assert!(parse(&format!("{}{}", "[".repeat(100), "]".repeat(100))).is_some());
        assert!(parse(&format!("{}{}", "[".repeat(100_000), "]".repeat(100_000))).is_none());
    }

    #[test]
    fn bad_surrogates_replaced() {
        assert_eq!(parse(r#""\ud800\ud800""#).unwrap().str(), Some("\u{fffd}\u{fffd}"));
        assert_eq!(parse(r#""\ud83d\ude00""#).unwrap().str(), Some("😀"));
        assert_eq!(parse(r#""\ud800x""#).unwrap().str(), Some("\u{fffd}x"));
    }

    #[test]
    fn malformed_never_panics() {
        let s = r#"{"a":[1,-2.5e3,true,null,"x\u00e9\ud83d\ude00é"],"b":{"c":"\\\""}}"#;
        assert!(parse(s).is_some());
        for i in (0..s.len()).filter(|&i| s.is_char_boundary(i)) {
            assert!(parse(&s[..i]).is_none());
            for c in ["\"", "\\", "\\u", "{", "]", "é", "\0", "9"] {
                let _ = parse(&format!("{}{c}{}", &s[..i], &s[i..]));
            }
        }
    }

    #[test]
    fn quote_roundtrips() {
        let s = "a\"b\\c\nd";
        assert_eq!(parse(&quote(s)).unwrap().str(), Some(s));
    }
}
