use anyhow::{Result, bail, ensure};

const MAX_CONFIG_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct MonitorEdit {
    pub selector: String,
    pub fields: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MonitorPolicy {
    pub vrr: Option<u8>,
    pub enabled: bool,
}

#[derive(Clone, Debug)]
struct Field {
    key: String,
    value: Literal,
    value_start: usize,
    value_end: usize,
}

#[derive(Clone, Debug)]
enum Literal {
    String(String),
    Number(f64),
    Boolean(bool),
}

#[derive(Clone, Debug)]
struct MonitorCall {
    append_at: usize,
    append_comma: bool,
    fields: Vec<Field>,
}

struct Parser<'a> {
    source: &'a [u8],
    cursor: usize,
}

impl<'a> Parser<'a> {
    fn new(source: &'a [u8]) -> Result<Self> {
        ensure!(
            source.len() <= MAX_CONFIG_BYTES,
            "Monitor config exceeds limit"
        );
        std::str::from_utf8(source)?;
        Ok(Self { source, cursor: 0 })
    }

    fn parse(mut self) -> Result<Vec<MonitorCall>> {
        let mut calls = Vec::new();
        loop {
            self.skip_trivia()?;
            if self.cursor == self.source.len() {
                break;
            }
            calls.push(self.monitor_call()?);
            if self.cursor < self.source.len() && self.consume(b';') {
                continue;
            }
            ensure!(
                self.cursor == self.source.len()
                    || self.peek().is_some_and(|byte| byte.is_ascii_whitespace())
                    || self.source[self.cursor..].starts_with(b"--"),
                "Monitor config contains unsupported Lua syntax"
            );
        }
        Ok(calls)
    }

    fn monitor_call(&mut self) -> Result<MonitorCall> {
        self.identifier("hl")?;
        self.skip_space();
        self.expect(b'.')?;
        self.skip_space();
        self.identifier("monitor")?;
        self.skip_space();
        self.expect(b'(')?;
        self.skip_space_and_comments()?;
        let open_brace = self.cursor;
        self.expect(b'{')?;
        let mut fields = Vec::new();
        let mut keys = std::collections::HashSet::new();
        let mut append_at = open_brace + 1;
        let mut append_comma = false;
        loop {
            self.skip_space_and_comments()?;
            if self.peek() == Some(b'}') {
                self.cursor += 1;
                self.skip_space_and_comments()?;
                self.expect(b')')?;
                return Ok(MonitorCall {
                    append_at,
                    append_comma,
                    fields,
                });
            }
            append_comma = false;
            let key = self.read_identifier()?;
            ensure!(keys.insert(key.clone()), "Monitor config repeats a field");
            self.skip_space();
            self.expect(b'=')?;
            self.skip_space();
            let value_start = self.cursor;
            let value = self.read_literal()?;
            let value_end = self.cursor;
            fields.push(Field {
                key,
                value,
                value_start,
                value_end,
            });
            self.skip_space_and_comments()?;
            if self.consume(b',') {
                append_at = self.cursor;
                append_comma = true;
                continue;
            }
            append_at = value_end;
            ensure!(
                self.peek() == Some(b'}'),
                "Expected ',' or '}}' in monitor table"
            );
        }
    }

    fn read_literal(&mut self) -> Result<Literal> {
        match self.peek() {
            Some(b'"' | b'\'') => self.read_string().map(Literal::String),
            Some(b't') => {
                self.identifier("true")?;
                Ok(Literal::Boolean(true))
            }
            Some(b'f') => {
                self.identifier("false")?;
                Ok(Literal::Boolean(false))
            }
            Some(b'+' | b'-' | b'0'..=b'9' | b'.') => {
                let start = self.cursor;
                while self.peek().is_some_and(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')
                }) {
                    self.cursor += 1;
                }
                let number = std::str::from_utf8(&self.source[start..self.cursor])?;
                let value = number.parse::<f64>()?;
                ensure!(value.is_finite(), "Invalid numeric monitor field");
                Ok(Literal::Number(value))
            }
            _ => bail!("Monitor config values must be literal strings, numbers, or booleans"),
        }
    }

    fn read_string(&mut self) -> Result<String> {
        let quote = self.source[self.cursor];
        self.cursor += 1;
        let mut decoded = Vec::new();
        loop {
            let byte = *self
                .source
                .get(self.cursor)
                .ok_or_else(|| anyhow::anyhow!("Unterminated monitor string"))?;
            self.cursor += 1;
            match byte {
                value if value == quote => return Ok(String::from_utf8(decoded)?),
                b'\\' => {
                    let escaped = *self
                        .source
                        .get(self.cursor)
                        .ok_or_else(|| anyhow::anyhow!("Unterminated monitor escape"))?;
                    self.cursor += 1;
                    match escaped {
                        b'"' | b'\'' | b'\\' => decoded.push(escaped),
                        b'a' => decoded.push(7),
                        b'b' => decoded.push(8),
                        b'f' => decoded.push(12),
                        b'n' => decoded.push(b'\n'),
                        b'r' => decoded.push(b'\r'),
                        b't' => decoded.push(b'\t'),
                        b'v' => decoded.push(11),
                        b'x' => {
                            let high = self.hex_digit()?;
                            let low = self.hex_digit()?;
                            decoded.push(high * 16 + low);
                        }
                        b'0'..=b'9' => {
                            let mut value = u16::from(escaped - b'0');
                            for _ in 1..3 {
                                if let Some(digit @ b'0'..=b'9') = self.peek() {
                                    value = value * 10 + u16::from(digit - b'0');
                                    self.cursor += 1;
                                } else {
                                    break;
                                }
                            }
                            ensure!(value <= 255, "Numeric monitor escape exceeds a byte");
                            decoded.push(value as u8);
                        }
                        b'z' => {
                            while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
                                self.cursor += 1;
                            }
                        }
                        b'\n' => decoded.push(b'\n'),
                        b'\r' => {
                            if self.peek() == Some(b'\n') {
                                self.cursor += 1;
                            }
                            decoded.push(b'\n');
                        }
                        _ => bail!("Unsupported monitor string escape"),
                    }
                }
                b'\n' | b'\r' => bail!("Unescaped newline in monitor string"),
                other => decoded.push(other),
            }
        }
    }

    fn hex_digit(&mut self) -> Result<u8> {
        let byte = *self
            .source
            .get(self.cursor)
            .ok_or_else(|| anyhow::anyhow!("Incomplete hexadecimal monitor escape"))?;
        self.cursor += 1;
        char::from(byte)
            .to_digit(16)
            .map(|value| value as u8)
            .ok_or_else(|| anyhow::anyhow!("Invalid hexadecimal monitor escape"))
    }

    fn skip_trivia(&mut self) -> Result<()> {
        self.skip_space_and_comments()
    }

    fn skip_space_and_comments(&mut self) -> Result<()> {
        loop {
            self.skip_space();
            if let Some((open_len, equals)) = self.long_comment_open() {
                let start = self.cursor + open_len;
                let mut close = b"]".to_vec();
                close.extend(std::iter::repeat_n(b'=', equals));
                close.push(b']');
                let Some(end) = find_bytes(&self.source[start..], &close) else {
                    bail!("Unterminated monitor comment")
                };
                self.cursor = start + end + close.len();
            } else if self.source[self.cursor..].starts_with(b"--") {
                while self
                    .peek()
                    .is_some_and(|byte| !matches!(byte, b'\n' | b'\r'))
                {
                    self.cursor += 1;
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    fn long_comment_open(&self) -> Option<(usize, usize)> {
        let rest = self.source.get(self.cursor..)?;
        if !rest.starts_with(b"--[") {
            return None;
        }
        let mut index = 3;
        while rest.get(index) == Some(&b'=') {
            index += 1;
        }
        (rest.get(index) == Some(&b'[')).then_some((index + 1, index - 3))
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.cursor += 1;
        }
    }

    fn read_identifier(&mut self) -> Result<String> {
        let start = self.cursor;
        ensure!(
            self.peek()
                .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_'),
            "Expected monitor field name"
        );
        self.cursor += 1;
        while self
            .peek()
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            self.cursor += 1;
        }
        Ok(std::str::from_utf8(&self.source[start..self.cursor])?.into())
    }

    fn identifier(&mut self, expected: &str) -> Result<()> {
        let value = self.read_identifier()?;
        ensure!(
            value == expected,
            "Monitor config contains unsupported Lua syntax"
        );
        Ok(())
    }

    fn expect(&mut self, expected: u8) -> Result<()> {
        ensure!(self.consume(expected), "Invalid monitor config syntax");
        Ok(())
    }

    fn consume(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.cursor += 1;
            true
        } else {
            false
        }
    }

    fn peek(&self) -> Option<u8> {
        self.source.get(self.cursor).copied()
    }
}

pub(crate) fn update_monitor_rules(source: &[u8], edits: &[MonitorEdit]) -> Result<Vec<u8>> {
    let calls = Parser::new(source)?.parse()?;
    ensure!(
        !edits.is_empty(),
        "No monitor configuration edits were supplied"
    );
    let mut selectors = std::collections::HashSet::new();
    let mut patches = Vec::<(usize, usize, Vec<u8>)>::new();
    for edit in edits {
        ensure!(
            selectors.insert(edit.selector.as_str()),
            "Duplicate monitor edit"
        );
        let matching: Vec<_> = calls
            .iter()
            .filter(|call| {
                call.fields.iter().any(|field| {
                    field.key == "output"
                        && matches!(&field.value, Literal::String(value) if value == &edit.selector)
                })
            })
            .collect();
        ensure!(
            matching.len() == 1,
            "Monitor config must have one literal rule for {}",
            edit.selector
        );
        let call = matching[0];
        let mut missing = Vec::new();
        for (key, literal) in &edit.fields {
            ensure!(valid_key(key), "Invalid monitor config field");
            let mut parser = Parser::new(literal.as_bytes())?;
            parser.read_literal()?;
            ensure!(
                parser.cursor == parser.source.len(),
                "Invalid replacement literal"
            );
            if let Some(field) = call.fields.iter().find(|field| field.key == *key) {
                patches.push((
                    field.value_start,
                    field.value_end,
                    literal.as_bytes().to_vec(),
                ));
            } else {
                missing.push((key, literal));
            }
        }
        if !missing.is_empty() {
            let mut value = if call.append_comma {
                b" ".to_vec()
            } else if call.fields.is_empty() {
                Vec::new()
            } else {
                b", ".to_vec()
            };
            for (index, (key, literal)) in missing.iter().enumerate() {
                if index > 0 {
                    value.extend_from_slice(b", ");
                }
                value.extend_from_slice(key.as_bytes());
                value.extend_from_slice(b" = ");
                value.extend_from_slice(literal.as_bytes());
            }
            patches.push((call.append_at, call.append_at, value));
        }
    }
    patches.sort_by_key(|patch| std::cmp::Reverse(patch.0));
    let mut output = source.to_vec();
    for (start, end, replacement) in patches {
        ensure!(
            start <= end && end <= output.len(),
            "Invalid monitor config patch"
        );
        output.splice(start..end, replacement);
    }
    ensure!(
        output.len() <= MAX_CONFIG_BYTES,
        "Monitor config exceeds limit"
    );
    Ok(output)
}

pub(crate) fn monitor_policies(
    source: &[u8],
    selectors: &[String],
) -> Result<std::collections::HashMap<String, MonitorPolicy>> {
    let calls = Parser::new(source)?.parse()?;
    let mut result = std::collections::HashMap::new();
    for selector in selectors {
        let matching: Vec<_> = calls
            .iter()
            .filter(|call| {
                call.fields.iter().any(|field| {
                    field.key == "output"
                        && matches!(&field.value, Literal::String(value) if value == selector)
                })
            })
            .collect();
        ensure!(
            matching.len() == 1,
            "Monitor config must have one literal rule for {selector}"
        );
        let call = matching[0];
        let vrr = call
            .fields
            .iter()
            .find(|field| field.key == "vrr")
            .map(|field| match &field.value {
                Literal::Number(value) if value.fract() == 0.0 && (0.0..=3.0).contains(value) => {
                    Ok(*value as u8)
                }
                _ => bail!("Monitor VRR policy must be an integer from 0 through 3"),
            })
            .transpose()?;
        let enabled = match call.fields.iter().find(|field| field.key == "disabled") {
            Some(Field {
                value: Literal::Boolean(disabled),
                ..
            }) => !*disabled,
            Some(_) => bail!("Monitor disabled policy must be a boolean"),
            None => true,
        };
        result.insert(selector.clone(), MonitorPolicy { vrr, enabled });
    }
    Ok(result)
}

pub(crate) fn lua_string(value: &str) -> String {
    let mut output = String::from("\"");
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            character if character.is_control() => {
                output.push_str(&format!("\\{}", u32::from(character)))
            }
            character => output.push(character),
        }
    }
    output.push('"');
    output
}

fn valid_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::{MonitorEdit, monitor_policies, update_monitor_rules};

    #[test]
    fn policies_and_edits_preserve_scalar_fields_and_other_rules() {
        let source = br#"-- host display policy
hl.monitor({ output = "desc:Panel A", mode = "1920x1080@60", position = "0x0", scale = 1.0, vrr = 2, transform = 0, vendor_hint = "warm", sdrbrightness = 1.2 })
-- disconnected output remains declared
hl.monitor({ output = "desc:Panel B", disabled = true, vrr = 3 })
"#;
        let policies = monitor_policies(source, &["desc:Panel A".into(), "desc:Panel B".into()])
            .expect("literal monitor config parses");
        assert_eq!(policies["desc:Panel A"].vrr, Some(2));
        assert_eq!(policies["desc:Panel B"].vrr, Some(3));
        assert!(!policies["desc:Panel B"].enabled);
        let edited = update_monitor_rules(
            source,
            &[MonitorEdit {
                selector: "desc:Panel A".into(),
                fields: vec![("scale".into(), "1.25".into())],
            }],
        )
        .expect("literal monitor config edits");
        let text = std::str::from_utf8(&edited).expect("updated config stays UTF-8");
        assert!(text.contains("vrr = 2"));
        assert!(text.contains("vendor_hint = \"warm\""));
        assert!(text.contains("sdrbrightness = 1.2"));
        assert!(text.contains("output = \"desc:Panel B\", disabled = true, vrr = 3"));
        assert!(text.contains("-- disconnected output remains declared"));
    }

    #[test]
    fn missing_fields_are_inserted_without_reformatting_comments() {
        let source = b"hl.monitor({ output = \"desc:Panel\", scale = 1.0 -- scale note\n})\n";
        let edited = update_monitor_rules(
            source,
            &[MonitorEdit {
                selector: "desc:Panel".into(),
                fields: vec![("transform".into(), "1".into())],
            }],
        )
        .expect("missing literal field can be inserted");
        let text = std::str::from_utf8(&edited).expect("updated config stays UTF-8");
        assert!(text.contains("scale = 1.0, transform = 1 -- scale note"));
    }

    #[test]
    fn executable_or_nested_lua_is_rejected() {
        for source in [
            b"hl.monitor({ output = \"DP-1\", scale = get_scale() })".as_slice(),
            b"local scale = 1\nhl.monitor({ output = \"DP-1\", scale = scale })".as_slice(),
            b"hl.monitor({ output = \"DP-1\", custom = { nested = true } })".as_slice(),
            b"--[=[\nhl.monitor({ output = \"DP-1\", scale = 1 })\n--]=] os.execute(\"forbidden\")"
                .as_slice(),
        ] {
            assert!(monitor_policies(source, &["DP-1".into()]).is_err());
        }
    }
}
