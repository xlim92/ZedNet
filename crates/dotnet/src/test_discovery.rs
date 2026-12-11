//! Finds tests in C# sources without building them: a small scanner that skips comments,
//! strings and preprocessor lines and tracks namespaces, classes and attributes by braces.

const TEST_ATTRIBUTES: &[&str] = &[
    "Fact",
    "Theory",
    "Test",
    "TestCase",
    "TestCaseSource",
    "TestMethod",
    "DataTestMethod",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredTest {
    /// Empty for the global namespace.
    pub namespace: String,
    /// Names of the enclosing classes, outermost first.
    pub classes: Vec<String>,
    pub method: String,
    /// Zero-based row of the method name.
    pub row: u32,
}

impl DiscoveredTest {
    /// The class name the way VSTest reports it: `Namespace.Outer+Inner`.
    pub fn class_full_name(&self) -> String {
        let classes = self.classes.join("+");
        if self.namespace.is_empty() {
            classes
        } else {
            format!("{}.{classes}", self.namespace)
        }
    }

    pub fn full_name(&self) -> String {
        format!("{}.{}", self.class_full_name(), self.method)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Token<'a> {
    Identifier(&'a str, u32),
    Punctuation(u8),
    Literal,
}

enum Scope {
    Namespace(String),
    Type(String),
    Other,
}

pub fn discover_tests(text: &str) -> Vec<DiscoveredTest> {
    let tokens = tokenize(text);
    let mut tests = Vec::new();
    let mut scopes = Vec::new();
    let mut file_namespace = String::new();
    let mut pending_scope = None;
    let mut attributes = Vec::new();
    let mut paren_depth = 0usize;
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        index += 1;
        let in_type = matches!(scopes.last(), Some(Scope::Type(_)));
        // C# has no local types and namespaces, so bodies of members are skipped.
        let in_declarations = !matches!(scopes.last(), Some(Scope::Other));
        match *token {
            Token::Identifier("namespace", _) if in_declarations => {
                let (name, next) = qualified_name(&tokens, index);
                if tokens.get(next) == Some(&Token::Punctuation(b';')) {
                    file_namespace = name;
                } else {
                    pending_scope = Some(Scope::Namespace(name));
                }
                index = next;
            }
            Token::Identifier("class" | "struct" | "record" | "interface", _)
                if in_declarations =>
            {
                if let Some(Token::Identifier(name, _)) = tokens.get(index) {
                    pending_scope = Some(Scope::Type(name.to_string()));
                }
            }
            Token::Punctuation(b'{') => {
                scopes.push(pending_scope.take().unwrap_or(Scope::Other));
                attributes.clear();
                paren_depth = 0;
            }
            Token::Punctuation(b'}') => {
                scopes.pop();
                attributes.clear();
                paren_depth = 0;
            }
            Token::Punctuation(b';') => {
                pending_scope = None;
                attributes.clear();
            }
            Token::Punctuation(b'(') => {
                if in_type && paren_depth == 0 && !attributes.is_empty() {
                    if attributes.iter().copied().any(is_test_attribute)
                        && let Some((method, row)) = method_name_before(&tokens, index - 1)
                    {
                        tests.push(DiscoveredTest {
                            namespace: namespace(&file_namespace, &scopes),
                            classes: scopes
                                .iter()
                                .filter_map(|scope| match scope {
                                    Scope::Type(name) => Some(name.clone()),
                                    _ => None,
                                })
                                .collect(),
                            method: method.to_string(),
                            row,
                        });
                    }
                    attributes.clear();
                }
                paren_depth += 1;
            }
            Token::Punctuation(b')') => paren_depth = paren_depth.saturating_sub(1),
            Token::Punctuation(b'[') if in_type && paren_depth == 0 => {
                index = attribute_list(&tokens, index, &mut attributes);
            }
            _ => {}
        }
    }
    tests
}

fn is_test_attribute(name: &str) -> bool {
    let name = name.strip_suffix("Attribute").unwrap_or(name);
    TEST_ATTRIBUTES.contains(&name)
}

fn namespace(file_namespace: &str, scopes: &[Scope]) -> String {
    std::iter::once(file_namespace)
        .chain(scopes.iter().filter_map(|scope| match scope {
            Scope::Namespace(name) => Some(name.as_str()),
            _ => None,
        }))
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>()
        .join(".")
}

/// Reads `A.B.C` starting at `index`, returns it and the index after it.
fn qualified_name(tokens: &[Token], mut index: usize) -> (String, usize) {
    let mut segments = Vec::new();
    while let Some(Token::Identifier(segment, _)) = tokens.get(index) {
        segments.push(*segment);
        index += 1;
        if tokens.get(index) != Some(&Token::Punctuation(b'.')) {
            break;
        }
        index += 1;
    }
    (segments.join("."), index)
}

/// Collects the attribute names (last segment of qualified names) of the list that starts
/// after `[` at `index`; returns the index after the closing `]`.
fn attribute_list<'a>(
    tokens: &[Token<'a>],
    mut index: usize,
    attributes: &mut Vec<&'a str>,
) -> usize {
    let mut depth = 0usize;
    let mut expect_name = true;
    while let Some(token) = tokens.get(index) {
        index += 1;
        match *token {
            Token::Punctuation(b']') if depth == 0 => return index,
            Token::Punctuation(b'(' | b'[') => depth += 1,
            Token::Punctuation(b')' | b']') => depth = depth.saturating_sub(1),
            // Not an attribute list (e.g. an indexer in an expression-bodied member).
            Token::Punctuation(b'{' | b'}' | b';') => return index - 1,
            Token::Punctuation(b',' | b':') if depth == 0 => expect_name = true,
            Token::Identifier(name, _) if depth == 0 && expect_name => {
                let mut name = name;
                while tokens.get(index) == Some(&Token::Punctuation(b'.'))
                    && let Some(Token::Identifier(segment, _)) = tokens.get(index + 1)
                {
                    name = segment;
                    index += 2;
                }
                attributes.push(name);
                expect_name = false;
            }
            _ => {}
        }
    }
    index
}

/// The method name before the `(` at `paren`, skipping generic parameters: `Method<T>(`.
fn method_name_before<'a>(tokens: &[Token<'a>], paren: usize) -> Option<(&'a str, u32)> {
    let mut index = paren.checked_sub(1)?;
    if tokens.get(index) == Some(&Token::Punctuation(b'>')) {
        let mut depth = 0usize;
        loop {
            match tokens.get(index)? {
                Token::Punctuation(b'>') => depth += 1,
                Token::Punctuation(b'<') => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            index = index.checked_sub(1)?;
        }
        index = index.checked_sub(1)?;
    }
    match tokens.get(index)? {
        Token::Identifier(name, row) => Some((name, *row)),
        _ => None,
    }
}

fn tokenize(text: &str) -> Vec<Token<'_>> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut row = 0;
    let mut index = 0;
    let mut at_line_start = true;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'\n' => {
                row += 1;
                index += 1;
                at_line_start = true;
                continue;
            }
            b' ' | b'\t' | b'\r' => {
                index += 1;
                continue;
            }
            b'#' if at_line_start => {
                index = line_end(bytes, index);
                continue;
            }
            _ => at_line_start = false,
        }
        let start = index;
        if matches!(byte, b'"' | b'$' | b'@')
            && let Some(end) = string_end(bytes, index)
        {
            tokens.push(Token::Literal);
            index = end;
        } else {
            index = token_end(text, index, byte, row, &mut tokens);
        }
        row += bytes.get(start..index).map_or(0, |skipped| {
            skipped.iter().filter(|&&byte| byte == b'\n').count() as u32
        });
    }
    tokens
}

/// Pushes the token (if any) that starts with `byte` at `index`, returns the index after it.
fn token_end<'a>(
    text: &'a str,
    mut index: usize,
    byte: u8,
    row: u32,
    tokens: &mut Vec<Token<'a>>,
) -> usize {
    let bytes = text.as_bytes();
    match byte {
        b'/' if bytes.get(index + 1) == Some(&b'/') => line_end(bytes, index),
        b'/' if bytes.get(index + 1) == Some(&b'*') => {
            find(bytes, index + 2, b"*/").map_or(bytes.len(), |end| end + 2)
        }
        b'\'' => {
            tokens.push(Token::Literal);
            char_literal_end(bytes, index)
        }
        _ if is_identifier_byte(byte) || byte == b'@' => {
            // `@` makes a keyword usable as an identifier: `@class`.
            let name_start = if byte == b'@' { index + 1 } else { index };
            index = name_start;
            while bytes.get(index).copied().is_some_and(is_identifier_byte) {
                index += 1;
            }
            if index == name_start {
                tokens.push(Token::Punctuation(byte));
            } else if byte.is_ascii_digit() {
                tokens.push(Token::Literal);
            } else if let Some(name) = text.get(name_start..index) {
                tokens.push(Token::Identifier(name, row));
            }
            index
        }
        _ => {
            tokens.push(Token::Punctuation(byte));
            index + 1
        }
    }
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii()
}

fn line_end(bytes: &[u8], index: usize) -> usize {
    find(bytes, index, b"\n").unwrap_or(bytes.len())
}

fn find(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|position| position + from)
}

/// The end of a string literal with optional `$` / `@` prefixes starting at `start`,
/// or `None` when there is no string there.
fn string_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    let mut interpolated = false;
    let mut verbatim = false;
    loop {
        match bytes.get(index)? {
            b'$' => interpolated = true,
            b'@' => verbatim = true,
            b'"' => break,
            _ => return None,
        }
        index += 1;
    }
    let quotes = bytes[index..]
        .iter()
        .take_while(|&&byte| byte == b'"')
        .count();
    if quotes >= 3 && !verbatim {
        // A raw string literal ends with as many quotes as it starts with.
        let delimiter = &bytes[index..index + quotes];
        return Some(
            find(bytes, index + quotes, delimiter).map_or(bytes.len(), |end| end + quotes),
        );
    }
    index += 1;
    // Brace depth inside an interpolation hole, which holds code and may hold strings.
    let mut hole_depth = 0usize;
    while let Some(&byte) = bytes.get(index) {
        if hole_depth > 0 {
            match byte {
                b'{' => hole_depth += 1,
                b'}' => hole_depth -= 1,
                b'"' | b'$' | b'@' => {
                    if let Some(end) = string_end(bytes, index) {
                        index = end;
                        continue;
                    }
                }
                b'\'' => {
                    index = char_literal_end(bytes, index);
                    continue;
                }
                _ => {}
            }
            index += 1;
            continue;
        }
        match byte {
            b'\\' if !verbatim => index += 2,
            b'"' if verbatim && bytes.get(index + 1) == Some(&b'"') => index += 2,
            b'"' => return Some(index + 1),
            b'{' if interpolated && bytes.get(index + 1) == Some(&b'{') => index += 2,
            b'{' if interpolated => {
                hole_depth = 1;
                index += 1;
            }
            // An unterminated regular string ends at the end of the line.
            b'\n' if !verbatim => return Some(index),
            _ => index += 1,
        }
    }
    Some(bytes.len())
}

fn char_literal_end(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 1;
    if bytes.get(index) == Some(&b'\\') {
        index += 1;
    }
    index += 1;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'\'' => return index + 1,
            b'\n' => break,
            _ => index += 1,
        }
    }
    start + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(text: &str) -> Vec<String> {
        discover_tests(text)
            .iter()
            .map(|test| format!("{}:{}", test.full_name(), test.row + 1))
            .collect()
    }

    #[test]
    fn test_discover_xunit_tests() {
        assert_eq!(
            summary(include_str!("../test_data/tests/XunitTests.cs")),
            [
                "Calculator.Tests.CalculatorTests.Adds:14",
                "Calculator.Tests.CalculatorTests.Divides:19",
                "Calculator.Tests.CalculatorTests.Generic:25",
                "Calculator.Tests.CalculatorTests+Nested.Skipped:39",
                "Calculator.Other.OtherTests.Slow:52",
            ]
        );
    }

    #[test]
    fn test_discover_nunit_tests_in_file_scoped_namespace() {
        assert_eq!(
            summary(include_str!("../test_data/tests/NUnitTests.cs")),
            [
                "Calculator.NUnit.Tests.Adds:12",
                "Calculator.NUnit.Tests.Doubles:16",
                "Calculator.NUnit.Tests.FromSource:19",
            ]
        );
    }

    #[test]
    fn test_discover_mstest_tests_in_nested_namespaces() {
        assert_eq!(
            summary(include_str!("../test_data/tests/MSTestTests.cs")),
            [
                "Calculator.MSTest.Inner.MultiplyTests.Multiplies:11",
                "Calculator.MSTest.Inner.MultiplyTests.Rows:15",
            ]
        );
    }

    #[test]
    fn test_global_namespace_and_verbatim_identifiers() {
        assert_eq!(
            summary("class @class { [Fact] void @event() {} }"),
            ["class.event:1"]
        );
    }
}
