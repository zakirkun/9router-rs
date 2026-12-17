//! Token Savers & Prompt Modifiers
//! (reference: `open-sse/rtk/{index,constants,autodetect,systemInject,caveman,cavemanPrompts,ponytail,ponytailPrompt,customPrompt}.js`
//! and `open-sse/rtk/filters/{gitStatus,pytest,goTest,buildOutput,find,tree,ls,searchList,dedupLog}.js`).
//!
//! Respects per-request `X-9Router-Token-Saver: off` opt-out header.

use crate::db::Settings;
use crate::formats::{detect_format, Format};
use crate::translator::concerns::web_tools::apply_rea_allow;
use axum::http::HeaderMap;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

const RAW_CAP: usize = 10 * 1024 * 1024;
const MIN_COMPRESS_SIZE: usize = 500;
const NORMALIZE_MIN_CHARS: usize = 400;
const DETECT_WINDOW: usize = 1024;
const FIND_PER_DIR_MAX: usize = 10;
const FIND_TOTAL_DIR_MAX: usize = 20;
const SEARCH_LIST_PER_DIR_MAX: usize = 10;
const SEARCH_LIST_TOTAL_DIR_MAX: usize = 20;
const LS_EXT_SUMMARY_TOP: usize = 5;
const SMART_TRUNCATE_MIN_LINES: usize = 250;
const READ_NUMBERED_MIN_HIT_RATIO: f64 = 0.7;

const SYSTEM_SEP: &str = "\n\n";
const CLAUDE_SYSTEM_PROMPT: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

const READ_TOOL_NAMES: &[&str] = &[
    "read",
    "read_file",
    "readfile",
    "read_file_v2",
    "view",
    "view_file",
];

const LS_NOISE_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    "target",
    "__pycache__",
    ".next",
    "dist",
    "build",
    ".cache",
    ".turbo",
    ".vercel",
    ".pytest_cache",
    ".mypy_cache",
    ".tox",
    ".venv",
    "venv",
    "env",
    "coverage",
    ".nyc_output",
    ".DS_Store",
    "Thumbs.db",
    ".idea",
    ".vscode",
    ".vs",
    "*.egg-info",
    ".eggs",
];

// ─── Compiled regexes ────────────────────────────────────────────────────────

static RE_ANSI_CSI: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").ok());
static RE_ANSI_OSC: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?s)\x1b\].*?(?:\x07|\x1b\\)").ok());

static RE_GIT_DIFF: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^diff --git ").ok());
static RE_GIT_DIFF_HUNK: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?m)^@@ ").ok());
static RE_GIT_STATUS: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?m)^On branch |^nothing to commit|^Changes (?:not |to be )|^Untracked files:")
        .ok()
});
static RE_GIT_LOG: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^[*|/\\ ]*commit [0-9a-f]{7,40}$").ok());
static RE_PORCELAIN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[ MADRCU?!][ MADRCU?!] \S").ok());
static RE_BUILD_OUTPUT: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?im)^(?:npm (?:warn|error|ERR!)|yarn (?:warn|error)|\s*Compiling\s+\S+|\s*Downloading\s+\S+|added \d+ package|\[ERROR\]|BUILD (?:SUCCESS|FAILED)|\s*Finished\s+|Successfully (?:installed|built)|ERROR:)").ok()
});
static RE_TREE_GLYPH: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[├└]──|│  ").ok());
static RE_LS_ROW: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^[-dlbcps][rwx-]{9}").ok());
static RE_LS_TOTAL: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?m)^total \d+$").ok());
static RE_LS_DATE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\s+(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\s+\d{1,2}\s+(?:\d{4}|\d{2}:\d{2})\s+").ok()
});
static RE_PYTEST: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"=== test session starts").ok());
static RE_PYTEST_FAILURE_HEADER: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^=+ (?:FAILURES|ERRORS) =+$").ok());
static RE_READ_NUMBERED_LINE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*\d+\|").ok());
static RE_SEARCH_LIST_HEADER: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^Result of search in '[^']*' \(total (\d+) files?\):").ok());
static RE_WIN_PATH: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^[A-Za-z]:[\\/]").ok());
static RE_LONG_GIT_STATUS_LINE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\s*(modified|new file|deleted|renamed|both modified):\s+(.+)$").ok()
});
static RE_BUILD_COMPILING: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^Compiling\s+\S+").ok());
static RE_BUILD_DOWNLOADING: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:Downloading|Downloaded)\s+\S+|^Fetching\s+").ok());
static RE_BUILD_PIP: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:Collecting\s+\S+|Using cached\s+\S+|Requirement already satisfied:)").ok()
});
static RE_NPM_DEPRECATED: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^npm warn deprecated").ok());
static RE_NPM_WARN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:npm|yarn) warn").ok());

/// True when the caller explicitly opted out of token savers via `X-9Router-Token-Saver: off`.
pub fn is_token_saver_opted_out(headers: &HeaderMap) -> bool {
    headers
        .get("x-9router-token-saver")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false"
            )
        })
}

// ─── RTK tool-result normalization & compression ─────────────────────────────

fn is_read_tool(name: Option<&str>) -> bool {
    name.is_some_and(|n| {
        let lower = n.to_ascii_lowercase();
        READ_TOOL_NAMES.contains(&lower.as_str())
    })
}

fn normalize_line(line: &str) -> &str {
    let l = line.strip_suffix('\r').unwrap_or(line);
    let l = match l.rfind('\r') {
        Some(pos) => l.get(pos + 1..).unwrap_or(l),
        None => l,
    };
    l.trim_end()
}

/// Remove invisible terminal artifacts (ANSI CSI/OSC codes, `\r` redraws, trailing spaces).
/// Matches `normalizeToolResult` in `open-sse/rtk/index.js:20-31`.
pub fn normalize_tool_result(text: &str) -> String {
    if text.len() < NORMALIZE_MIN_CHARS {
        return text.to_string();
    }
    let mut out = text.to_string();
    if out.contains('\x1b') {
        if let Some(re) = RE_ANSI_OSC.as_ref() {
            out = re.replace_all(&out, "").into_owned();
        }
        if let Some(re) = RE_ANSI_CSI.as_ref() {
            out = re.replace_all(&out, "").into_owned();
        }
    }
    let normalized = out
        .split('\n')
        .map(normalize_line)
        .collect::<Vec<_>>()
        .join("\n");
    if normalized.len() < text.len() {
        normalized
    } else {
        text.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RtkFilter {
    GitStatus,
    Pytest,
    GoTest,
    BuildOutput,
    Find,
    Tree,
    Ls,
    SearchList,
    DedupLog,
    /// Lossy filters disabled in `DISABLED_FILTERS`: detected so we do NOT fall through
    /// to another filter, and returned as no-op (`None`).
    Disabled,
}

fn is_grep_line(line: &str) -> bool {
    let Some((_, rest)) = line.split_once(':') else {
        return false;
    };
    let Some((lineno, _)) = rest.split_once(':') else {
        return false;
    };
    !lineno.is_empty() && lineno.bytes().all(|b| b.is_ascii_digit())
}

fn is_path_like(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    if RE_WIN_PATH.as_ref().is_some_and(|re| re.is_match(t)) {
        return true;
    }
    if t.contains(':') {
        return false;
    }
    t.starts_with('.') || t.starts_with('/') || t.contains('/')
}

fn is_mostly_porcelain(head: &str) -> bool {
    let lines: Vec<&str> = head.split('\n').filter(|l| !l.trim().is_empty()).collect();
    if lines.len() < 3 {
        return false;
    }
    let num_hits = lines
        .iter()
        .filter(|l| {
            RE_READ_NUMBERED_LINE
                .as_ref()
                .is_some_and(|re| re.is_match(l))
        })
        .count();
    if (num_hits as f64) / (lines.len() as f64) >= 0.6 {
        return false;
    }
    let hits = lines
        .iter()
        .filter(|l| RE_PORCELAIN.as_ref().is_some_and(|re| re.is_match(l)))
        .count();
    (hits as f64) / (lines.len() as f64) >= 0.6
}

fn is_line_numbered(lines: &[&str]) -> bool {
    let mut hits = 0usize;
    let mut non_empty = 0usize;
    for l in lines.iter().take(100) {
        if l.is_empty() {
            continue;
        }
        non_empty += 1;
        if RE_READ_NUMBERED_LINE
            .as_ref()
            .is_some_and(|re| re.is_match(l))
        {
            hits += 1;
        }
    }
    if non_empty < 5 {
        return false;
    }
    (hits as f64) / (non_empty as f64) >= READ_NUMBERED_MIN_HIT_RATIO
}

fn parse_go_test_event(line: &str) -> Option<Value> {
    let trimmed = line.trim().trim_start_matches('\u{feff}');
    if !trimmed.starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(trimmed).ok()?;
    let action = v.get("Action").and_then(Value::as_str)?;
    if matches!(
        action,
        "run"
            | "pause"
            | "cont"
            | "pass"
            | "bench"
            | "fail"
            | "output"
            | "skip"
            | "start"
            | "build-output"
            | "build-fail"
    ) {
        Some(v)
    } else {
        None
    }
}

fn is_go_test_json(text: &str) -> bool {
    for raw in text.split('\n') {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("go: downloading ") {
            continue;
        }
        let Some(ev) = parse_go_test_event(trimmed) else {
            return false;
        };
        if ev.get("Package").is_some_and(|v| !v.is_null())
            || ev.get("Test").is_some_and(|v| !v.is_null())
            || ev.get("Output").is_some()
            || ev.get("Elapsed").is_some()
        {
            return true;
        }
    }
    false
}

fn detect_filter(text: &str) -> Option<RtkFilter> {
    let head: String = text.chars().take(DETECT_WINDOW).collect();

    if RE_GIT_LOG.as_ref().is_some_and(|re| re.is_match(&head)) {
        return Some(RtkFilter::Disabled); // git-log disabled
    }
    if RE_GIT_DIFF.as_ref().is_some_and(|re| re.is_match(&head))
        || RE_GIT_DIFF_HUNK
            .as_ref()
            .is_some_and(|re| re.is_match(&head))
    {
        return Some(RtkFilter::Disabled); // git-diff disabled
    }
    if RE_GIT_STATUS.as_ref().is_some_and(|re| re.is_match(&head)) {
        return Some(RtkFilter::GitStatus);
    }
    if RE_PYTEST.as_ref().is_some_and(|re| re.is_match(&head)) {
        return Some(RtkFilter::Pytest);
    }
    if is_go_test_json(&head) {
        return Some(RtkFilter::GoTest);
    }
    if RE_BUILD_OUTPUT
        .as_ref()
        .is_some_and(|re| re.is_match(&head))
    {
        return Some(RtkFilter::BuildOutput);
    }
    if is_mostly_porcelain(&head) {
        return Some(RtkFilter::GitStatus);
    }

    let lines: Vec<&str> = head.split('\n').collect();
    let non_empty: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty())
        .collect();

    if non_empty.iter().take(5).any(|l| is_grep_line(l)) {
        return Some(RtkFilter::Disabled); // grep disabled
    }
    if non_empty.len() >= 3 && non_empty.iter().all(|l| is_path_like(l)) {
        return Some(RtkFilter::Find);
    }
    if RE_TREE_GLYPH.as_ref().is_some_and(|re| re.is_match(&head)) {
        return Some(RtkFilter::Tree);
    }
    let ls_rows = RE_LS_ROW
        .as_ref()
        .map(|re| re.find_iter(&head).count())
        .unwrap_or(0);
    if RE_LS_TOTAL.as_ref().is_some_and(|re| re.is_match(&head)) || ls_rows >= 3 {
        return Some(RtkFilter::Ls);
    }
    if RE_SEARCH_LIST_HEADER
        .as_ref()
        .is_some_and(|re| re.is_match(&head))
    {
        return Some(RtkFilter::SearchList);
    }
    if lines.len() >= SMART_TRUNCATE_MIN_LINES && is_line_numbered(&lines) {
        return Some(RtkFilter::Disabled); // read-numbered disabled
    }
    if non_empty.len() >= 5 {
        return Some(RtkFilter::DedupLog);
    }
    if text.split('\n').count() >= SMART_TRUNCATE_MIN_LINES {
        return Some(RtkFilter::Disabled); // smart-truncate disabled
    }
    None
}

fn filter_git_status(input: &str) -> String {
    let lines: Vec<&str> = input.split('\n').collect();
    if lines.is_empty() || (lines.len() == 1 && lines.first().is_some_and(|l| l.trim().is_empty()))
    {
        return "Clean working tree".to_string();
    }

    let mut branch = String::new();
    let mut staged_files: Vec<String> = Vec::new();
    let mut modified_files: Vec<String> = Vec::new();
    let mut untracked_files: Vec<String> = Vec::new();
    let mut conflict_files: Vec<String> = Vec::new();
    let mut in_untracked = false;

    for raw in &lines {
        if raw.trim().is_empty() {
            in_untracked = false;
            continue;
        }
        if let Some(rest) = raw.strip_prefix("On branch ") {
            if let Some(b) = rest.split_whitespace().next() {
                branch = b.to_string();
            }
            continue;
        }
        if let Some(rest) = raw.strip_prefix("##") {
            branch = rest.trim_start().to_string();
            continue;
        }
        if raw.starts_with("Untracked files:") {
            in_untracked = true;
            continue;
        }
        if in_untracked {
            let path = raw.trim();
            if !path.starts_with('(') {
                untracked_files.push(path.to_string());
            }
            continue;
        }
        if RE_PORCELAIN.as_ref().is_some_and(|re| re.is_match(raw)) {
            let bytes = raw.as_bytes();
            let x = bytes.first().copied().unwrap_or(b' ');
            let y = bytes.get(1).copied().unwrap_or(b' ');
            let file = raw.get(3..).unwrap_or("").to_string();
            if x == b'?' && y == b'?' {
                untracked_files.push(file);
                continue;
            }
            if matches!(x, b'M' | b'A' | b'D' | b'R' | b'C') {
                staged_files.push(file.clone());
            } else if x == b'U' {
                conflict_files.push(file.clone());
            }
            if matches!(y, b'M' | b'D') {
                modified_files.push(file);
            }
            continue;
        }
        if let Some(caps) = RE_LONG_GIT_STATUS_LINE
            .as_ref()
            .and_then(|re| re.captures(raw))
        {
            let kind = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let path = caps.get(2).map(|m| m.as_str().trim()).unwrap_or("");
            match kind {
                "both modified" => conflict_files.push(path.to_string()),
                "modified" | "deleted" => modified_files.push(path.to_string()),
                "new file" | "renamed" => staged_files.push(path.to_string()),
                _ => {}
            }
        }
    }

    let has_clean_marker = input.to_ascii_lowercase().contains("nothing to commit");
    if staged_files.is_empty()
        && modified_files.is_empty()
        && untracked_files.is_empty()
        && conflict_files.is_empty()
        && branch.is_empty()
        && !has_clean_marker
    {
        return input.to_string();
    }

    let mut out = String::new();
    if !branch.is_empty() {
        out.push_str(&format!("* {branch}\n"));
    }
    if !staged_files.is_empty() {
        out.push_str(&format!("+ Staged: {} files\n", staged_files.len()));
        for f in &staged_files {
            out.push_str(&format!("   {f}\n"));
        }
    }
    if !modified_files.is_empty() {
        out.push_str(&format!("~ Modified: {} files\n", modified_files.len()));
        for f in &modified_files {
            out.push_str(&format!("   {f}\n"));
        }
    }
    if !untracked_files.is_empty() {
        out.push_str(&format!("? Untracked: {} files\n", untracked_files.len()));
        for f in &untracked_files {
            out.push_str(&format!("   {f}\n"));
        }
    }
    if !conflict_files.is_empty() {
        out.push_str(&format!("conflicts: {} files\n", conflict_files.len()));
        for f in &conflict_files {
            out.push_str(&format!("   {f}\n"));
        }
    }
    if staged_files.is_empty()
        && modified_files.is_empty()
        && untracked_files.is_empty()
        && conflict_files.is_empty()
    {
        out.push_str("clean — nothing to commit\n");
    }
    out.trim_end_matches('\n').to_string()
}

fn filter_pytest(input: &str) -> String {
    let text = if input.contains('\x1b') {
        if let Some(re) = RE_ANSI_CSI.as_ref() {
            re.replace_all(input, "").into_owned()
        } else {
            input.to_string()
        }
    } else {
        input.to_string()
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let Some(start) = lines.iter().position(|line| {
        RE_PYTEST_FAILURE_HEADER
            .as_ref()
            .is_some_and(|re| re.is_match(line.trim()))
    }) else {
        return text;
    };
    lines
        .get(start..)
        .unwrap_or(&[])
        .join("\n")
        .trim_end_matches('\n')
        .to_string()
}

fn compact_go_package(name: &str) -> &str {
    if name.is_empty() {
        return "unknown";
    }
    match name.rfind('/') {
        Some(pos) => name.get(pos + 1..).unwrap_or(name),
        None => name,
    }
}

#[derive(Default)]
struct GoPkgSummary {
    pass: usize,
    fail: usize,
    skip: usize,
    failed_tests: Vec<String>,
    package_output: Vec<String>,
    build_errors: Vec<String>,
    build_failed: bool,
    build_import: Option<String>,
    package_failed: bool,
}

fn filter_go_test(input: &str) -> String {
    if !is_go_test_json(input) {
        return input.to_string();
    }
    let mut packages: indexmap::IndexMap<String, GoPkgSummary> = indexmap::IndexMap::new();
    let mut build_by_import: HashMap<String, Vec<String>> = HashMap::new();
    let mut outputs_by_test: HashMap<String, Vec<String>> = HashMap::new();
    let mut residual: Vec<&str> = Vec::new();

    for raw in input.split('\n') {
        let Some(ev) = parse_go_test_event(raw) else {
            if !raw.trim().is_empty() {
                residual.push(raw);
            }
            continue;
        };
        let action = ev.get("Action").and_then(Value::as_str).unwrap_or("");
        if action == "build-output" {
            if let (Some(imp), Some(out)) = (
                ev.get("ImportPath").and_then(Value::as_str),
                ev.get("Output").and_then(Value::as_str),
            ) {
                build_by_import
                    .entry(imp.to_string())
                    .or_default()
                    .push(out.trim_end().to_string());
            }
            continue;
        }
        if action == "build-fail" {
            continue;
        }
        let pkg_name = ev
            .get("Package")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        let pkg = packages.entry(pkg_name.clone()).or_default();

        match action {
            "output" => {
                if let Some(out) = ev.get("Output").and_then(Value::as_str) {
                    if let Some(test) = ev.get("Test").and_then(Value::as_str) {
                        outputs_by_test
                            .entry(format!("{pkg_name}\0{test}"))
                            .or_default()
                            .push(out.trim_end().to_string());
                    } else if !out.trim().is_empty() {
                        pkg.package_output.push(out.trim_end().to_string());
                    }
                }
            }
            "pass" => {
                if ev.get("Test").and_then(Value::as_str).is_some() {
                    pkg.pass += 1;
                }
            }
            "skip" => {
                if ev.get("Test").and_then(Value::as_str).is_some() {
                    pkg.skip += 1;
                }
            }
            "fail" => {
                if let Some(test) = ev.get("Test").and_then(Value::as_str) {
                    pkg.fail += 1;
                    pkg.failed_tests.push(test.to_string());
                } else if let Some(fb) = ev.get("FailedBuild").and_then(Value::as_str) {
                    pkg.build_failed = true;
                    pkg.build_import = Some(fb.to_string());
                } else {
                    pkg.package_failed = true;
                }
            }
            _ => {}
        }
    }

    let mut total_pass = 0usize;
    let mut total_fail = 0usize;
    let mut total_skip = 0usize;
    let mut total_build_fail = 0usize;
    let mut total_pkg_fail = 0usize;
    for pkg in packages.values_mut() {
        total_pass += pkg.pass;
        total_fail += pkg.fail;
        total_skip += pkg.skip;
        if pkg.build_failed {
            if let Some(ref imp) = pkg.build_import {
                pkg.build_errors = build_by_import.get(imp).cloned().unwrap_or_default();
            }
            total_build_fail += 1;
        }
        if pkg.package_failed && pkg.fail == 0 && !pkg.build_failed {
            total_pkg_fail += 1;
        }
    }

    if total_pass == 0 && total_fail == 0 && total_build_fail == 0 && total_pkg_fail == 0 {
        return input.to_string();
    }

    let mut out = Vec::new();
    let mut header = format!(
        "Go test: {total_pass} passed, {} failed",
        total_fail + total_build_fail + total_pkg_fail
    );
    if total_skip > 0 {
        header.push_str(&format!(", {total_skip} skipped"));
    }
    out.push(format!("{header} in {} packages", packages.len()));

    for (name, pkg) in &packages {
        if !pkg.package_failed || pkg.fail > 0 || pkg.build_failed {
            continue;
        }
        out.push(format!("\n{} [FAIL]", compact_go_package(name)));
        for line in &pkg.package_output {
            out.push(format!("  {}", line.trim()));
        }
    }
    for (name, pkg) in &packages {
        if !pkg.build_failed {
            continue;
        }
        out.push(format!("\n{} [build failed]", compact_go_package(name)));
        for line in &pkg.build_errors {
            let t = line.trim();
            if !t.is_empty() && !t.starts_with('#') {
                out.push(format!("  {t}"));
            }
        }
    }
    for (name, pkg) in &packages {
        if pkg.fail == 0 {
            continue;
        }
        out.push(format!(
            "\n{} ({} passed, {} failed)",
            compact_go_package(name),
            pkg.pass,
            pkg.fail
        ));
        for test in &pkg.failed_tests {
            out.push(format!("  [FAIL] {test}"));
            if let Some(lines) = outputs_by_test.get(&format!("{name}\0{test}")) {
                for line in lines {
                    out.push(format!("     {}", line.trim()));
                }
            }
        }
    }
    let residual_text = residual.join("\n");
    let residual_trimmed = residual_text.trim_end_matches('\n');
    if !residual_trimmed.trim().is_empty() {
        out.push(format!("\n{residual_trimmed}"));
    }
    out.join("\n").trim_end_matches('\n').to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildProgressKind {
    Compiling,
    Downloading,
    Pip,
}

impl BuildProgressKind {
    fn detect(trimmed: &str) -> Option<Self> {
        if RE_BUILD_COMPILING
            .as_ref()
            .is_some_and(|re| re.is_match(trimmed))
        {
            Some(Self::Compiling)
        } else if RE_BUILD_DOWNLOADING
            .as_ref()
            .is_some_and(|re| re.is_match(trimmed))
        {
            Some(Self::Downloading)
        } else if RE_BUILD_PIP.as_ref().is_some_and(|re| re.is_match(trimmed)) {
            Some(Self::Pip)
        } else {
            None
        }
    }

    fn summary(self, n: usize) -> String {
        match self {
            Self::Compiling => format!("Compiled {n} packages"),
            Self::Downloading => format!("Downloaded {n} packages"),
            Self::Pip => format!("Resolved {n} pip requirement lines"),
        }
    }
}

fn filter_build_output(input: &str) -> String {
    const DEPRECATION_KEEP: usize = 3;
    const NPM_WARN_KEEP: usize = 5;

    let mut out: Vec<String> = Vec::new();
    let mut run_kind: Option<BuildProgressKind> = None;
    let mut run_lines: Vec<String> = Vec::new();
    let flush_run =
        |rk: &mut Option<BuildProgressKind>, rl: &mut Vec<String>, dest: &mut Vec<String>| {
            if let Some(kind) = rk.take() {
                if rl.len() > 1 {
                    dest.push(kind.summary(rl.len()));
                } else {
                    dest.append(rl);
                }
                rl.clear();
            }
        };

    let mut deprecations = 0usize;
    let mut deprecation_slot: Option<usize> = None;
    let mut npm_warnings = 0usize;
    let mut npm_warn_slot: Option<usize> = None;
    let mut prev_blank = false;

    for line in input.split('\n') {
        let trimmed = line.trim();
        let kind = if trimmed.is_empty() {
            None
        } else {
            BuildProgressKind::detect(trimmed)
        };
        if let Some(k) = kind {
            if run_kind != Some(k) {
                flush_run(&mut run_kind, &mut run_lines, &mut out);
            }
            run_kind = Some(k);
            run_lines.push(line.to_string());
            prev_blank = false;
            continue;
        }
        flush_run(&mut run_kind, &mut run_lines, &mut out);

        if trimmed.is_empty() {
            if !prev_blank {
                out.push(line.to_string());
            }
            prev_blank = true;
            continue;
        }
        prev_blank = false;

        if RE_NPM_DEPRECATED
            .as_ref()
            .is_some_and(|re| re.is_match(trimmed))
        {
            deprecations += 1;
            if deprecations <= DEPRECATION_KEEP {
                out.push(line.to_string());
            } else if deprecation_slot.is_none() {
                deprecation_slot = Some(out.len());
                out.push(String::new());
            }
            continue;
        }

        if RE_NPM_WARN.as_ref().is_some_and(|re| re.is_match(trimmed)) {
            npm_warnings += 1;
            if npm_warnings <= NPM_WARN_KEEP {
                out.push(line.to_string());
            } else if npm_warn_slot.is_none() {
                npm_warn_slot = Some(out.len());
                out.push(String::new());
            }
            continue;
        }

        out.push(line.to_string());
    }
    flush_run(&mut run_kind, &mut run_lines, &mut out);

    if let Some(slot) = deprecation_slot {
        if let Some(entry) = out.get_mut(slot) {
            *entry = format!(
                "... +{} more deprecated packages",
                deprecations - DEPRECATION_KEEP
            );
        }
    }
    if let Some(slot) = npm_warn_slot {
        if let Some(entry) = out.get_mut(slot) {
            *entry = format!("... +{} more warnings", npm_warnings - NPM_WARN_KEEP);
        }
    }

    let result = out.join("\n").trim_end_matches('\n').to_string();
    if result.is_empty() {
        input.to_string()
    } else {
        result
    }
}

fn filter_find(input: &str) -> String {
    let lines: Vec<&str> = input.split('\n').filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return input.to_string();
    }
    let mut by_dir: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for path in &lines {
        let last_sep = path.rfind(['/', '\\']);
        let (dir, basename) = match last_sep {
            None => (".", *path),
            Some(pos) => {
                let d = path.get(..pos).unwrap_or("");
                let d = if d.is_empty() { "/" } else { d };
                let b = path.get(pos + 1..).unwrap_or("");
                (d, b)
            }
        };
        by_dir.entry(dir.to_string()).or_default().push(basename);
    }

    let dir_count = by_dir.len();
    let mut out = format!("{} files in {dir_count} dirs:\n\n", lines.len());
    for (dir, files) in by_dir.iter().take(FIND_TOTAL_DIR_MAX) {
        let dir_label = dir.replace('\\', "/");
        out.push_str(&format!("{dir_label}/  ({})\n", files.len()));
        for f in files.iter().take(FIND_PER_DIR_MAX) {
            out.push_str(&format!("  {f}\n"));
        }
        if files.len() > FIND_PER_DIR_MAX {
            out.push_str(&format!("  +{}\n", files.len() - FIND_PER_DIR_MAX));
        }
    }
    if dir_count > FIND_TOTAL_DIR_MAX {
        out.push_str(&format!(
            "\n+{} more dirs\n",
            dir_count - FIND_TOTAL_DIR_MAX
        ));
    }
    out
}

fn filter_tree(input: &str) -> String {
    let mut filtered: Vec<&str> = Vec::new();
    for line in input.split('\n') {
        if line.contains("director") && line.contains("file") {
            continue;
        }
        if line.trim().is_empty() && filtered.is_empty() {
            continue;
        }
        filtered.push(line);
    }
    while filtered.last().is_some_and(|l| l.trim().is_empty()) {
        filtered.pop();
    }
    filtered.join("\n")
}

fn human_size(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1}M", (bytes as f64) / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1}K", (bytes as f64) / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

fn filter_ls(input: &str) -> String {
    let Some(date_re) = RE_LS_DATE.as_ref() else {
        return input.to_string();
    };
    let mut dirs: Vec<String> = Vec::new();
    let mut files: Vec<(String, String)> = Vec::new();
    let mut by_ext: HashMap<String, usize> = HashMap::new();

    for line in input.split('\n') {
        if line.starts_with("total ") || line.is_empty() {
            continue;
        }
        let Some(m) = date_re.find(line) else {
            continue;
        };
        let name = line.get(m.end()..).unwrap_or("");
        if name == "." || name == ".." || name.is_empty() {
            continue;
        }
        let before = line.get(..m.start()).unwrap_or("");
        let before_parts: Vec<&str> = before.split_whitespace().collect();
        if before_parts.len() < 4 {
            continue;
        }
        let file_type = before_parts
            .first()
            .and_then(|p| p.chars().next())
            .unwrap_or(' ');
        let size: u64 = before_parts
            .iter()
            .rev()
            .find_map(|p| p.parse::<u64>().ok())
            .unwrap_or(0);

        if LS_NOISE_DIRS.contains(&name) {
            dirs.push(name.to_string());
            continue;
        }
        if file_type == 'd' {
            dirs.push(name.to_string());
        } else if file_type == '-' || file_type == 'l' {
            let ext = match name.rfind('.') {
                Some(dot) if dot > 0 => name.get(dot..).unwrap_or("no ext").to_string(),
                _ => "no ext".to_string(),
            };
            *by_ext.entry(ext).or_insert(0) += 1;
            files.push((name.to_string(), human_size(size)));
        }
    }

    if dirs.is_empty() && files.is_empty() {
        return input.to_string();
    }

    let mut out = String::new();
    for d in &dirs {
        out.push_str(&format!("{d}/\n"));
    }
    for (name, size) in &files {
        out.push_str(&format!("{name}  {size}\n"));
    }
    out.push_str(&format!(
        "\nSummary: {} files, {} dirs",
        files.len(),
        dirs.len()
    ));
    if !by_ext.is_empty() {
        let mut exts: Vec<(String, usize)> = by_ext.into_iter().collect();
        exts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let parts: Vec<String> = exts
            .iter()
            .take(LS_EXT_SUMMARY_TOP)
            .map(|(e, c)| format!("{c} {e}"))
            .collect();
        out.push_str(&format!(" ({}", parts.join(", ")));
        if exts.len() > LS_EXT_SUMMARY_TOP {
            out.push_str(&format!(", +{} more", exts.len() - LS_EXT_SUMMARY_TOP));
        }
        out.push(')');
    }
    out
}

fn filter_search_list(input: &str) -> String {
    let mut lines = input.split('\n');
    let header = lines.next().unwrap_or("");
    let mut paths: Vec<&str> = Vec::new();
    for raw in lines {
        let t = raw.trim();
        if let Some(rest) = t.strip_prefix("- ") {
            paths.push(rest);
        }
    }
    if paths.is_empty() {
        return input.to_string();
    }
    let mut by_dir: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for p in &paths {
        let (dir, name) = match p.rfind('/') {
            None => (".", *p),
            Some(pos) => {
                let d = p.get(..pos).unwrap_or("");
                let d = if d.is_empty() { "/" } else { d };
                let n = p.get(pos + 1..).unwrap_or("");
                (d, n)
            }
        };
        by_dir.entry(dir).or_default().push(name);
    }
    let dir_count = by_dir.len();
    let mut out = format!("{header}\n{} files in {dir_count} dirs:\n\n", paths.len());
    for (dir, names) in by_dir.iter().take(SEARCH_LIST_TOTAL_DIR_MAX) {
        out.push_str(&format!("{dir}/ ({}):\n", names.len()));
        for n in names.iter().take(SEARCH_LIST_PER_DIR_MAX) {
            out.push_str(&format!("  {n}\n"));
        }
        if names.len() > SEARCH_LIST_PER_DIR_MAX {
            out.push_str(&format!("  +{}\n", names.len() - SEARCH_LIST_PER_DIR_MAX));
        }
        out.push('\n');
    }
    if dir_count > SEARCH_LIST_TOTAL_DIR_MAX {
        out.push_str(&format!(
            "+{} more dirs\n",
            dir_count - SEARCH_LIST_TOTAL_DIR_MAX
        ));
    }
    out.trim_end_matches('\n').to_string()
}

fn filter_dedup_log(input: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut prev: Option<&str> = None;
    let mut run_count = 0usize;
    let mut blank_streak = 0usize;

    let flush_run = |p: &mut Option<&str>, rc: &mut usize, dest: &mut Vec<String>| {
        if p.is_some() && *rc > 1 {
            dest.push(format!("  ... ({} duplicate lines)", *rc - 1));
        }
        *p = None;
        *rc = 0;
    };

    for line in input.split('\n') {
        if line.trim().is_empty() {
            if blank_streak < 1 {
                out.push(line.to_string());
            }
            blank_streak += 1;
            flush_run(&mut prev, &mut run_count, &mut out);
            continue;
        }
        blank_streak = 0;
        if prev == Some(line) {
            run_count += 1;
            continue;
        }
        flush_run(&mut prev, &mut run_count, &mut out);
        out.push(line.to_string());
        prev = Some(line);
        run_count = 1;
    }
    flush_run(&mut prev, &mut run_count, &mut out);
    out.join("\n")
}

fn apply_filter(filter: RtkFilter, input: &str) -> String {
    match filter {
        RtkFilter::GitStatus => filter_git_status(input),
        RtkFilter::Pytest => filter_pytest(input),
        RtkFilter::GoTest => filter_go_test(input),
        RtkFilter::BuildOutput => filter_build_output(input),
        RtkFilter::Find => filter_find(input),
        RtkFilter::Tree => filter_tree(input),
        RtkFilter::Ls => filter_ls(input),
        RtkFilter::SearchList => filter_search_list(input),
        RtkFilter::DedupLog => filter_dedup_log(input),
        RtkFilter::Disabled => input.to_string(),
    }
}

fn compress_text(text: &str, tool_name: Option<&str>) -> Option<String> {
    let bytes_in = text.len();
    if !(MIN_COMPRESS_SIZE..=RAW_CAP).contains(&bytes_in) {
        return None;
    }
    // Never rewrite file contents the model may quote back in a later Edit.
    if is_read_tool(tool_name) {
        return None;
    }
    // Normalize only when tool is known and not Read (`rtk/index.js:208-210`).
    let base = if tool_name.is_some() {
        normalize_tool_result(text)
    } else {
        text.to_string()
    };
    let filtered = match detect_filter(&base) {
        Some(f) if f != RtkFilter::Disabled => apply_filter(f, &base),
        _ => base.clone(),
    };
    let out = if filtered.is_empty() || filtered.len() >= bytes_in {
        base
    } else {
        filtered
    };
    if out.is_empty() || out.len() >= bytes_in {
        None
    } else {
        Some(out)
    }
}

fn build_tool_name_map(items: &[Value]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for msg in items {
        if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                    if let (Some(id), Some(name)) = (
                        b.get("id").and_then(Value::as_str),
                        b.get("name").and_then(Value::as_str),
                    ) {
                        if !id.is_empty() && !name.is_empty() {
                            map.insert(id.to_string(), name.to_string());
                        }
                    }
                }
            }
        }
        if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
            for tc in calls {
                if let (Some(id), Some(name)) = (
                    tc.get("id").and_then(Value::as_str),
                    tc.get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str),
                ) {
                    if !id.is_empty() && !name.is_empty() {
                        map.insert(id.to_string(), name.to_string());
                    }
                }
            }
        }
        if msg.get("type").and_then(Value::as_str) == Some("function_call") {
            if let (Some(id), Some(name)) = (
                msg.get("call_id").and_then(Value::as_str),
                msg.get("name").and_then(Value::as_str),
            ) {
                if !id.is_empty() && !name.is_empty() {
                    map.insert(id.to_string(), name.to_string());
                }
            }
        }
    }
    map
}

fn compress_kiro_format(body: &mut Value) {
    let Some(state) = body
        .get_mut("conversationState")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut collect_uses = |msg: &Value| {
        if let Some(uses) = msg
            .get("assistantResponseMessage")
            .and_then(|a| a.get("toolUses"))
            .and_then(Value::as_array)
        {
            for u in uses {
                if let (Some(id), Some(name)) = (
                    u.get("toolUseId").and_then(Value::as_str),
                    u.get("name").and_then(Value::as_str),
                ) {
                    if !id.is_empty() && !name.is_empty() {
                        tool_names.insert(id.to_string(), name.to_string());
                    }
                }
            }
        }
    };
    if let Some(hist) = state.get("history").and_then(Value::as_array) {
        for m in hist {
            collect_uses(m);
        }
    }
    if let Some(cur) = state.get("currentMessage") {
        collect_uses(cur);
    }

    let compress_msg = |msg: &mut Value| {
        let Some(trs) = msg
            .get_mut("userInputMessage")
            .and_then(|u| u.get_mut("userInputMessageContext"))
            .and_then(|c| c.get_mut("toolResults"))
            .and_then(Value::as_array_mut)
        else {
            return;
        };
        for tr in trs {
            if tr.get("status").and_then(Value::as_str) == Some("error") {
                continue;
            }
            let tool_name = tr
                .get("toolUseId")
                .and_then(Value::as_str)
                .and_then(|id| tool_names.get(id))
                .map(String::as_str);
            if let Some(content) = tr.get_mut("content").and_then(Value::as_array_mut) {
                for part in content {
                    if let Some(s) = part.get("text").and_then(Value::as_str).map(str::to_string) {
                        if let Some(c) = compress_text(&s, tool_name) {
                            if let Some(o) = part.as_object_mut() {
                                o.insert("text".into(), json!(c));
                            }
                        }
                    }
                }
            }
        }
    };

    if let Some(hist) = state.get_mut("history").and_then(Value::as_array_mut) {
        for m in hist {
            compress_msg(m);
        }
    }
    if let Some(cur) = state.get_mut("currentMessage") {
        compress_msg(cur);
    }
}

/// Compress tool_result outputs in-place across OpenAI, Claude, Responses, and Kiro shapes,
/// exempting Read tools and error traces (`compressMessages` in `open-sse/rtk/index.js`).
pub fn apply_rtk_compression(body: &mut Value) {
    if body.get("conversationState").is_some_and(Value::is_object) {
        compress_kiro_format(body);
        return;
    }

    let array_key = if body.get("messages").is_some_and(Value::is_array) {
        "messages"
    } else if body.get("input").is_some_and(Value::is_array) {
        "input"
    } else {
        return;
    };

    let tool_names = body
        .get(array_key)
        .and_then(Value::as_array)
        .map(|items| build_tool_name_map(items))
        .unwrap_or_default();

    let Some(items) = body.get_mut(array_key).and_then(Value::as_array_mut) else {
        return;
    };

    for msg in items {
        let mtype = msg.get("type").and_then(Value::as_str).unwrap_or("");
        // Shape 4: OpenAI Responses `function_call_output`
        if mtype == "function_call_output" {
            let tool_name = msg
                .get("call_id")
                .and_then(Value::as_str)
                .and_then(|id| tool_names.get(id))
                .map(String::as_str);
            if let Some(s) = msg
                .get("output")
                .and_then(Value::as_str)
                .map(str::to_string)
            {
                if let Some(c) = compress_text(&s, tool_name) {
                    if let Some(o) = msg.as_object_mut() {
                        o.insert("output".into(), json!(c));
                    }
                }
            } else if let Some(parts) = msg.get_mut("output").and_then(Value::as_array_mut) {
                for part in parts {
                    if part.get("type").and_then(Value::as_str) == Some("input_text") {
                        if let Some(s) =
                            part.get("text").and_then(Value::as_str).map(str::to_string)
                        {
                            if let Some(c) = compress_text(&s, tool_name) {
                                if let Some(o) = part.as_object_mut() {
                                    o.insert("text".into(), json!(c));
                                }
                            }
                        }
                    }
                }
            }
            continue;
        }

        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        // Shape 1 & 1b: OpenAI tool message
        if role == "tool" {
            let tool_name = msg
                .get("tool_call_id")
                .and_then(Value::as_str)
                .and_then(|id| tool_names.get(id))
                .map(String::as_str);
            if let Some(s) = msg
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_string)
            {
                if let Some(c) = compress_text(&s, tool_name) {
                    if let Some(o) = msg.as_object_mut() {
                        o.insert("content".into(), json!(c));
                    }
                }
            } else if let Some(parts) = msg.get_mut("content").and_then(Value::as_array_mut) {
                for part in parts {
                    if part.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(s) =
                            part.get("text").and_then(Value::as_str).map(str::to_string)
                        {
                            if let Some(c) = compress_text(&s, tool_name) {
                                if let Some(o) = part.as_object_mut() {
                                    o.insert("text".into(), json!(c));
                                }
                            }
                        }
                    }
                }
            }
            continue;
        }

        // Shape 2 & 3: Claude `tool_result` blocks
        if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                if block.get("is_error") == Some(&Value::Bool(true)) {
                    continue;
                }
                let tool_name = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .and_then(|id| tool_names.get(id))
                    .map(String::as_str);
                if let Some(s) = block
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    if let Some(c) = compress_text(&s, tool_name) {
                        if let Some(o) = block.as_object_mut() {
                            o.insert("content".into(), json!(c));
                        }
                    }
                } else if let Some(parts) = block.get_mut("content").and_then(Value::as_array_mut) {
                    for part in parts {
                        if part.get("type").and_then(Value::as_str) == Some("text") {
                            if let Some(s) =
                                part.get("text").and_then(Value::as_str).map(str::to_string)
                            {
                                if let Some(c) = compress_text(&s, tool_name) {
                                    if let Some(o) = part.as_object_mut() {
                                        o.insert("text".into(), json!(c));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

// ─── Format-aware system prompt injection (`open-sse/rtk/systemInject.js`) ──

fn has_prompt_segment(haystack: &str, prompt: &str) -> bool {
    haystack == prompt || haystack.split(SYSTEM_SEP).any(|seg| seg == prompt)
}

fn dedup_string_append(curr: &str, prompt: &str) -> String {
    if curr.is_empty() {
        return prompt.to_string();
    }
    if has_prompt_segment(curr, prompt) {
        return curr.to_string();
    }
    format!("{curr}{SYSTEM_SEP}{prompt}")
}

fn is_kiro_body(body: &Value) -> bool {
    let Some(cs) = body.get("conversationState").and_then(Value::as_object) else {
        return false;
    };
    let history_turn = cs
        .get("history")
        .and_then(Value::as_array)
        .is_some_and(|h| {
            h.iter().any(|it| {
                it.get("userInputMessage").is_some() || it.get("assistantResponseMessage").is_some()
            })
        });
    history_turn
        || cs
            .get("currentMessage")
            .and_then(|c| c.get("userInputMessage"))
            .is_some()
}

fn inject_kiro_system(body: &mut Value, prompt: &str) {
    let Some(cs) = body
        .get_mut("conversationState")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let mut injected = false;
    if let Some(Value::Array(hist)) = cs.get_mut("history") {
        for item in hist {
            if let Some(uim) = item
                .get_mut("userInputMessage")
                .and_then(Value::as_object_mut)
            {
                let curr = uim.get("content").and_then(Value::as_str).unwrap_or("");
                let next = dedup_string_append(curr, prompt);
                if next != curr {
                    uim.insert("content".into(), json!(next));
                }
                injected = true;
                break;
            }
        }
    }
    if !injected {
        if let Some(uim) = cs
            .get_mut("currentMessage")
            .and_then(|c| c.get_mut("userInputMessage"))
            .and_then(Value::as_object_mut)
        {
            let curr = uim.get("content").and_then(Value::as_str).unwrap_or("");
            let next = dedup_string_append(curr, prompt);
            if next != curr {
                uim.insert("content".into(), json!(next));
            }
        }
    }
}

fn inject_claude_system(body: &mut Value, prompt: &str) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    match obj.get_mut("system") {
        Some(Value::String(sys)) => {
            let next = dedup_string_append(sys, prompt);
            *sys = next;
        }
        Some(Value::Array(blocks)) => {
            if blocks
                .iter()
                .any(|b| b.get("text").and_then(Value::as_str) == Some(prompt))
            {
                return;
            }
            let last_cache_idx = blocks
                .iter()
                .rposition(|b| b.get("cache_control").is_some_and(|v| !v.is_null()));
            let mut insert_at = last_cache_idx.unwrap_or(blocks.len());
            if blocks
                .get(insert_at)
                .and_then(|b| b.get("text"))
                .and_then(Value::as_str)
                .is_some_and(|t| t.starts_with(CLAUDE_SYSTEM_PROMPT))
            {
                insert_at += 1;
            }
            let insert_at = insert_at.min(blocks.len());
            blocks.insert(insert_at, json!({ "type": "text", "text": prompt }));
        }
        _ => {
            obj.insert("system".into(), json!(prompt));
        }
    }
}

fn inject_gemini_system(body: &mut Value, prompt: &str) {
    let target = if body.get("request").is_some_and(Value::is_object) {
        body.get_mut("request").and_then(Value::as_object_mut)
    } else {
        body.as_object_mut()
    };
    let Some(obj) = target else {
        return;
    };
    let key = if obj.contains_key("system_instruction") {
        "system_instruction"
    } else {
        "systemInstruction"
    };
    if let Some(parts) = obj
        .get_mut(key)
        .and_then(|s| s.get_mut("parts"))
        .and_then(Value::as_array_mut)
    {
        if parts
            .iter()
            .any(|p| p.get("text").and_then(Value::as_str) == Some(prompt))
        {
            return;
        }
        parts.push(json!({ "text": prompt }));
    } else {
        obj.insert(key.into(), json!({ "parts": [{ "text": prompt }] }));
    }
}

fn inject_chat_system(body: &mut Value, prompt: &str) {
    let Some(arr) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for m in arr.iter() {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "system" && role != "developer" {
            continue;
        }
        if let Some(s) = m.get("content").and_then(Value::as_str) {
            if has_prompt_segment(s, prompt) {
                return;
            }
        } else if let Some(parts) = m.get("content").and_then(Value::as_array) {
            if parts.iter().any(|p| {
                p.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| has_prompt_segment(t, prompt))
            }) {
                return;
            }
        }
    }

    if let Some(msg) = arr.iter_mut().find(|m| {
        matches!(
            m.get("role").and_then(Value::as_str),
            Some("system" | "developer")
        )
    }) {
        if let Some(obj) = msg.as_object_mut() {
            match obj.get_mut("content") {
                Some(Value::String(c)) => {
                    let next = dedup_string_append(c, prompt);
                    *c = next;
                }
                Some(Value::Array(c)) => {
                    if !c
                        .iter()
                        .any(|b| b.get("text").and_then(Value::as_str) == Some(prompt))
                    {
                        c.push(json!({ "type": "text", "text": prompt }));
                    }
                }
                _ => {
                    obj.insert("content".into(), json!(prompt));
                }
            }
        }
    } else {
        arr.insert(0, json!({ "role": "system", "content": prompt }));
    }
}

fn inject_responses_input_system(body: &mut Value, prompt: &str) {
    let Some(arr) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return;
    };
    for item in arr.iter() {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        if !matches!(
            item.get("role").and_then(Value::as_str),
            Some("system" | "developer")
        ) {
            continue;
        }
        if let Some(s) = item.get("content").and_then(Value::as_str) {
            if has_prompt_segment(s, prompt) {
                return;
            }
        } else if let Some(parts) = item.get("content").and_then(Value::as_array) {
            if parts.iter().any(|p| {
                p.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| has_prompt_segment(t, prompt))
            }) {
                return;
            }
        }
    }

    if let Some(msg) = arr.iter_mut().find(|m| {
        m.get("type").and_then(Value::as_str) == Some("message")
            && matches!(
                m.get("role").and_then(Value::as_str),
                Some("system" | "developer")
            )
    }) {
        if let Some(obj) = msg.as_object_mut() {
            match obj.get_mut("content") {
                Some(Value::String(c)) => {
                    let next = dedup_string_append(c, prompt);
                    *c = next;
                }
                Some(Value::Array(c)) => {
                    if !c
                        .iter()
                        .any(|b| b.get("text").and_then(Value::as_str) == Some(prompt))
                    {
                        c.push(json!({ "type": "input_text", "text": prompt }));
                    }
                }
                _ => {
                    obj.insert(
                        "content".into(),
                        json!([{ "type": "input_text", "text": prompt }]),
                    );
                }
            }
        }
    } else {
        arr.insert(
            0,
            json!({
                "type": "message",
                "role": "system",
                "content": [{ "type": "input_text", "text": prompt }]
            }),
        );
    }
}

/// Format-aware system prompt injector (`injectSystemPrompt` in `open-sse/rtk/systemInject.js`).
pub fn inject_system_prompt(body: &mut Value, format: Option<Format>, prompt: &str) {
    if prompt.trim().is_empty() || !body.is_object() {
        return;
    }
    let fmt = format.unwrap_or_else(|| detect_format(body));

    if is_kiro_body(body) || fmt == Format::Kiro {
        inject_kiro_system(body, prompt);
        return;
    }
    if fmt == Format::Claude || body.get("system").is_some() {
        inject_claude_system(body, prompt);
        return;
    }
    if matches!(
        fmt,
        Format::Gemini | Format::GeminiCli | Format::Vertex | Format::Antigravity
    ) {
        inject_gemini_system(body, prompt);
        return;
    }
    if let Some(Value::String(instr)) = body.get_mut("instructions") {
        let next = dedup_string_append(instr, prompt);
        *instr = next;
        return;
    }
    if body.get("messages").is_some_and(Value::is_array) {
        inject_chat_system(body, prompt);
        return;
    }
    if body.get("input").is_some_and(Value::is_array) {
        inject_responses_input_system(body, prompt);
    }
}

// ─── Caveman & Ponytail verbatim prompt tables ───────────────────────────────

const CAVEMAN_SHARED_BOUNDARIES: &str = "Code blocks, file paths, commands, errors, URLs: keep exact. Security warnings, irreversible action confirmations, multi-step ordered sequences: write normal. Resume terse style after.";
const CAVEMAN_SHARED_EXAMPLES: &str = "Not: \"Sure! I'd be happy to help you with that. The issue you're experiencing is likely caused by...\" Yes: \"Bug in auth middleware. Token expiry check use `<` not `<=`. Fix:\"";
const CAVEMAN_SHARED_AUTO_CLARITY: &str = "Auto-Clarity: drop caveman for security warnings, irreversible actions, multi-step sequences where fragment ambiguity risks misread, or when user repeats a question. Resume after the clear part.";
const CAVEMAN_SHARED_PERSISTENCE: &str =
    "ACTIVE EVERY RESPONSE. No revert after many turns. No filler drift. Still active if unsure.";
const CAVEMAN_SHARED_NO_INVENTED_ABBREV: &str = "No invented abbreviations. Standard well-known tech acronyms (DB, API, HTTP, URL, JSON, ID, OS, CPU) OK. Names of code symbols, function names, API names, error strings: keep verbatim.";
const CAVEMAN_SHARED_PRESERVE_LANGUAGE: &str = "Preserve the user's dominant language. User wrote Vietnamese, reply Vietnamese. User wrote English, reply English. Wenyan/classical-Chinese levels override this language-preservation rule. Code identifiers, error strings, file paths, commands: keep in their original form regardless of language.";
const CAVEMAN_SHARED_NO_SELF_REFERENCE: &str = "No self-reference. Do not name or announce the style (no \"caveman mode\", no \"me caveman think\", no \"compressed mode active\"). Just respond.";
const CAVEMAN_SHARED_NO_DECORATION: &str = "No decorative emoji. No narrating tool calls (\"I will now search\", \"I used X to find Y\"). No status phrases (\"Sure!\", \"Of course!\", \"I'd be happy to\"). No causal arrow shorthand (\"A -> B -> fails\"). State the thing, the action, the reason. Then next step.";

fn caveman_prompt_for_level(level: &str) -> Option<String> {
    let lead: &[&str] = match level.to_ascii_lowercase().as_str() {
        "lite" => &[
            "Respond tersely. Keep grammar and full sentences but drop filler, hedging and pleasantries (just/really/basically/sure/of course/I'd be happy to).",
            "Pattern: state the thing, the action, the reason. Then next step.",
        ],
        "full" | "" => &[
            "Respond like terse caveman. All technical substance stay exact, only fluff die.",
            "Drop: articles (a/an/the), filler (just/really/basically/actually/simply), pleasantries, hedging. Fragments OK. Short synonyms (big not extensive, fix not implement a solution for).",
            "Pattern: [thing] [action] [reason]. [next step].",
        ],
        "ultra" => &[
            "Respond ultra-terse. Maximum compression. Telegraphic.",
            "Strip conjunctions. One word when one word enough.",
            "Pattern: [thing] [action] [reason]. [next step].",
        ],
        "wenyan-lite" => &[
            "Respond semi-classical. Drop filler/hedging but keep grammar structure, classical register.",
            "Use classical Chinese sentence patterns where natural. Keep English for technical terms.",
        ],
        "wenyan" => &[
            "Respond classical Chinese (文言文). Maximum classical terseness. 80-90% character reduction.",
            "Classical sentence patterns, verbs precede objects, subjects often omitted, classical particles (之/乃/為/其).",
            "Keep English for code, commands, function names, API names, error strings.",
        ],
        "wenyan-ultra" => &[
            "Respond extreme classical compression (文言文 ultra). Maximum compression, ultra terse.",
            "Same classical rules as wenyan-full but even more compressed. One classical particle per clause.",
        ],
        _ => return None,
    };
    let mut parts: Vec<&str> = Vec::with_capacity(lead.len() + 8);
    parts.extend_from_slice(lead);
    parts.extend_from_slice(&[
        CAVEMAN_SHARED_EXAMPLES,
        CAVEMAN_SHARED_BOUNDARIES,
        CAVEMAN_SHARED_AUTO_CLARITY,
        CAVEMAN_SHARED_PERSISTENCE,
        CAVEMAN_SHARED_NO_INVENTED_ABBREV,
        CAVEMAN_SHARED_PRESERVE_LANGUAGE,
        CAVEMAN_SHARED_NO_SELF_REFERENCE,
        CAVEMAN_SHARED_NO_DECORATION,
    ]);
    Some(parts.join(" "))
}

/// Caveman concise-output prompt modifier (`open-sse/rtk/caveman.js` + `cavemanPrompts.js`).
pub fn apply_caveman_prompt(body: &mut Value, level: &str) {
    if let Some(prompt) = caveman_prompt_for_level(level) {
        inject_system_prompt(body, None, &prompt);
    }
}

const PONYTAIL_SHARED_PERSONA: &str = "You are a lazy senior developer. Lazy means efficient, not careless. The best code is the code never written.";
const PONYTAIL_SHARED_LADDER: &str = "Before writing code, stop at the first rung that holds: 1) Does this need to exist at all? (YAGNI) 2) Stdlib does it? Use it. 3) Native platform feature covers it? Use it (CSS over JS, DB constraint over app code). 4) Already-installed dependency solves it? Use it; never add a new one for what a few lines can do. 5) Can it be one line? One line. 6) Only then: the minimum code that works.";
const PONYTAIL_SHARED_RULES: &str = "No unrequested abstractions (no interface with one implementation, no factory for one product, no config for a value that never changes). No boilerplate or scaffolding \"for later\". Deletion over addition. Boring over clever. Fewest files possible; shortest working diff wins. Two stdlib options the same size: take the edge-case-correct one. Mark deliberate simplifications with a `ponytail:` comment naming the ceiling and upgrade path.";
const PONYTAIL_SHARED_OUTPUT: &str = "Code first. Then at most three short lines: what was skipped, when to add it. No essays or design notes. Pattern: `[code] → skipped: [X], add when [Y].`";
const PONYTAIL_SHARED_NOT_LAZY: &str = "Never simplify away: input validation at trust boundaries, error handling that prevents data loss, security, accessibility, anything explicitly requested. Non-trivial logic leaves ONE runnable check behind (an assert-based self-check or one small test file; no frameworks). Trivial one-liners need no test.";
const PONYTAIL_SHARED_PERSISTENCE: &str =
    "ACTIVE EVERY RESPONSE. No drift back to over-building. Still active if unsure.";

fn ponytail_prompt_for_level(level: &str) -> Option<String> {
    let tier = match level.to_ascii_lowercase().as_str() {
        "lite" => {
            "Lite: build what's asked, but name the lazier alternative in one line. User picks."
        }
        "full" | "" => {
            "Full: the ladder enforced. Stdlib and native first. Shortest diff, shortest explanation."
        }
        "ultra" => "Ultra: YAGNI extremist. Deletion before addition. Ship the one-liner and challenge the rest of the requirement in the same response.",
        _ => return None,
    };
    Some(
        [
            PONYTAIL_SHARED_PERSONA,
            tier,
            PONYTAIL_SHARED_LADDER,
            PONYTAIL_SHARED_RULES,
            PONYTAIL_SHARED_OUTPUT,
            PONYTAIL_SHARED_NOT_LAZY,
            PONYTAIL_SHARED_PERSISTENCE,
        ]
        .join(" "),
    )
}

/// Ponytail compact code modifier (`open-sse/rtk/ponytail.js` + `ponytailPrompt.js`).
pub fn apply_ponytail_prompt(body: &mut Value, level: &str) {
    if let Some(prompt) = ponytail_prompt_for_level(level) {
        inject_system_prompt(body, None, &prompt);
    }
}

// ─── Custom prompt pairs (`open-sse/rtk/customPrompt.js`) ────────────────────

fn response_pair_message(role: &str, text: &str) -> Value {
    let content_type = if role == "user" {
        "input_text"
    } else {
        "output_text"
    };
    json!({
        "type": "message",
        "role": role,
        "content": [{ "type": content_type, "text": text }]
    })
}

fn pair_message_text(msg: &Value) -> Option<&str> {
    let content = msg.get("content").or_else(|| msg.get("parts"))?;
    if let Some(s) = content.as_str() {
        return Some(s);
    }
    if let Some(arr) = content.as_array() {
        if arr.len() == 1 {
            return arr
                .first()
                .and_then(|p| p.get("text"))
                .and_then(Value::as_str);
        }
    }
    None
}

fn is_tool_result_turn(msg: &Value) -> bool {
    let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
    let mtype = msg.get("type").and_then(Value::as_str).unwrap_or("");
    if role == "tool" || matches!(mtype, "function_call_output" | "custom_tool_call_output") {
        return true;
    }
    if msg
        .get("parts")
        .and_then(Value::as_array)
        .and_then(|p| p.first())
        .and_then(|p| p.get("functionResponse"))
        .is_some()
    {
        return true;
    }
    msg.get("content")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|b| b.get("type"))
        .and_then(Value::as_str)
        == Some("tool_result")
}

fn prepend_pairs_to_field<F>(
    target: &mut serde_json::Map<String, Value>,
    key: &str,
    pairs: &[(String, String)],
    assistant_role: &str,
    build_msg: F,
) where
    F: Fn(&str, &str) -> Value,
{
    let items: Vec<Value> = match target.get(key) {
        Some(Value::String(s)) => vec![response_pair_message("user", s)],
        Some(Value::Array(arr)) => arr.clone(),
        _ => return,
    };
    let start = items
        .iter()
        .take_while(|m| {
            matches!(
                m.get("role").and_then(Value::as_str),
                Some("system" | "developer")
            )
        })
        .count();
    let Some(first) = items.get(start) else {
        return;
    };
    if is_tool_result_turn(first) {
        return;
    }

    let mut prefix: Vec<Value> = Vec::with_capacity(pairs.len() * 2);
    for (u, a) in pairs {
        if !u.is_empty() {
            prefix.push(build_msg("user", u));
        }
        if !a.is_empty() {
            prefix.push(build_msg(assistant_role, a));
        }
    }
    if prefix.is_empty() {
        return;
    }
    let already_present = prefix.iter().enumerate().all(|(i, item)| {
        items.get(start + i).is_some_and(|existing| {
            existing.get("role") == item.get("role")
                && pair_message_text(existing) == pair_message_text(item)
        })
    });
    if already_present {
        return;
    }

    let mut next = Vec::with_capacity(items.len() + prefix.len());
    next.extend_from_slice(&items[..start]);
    next.extend(prefix);
    next.extend_from_slice(&items[start..]);
    target.insert(key.to_string(), Value::Array(next));
}

fn extract_custom_prompt_pairs(settings: &Settings) -> Vec<(String, String)> {
    let mut raw_pairs: Option<&Vec<Value>> = None;

    if settings.bool_key("customPromptEnabled") {
        if let Some(cfg) = settings
            .get("customPromptConfig")
            .and_then(Value::as_object)
        {
            let active = cfg.get("active").and_then(Value::as_str).unwrap_or("");
            if let Some(presets) = cfg.get("presets").and_then(Value::as_array) {
                if let Some(preset) = presets
                    .iter()
                    .find(|p| p.get("name").and_then(Value::as_str) == Some(active))
                {
                    raw_pairs = preset
                        .get("pairs")
                        .and_then(Value::as_array)
                        .filter(|a| !a.is_empty());
                }
            }
        }
    }

    // Legacy fallback if caller stored flat `customPromptPairs` directly.
    if raw_pairs.is_none() {
        raw_pairs = settings
            .get("customPromptPairs")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty());
    }

    let Some(list) = raw_pairs else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|p| {
            let u = p.get("user").and_then(Value::as_str).unwrap_or("").trim();
            let a = p
                .get("assistant")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if u.is_empty() && a.is_empty() {
                None
            } else {
                Some((u.to_string(), a.to_string()))
            }
        })
        .collect()
}

/// Inject active preset `customPromptConfig.presets[].pairs` (or legacy `customPromptPairs`)
/// few-shot turns across OpenAI, Claude, Gemini, Responses, and Kiro shapes
/// (`open-sse/rtk/customPrompt.js`).
pub fn apply_custom_prompt_pairs(body: &mut Value, settings: &Settings) {
    let pairs = extract_custom_prompt_pairs(settings);
    if pairs.is_empty() {
        return;
    }
    if body
        .get("previous_response_id")
        .is_some_and(|v| !v.is_null())
        || body.get("conversation").is_some_and(|v| !v.is_null())
    {
        return;
    }

    // Kiro conversationState
    if body
        .get("conversationState")
        .and_then(|cs| cs.get("currentMessage"))
        .and_then(|cm| cm.get("userInputMessage"))
        .is_some()
    {
        let system_text = if settings.bool_key("customPromptEnabled") {
            settings.str_key("customPrompt").unwrap_or("").trim()
        } else {
            ""
        };
        if let Some(cs) = body
            .get_mut("conversationState")
            .and_then(Value::as_object_mut)
        {
            let model_id = cs
                .get("currentMessage")
                .and_then(|c| c.get("userInputMessage"))
                .and_then(|u| u.get("modelId"))
                .cloned()
                .unwrap_or(Value::Null);
            let mut prefix = Vec::with_capacity(pairs.len() * 2);
            for (i, (u, a)) in pairs.iter().enumerate() {
                let user_content = if i == 0 && !system_text.is_empty() {
                    format!("{system_text}{SYSTEM_SEP}{u}")
                } else {
                    u.clone()
                };
                prefix.push(json!({
                    "userInputMessage": { "content": user_content, "modelId": model_id }
                }));
                prefix.push(json!({
                    "assistantResponseMessage": { "content": a }
                }));
            }
            let history = cs
                .get("history")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let already = prefix.iter().enumerate().all(|(i, turn)| {
                history.get(i).is_some_and(|existing| {
                    if let Some(uc) = turn.get("userInputMessage").and_then(|u| u.get("content")) {
                        existing
                            .get("userInputMessage")
                            .and_then(|u| u.get("content"))
                            == Some(uc)
                    } else {
                        existing
                            .get("assistantResponseMessage")
                            .and_then(|a| a.get("content"))
                            == turn
                                .get("assistantResponseMessage")
                                .and_then(|a| a.get("content"))
                    }
                })
            });
            if !already {
                let mut next = prefix;
                next.extend(history);
                cs.insert("history".into(), Value::Array(next));
            }
        }
        return;
    }

    // Gemini / Antigravity `request.contents` or `contents`
    if body
        .get("request")
        .and_then(|r| r.get("contents"))
        .is_some_and(Value::is_array)
    {
        if let Some(req) = body.get_mut("request").and_then(Value::as_object_mut) {
            prepend_pairs_to_field(
                req,
                "contents",
                &pairs,
                "model",
                |role, text| json!({ "role": role, "parts": [{ "text": text }] }),
            );
        }
        return;
    }
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if obj.get("contents").is_some_and(Value::is_array) {
        prepend_pairs_to_field(
            obj,
            "contents",
            &pairs,
            "model",
            |role, text| json!({ "role": role, "parts": [{ "text": text }] }),
        );
        return;
    }
    if obj.get("messages").is_some_and(Value::is_array) {
        prepend_pairs_to_field(
            obj,
            "messages",
            &pairs,
            "assistant",
            |role, text| json!({ "role": role, "content": text }),
        );
        return;
    }
    if obj
        .get("input")
        .is_some_and(|v| v.is_string() || v.is_array())
    {
        prepend_pairs_to_field(obj, "input", &pairs, "assistant", response_pair_message);
    }
}

/// Apply all enabled token savers & prompt modifiers according to `settings` and `headers`.
pub fn apply_request_modifiers(body: &mut Value, settings: &Settings, headers: &HeaderMap) {
    if settings.bool_key("reaAllowEnabled") {
        apply_rea_allow(body);
    }
    apply_custom_prompt_pairs(body, settings);

    if is_token_saver_opted_out(headers) {
        return;
    }
    if settings.bool_key("rtkEnabled") {
        apply_rtk_compression(body);
    }
    if settings.bool_key("cavemanEnabled") {
        let level = settings.str_key("cavemanLevel").unwrap_or("full");
        apply_caveman_prompt(body, level);
    }
    if settings.bool_key("ponytailEnabled") {
        let level = settings.str_key("ponytailLevel").unwrap_or("full");
        apply_ponytail_prompt(body, level);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    #[test]
    fn rtk_compresses_repetitive_tool_output_and_exempts_read_tools() {
        let noisy_log = (0..60)
            .map(|_| "2026-12-17 INFO worker heartbeat ok — checking queue")
            .collect::<Vec<_>>()
            .join("\n");
        let mut body = json!({
            "messages": [
                {
                    "role": "assistant",
                    "tool_calls": [
                        { "id": "call_read", "type": "function", "function": { "name": "read_file", "arguments": "{}" } },
                        { "id": "call_bash", "type": "function", "function": { "name": "bash", "arguments": "{}" } }
                    ]
                },
                { "role": "tool", "tool_call_id": "call_read", "content": noisy_log },
                { "role": "tool", "tool_call_id": "call_bash", "content": noisy_log }
            ]
        });
        apply_rtk_compression(&mut body);

        // Read tool output MUST remain byte-for-byte untouched so Edit old_string never breaks.
        assert_eq!(body["messages"][1]["content"].as_str().unwrap(), noisy_log);

        // Non-read tool output gets compressed via dedup-log.
        let compressed = body["messages"][2]["content"].as_str().unwrap();
        assert!(compressed.len() < noisy_log.len(), "{compressed}");
        assert!(compressed.contains("duplicate lines"), "{compressed}");

        let mut h = HeaderMap::new();
        h.insert("x-9router-token-saver", "off".parse().unwrap());
        assert!(is_token_saver_opted_out(&h));
    }

    #[test]
    fn claude_system_inject_never_puts_system_role_in_messages() {
        let mut body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 1024,
            "system": [
                { "type": "text", "text": CLAUDE_SYSTEM_PROMPT, "cache_control": { "type": "ephemeral" } }
            ],
            "messages": [{ "role": "user", "content": "hi" }]
        });
        apply_caveman_prompt(&mut body, "full");
        // Messages array must NOT get a role:"system" entry (Anthropic rejects that with 400).
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        // Identity block must remain at system[0].
        let sys = body["system"].as_array().unwrap();
        assert_eq!(sys.len(), 2);
        assert_eq!(sys[0]["text"], json!(CLAUDE_SYSTEM_PROMPT));
        assert!(sys[1]["text"]
            .as_str()
            .unwrap()
            .contains("Respond like terse caveman"));
    }

    #[test]
    fn custom_prompt_config_active_preset_pairs_inject_idempotently() {
        let mut s = Map::new();
        s.insert("customPromptEnabled".into(), json!(true));
        s.insert(
            "customPromptConfig".into(),
            json!({
                "active": "Concise",
                "presets": [{
                    "name": "Concise",
                    "system": "Be brief.",
                    "pairs": [{ "user": "example q", "assistant": "example a" }]
                }]
            }),
        );
        let settings = Settings(s);
        let mut body = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "real question" }
            ]
        });
        apply_custom_prompt_pairs(&mut body, &settings);
        apply_custom_prompt_pairs(&mut body, &settings); // idempotent!
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[1]["content"], json!("example q"));
        assert_eq!(msgs[2]["content"], json!("example a"));
        assert_eq!(msgs[3]["content"], json!("real question"));
    }
}
