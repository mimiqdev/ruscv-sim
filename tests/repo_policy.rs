//! Repository policy checks.
//!
//! Each test enforces a rule that used to live only as prose in `AGENTS.md`
//! or the documentation policy. A failure names the offending file; fix the
//! file rather than adding an exception here.

use std::fs;
use std::path::{Path, PathBuf};

/// Byte budget for the root agent instructions. Shrink it when the file
/// shrinks; raise it only with a reason that a check cannot express.
const AGENTS_MD_BUDGET: usize = 1_500;

/// Line budget for an inline `#[cfg(test)] mod ... { ... }` block inside a
/// production file under `src/`. Larger white-box unit test modules belong in a
/// sibling `*_tests.rs` (or `tests.rs` for `mod.rs`) file wired with
/// `#[cfg(test)] #[path = "..."] mod tests;`.
const MAX_INLINE_TEST_LINES: usize = 400;

/// Markdown files allowed at the repository root. Investigation notes,
/// reports and agent scratch do not belong there.
const ROOT_MARKDOWN: &[&str] = &[
    "AGENTS.md",
    "CHANGELOG.md",
    "CLAUDE.md",
    "README.md",
    "README-zh.md",
];

/// `Status` values a current document may declare.
const STATUS_VOCABULARY: &[&str] = &["Current", "Draft", "Research", "Accepted", "Historical"];

/// Local, ignored directories that are not part of the source tree.
const SKIPPED_DIRS: &[&str] = &[
    "target",
    ".git",
    ".worktrees",
    ".a5",
    ".a5-upstream",
    ".claude",
];

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if !SKIPPED_DIRS.contains(&name.as_ref()) {
                walk(&path, out);
            }
        } else {
            out.push(path);
        }
    }
}

fn files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk(root(), &mut out);
    out.sort();
    out
}

fn rel(path: &Path) -> String {
    path.strip_prefix(root())
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn markdown() -> Vec<PathBuf> {
    files()
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect()
}

fn is_archived(path: &Path) -> bool {
    rel(path).starts_with("docs/archive/")
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", rel(path)))
}

/// Text outside fenced code blocks and inline code spans.
fn prose(text: &str) -> String {
    let mut out = String::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let mut in_code = false;
        for c in line.chars() {
            if c == '`' {
                in_code = !in_code;
            } else if !in_code {
                out.push(c);
            }
        }
        out.push('\n');
    }
    out
}

/// Value of a header field in any of the forms used here:
/// `**Status:** X`, `| Status | X |` or `- Status: X`.
fn header_field(text: &str, name: &str) -> Option<String> {
    text.lines().take(40).find_map(|line| {
        let line = line
            .trim()
            .trim_start_matches(['-', '|', '*', ' '])
            .replace("**", "");
        // The name must be followed by its separator, so prose that merely
        // starts with the word does not count, and the value must be present.
        let rest = line.strip_prefix(name)?.trim_start();
        let rest = rest.strip_prefix(':').or_else(|| rest.strip_prefix('|'))?;
        let value = rest
            .trim_start_matches([':', '|', ' '])
            .split_whitespace()
            .next()?;
        Some(value.to_string())
    })
}

fn link_targets(text: &str) -> Vec<String> {
    let text = prose(text);
    let mut out = Vec::new();
    let mut rest = text.as_str();
    while let Some(i) = rest.find("](") {
        rest = &rest[i + 2..];
        let end = rest
            .find(|c: char| c == ')' || c.is_whitespace())
            .unwrap_or(rest.len());
        out.push(rest[..end].to_string());
        rest = &rest[end..];
    }
    out
}

#[test]
fn current_docs_declare_status_and_authority() {
    let mut bad = Vec::new();
    for path in markdown() {
        let name = rel(&path);
        if !name.starts_with("docs/") || is_archived(&path) {
            continue;
        }
        let text = read(&path);
        let status = header_field(&text, "Status");
        let status_ok = status
            .as_deref()
            .is_some_and(|s| STATUS_VOCABULARY.contains(&s.trim_end_matches([',', ';', '.'])));
        if !status_ok || header_field(&text, "Authority").is_none() {
            bad.push(format!("{name}: Status={status:?}"));
        }
    }
    assert!(
        bad.is_empty(),
        "documents under docs/ (outside archive/) need a `Status` from {STATUS_VOCABULARY:?} \
         and an `Authority` header field:\n{}",
        bad.join("\n")
    );
}

#[test]
fn relative_markdown_links_resolve() {
    let mut bad = Vec::new();
    for path in markdown() {
        if is_archived(&path) {
            continue;
        }
        let dir = path.parent().unwrap();
        for target in link_targets(&read(&path)) {
            let file = target.split('#').next().unwrap_or("");
            if file.is_empty() || file.contains("://") || file.starts_with("mailto:") {
                continue;
            }
            if !dir.join(file).exists() {
                bad.push(format!("{}: {target}", rel(&path)));
            }
        }
    }
    assert!(bad.is_empty(), "broken relative links:\n{}", bad.join("\n"));
}

#[test]
fn workflow_actions_are_pinned_to_commits() {
    let mut bad = Vec::new();
    for path in files() {
        let name = rel(&path);
        if !name.starts_with(".github/") || !(name.ends_with(".yml") || name.ends_with(".yaml")) {
            continue;
        }
        for (n, line) in read(&path).lines().enumerate() {
            let Some(spec) = line
                .trim()
                .trim_start_matches('-')
                .trim_start()
                .strip_prefix("uses:")
            else {
                continue;
            };
            let spec = spec.split(" #").next().unwrap_or("");
            let spec = spec.trim().trim_matches(['"', '\'']);
            let pinned = spec.starts_with("./")
                || spec.rsplit_once('@').is_some_and(|(_, rev)| {
                    rev.len() == 40 && rev.chars().all(|c| c.is_ascii_hexdigit())
                });
            if !pinned {
                bad.push(format!("{name}:{}: {spec}", n + 1));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "pin every external action to a full commit SHA:\n{}",
        bad.join("\n")
    );
}

#[test]
fn agents_md_is_small_and_its_paths_exist() {
    let path = root().join("AGENTS.md");
    let text = read(&path);
    assert!(
        text.len() <= AGENTS_MD_BUDGET,
        "AGENTS.md is {} bytes, over the {AGENTS_MD_BUDGET}-byte budget; move rules into checks",
        text.len()
    );
    let mut missing = Vec::new();
    for (_, span) in code_spans(&text) {
        let looks_like_path = !span.contains([' ', '*', '<', '$'])
            && (span.contains('/') || span.ends_with(".md") || span.ends_with(".sh"));
        if looks_like_path && !root().join(span.trim_end_matches('/')).exists() {
            missing.push(span.to_string());
        }
    }
    for target in link_targets(&text) {
        if !target.contains("://") && !root().join(target.split('#').next().unwrap()).exists() {
            missing.push(target);
        }
    }
    assert!(
        missing.is_empty(),
        "AGENTS.md names missing paths: {missing:?}"
    );
}

#[test]
fn no_agent_scratch_or_root_reports() {
    let mut bad = Vec::new();
    for path in files() {
        let name = rel(&path);
        if name.split('/').any(|part| part == ".audit") {
            bad.push(name.clone());
        }
        let at_root = !name.contains('/');
        if at_root && name.ends_with(".md") && !ROOT_MARKDOWN.contains(&name.as_str()) {
            bad.push(name);
        }
    }
    assert!(
        bad.is_empty(),
        "agent scratch, audit output or root-level reports in the worktree \
         (keep session scratch outside the checkout):\n{}",
        bad.join("\n")
    );
}

#[test]
fn dev_plan_holds_exactly_one_contract() {
    let text = read(&root().join("docs/dev-plan.md"));
    let body = prose(&text);
    let titles = body.lines().filter(|l| l.starts_with("# ")).count();
    assert_eq!(titles, 1, "docs/dev-plan.md must hold exactly one contract");
    assert!(
        header_field(&text, "Status").is_some(),
        "dev-plan needs a Status"
    );
    assert!(
        header_field(&text, "Authority").is_some(),
        "dev-plan needs an Authority"
    );
    let headings: Vec<String> = body
        .lines()
        .filter(|l| l.starts_with("## "))
        .map(str::to_lowercase)
        .collect();
    for required in [
        &["objective"][..],
        &["acceptance"],
        &["exclusion", "non-goal"],
    ] {
        assert!(
            headings
                .iter()
                .any(|h| required.iter().any(|word| h.contains(word))),
            "docs/dev-plan.md needs a section heading containing one of {required:?}"
        );
    }
}

/// Each top-level module says what it is, so the source tree is its own map.
#[test]
fn top_level_modules_have_doc_summaries() {
    let mut bad = Vec::new();
    for path in files() {
        let name = rel(&path);
        let parts: Vec<&str> = name.split('/').collect();
        let top_level = match parts.as_slice() {
            ["src", file] => file.ends_with(".rs"),
            ["src", _, "mod.rs"] => true,
            _ => false,
        };
        if !top_level || name.ends_with("tests.rs") {
            continue;
        }
        let summary = read(&path).lines().take(12).any(|l| {
            l.strip_prefix("//!")
                .is_some_and(|rest| !rest.trim().is_empty())
        });
        if !summary {
            bad.push(name);
        }
    }
    assert!(
        bad.is_empty(),
        "top-level modules need a `//!` summary in their first lines:\n{}",
        bad.join("\n")
    );
}

/// Inline code spans outside fenced blocks, with their 1-based line numbers.
fn code_spans(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut fenced = false;
    for (i, line) in text.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if !fenced {
            out.extend(line.split('`').skip(1).step_by(2).map(|span| (i + 1, span)));
        }
    }
    out
}

#[test]
fn current_docs_name_existing_paths() {
    let mut missing = Vec::new();
    for path in markdown() {
        let name = rel(&path);
        if is_archived(&path) || name == "CHANGELOG.md" {
            continue;
        }
        let text = read(&path);
        for (line, span) in code_spans(&text) {
            let cited = span.split(':').next().unwrap_or("").trim_end_matches('/');
            let plain = cited
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-./".contains(c));
            let top = cited.split('/').next().unwrap_or("");
            // Only spans rooted in a tracked top-level directory are repo paths;
            // `target/` is build output and others are host or URL paths.
            let repo_path = plain
                && cited.contains('/')
                && top != "target"
                && !top.is_empty()
                && root().join(top).is_dir();
            let here = path.parent().unwrap_or(root());
            if repo_path && !root().join(cited).exists() && !here.join(cited).exists() {
                missing.push(format!("{name}:{line}: {span}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "current docs name paths that do not exist:\n{}",
        missing.join("\n")
    );
}

#[test]
fn rust_sources_cite_existing_docs() {
    let mut missing = Vec::new();
    for path in files() {
        let name = rel(&path);
        let in_scope = ["src/", "tests/", "benches/"]
            .iter()
            .any(|dir| name.starts_with(dir));
        if !in_scope || !name.ends_with(".rs") {
            continue;
        }
        let text = read(&path);
        for (start, _) in text.match_indices("docs/") {
            let cited: String = text[start..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || "_-./".contains(*c))
                .collect();
            let cited = cited.trim_end_matches('.');
            if cited.ends_with(".md") && !root().join(cited).exists() {
                missing.push(format!("{name}: {cited}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "Rust sources cite missing documents; cite code, tests or an ADR instead:\n{}",
        missing.join("\n")
    );
}

#[test]
fn local_gate_matches_ci() {
    let gate = read(&root().join("scripts/check.sh"));
    let ci = read(&root().join(".github/workflows/ci.yml"));
    let commands: Vec<&str> = gate
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("cargo "))
        .collect();
    assert!(
        commands.len() >= 5,
        "scripts/check.sh lost its gate commands"
    );
    for command in commands {
        assert!(
            ci.contains(command),
            "scripts/check.sh runs `{command}` but CI does not"
        );
    }
}

/// Replaces Rust comments, string literals (normal, byte, C, and raw), and
/// char/byte literals with spaces while preserving every newline so 1-based
/// line numbers remain exact.
fn strip_rust_non_code(text: &str) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    let prev_is_ident = |idx: usize| {
        text[..idx]
            .chars()
            .next_back()
            .is_some_and(is_ident_continue)
    };

    while i < len {
        // Line comment: // ... \n
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            out.push(' ');
            out.push(' ');
            i += 2;
            while i < len && bytes[i] != b'\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }

        // Nested block comment: /* ... */
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            out.push(' ');
            out.push(' ');
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    out.push(' ');
                    out.push(' ');
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    out.push(' ');
                    out.push(' ');
                    i += 2;
                } else if bytes[i] == b'\n' {
                    out.push('\n');
                    i += 1;
                } else {
                    out.push(' ');
                    i += 1;
                }
            }
            continue;
        }

        // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
        let raw_r_pos = if bytes[i] == b'r' && !prev_is_ident(i) {
            Some(i)
        } else if (bytes[i] == b'b' || bytes[i] == b'c')
            && !prev_is_ident(i)
            && i + 1 < len
            && bytes[i + 1] == b'r'
        {
            Some(i + 1)
        } else {
            None
        };
        if let Some(r_pos) = raw_r_pos {
            let mut j = r_pos + 1;
            while j < len && bytes[j] == b'#' {
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                let hashes = j - (r_pos + 1);
                for _ in i..=j {
                    out.push(' ');
                }
                i = j + 1;
                while i < len {
                    if bytes[i] == b'"'
                        && i + hashes < len
                        && bytes[i + 1..=i + hashes].iter().all(|&b| b == b'#')
                    {
                        for _ in 0..=hashes {
                            out.push(' ');
                        }
                        i += 1 + hashes;
                        break;
                    }
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    } else {
                        out.push(' ');
                    }
                    i += 1;
                }
                continue;
            }
        }

        // Normal string literal: "..." (also handles b"..." and c"...")
        if bytes[i] == b'"' {
            out.push(' ');
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    out.push(' ');
                    if bytes[i + 1] == b'\n' {
                        out.push('\n');
                    } else {
                        out.push(' ');
                    }
                    i += 2;
                } else if bytes[i] == b'"' {
                    out.push(' ');
                    i += 1;
                    break;
                } else if bytes[i] == b'\n' {
                    out.push('\n');
                    i += 1;
                } else {
                    out.push(' ');
                    i += 1;
                }
            }
            continue;
        }

        // Char or byte literal ('x', '\'', '\u{7b}'), leaving lifetimes ('a, 'static) intact.
        if bytes[i] == b'\'' {
            if i + 1 < len && bytes[i + 1] == b'\\' {
                out.push(' ');
                out.push(' ');
                i += 2;
                if i < len {
                    out.push(if bytes[i] == b'\n' { '\n' } else { ' ' });
                    i += 1;
                }
                while i < len && bytes[i] != b'\'' && bytes[i] != b'\n' {
                    out.push(' ');
                    i += 1;
                }
                if i < len && bytes[i] == b'\'' {
                    out.push(' ');
                    i += 1;
                }
                continue;
            }
            if let Some(ch) = text[i + 1..].chars().next() {
                let next_quote = i + 1 + ch.len_utf8();
                if ch != '\n' && ch != '\'' && next_quote < len && bytes[next_quote] == b'\'' {
                    for _ in i..=next_quote {
                        out.push(' ');
                    }
                    i = next_quote + 1;
                    continue;
                }
            }
        }

        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

#[derive(Debug, PartialEq, Eq)]
enum RustToken<'a> {
    Ident(&'a str),
    Punct(char),
}

/// Rust `Pattern_White_Space` (Rust Reference §Whitespace).
fn is_rust_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{0085}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphabetic() || (!ch.is_ascii() && !is_rust_whitespace(ch))
}

fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphanumeric() || (!ch.is_ascii() && !is_rust_whitespace(ch))
}

fn is_rust_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "as" | "async"
            | "await"
            | "become"
            | "box"
            | "break"
            | "const"
            | "continue"
            | "crate"
            | "do"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "gen"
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
            | "Self"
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
            | "yield"
    )
}

fn rust_tokens(stripped: &str) -> Vec<(RustToken<'_>, usize)> {
    let mut tokens = Vec::new();
    let mut line = 1usize;
    let mut i = 0;

    while i < stripped.len() {
        let rest = &stripped[i..];
        let ch = rest.chars().next().unwrap();
        if ch == '\n' {
            line += 1;
            i += 1;
        } else if is_rust_whitespace(ch) {
            i += ch.len_utf8();
        } else if ch == 'r'
            && rest.starts_with("r#")
            && rest[2..].chars().next().is_some_and(is_ident_start)
        {
            let start = i;
            i += 2;
            while let Some(c) = stripped[i..].chars().next() {
                if is_ident_continue(c) {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push((RustToken::Ident(&stripped[start..i]), line));
        } else if is_ident_start(ch) {
            let start = i;
            i += ch.len_utf8();
            while let Some(c) = stripped[i..].chars().next() {
                if is_ident_continue(c) {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push((RustToken::Ident(&stripped[start..i]), line));
        } else if ch.is_ascii_digit() {
            i += 1;
            while let Some(c) = stripped[i..].chars().next() {
                if c.is_ascii_alphanumeric() || c == '_' {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
        } else {
            tokens.push((RustToken::Punct(ch), line));
            i += ch.len_utf8();
        }
    }

    tokens
}

/// Evaluates a Rust `cfg(...)` predicate in Kleene 3-valued logic where bare
/// `test` has truth value `test_val` and all other predicates are unknown (`None`).
fn eval_cfg_predicate(
    tokens: &[(RustToken<'_>, usize)],
    pos: &mut usize,
    test_val: bool,
) -> Option<bool> {
    let (RustToken::Ident(raw_name), _) = *tokens.get(*pos)? else {
        return None;
    };
    let name = raw_name.strip_prefix("r#").unwrap_or(raw_name);
    *pos += 1;

    // Key-value predicate: `ident = ...` (string values were stripped to spaces).
    if matches!(tokens.get(*pos), Some((RustToken::Punct('='), _))) {
        *pos += 1;
        while *pos < tokens.len() && !matches!(tokens[*pos].0, RustToken::Punct(',' | ')')) {
            *pos += 1;
        }
        return None;
    }

    // Compound predicate: `all(...)`, `any(...)`, `not(...)`.
    if matches!(tokens.get(*pos), Some((RustToken::Punct('('), _))) {
        *pos += 1;
        let mut args = Vec::new();
        while *pos < tokens.len() && tokens[*pos].0 != RustToken::Punct(')') {
            args.push(eval_cfg_predicate(tokens, pos, test_val));
            if matches!(tokens.get(*pos), Some((RustToken::Punct(','), _))) {
                *pos += 1;
            } else {
                break;
            }
        }
        if matches!(tokens.get(*pos), Some((RustToken::Punct(')'), _))) {
            *pos += 1;
        }
        return match name {
            "not" => args.first().copied().flatten().map(|b| !b),
            "all" => {
                if args.contains(&Some(false)) {
                    Some(false)
                } else if args.iter().all(|v| *v == Some(true)) {
                    Some(true)
                } else {
                    None
                }
            }
            "any" => {
                if args.contains(&Some(true)) {
                    Some(true)
                } else if args.iter().all(|v| *v == Some(false)) {
                    Some(false)
                } else {
                    None
                }
            }
            _ => None,
        };
    }

    match (raw_name, name) {
        (_, "test") => Some(test_val),
        ("true", _) => Some(true),
        ("false", _) => Some(false),
        _ => None,
    }
}

/// Returns true if an outer attribute body inside `#[ ... ]` is a `cfg(...)`
/// predicate that can only evaluate true when `test` is enabled.
fn attr_enables_cfg_test(tokens: &[(RustToken<'_>, usize)]) -> bool {
    let Some((RustToken::Ident(raw_attr), _)) = tokens.first() else {
        return false;
    };
    if raw_attr.strip_prefix("r#").unwrap_or(raw_attr) != "cfg" {
        return false;
    }
    let Some((RustToken::Punct('('), _)) = tokens.get(1) else {
        return false;
    };
    let mut pos_false = 2usize;
    let when_false = eval_cfg_predicate(tokens, &mut pos_false, false);
    let mut pos_true = 2usize;
    let when_true = eval_cfg_predicate(tokens, &mut pos_true, true);
    when_false == Some(false) && when_true != Some(false)
}

fn skip_balanced(
    tokens: &[(RustToken<'_>, usize)],
    start: usize,
    open: char,
    close: char,
) -> usize {
    let mut j = start + 1;
    let mut depth = 1usize;
    while j < tokens.len() && depth > 0 {
        match tokens[j].0 {
            RustToken::Punct(c) if c == open => depth += 1,
            RustToken::Punct(c) if c == close => depth -= 1,
            _ => {}
        }
        j += 1;
    }
    j
}

/// Finds inline `#[cfg(test)] mod <name> { ... }` blocks and returns
/// `(module_name, mod_start_line, line_count)` for each one.
fn inline_cfg_test_modules(text: &str) -> Vec<(String, usize, usize)> {
    let stripped = strip_rust_non_code(text);
    let tokens = rust_tokens(&stripped);
    let mut found = Vec::new();
    let mut i = 0;
    let mut has_cfg_test = false;

    while i < tokens.len() {
        // Outer attribute: #[ ... ] (ignore inner #![ ... ]).
        if tokens[i].0 == RustToken::Punct('#')
            && matches!(tokens.get(i + 1), Some((RustToken::Punct('['), _)))
        {
            let attr_start = i + 2;
            let mut j = attr_start;
            let mut depth = 1usize;
            while j < tokens.len() && depth > 0 {
                match tokens[j].0 {
                    RustToken::Punct('[') => depth += 1,
                    RustToken::Punct(']') => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 {
                let attr_end = j - 1;
                if attr_enables_cfg_test(&tokens[attr_start..attr_end]) {
                    has_cfg_test = true;
                }
            }
            i = j;
            continue;
        }

        // Skip macro invocations (`foo!(...)`, `foo![...]`, `foo!{...}`, and
        // `macro_rules! foo { ... }`) so macro inputs are not misread as items,
        // without misclassifying unary `!` after keywords (`if !flag { ... }`).
        if let RustToken::Ident(macro_name) = tokens[i].0 {
            if !is_rust_keyword(macro_name)
                && matches!(tokens.get(i + 1), Some((RustToken::Punct('!'), _)))
            {
                let mut delim_idx = i + 2;
                if macro_name == "macro_rules"
                    && matches!(tokens.get(delim_idx), Some((RustToken::Ident(_), _)))
                {
                    delim_idx += 1;
                }
                if let Some((RustToken::Punct(open), _)) = tokens.get(delim_idx) {
                    let close = match open {
                        '(' => Some(')'),
                        '[' => Some(']'),
                        '{' => Some('}'),
                        _ => None,
                    };
                    if let Some(close) = close {
                        has_cfg_test = false;
                        i = skip_balanced(&tokens, delim_idx, *open, close);
                        continue;
                    }
                }
            }
        }

        if has_cfg_test {
            // Skip visibility modifiers between attributes and `mod`.
            if tokens[i].0 == RustToken::Ident("pub") {
                i += 1;
                if matches!(tokens.get(i), Some((RustToken::Punct('('), _))) {
                    i = skip_balanced(&tokens, i, '(', ')');
                }
                continue;
            }

            if tokens[i].0 == RustToken::Ident("mod") {
                let start_line = tokens[i].1;
                if let Some((RustToken::Ident(name), _)) = tokens.get(i + 1) {
                    if matches!(tokens.get(i + 2), Some((RustToken::Punct('{'), _))) {
                        let mut j = i + 3;
                        let mut depth = 1usize;
                        let mut end_line = start_line;
                        while j < tokens.len() && depth > 0 {
                            match tokens[j].0 {
                                RustToken::Punct('{') => depth += 1,
                                RustToken::Punct('}') => {
                                    depth -= 1;
                                    if depth == 0 {
                                        end_line = tokens[j].1;
                                    }
                                }
                                _ => {}
                            }
                            j += 1;
                        }
                        found.push(((*name).to_string(), start_line, end_line - start_line + 1));
                        has_cfg_test = false;
                        i = j;
                        continue;
                    }
                }
            }

            has_cfg_test = false;
        }

        i += 1;
    }

    found
}

fn is_dedicated_test_file(rel_path: &str) -> bool {
    let file_name = Path::new(rel_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    file_name == "tests.rs"
        || file_name.ends_with("_tests.rs")
        || file_name == "test_support.rs"
        || rel_path.split('/').any(|part| part == "tests")
}

#[test]
fn inline_test_scanner_handles_literals_comments_and_out_of_line_mods() {
    let sample = r###"
// #[cfg(test)] mod commented_out { }
/* #[cfg(test)] /* nested { */ mod block_commented { } */
#[cfg(not(test))]
mod prod_only {
    fn f<'a>(_x: &'a str) {}
}
#[cfg(any(test, feature = "capi"))]
mod shared_with_feature {
    fn g() {}
}
#[cfg(feature = "test")]
mod feature_named_test {
    fn h() {}
}
#[cfg(test = "enabled")]
mod kv_named_test {
    fn k() {}
}
#[cfg(test)]
fn helper_not_a_mod() {}

#[cfg(test)]
#[path = "foo_tests.rs"]
mod external_tests;

discard!(
    #[cfg(test)]
    mod macro_arg_parens {
        fn ignored() {}
    }
);
discard![
    #[cfg(test)]
    mod macro_arg_brackets {
        fn ignored() {}
    }
];
discard! {
    #[cfg(test)]
    mod macro_arg_braces {
        fn ignored() {}
    }
}

#[cfg(all(test, target_os = "linux"))]
mod compound_tests {
    fn linux_only() {}
}
#[cfg(any(test))]
mod singleton_any_tests {
    fn ok() {}
}
#[cfg(not(not(test)))]
mod double_neg_tests {
    fn ok() {}
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod inline_tests {
    fn tricky<'a>(_s: &'a str) {
        let _a = '}';
        let _b = '\'';
        let _c = "}";
        let _d = r#"}"#;
        let _e = br##"}"##;
        /* } */
    }
}
"###;
    let mods = inline_cfg_test_modules(sample);
    assert_eq!(
        mods,
        vec![
            ("compound_tests".to_string(), 47, 3),
            ("singleton_any_tests".to_string(), 51, 3),
            ("double_neg_tests".to_string(), 55, 3),
            ("inline_tests".to_string(), 61, 10),
        ]
    );
}

#[test]
fn inline_test_scanner_catches_unicode_and_raw_idents_and_ignores_macro_401_lines() {
    let body = "    fn pad() {}\n".repeat(MAX_INLINE_TEST_LINES - 1);

    let unicode_src = format!("#[cfg(test)]\nmod café {{\n{body}}}\n");
    let unicode_mods = inline_cfg_test_modules(&unicode_src);
    assert_eq!(
        unicode_mods,
        vec![("café".to_string(), 2, MAX_INLINE_TEST_LINES + 1)]
    );

    // Decomposed Unicode identifier (`e` + U+0301 combining acute accent).
    let decomposed_src = format!("#[cfg(test)]\nmod cafe\u{0301} {{\n{body}}}\n");
    assert_eq!(
        inline_cfg_test_modules(&decomposed_src),
        vec![("cafe\u{0301}".to_string(), 2, MAX_INLINE_TEST_LINES + 1)]
    );

    let raw_ident_src = format!("#[cfg(test)]\nmod r#type {{\n{body}}}\n");
    let raw_ident_mods = inline_cfg_test_modules(&raw_ident_src);
    assert_eq!(
        raw_ident_mods,
        vec![("r#type".to_string(), 2, MAX_INLINE_TEST_LINES + 1)]
    );

    // Pattern_White_Space separators U+200E (LRM) and U+200F (RLM) are valid
    // Rust token separators between `mod` and its name.
    for sep in ['\u{200E}', '\u{200F}'] {
        let sep_src = format!("#[cfg(test)]\nmod{sep}bidi_sep {{\n{body}}}\n");
        assert_eq!(
            inline_cfg_test_modules(&sep_src),
            vec![("bidi_sep".to_string(), 2, MAX_INLINE_TEST_LINES + 1)]
        );
    }

    // Unary `!` after control-flow keywords must not be mistaken for a macro,
    // including when the module lives inside the parenthesized negated block.
    let if_bang_src = format!("fn f(flag: bool) {{\n    if !flag {{\n        #[cfg(test)]\n        mod local {{\n{body}        }}\n    }}\n}}\n");
    assert_eq!(
        inline_cfg_test_modules(&if_bang_src),
        vec![("local".to_string(), 4, MAX_INLINE_TEST_LINES + 1)]
    );
    let if_bang_paren_src = format!("fn f(flag: bool) {{\n    if !({{\n        #[cfg(test)]\n        mod local_paren {{\n{body}        }}\n        flag\n    }}) {{}}\n}}\n");
    assert_eq!(
        inline_cfg_test_modules(&if_bang_paren_src),
        vec![("local_paren".to_string(), 4, MAX_INLINE_TEST_LINES + 1)]
    );

    // `cfg(any(test, false))` and `cfg(r#test)` are equivalent to `cfg(test)`.
    let any_false_src = format!("#[cfg(any(test, false))]\nmod any_false {{\n{body}}}\n");
    assert_eq!(
        inline_cfg_test_modules(&any_false_src),
        vec![("any_false".to_string(), 2, MAX_INLINE_TEST_LINES + 1)]
    );
    let raw_cfg_test_src = format!("#[cfg(r#test)]\nmod raw_test_cfg {{\n{body}}}\n");
    assert_eq!(
        inline_cfg_test_modules(&raw_cfg_test_src),
        vec![("raw_test_cfg".to_string(), 2, MAX_INLINE_TEST_LINES + 1)]
    );
    let any_true_src = format!("#[cfg(any(test, true))]\nmod always_on {{\n{body}}}\n");
    assert!(inline_cfg_test_modules(&any_true_src).is_empty());

    let macro_src = format!("discard!(\n#[cfg(test)]\nmod example {{\n{body}}}\n);\n");
    assert!(inline_cfg_test_modules(&macro_src).is_empty());

    // Malformed / truncated inputs must never panic.
    for truncated in ["#[", "#[cfg(", "#[cfg(test)] mod unclosed {", "r#"] {
        let _ = inline_cfg_test_modules(truncated);
    }
}

#[test]
fn inline_test_modules_stay_within_budget() {
    let mut oversized = Vec::new();
    for path in files() {
        let name = rel(&path);
        if !name.starts_with("src/") || !name.ends_with(".rs") || is_dedicated_test_file(&name) {
            continue;
        }
        let text = read(&path);
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("unit");
        let suggestion = if stem == "mod" {
            "#[cfg(test)] mod tests; (in sibling tests.rs)".to_string()
        } else {
            format!("#[cfg(test)] #[path = \"{stem}_tests.rs\"] mod tests;")
        };
        for (mod_name, start_line, line_count) in inline_cfg_test_modules(&text) {
            if line_count > MAX_INLINE_TEST_LINES {
                oversized.push(format!(
                    "{name}:{start_line}: inline `mod {mod_name}` is {line_count} lines \
                     (budget: {MAX_INLINE_TEST_LINES}); extract to a sibling file with `{suggestion}`"
                ));
            }
        }
    }
    assert!(
        oversized.is_empty(),
        "oversized inline `#[cfg(test)]` modules in `src/`:\n{}",
        oversized.join("\n")
    );
}

fn is_item_start(tokens: &[(RustToken<'_>, usize)], start: usize) -> bool {
    let mut k = start;
    if matches!(tokens.get(k), Some((RustToken::Ident("pub"), _))) {
        k += 1;
        if matches!(tokens.get(k), Some((RustToken::Punct('('), _))) {
            k = skip_balanced(tokens, k, '(', ')');
        }
    }
    matches!(
        tokens.get(k),
        Some((
            RustToken::Ident(
                "fn" | "struct"
                    | "enum"
                    | "trait"
                    | "impl"
                    | "mod"
                    | "type"
                    | "const"
                    | "static"
                    | "use"
                    | "extern"
                    | "unsafe"
                    | "async"
                    | "macro_rules"
            ),
            _
        ))
    )
}

/// Returns true when `<` at `start` has a matching `>` before any `;` or
/// unmatched closing delimiter, distinguishing generic type arguments like
/// `Result<u8, Error>` from comparison operators like `a < b,`.
fn has_matching_angle(tokens: &[(RustToken<'_>, usize)], start: usize) -> bool {
    let mut j = start + 1;
    let mut angle = 1usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    while j < tokens.len() {
        match tokens[j].0 {
            RustToken::Punct('(') => paren += 1,
            RustToken::Punct(')') => {
                if paren == 0 {
                    return false;
                }
                paren -= 1;
            }
            RustToken::Punct('[') => bracket += 1,
            RustToken::Punct(']') => {
                if bracket == 0 {
                    return false;
                }
                bracket -= 1;
            }
            RustToken::Punct('{') => brace += 1,
            RustToken::Punct('}') => {
                if brace == 0 {
                    return false;
                }
                brace -= 1;
            }
            RustToken::Punct(';') if paren == 0 && bracket == 0 && brace == 0 => return false,
            RustToken::Punct('<') if paren == 0 && bracket == 0 && brace == 0 => angle += 1,
            RustToken::Punct('>')
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && !matches!(
                        tokens.get(j.saturating_sub(1)),
                        Some((RustToken::Punct('=' | '-'), _))
                    ) =>
            {
                angle -= 1;
                if angle == 0 {
                    return true;
                }
            }
            _ => {}
        }
        j += 1;
    }
    false
}

fn non_test_tokens<'a>(stripped: &'a str) -> Vec<(RustToken<'a>, usize)> {
    let tokens = rust_tokens(stripped);
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut has_cfg_test = false;

    while i < tokens.len() {
        // Outer attribute `#[ ... ]`: propagate `#[cfg(test)]` across stacked attributes.
        if tokens[i].0 == RustToken::Punct('#')
            && matches!(tokens.get(i + 1), Some((RustToken::Punct('['), _)))
        {
            let attr_start = i + 2;
            let j = skip_balanced(&tokens, i + 1, '[', ']');
            if j > attr_start && attr_enables_cfg_test(&tokens[attr_start..j - 1]) {
                has_cfg_test = true;
            }
            i = j;
            continue;
        }

        if has_cfg_test {
            // Skip one complete `#[cfg(test)]`-gated item, statement, field,
            // variant, or match arm.
            let is_item = is_item_start(&tokens, i);
            let mut paren = 0usize;
            let mut bracket = 0usize;
            let mut brace = 0usize;
            let mut angle = 0usize;
            let mut is_use_item = false;
            let mut j = i;
            while j < tokens.len() {
                match tokens[j].0 {
                    RustToken::Ident("use") if paren == 0 && bracket == 0 && brace == 0 => {
                        is_use_item = true;
                    }
                    RustToken::Punct('(') => paren += 1,
                    RustToken::Punct(')') => {
                        if paren == 0 {
                            // Unmatched closing delimiter belongs to the enclosing
                            // construct; stop without consuming it.
                            break;
                        }
                        paren -= 1;
                    }
                    RustToken::Punct('[') => bracket += 1,
                    RustToken::Punct(']') => {
                        if bracket == 0 {
                            break;
                        }
                        bracket -= 1;
                    }
                    RustToken::Punct('{') if paren == 0 && bracket == 0 && brace == 0 => {
                        if is_use_item {
                            brace += 1;
                        } else {
                            j = skip_balanced(&tokens, j, '{', '}');
                            if matches!(tokens.get(j), Some((RustToken::Punct(';' | ','), _))) {
                                j += 1;
                            }
                            break;
                        }
                    }
                    RustToken::Punct('{') => brace += 1,
                    RustToken::Punct('}') => {
                        if brace == 0 {
                            // Unmatched `}` ends the enclosing struct, enum,
                            // struct literal, or match; stop without consuming it.
                            break;
                        }
                        brace -= 1;
                    }
                    RustToken::Punct('<')
                        if !is_item
                            && paren == 0
                            && bracket == 0
                            && brace == 0
                            && (angle > 0 || has_matching_angle(&tokens, j)) =>
                    {
                        angle += 1;
                    }
                    RustToken::Punct('>')
                        if !is_item
                            && paren == 0
                            && bracket == 0
                            && brace == 0
                            && angle > 0
                            && !matches!(
                                tokens.get(j.saturating_sub(1)),
                                Some((RustToken::Punct('=' | '-'), _))
                            ) =>
                    {
                        angle -= 1;
                    }
                    RustToken::Punct(',')
                        if !is_item && paren == 0 && bracket == 0 && brace == 0 && angle == 0 =>
                    {
                        j += 1;
                        break;
                    }
                    RustToken::Punct(';') if paren == 0 && bracket == 0 && brace == 0 => {
                        j += 1;
                        break;
                    }
                    _ => {}
                }
                j += 1;
            }
            has_cfg_test = false;
            i = j;
            continue;
        }

        out.push((
            match tokens[i].0 {
                RustToken::Ident(s) => RustToken::Ident(s),
                RustToken::Punct(c) => RustToken::Punct(c),
            },
            tokens[i].1,
        ));
        i += 1;
    }

    out
}

fn find_forbidden_crate_refs(text: &str, forbidden_roots: &[&str]) -> Vec<(usize, String)> {
    let stripped = strip_rust_non_code(text);
    let tokens = non_test_tokens(&stripped);
    let mut hits = Vec::new();
    let mut i = 0usize;

    while i < tokens.len() {
        if tokens[i].0 == RustToken::Ident("crate")
            && matches!(tokens.get(i + 1), Some((RustToken::Punct(':'), _)))
            && matches!(tokens.get(i + 2), Some((RustToken::Punct(':'), _)))
        {
            match tokens.get(i + 3) {
                Some((RustToken::Ident(raw), line)) => {
                    let target = raw.strip_prefix("r#").unwrap_or(raw);
                    if forbidden_roots.contains(&target) {
                        hits.push((*line, format!("crate::{target}")));
                    }
                }
                Some((RustToken::Punct('{'), _)) => {
                    let end = skip_balanced(&tokens, i + 3, '{', '}');
                    let mut depth = 1usize;
                    let mut expect_root = true;
                    let mut k = i + 4;
                    while k < end.saturating_sub(1) {
                        match tokens[k].0 {
                            RustToken::Punct('{') => {
                                depth += 1;
                                expect_root = false;
                            }
                            RustToken::Punct('}') => {
                                depth = depth.saturating_sub(1);
                                expect_root = false;
                            }
                            RustToken::Punct(',') if depth == 1 => {
                                expect_root = true;
                            }
                            RustToken::Ident(raw) if depth == 1 && expect_root => {
                                let target = raw.strip_prefix("r#").unwrap_or(raw);
                                if forbidden_roots.contains(&target) {
                                    hits.push((tokens[k].1, format!("crate::{target}")));
                                }
                                expect_root = false;
                            }
                            _ => {
                                if depth == 1 {
                                    expect_root = false;
                                }
                            }
                        }
                        k += 1;
                    }
                }
                _ => {}
            }
        }

        i += 1;
    }

    hits
}

fn find_extension_host_impl_lines(text: &str) -> Vec<usize> {
    let stripped = strip_rust_non_code(text);
    let tokens = non_test_tokens(&stripped);
    let mut lines = Vec::new();
    let mut i = 0usize;

    while i < tokens.len() {
        if tokens[i].0 == RustToken::Ident("impl") {
            let impl_line = tokens[i].1;
            let mut k = i + 1;
            let mut paren = 0usize;
            let mut bracket = 0usize;
            let mut angle = 0usize;
            let mut found = false;
            while k < tokens.len() {
                match tokens[k].0 {
                    RustToken::Punct('(') => paren += 1,
                    RustToken::Punct(')') => paren = paren.saturating_sub(1),
                    RustToken::Punct('[') => bracket += 1,
                    RustToken::Punct(']') => bracket = bracket.saturating_sub(1),
                    RustToken::Punct('<') => angle += 1,
                    RustToken::Punct('>')
                        if angle > 0
                            && !matches!(
                                tokens.get(k.saturating_sub(1)),
                                Some((RustToken::Punct('=' | '-'), _))
                            ) =>
                    {
                        angle -= 1;
                    }
                    RustToken::Punct('{' | ';') if paren == 0 && bracket == 0 && angle == 0 => {
                        break;
                    }
                    RustToken::Ident("ExtensionHost")
                        if paren == 0
                            && bracket == 0
                            && angle == 0
                            && matches!(tokens.get(k + 1), Some((RustToken::Ident("for"), _))) =>
                    {
                        found = true;
                    }
                    _ => {}
                }
                k += 1;
            }
            if found {
                lines.push(impl_line);
            }
            i = k;
            continue;
        }
        i += 1;
    }

    lines
}

fn find_ext_submodule_refs(text: &str, ext_submodules: &[String]) -> Vec<(usize, String)> {
    let stripped = strip_rust_non_code(text);
    let tokens = non_test_tokens(&stripped);
    let mut hits = Vec::new();

    for (tok, line) in tokens {
        if let RustToken::Ident(raw) = tok {
            let lower = raw.strip_prefix("r#").unwrap_or(raw).to_ascii_lowercase();
            let matches_ext = ext_submodules.iter().any(|m| {
                lower == *m
                    || (m.len() >= 3 && lower.contains(m.as_str()))
                    || lower.split('_').any(|seg| seg == m)
            });
            if matches_ext {
                hits.push((line, raw.to_string()));
            }
        }
    }

    hits
}

#[test]
fn adr_0003_dependency_scanner_handles_cfg_test_and_braced_imports() {
    let sample = r#"
// crate::executor::ignored_comment
/* crate::machine::ignored_block */
const DOC: &str = "crate::executor::ignored_string";

#[cfg(test)]
use crate::executor::allowed_in_test_use;

#[cfg(test)]
use crate::{executor::allowed_braced, machine::allowed_braced_too};

#[cfg(test)]
#[allow(dead_code)]
fn test_helper<T, U>()
where
    T: Copy,
    U: Copy,
{
    let _ = crate::executor::allowed_in_test_fn();
}

#[cfg(test)]
mod inline_tests {
    use crate::machine::allowed_in_test_mod;
}

use crate::executor::forbidden_direct;
use crate::{platform::ok, machine::forbidden_braced};
fn bad() {
    crate::executor::forbidden_inline();
}
"#;
    assert_eq!(
        find_forbidden_crate_refs(sample, &["executor", "machine"]),
        vec![
            (27, "crate::executor".to_string()),
            (28, "crate::machine".to_string()),
            (30, "crate::executor".to_string()),
        ]
    );

    // Regression 1: `#[cfg(test)]` struct field (with and without trailing comma)
    // must not swallow the following `impl` block.
    let struct_impl = r#"
struct S {
    #[cfg(test)]
    t: Result<u8, crate::executor::AllowedTestField>,
}
impl S {
    fn f() {
        crate::executor::bad();
    }
}
struct SNoComma {
    #[cfg(test)]
    t: u8
}
impl SNoComma {
    fn f() {
        crate::executor::bad_no_comma();
    }
}
"#;
    assert_eq!(
        find_forbidden_crate_refs(struct_impl, &["executor"]),
        vec![
            (8, "crate::executor".to_string()),
            (17, "crate::executor".to_string()),
        ]
    );

    // Regression 2: `#[cfg(test)]` struct field followed by a `use` item.
    let struct_use = r#"
struct S {
    #[cfg(test)]
    t: u8,
}
use crate::executor::Bad;
"#;
    assert_eq!(
        find_forbidden_crate_refs(struct_use, &["executor"]),
        vec![(6, "crate::executor".to_string())]
    );

    // Regression 3: struct literal with a `#[cfg(test)]` field followed by a
    // production function (including comparison `<` in the field expression).
    let struct_lit = r#"
fn build(a: u8, b: u8) -> S {
    S {
        #[cfg(test)]
        t: a < b,
        u: crate::executor::bad_sibling_field(),
    }
}
fn g() {
    crate::executor::bad_after_literal();
}
"#;
    assert_eq!(
        find_forbidden_crate_refs(struct_lit, &["executor"]),
        vec![
            (6, "crate::executor".to_string()),
            (10, "crate::executor".to_string()),
        ]
    );

    // Regression 4: `#[cfg(test)]` match arm followed by a production arm.
    let match_arm = r#"
fn dispatch(x: E) {
    match x {
        #[cfg(test)]
        E::T => crate::executor::allowed_arm(),
        E::P => crate::executor::bad_arm(),
    }
}
"#;
    assert_eq!(
        find_forbidden_crate_refs(match_arm, &["executor"]),
        vec![(6, "crate::executor".to_string())]
    );

    // Layering scope & regression: `src/blocking/` production files forbid
    // `crate::executor` and `crate::machine` (including `crate::machine::IsaProfile`),
    // while dedicated blocking test files remain exempt.
    assert_eq!(
        adr_0003_forbidden_roots("src/blocking/mod.rs"),
        Some(&["executor", "machine"][..])
    );
    assert_eq!(
        adr_0003_forbidden_roots("src/blocking/adapter.rs"),
        Some(&["executor", "machine"][..])
    );
    assert_eq!(adr_0003_forbidden_roots("src/blocking/tests.rs"), None);
    assert_eq!(
        adr_0003_forbidden_roots("src/blocking/atomic_tests.rs"),
        None
    );
    assert_eq!(
        adr_0003_forbidden_roots("src/machine/mod.rs"),
        Some(&["executor"][..])
    );
    assert_eq!(
        adr_0003_forbidden_roots("src/csr/mod.rs"),
        Some(&["executor", "machine", "ext"][..])
    );
    let csr_ext_regression = r#"
use crate::ext::ExtensionState;
pub fn bad(s: &dyn ExtensionState) {
    let _ = s;
}
"#;
    assert_eq!(
        find_forbidden_crate_refs(
            csr_ext_regression,
            adr_0003_forbidden_roots("src/csr/mod.rs").unwrap()
        ),
        vec![(2, "crate::ext".to_string())]
    );
    let blocking_regression = r#"
pub fn new_for_isa(isa: crate::machine::IsaProfile) {
    let _ = isa;
}
"#;
    assert_eq!(
        find_forbidden_crate_refs(
            blocking_regression,
            adr_0003_forbidden_roots("src/blocking/mod.rs").unwrap()
        ),
        vec![(2, "crate::machine".to_string())]
    );
}

fn adr_0003_forbidden_roots(rel_path: &str) -> Option<&'static [&'static str]> {
    if !rel_path.starts_with("src/")
        || !rel_path.ends_with(".rs")
        || is_dedicated_test_file(rel_path)
    {
        return None;
    }
    if rel_path == "src/machine.rs" || rel_path.starts_with("src/machine/") {
        Some(&["executor"])
    } else if rel_path == "src/csr.rs" || rel_path.starts_with("src/csr/") {
        Some(&["executor", "machine", "ext"])
    } else if [
        "blocking", "platform", "physical", "isa", "decode", "ext", "execute", "core",
    ]
    .iter()
    .any(|dir| rel_path == format!("src/{dir}.rs") || rel_path.starts_with(&format!("src/{dir}/")))
    {
        Some(&["executor", "machine"])
    } else {
        None
    }
}

#[test]
fn adr_0003_module_dependency_direction() {
    let mut violations = Vec::new();
    for path in files() {
        let name = rel(&path);
        let Some(forbidden) = adr_0003_forbidden_roots(&name) else {
            continue;
        };
        let text = read(&path);
        for (line, target) in find_forbidden_crate_refs(&text, forbidden) {
            violations.push(format!("{name}:{line}: forbidden reference to `{target}`"));
        }
    }
    assert!(
        violations.is_empty(),
        "ADR-0003 layer dependency violations in non-test `src/`:\n{}",
        violations.join("\n")
    );
}

#[test]
fn anti_drift_scanners_ignore_cfg_test_and_catch_violations() {
    let host_sample = r#"
// impl ExtensionHost for CommentHost {}
const S: &str = "impl ExtensionHost for StringHost {}";

#[cfg(test)]
mod tests {
    impl crate::ext::ExtensionHost for TestHost {}
}

struct Foo;
impl Foo {
    fn uses_host(_h: &dyn ExtensionHost) {}
}

impl<'a> ExtensionHost for HartExtensionHost<'a> {}
impl<'a> crate::ext::ExtensionHost for FastBatchHost<'a> {}
"#;
    assert_eq!(find_extension_host_impl_lines(host_sample), vec![15, 16]);

    let fast_sample = r#"
// use crate::ext::zicond;
const S: &str = "rvv";

#[cfg(test)]
mod tests {
    use crate::ext::rvv;
    fn check() { let _ = ZicondExtension::new(); }
}

fn prod(x: u64) -> u64 {
    let _ = crate::ext::zba::zba_extension();
    x
}
"#;
    let mods = vec!["rvv".to_string(), "zicond".to_string(), "zba".to_string()];
    assert_eq!(
        find_ext_submodule_refs(fast_sample, &mods),
        vec![(12, "zba".to_string()), (12, "zba_extension".to_string()),]
    );
}

#[test]
fn core_has_exactly_one_extension_host_impl() {
    let mut impls = Vec::new();
    for path in files() {
        let name = rel(&path);
        if !name.starts_with("src/core/") || !name.ends_with(".rs") || is_dedicated_test_file(&name)
        {
            continue;
        }
        let text = read(&path);
        for line in find_extension_host_impl_lines(&text) {
            impls.push(format!("{name}:{line}"));
        }
    }
    assert_eq!(
        impls.len(),
        1,
        "expected exactly one non-test `impl ... ExtensionHost for` under `src/core/`, found: {impls:?}"
    );
}

#[test]
fn fast_rs_does_not_reference_concrete_extension_submodules() {
    let mut ext_submodules: Vec<String> = [
        "rvv", "zicond", "zba", "zbb", "zbs", "zcb", "zcmop", "zfa", "zfhmin", "zicbom", "zimop",
        "zawrs",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    if let Ok(entries) = fs::read_dir(root().join("src/ext")) {
        for entry in entries.flatten() {
            let path = entry.path();
            let rel_path = rel(&path);
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if is_dedicated_test_file(&rel_path) || stem == "mod" || stem == "oracle" {
                continue;
            }
            if path.is_dir() || path.extension().is_some_and(|e| e == "rs") {
                let lower = stem.to_ascii_lowercase();
                if !ext_submodules.contains(&lower) {
                    ext_submodules.push(lower);
                }
            }
        }
    }

    let fast_path = root().join("src/core/fast.rs");
    let hits = find_ext_submodule_refs(&read(&fast_path), &ext_submodules);
    assert!(
        hits.is_empty(),
        "`src/core/fast.rs` must stay extension-agnostic (no concrete `src/ext/*` references in non-test code):\n{}",
        hits.into_iter()
            .map(|(line, ident)| format!("src/core/fast.rs:{line}: `{ident}`"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}
