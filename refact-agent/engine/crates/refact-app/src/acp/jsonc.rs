//! JSON with comments and trailing commas, with the place of every value, so that one entry can be
//! edited and the rest of the file stays as it is.

use std::ops::Range;

const MAX_DEPTH: usize = 128;

#[derive(Debug)]
pub struct Node {
    pub span: Range<usize>,
    pub value: Value,
}

#[derive(Debug)]
pub enum Value {
    Object(Object),
    Array(Vec<Node>),
    String(String),
    /// A number, a boolean or null.
    Other,
}

#[derive(Debug)]
pub struct Object {
    pub members: Vec<Member>,
    /// Where the last member, comma or comment before the closing brace ends.
    pub content_end: usize,
}

#[derive(Debug)]
pub struct Member {
    pub key: String,
    /// From the key to the end of the value.
    pub span: Range<usize>,
    pub value: Node,
    /// Where the comma after the member ends.
    pub comma_end: Option<usize>,
}

impl Node {
    pub fn as_object(&self) -> Option<&Object> {
        match &self.value {
            Value::Object(object) => Some(object),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match &self.value {
            Value::String(text) => Some(text),
            _ => None,
        }
    }
}

impl Object {
    /// `Err` when the key occurs more than once.
    pub fn get(&self, key: &str) -> Result<Option<(usize, &Member)>, String> {
        let mut found = self
            .members
            .iter()
            .enumerate()
            .filter(|(_, member)| member.key == key);
        match (found.next(), found.next()) {
            (first, None) => Ok(first),
            _ => Err(format!("\"{key}\" occurs more than once")),
        }
    }
}

/// The value in `text`, or `None` when there is nothing but whitespace and comments.
pub fn parse(text: &str) -> Result<Option<Node>, String> {
    let byte_order_mark = text.len() - text.trim_start_matches('\u{feff}').len();
    let mut parser = Parser {
        text,
        at: byte_order_mark,
        content_end: 0,
    };
    parser.skip_trivia()?;
    if parser.peek().is_none() {
        return Ok(None);
    }
    let node = parser.value(0)?;
    parser.skip_trivia()?;
    match parser.peek() {
        None => Ok(Some(node)),
        Some(_) => Err(parser.unexpected()),
    }
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
    /// Where the last token or comment ends.
    content_end: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.text[self.at..].chars().next()
    }

    fn unexpected(&self) -> String {
        let line = 1 + self.text[..self.at].matches('\n').count();
        match self.peek() {
            Some(found) => format!("unexpected {found:?} in line {line}"),
            None => format!("the file ends too early, in line {line}"),
        }
    }

    fn take(&mut self, expected: char) -> bool {
        let found = self.peek() == Some(expected);
        if found {
            self.at += expected.len_utf8();
            self.content_end = self.at;
        }
        found
    }

    fn skip_trivia(&mut self) -> Result<(), String> {
        loop {
            let rest = &self.text[self.at..];
            self.at += rest.len() - rest.trim_start_matches([' ', '\t', '\r', '\n']).len();
            let rest = &self.text[self.at..];
            let length = if rest.starts_with("//") {
                rest.find('\n')
                    .map_or(rest, |end| &rest[..end])
                    .trim_end_matches('\r')
                    .len()
            } else if rest.starts_with("/*") {
                rest.find("*/").ok_or("a comment does not end")? + 2
            } else {
                return Ok(());
            };
            self.at += length;
            self.content_end = self.at;
        }
    }

    fn value(&mut self, depth: usize) -> Result<Node, String> {
        if depth > MAX_DEPTH {
            return Err("the file is nested too deeply".into());
        }
        let start = self.at;
        let value = match self.peek() {
            Some('{') => Value::Object(self.object(depth)?),
            Some('[') => Value::Array(self.array(depth)?),
            Some('"') => Value::String(self.string()?),
            _ => self.other()?,
        };
        Ok(Node {
            span: start..self.at,
            value,
        })
    }

    fn object(&mut self, depth: usize) -> Result<Object, String> {
        self.take('{');
        let mut members: Vec<Member> = Vec::new();
        loop {
            self.skip_trivia()?;
            let content_end = self.content_end;
            if self.take('}') {
                return Ok(Object {
                    members,
                    content_end,
                });
            }
            if members.last().is_some_and(|last| last.comma_end.is_none())
                || self.peek() != Some('"')
            {
                return Err(self.unexpected());
            }
            let start = self.at;
            let key = self.string()?;
            self.skip_trivia()?;
            if !self.take(':') {
                return Err(self.unexpected());
            }
            self.skip_trivia()?;
            let value = self.value(depth + 1)?;
            let end = self.at;
            self.skip_trivia()?;
            let comma_end = self.take(',').then_some(self.at);
            members.push(Member {
                key,
                span: start..end,
                value,
                comma_end,
            });
        }
    }

    fn array(&mut self, depth: usize) -> Result<Vec<Node>, String> {
        self.take('[');
        let mut items = Vec::new();
        let mut separated = true;
        loop {
            self.skip_trivia()?;
            if self.take(']') {
                return Ok(items);
            }
            if !separated {
                return Err(self.unexpected());
            }
            items.push(self.value(depth + 1)?);
            self.skip_trivia()?;
            separated = self.take(',');
        }
    }

    fn string(&mut self) -> Result<String, String> {
        let start = self.at;
        let mut escaped = false;
        for (offset, byte) in self.text.as_bytes()[start + 1..].iter().enumerate() {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => {
                    let end = start + offset + 2;
                    let parsed = serde_json::from_str(&self.text[start..end])
                        .map_err(|_| self.unexpected())?;
                    self.at = end;
                    self.content_end = end;
                    return Ok(parsed);
                }
                b'\n' => break,
                _ => {}
            }
        }
        Err(self.unexpected())
    }

    fn other(&mut self) -> Result<Value, String> {
        let rest = &self.text[self.at..];
        let length = rest
            .find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '+' | '-' | '.'))
            .unwrap_or(rest.len());
        serde_json::from_str::<serde_json::Value>(&rest[..length])
            .map_err(|_| self.unexpected())?;
        self.at += length;
        self.content_end = self.at;
        Ok(Value::Other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_found_where_they_are() {
        let text = "// a \"}\" comment\n{\"a\\u0062\": [1, {\"x\": \"}\\\"\"},], /* , */ \"n\": -1.5e3 /**/, \"é\": null // end\n}\n";
        let node = parse(text).unwrap().unwrap();
        assert_eq!(&text[node.span.clone()], text[17..].trim_end());
        let object = node.as_object().unwrap();
        let keys: Vec<_> = object.members.iter().map(|m| m.key.as_str()).collect();
        assert_eq!(keys, ["ab", "n", "é"]);
        let (index, n) = object.get("n").unwrap().unwrap();
        assert_eq!((index, &text[n.span.clone()]), (1, "\"n\": -1.5e3"));
        assert!(text[..n.comma_end.unwrap()].ends_with("/**/,"));
        assert!(object.members[2].comma_end.is_none());
        assert!(text[..object.content_end].ends_with("// end"));
        assert!(object.get("missing").unwrap().is_none());
    }

    #[test]
    fn a_blank_text_is_nothing_and_a_broken_one_an_error() {
        for text in ["", " \r\n", "// only this", "/* and */ // this\n"] {
            assert!(parse(text).unwrap().is_none(), "{text}");
        }
        for text in [
            "{",
            "{\"a\"}",
            "{\"a\": }",
            "{\"a\": 1 \"b\": 2}",
            "{,}",
            "{a: 1}",
            "{\"a\": 01}",
            "{\"a\": \"line\nbreak\"}",
            "{\"a\": \"\\q\"}",
            "[1 2]",
            "[,]",
            "{} {}",
            "/* open",
            "{\"a\": tru}",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
        assert!(parse(&"[".repeat(100_000)).is_err());
        let twice = parse("{\"a\": 1, \"\\u0061\": 2}").unwrap().unwrap();
        assert!(twice.as_object().unwrap().get("a").is_err());
    }
}
