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
