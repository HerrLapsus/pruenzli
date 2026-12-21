//! Pure-Rust language-aware token syntax highlighter (`REQ-UI-01`) shared by Desktop GUI and TUI.

/// Supported source languages for inline hunk token coloring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    TypeScript,
    Python,
    Go,
    Gleam,
    Yaml,
    Json,
    Toml,
    Shell,
    Sql,
    Markdown,
    CLike,
    Plain,
}

/// Semantic token category mapped to palette colors by each UI (`egui` and `ratatui`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    Plain,
    Keyword,
    Type,
    String,
    Number,
    Comment,
    Function,
    Macro,
    Attribute,
    Operator,
}

/// Borrowed slice of a single source line paired with its semantic token class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token<'a> {
    pub kind: TokenKind,
    pub text: &'a str,
}

/// Detect the syntax highlighting language from a repository file path.
pub fn detect_language(path: &str) -> Language {
    let lower = path.trim().to_ascii_lowercase();
    let file_name = lower.rsplit(['/', '\\']).next().unwrap_or(lower.as_str());
    if file_name == "makefile" || file_name == "dockerfile" {
        return Language::Shell;
    }
    match file_name.rsplit_once('.').map(|(_, ext)| ext) {
        Some("rs") => Language::Rust,
        Some("ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs") => Language::TypeScript,
        Some("py" | "pyi") => Language::Python,
        Some("go") => Language::Go,
        Some("gleam") => Language::Gleam,
        Some("yml" | "yaml") => Language::Yaml,
        Some("json" | "jsonc") => Language::Json,
        Some("toml") => Language::Toml,
        Some("sh" | "bash" | "zsh" | "ps1") => Language::Shell,
        Some("sql") => Language::Sql,
        Some("md" | "markdown") => Language::Markdown,
        Some("c" | "h" | "cc" | "cpp" | "hpp" | "java" | "cs" | "zig" | "swift" | "kt") => {
            Language::CLike
        }
        _ => Language::Plain,
    }
}

/// Tokenize a single line of code into non-overlapping borrowed spans that concatenate verbatim
/// to `line`. Guaranteed $O(n)$, zero-panic on arbitrary UTF-8 input.
pub fn highlight_line(lang: Language, line: &str) -> Vec<Token<'_>> {
    if line.is_empty() {
        return Vec::new();
    }
    if lang == Language::Plain {
        return vec![Token {
            kind: TokenKind::Plain,
            text: line,
        }];
    }
    if lang == Language::Markdown {
        return highlight_markdown(line);
    }

    let mut tokens = Vec::new();
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    if lang == Language::Rust {
        let ws = count_ascii_ws(bytes, 0);
        if ws < len
            && bytes[ws] == b'#'
            && (bytes.get(ws + 1) == Some(&b'[')
                || (bytes.get(ws + 1) == Some(&b'!') && bytes.get(ws + 2) == Some(&b'[')))
        {
            if ws > 0 {
                tokens.push(Token {
                    kind: TokenKind::Plain,
                    text: &line[..ws],
                });
            }
            tokens.push(Token {
                kind: TokenKind::Attribute,
                text: &line[ws..],
            });
            return tokens;
        }
    }

    if matches!(lang, Language::Yaml | Language::Toml) {
        let ws = count_ascii_ws(bytes, 0);
        if ws < len && bytes[ws] != b'#' && bytes[ws] != b'[' {
            let sep = if lang == Language::Yaml { b':' } else { b'=' };
            if let Some(rel_pos) = bytes[ws..].iter().position(|&b| b == sep) {
                let key_end = ws + rel_pos;
                let key_slice = &line[ws..key_end];
                if !key_slice.trim().is_empty()
                    && !key_slice.contains('"')
                    && !key_slice.contains('\'')
                    && !key_slice.contains('#')
                {
                    if ws > 0 {
                        tokens.push(Token {
                            kind: TokenKind::Plain,
                            text: &line[..ws],
                        });
                    }
                    tokens.push(Token {
                        kind: TokenKind::Attribute,
                        text: key_slice,
                    });
                    tokens.push(Token {
                        kind: TokenKind::Operator,
                        text: &line[key_end..key_end + 1],
                    });
                    i = key_end + 1;
                }
            }
        }
    }

    while i < len {
        if is_line_comment(lang, bytes, i) {
            tokens.push(Token {
                kind: TokenKind::Comment,
                text: &line[i..],
            });
            break;
        }

        let b = bytes[i];

        if b == b'"'
            || (b == b'`' && matches!(lang, Language::TypeScript | Language::Go | Language::Shell))
            || (b == b'\''
                && !matches!(lang, Language::Rust | Language::Json)
                && is_string_quote(lang))
        {
            let allow_escape =
                !(b == b'\'' && matches!(lang, Language::Shell | Language::Yaml | Language::Toml));
            let end = scan_string(bytes, i, b, allow_escape);
            tokens.push(Token {
                kind: TokenKind::String,
                text: &line[i..end],
            });
            i = end;
            continue;
        }

        if b == b'\'' && lang == Language::Rust {
            if let Some(end) = scan_rust_char_or_lifetime(line, i) {
                let kind = if bytes.get(end - 1) == Some(&b'\'') && end > i + 1 {
                    TokenKind::String
                } else {
                    TokenKind::Attribute
                };
                tokens.push(Token {
                    kind,
                    text: &line[i..end],
                });
                i = end;
                continue;
            }
        }

        if b.is_ascii_digit() && (i == 0 || !is_ident_continue(bytes[i - 1])) {
            let end = scan_number(bytes, i);
            tokens.push(Token {
                kind: TokenKind::Number,
                text: &line[i..end],
            });
            i = end;
            continue;
        }

        if is_ident_start(b) {
            let end = scan_ident(bytes, i);
            let word = &line[i..end];

            if lang == Language::Rust && bytes.get(end) == Some(&b'!') {
                tokens.push(Token {
                    kind: TokenKind::Macro,
                    text: &line[i..end + 1],
                });
                i = end + 1;
                continue;
            }

            let kind = if is_keyword(lang, word) {
                TokenKind::Keyword
            } else if is_builtin_type(lang, word) || is_pascal_type(word) {
                TokenKind::Type
            } else if bytes.get(end) == Some(&b'(') {
                TokenKind::Function
            } else {
                TokenKind::Plain
            };

            tokens.push(Token { kind, text: word });
            i = end;
            continue;
        }

        if is_operator_byte(b) {
            let start = i;
            i += 1;
            while i < len && is_operator_byte(bytes[i]) && !is_line_comment(lang, bytes, i) {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Operator,
                text: &line[start..i],
            });
            continue;
        }

        let start = i;
        let ch_len = line[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
        while i < len {
            let nb = bytes[i];
            if is_line_comment(lang, bytes, i)
                || nb == b'"'
                || nb == b'\''
                || nb == b'`'
                || nb.is_ascii_digit()
                || is_ident_start(nb)
                || is_operator_byte(nb)
            {
                break;
            }
            let step = line[i..].chars().next().map_or(1, char::len_utf8);
            i += step;
        }
        tokens.push(Token {
            kind: TokenKind::Plain,
            text: &line[start..i],
        });
    }

    tokens
}

fn highlight_markdown(line: &str) -> Vec<Token<'_>> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') {
        return vec![Token {
            kind: TokenKind::Keyword,
            text: line,
        }];
    }
    if trimmed.starts_with("```") {
        return vec![Token {
            kind: TokenKind::Attribute,
            text: line,
        }];
    }
    vec![Token {
        kind: TokenKind::Plain,
        text: line,
    }]
}

fn count_ascii_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn is_line_comment(lang: Language, bytes: &[u8], i: usize) -> bool {
    match lang {
        Language::Rust
        | Language::TypeScript
        | Language::Go
        | Language::Gleam
        | Language::CLike
        | Language::Json => bytes.get(i) == Some(&b'/') && bytes.get(i + 1) == Some(&b'/'),
        Language::Python | Language::Yaml | Language::Toml | Language::Shell => {
            bytes.get(i) == Some(&b'#')
        }
        Language::Sql => bytes.get(i) == Some(&b'-') && bytes.get(i + 1) == Some(&b'-'),
        Language::Markdown | Language::Plain => false,
    }
}

fn is_string_quote(lang: Language) -> bool {
    matches!(
        lang,
        Language::TypeScript
            | Language::Python
            | Language::Yaml
            | Language::Toml
            | Language::Shell
            | Language::Sql
            | Language::CLike
            | Language::Go
    )
}

fn scan_string(bytes: &[u8], start: usize, quote: u8, allow_escape: bool) -> usize {
    let mut i = start + 1;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
        } else if allow_escape && b == b'\\' {
            escaped = true;
        } else if b == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_rust_char_or_lifetime(line: &str, start: usize) -> Option<usize> {
    let rest = &line[start + 1..];
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if first == '\\' {
        let (_, _) = chars.next()?;
        for (off, ch) in chars {
            if ch == '\'' {
                return Some(start + 1 + off + 1);
            }
            if off > 12 {
                return None;
            }
        }
        return None;
    }
    if let Some((off, second)) = chars.next() {
        if second == '\'' {
            return Some(start + 1 + off + 1);
        }
    }
    if first.is_ascii_alphabetic() || first == '_' {
        let bytes = line.as_bytes();
        let end = scan_ident(bytes, start + 1);
        return Some(end);
    }
    None
}

fn scan_number(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_hexdigit() || b == b'_' || b == b'.' || b == b'x' || b == b'X' || b == b'b' {
            i += 1;
        } else {
            break;
        }
    }
    i
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn scan_ident(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() && is_ident_continue(bytes[i]) {
        i += 1;
    }
    i
}

fn is_operator_byte(b: u8) -> bool {
    matches!(
        b,
        b'=' | b'+' | b'-' | b'*' | b'/' | b'%' | b'!' | b'<' | b'>' | b'&' | b'|' | b'^' | b'?'
    )
}

fn is_pascal_type(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase() && chars.any(|c| c.is_ascii_lowercase())
}

fn is_builtin_type(lang: Language, word: &str) -> bool {
    match lang {
        Language::Rust => matches!(
            word,
            "bool"
                | "char"
                | "str"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "usize"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "isize"
                | "f32"
                | "f64"
                | "Self"
                | "Option"
                | "Result"
                | "Vec"
                | "String"
                | "Box"
        ),
        Language::TypeScript => matches!(
            word,
            "string" | "number" | "boolean" | "void" | "unknown" | "never" | "any" | "Promise"
        ),
        Language::Go => matches!(
            word,
            "string" | "int" | "int64" | "uint" | "byte" | "rune" | "bool" | "error" | "any"
        ),
        Language::Python => matches!(
            word,
            "str" | "int" | "float" | "bool" | "list" | "dict" | "set" | "tuple" | "None"
        ),
        _ => false,
    }
}

fn is_keyword(lang: Language, word: &str) -> bool {
    match lang {
        Language::Rust => matches!(
            word,
            "as" | "async"
                | "await"
                | "break"
                | "const"
                | "continue"
                | "crate"
                | "dyn"
                | "else"
                | "enum"
                | "extern"
                | "false"
                | "fn"
                | "for"
                | "if"
                | "impl"
                | "in"
                | "let"
                | "loop"
                | "match"
                | "mod"
                | "move"
                | "mut"
                | "pub"
                | "ref"
                | "return"
                | "self"
                | "static"
                | "struct"
                | "super"
                | "trait"
                | "true"
                | "type"
                | "unsafe"
                | "use"
                | "where"
                | "while"
        ),
        Language::TypeScript => matches!(
            word,
            "async"
                | "await"
                | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "continue"
                | "default"
                | "else"
                | "enum"
                | "export"
                | "extends"
                | "false"
                | "finally"
                | "for"
                | "from"
                | "function"
                | "if"
                | "implements"
                | "import"
                | "in"
                | "interface"
                | "let"
                | "new"
                | "null"
                | "of"
                | "private"
                | "protected"
                | "public"
                | "readonly"
                | "return"
                | "static"
                | "switch"
                | "this"
                | "throw"
                | "true"
                | "try"
                | "type"
                | "typeof"
                | "undefined"
                | "var"
                | "while"
        ),
        Language::Python => matches!(
            word,
            "and"
                | "as"
                | "assert"
                | "async"
                | "await"
                | "break"
                | "class"
                | "continue"
                | "def"
                | "del"
                | "elif"
                | "else"
                | "except"
                | "False"
                | "finally"
                | "for"
                | "from"
                | "global"
                | "if"
                | "import"
                | "in"
                | "is"
                | "lambda"
                | "nonlocal"
                | "not"
                | "or"
                | "pass"
                | "raise"
                | "return"
                | "True"
                | "try"
                | "while"
                | "with"
                | "yield"
        ),
        Language::Go => matches!(
            word,
            "break"
                | "case"
                | "chan"
                | "const"
                | "continue"
                | "default"
                | "defer"
                | "else"
                | "false"
                | "for"
                | "func"
                | "go"
                | "if"
                | "import"
                | "interface"
                | "map"
                | "nil"
                | "package"
                | "range"
                | "return"
                | "select"
                | "struct"
                | "switch"
                | "true"
                | "type"
                | "var"
        ),
        Language::Gleam => matches!(
            word,
            "as" | "assert"
                | "case"
                | "const"
                | "fn"
                | "if"
                | "import"
                | "let"
                | "opaque"
                | "panic"
                | "pub"
                | "todo"
                | "type"
                | "use"
                | "True"
                | "False"
        ),
        Language::Yaml | Language::Json | Language::Toml => {
            matches!(word, "true" | "false" | "null" | "yes" | "no")
        }
        Language::Shell => matches!(
            word,
            "if" | "then"
                | "else"
                | "elif"
                | "fi"
                | "for"
                | "in"
                | "do"
                | "done"
                | "case"
                | "esac"
                | "while"
                | "function"
                | "export"
                | "local"
                | "return"
                | "set"
        ),
        Language::Sql => matches!(
            word.to_ascii_uppercase().as_str(),
            "SELECT"
                | "FROM"
                | "WHERE"
                | "INSERT"
                | "INTO"
                | "UPDATE"
                | "DELETE"
                | "CREATE"
                | "TABLE"
                | "JOIN"
                | "LEFT"
                | "INNER"
                | "ON"
                | "AND"
                | "OR"
                | "NOT"
                | "NULL"
                | "ORDER"
                | "BY"
                | "GROUP"
                | "LIMIT"
        ),
        Language::CLike => matches!(
            word,
            "auto"
                | "bool"
                | "break"
                | "case"
                | "class"
                | "const"
                | "continue"
                | "default"
                | "else"
                | "enum"
                | "false"
                | "fn"
                | "for"
                | "if"
                | "int"
                | "namespace"
                | "new"
                | "null"
                | "nullptr"
                | "private"
                | "public"
                | "pub"
                | "return"
                | "static"
                | "struct"
                | "switch"
                | "template"
                | "this"
                | "true"
                | "typedef"
                | "using"
                | "var"
                | "void"
                | "while"
        ),
        Language::Markdown | Language::Plain => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlight_always_preserves_exact_input_text() {
        let samples = [
            (
                Language::Rust,
                "pub fn check<'a>(x: &str) -> Option<usize> { println!(\"héllo {}\", 42); // note }",
            ),
            (Language::Rust, "#[derive(Debug, Clone)]"),
            (
                Language::TypeScript,
                "export const count: number = fetchData('url') + 1; // ok",
            ),
            (Language::Python, "def run(x: int) -> bool: return x > 0 # check"),
            (Language::Yaml, "  security: [claude, anthropic:sonnet] # route"),
            (Language::Sql, "SELECT id FROM users WHERE active = true -- comment"),
            (Language::Rust, "let lone = '; // odd"),
        ];

        for (lang, line) in samples {
            let tokens = highlight_line(lang, line);
            let reconstructed: String = tokens.iter().map(|t| t.text).collect();
            assert_eq!(reconstructed, line, "round-trip failed for {lang:?}");
        }
    }

    #[test]
    fn classifies_rust_keywords_macros_strings_and_comments() {
        let tokens = highlight_line(Language::Rust, "let msg = format!(\"hi\"); // ok");
        assert!(tokens
            .iter()
            .any(|t| t.kind == TokenKind::Keyword && t.text == "let"));
        assert!(tokens
            .iter()
            .any(|t| t.kind == TokenKind::Macro && t.text == "format!"));
        assert!(tokens
            .iter()
            .any(|t| t.kind == TokenKind::String && t.text == "\"hi\""));
        assert!(tokens
            .iter()
            .any(|t| t.kind == TokenKind::Comment && t.text == "// ok"));
    }

    #[test]
    fn detects_languages_from_paths() {
        assert_eq!(
            detect_language("crates/pruenzli-core/src/lib.rs"),
            Language::Rust
        );
        assert_eq!(detect_language("apps/web/App.tsx"), Language::TypeScript);
        assert_eq!(detect_language(".pruenzli.yml"), Language::Yaml);
        assert_eq!(detect_language("Cargo.toml"), Language::Toml);
    }

    #[test]
    fn handles_escaped_single_quotes_unicode_rust_chars_and_markdown() {
        let py = highlight_line(Language::Python, "s = 'it\\'s ok'");
        assert!(py
            .iter()
            .any(|t| t.kind == TokenKind::String && t.text == "'it\\'s ok'"));

        let rs = highlight_line(Language::Rust, "let c = '\\u{1F600}'; let e = 'é';");
        assert!(rs
            .iter()
            .any(|t| t.kind == TokenKind::String && t.text == "'\\u{1F600}'"));
        assert!(rs
            .iter()
            .any(|t| t.kind == TokenKind::String && t.text == "'é'"));

        assert!(highlight_line(Language::Rust, "").is_empty());
        let md = highlight_line(Language::Markdown, "## Heading");
        assert_eq!(md[0].kind, TokenKind::Keyword);
        let md_fence = highlight_line(Language::Markdown, "```rust");
        assert_eq!(md_fence[0].kind, TokenKind::Attribute);
    }
}
